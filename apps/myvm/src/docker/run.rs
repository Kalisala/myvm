//! `myvm docker run` and `myvm docker apps`: the command-line glue. The run itself (pulling,
//! starting, waiting for the port) and the argument parser live in `dockerkit::run`, which this
//! module re-exports, so the `docker::run::*` paths keep working.

use std::collections::BTreeMap;
use std::process::ExitCode;

use super::api::{self, PortMap, Proto};
use super::templates;
use super::{docker_settings, load_entry, show_desktop_window};

pub use dockerkit::run::*;

/// Print progress lines for the command line.
fn cli_progress(event: RunProgress) {
    match event {
        RunProgress::Pull(p) => match p.fraction {
            Some(f) => eprintln!("  {} ({:.0}%)", p.status, f * 100.0),
            None => eprintln!("  {}", p.status),
        },
        RunProgress::Info(line) => eprintln!("{line}"),
        RunProgress::Waiting => eprintln!("Waiting for the app to answer..."),
    }
}

/// `myvm docker run <app-or-image> [--port H:C] [--env K=V] [--name N] [--engine E]`.
pub fn run_cmd(args: &[String]) -> ExitCode {
    match parse_run_args(args).and_then(|opts| run_with(&opts)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("docker run: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_with(opts: &RunOpts) -> Result<(), String> {
    let entry = load_entry(&opts.engine)?;
    let settings = docker_settings(&entry)?;
    let api_port = settings.api_port;
    if !api::ping(api_port) {
        return Err(format!("engine '{}' is not answering; start it with `myvm docker start`", opts.engine));
    }
    let template = templates::find(&opts.target);
    if template.is_some_and(|t| matches!(t.open, templates::OpenSpec::Desktop { .. })) {
        // A GUI app's image is built on the desktop image, so the desktop must be up before it is looked at.
        super::prepare_desktop(&settings, entry.def.audio, api_port, &mut super::print_cli)?;
    }
    let mut taken = templates::taken_resources(api_port)?;
    taken.wanted_name = opts.name.clone();

    let launch = if let Some(template) = template {
        let mut inputs = BTreeMap::new();
        for (name, value) in &opts.env {
            inputs.insert(name.clone(), value.clone());
        }
        for (host, container) in &opts.ports {
            inputs.insert(format!("port.{container}"), host.to_string());
        }
        let (launch, note) = templates::launch_from_template(api_port, template, &inputs, &taken)?;
        if let Some(note) = note {
            eprintln!("{note}");
        }
        launch
    } else {
        ensure_image(api_port, &opts.target, &mut cli_progress)?;
        let info = api::inspect_image(api_port, &opts.target)?;
        let mut launch = templates::custom_spec(&opts.target, &info, &taken);
        launch.container.env.extend(opts.env.iter().map(|(k, v)| format!("{k}={v}")));
        for &(host, container) in &opts.ports {
            match launch.container.ports.iter_mut().find(|p| p.container == container) {
                Some(mapping) => mapping.host = host,
                None => launch.container.ports.push(PortMap { host, container, proto: Proto::Tcp }),
            }
        }
        launch
    };

    let result = run_app(api_port, &launch, &mut cli_progress)?;
    println!("Started {}", result.name);
    if result.show_desktop {
        match show_desktop_window(&entry) {
            Ok(()) => println!("Shown on the desktop."),
            Err(e) => eprintln!("docker run: warning: the desktop window did not open: {e}"),
        }
    }
    if let Some(url) = &result.open_url {
        println!("Open: {url}");
    }
    if let Some(cmd) = &result.shell_cmd {
        println!("Console: myvm docker shell {} --cmd \"{}\"", result.name, cmd.join(" "));
    }
    if let Some(hint) = &result.hint {
        println!("{hint}");
    }
    Ok(())
}

/// `myvm docker apps`: the curated catalogue, one app per line.
pub fn apps_cmd(args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: myvm docker apps");
        return ExitCode::from(2);
    }
    println!("{:<10} {:<30} {:<12} {:<38} {:<11} OPENS", "ID", "TITLE", "CATEGORY", "IMAGE", "PORTS");
    for t in templates::CATALOGUE {
        let ports = if t.ports.is_empty() {
            "-".to_owned()
        } else {
            t.ports.iter().map(|(c, h)| format!("{h}->{c}")).collect::<Vec<_>>().join(",")
        };
        let opens = match t.open {
            templates::OpenSpec::Browser { container_port, scheme, path } => {
                // The address uses the preferred host port; a taken port moves to the next free one.
                let host = t.ports.iter().find(|(c, _)| *c == container_port).map_or(container_port, |(_, h)| *h);
                format!("browser {}", browser_url(scheme, host, path))
            }
            templates::OpenSpec::Shell { cmd } => format!("shell {}", cmd.join(" ")),
            templates::OpenSpec::Desktop { cmd } => format!("desktop {}", cmd.join(" ")),
            templates::OpenSpec::None => "-".to_owned(),
        };
        println!("{:<10} {:<30} {:<12} {:<38} {:<11} {opens}", t.id, t.title, t.category, t.image, ports);
    }
    ExitCode::SUCCESS
}
