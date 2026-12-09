//! krunmon runs a Podman container in a libkrun microVM and monitors it. It
//! plays the role that conmon has on Linux, and follows its command line, exit
//! files and log format where they fit.
//!
//! It is two processes: the monitor, and the VMM that the monitor starts as a
//! child once Podman asks to start the container. libkrun ends the process
//! that runs a VM whenever the guest does, so a monitor in the same process
//! could not report how the container ended. `krunmon exec` is a third one,
//! for each command that Podman runs in the container.

mod cli;
mod ctl;
mod exec;
mod fdpass;
mod fifo;
mod io;
mod log;
mod monitor;
mod network;
mod protocol;
mod util;
mod vmm;

use std::process::exit;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => println!("krunmon version {}", env!("CARGO_PKG_VERSION")),
        Some("ctl") => exit(ctl::run(&args[1..])),
        Some("exec") => exit(exec::run(&args[1..])),
        Some("vmm") => {
            if let Err(e) = vmm::run(&args[1..]) {
                eprintln!("krunmon: {e}");
                exit(1);
            }
        }
        _ => {
            let cfg = match cli::parse(args) {
                Ok(cfg) => cfg,
                Err(e) => {
                    eprintln!("krunmon: {e}");
                    exit(2);
                }
            };
            exit(monitor::run(cfg));
        }
    }
}
