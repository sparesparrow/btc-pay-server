//! `paygate`: pay to a client's address to open a NextDNS time window.

// Later tasks consume these; drop the `allow`s once `serve` is wired up.
#[allow(dead_code)]
mod config;
#[allow(dead_code)]
mod credit;
#[allow(dead_code)]
mod ledger;
#[allow(dead_code)]
mod onchain;

use anyhow::{bail, Result};
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: paygate <gen|serve|check-nextdns> [--config paygate.toml]";

fn main() -> ExitCode {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("paygate: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<()> {
    let (command, config_path) = match args {
        [command] => (command.as_str(), "paygate.toml"),
        [command, flag, path] if flag == "--config" => (command.as_str(), path.as_str()),
        _ => bail!(USAGE),
    };
    if !matches!(command, "gen" | "serve" | "check-nextdns") {
        bail!(USAGE);
    }
    config::Config::load(Path::new(config_path))?;
    bail!("command `{command}` is not implemented yet")
}
