use anyhow::{anyhow, bail, Context, Result};
use bitcoin::{Address, Network};
use serde::Deserialize;
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_site_dir")]
    pub site_dir: PathBuf,
    #[serde(default = "default_db_path")]
    pub db_path: PathBuf,
    /// Directory with the local CA (`ca.key`, `ca.crt`); the key stays on this machine.
    #[serde(default = "default_ca_dir")]
    pub ca_dir: PathBuf,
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
    #[serde(default = "default_network")]
    pub network: String,
    #[serde(default = "default_esplora")]
    pub esplora_url: String,
    /// Default 1: an unconfirmed payment can be replaced via RBF.
    #[serde(default = "default_min_confirmations")]
    pub min_confirmations: u32,
    #[serde(default = "default_poll")]
    pub poll_seconds: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawNextDns")]
pub struct NextDnsConfig {
    pub profile: String,
    pub dry_run: bool,
    /// LAN and/or Tailscale IPs of the gate that serves the replacement page.
    /// At least one, no duplicates; the first is the primary one (redirect targets).
    pub gate_ips: Vec<IpAddr>,
    /// Address(es) the gate listens on for ports 80/443; defaults to every `gate_ips` entry
    /// (set `0.0.0.0` for all interfaces).
    pub gate_bind: Option<IpAddr>,
}

impl NextDnsConfig {
    pub fn primary_gate_ip(&self) -> IpAddr {
        self.gate_ips[0]
    }
}

#[derive(Deserialize)]
struct RawNextDns {
    #[serde(default = "default_profile")]
    profile: String,
    #[serde(default)]
    dry_run: bool,
    /// Legacy single address, same as `gate_ips = [x]`.
    gate_ip: Option<IpAddr>,
    gate_ips: Option<Vec<IpAddr>>,
    gate_bind: Option<IpAddr>,
}

impl TryFrom<RawNextDns> for NextDnsConfig {
    type Error = String;
    fn try_from(r: RawNextDns) -> Result<Self, String> {
        let gate_ips = match (r.gate_ip, r.gate_ips) {
            (Some(_), Some(_)) => return Err("set either gate_ip or gate_ips, not both".into()),
            (Some(ip), None) => vec![ip],
            (None, Some(v)) => v,
            (None, None) => return Err("nextdns.gate_ips is required".into()),
        };
        if gate_ips.is_empty() {
            return Err("gate_ips must contain at least one address".into());
        }
        for (i, ip) in gate_ips.iter().enumerate() {
            if gate_ips[..i].contains(ip) {
                return Err(format!("duplicate gate IP {ip}"));
            }
        }
        Ok(NextDnsConfig {
            profile: r.profile,
            dry_run: r.dry_run,
            gate_ips,
            gate_bind: r.gate_bind,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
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

fn default_listen() -> String {
    "0.0.0.0:8080".into()
}
fn default_site_dir() -> PathBuf {
    "site".into()
}
fn default_ca_dir() -> PathBuf {
    "ca".into()
}
fn default_db_path() -> PathBuf {
    "paygate.db".into()
}
fn default_network() -> String {
    "bitcoin".into()
}
fn default_esplora() -> String {
    "https://mempool.space/api".into()
}
fn default_min_confirmations() -> u32 {
    1
}
fn default_poll() -> u64 {
    30
}
fn default_profile() -> String {
    "e5837e".into()
}

pub fn parse_network(s: &str) -> Result<Network> {
    Ok(match s {
        "bitcoin" | "mainnet" => Network::Bitcoin,
        "testnet" => Network::Testnet,
        "testnet4" => Network::Testnet4,
        "signet" => Network::Signet,
        "regtest" => Network::Regtest,
        other => bail!("unknown network {other}"),
    })
}

/// Lowercase, trimmed, without trailing dots.
pub fn normalize_domain(d: &str) -> String {
    d.trim().trim_end_matches('.').to_ascii_lowercase()
}

const BASE58: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// True when a string looks like a WIF key, an extended private key or a seed phrase.
fn looks_private(s: &str) -> bool {
    let s = s.trim();
    let b58 = |t: &str| t.chars().all(|c| BASE58.contains(c));
    if [
        "xprv", "yprv", "zprv", "tprv", "uprv", "vprv", "Yprv", "Zprv",
    ]
    .iter()
    .any(|p| s.starts_with(p))
        && s.len() >= 100
        && b58(s)
    {
        return true;
    }
    // WIF: 51 chars starting with 5 / 9 (uncompressed), 52 with K / L / c (compressed).
    let c = s.chars().next().unwrap_or(' ');
    if b58(s)
        && ((s.len() == 51 && matches!(c, '5' | '9'))
            || (s.len() == 52 && matches!(c, 'K' | 'L' | 'c')))
    {
        return true;
    }
    let words: Vec<&str> = s.split_whitespace().collect();
    words.len() >= 12
        && words
            .iter()
            .all(|w| w.len() >= 3 && w.chars().all(|c| c.is_ascii_lowercase()))
}

fn scan_private(v: &toml::Value) -> bool {
    match v {
        toml::Value::String(s) => looks_private(s),
        toml::Value::Array(a) => a.iter().any(scan_private),
        toml::Value::Table(t) => t.iter().any(|(k, v)| looks_private(k) || scan_private(v)),
        _ => false,
    }
}

impl Config {
    /// Addresses for the gate's ports 80/443: `gate_bind` if set, otherwise every gate IP.
    pub fn gate_bind_ips(&self) -> Vec<IpAddr> {
        match self.nextdns.gate_bind {
            Some(ip) => vec![ip],
            None => self.nextdns.gate_ips.clone(),
        }
    }

    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let raw: toml::Value = toml::from_str(&text).context("invalid config")?;
        if raw.get("nextdns").and_then(|n| n.get("api_key")).is_some() {
            bail!("the NextDNS API key must not be in the config file; set NEXTDNS_API_KEY in the environment");
        }
        if scan_private(&raw) {
            bail!("config contains something that looks like PRIVATE key material (WIF, xprv or seed words); the server must only hold receiving addresses");
        }
        let mut cfg: Config = raw.try_into().context("invalid config")?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// NextDNS API key, only ever from the environment (trimmed, must be non-empty).
    pub fn nextdns_api_key(env: &dyn Fn(&str) -> Option<String>) -> Result<String> {
        match env("NEXTDNS_API_KEY").map(|k| k.trim().to_string()) {
            Some(k) if !k.is_empty() => Ok(k),
            _ => Err(anyhow!("NEXTDNS_API_KEY is not set in the environment")),
        }
    }

    fn validate(&mut self) -> Result<()> {
        let network = parse_network(&self.chain.network)?;
        let mut slugs = HashSet::new();
        let mut addrs = HashSet::new();
        let mut domains = HashSet::new();
        for c in &mut self.clients {
            let ok_slug = c.slug.len() >= 12
                && c.slug
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
            if !ok_slug {
                bail!("slug must be url-safe ([A-Za-z0-9_-]) and at least 12 characters (client {:?})", c.label);
            }
            if c.price_sats_per_hour == 0 {
                bail!("price_sats_per_hour must be > 0 (client {})", c.slug);
            }
            let addr = Address::from_str(c.address.trim())
                .map_err(|e| anyhow!("invalid address for client {}: {e}", c.slug))?
                .require_network(network)
                .map_err(|e| {
                    anyhow!(
                        "address of client {} does not match network {}: {e}",
                        c.slug,
                        self.chain.network
                    )
                })?;
            // Canonical form (lowercase bech32) so it matches what Esplora returns.
            c.address = addr.to_string();
            if c.domains.is_empty() {
                bail!("client {} needs at least one domain", c.slug);
            }
            for d in &mut c.domains {
                *d = normalize_domain(d);
                if d.is_empty() || d.contains(['/', ' ', ':']) {
                    bail!("invalid domain {d:?} for client {}", c.slug);
                }
                if !domains.insert(d.clone()) {
                    bail!("duplicate domain {d}");
                }
            }
            if !slugs.insert(c.slug.clone()) {
                bail!("duplicate slug {}", c.slug);
            }
            if !addrs.insert(c.address.clone()) {
                bail!("duplicate address {}", c.address);
            }
        }
        Ok(())
    }

    /// Finds the client owning `host` (port and trailing dot ignored, case-insensitive).
    pub fn client_for_host(&self, host: &str) -> Option<&Client> {
        let h = host.trim();
        let h = match h.rsplit_once(':') {
            Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
            _ => h,
        };
        let h = normalize_domain(h);
        if h.is_empty() {
            return None;
        }
        self.clients.iter().find(|c| c.domains.contains(&h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const ADDR2: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";
    const TESTNET_ADDR: &str = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";

    fn client(slug: &str, addr: &str, domain: &str) -> String {
        format!(
            r#"
[[clients]]
slug = "{slug}"
label = "Test {slug}"
address = "{addr}"
domains = ["{domain}"]
price_sats_per_hour = 1000
min_sats = 500
"#
        )
    }

    fn base(network: &str) -> String {
        format!("[chain]\nnetwork = \"{network}\"\n[nextdns]\ngate_ip = \"192.168.1.10\"\n")
    }

    fn load_str(text: &str) -> Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("paygate.toml");
        std::fs::write(&p, text).unwrap();
        Config::load(&p)
    }

    fn err(text: &str) -> String {
        format!("{:#}", load_str(text).unwrap_err())
    }

    fn one(slug: &str, addr: &str, domain: &str) -> String {
        base("bitcoin") + &client(slug, addr, domain)
    }

    #[test]
    fn gate_binds_to_every_gate_ip_by_default() {
        let c = load_str(&base("bitcoin")).unwrap();
        assert_eq!(
            c.gate_bind_ips(),
            vec!["192.168.1.10".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn gate_binds_to_all_lan_and_tailscale_ips() {
        let t = base("bitcoin").replace(
            "gate_ip = \"192.168.1.10\"",
            "gate_ips = [\"192.168.1.10\", \"100.64.0.7\"]",
        );
        let c = load_str(&t).unwrap();
        assert_eq!(
            c.gate_bind_ips(),
            vec![
                "192.168.1.10".parse::<IpAddr>().unwrap(),
                "100.64.0.7".parse::<IpAddr>().unwrap(),
            ]
        );
    }

    #[test]
    fn gate_bind_can_be_overridden_and_garbage_is_rejected() {
        let c = load_str(&format!("{}gate_bind = \"10.0.0.5\"\n", base("bitcoin"))).unwrap();
        assert_eq!(
            c.gate_bind_ips(),
            vec!["10.0.0.5".parse::<IpAddr>().unwrap()]
        );
        assert!(load_str(&format!("{}gate_bind = \"not-an-ip\"\n", base("bitcoin"))).is_err());
    }

    #[test]
    fn loads_single_gate_ip_as_list() {
        let cfg = load_str(&one(
            "abcdefghijkl",
            "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu",
            "a.example",
        ))
        .unwrap();
        assert_eq!(
            cfg.nextdns.gate_ips,
            vec!["192.168.1.10".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn loads_gate_ips_with_primary_first() {
        let t = one(
            "abcdefghijkl",
            "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu",
            "a.example",
        )
        .replace(
            "gate_ip = \"192.168.1.10\"",
            "gate_ips = [\"192.168.1.10\", \"100.64.0.7\"]",
        );
        let cfg = load_str(&t).unwrap();
        assert_eq!(cfg.nextdns.gate_ips.len(), 2);
        assert_eq!(cfg.nextdns.primary_gate_ip().to_string(), "192.168.1.10");
    }

    #[test]
    fn rejects_empty_duplicate_or_both_gate_ips() {
        let b = base("bitcoin");
        let c = client(
            "abcdefghijkl",
            "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu",
            "a.example",
        );
        let empty = b.replace("gate_ip = \"192.168.1.10\"", "gate_ips = []") + &c;
        assert!(err(&empty).contains("at least one"));
        let dup = b.replace(
            "gate_ip = \"192.168.1.10\"",
            "gate_ips = [\"1.2.3.4\", \"1.2.3.4\"]",
        ) + &c;
        assert!(err(&dup).contains("duplicate gate IP"));
        let both = b.replace(
            "gate_ip = \"192.168.1.10\"",
            "gate_ip = \"1.2.3.4\"\ngate_ips = [\"1.2.3.5\"]",
        ) + &c;
        assert!(err(&both).contains("not both"));
    }

    #[test]
    fn rejects_api_key_in_toml() {
        let t = base("bitcoin").replace("[nextdns]", "[nextdns]\napi_key = \"x\"");
        assert!(err(&t).contains("NEXTDNS_API_KEY"));
    }

    #[test]
    fn api_key_comes_only_from_env_trimmed() {
        let none = |_: &str| None;
        assert!(Config::nextdns_api_key(&none).is_err());
        let env = |k: &str| (k == "NEXTDNS_API_KEY").then(|| " k123 \n".to_string());
        assert_eq!(Config::nextdns_api_key(&env).unwrap(), "k123");
        let blank = |k: &str| (k == "NEXTDNS_API_KEY").then(|| "  ".to_string());
        assert!(Config::nextdns_api_key(&blank).is_err());
    }

    #[test]
    fn loads_example_config() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("paygate.example.toml");
        let cfg = Config::load(&p).unwrap();
        assert_eq!(cfg.clients.len(), 1);
        assert_eq!(cfg.nextdns.profile, "e5837e");
        assert_eq!(cfg.clients[0].mode, Mode::RewriteToGate);
        assert_eq!(cfg.chain.poll_seconds, 30);
    }

    #[test]
    fn defaults_apply() {
        let cfg = load_str(&one("abcdefghijkl", ADDR, "a.example")).unwrap();
        assert_eq!(cfg.chain.esplora_url, "https://mempool.space/api");
        assert_eq!(cfg.chain.min_confirmations, 1);
        assert_eq!(cfg.chain.poll_seconds, 30);
        assert_eq!(cfg.nextdns.profile, "e5837e");
        assert!(!cfg.nextdns.dry_run);
    }

    #[test]
    fn rejects_duplicate_slug_address_or_domain() {
        let b = base("bitcoin");
        let dup_slug = b.clone()
            + &client("abcdefghijkl", ADDR, "a.example")
            + &client("abcdefghijkl", ADDR2, "b.example");
        assert!(err(&dup_slug).contains("duplicate"));
        let dup_addr = b.clone()
            + &client("abcdefghijkl", ADDR, "a.example")
            + &client("mnopqrstuvwx", ADDR, "b.example");
        assert!(err(&dup_addr).contains("duplicate"));
        let dup_dom = b
            + &client("abcdefghijkl", ADDR, "a.example")
            + &client("mnopqrstuvwx", ADDR2, "A.Example.");
        assert!(err(&dup_dom).contains("duplicate"));
    }

    #[test]
    fn rejects_zero_price() {
        let t = one("abcdefghijkl", ADDR, "a.example").replace("= 1000", "= 0");
        assert!(err(&t).contains("price"));
    }

    #[test]
    fn slug_must_be_url_safe_min_12_chars() {
        assert!(err(&one("short", ADDR, "a.example")).contains("slug"));
        assert!(err(&one("has/slash/chars", ADDR, "a.example")).contains("slug"));
        assert!(err(&one("has space chars", ADDR, "a.example")).contains("slug"));
        assert!(load_str(&one("Ab-_1234567890", ADDR, "a.example")).is_ok());
    }

    #[test]
    fn uppercase_bech32_address_is_normalized() {
        let cfg = load_str(&one("abcdefghijkl", &ADDR.to_uppercase(), "a.example")).unwrap();
        assert_eq!(cfg.clients[0].address, ADDR);
        let dup = base("bitcoin")
            + &client("abcdefghijkl", ADDR, "a.example")
            + &client("mnopqrstuvwx", &ADDR.to_uppercase(), "b.example");
        assert!(err(&dup).contains("duplicate"));
    }

    #[test]
    fn rejects_wrong_network_address() {
        assert!(load_str(&one("abcdefghijkl", TESTNET_ADDR, "a.example")).is_err());
        let t = base("testnet") + &client("abcdefghijkl", TESTNET_ADDR, "a.example");
        assert!(load_str(&t).is_ok());
        assert!(load_str(&one("abcdefghijkl", "not-an-address", "a.example")).is_err());
    }

    #[test]
    fn rejects_private_material() {
        // Obvious dummies: structurally WIF/xprv-like or 12 words, not real keys.
        let wif_k = format!("K{}", "1".repeat(51));
        let wif_l = format!("L{}", "2".repeat(51));
        let wif_5 = format!("5{}", "3".repeat(50));
        let xprv = format!("xprv{}", "A".repeat(107));
        let seed = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        for bad in [wif_k, wif_l, wif_5, xprv, seed.to_string()] {
            let t = one("abcdefghijkl", ADDR, "a.example").replace("Test abcdefghijkl", &bad);
            let e = err(&t);
            assert!(e.contains("PRIVATE"), "{bad}: {e}");
            assert!(!e.contains(&bad), "error must not echo the secret");
        }
        let t = format!(
            "{}\nnote = \"{}\"\n",
            one("abcdefghijkl", ADDR, "a.example"),
            "xprv".to_string() + &"B".repeat(100)
        );
        assert!(err(&t).contains("PRIVATE"));
    }

    #[test]
    fn normalizes_domains() {
        let cfg = load_str(&one("abcdefghijkl", ADDR, "YouTube.com.")).unwrap();
        assert_eq!(cfg.clients[0].domains, vec!["youtube.com"]);
        let cfg = load_str(&one("abcdefghijkl", ADDR, "www.youtube.com")).unwrap();
        assert_eq!(cfg.clients[0].domains, vec!["www.youtube.com"]);
    }

    #[test]
    fn client_for_host_matches_domain() {
        let cfg = load_str(&one("abcdefghijkl", ADDR, "YouTube.com.")).unwrap();
        assert!(cfg.client_for_host("youtube.com").is_some());
        assert!(cfg.client_for_host("YouTube.com:80").is_some());
        assert!(cfg.client_for_host("youtube.com.").is_some());
        assert!(cfg.client_for_host("other.com").is_none());
        assert!(cfg.client_for_host("notyoutube.com").is_none());
        assert!(cfg.client_for_host("").is_none());
    }
}
