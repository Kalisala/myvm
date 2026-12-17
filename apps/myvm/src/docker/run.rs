//! Run an app: pull the image if needed, create and start its container, wait until it is running,
//! and work out what the UI should open. Also the `myvm docker run` and `myvm docker apps` commands.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use super::api::{self, ContainerAction, PortMap, Proto, PullProgress};
use super::templates::{self, AppLaunch, Open};
use super::{DEFAULT_VM_NAME, docker_settings, load_entry};

/// How long a started container may take to reach `running`.
pub const RUNNING_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for a browser app's host port to answer. MyVM adds the forward within about 2 s.
pub const PORT_READY_TIMEOUT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(500);

/// Progress of [`run_app`].
#[derive(Debug, Clone, PartialEq)]
pub enum RunProgress {
    /// Pulling the image: the engine's status line and the overall fraction, when known.
    Pull(PullProgress),
    /// A status line for the user.
    Info(String),
    /// The container runs; MyVM is waiting for a browser app's port to answer.
    Waiting,
}

/// What a started app offers the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    pub id: String,
    pub name: String,
    /// `http(s)://localhost:<host port><path>` for a browser app.
    pub open_url: Option<String>,
    /// The program a console should run, for a shell app.
    pub shell_cmd: Option<Vec<String>>,
    pub hint: Option<String>,
}

/// What a container's state means while an app starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateStep {
    Running,
    Starting,
    Stopped,
}

/// Classify a container state as reported by the engine (`created`, `running`, `exited`, ...).
pub fn state_step(state: &str) -> StateStep {
    match state {
        "running" => StateStep::Running,
        "created" | "restarting" | "paused" => StateStep::Starting,
        _ => StateStep::Stopped,
    }
}

/// `scheme://localhost:<host port><path>`.
pub fn browser_url(scheme: &str, host_port: u16, path: &str) -> String {
    format!("{scheme}://localhost:{host_port}{path}")
}

/// The host port of the browser app's published port, when the launch has one.
pub fn browser_host_port(launch: &AppLaunch) -> Option<u16> {
    match &launch.open {
        Open::Browser { container_port, .. } => {
            launch.container.ports.iter().find(|p| p.container == *container_port).map(|p| p.host)
        }
        _ => None,
    }
}

/// Pull `image` unless the engine already has it.
pub fn ensure_image(api_port: u16, image: &str, on_progress: &mut dyn FnMut(RunProgress)) -> Result<(), String> {
    if api::image_exists(api_port, image) {
        return Ok(());
    }
    on_progress(RunProgress::Info(format!("Downloading {image}")));
    api::pull_image(api_port, image, &mut |p| on_progress(RunProgress::Pull(p)))
}

/// Whether the service behind `127.0.0.1:host` accepts connections, within `timeout`.
///
/// A bare TCP connect is not enough: MyVM's NAT port forward accepts on the host side at
/// once and only then dials the guest. When nothing listens in the guest, the guest's RST
/// makes the NAT close the host connection within milliseconds. So the service counts as
/// ready when a connection stays open for [`HOLD_OPEN`] (or the service sends a greeting),
/// and as not ready when the connection is closed straight away.
pub fn wait_for_port(host: u16, timeout: Duration) -> bool {
    let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, host));
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500))
            && connection_held_open(&stream)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(POLL);
    }
}

/// How long a forwarded connection must stay open to count as accepted by the guest.
const HOLD_OPEN: Duration = Duration::from_millis(700);

/// `true` when the peer keeps the connection open (read times out) or sends data;
/// `false` when it closes or resets it.
fn connection_held_open(stream: &TcpStream) -> bool {
    use std::io::{ErrorKind, Read};
    if stream.set_read_timeout(Some(HOLD_OPEN)).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    match (&*stream).read(&mut byte) {
        Ok(n) => n > 0,
        Err(e) => matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
    }
}

fn wait_until_running(api_port: u16, id: &str, name: &str) -> Result<(), String> {
    let deadline = Instant::now() + RUNNING_TIMEOUT;
    loop {
        let info = api::inspect_container(api_port, id)?;
        match state_step(&info.state) {
            StateStep::Running => return Ok(()),
            StateStep::Stopped => {
                let tail = api::container_logs(api_port, id, 15, false).unwrap_or_default();
                let tail = tail.trim_end();
                return Err(if tail.is_empty() {
                    format!("{name} stopped right after starting ({})", info.state)
                } else {
                    format!("{name} stopped right after starting:\n{tail}")
                });
            }
            StateStep::Starting => {}
        }
        if Instant::now() >= deadline {
            return Err(format!("{name} did not reach the running state in {} s", RUNNING_TIMEOUT.as_secs()));
        }
        thread::sleep(POLL);
    }
}

/// Start an app: pull if needed, create the container, start it, wait until it runs, and compute
/// what to open. A container that fails to start is removed again, so no half-made app is left.
pub fn run_app(api_port: u16, launch: &AppLaunch, on_progress: &mut dyn FnMut(RunProgress)) -> Result<RunResult, String> {
    let spec = &launch.container;
    ensure_image(api_port, &spec.image, on_progress)?;

    let id = api::create_container(api_port, spec)?;
    on_progress(RunProgress::Info(format!("Starting {}", spec.name)));
    if let Err(e) = api::container_action(api_port, &id, ContainerAction::Start) {
        let _ = api::container_action(api_port, &id, ContainerAction::Remove);
        return Err(format!("could not start {}: {e}", spec.name));
    }
    wait_until_running(api_port, &id, &spec.name)?;

    let open_url = match (&launch.open, browser_host_port(launch)) {
        (Open::Browser { scheme, path, .. }, Some(host)) => {
            on_progress(RunProgress::Waiting);
            if !wait_for_port(host, PORT_READY_TIMEOUT) {
                on_progress(RunProgress::Info(format!("localhost:{host} is not answering yet; it may need a little longer")));
            }
            Some(browser_url(scheme, host, path))
        }
        _ => None,
    };
    let shell_cmd = match &launch.open {
        Open::Shell { cmd } => Some(cmd.clone()),
        _ => None,
    };
    Ok(RunResult { id, name: spec.name.clone(), open_url, shell_cmd, hint: launch.hint.clone() })
}

/// Options of `myvm docker run`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunOpts {
    /// A catalogue id (`nginx`) or an image reference (`nginx:alpine`).
    pub target: String,
    pub engine: String,
    /// Container name, instead of the generated one.
    pub name: Option<String>,
    /// `(host port, container port)` pairs.
    pub ports: Vec<(u16, u16)>,
    pub env: Vec<(String, String)>,
}

/// Parse the arguments after `myvm docker run`.
pub fn parse_run_args(args: &[String]) -> Result<RunOpts, String> {
    let mut opts = RunOpts { engine: DEFAULT_VM_NAME.to_owned(), ..Default::default() };
    let mut target = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--port" => opts.ports.push(parse_port_map(value(&mut it, "--port")?)?),
            "--env" => {
                let text = value(&mut it, "--env")?;
                let (name, val) =
                    text.split_once('=').ok_or_else(|| format!("--env wants NAME=VALUE, got '{text}'"))?;
                if name.is_empty() {
                    return Err(format!("--env wants NAME=VALUE, got '{text}'"));
                }
                opts.env.push((name.to_owned(), val.to_owned()));
            }
            "--name" => opts.name = Some(value(&mut it, "--name")?.to_owned()),
            "--engine" => opts.engine = value(&mut it, "--engine")?.to_owned(),
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            positional => {
                if target.is_some() {
                    return Err(format!("only one app or image may be named, got '{positional}' too"));
                }
                target = Some(positional.to_owned());
            }
        }
    }
    opts.target = target.ok_or("name an app or an image, for example `myvm docker run nginx` (see `myvm docker apps`)")?;
    Ok(opts)
}

fn value<'a>(it: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a str, String> {
    it.next().map(String::as_str).ok_or_else(|| format!("{flag} needs a value"))
}

/// `HOST:CONTAINER`, or a single `PORT` for both.
fn parse_port_map(text: &str) -> Result<(u16, u16), String> {
    let bad = || format!("--port wants HOST:CONTAINER (for example 8080:80), got '{text}'");
    let (host, container) = text.split_once(':').unwrap_or((text, text));
    let host = host.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(bad)?;
    let container = container.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(bad)?;
    Ok((host, container))
}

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
    let api_port = docker_settings(&entry)?.api_port;
    if !api::ping(api_port) {
        return Err(format!("engine '{}' is not answering; start it with `myvm docker start`", opts.engine));
    }
    let mut taken = templates::taken_resources(api_port)?;
    taken.wanted_name = opts.name.clone();

    let launch = if let Some(template) = templates::find(&opts.target) {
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
            templates::OpenSpec::None => "-".to_owned(),
        };
        println!("{:<10} {:<30} {:<12} {:<38} {:<11} {opens}", t.id, t.title, t.category, t.image, ports);
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn state_steps_follow_the_engine_states() {
        assert_eq!(state_step("running"), StateStep::Running);
        assert_eq!(state_step("created"), StateStep::Starting);
        assert_eq!(state_step("restarting"), StateStep::Starting);
        assert_eq!(state_step("exited"), StateStep::Stopped);
        assert_eq!(state_step("dead"), StateStep::Stopped);
    }

    #[test]
    fn browser_urls_name_the_host_port() {
        assert_eq!(browser_url("http", 8080, "/"), "http://localhost:8080/");
        assert_eq!(browser_url("https", 9443, "/"), "https://localhost:9443/");
        assert_eq!(browser_url("http", 8888, "/lab"), "http://localhost:8888/lab");
    }

    #[test]
    fn browser_host_port_comes_from_the_published_container_port() {
        let t = templates::find("jupyter").unwrap();
        let launch = templates::spec_from_template(t, &BTreeMap::new(), &Default::default());
        let host = launch.container.ports[0].host;
        assert_eq!(browser_host_port(&launch), Some(host));
        let shell = templates::spec_from_template(templates::find("python").unwrap(), &BTreeMap::new(), &Default::default());
        assert_eq!(browser_host_port(&shell), None);
    }

    #[test]
    fn run_args_parse_target_ports_env_and_names() {
        let opts = parse_run_args(&args(&["nginx", "--port", "8081:80", "--port", "9000", "--env", "A=b=c", "--name", "site"]))
            .unwrap();
        assert_eq!(opts.target, "nginx");
        assert_eq!(opts.ports, vec![(8081, 80), (9000, 9000)]);
        assert_eq!(opts.env, vec![("A".to_owned(), "b=c".to_owned())]);
        assert_eq!(opts.name.as_deref(), Some("site"));
        assert_eq!(opts.engine, DEFAULT_VM_NAME);

        assert!(parse_run_args(&args(&[])).is_err());
        assert!(parse_run_args(&args(&["a", "b"])).is_err());
        assert!(parse_run_args(&args(&["nginx", "--port", "eighty"])).is_err());
        assert!(parse_run_args(&args(&["nginx", "--env", "=x"])).is_err());
        assert!(parse_run_args(&args(&["nginx", "--bogus"])).is_err());
        assert!(parse_run_args(&args(&["nginx", "--port"])).is_err());
    }

    #[test]
    fn wait_for_port_rejects_a_forward_that_closes_at_once() {
        // Like MyVM's NAT forward when nothing listens in the guest: accept, then close.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let closer = std::thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                drop(stream);
            }
        });
        assert!(!wait_for_port(port, Duration::from_millis(1500)));
        drop(closer);
    }

    #[test]
    fn wait_for_port_sees_a_listener_and_gives_up_on_a_closed_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(wait_for_port(port, Duration::from_secs(1)));
        drop(listener);
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(!wait_for_port(closed, Duration::from_millis(200)));
    }
}
