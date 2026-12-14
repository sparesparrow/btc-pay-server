//! `paygate.toml`: loading, validation and the host-to-client lookup.

use crate::onchain::parse_network;
use anyhow::{anyhow, bail, ensure, Result};
use bitcoin::{base58, Address};
use serde::Deserialize;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_site_dir")]
    pub site_dir: PathBuf,
    #[serde(default = "default_db_path")]
    pub db_path: PathBuf,
    /// Directory with `ca.crt`, `int.crt` and `int.key` for https on port 443 (optional).
    #[serde(default = "default_tls_dir", alias = "ca_dir")]
    pub tls_dir: PathBuf,
    #[serde(default)]
    pub public_status_url: Option<String>,
    /// Where the client pages are hosted when that is not the gate (GitHub Pages, Vercel).
    #[serde(default)]
    pub public_page_url: Option<String>,
    /// Extra origins allowed to read the status API from a browser.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    #[serde(default)]
    pub chain: ChainConfig,
    pub nextdns: NextDnsConfig,
    pub clients: Vec<Client>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChainConfig {
    /// "bitcoin", "testnet", "testnet4", "signet" or "regtest"
    pub network: String,
    pub esplora_url: String,
    /// 0 = accept a payment as soon as it is seen in the mempool.
    pub min_confirmations: u32,
    pub poll_seconds: u64,
}

impl Default for ChainConfig {
    fn default() -> Self {
        ChainConfig {
            network: "bitcoin".into(),
            esplora_url: "https://mempool.space/api".into(),
            min_confirmations: 0,
            poll_seconds: 30,
        }
    }
}

/// The API key is deliberately not here: it comes only from `NEXTDNS_API_KEY`.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawNextDns")]
pub struct NextDnsConfig {
    pub profile: String,
    pub dry_run: bool,
    /// LAN and/or Tailscale IPs of the gate; a closed domain is rewritten to each of them.
    /// At least one, no duplicates; the first is the primary one (page and status URLs).
    pub gate_ips: Vec<IpAddr>,
}

impl NextDnsConfig {
    pub fn primary_gate_ip(&self) -> IpAddr {
        self.gate_ips[0]
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNextDns {
    #[serde(default = "default_profile")]
    profile: String,
    #[serde(default)]
    dry_run: bool,
    /// Legacy single address, the same as `gate_ips = [x]`.
    gate_ip: Option<IpAddr>,
    gate_ips: Option<Vec<IpAddr>>,
}

impl TryFrom<RawNextDns> for NextDnsConfig {
    type Error = String;
    fn try_from(raw: RawNextDns) -> Result<Self, String> {
        let gate_ips = match (raw.gate_ip, raw.gate_ips) {
            (Some(_), Some(_)) => return Err("set either gate_ip or gate_ips, not both".into()),
            (Some(ip), None) => vec![ip],
            (None, Some(ips)) => ips,
            (None, None) => return Err("nextdns.gate_ips is required".into()),
        };
        if gate_ips.is_empty() {
            return Err("nextdns.gate_ips must contain at least one address".into());
        }
        if let Some(ip) = gate_ips.iter().enumerate().find_map(|(i, ip)| gate_ips[..i].contains(ip).then_some(ip)) {
            return Err(format!("duplicate gate IP {ip}"));
        }
        Ok(NextDnsConfig { profile: raw.profile, dry_run: raw.dry_run, gate_ips })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    /// Random URL token naming the client's page.
    pub slug: String,
    pub label: String,
    /// Public receiving address, canonical form after loading.
    pub address: String,
    /// Normalized after loading; subdomains are covered too.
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    RewriteToGate,
    DenylistPause,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub title: String,
    pub url: String,
}

fn default_listen() -> String {
    "0.0.0.0:8080".into()
}
fn default_site_dir() -> PathBuf {
    "site".into()
}
fn default_tls_dir() -> PathBuf {
    "/var/lib/paygate/ca".into()
}
fn default_db_path() -> PathBuf {
    "paygate.db".into()
}
fn default_profile() -> String {
    "e5837e".into()
}

impl Config {
    /// Reads and validates the config. No error message repeats secret material.
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
        // One flat message, so that the reason survives a plain `to_string()`.
        Self::parse(&text).map_err(|e| anyhow!("invalid config {}: {e}", path.display()))
    }

    fn parse(text: &str) -> Result<Config> {
        // Scan before parsing: a parse error must not be the first to see a key.
        reject_private_text(text)?;
        let table: toml::Table = toml::from_str(text).map_err(|e| toml_error(text, &e))?;
        // Again on the decoded strings, which may have been spelled with escapes.
        reject_private_table(&table)?;
        let mut config: Config = toml::from_str(text).map_err(|e| toml_error(text, &e))?;
        config.validate()?;
        Ok(config)
    }

    /// Checks every value and rewrites domains and addresses to canonical form.
    fn validate(&mut self) -> Result<()> {
        let network = parse_network(&self.chain.network)?;
        ensure!(self.chain.poll_seconds > 0, "chain.poll_seconds must be above 0");
        // The site directory is served over HTTP; the ledger must never be reachable there.
        for (name, url) in [
            ("public_status_url", &self.public_status_url),
            ("public_page_url", &self.public_page_url),
        ] {
            if let Some(url) = url {
                ensure!(
                    url.starts_with("http://") || url.starts_with("https://"),
                    "{name} must start with http:// or https://"
                );
            }
        }
        let site = resolve_path(&self.site_dir);
        ensure!(
            !resolve_path(&self.db_path).starts_with(&site),
            "db_path must not be inside site_dir"
        );
        // Likewise the CA key directory, in either direction.
        let tls = resolve_path(&self.tls_dir);
        ensure!(
            !tls.starts_with(&site) && !site.starts_with(&tls),
            "tls_dir and site_dir must not contain one another"
        );

        for (i, client) in self.clients.iter_mut().enumerate() {
            let n = i + 1;
            ensure!(
                is_valid_slug(&client.slug),
                "client {n}: slug must be at least 12 characters of A-Z a-z 0-9 - _"
            );
            ensure!(
                client.price_sats_per_hour > 0,
                "client {n}: price_sats_per_hour must be above 0"
            );
            client.address = Address::from_str(client.address.trim())
                .and_then(|a| a.require_network(network))
                .map_err(|_| anyhow!("client {n}: address is not a valid {network} address"))?
                .to_string();

            let mut domains: Vec<String> = Vec::with_capacity(client.domains.len());
            for domain in &client.domains {
                let domain = normalize_domain(domain);
                ensure!(
                    domain.contains('.') && is_valid_domain(&domain),
                    "client {n}: invalid domain {domain:?}"
                );
                if !domains.contains(&domain) {
                    domains.push(domain);
                }
            }
            client.domains = domains;
        }

        for (i, a) in self.clients.iter().enumerate() {
            for (j, b) in self.clients.iter().enumerate().skip(i + 1) {
                let who = format!("clients {} and {}", i + 1, j + 1);
                ensure!(a.slug != b.slug, "{who}: duplicate slug");
                ensure!(a.address != b.address, "{who}: duplicate address");
                for x in &a.domains {
                    if let Some(y) = b.domains.iter().find(|y| covers(x, y) || covers(y, x)) {
                        bail!("{who}: overlapping domain {x} / {y}");
                    }
                }
            }
        }
        Ok(())
    }

    /// Address of the gate or of the status API, without a trailing slash.
    pub fn status_base(&self) -> String {
        match &self.public_status_url {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => match self.nextdns.primary_gate_ip() {
                IpAddr::V4(ip) => format!("http://{ip}"),
                IpAddr::V6(ip) => format!("http://[{ip}]"),
            },
        }
    }

    /// The client's page: under `public_page_url` when set, else next to the status API.
    pub fn page_url(&self, slug: &str) -> String {
        let base = match &self.public_page_url {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => self.status_base(),
        };
        format!("{base}/{slug}/")
    }

    /// The client with this slug.
    pub fn client(&self, slug: &str) -> Option<&Client> {
        self.clients.iter().find(|c| c.slug == slug)
    }

    /// Every domain of every client.
    pub fn all_domains(&self) -> Vec<String> {
        self.clients.iter().flat_map(|c| c.domains.iter().cloned()).collect()
    }

    /// `/api/status/{slug}` under `status_base`.
    pub fn status_url(&self, slug: &str) -> String {
        format!("{}/api/status/{slug}", self.status_base())
    }

    /// The client whose domain, or a subdomain of it, the `Host` header names.
    pub fn client_for_host(&self, host: &str) -> Option<&Client> {
        let host = normalize_domain(host.split(':').next()?);
        self.clients
            .iter()
            .find(|c| c.domains.iter().any(|domain| covers(domain, &host)))
    }
}

/// Absolute path with `.` and `..` resolved textually (the files need not exist yet).
fn lexical_absolute(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `lexical_absolute` with the nearest existing ancestor canonicalized, so that a symlink
/// cannot hide one directory inside another.
fn resolve_path(path: &Path) -> PathBuf {
    let lexical = lexical_absolute(path);
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut ancestor = lexical.as_path();
    loop {
        if let Ok(real) = ancestor.canonicalize() {
            return rest.iter().rev().fold(real, |acc, part| acc.join(part));
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                ancestor = parent;
            }
            _ => return lexical,
        }
    }
}

pub(crate) fn normalize_domain(domain: &str) -> String {
    domain.trim().to_lowercase().trim_end_matches('.').to_string()
}

fn is_valid_domain(domain: &str) -> bool {
    domain.split('.').all(|label| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

fn is_valid_slug(slug: &str) -> bool {
    slug.len() >= 12
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `host` is `domain` itself or one of its subdomains.
pub(crate) fn covers(domain: &str, host: &str) -> bool {
    host.strip_suffix(domain)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// `Display` of a toml error quotes the source line, so keep only message and line number.
fn toml_error(text: &str, error: &toml::de::Error) -> anyhow::Error {
    match error.span() {
        Some(span) => {
            let before = &text.as_bytes()[..span.start.min(text.len())];
            let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
            anyhow!("line {line}: {}", error.message())
        }
        None => anyhow!("{}", error.message()),
    }
}

const PRIVATE_FOUND: &str = "PRIVATE key material found (WIF, xprv or seed phrase); \
     remove it, the server takes only public addresses";

/// WIF and extended private keys anywhere; seed phrases in comments and on bare lines.
///
/// Code is checked with the 3-8 letter heuristic and the BIP39 lists; comments only with
/// the lists, because ordinary prose is made of short lowercase words as well.
fn reject_private_text(text: &str) -> Result<()> {
    ensure!(!has_private_key(text), PRIVATE_FOUND);
    // Consecutive comment lines are read as one, a phrase may be wrapped.
    let mut comment = String::new();
    for (index, line) in text.lines().map(str::trim).enumerate() {
        let number = index + 1;
        if line.is_empty() || !line.starts_with('#') {
            comment.clear();
        }
        let (code, rest) = line.split_once('#').unwrap_or((line, ""));
        if line.contains('#') {
            comment.push(' ');
            comment.push_str(rest);
        }
        // The key of `key = value` is not part of a phrase (`label` is a BIP39 word).
        let code = match code.split_once('=') {
            Some((key, value)) if key.trim().chars().all(is_key_char) => value,
            _ => code,
        };
        ensure!(!has_seed_phrase(code), PRIVATE_FOUND);
        ensure!(
            !has_seed_words(code) && !has_seed_words(&comment),
            "{PRIVATE_FOUND} (line {number}: 12+ seed-list words)"
        );
    }
    Ok(())
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'
}

fn reject_private_table(table: &toml::Table) -> Result<()> {
    for (key, value) in table {
        ensure!(!is_private(key), PRIVATE_FOUND);
        reject_private_value(value)?;
    }
    Ok(())
}

fn reject_private_value(value: &toml::Value) -> Result<()> {
    match value {
        toml::Value::String(s) => ensure!(!is_private(s), PRIVATE_FOUND),
        toml::Value::Array(items) => {
            items.iter().try_for_each(reject_private_value)?;
            // A phrase may be spread over the items of an array.
            let joined: Vec<&str> = items.iter().filter_map(toml::Value::as_str).collect();
            ensure!(!has_seed_words(&joined.join(" ")), PRIVATE_FOUND);
        }
        toml::Value::Table(table) => reject_private_table(table)?,
        _ => {}
    }
    Ok(())
}

fn is_private(s: &str) -> bool {
    has_private_key(s) || has_seed_phrase(s) || has_seed_words(s)
}

fn has_private_key(text: &str) -> bool {
    const EXTENDED: [&str; 6] = ["xprv", "yprv", "zprv", "tprv", "uprv", "vprv"];
    text.split(|c: char| !c.is_ascii_alphanumeric()).any(|token| {
        (token.len() >= 20
            && token
                .get(..4)
                .is_some_and(|p| EXTENDED.iter().any(|e| p.eq_ignore_ascii_case(e))))
            || is_wif(token)
            || is_extended_private(token)
    })
}

/// A BIP32 serialization (78 bytes) whose key byte is 0x00, whatever its version prefix.
fn is_extended_private(token: &str) -> bool {
    token.len() >= 100
        && base58::decode_check(token).is_ok_and(|data| data.len() == 78 && data[45] == 0x00)
}

fn is_wif(token: &str) -> bool {
    matches!(token.len(), 51 | 52)
        && base58::decode_check(token)
            .is_ok_and(|data| matches!(data.len(), 33 | 34) && matches!(data[0], 0x80 | 0xef))
}

const BIP39_ENGLISH: &str = include_str!("wordlists/english.txt");
const BIP39_CZECH: &str = include_str!("wordlists/czech.txt");

/// Lowercase and drop Czech/Slovak diacritics, so a phrase typed with them still matches.
fn fold(word: &str) -> String {
    word.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' | 'ä' => 'a',
            'č' => 'c',
            'ď' => 'd',
            'é' | 'ě' => 'e',
            'í' => 'i',
            'ĺ' | 'ľ' => 'l',
            'ň' => 'n',
            'ó' | 'ô' => 'o',
            'ř' => 'r',
            'š' => 's',
            'ť' => 't',
            'ú' | 'ů' => 'u',
            'ý' => 'y',
            'ž' => 'z',
            c => c,
        })
        .collect()
}

/// 12 or more consecutive words from the BIP39 English or Czech list, whatever the
/// punctuation or quoting around them.
fn has_seed_words(text: &str) -> bool {
    use std::collections::HashSet;
    use std::sync::OnceLock;
    static LISTS: OnceLock<[HashSet<&'static str>; 2]> = OnceLock::new();
    // Every word is also listed by its first four letters: BIP39 words are unique by them,
    // and a seed shortened to four letters is as good as the full one.
    static PREFIXES: OnceLock<[HashSet<String>; 2]> = OnceLock::new();
    let lists = LISTS.get_or_init(|| {
        [BIP39_ENGLISH, BIP39_CZECH].map(|list| list.lines().map(str::trim).collect())
    });
    let prefixes = PREFIXES.get_or_init(|| {
        [BIP39_ENGLISH, BIP39_CZECH].map(|list| {
            list.lines()
                .map(|word| word.trim().chars().take(4).collect::<String>())
                .collect()
        })
    });
    let mut runs = [0usize; 2];
    for token in text.split(|c: char| !c.is_alphabetic()).filter(|t| !t.is_empty()) {
        let word = fold(token);
        let four = word.chars().count() == 4;
        for ((run, list), short) in runs.iter_mut().zip(lists).zip(prefixes) {
            let hit = list.contains(word.as_str()) || (four && short.contains(word.as_str()));
            *run = if hit { *run + 1 } else { 0 };
        }
        if runs.iter().any(|&run| run >= 12) {
            return true;
        }
    }
    false
}

/// 12 or more consecutive words of 3-8 lowercase ASCII letters, like a BIP39 phrase.
fn has_seed_phrase(text: &str) -> bool {
    let mut run = 0;
    text.split(|c: char| c.is_whitespace() || c == ',' || c == '#')
        .filter(|word| !word.is_empty())
        .any(|word| {
            let like_seed =
                (3..=8).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_lowercase());
            run = if like_seed { run + 1 } else { 0 };
            run >= 12
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::Network;
    use std::io::Write;

    const ADDR_A: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const ADDR_B: &str = "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g";

    fn client(slug: &str, address: &str, domain: &str) -> String {
        format!(
            "[[clients]]\nslug = \"{slug}\"\nlabel = \"Test\"\naddress = \"{address}\"\n\
             domains = [\"{domain}\"]\nprice_sats_per_hour = 1000\nmin_sats = 500\n"
        )
    }

    fn config_with(clients: &[String]) -> String {
        format!(
            "[nextdns]\ngate_ip = \"192.168.1.10\"\n\n{}",
            clients.join("\n")
        )
    }

    fn base() -> String {
        config_with(&[client("slug-aaaaaaaa", ADDR_A, "youtube.com")])
    }

    fn two(slug: &str, address: &str, domain: &str) -> String {
        config_with(&[
            client("slug-aaaaaaaa", ADDR_A, "youtube.com"),
            client(slug, address, domain),
        ])
    }

    fn load_str(text: &str) -> Result<Config> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        Config::load(file.path())
    }

    fn error_of(text: &str) -> String {
        match load_str(text) {
            Ok(_) => panic!("config was accepted:\n{text}"),
            Err(e) => format!("{e} / {e:#} / {e:?}"),
        }
    }

    #[test]
    fn gate_ips_list_with_primary_first() {
        let text = base().replace(
            "gate_ip = \"192.168.1.10\"",
            "gate_ips = [\"192.168.1.10\", \"100.64.0.7\"]",
        );
        let cfg = load_str(&text).unwrap();
        assert_eq!(cfg.nextdns.gate_ips.len(), 2);
        assert_eq!(cfg.nextdns.primary_gate_ip().to_string(), "192.168.1.10");
        assert_eq!(cfg.status_base(), "http://192.168.1.10");
    }

    #[test]
    fn gate_ips_rejects_both_empty_and_duplicates() {
        let with = |line: &str| base().replace("gate_ip = \"192.168.1.10\"", line);
        for bad in [
            "gate_ip = \"192.168.1.10\"\ngate_ips = [\"100.64.0.7\"]",
            "gate_ips = []",
            "gate_ips = [\"192.168.1.10\", \"192.168.1.10\"]",
            "dry_run = true",
        ] {
            assert!(load_str(&with(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn loads_example_config() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("paygate.example.toml");
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.clients.len(), 1);
        assert_eq!(cfg.nextdns.profile, "e5837e");
        assert_eq!(cfg.nextdns.gate_ips, ["192.168.1.10".parse::<IpAddr>().unwrap()]);
        let c = &cfg.clients[0];
        assert_eq!(c.label, "Test");
        assert_eq!(c.address, ADDR_A);
        assert_eq!(c.domains, ["paygate-test.example"]);
        assert_eq!((c.price_sats_per_hour, c.min_sats), (1000, 500));
    }

    #[test]
    fn applies_defaults() {
        let cfg = load_str(&base()).unwrap();
        assert_eq!(cfg.nextdns.profile, "e5837e");
        assert!(!cfg.nextdns.dry_run);
        assert_eq!(cfg.chain.network, "bitcoin");
        assert_eq!(cfg.chain.esplora_url, "https://mempool.space/api");
        assert_eq!(cfg.chain.min_confirmations, 0);
        assert_eq!(cfg.chain.poll_seconds, 30);
        assert_eq!(cfg.clients[0].mode, Mode::RewriteToGate);
        assert!(cfg.clients[0].links.is_empty() && cfg.clients[0].webhook.is_none());

        let text = format!(
            "{}mode = \"denylist_pause\"\nlinks = [{{ title = \"APK\", url = \"https://x.example\" }}]\n",
            base()
        );
        let cfg = load_str(&text).unwrap();
        assert_eq!(cfg.clients[0].mode, Mode::DenylistPause);
        assert_eq!(cfg.clients[0].links[0].title, "APK");
    }

    #[test]
    fn rejects_duplicate_slug_address_or_domain() {
        load_str(&two("slug-bbbbbbbb", ADDR_B, "example.org")).unwrap();
        assert!(error_of(&two("slug-aaaaaaaa", ADDR_B, "example.org")).contains("slug"));
        assert!(error_of(&two("slug-bbbbbbbb", ADDR_A, "example.org")).contains("address"));
        // bech32 is case-insensitive: same address, different spelling.
        let upper = ADDR_A.to_uppercase();
        assert!(error_of(&two("slug-bbbbbbbb", &upper, "example.org")).contains("address"));
        assert!(error_of(&two("slug-bbbbbbbb", ADDR_B, "youtube.com")).contains("domain"));
        assert!(error_of(&two("slug-bbbbbbbb", ADDR_B, "YouTube.com.")).contains("domain"));
    }

    #[test]
    fn rejects_overlapping_domains_between_clients() {
        assert!(error_of(&two("slug-bbbbbbbb", ADDR_B, "www.youtube.com")).contains("domain"));
        let reversed = config_with(&[
            client("slug-aaaaaaaa", ADDR_A, "m.youtube.com"),
            client("slug-bbbbbbbb", ADDR_B, "youtube.com"),
        ]);
        assert!(error_of(&reversed).contains("domain"));
        // Only whole labels overlap.
        load_str(&two("slug-bbbbbbbb", ADDR_B, "notyoutube.com")).unwrap();
        // One client may list a domain and its subdomain.
        let own = base().replace("[\"youtube.com\"]", "[\"youtube.com\", \"www.youtube.com\"]");
        load_str(&own).unwrap();
    }

    #[test]
    fn rejects_zero_price() {
        load_str(&base()).unwrap();
        let text = base().replace("price_sats_per_hour = 1000", "price_sats_per_hour = 0");
        assert!(error_of(&text).contains("price_sats_per_hour"));
    }

    #[test]
    fn rejects_zero_poll_interval() {
        let text = format!("[chain]\npoll_seconds = 0\n{}", base());
        assert!(error_of(&text).contains("poll_seconds"));
    }

    #[test]
    fn slug_must_be_url_safe_min_12_chars() {
        for good in ["abcdefghijkl", "AbC-123_xyz-9"] {
            load_str(&base().replace("slug-aaaaaaaa", good)).unwrap();
        }
        for bad in [
            "abcdefghijk",
            "abcdef/ghijkl",
            "abcdef ghijkl",
            "../abcdefghijkl",
            "abcdefghijkl.html",
            "žluťoučkýkůňúpěl",
        ] {
            assert!(error_of(&base().replace("slug-aaaaaaaa", bad)).contains("slug"), "{bad}");
        }
    }

    #[test]
    fn rejects_wrong_network_address() {
        let mainnet = Address::from_str(ADDR_A)
            .unwrap()
            .require_network(Network::Bitcoin)
            .unwrap();
        let testnet = Address::from_script(&mainnet.script_pubkey(), Network::Testnet)
            .unwrap()
            .to_string();
        let text = base().replace(ADDR_A, &testnet);
        assert!(error_of(&text).contains("address"));
        // The same address is fine on its own network, so only the network rejected it.
        load_str(&format!("[chain]\nnetwork = \"testnet\"\n{text}")).unwrap();
        assert!(error_of(&base().replace(ADDR_A, "not-an-address")).contains("address"));
        let unknown = format!("[chain]\nnetwork = \"litecoin\"\n{}", base());
        assert!(error_of(&unknown).contains("network"));
    }

    /// Throwaway key built at runtime so that no key-like literal lives in the repo.
    fn wif(version: u8, compressed: bool) -> String {
        let mut data = vec![version];
        data.extend([0x11; 32]);
        if compressed {
            data.push(1);
        }
        base58::encode_check(&data)
    }

    fn words(n: usize) -> String {
        let mut words = vec!["abandon"; n - 1];
        words.push("about");
        words.join(" ")
    }

    fn assert_private(text: &str, secret: &str) {
        let error = error_of(text);
        assert!(error.contains("PRIVATE"), "{error}\n{text}");
        assert!(!error.contains(secret), "error repeats the secret: {error}");
    }

    #[test]
    fn rejects_private_material() {
        load_str(&base()).unwrap();
        let label = "label = \"Test\"";
        let in_label = |s: &str| base().replace(label, &format!("label = \"{s}\""));

        let mut keys = vec![wif(0x80, true), wif(0x80, false), wif(0xef, true)];
        assert!(keys[0].starts_with(['K', 'L']));
        for prefix in ["xprv", "yprv", "zprv", "tprv", "uprv", "vprv"] {
            keys.push(format!("{prefix}{}", "A".repeat(40)));
        }
        for key in &keys {
            assert_private(&in_label(key), key);
            assert_private(&base().replace(ADDR_A, key), key);
            assert_private(&format!("# key: {key}\n{}", base()), key);
        }

        let seed = words(12);
        assert_private(&in_label(&seed), &seed);
        assert_private(&in_label(&words(24)), "abandon abandon");
        assert_private(&format!("# {seed}\n{}", base()), &seed);
        assert_private(&format!("{} # {seed}\n", base().trim_end()), &seed);
        // Split over two comment lines.
        let wrapped = format!("# {}\n# {}\n{}", words(6), words(6), base());
        assert_private(&wrapped, "abandon abandon");
        // Spelled with a TOML escape, visible only after parsing.
        assert_private(&in_label(&format!("\\u0061{}", &seed[1..])), &seed);
        // Broken TOML must not quote the offending line.
        assert_private(&format!("{}seed = {seed}\n", base()), &seed);
        assert_private(&format!("{seed}\n{}", base()), &seed);
        assert_private(&format!("{}key = {}\n", base(), keys[0]), &keys[0]);

        load_str(&in_label(&words(11))).unwrap();
    }

    /// Real BIP39 words, so that only the word-list check can catch them.
    const PHRASE: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";
    const PHRASE_CZ: &str = "abdikace abeceda adresa agrese akce aktovka alej alkohol amputace ananas andulka anekdota";

    #[test]
    fn rejects_seed_with_punctuation_or_other_wordlist() {
        let w: Vec<&str> = PHRASE.split(' ').collect();
        let forms = [
            format!("# seed = \"{PHRASE}\"\n{}", base()),
            format!("# {PHRASE}.\n{}", base()),
            format!("# \"{PHRASE}\"\n{}", base()),
            format!("# {}\n# {}\n{}", w[..6].join(" "), w[6..].join(" "), base()),
            format!("# {}\n{}", PHRASE.replace(' ', ", "), base()),
            base().replace("label = \"Test\"", &format!("label = \"seed: {PHRASE}.\"")),
            base().replace("label = \"Test\"", &format!("label = \"{PHRASE}\"")),
            format!("# {}\n{}", PHRASE.to_uppercase(), base()),
            format!("# {PHRASE_CZ}\n{}", base()),
        ];
        for text in forms {
            let error = error_of(&text);
            assert!(error.contains("PRIVATE"), "{error}\n{text}");
            assert!(error.contains("seed-list words") || error.contains("seed phrase"), "{error}");
            assert!(!error.contains("legal winner"), "{error}");
        }
        // A blank line ends the comment block.
        let split = format!("# {}\n\n# {}\n{}", w[..6].join(" "), w[6..].join(" "), base());
        load_str(&split).unwrap();
    }

    #[test]
    fn rejects_db_path_inside_site_dir() {
        let with = |top: &str| format!("{top}\n{}", base());
        for (site, db) in [
            ("site", "site/paygate.db"),
            ("/var/lib/paygate/site", "/var/lib/paygate/site/sub/x.db"),
            ("site", "./site/../site/x.db"),
            ("site", "site"),
            ("/srv/site", "/srv/site/../site/x.db"),
        ] {
            let text = with(&format!("site_dir = \"{site}\"\ndb_path = \"{db}\""));
            let error = error_of(&text);
            assert!(error.contains("db_path"), "{site} {db}: {error}");
        }
        for (site, db) in [
            ("site", "paygate.db"),
            ("site", "site2/paygate.db"),
            ("site", "site/../paygate.db"),
            ("/var/lib/paygate/site", "/var/lib/paygate/paygate.db"),
        ] {
            load_str(&with(&format!("site_dir = \"{site}\"\ndb_path = \"{db}\""))).unwrap();
        }
    }

    #[test]
    fn page_url_prefers_public_page_url() {
        let top = |extra: &str| format!("{extra}\n{}", base());
        let cfg = load_str(&top("")).unwrap();
        assert_eq!(cfg.page_url("s"), format!("{}/s/", cfg.status_base()));
        let cfg = load_str(&top("public_status_url = \"https://gate.example/\"")).unwrap();
        assert_eq!(cfg.page_url("s"), "https://gate.example/s/");
        let cfg = load_str(&top(
            "public_status_url = \"https://gate.example\"\npublic_page_url = \"https://me.github.io/paygate/\"",
        ))
        .unwrap();
        assert_eq!(cfg.page_url("s"), "https://me.github.io/paygate/s/");
        assert_eq!(cfg.status_base(), "https://gate.example");
        assert!(error_of(&top("public_page_url = \"javascript:alert(1)\"")).contains("public_page_url"));
    }

    #[test]
    fn rejects_tls_dir_inside_site_dir() {
        let with = |top: &str| format!("{top}\n{}", base());
        for (site, tls) in [
            ("site", "site/ca"),
            ("site", "./site/../site/ca/x"),
            ("/srv/site", "/srv/site"),
            ("/srv/site/public", "/srv"),
            ("site/public", "site"),
        ] {
            let text = with(&format!("site_dir = \"{site}\"\ntls_dir = \"{tls}\""));
            let error = error_of(&text);
            assert!(error.contains("tls_dir"), "{site} {tls}: {error}");
        }
        load_str(&with("site_dir = \"site\"\ntls_dir = \"ca\"")).unwrap();
        load_str(&with("site_dir = \"/srv/site\"\ntls_dir = \"/srv/site2\"")).unwrap();
        // A symlink does not hide the nesting.
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(real.join("ca")).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        let text = with(&format!(
            "site_dir = \"{}\"\ntls_dir = \"{}\"",
            real.display(),
            dir.path().join("link/ca").display()
        ));
        assert!(error_of(&text).contains("tls_dir"));
    }

    #[test]
    fn rejects_seed_split_over_array_items() {
        let w: Vec<&str> = PHRASE.split(' ').collect();
        assert_eq!(w.len(), 12);
        // One word per line, so no single line holds a phrase.
        let items: Vec<String> = w.iter().map(|word| format!("  \"{word}\",")).collect();
        let text = format!("allowed_origins = [\n{}\n]\n{}", items.join("\n"), base());
        let error = error_of(&text);
        assert!(error.contains("PRIVATE"), "{error}");
        assert!(!error.contains("legal winner"), "{error}");
        // Eleven items are not a phrase.
        let items: Vec<String> = w[..11].iter().map(|word| format!("  \"{word}\",")).collect();
        load_str(&format!("allowed_origins = [\n{}\n]\n{}", items.join("\n"), base())).unwrap();
    }

    #[test]
    fn rejects_seed_truncated_to_four_letters() {
        let short = "lega winn than year wave saus wort usef lega winn than yell";
        let uppercase = short.to_uppercase();
        let forms = [
            format!("# {short}\n{}", base()),
            format!("# seed: \"{short}\".\n{}", base()),
            format!("# {uppercase}\n{}", base()),
            base().replace("label = \"Test\"", &format!("label = \"{short}\"")),
            // Mixed full and truncated words.
            format!("# legal winn thank year wave saus worth usef legal winn thank yell\n{}", base()),
        ];
        for text in forms {
            let error = error_of(&text);
            assert!(error.contains("PRIVATE"), "{error}\n{text}");
            assert!(!error.contains("lega winn"), "{error}");
        }
        // Eleven in a row, or a longer non-word breaking the run, passes.
        load_str(&format!("# {}\n{}", short.rsplit_once(' ').unwrap().0, base())).unwrap();
        load_str(&format!("# {}\n{}", short.replacen("saus", "sausages", 1), base())).unwrap();
    }

    #[test]
    fn ordinary_comments_pass() {
        for comment in [
            "how long the window stays open after the payment arrives from the client address",
            "Public addresses only, never an xprv or seed.",
            "cena za hodinu je tisic satoshi a okno se otevre po prijeti platby klienta",
            "Cena za hodinu a minimum, okno se otevre po prijeti platby na adresu klienta.",
        ] {
            load_str(&format!("# {comment}\n{}", base())).unwrap();
        }
    }

    #[test]
    fn extended_key_prefix_needs_a_long_token() {
        load_str(&format!("# xprv is never needed\n{}", base())).unwrap();
        load_str(&base().replace("label = \"Test\"", "label = \"xprvshort\"")).unwrap();
        assert!(error_of(&base().replace("label = \"Test\"", &format!("label = \"xprv{}\"", "A".repeat(20))))
            .contains("PRIVATE"));
    }

    /// An extended key with an arbitrary version, so that no prefix gives it away.
    fn extended(version: [u8; 4], key_byte: u8) -> String {
        let mut data = version.to_vec();
        data.extend([0u8; 9]); // depth, fingerprint, child number
        data.extend([0x22; 32]); // chain code
        data.push(key_byte);
        data.extend([0x33; 32]);
        base58::encode_check(&data)
    }

    #[test]
    fn extended_private_key_with_unknown_version_is_rejected() {
        let private = extended([1, 2, 3, 4], 0x00);
        assert!(private.len() >= 100);
        assert_private(&base().replace("label = \"Test\"", &format!("label = \"{private}\"")), &private);
        assert_private(&format!("# {private}\n{}", base()), &private);
        // A public extended key (key byte 02) with the same odd version is fine.
        let public = extended([1, 2, 3, 4], 0x02);
        load_str(&base().replace("label = \"Test\"", &format!("label = \"{public}\""))).unwrap();
        // Prefixes in any letter case.
        for prefix in ["Yprv", "ZPRV", "Uprv", "vPrv", "XPRV"] {
            let key = format!("{prefix}{}", "A".repeat(40));
            assert_private(&base().replace("label = \"Test\"", &format!("label = \"{key}\"")), &key);
        }
        // Long ordinary text that is no base58 check string passes.
        load_str(&base().replace("label = \"Test\"", &format!("label = \"{}\"", "A".repeat(110)))).unwrap();
    }

    #[test]
    fn rejects_single_label_domain() {
        assert!(error_of(&base().replace("youtube.com", "com")).contains("domain"));
        load_str(&base().replace("youtube.com", "a.co")).unwrap();
    }

    #[test]
    fn rejects_unknown_fields_without_echoing_values() {
        let text = base().replace("[nextdns]\n", "[nextdns]\napi_key = \"test-key\"\n");
        let error = error_of(&text);
        assert!(error.contains("api_key"), "{error}");
        assert!(!error.contains("test-key"), "{error}");
        let error = error_of(&format!("{}broken = test-key\n", base()));
        assert!(!error.contains("test-key"), "{error}");
        assert!(error.contains("line "), "{error}");
    }

    #[test]
    fn normalizes_domains() {
        let cfg = load_str(&base().replace("youtube.com", "  YouTube.com. ")).unwrap();
        assert_eq!(cfg.clients[0].domains, ["youtube.com"]);
        let dup = base().replace("[\"youtube.com\"]", "[\"youtube.com\", \"YOUTUBE.COM.\"]");
        assert_eq!(load_str(&dup).unwrap().clients[0].domains, ["youtube.com"]);
        for bad in ["", ".", "https://youtube.com", "youtube.com/x", "youtube.com:80", "a..com"] {
            assert!(error_of(&base().replace("youtube.com", bad)).contains("domain"), "{bad}");
        }
    }

    #[test]
    fn client_for_host_matches_domain() {
        let cfg = load_str(&two("slug-bbbbbbbb", ADDR_B, "example.org")).unwrap();
        let slug = |host: &str| cfg.client_for_host(host).map(|c| c.slug.as_str());
        for host in [
            "youtube.com",
            "www.youtube.com",
            "a.b.youtube.com",
            "youtube.com:80",
            "YouTube.com.",
            "WWW.YouTube.com.:443",
        ] {
            assert_eq!(slug(host), Some("slug-aaaaaaaa"), "{host}");
        }
        assert_eq!(slug("example.org:8080"), Some("slug-bbbbbbbb"));
        for host in ["notyoutube.com", "youtube.com.evil.test", "com", "", ":80", "[::1]:80"] {
            assert_eq!(slug(host), None, "{host}");
        }
    }
}
