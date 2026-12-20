//! The `myvm-agent` binary: reads the bearer token, binds the port, and serves until the desktop stops.

use std::fs;
use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::Arc;

use myvm_agent::host::SystemHost;
use myvm_agent::{App, DEFAULT_PORT, LISTEN_HOST, TOKEN_PATH, VERSION, server};

fn main() -> ExitCode {
    let port = match std::env::var("MYVM_AGENT_PORT") {
        Ok(text) => match text.parse::<u16>() {
            Ok(port) if port != 0 => port,
            _ => {
                eprintln!("myvm-agent: MYVM_AGENT_PORT must be a port number from 1 to 65535");
                return ExitCode::from(2);
            }
        },
        Err(_) => DEFAULT_PORT,
    };
    let token = match fs::read_to_string(TOKEN_PATH) {
        Ok(text) if !text.trim().is_empty() => text.trim().to_owned(),
        Ok(_) => {
            eprintln!("myvm-agent: {TOKEN_PATH} is empty");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("myvm-agent: cannot read {TOKEN_PATH}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match TcpListener::bind((LISTEN_HOST, port)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("myvm-agent: cannot listen on {LISTEN_HOST}:{port}: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("myvm-agent {VERSION} listening on {LISTEN_HOST}:{port}");
    server::serve(listener, Arc::new(App::new(token, Arc::new(SystemHost::desktop()))));
    ExitCode::SUCCESS
}
