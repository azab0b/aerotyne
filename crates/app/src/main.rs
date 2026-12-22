//! `aerotyne`: one binary for the resident app, its command line and its popup.
//!
//! A click in the taskbar runs this binary again. That second process must be nearly free, so
//! `main` parses arguments, hands the request to the running instance over a unix socket and
//! exits, before tokio, Slint or anything audio related is touched.
mod autostart;
mod cli;
mod client;
mod demo;
mod doctor;
mod icon;
mod instance;
mod ipc;
mod logger;
mod notices;
mod resident;
mod tray;

use cli::Action;
use instance::{Endpoint, Role};
use ipc::Request;
use std::process::ExitCode;

/// The action was understood but did not work.
pub const EXIT_FAILED: u8 = 1;
/// Bad command line.
pub const EXIT_USAGE: u8 = 2;
/// The action needs a running instance and there is none.
pub const EXIT_NOT_RUNNING: u8 = 3;

pub const APP_ID: &str = "io.github.azab0b.aerotyne";

fn main() -> ExitCode {
    let args = match cli::parse(std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned())) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("aerotyne: {e}\nTry 'aerotyne --help'.");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match run(args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("aerotyne: {e:#}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}

fn run(args: cli::Args) -> anyhow::Result<u8> {
    let (request, visible) = match args.action {
        Action::Help => {
            print!("{}", cli::HELP);
            return Ok(0);
        }
        Action::Version => {
            println!("aerotyne {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        Action::PopupChild => return popup::run().map(|()| 0),
        Action::Doctor => return doctor::run(args.demo),
        Action::Open => (Some(Request::Show { token: activation_token() }), true),
        Action::Toggle => (Some(Request::Toggle { token: activation_token() }), true),
        Action::Hidden => (None, false),
        action => return client::run(action, &Endpoint::new(args.demo)?),
    };

    match instance::claim(&Endpoint::new(args.demo)?)? {
        // Autostart while already running: nothing to do, and nothing to pop up.
        Role::Client(stream) => match request {
            Some(request) => client::send(stream, &request).map(|()| 0),
            None => Ok(0),
        },
        Role::Resident(instance) => {
            resident::run(instance, resident::Options { visible, demo: args.demo, headless: args.headless })
        }
    }
}

/// What the launcher gives us so the window may take focus on Wayland.
fn activation_token() -> Option<String> {
    ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|t| !t.is_empty())
}
