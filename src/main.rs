//! `paygate`: pay to a client's address to open a NextDNS time window.

mod config;
mod credit;
mod http;
mod ledger;
mod nextdns;
mod onchain;
mod sitegen;
mod watcher;

use actix_web::HttpServer;
use anyhow::{bail, Context, Result};
use log::{info, warn};
use std::path::Path;
use std::sync::Arc;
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
    serve(config)
}

/// Generates the site, starts the watcher in the background and serves HTTP.
fn serve(config: config::Config) -> Result<ExitCode> {
    // The key stays in the environment; the message does not repeat any value.
    let key = std::env::var("NEXTDNS_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty());
    if key.is_none() && !config.nextdns.dry_run {
        bail!("NEXTDNS_API_KEY is not set (put it in the service environment, or set nextdns.dry_run)");
    }
    sitegen::generate(&config, &config.site_dir)?;
    let ledger = Arc::new(ledger::Ledger::open(&config.db_path)?);
    let listen = config.listen.clone();
    let cfg = Arc::new(config);

    let dns = Arc::new(nextdns::NextDns::new(
        key.unwrap_or_default(),
        cfg.nextdns.profile.clone(),
        nextdns::BASE_URL.into(),
        cfg.nextdns.dry_run,
    ));
    let chain = Arc::new(onchain::Esplora::new(&cfg.chain.esplora_url));
    let watcher = watcher::Watcher::new(cfg.clone(), chain, ledger.clone(), dns);

    actix_web::rt::System::new().block_on(async move {
        // A watcher that panics (or ends) must not leave a server that takes no payments:
        // exit non-zero so that systemd restarts us and the start-up pass closes what is
        // expired. Ordinary errors inside a tick are only logged by the watcher itself.
        let task = actix_web::rt::spawn(watcher.run());
        actix_web::rt::spawn(async move {
            match task.await {
                Ok(()) => log::error!("watcher stopped unexpectedly"),
                Err(e) => log::error!("watcher stopped: {e}"),
            }
            std::process::exit(1);
        });

        let (app_ledger, app_cfg) = (ledger.clone(), cfg.clone());
        let mut server =
            HttpServer::new(move || http::app(app_ledger.clone(), app_cfg.clone()));
        server = server
            .bind(&listen)
            .with_context(|| format!("cannot listen on {listen}"))?;
        server = match extra_port_80(&listen) {
            Some(listener) => server.listen(listener)?,
            None => server,
        };
        info!("listening on {listen}");
        server.run().await?;
        Ok(ExitCode::SUCCESS)
    })
}

/// The gate page must come up on plain `http://<domain>/`, so port 80 is tried as well.
/// Failure (no privilege, port taken) is a warning only.
fn extra_port_80(listen: &str) -> Option<std::net::TcpListener> {
    if listen.parse::<std::net::SocketAddr>().is_ok_and(|a| a.port() == 80 && a.ip().is_unspecified()) {
        return None;
    }
    match std::net::TcpListener::bind("0.0.0.0:80") {
        Ok(listener) => Some(listener),
        Err(e) => {
            warn!("not listening on 0.0.0.0:80 ({e}); gate pages need port 80 on {listen}'s host");
            None
        }
    }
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
    let mut warnings = nextdns::scope_warnings(&profiles, profile);
    warnings.extend(runtime.block_on(dns.profile_warnings(config))?);
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    Ok(if warnings.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}
