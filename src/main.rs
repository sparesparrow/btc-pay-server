mod config;
mod credit;
mod ledger;
mod nextdns;
mod onchain;

use anyhow::{bail, Result};
use config::Config;
use std::path::PathBuf;

#[derive(Debug, PartialEq)]
enum Cmd {
    Gen,
    Serve,
    CheckNextdns,
}

/// `paygate gen | serve | check-nextdns [--config PATH]`; PATH defaults to $PAYGATE_CONFIG, then paygate.toml.
fn parse_args(args: &[String], env: config::Env) -> Result<(Cmd, PathBuf)> {
    let mut it = args.iter();
    let cmd = match it.next().map(String::as_str) {
        Some("gen") => Cmd::Gen,
        Some("serve") => Cmd::Serve,
        Some("check-nextdns") => Cmd::CheckNextdns,
        _ => bail!("usage: paygate gen | serve | check-nextdns [--config PATH]"),
    };
    let mut path = env("PAYGATE_CONFIG").unwrap_or_else(|| "paygate.toml".into());
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => path = it.next().ok_or_else(|| anyhow::anyhow!("--config needs a path"))?.clone(),
            other => bail!("unknown argument {other}"),
        }
    }
    Ok((cmd, path.into()))
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    let env = |k: &str| std::env::var(k).ok();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, path) = parse_args(&args, &env)?;
    let cfg = Config::load(&path)?;
    match cmd {
        Cmd::Gen => bail!("gen: not implemented yet (plan task 6)"),
        Cmd::CheckNextdns => {
            let key = Config::nextdns_api_key(&env)?;
            let nd = nextdns::NextDns::new(key, cfg.nextdns.profile.clone(), "https://api.nextdns.io".into(), false);
            let (lines, ok) = nextdns::check_report(&nd.profiles().await?, &cfg.nextdns.profile);
            lines.iter().for_each(|l| println!("{l}"));
            if !ok {
                std::process::exit(2);
            }
            Ok(())
        }
        Cmd::Serve => {
            Config::nextdns_api_key(&env)?; // fail fast, before any network or port use
            bail!("serve: not implemented yet ({} clients loaded)", cfg.clients.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn s(v: &[&str]) -> Vec<String> { v.iter().map(|x| x.to_string()).collect() }

    #[test]
    fn config_path_precedence_flag_then_env_then_default() {
        let none = |_: &str| None;
        assert_eq!(parse_args(&s(&["serve"]), &none).unwrap(), (Cmd::Serve, "paygate.toml".into()));
        let envp = |k: &str| (k == "PAYGATE_CONFIG").then(|| "/etc/paygate.toml".to_string());
        assert_eq!(parse_args(&s(&["gen"]), &envp).unwrap().1, PathBuf::from("/etc/paygate.toml"));
        assert_eq!(parse_args(&s(&["check-nextdns", "--config", "x.toml"]), &envp).unwrap().1, PathBuf::from("x.toml"));
    }
    #[test]
    fn rejects_unknown_command_or_argument() {
        let none = |_: &str| None;
        assert!(parse_args(&s(&[]), &none).is_err());
        assert!(parse_args(&s(&["frobnicate"]), &none).is_err());
        assert!(parse_args(&s(&["serve", "--bogus"]), &none).is_err());
        assert!(parse_args(&s(&["serve", "--config"]), &none).is_err());
    }
}
