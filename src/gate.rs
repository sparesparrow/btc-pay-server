use crate::config::{Config, Trigger};
use crate::db::{Db, Invoice, Method};
use crate::lightning::Lightning;
use crate::onchain::Onchain;
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use log::{error, info, warn};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Late payments to an expired invoice are still honoured for this long.
pub const LATE_GRACE_HOURS: i64 = 24;
/// An unpaid on-chain address is handed out again only after this long.
pub const REUSE_AFTER_HOURS: i64 = 72;
const TICK: Duration = Duration::from_secs(5);
const ONCHAIN_CHECK_EVERY: Duration = Duration::from_secs(20);
const TRIGGER_RETRY_EVERY: Duration = Duration::from_secs(30);

pub struct Gate {
    pub cfg: Config,
    pub db: Db,
    pub onchain: Option<Onchain>,
    pub lightning: Option<Lightning>,
    http: reqwest::Client,
    last_checked: Mutex<HashMap<String, Instant>>,
    last_trigger_fail: Mutex<Option<Instant>>,
}

impl Gate {
    pub fn new(cfg: Config) -> Result<Arc<Self>> {
        let db = Db::open(&cfg.db_path)?;
        let onchain = match &cfg.onchain {
            Some(o) if o.enabled => Some(Onchain::new(&o.xpub, &o.network, &o.esplora_url, o.min_confirmations)?),
            _ => None,
        };
        let lightning = match &cfg.lightning {
            Some(l) if l.enabled => Some(Lightning::new(&l.lnbits_url, l.invoice_key.as_deref().unwrap_or(""))?),
            _ => None,
        };
        Ok(Arc::new(Gate {
            cfg,
            db,
            onchain,
            lightning,
            http: reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?,
            last_checked: Mutex::new(HashMap::new()),
            last_trigger_fail: Mutex::new(None),
        }))
    }

    pub fn methods(&self) -> Vec<&'static str> {
        let mut m = vec![];
        if self.lightning.is_some() {
            m.push("lightning");
        }
        if self.onchain.is_some() {
            m.push("onchain");
        }
        if self.cfg.dev.mock_payments {
            m.push("mock");
        }
        m
    }

    pub async fn create_invoice(&self, tier_id: &str, method: &str) -> Result<Invoice> {
        let tier = self.cfg.tier(tier_id).ok_or_else(|| anyhow!("unknown tier"))?.clone();
        let method = Method::parse(method).ok_or_else(|| anyhow!("unknown method"))?;
        let now = Utc::now();
        let id = uuid::Uuid::new_v4().to_string();
        let memo = format!("Paygate {}", tier.label);
        let mut inv = Invoice {
            id,
            tier_id: tier.id.clone(),
            minutes: tier.minutes,
            amount_sats: tier.price_sats,
            method: method.clone(),
            pay_to: String::new(),
            derivation_index: None,
            baseline_sats: 0,
            payment_hash: None,
            status: "pending".into(),
            created_at: now,
            expires_at: now,
            paid_at: None,
        };
        match method {
            Method::Onchain => {
                let oc = self.onchain.as_ref().ok_or_else(|| anyhow!("on-chain payments are disabled"))?;
                let idx = self.db.next_derivation_index(now, REUSE_AFTER_HOURS)?;
                let addr = oc.address(idx)?.to_string();
                inv.baseline_sats = oc.baseline_sats(&addr).await?;
                inv.pay_to = addr;
                inv.derivation_index = Some(idx);
                inv.expires_at = now + chrono::Duration::minutes(self.cfg.onchain.as_ref().unwrap().invoice_minutes);
            }
            Method::Lightning => {
                let ln = self.lightning.as_ref().ok_or_else(|| anyhow!("Lightning payments are disabled"))?;
                let minutes = self.cfg.lightning.as_ref().unwrap().invoice_minutes;
                let li = ln.create(tier.price_sats, &memo, minutes * 60).await?;
                inv.pay_to = li.bolt11;
                inv.payment_hash = Some(li.payment_hash);
                inv.expires_at = now + chrono::Duration::minutes(minutes);
            }
            Method::Mock => {
                if !self.cfg.dev.mock_payments {
                    bail!("mock payments are disabled");
                }
                inv.pay_to = format!("mock:{}", inv.id);
                inv.expires_at = now + chrono::Duration::minutes(15);
            }
        }
        self.db.insert_invoice(&inv)?;
        info!("invoice {} created: {} sats via {}", inv.id, inv.amount_sats, inv.method.as_str());
        Ok(inv)
    }

    /// URI a wallet understands (bitcoin:… or lightning:…).
    pub fn payment_uri(&self, inv: &Invoice) -> String {
        match inv.method {
            Method::Onchain => self
                .onchain
                .as_ref()
                .map(|o| o.bip21(&inv.pay_to, inv.amount_sats, "Paygate"))
                .unwrap_or_else(|| format!("bitcoin:{}", inv.pay_to)),
            Method::Lightning => format!("lightning:{}", inv.pay_to),
            Method::Mock => inv.pay_to.clone(),
        }
    }

    async fn is_paid(&self, inv: &Invoice) -> Result<bool> {
        match inv.method {
            Method::Onchain => {
                let oc = self.onchain.as_ref().ok_or_else(|| anyhow!("on-chain disabled"))?;
                let got = oc.received_sats(&inv.pay_to).await?;
                Ok(got.saturating_sub(inv.baseline_sats) >= inv.amount_sats)
            }
            Method::Lightning => {
                let ln = self.lightning.as_ref().ok_or_else(|| anyhow!("Lightning disabled"))?;
                ln.is_paid(inv.payment_hash.as_deref().unwrap_or("")).await
            }
            Method::Mock => Ok(false),
        }
    }

    /// Marks paid and extends the window. Returns the new end of the window.
    pub fn settle(&self, inv: &Invoice) -> Result<Option<DateTime<Utc>>> {
        let until = self.db.mark_paid_and_extend(inv, Utc::now())?;
        if let Some(u) = until {
            info!("invoice {} paid, window open until {}", inv.id, u);
        }
        Ok(until)
    }

    async fn check_payments(&self) {
        let now = Utc::now();
        if let Err(e) = self.db.expire_invoices(now) {
            error!("expire: {e}");
        }
        let list = match self.db.invoices_to_check(now, LATE_GRACE_HOURS) {
            Ok(l) => l,
            Err(e) => return error!("list invoices: {e}"),
        };
        for inv in list {
            if inv.method == Method::Onchain {
                let mut lc = self.last_checked.lock().unwrap();
                if lc.get(&inv.id).map(|t| t.elapsed() < ONCHAIN_CHECK_EVERY).unwrap_or(false) {
                    continue;
                }
                lc.insert(inv.id.clone(), Instant::now());
            }
            match self.is_paid(&inv).await {
                Ok(true) => {
                    if let Err(e) = self.settle(&inv) {
                        error!("settle {}: {e}", inv.id);
                    }
                }
                Ok(false) => {}
                Err(e) => warn!("check {}: {e}", inv.id),
            }
        }
    }

    /// Runs on_open / on_close so the outside world matches the window state.
    pub async fn reconcile(&self) {
        if let Some(t) = *self.last_trigger_fail.lock().unwrap() {
            if t.elapsed() < TRIGGER_RETRY_EVERY {
                return;
            }
        }
        let w = match self.db.window() {
            Ok(w) => w,
            Err(e) => return error!("window: {e}"),
        };
        let now = Utc::now();
        let open = w.open_until.map(|u| u > now).unwrap_or(false);
        let res = if open && !w.triggered_open {
            self.fire("open", w.open_until).await.and_then(|_| self.db.mark_opened())
        } else if !open && w.triggered_open {
            match self.fire("close", None).await {
                Ok(()) => match self.db.mark_closed_if_expired(Utc::now(), true) {
                    // Extended while closing: the device is closed now, so open again next tick.
                    Ok(false) => self.db.set_triggered(false),
                    Ok(true) => Ok(()),
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        } else if !open && w.open_until.is_some() {
            self.db.mark_closed_if_expired(now, false).map(|_| ())
        } else {
            Ok(())
        };
        if let Err(e) = res {
            error!("trigger failed, retrying in {}s: {e}", TRIGGER_RETRY_EVERY.as_secs());
            *self.last_trigger_fail.lock().unwrap() = Some(Instant::now());
            let _ = self.db.add_event("trigger_failed", w.open_until, None);
        } else {
            *self.last_trigger_fail.lock().unwrap() = None;
        }
    }

    async fn fire(&self, event: &str, open_until: Option<DateTime<Utc>>) -> Result<()> {
        let list = if event == "open" { &self.cfg.triggers.on_open } else { &self.cfg.triggers.on_close };
        let until = open_until.map(|u| u.to_rfc3339()).unwrap_or_default();
        for t in list {
            match t {
                Trigger::Webhook { url, headers } => {
                    let mut req = self.http.post(url).json(&json!({
                        "event": event,
                        "open_until": open_until,
                        "at": Utc::now(),
                    }));
                    for (k, v) in headers {
                        req = req.header(k, expand_env(v));
                    }
                    req.send().await?.error_for_status()?;
                }
                Trigger::Command { program, args } => {
                    let out = tokio::time::timeout(
                        Duration::from_secs(60),
                        tokio::process::Command::new(program)
                            .args(args)
                            .env("PAYGATE_EVENT", event)
                            .env("PAYGATE_OPEN_UNTIL", &until)
                            .output(),
                    )
                    .await
                    .map_err(|_| anyhow!("{program} timed out"))??;
                    if !out.status.success() {
                        bail!("{program} exited with {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim());
                    }
                }
            }
        }
        info!("window {event}: {} trigger(s) ran", list.len());
        Ok(())
    }

    pub fn spawn_worker(self: &Arc<Self>) {
        let g = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                g.check_payments().await;
                g.reconcile().await;
                tokio::time::sleep(TICK).await;
            }
        });
    }
}

/// "${NAME}" inside a header value is replaced by that environment variable (keeps secrets out of the config).
fn expand_env(v: &str) -> String {
    if let (Some(s), Some(e)) = (v.find("${"), v.find('}')) {
        if s < e {
            let name = &v[s + 2..e];
            let val = std::env::var(name).unwrap_or_default();
            return format!("{}{}{}", &v[..s], val, expand_env(&v[e + 1..]));
        }
    }
    v.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_expansion() {
        std::env::set_var("PG_TEST_TOKEN", "abc");
        assert_eq!(expand_env("Bearer ${PG_TEST_TOKEN}"), "Bearer abc");
        assert_eq!(expand_env("plain"), "plain");
    }
}
