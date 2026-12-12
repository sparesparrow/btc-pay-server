//! `paygate`: pay to a client's address to open a NextDNS time window.

// Later tasks consume these; drop the `allow`s once `serve` is wired up.
#[allow(dead_code)]
mod config;
#[allow(dead_code)]
mod credit;
#[allow(dead_code)]
mod ledger;
#[allow(dead_code)]
mod nextdns;
#[allow(dead_code)]
mod onchain;
#[allow(dead_code)]
mod sitegen;
#[allow(dead_code)]
mod watcher;

use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: paygate <gen|serve|check-nextdns> [--config paygate.toml]";

fn main() -> ExitCode {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("paygate: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<ExitCode> {
    let (command, config_path) = match args {
        [command] => (command.as_str(), "paygate.toml"),
        [command, flag, path] if flag == "--config" => (command.as_str(), path.as_str()),
        _ => bail!(USAGE),
    };
    if !matches!(command, "gen" | "serve" | "check-nextdns") {
        bail!(USAGE);
    }
    let config = config::Config::load(Path::new(config_path))?;
    if command == "check-nextdns" {
        return check_nextdns(&config);
    }
    if command == "gen" {
        sitegen::generate(&config, &config.site_dir)?;
        println!("site written to {}", config.site_dir.display());
        return Ok(ExitCode::SUCCESS);
    }
    bail!("command `{command}` is not implemented yet")
}

/// Lists what the API key can see; exit code 2 when that is not what it should be.
fn check_nextdns(config: &config::Config) -> Result<ExitCode> {
    let key = std::env::var("NEXTDNS_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .context("NEXTDNS_API_KEY is not set")?;
    let profile = &config.nextdns.profile;
    let dns = nextdns::NextDns::new(
        key,
        profile.clone(),
        nextdns::BASE_URL.into(),
        config.nextdns.dry_run,
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let profiles = runtime.block_on(dns.profiles())?;
    for (id, name, role) in &profiles {
        println!("{id}\t{role}\t{name}");
    }
    let warnings = nextdns::scope_warnings(&profiles, profile);
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    Ok(if warnings.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}
