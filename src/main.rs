// Consumed by later tasks; drop the allow once sitegen, watcher and http use it.
mod ca;
#[allow(dead_code)]
mod config;
#[allow(dead_code)]
mod credit;
mod http;
#[allow(dead_code)]
mod ledger;
#[allow(dead_code)]
mod nextdns;
#[allow(dead_code)]
mod onchain;
mod sitegen;
mod tasker;
mod tick;
mod tls;
#[allow(dead_code)]
mod watcher;

use std::path::PathBuf;

use config::Config;

fn usage() -> ! {
    eprintln!("usage: paygate gen | serve | check-nextdns | tick | ca init | ca export | tasker --slug S --apps a,b [--config paygate.toml] [--db path]");
    std::process::exit(64);
}

/// (command, config path, optional `--db` override of `db_path`).
fn parse_args(args: &[String]) -> Option<(String, PathBuf, Option<PathBuf>)> {
    let mut cmd = args.first()?.clone();
    let mut skip = 1;
    if cmd == "ca" {
        cmd = format!("ca {}", args.get(1)?);
        skip = 2;
    }
    let mut path = PathBuf::from("paygate.toml");
    let mut db = None;
    let mut rest = args[skip..].iter();
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--config" => path = PathBuf::from(rest.next()?),
            "--db" => db = Some(PathBuf::from(rest.next()?)),
            "--slug" | "--apps" if cmd == "tasker" => {
                rest.next()?;
            }
            _ => return None,
        }
    }
    Some((cmd, path, db))
}

async fn check_nextdns(cfg: &Config) -> i32 {
    let key = match Config::nextdns_api_key(&|k| std::env::var(k).ok()) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let nd = nextdns::NextDns::new(
        key,
        cfg.nextdns.profile.clone(),
        "https://api.nextdns.io".into(),
        false,
    );
    let profiles = match nd.profiles().await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e:#}");
            return 1;
        }
    };
    for (id, name, role) in &profiles {
        println!("{id}\t{name}\t{role}");
    }
    let mut code = 0;
    if profiles.iter().any(|(id, _, _)| id != &cfg.nextdns.profile) {
        eprintln!(
            "WARNING: the key can see profiles other than {}",
            cfg.nextdns.profile
        );
        code = 2;
    }
    match profiles
        .iter()
        .find(|(id, _, _)| id == &cfg.nextdns.profile)
    {
        Some((_, _, role)) if role == "owner" || role == "editor" => {}
        Some((_, _, role)) => {
            eprintln!(
                "WARNING: role on profile {} is '{role}', expected owner or editor",
                cfg.nextdns.profile
            );
            code = 2;
        }
        None => {
            eprintln!(
                "WARNING: profile {} not visible to this key",
                cfg.nextdns.profile
            );
            code = 2;
        }
    }
    code
}

/// One watcher pass for scheduled runs. Output is counts and error classes only
/// (the logs of a public repo); no logger is installed for this command.
async fn tick(cfg: Config) -> i32 {
    use std::sync::Arc;
    let key = match Config::nextdns_api_key(&|k| std::env::var(k).ok()) {
        Ok(k) => k,
        Err(_) => {
            println!("error kind=config");
            return 1;
        }
    };
    let ledger = match ledger::Ledger::open(&cfg.db_path) {
        Ok(l) => Arc::new(l),
        Err(_) => {
            println!("error kind=ledger");
            return 1;
        }
    };
    let nd = Arc::new(nextdns::NextDns::new(
        key,
        cfg.nextdns.profile.clone(),
        "https://api.nextdns.io".into(),
        cfg.nextdns.dry_run,
    ));
    let chain: Arc<dyn onchain::ChainSource> =
        Arc::new(onchain::Esplora::new(&cfg.chain.esplora_url));
    tick::run(
        Arc::new(cfg),
        chain,
        ledger,
        nd,
        chrono::Utc::now(),
        &mut std::io::stdout(),
    )
    .await
}

async fn serve(cfg: Config) -> i32 {
    use std::sync::Arc;
    let key = match Config::nextdns_api_key(&|k| std::env::var(k).ok()) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let cfg = Arc::new(cfg);
    let ledger = match ledger::Ledger::open(&cfg.db_path) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            eprintln!("error: {e:#}");
            return 1;
        }
    };
    if let Err(e) = sitegen::generate(&cfg, &cfg.site_dir) {
        eprintln!("error: {e:#}");
        return 1;
    }
    let nd = Arc::new(nextdns::NextDns::new(
        key,
        cfg.nextdns.profile.clone(),
        "https://api.nextdns.io".into(),
        cfg.nextdns.dry_run,
    ));
    // The watcher only reconciles on changes; align NextDNS with the DB once at startup.
    let now = chrono::Utc::now();
    let open: Vec<String> = cfg
        .clients
        .iter()
        .filter(|c| ledger.status(&c.slug, now).map(|s| s.open).unwrap_or(false))
        .map(|c| c.slug.clone())
        .collect();
    nd.ensure_closed_on_start(&cfg, &open).await;
    let chain: Arc<dyn onchain::ChainSource> =
        Arc::new(onchain::Esplora::new(&cfg.chain.esplora_url));
    let watcher = watcher::Watcher::new(cfg.clone(), chain, ledger.clone(), nd);
    tokio::spawn(watcher.run());

    let (l, c) = (ledger.clone(), cfg.clone());
    let mut server = actix_web::HttpServer::new(move || http::app(l.clone(), c.clone()));
    server = match server.bind(&cfg.listen) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot listen on {}: {e}", cfg.listen);
            return 1;
        }
    };
    // Gated domains resolve to the gate on port 80; may need privileges.
    // Bound to the gate IPs only (not every interface) unless nextdns.gate_bind says otherwise.
    let gate_binds = cfg.gate_bind_ips();
    for ip in &gate_binds {
        match std::net::TcpListener::bind((*ip, 80)) {
            Ok(l80) => match server.listen(l80) {
                Ok(s) => server = s,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            Err(e) => {
                eprintln!("error: cannot listen on {ip}:80: {e} (gated domains need port 80; set nextdns.gate_bind)");
                return 1;
            }
        }
    }
    // HTTPS on 443 with certificates from the local CA; skipped when no CA exists.
    if ca::export(&cfg.ca_dir).exists() {
        let domains: Vec<String> = cfg.clients.iter().flat_map(|c| c.domains.clone()).collect();
        match tls::Resolver::new(&cfg.ca_dir, domains) {
            Ok(r) => {
                let tls_cfg = tls::server_config(Arc::new(r));
                for ip in &gate_binds {
                    server = match server.bind_rustls_0_23((*ip, 443), tls_cfg.clone()) {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("error: cannot listen on {ip}:443: {e}");
                            return 1;
                        }
                    };
                }
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                return 1;
            }
        }
    } else {
        log::warn!(
            "{} not found: HTTPS (443) disabled; run `paygate ca init` to enable it",
            ca::export(&cfg.ca_dir).display()
        );
    }
    match server.run().await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, path, db)) = parse_args(&args) else {
        usage()
    };
    // `tick` runs in public CI logs: watcher log lines carry slugs and domains, so no logger.
    if cmd != "tick" {
        env_logger::init();
    }
    if !matches!(
        cmd.as_str(),
        "gen" | "serve" | "check-nextdns" | "tick" | "ca init" | "ca export" | "tasker"
    ) {
        usage();
    }
    let mut cfg = match Config::load(&path) {
        Ok(c) => c,
        Err(e) => {
            // The config error can quote values; keep it generic for `tick`.
            if cmd == "tick" {
                println!("error kind=config");
            } else {
                eprintln!("error: {e:#}");
            }
            std::process::exit(1);
        }
    };
    if let Some(db) = db {
        cfg.db_path = db;
    }
    if cmd == "tick" {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        std::process::exit(rt.block_on(tick(cfg)));
    }
    if cmd == "check-nextdns" {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        std::process::exit(rt.block_on(check_nextdns(&cfg)));
    }
    if cmd == "ca init" {
        let domains: Vec<String> = cfg.clients.iter().flat_map(|c| c.domains.clone()).collect();
        match ca::init(&cfg.ca_dir, &domains) {
            Ok(()) => {
                println!(
                    "CA written to {} (ca.key stays on this machine)",
                    cfg.ca_dir.display()
                );
                println!(
                    "install {} on your devices",
                    ca::export(&cfg.ca_dir).display()
                );
                if let Ok(fp) = ca::fingerprint(&cfg.ca_dir) {
                    println!("SHA-256 fingerprint: {fp}");
                }
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                std::process::exit(1);
            }
        }
    }
    if cmd == "ca export" {
        let p = ca::export(&cfg.ca_dir);
        if !p.exists() {
            eprintln!("error: {} missing; run paygate ca init", p.display());
            std::process::exit(1);
        }
        println!("{}", p.display());
        if let Ok(fp) = ca::fingerprint(&cfg.ca_dir) {
            eprintln!("SHA-256 fingerprint: {fp}");
        }
        std::process::exit(0);
    }
    if cmd == "tasker" {
        let flag = |name: &str| {
            args.iter()
                .position(|a| a == name)
                .and_then(|i| args.get(i + 1))
                .cloned()
        };
        let (Some(slug), Some(apps)) = (flag("--slug"), flag("--apps")) else {
            usage()
        };
        if !cfg.clients.iter().any(|c| c.slug == slug) {
            eprintln!("error: unknown slug {slug}");
            std::process::exit(1);
        }
        let apps: Vec<String> = apps
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(String::from)
            .collect();
        print!(
            "{}",
            tasker::project_xml(
                &http::status_url(&cfg, &slug),
                &http::page_url(&cfg, &slug),
                &apps
            )
        );
        std::process::exit(0);
    }
    if cmd == "gen" {
        match sitegen::generate(&cfg, &cfg.site_dir) {
            Ok(()) => {
                println!("site written to {}", cfg.site_dir.display());
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                std::process::exit(1);
            }
        }
    }
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    std::process::exit(rt.block_on(serve(cfg)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_db_override() {
        let (cmd, cfg, db) =
            parse_args(&v(&["tick", "--config", "c.toml", "--db", "x/p.db"])).unwrap();
        assert_eq!(cmd, "tick");
        assert_eq!(cfg, PathBuf::from("c.toml"));
        assert_eq!(db, Some(PathBuf::from("x/p.db")));
        assert_eq!(parse_args(&v(&["tick"])).unwrap().2, None);
        assert!(parse_args(&v(&["tick", "--db"])).is_none());
    }
}
