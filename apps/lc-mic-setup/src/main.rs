//! `lc-mic-setup` binary: see the library documentation.

#[cfg(windows)]
mod win;

use lc_mic_setup::cli::{parse_args, Exit, USAGE};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let exit = match parse_args(&args) {
        Ok(command) => run(&command),
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            Exit::Usage
        }
    };
    std::process::exit(exit.code());
}

#[cfg(windows)]
fn run(command: &lc_mic_setup::cli::Command) -> Exit {
    win::run(command)
}

#[cfg(not(windows))]
fn run(_command: &lc_mic_setup::cli::Command) -> Exit {
    eprintln!("lc-mic-setup only runs on Windows");
    Exit::Usage
}
