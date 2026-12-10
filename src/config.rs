use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_web_dir")]
    pub web_dir: String,
    #[serde(default = "default_db_path")]
    pub db_path: String,
    /// Extra origins allowed to call the API from a browser (GitHub Pages, Vercel).
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    pub tiers: Vec<Tier>,
    #[serde(default)]
    pub onchain: Option<OnchainConfig>,
    #[serde(default)]
    pub lightning: Option<LightningConfig>,
    #[serde(default)]
    pub triggers: Triggers,
    #[serde(default)]
    pub dev: DevConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Tier {
    pub id: String,
    pub label: String,
    pub minutes: i64,
    pub price_sats: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OnchainConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// "bitcoin", "testnet", "testnet4", "signet" or "regtest"
    #[serde(default = "default_network")]
    pub network: String,
    /// Account-level extended PUBLIC key (xpub/zpub/tpub/vpub). Never a private key.
    pub xpub: String,
    #[serde(default = "default_esplora")]
    pub esplora_url: String,
    /// 0 = accept as soon as the payment is seen in the mempool.
    #[serde(default)]
    pub min_confirmations: u32,
    #[serde(default = "default_onchain_expiry")]
    pub invoice_minutes: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LightningConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// LNbits instance, e.g. https://legend.lnbits.com
    pub lnbits_url: String,
    /// Invoice/read key. Prefer the LNBITS_INVOICE_KEY environment variable.
    #[serde(default)]
    pub invoice_key: Option<String>,
    #[serde(default = "default_ln_expiry")]
    pub invoice_minutes: i64,
}

/// What happens when the window opens or closes. Every entry runs; failures are logged and retried.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Triggers {
    #[serde(default)]
    pub on_open: Vec<Trigger>,
    #[serde(default)]
    pub on_close: Vec<Trigger>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    /// POST JSON {event, open_until, invoice_id} to a URL (Tasker/Join, n8n, Home Assistant, your own tool...)
    Webhook {
        url: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
    /// Run a program with arguments. Env PAYGATE_EVENT, PAYGATE_OPEN_UNTIL are set.
    Command { program: String, #[serde(default)] args: Vec<String> },
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DevConfig {
    /// Enables POST /api/invoice/{id}/mock-pay. Never turn on in production.
    #[serde(default)]
    pub mock_payments: bool,
}

fn yes() -> bool { true }
fn default_listen() -> String { "0.0.0.0:8080".into() }
fn default_web_dir() -> String { "web".into() }
fn default_db_path() -> String { "paygate.db".into() }
fn default_network() -> String { "bitcoin".into() }
fn default_esplora() -> String { "https://mempool.space/api".into() }
fn default_onchain_expiry() -> i64 { 60 }
fn default_ln_expiry() -> i64 { 15 }

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).context("invalid config")?;
        if let Some(ln) = cfg.lightning.as_mut() {
            if let Ok(k) = std::env::var("LNBITS_INVOICE_KEY") {
                ln.invoice_key = Some(k);
            }
        }
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if self.tiers.is_empty() {
            bail!("at least one [[tiers]] entry is required");
        }
        for t in &self.tiers {
            if t.minutes <= 0 || t.price_sats == 0 {
                bail!("tier {} needs minutes > 0 and price_sats > 0", t.id);
            }
        }
        if !self.onchain_enabled() && !self.lightning_enabled() && !self.dev.mock_payments {
            bail!("enable [onchain] or [lightning] (or dev.mock_payments for testing)");
        }
        if let Some(ln) = &self.lightning {
            if ln.enabled && ln.invoice_key.as_deref().unwrap_or("").is_empty() {
                bail!("lightning enabled but no LNBITS_INVOICE_KEY set");
            }
        }
        Ok(())
    }

    pub fn onchain_enabled(&self) -> bool {
        self.onchain.as_ref().map(|o| o.enabled).unwrap_or(false)
    }
    pub fn lightning_enabled(&self) -> bool {
        self.lightning.as_ref().map(|l| l.enabled).unwrap_or(false)
    }
    pub fn tier(&self, id: &str) -> Option<&Tier> {
        self.tiers.iter().find(|t| t.id == id)
    }
}
