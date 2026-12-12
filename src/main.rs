//! `paygate`: pay to a client's address to open a NextDNS time window.

mod ca;
mod config;
mod credit;
mod http;
mod ledger;
mod nextdns;
mod onchain;
mod sitegen;
mod tasker;
mod tls;
mod watcher;

use actix_web::HttpServer;
use anyhow::{bail, ensure, Context, Result};
use log::{info, warn};
use std::path::Path;
use std::sync::Arc;
use std::process::ExitCode;

const USAGE: &str = "usage: paygate <gen|serve|check-nextdns> [--config paygate.toml]\n       paygate ca <init|export|fingerprint> [--dir DIR] [--config paygate.toml] [--force]\n       paygate tasker --slug SLUG --apps PKG[,PKG...] [--config paygate.toml] [--out FILE]";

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
    if args.first().is_some_and(|a| a == "ca") {
        return ca_command(&args[1..]);
    }
    if args.first().is_some_and(|a| a == "tasker") {
        return tasker_command(&args[1..]);
    }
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

/// `paygate ca init|export|fingerprint`: the local CA for the https replacement page.
fn ca_command(args: &[String]) -> Result<ExitCode> {
    let Some((action, mut rest)) = args.split_first().map(|(a, r)| (a.as_str(), r)) else {
        bail!(USAGE);
    };
    let (mut dir, mut config_path, mut force) = (None, "paygate.toml", false);
    while let Some((flag, tail)) = rest.split_first() {
        rest = tail;
        match flag.as_str() {
            "--force" => force = true,
            "--dir" | "--config" => {
                let Some((value, tail)) = rest.split_first() else {
                    bail!(USAGE);
                };
                rest = tail;
                if flag == "--dir" {
                    dir = Some(std::path::PathBuf::from(value));
                } else {
                    config_path = value;
                }
            }
            _ => bail!(USAGE),
        }
    }
    if !matches!(action, "init" | "export" | "fingerprint") || (force && action != "init") {
        bail!(USAGE);
    }
    // export and fingerprint only read ca.crt: with --dir they need no configuration.
    let config = if action == "init" || dir.is_none() {
        Some(config::Config::load(Path::new(config_path))?)
    } else {
        None
    };
    let dir = match (&dir, &config) {
        (Some(dir), _) => dir.clone(),
        (None, Some(config)) => config.tls_dir.clone(),
        (None, None) => unreachable!("a missing --dir loads the config"),
    };
    match action {
        "init" => {
            let config = config.as_ref().expect("init loads the config");
            let domains: Vec<String> =
                config.clients.iter().flat_map(|c| c.domains.clone()).collect();
            if force {
                ca::init_with(&dir, &domains, true)?;
            } else {
                ca::init(&dir, &domains)?;
            }
            println!("CA written to {} (int.key stays on this machine; the root key was never written)", dir.display());
            println!("SHA-256 {}", ca::fingerprint(&dir)?);
            println!("Install {} on the devices, compare the fingerprint there.", ca::export(&dir).display());
        }
        "export" => {
            let path = ca::export(&dir);
            ensure!(path.exists(), "{} does not exist (run `paygate ca init`)", path.display());
            println!("{}", path.display());
        }
        _ => println!("{}", ca::fingerprint(&dir)?),
    }
    Ok(ExitCode::SUCCESS)
}

/// `paygate tasker --slug SLUG --apps a,b [--config paygate.toml] [--out FILE]`: the Tasker
/// project of variant C. Without --out it writes deploy/tasker/Paygate.prj.xml, and only for paygate.example.toml.
fn tasker_command(args: &[String]) -> Result<ExitCode> {
    let (mut slug, mut apps, mut config_path) = (None, None, "paygate.toml");
    let mut out = None;
    let mut rest = args;
    while let Some((flag, tail)) = rest.split_first() {
        let Some((value, tail)) = tail.split_first() else {
            bail!(USAGE);
        };
        rest = tail;
        match flag.as_str() {
            "--slug" => slug = Some(value.as_str()),
            "--apps" => apps = Some(value.as_str()),
            "--config" => config_path = value.as_str(),
            "--out" => out = Some(std::path::PathBuf::from(value)),
            _ => bail!(USAGE),
        }
    }
    let slug = slug.context("tasker needs --slug")?;
    let apps = apps.context("tasker needs --apps (comma-separated package names)")?;
    let out = tasker_out(config_path, out)?;
    let config = config::Config::load(Path::new(config_path))?;
    let apps: Vec<String> = apps.split(',').map(str::to_string).collect();
    let xml = tasker::project_for_client(&config, slug, &apps)?;
    if let Some(dir) = out.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    std::fs::write(&out, xml).with_context(|| format!("cannot write {}", out.display()))?;
    println!("tasker project written to {}", out.display());
    Ok(ExitCode::SUCCESS)
}

/// Where the Tasker project goes. `deploy/tasker/Paygate.prj.xml` is tracked and built from
/// `paygate.example.toml`; a real configuration (real slug and domains) must not end up in it.
fn tasker_out(config_path: &str, out: Option<std::path::PathBuf>) -> Result<std::path::PathBuf> {
    if let Some(out) = out {
        return Ok(out);
    }
    let is_example = Path::new(config_path).file_name().is_some_and(|n| n == "paygate.example.toml");
    ensure!(
        is_example,
        "refusing to write the project of {config_path} into the tracked sample \
         deploy/tasker/Paygate.prj.xml; pass --out FILE (outside the repository)"
    );
    Ok(std::path::PathBuf::from("deploy/tasker/Paygate.prj.xml"))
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
    let all_domains: Vec<String> = cfg.clients.iter().flat_map(|c| c.domains.clone()).collect();
    let tls_config = tls::load_server_config(&cfg.tls_dir, &all_domains);

    let dns = Arc::new(nextdns::NextDns::new(
        key.unwrap_or_default(),
        cfg.nextdns.profile.clone(),
        nextdns::BASE_URL.into(),
        cfg.nextdns.dry_run,
    ).with_ledger(ledger.clone()));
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
        if let Some(tls_config) = tls_config {
            // A failed bind (no privilege, port taken) must not stop the http side.
            match std::net::TcpListener::bind("0.0.0.0:443").and_then(prepare_listener) {
                Ok(listener) => {
                    server = server
                        .listen_rustls_0_23(listener, (*tls_config).clone())
                        .context("cannot serve https on 0.0.0.0:443")?;
                    info!("https on 0.0.0.0:443");
                }
                Err(e) => warn!("not listening on 0.0.0.0:443 ({e}); https replacement page is off"),
            }
        }
        info!("listening on {listen}");
        server.run().await?;
        Ok(ExitCode::SUCCESS)
    })
}

/// A listener handed to actix must be non-blocking and have a readable address; any
/// failure here is reported to the caller, which skips that port instead of stopping.
fn prepare_listener(listener: std::net::TcpListener) -> std::io::Result<std::net::TcpListener> {
    listener.set_nonblocking(true)?;
    listener.local_addr()?;
    Ok(listener)
}

/// The gate page must come up on plain `http://<domain>/`, so port 80 is tried as well.
/// Failure (no privilege, port taken) is a warning only.
fn extra_port_80(listen: &str) -> Option<std::net::TcpListener> {
    if listen.parse::<std::net::SocketAddr>().is_ok_and(|a| a.port() == 80 && a.ip().is_unspecified()) {
        return None;
    }
    match std::net::TcpListener::bind("0.0.0.0:80").and_then(prepare_listener) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_listener_is_nonblocking_and_has_an_address() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listener = prepare_listener(listener).unwrap();
        assert!(listener.local_addr().unwrap().port() != 0);
        // A blocking listener would hang here; a non-blocking one reports WouldBlock.
        let err = listener.accept().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn tasker_default_output_is_only_for_the_example_config() {
        use std::path::PathBuf;
        let sample = PathBuf::from("deploy/tasker/Paygate.prj.xml");
        assert_eq!(tasker_out("paygate.example.toml", None).unwrap(), sample);
        assert_eq!(tasker_out("./some/dir/paygate.example.toml", None).unwrap(), sample);
        let err = tasker_out("/etc/paygate/paygate.toml", None).unwrap_err().to_string();
        assert!(err.contains("--out"), "{err}");
        let own = PathBuf::from("/tmp/mine.xml");
        assert_eq!(tasker_out("paygate.toml", Some(own.clone())).unwrap(), own);
    }

    #[test]
    fn ca_export_and_fingerprint_with_dir_do_not_load_the_config() {
        let dir = tempfile::tempdir().unwrap();
        ca::init(dir.path(), &["youtube.com".to_string()]).unwrap();
        let (d, missing) = (dir.path().to_str().unwrap(), "/nonexistent/paygate.toml");
        for action in ["export", "fingerprint"] {
            let args = strings(&[action, "--dir", d, "--config", missing]);
            ca_command(&args).unwrap_or_else(|e| panic!("{action}: {e:#}"));
        }
        // init needs the client domains, and so does a missing --dir.
        assert!(ca_command(&strings(&["init", "--dir", d, "--config", missing])).is_err());
        assert!(ca_command(&strings(&["fingerprint", "--config", missing])).is_err());
    }
}
