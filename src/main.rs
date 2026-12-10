// Consumed by later tasks; drop the allow once sitegen, watcher and http use it.
#[allow(dead_code)]
mod config;
#[allow(dead_code)]
mod credit;
#[allow(dead_code)]
mod ledger;
#[allow(dead_code)]
mod onchain;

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

fn main() {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, path)) = parse_args(&args) else { usage() };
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
    eprintln!(
        "paygate {cmd}: config ok ({} client(s)); command not implemented yet",
        cfg.clients.len()
    );
    std::process::exit(1);
}
