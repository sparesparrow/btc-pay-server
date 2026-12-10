// Consumed by later tasks; drop the allow once sitegen, watcher and http use it.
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
mod watcher;
mod sitegen;
mod http;

use std::path::PathBuf;

use config::Config;

fn usage() -> ! {
    eprintln!("usage: paygate gen | serve | check-nextdns [--config paygate.toml]");
    std::process::exit(64);
}

fn parse_args(args: &[String]) -> Option<(String, PathBuf)> {
    let cmd = args.first()?.clone();
    let mut path = PathBuf::from("paygate.toml");
    let mut rest = args[1..].iter();
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--config" => path = PathBuf::from(rest.next()?),
            _ => return None,
        }
    }
    Some((cmd, path))
}

async fn check_nextdns(cfg: &Config) -> i32 {
    let Ok(key) = std::env::var("NEXTDNS_API_KEY") else {
        eprintln!("error: NEXTDNS_API_KEY is not set");
        return 1;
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

async fn serve(cfg: Config) -> i32 {
    use std::sync::Arc;
    let Ok(key) = std::env::var("NEXTDNS_API_KEY") else {
        eprintln!("error: NEXTDNS_API_KEY is not set");
        return 1;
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
    let chain: Arc<dyn onchain::ChainSource> = Arc::new(onchain::Esplora::new(&cfg.chain.esplora_url));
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
    match std::net::TcpListener::bind("0.0.0.0:80") {
        Ok(l80) => match server.listen(l80) {
            Ok(s) => server = s,
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        },
        Err(e) => {
            eprintln!("error: cannot listen on 0.0.0.0:80: {e} (gated domains need port 80)");
            return 1;
        }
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
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, path)) = parse_args(&args) else {
        usage()
    };
    if !matches!(cmd.as_str(), "gen" | "serve" | "check-nextdns") {
        usage();
    }
    let cfg = match Config::load(&path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    };
    if cmd == "check-nextdns" {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        std::process::exit(rt.block_on(check_nextdns(&cfg)));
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
