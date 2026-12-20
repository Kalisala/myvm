//! `myvm docker agent`: the CLI for the desktop agent (doc section 3.8, phase 4a). The agent runs in the desktop
//! container; this module finds the engine and the agent's port, fetches the token, and makes one call.
//!
//! - `status`: the agent's health and version.
//! - `screenshot <file.png>`: a PNG of the desktop.
//! - `windows`: the toplevel windows, by app-id and title.
//! - `clipboard get`, `clipboard set <text>`: the desktop's clipboard text.
//! - `launch <argv...>`: start a program on the desktop (argv, no shell).
//! - `mode <width> <height>`: set the desktop output's size.
//! - `clipboard on|off`: turn the desktop's clipboard on or off at the agent. It writes or removes the flag file
//!   `/run/myvm/clipboard.off` in the desktop container with `docker exec`, so it works without the agent's token.
//!   The flag is not kept in `vm.toml`: the `clipboard_sync` setting there is the manager's switch, and this one
//!   reaches the desktop side only. A desktop restart that recreates the container clears the flag.
//!
//! The parsing is pure and tested here; the calls go through `dockerkit::agent`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use dockerkit::agent::{self, AgentClient, AgentError};
use dockerkit::api;
use dockerkit::clipboard_sync::CLIPBOARD_OFF_FLAG;
use dockerkit::terminal::DESKTOP_CONTAINER;


use machine::vm_config::VmEntry;

use super::{DEFAULT_VM_NAME, docker_settings, load_entry};
use crate::ipc;

/// The smallest and largest output size `mode` accepts (the agent checks the same bounds).
const MODE_MIN: u32 = 320;
const MODE_MAX: u32 = 8192;
/// How long the flag command may take in the desktop container.
const FLAG_TIMEOUT: Duration = Duration::from_secs(10);

/// What `myvm docker agent` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCommand {
    Status,
    Screenshot(PathBuf),
    Windows,
    ClipboardGet,
    ClipboardSet(String),
    /// `clipboard on` (true) or `clipboard off` (false): the flag file the agent checks.
    ClipboardFlag(bool),
    Launch(Vec<String>),
    Mode { width: u32, height: u32 },
}

/// Parsed `myvm docker agent` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOpts {
    pub command: AgentCommand,
    /// Engine VM name.
    pub engine: String,
}

/// Parse the arguments after `myvm docker agent`. `--name <engine>` may come before the command, or anywhere but
/// after `launch`: everything after `launch` is the program and its arguments, unchanged.
pub fn parse_agent_args(args: &[String]) -> Result<AgentOpts, String> {
    let mut engine = DEFAULT_VM_NAME.to_owned();
    let mut rest: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if rest.first().map(String::as_str) == Some("launch") {
            // Everything after `launch` belongs to the program, options and all.
            rest.push(arg.clone());
        } else if arg == "--name" {
            engine = it.next().ok_or("--name needs an engine name")?.clone();
        } else if arg.starts_with("--") && rest.is_empty() {
            return Err(format!("unknown option {arg}"));
        } else {
            rest.push(arg.clone());
        }
    }
    let command = parse_command(&rest)?;
    Ok(AgentOpts { command, engine })
}

fn parse_command(words: &[String]) -> Result<AgentCommand, String> {
    let (sub, args) = words.split_first().ok_or("name an agent command: status, windows, screenshot, clipboard, launch or mode")?;
    match (sub.as_str(), args) {
        ("status", []) => Ok(AgentCommand::Status),
        ("windows", []) => Ok(AgentCommand::Windows),
        ("screenshot", [file]) => {
            if !file.to_ascii_lowercase().ends_with(".png") {
                return Err(format!("the screenshot file must end in .png, not '{file}'"));
            }
            Ok(AgentCommand::Screenshot(PathBuf::from(file)))
        }
        ("screenshot", _) => Err("screenshot needs one file name, for example: myvm docker agent screenshot desk.png".into()),
        ("clipboard", [action]) if action == "get" => Ok(AgentCommand::ClipboardGet),
        ("clipboard", [action, text @ ..]) if action == "set" => {
            if text.is_empty() {
                return Err("clipboard set needs the text, for example: myvm docker agent clipboard set hello".into());
            }
            Ok(AgentCommand::ClipboardSet(text.join(" ")))
        }
        ("clipboard", [action]) if action == "on" => Ok(AgentCommand::ClipboardFlag(true)),
        ("clipboard", [action]) if action == "off" => Ok(AgentCommand::ClipboardFlag(false)),
        ("clipboard", _) => Err("clipboard takes get, set followed by the text, on, or off".into()),
        ("launch", []) => Err("launch needs a program, for example: myvm docker agent launch foot".into()),
        ("launch", argv) => Ok(AgentCommand::Launch(argv.to_vec())),
        ("mode", [w, h]) => {
            let width = parse_dimension(w, "width")?;
            let height = parse_dimension(h, "height")?;
            Ok(AgentCommand::Mode { width, height })
        }
        ("mode", _) => Err("mode needs a width and a height, for example: myvm docker agent mode 1280 800".into()),
        (other, _) => Err(format!("unknown agent command '{other}'")),
    }
}

/// A pixel size from the command line, checked against the agent's bounds.
fn parse_dimension(text: &str, name: &str) -> Result<u32, String> {
    let value: u32 = text.parse().map_err(|_| format!("{name} must be a whole number of pixels, not '{text}'"))?;
    if !(MODE_MIN..=MODE_MAX).contains(&value) {
        return Err(format!("{name} must be {MODE_MIN} to {MODE_MAX} pixels, not {value}"));
    }
    Ok(value)
}

/// `myvm docker agent ...`: returns the process exit code.
pub fn agent_cmd(args: &[String]) -> ExitCode {
    match parse_agent_args(args).and_then(|opts| run_agent(&opts)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("docker agent: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Find the engine and the agent, then run the command. A closed engine, a stopped desktop or a missing agent is
/// reported as a plain sentence that says what to start.
fn run_agent(opts: &AgentOpts) -> Result<(), String> {
    let entry = load_entry(&opts.engine)?;
    let settings = docker_settings(&entry)?;
    let api_port = settings.api_port;
    // The flag is a file in the desktop container, so it needs the engine and the desktop, not the agent or its token.
    if let AgentCommand::ClipboardFlag(on) = opts.command {
        require_running(&entry, api_port)?;
        return set_clipboard_flag(api_port, on);
    }
    if settings.agent_port == 0 {
        return Err("the desktop agent is off for this engine (agent_port = 0 in vm.toml)".to_owned());
    }
    require_running(&entry, api_port)?;
    let token = agent::fetch_token(api_port).map_err(|e| e.to_string())?;
    let client = AgentClient::new(settings.agent_port, token);
    run_command(&client, &opts.command).map_err(|e| e.to_string())
}

/// The engine must be running and answering its API.
fn require_running(entry: &VmEntry, api_port: u16) -> Result<(), String> {
    let running = ipc::query_status(&entry.run_state_path()).is_some();
    if !running || !api::ping(api_port) {
        return Err(format!(
            "engine '{}' is not running; start it with `myvm docker start`, and turn the desktop on with `myvm docker desktop enable`",
            entry.def.name
        ));
    }
    Ok(())
}

/// The command that sets the agent's clipboard flag in the desktop container: `on` removes the flag file, `off`
/// creates it. Both are plain shell tools that the desktop image has.
pub fn clipboard_flag_command(on: bool) -> Vec<String> {
    if on {
        vec!["rm".to_owned(), "-f".to_owned(), CLIPBOARD_OFF_FLAG.to_owned()]
    } else {
        vec!["sh".to_owned(), "-c".to_owned(), format!("mkdir -p /run/myvm && touch {CLIPBOARD_OFF_FLAG}")]
    }
}

/// Write or remove the clipboard flag through `docker exec` in the desktop container.
fn set_clipboard_flag(api_port: u16, on: bool) -> Result<(), String> {
    let failed = |why: String| format!("could not change the desktop's clipboard flag: {why}");
    let out = api::exec_capture(api_port, DESKTOP_CONTAINER, &clipboard_flag_command(on), FLAG_TIMEOUT)
        .map_err(failed)?;
    if out.exit_code != 0 {
        return Err(failed(String::from_utf8_lossy(&out.stderr).trim().to_owned()));
    }
    if on {
        println!("the desktop's clipboard is on: the agent answers clipboard calls again");
    } else {
        println!("the desktop's clipboard is off: the agent refuses clipboard calls until it is turned on");
    }
    Ok(())
}

/// One command against a connected agent, with its output printed.
fn run_command(client: &AgentClient, command: &AgentCommand) -> Result<(), AgentError> {
    match command {
        AgentCommand::Status => {
            let health = client.health()?;
            println!("desktop agent: running, version {} on 127.0.0.1:{}", health.version, client.port);
        }
        AgentCommand::Screenshot(file) => {
            let png = client.screenshot()?;
            std::fs::write(file, &png).map_err(|e| AgentError::Invalid(format!("write {}: {e}", file.display())))?;
            println!("wrote {} ({} bytes)", file.display(), png.len());
        }
        AgentCommand::Windows => {
            let windows = client.windows()?;
            if windows.is_empty() {
                println!("no windows");
            }
            for window in windows {
                println!("{}\t{}", window.app_id, window.title);
            }
        }
        AgentCommand::ClipboardGet => {
            let text = client.clipboard_get()?;
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
        }
        AgentCommand::ClipboardSet(text) => {
            client.clipboard_set(text)?;
            println!("clipboard set ({} bytes)", text.len());
        }
        AgentCommand::Launch(argv) => {
            let pid = client.launch(argv)?;
            println!("started {} as pid {pid}", argv[0]);
        }
        AgentCommand::Mode { width, height } => {
            client.set_mode(*width, *height)?;
            println!("desktop mode set to {width}x{height}");
        }
        // Handled in `run_agent` without a client, because the flag is a file in the desktop container.
        AgentCommand::ClipboardFlag(_) => {
            return Err(AgentError::Invalid("the clipboard flag is set without the agent".to_owned()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn every_command_parses() {
        assert_eq!(parse_agent_args(&args("status")).unwrap().command, AgentCommand::Status);
        assert_eq!(parse_agent_args(&args("windows")).unwrap().command, AgentCommand::Windows);
        assert_eq!(parse_agent_args(&args("clipboard get")).unwrap().command, AgentCommand::ClipboardGet);
        assert_eq!(
            parse_agent_args(&args("screenshot desk.png")).unwrap().command,
            AgentCommand::Screenshot(PathBuf::from("desk.png"))
        );
        assert_eq!(
            parse_agent_args(&args("mode 1280 800")).unwrap().command,
            AgentCommand::Mode { width: 1280, height: 800 }
        );
    }

    #[test]
    fn clipboard_set_joins_the_words_into_one_text() {
        let opts = parse_agent_args(&args("clipboard set hello from host")).unwrap();
        assert_eq!(opts.command, AgentCommand::ClipboardSet("hello from host".into()));
        assert!(parse_agent_args(&args("clipboard set")).unwrap_err().contains("needs the text"));
        assert!(parse_agent_args(&args("clipboard paste")).unwrap_err().contains("get"));
    }

    #[test]
    fn launch_takes_the_whole_argv_including_option_like_words() {
        let opts = parse_agent_args(&args("launch foot -e sh --name")).unwrap();
        assert_eq!(opts.command, AgentCommand::Launch(args("foot -e sh --name")));
        assert_eq!(opts.engine, DEFAULT_VM_NAME, "--name after launch belongs to the program");
        assert!(parse_agent_args(&args("launch")).unwrap_err().contains("needs a program"));
    }

    #[test]
    fn name_may_come_before_the_command() {
        let opts = parse_agent_args(&args("--name other status")).unwrap();
        assert_eq!(opts.engine, "other");
        assert_eq!(opts.command, AgentCommand::Status);
        let opts = parse_agent_args(&args("windows --name other")).unwrap();
        assert_eq!(opts.engine, "other");
        assert!(parse_agent_args(&args("--bogus status")).unwrap_err().contains("unknown option"));
        assert!(parse_agent_args(&args("--name")).unwrap_err().contains("engine name"));
    }

    #[test]
    fn mode_checks_both_sizes_against_the_bounds() {
        assert_eq!(
            parse_agent_args(&args("mode 320 8192")).unwrap().command,
            AgentCommand::Mode { width: 320, height: 8192 }
        );
        assert!(parse_agent_args(&args("mode 319 800")).unwrap_err().contains("320"));
        assert!(parse_agent_args(&args("mode 800 8193")).unwrap_err().contains("8192"));
        assert!(parse_agent_args(&args("mode wide 800")).unwrap_err().contains("whole number"));
        assert!(parse_agent_args(&args("mode 800")).unwrap_err().contains("width and a height"));
    }

    #[test]
    fn screenshot_needs_a_png_file_name() {
        assert!(parse_agent_args(&args("screenshot shot.jpg")).unwrap_err().contains(".png"));
        assert!(parse_agent_args(&args("screenshot")).unwrap_err().contains("one file name"));
        assert!(parse_agent_args(&args("screenshot A.PNG")).is_ok(), "the extension is not case-sensitive");
    }

    #[test]
    fn clipboard_on_and_off_parse_and_build_the_flag_command() {
        assert_eq!(parse_agent_args(&args("clipboard on")).unwrap().command, AgentCommand::ClipboardFlag(true));
        assert_eq!(parse_agent_args(&args("clipboard off")).unwrap().command, AgentCommand::ClipboardFlag(false));
        assert!(parse_agent_args(&args("clipboard maybe")).unwrap_err().contains("on, or off"));
        assert_eq!(
            clipboard_flag_command(true),
            vec!["rm".to_owned(), "-f".to_owned(), "/run/myvm/clipboard.off".to_owned()]
        );
        let off = clipboard_flag_command(false);
        assert_eq!(off[0], "sh");
        assert!(off[2].contains("touch /run/myvm/clipboard.off") && off[2].contains("mkdir -p /run/myvm"), "{off:?}");
    }

    #[test]
    fn unknown_and_empty_commands_are_named() {
        assert!(parse_agent_args(&[]).unwrap_err().contains("name an agent command"));
        assert!(parse_agent_args(&args("dance")).unwrap_err().contains("unknown agent command 'dance'"));
        assert!(parse_agent_args(&args("status extra")).is_err());
    }
}
