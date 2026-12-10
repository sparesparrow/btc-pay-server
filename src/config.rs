#![allow(dead_code)] // fields are consumed by later plan tasks (watcher, generator, server)
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "d_listen")]
    pub listen: String,
    #[serde(default = "d_site")]
    pub site_dir: PathBuf,
    #[serde(default = "d_db")]
    pub db_path: PathBuf,
    #[serde(default)]
    pub public_status_url: Option<String>,
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    pub chain: ChainConfig,
    pub nextdns: NextDnsConfig,
    #[serde(default)]
    pub clients: Vec<Client>,
}
#[derive(Debug, Clone, Deserialize)]
pub struct ChainConfig {
    pub network: String,
    #[serde(default = "d_esplora")]
    pub esplora_url: String,
    #[serde(default)]
    pub min_confirmations: u32,
    #[serde(default = "d_poll")]
    pub poll_seconds: u64,
}
#[derive(Debug, Clone, Deserialize)]
pub struct NextDnsConfig {
    #[serde(default = "d_profile")]
    pub profile: String,
    /// LAN or Tailscale IP of the machine running the gate.
    pub gate_ip: IpAddr,
    #[serde(default)]
    pub dry_run: bool,
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    RewriteToGate,
    DenylistPause,
}
#[derive(Debug, Clone, Deserialize)]
pub struct Link {
    pub title: String,
    pub url: String,
}
#[derive(Debug, Clone, Deserialize)]
pub struct Client {
    pub slug: String,
    pub label: String,
    pub address: String,
    pub domains: Vec<String>,
    #[serde(default)]
    pub mode: Mode,
    pub price_sats_per_hour: u64,
    pub min_sats: u64,
    #[serde(default)]
    pub links: Vec<Link>,
    #[serde(default)]
    pub webhook: Option<String>,
}

fn d_listen() -> String { "0.0.0.0:8080".into() }
fn d_site() -> PathBuf { "site".into() }
fn d_db() -> PathBuf { "paygate.db".into() }
fn d_esplora() -> String { "https://mempool.space/api".into() }
fn d_poll() -> u64 { 30 }
fn d_profile() -> String { "e5837e".into() }

/// Environment lookup, injectable so tests never touch the process environment.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn normalize_domain(d: &str) -> String {
    d.trim().trim_end_matches('.').to_ascii_lowercase()
}

const B58: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

fn looks_private(s: &str) -> bool {
    let t = s.trim();
    let all_b58 = t.chars().all(|c| B58.contains(c));
    let wif = all_b58 && ((t.len() == 51 && t.starts_with(['5', '9'])) || (t.len() == 52 && t.starts_with(['K', 'L', 'c'])));
    let ext = ["xprv", "yprv", "zprv", "tprv", "uprv", "vprv"].iter().any(|p| t.starts_with(p));
    let words = t.split_whitespace().count() >= 12 && t.split_whitespace().all(|w| w.chars().all(|c| c.is_ascii_lowercase()));
    wif || ext || words
}

fn scan_private(v: &toml::Value) -> bool {
    match v {
        toml::Value::String(s) => looks_private(s),
        toml::Value::Array(a) => a.iter().any(scan_private),
        toml::Value::Table(t) => t.values().any(scan_private),
        _ => false,
    }
}

impl Config {
    /// Path from `--config`, else `PAYGATE_CONFIG`, else `paygate.toml`.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("cannot read config {}", path.display()))?;
        Self::from_toml(&text, &|k| std::env::var(k).ok())
    }

    pub fn from_toml(text: &str, env: Env) -> Result<Self> {
        let raw: toml::Value = toml::from_str(text).context("invalid config")?;
        if scan_private(&raw) {
            bail!("config contains what looks like PRIVATE key material (WIF/xprv/seed); the server only ever needs public addresses");
        }
        if raw.get("nextdns").and_then(|n| n.get("api_key")).is_some() {
            bail!("the NextDNS API key must not be in the config file; set NEXTDNS_API_KEY in the environment");
        }
        let mut cfg: Config = raw.try_into().context("invalid config")?;
        if let Some(l) = env("PAYGATE_LISTEN").filter(|v| !v.trim().is_empty()) {
            cfg.listen = l.trim().to_string();
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// The NextDNS API key lives only in the environment (systemd EnvironmentFile, mode 600).
    pub fn nextdns_api_key(env: Env) -> Result<String> {
        match env("NEXTDNS_API_KEY").map(|k| k.trim().to_string()) {
            Some(k) if !k.is_empty() => Ok(k),
            _ => Err(anyhow!("NEXTDNS_API_KEY is not set in the environment")),
        }
    }

    fn validate(&mut self) -> Result<()> {
        let net = bitcoin::Network::from_str(&self.chain.network)
            .map_err(|_| anyhow!("unknown chain.network {:?}", self.chain.network))?;
        if self.chain.poll_seconds == 0 {
            bail!("chain.poll_seconds must be > 0");
        }
        let (mut slugs, mut addrs, mut doms) = (HashSet::new(), HashSet::new(), HashSet::new());
        for c in &mut self.clients {
            if c.slug.len() < 12 || !c.slug.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
                bail!("client {:?}: slug must be URL-safe (A-Z a-z 0-9 - _) and at least 12 characters", c.label);
            }
            if c.price_sats_per_hour == 0 {
                bail!("client {:?}: price_sats_per_hour must be > 0", c.label);
            }
            bitcoin::Address::from_str(&c.address)
                .and_then(|a| a.require_network(net))
                .map_err(|e| anyhow!("client {:?}: invalid address for network {}: {e}", c.label, self.chain.network))?;
            c.domains = c.domains.iter().map(|d| normalize_domain(d)).collect();
            if c.domains.is_empty() || c.domains.iter().any(|d| d.is_empty()) {
                bail!("client {:?}: needs at least one non-empty domain", c.label);
            }
            if !slugs.insert(c.slug.clone()) {
                bail!("duplicate slug {:?}", c.slug);
            }
            if !addrs.insert(c.address.clone()) {
                bail!("duplicate address for client {:?}", c.label);
            }
            for d in &c.domains {
                if !doms.insert(d.clone()) {
                    bail!("domain {d} belongs to more than one client");
                }
            }
        }
        Ok(())
    }

    pub fn client_for_host(&self, host: &str) -> Option<&Client> {
        let h = host.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(host, |(h, _)| h);
        let h = normalize_domain(h);
        self.clients.iter().find(|c| c.domains.contains(&h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const ADDR2: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";
    fn no_env(_: &str) -> Option<String> { None }

    fn client(slug: &str, addr: &str, dom: &str) -> String {
        format!(
            "[[clients]]\nslug=\"{slug}\"\nlabel=\"L\"\naddress=\"{addr}\"\ndomains=[\"{dom}\"]\nprice_sats_per_hour=1000\nmin_sats=500\n"
        )
    }
    fn base(extra: &str) -> String {
        format!("[chain]\nnetwork=\"bitcoin\"\n[nextdns]\ngate_ip=\"192.168.1.10\"\n{extra}")
    }
    fn load(t: &str) -> Result<Config> { Config::from_toml(t, &no_env) }
    fn err(t: &str) -> String { format!("{:#}", load(t).unwrap_err()) }

    #[test]
    fn loads_example_config() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("paygate.example.toml");
        let c = Config::from_toml(&std::fs::read_to_string(p).unwrap(), &no_env).unwrap();
        assert_eq!(c.clients.len(), 1);
        assert_eq!(c.nextdns.profile, "e5837e");
        assert_eq!(c.chain.poll_seconds, 30);
    }
    #[test]
    fn rejects_duplicate_slug_address_or_domain() {
        let a = client("aaaaaaaaaaaa", ADDR, "a.example");
        assert!(err(&base(&format!("{a}{}", client("aaaaaaaaaaaa", ADDR2, "b.example")))).contains("slug"));
        assert!(err(&base(&format!("{a}{}", client("bbbbbbbbbbbb", ADDR, "b.example")))).contains("address"));
        assert!(err(&base(&format!("{a}{}", client("bbbbbbbbbbbb", ADDR2, "A.example.")))).contains("domain"));
    }
    #[test]
    fn rejects_zero_price() {
        let c = client("aaaaaaaaaaaa", ADDR, "a.example").replace("price_sats_per_hour=1000", "price_sats_per_hour=0");
        assert!(err(&base(&c)).contains("price"));
    }
    #[test]
    fn slug_must_be_url_safe_min_12_chars() {
        assert!(err(&base(&client("short", ADDR, "a.example"))).contains("slug"));
        assert!(err(&base(&client("has space 12345", ADDR, "a.example"))).contains("slug"));
    }
    #[test]
    fn rejects_wrong_network_address() {
        let testnet = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";
        assert!(err(&base(&client("aaaaaaaaaaaa", testnet, "a.example"))).contains("address"));
    }
    #[test]
    fn rejects_private_material() {
        let wif = "L1aW4aubDFB7yfras2S1mN3bqg9nwySY8nkoLmJebSLD5BWv3ENZ";
        let xprv = "xprv9s21ZrQH143K3QTDL4LXw2F7HEK3wJUD2nW2nRk4stbPy6cq3jPPqjiChkVvvNKmPGJxWUtg6LnF5kejMRNNU3TGtRBeJgk33yuGBxrMPHi";
        let words = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        for secret in [wif, xprv, words] {
            let c = client("aaaaaaaaaaaa", ADDR, "a.example").replace("label=\"L\"", &format!("label=\"{secret}\""));
            assert!(err(&base(&c)).contains("PRIVATE"), "{secret}");
        }
    }
    #[test]
    fn rejects_api_key_in_toml() {
        let t = base(&client("aaaaaaaaaaaa", ADDR, "a.example")).replace("[nextdns]", "[nextdns]\napi_key=\"x\"");
        assert!(err(&t).contains("NEXTDNS_API_KEY"));
    }
    #[test]
    fn normalizes_domains() {
        let c = load(&base(&client("aaaaaaaaaaaa", ADDR, "YouTube.com."))).unwrap();
        assert_eq!(c.clients[0].domains, vec!["youtube.com"]);
    }
    #[test]
    fn client_for_host_matches_domain() {
        let c = load(&base(&client("aaaaaaaaaaaa", ADDR, "youtube.com"))).unwrap();
        assert!(c.client_for_host("YouTube.com:80").is_some());
        assert!(c.client_for_host("other.com").is_none());
    }
    #[test]
    fn env_overrides_listen_and_api_key_comes_only_from_env() {
        let t = base(&client("aaaaaaaaaaaa", ADDR, "a.example"));
        let env = |k: &str| (k == "PAYGATE_LISTEN").then(|| "127.0.0.1:9000".to_string());
        assert_eq!(Config::from_toml(&t, &env).unwrap().listen, "127.0.0.1:9000");
        assert!(Config::nextdns_api_key(&no_env).is_err());
        let env = |k: &str| (k == "NEXTDNS_API_KEY").then(|| " k123 \n".to_string());
        assert_eq!(Config::nextdns_api_key(&env).unwrap(), "k123");
        let blank = |k: &str| (k == "NEXTDNS_API_KEY").then(|| "  ".to_string());
        assert!(Config::nextdns_api_key(&blank).is_err());
    }
}
