//! The loop: credit incoming payments, then make NextDNS match the windows.

use crate::config::{Client, Config};
use crate::credit::minutes_for;
use crate::ledger::Ledger;
use crate::nextdns::NextDns;
use crate::onchain::ChainSource;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use log::{info, warn};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);
/// The closed state is confirmed with NextDNS again every this many ticks.
const REASSERT_EVERY: u64 = 60;
/// Failed closes in a row before the webhook hears of it.
const CLOSE_FAILED_AFTER: u32 = 3;

/// What one tick did. `credited` holds `(slug, txid)`, the others slugs.
#[derive(Debug, Default)]
pub struct TickReport {
    pub credited: Vec<(String, String)>,
    pub opened: Vec<String>,
    pub closed: Vec<String>,
    pub errors: Vec<String>,
}

pub struct Watcher {
    cfg: Arc<Config>,
    chain: Arc<dyn ChainSource>,
    ledger: Arc<Ledger>,
    nextdns: Arc<NextDns>,
    http: reqwest::Client,
    closed_on_start: bool,
    ticks: u64,
    /// Failed closes in a row, per slug.
    close_failures: HashMap<String, u32>,
}

impl Watcher {
    /// For a long-running process. A dry run, or a crash during an apply, may have left
    /// `applied` set while NextDNS differs; applying again is idempotent.
    pub fn new(
        cfg: Arc<Config>,
        chain: Arc<dyn ChainSource>,
        ledger: Arc<Ledger>,
        nextdns: Arc<NextDns>,
    ) -> Watcher {
        if let Err(e) = ledger.reset_applied() {
            warn!("cannot reset applied flags: {e:#}");
        }
        Self::resume(cfg, chain, ledger, nextdns)
    }

    /// For one scheduled pass (`paygate tick`): every run is a new process, so `applied`
    /// is trusted; resetting it would reopen, and notify, every open window each run.
    pub fn resume(
        cfg: Arc<Config>,
        chain: Arc<dyn ChainSource>,
        ledger: Arc<Ledger>,
        nextdns: Arc<NextDns>,
    ) -> Watcher {
        Watcher {
            cfg,
            chain,
            ledger,
            nextdns,
            http: reqwest::Client::builder()
                .timeout(WEBHOOK_TIMEOUT)
                .build()
                .expect("TLS backend of the HTTP client"),
            closed_on_start: false,
            ticks: 0,
            close_failures: HashMap::new(),
        }
    }

    /// One round: payments of all clients first, then the windows. Failures are
    /// reported, never fatal, and retried by the next tick.
    pub async fn tick(&mut self, now: DateTime<Utc>) -> TickReport {
        let mut report = TickReport::default();
        // Someone may have changed NextDNS by hand: confirm the closed state now and then.
        let before = self.ticks;
        self.ticks += 1;
        if before > 0 && before % REASSERT_EVERY == 0 {
            self.closed_on_start = false;
        }
        self.credit_payments(now, &mut report).await;
        self.close_on_start(now, &mut report).await;
        self.reconcile(now, &mut report).await;
        report
    }

    /// Ticks every `chain.poll_seconds`, forever.
    pub async fn run(mut self) {
        let pause = Duration::from_secs(self.cfg.chain.poll_seconds);
        loop {
            let report = self.tick(Utc::now()).await;
            for (slug, txid) in &report.credited {
                info!("{slug}: credited payment {txid}");
            }
            for slug in &report.opened {
                info!("{slug}: opened");
            }
            for slug in &report.closed {
                info!("{slug}: closed");
            }
            for error in &report.errors {
                warn!("{error}");
            }
            tokio::time::sleep(pause).await;
        }
    }

    async fn credit_payments(&self, now: DateTime<Utc>, report: &mut TickReport) {
        for client in &self.cfg.clients {
            let slug = &client.slug;
            let payments = match self.chain.incoming(&client.address).await {
                Ok(payments) => payments,
                Err(e) => {
                    report.errors.push(format!("{slug}: {e:#}"));
                    continue;
                }
            };
            for payment in payments {
                if payment.confirmations < self.cfg.chain.min_confirmations {
                    continue;
                }
                let minutes =
                    minutes_for(payment.sats, client.price_sats_per_hour, client.min_sats);
                match self.ledger.record_payment(slug, &payment, minutes, now) {
                    Ok(Some(_)) => report.credited.push((slug.clone(), payment.txid)),
                    Ok(None) => {}
                    Err(e) => report
                        .errors
                        .push(format!("{slug}: payment {}: {e:#}", payment.txid)),
                }
            }
        }
    }

    /// A client that never paid has no window row, so reconciling alone would
    /// never close it. Repeated until it has succeeded once.
    async fn close_on_start(&mut self, now: DateTime<Utc>, report: &mut TickReport) {
        if self.closed_on_start {
            return;
        }
        let open: Vec<String> = match self.ledger.windows() {
            Ok(rows) => rows
                .into_iter()
                .filter(|row| row.open_until.is_some_and(|until| until > now))
                .map(|row| row.slug)
                .collect(),
            Err(e) => return report.errors.push(format!("ledger: {e:#}")),
        };
        match self.nextdns.ensure_closed_on_start(&self.cfg, &open).await {
            Ok(()) => self.closed_on_start = true,
            Err(e) => report.errors.push(format!("{e:#}")),
        }
    }

    async fn reconcile(&mut self, now: DateTime<Utc>, report: &mut TickReport) {
        let rows = match self.ledger.windows() {
            Ok(rows) => rows,
            Err(e) => return report.errors.push(format!("ledger: {e:#}")),
        };
        let cfg = Arc::clone(&self.cfg);
        for row in rows {
            // A client removed from the config keeps its row.
            let Some(client) = cfg.client(&row.slug) else {
                continue;
            };
            let result = match row.open_until {
                Some(until) if until > now => {
                    if row.applied {
                        Ok(())
                    } else {
                        self.open(client, until, report).await
                    }
                }
                // Ended: close even if opening never fully succeeded.
                Some(_) => {
                    let result = self.close(client, now, report).await;
                    self.note_close(client, result.is_err()).await;
                    result
                }
                None => Ok(()),
            };
            if let Err(e) = result {
                report.errors.push(format!("{}: {e:#}", row.slug));
            }
        }
    }

    /// Counts failed closes in a row; the webhook hears of it once per streak.
    async fn note_close(&mut self, client: &Client, failed: bool) {
        let streak = if failed {
            let count = self.close_failures.entry(client.slug.clone()).or_insert(0);
            *count += 1;
            *count
        } else {
            self.close_failures.remove(&client.slug);
            0
        };
        if streak == CLOSE_FAILED_AFTER {
            if let Some(url) = &client.webhook {
                if let Err(e) = self.post_webhook(url, json!({"event": "close_failed", "slug": client.slug})).await {
                    warn!("{}: {e:#}", client.slug);
                }
            }
        }
    }

    async fn open(
        &self,
        client: &Client,
        until: DateTime<Utc>,
        report: &mut TickReport,
    ) -> Result<()> {
        self.nextdns.apply(client, true, &self.cfg.nextdns.gate_ips).await?;
        self.ledger.set_applied(&client.slug, true)?;
        report.opened.push(client.slug.clone());
        if let Some(url) = &client.webhook {
            self.notify_open(url, &client.slug, until).await?;
        }
        Ok(())
    }

    async fn close(
        &self,
        client: &Client,
        now: DateTime<Utc>,
        report: &mut TickReport,
    ) -> Result<()> {
        // Cleared first: after a partial close, a new payment has to reopen.
        self.ledger.set_applied(&client.slug, false)?;
        self.nextdns.apply(client, false, &self.cfg.nextdns.gate_ips).await?;
        // `false` means extended meanwhile; not applied, so the next tick reopens.
        if self.ledger.close_if_expired(&client.slug, now)? {
            report.closed.push(client.slug.clone());
        }
        Ok(())
    }

    async fn notify_open(&self, url: &str, slug: &str, until: DateTime<Utc>) -> Result<()> {
        self.post_webhook(url, json!({"event": "open", "slug": slug, "open_until": until}))
            .await
    }

    async fn post_webhook(&self, url: &str, body: serde_json::Value) -> Result<()> {
        self.http
            .post(url)
            .json(&body)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            // Webhook URLs often carry a key.
            .map_err(|e| e.without_url())
            .context("webhook failed")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChainConfig, Mode, NextDnsConfig};
    use crate::ledger::WindowRow;
    use crate::onchain::{Incoming, IncomingFuture};
    use anyhow::anyhow;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tempfile::TempDir;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const SLUG: &str = "slug-aaaaaaaa";
    const ADDR: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const OTHER_ADDR: &str = "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g";

    /// Address to its transactions; `None` is a failing lookup.
    #[derive(Default)]
    struct FakeChain(Mutex<HashMap<String, Option<Vec<Incoming>>>>);

    impl FakeChain {
        fn set(&self, address: &str, list: Option<Vec<Incoming>>) {
            self.0.lock().unwrap().insert(address.into(), list);
        }
    }

    impl ChainSource for FakeChain {
        fn incoming<'a>(&'a self, address: &'a str) -> IncomingFuture<'a> {
            let list = self.0.lock().unwrap().get(address).cloned();
            Box::pin(async move {
                list.unwrap_or_else(|| Some(Vec::new()))
                    .ok_or_else(|| anyhow!("esplora is down"))
            })
        }
    }

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + minutes * 60, 0).unwrap()
    }

    fn tx(txid: &str, sats: u64) -> Incoming {
        Incoming {
            txid: txid.into(),
            sats,
            confirmations: 0,
            spends: vec![format!("funding-{txid}:0")],
        }
    }

    fn client(slug: &str, address: &str, mode: Mode, domains: &[&str]) -> Client {
        Client {
            slug: slug.into(),
            label: "Test".into(),
            address: address.into(),
            domains: domains.iter().map(|d| d.to_string()).collect(),
            mode,
            price_sats_per_hour: 1000,
            min_sats: 500,
            links: Vec::new(),
            webhook: None,
        }
    }

    fn paused() -> Client {
        client(SLUG, ADDR, Mode::DenylistPause, &["a.example"])
    }

    struct Rig {
        dir: TempDir,
        server: MockServer,
        chain: Arc<FakeChain>,
        cfg: Config,
    }

    impl Rig {
        async fn new(clients: Vec<Client>) -> Rig {
            Rig {
                dir: TempDir::new().unwrap(),
                server: MockServer::start().await,
                chain: Arc::default(),
                cfg: Config {
                    listen: "127.0.0.1:0".into(),
                    site_dir: "site".into(),
                    db_path: "paygate.db".into(),
                    tls_dir: "ca".into(),
                    public_status_url: None,
                    public_page_url: None,
                    allowed_origins: Vec::new(),
                    chain: ChainConfig::default(),
                    nextdns: NextDnsConfig {
                        profile: "abc123".into(),
                        dry_run: false,
                        gate_ips: vec!["192.168.1.10".parse().unwrap()],
                    },
                    clients,
                },
            }
        }

        /// A fresh process over the same database.
        fn start(&self) -> (Watcher, Arc<Ledger>) {
            self.start_with(|dns| dns)
        }

        fn start_with(&self, tune: impl FnOnce(NextDns) -> NextDns) -> (Watcher, Arc<Ledger>) {
            let ledger = Arc::new(Ledger::open(&self.dir.path().join("paygate.db")).unwrap());
            let nextdns = tune(
                NextDns::new(
                    "test-key".into(),
                    "abc123".into(),
                    self.server.uri(),
                    self.cfg.nextdns.dry_run,
                )
                .with_ledger(ledger.clone()),
            );
            let watcher = Watcher::new(
                Arc::new(self.cfg.clone()),
                self.chain.clone(),
                ledger.clone(),
                Arc::new(nextdns),
            );
            (watcher, ledger)
        }

        /// NextDNS accepting every change; mount more specific failures first.
        async fn accept_all(&self) {
            Mock::given(method("PATCH"))
                .respond_with(ResponseTemplate::new(204))
                .mount(&self.server)
                .await;
        }

        /// `(domain, active)` of every denylist change; `active` means blocked.
        async fn patches(&self) -> Vec<(String, bool)> {
            let requests = self.server.received_requests().await.unwrap();
            requests
                .iter()
                .filter(|r| r.method.as_str() == "PATCH")
                .map(|r| {
                    let domain = r.url.path().rsplit('/').next().unwrap().to_string();
                    let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                    (domain, body["active"].as_bool().unwrap())
                })
                .collect()
        }
    }

    fn change(domain: &str, active: bool) -> (String, bool) {
        (domain.to_string(), active)
    }

    const BLOCK: bool = true;
    const ALLOW: bool = false;

    fn window(ledger: &Ledger) -> WindowRow {
        ledger.windows().unwrap().remove(0)
    }

    #[tokio::test]
    async fn payment_opens_window_and_calls_nextdns() {
        let rig = Rig::new(vec![paused()]).await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        let (mut watcher, ledger) = rig.start();

        let report = watcher.tick(at(0)).await;
        assert_eq!(report.credited, [(SLUG.to_string(), "t1".to_string())]);
        assert_eq!(report.opened, [SLUG]);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(window(&ledger).open_until, Some(at(60)));
        assert!(window(&ledger).applied);

        // The same transaction again changes nothing.
        let report = watcher.tick(at(1)).await;
        assert!(report.credited.is_empty() && report.opened.is_empty());
        assert_eq!(rig.patches().await, [change("a.example", ALLOW)]);
    }

    #[tokio::test]
    async fn below_min_sats_does_not_open() {
        let rig = Rig::new(vec![paused()]).await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 499)]));
        let (mut watcher, ledger) = rig.start();

        let report = watcher.tick(at(0)).await;
        assert!(report.credited.is_empty() && report.opened.is_empty());
        assert!(ledger.windows().unwrap().is_empty());
        assert_eq!(rig.patches().await, [change("a.example", BLOCK)]);
    }

    #[tokio::test]
    async fn window_closes_after_expiry() {
        let rig = Rig::new(vec![paused()]).await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        let (mut watcher, ledger) = rig.start();
        watcher.tick(at(0)).await;

        assert!(watcher.tick(at(59)).await.closed.is_empty());
        assert_eq!(watcher.tick(at(60)).await.closed, [SLUG]);
        let row = window(&ledger);
        assert_eq!((row.open_until, row.applied), (None, false));
        assert!(watcher.tick(at(61)).await.closed.is_empty());
        assert_eq!(
            rig.patches().await,
            [change("a.example", ALLOW), change("a.example", BLOCK)]
        );
    }

    #[tokio::test]
    async fn restart_keeps_window_and_closes_later() {
        let rig = Rig::new(vec![paused()]).await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        {
            let (mut watcher, _ledger) = rig.start();
            watcher.tick(at(0)).await;
        }

        let (mut watcher, ledger) = rig.start();
        let report = watcher.tick(at(30)).await;
        assert!(report.credited.is_empty() && report.closed.is_empty());
        assert_eq!(window(&ledger).open_until, Some(at(60)));
        // `applied` is not trusted across a restart: NextDNS is told again.
        assert_eq!(
            rig.patches().await,
            [change("a.example", ALLOW), change("a.example", ALLOW)]
        );

        assert_eq!(watcher.tick(at(61)).await.closed, [SLUG]);
        assert_eq!(rig.patches().await.last(), Some(&change("a.example", BLOCK)));
    }

    #[tokio::test]
    async fn restart_after_expiry_closes_on_first_tick() {
        let rig = Rig::new(vec![paused()]).await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        {
            let (mut watcher, _ledger) = rig.start();
            watcher.tick(at(0)).await;
        }

        // Down past the end of the window.
        let (mut watcher, ledger) = rig.start();
        let report = watcher.tick(at(90)).await;
        assert_eq!(report.closed, [SLUG]);
        assert_eq!(rig.patches().await.last(), Some(&change("a.example", BLOCK)));
        assert_eq!(window(&ledger).open_until, None);
    }

    #[tokio::test]
    async fn dry_run_then_real_restart_applies_open_window() {
        let mut rig = Rig::new(vec![paused()]).await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        rig.cfg.nextdns.dry_run = true;
        {
            let (mut watcher, ledger) = rig.start();
            watcher.tick(at(0)).await;
            assert!(window(&ledger).applied);
        }
        assert!(rig.patches().await.is_empty());

        rig.cfg.nextdns.dry_run = false;
        let (mut watcher, _ledger) = rig.start();
        let report = watcher.tick(at(1)).await;
        assert_eq!(report.opened, [SLUG]);
        assert_eq!(rig.patches().await, [change("a.example", ALLOW)]);
    }

    #[tokio::test]
    async fn retries_after_nextdns_error() {
        let rig = Rig::new(vec![paused()]).await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&rig.server)
            .await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        let (mut watcher, ledger) = rig.start();

        let report = watcher.tick(at(0)).await;
        assert!(report.opened.is_empty());
        assert!(report.errors[0].contains("a.example"), "{:?}", report.errors);
        assert!(!window(&ledger).applied);

        let report = watcher.tick(at(1)).await;
        assert_eq!(report.opened, [SLUG]);
        assert!(window(&ledger).applied);
    }

    #[tokio::test]
    async fn retries_after_nextdns_timeout() {
        let rig = Rig::new(vec![paused()]).await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_millis(600)))
            .up_to_n_times(1)
            .mount(&rig.server)
            .await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        let (mut watcher, ledger) =
            rig.start_with(|dns| dns.with_timeout(Duration::from_millis(100)));

        let report = watcher.tick(at(0)).await;
        assert!(report.opened.is_empty());
        assert!(!report.errors.is_empty());
        assert!(!window(&ledger).applied);

        let report = watcher.tick(at(1)).await;
        assert_eq!(report.opened, [SLUG]);
        assert!(window(&ledger).applied);
    }

    #[tokio::test]
    async fn chain_error_credits_nothing() {
        let rig = Rig::new(vec![
            paused(),
            client("slug-bbbbbbbb", OTHER_ADDR, Mode::DenylistPause, &["b.example"]),
        ])
        .await;
        rig.accept_all().await;
        rig.chain.set(ADDR, None);
        let (mut watcher, ledger) = rig.start();

        let report = watcher.tick(at(0)).await;
        assert!(report.credited.is_empty() && report.opened.is_empty());
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains(SLUG), "{:?}", report.errors);
        assert!(ledger.windows().unwrap().is_empty());

        // One failing lookup does not stop the other clients.
        rig.chain.set(OTHER_ADDR, Some(vec![tx("t2", 1000)]));
        let report = watcher.tick(at(1)).await;
        assert_eq!(report.opened, ["slug-bbbbbbbb"]);
    }

    #[tokio::test]
    async fn payment_during_close_reopens() {
        let rig = Rig::new(vec![paused()]).await;
        let (mut watcher, ledger) = rig.start();
        let paying = ledger.clone();
        Mock::given(method("PATCH"))
            .and(body_json(json!({"active": true})))
            .respond_with(move |_: &Request| {
                // The payment lands while the domain is being blocked.
                paying
                    .record_payment(SLUG, &tx("t2", 1000), 60, at(60))
                    .unwrap();
                ResponseTemplate::new(204)
            })
            .mount(&rig.server)
            .await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        watcher.tick(at(0)).await;

        let report = watcher.tick(at(60)).await;
        assert!(report.closed.is_empty());
        assert_eq!(window(&ledger).open_until, Some(at(120)));
        assert!(!window(&ledger).applied);

        assert_eq!(watcher.tick(at(61)).await.opened, [SLUG]);
        assert_eq!(
            rig.patches().await,
            [
                change("a.example", ALLOW),
                change("a.example", BLOCK),
                change("a.example", ALLOW)
            ]
        );
    }

    #[tokio::test]
    async fn respects_min_confirmations() {
        let mut rig = Rig::new(vec![paused()]).await;
        rig.cfg.chain.min_confirmations = 2;
        rig.accept_all().await;
        let (mut watcher, ledger) = rig.start();
        let mut payment = tx("t1", 1000);
        for (confirmations, credited) in [(0, 0), (1, 0), (2, 1), (3, 0)] {
            payment.confirmations = confirmations;
            rig.chain.set(ADDR, Some(vec![payment.clone()]));
            let report = watcher.tick(at(i64::from(confirmations))).await;
            assert_eq!(report.credited.len(), credited, "{confirmations}");
        }
        assert_eq!(window(&ledger).open_until, Some(at(62)));
    }

    #[tokio::test]
    async fn partial_open_then_expiry_still_closes() {
        let domains = ["a.example", "b.example"];
        let rig = Rig::new(vec![client(SLUG, ADDR, Mode::DenylistPause, &domains)]).await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/b.example"))
            .and(body_json(json!({"active": false})))
            .respond_with(ResponseTemplate::new(500))
            .mount(&rig.server)
            .await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        let (mut watcher, ledger) = rig.start();

        assert!(watcher.tick(at(0)).await.opened.is_empty());
        assert!(!window(&ledger).applied);
        assert_eq!(watcher.tick(at(60)).await.closed, [SLUG]);
        assert_eq!(window(&ledger).open_until, None);
        let patches = rig.patches().await;
        assert_eq!(
            patches[patches.len() - 2..],
            [change("a.example", BLOCK), change("b.example", BLOCK)]
        );
    }

    #[tokio::test]
    async fn payment_after_a_failed_close_reopens() {
        let domains = ["a.example", "b.example"];
        let rig = Rig::new(vec![client(SLUG, ADDR, Mode::DenylistPause, &domains)]).await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/b.example"))
            .and(body_json(json!({"active": true})))
            .respond_with(ResponseTemplate::new(500))
            .mount(&rig.server)
            .await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        let (mut watcher, ledger) = rig.start();
        watcher.tick(at(0)).await;

        // a.example gets blocked, b.example does not: the window stays to be closed.
        let report = watcher.tick(at(60)).await;
        assert!(report.closed.is_empty() && !report.errors.is_empty());
        assert_eq!(window(&ledger).open_until, Some(at(60)));

        // A new payment has to unblock a.example again.
        rig.chain.set(ADDR, Some(vec![tx("t2", 1000)]));
        assert_eq!(watcher.tick(at(61)).await.opened, [SLUG]);
        let patches = rig.patches().await;
        assert_eq!(
            patches[patches.len() - 2..],
            [change("a.example", ALLOW), change("b.example", ALLOW)]
        );
    }

    #[tokio::test]
    async fn never_paid_client_is_closed_on_start_until_it_succeeds() {
        let rewriting = client(SLUG, ADDR, Mode::RewriteToGate, &["a.example"]);
        let rig = Rig::new(vec![rewriting]).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .mount(&rig.server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&rig.server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"id": "r1"}})))
            .expect(1)
            .mount(&rig.server)
            .await;
        let (mut watcher, _ledger) = rig.start();

        assert_eq!(watcher.tick(at(0)).await.errors.len(), 1);
        assert!(watcher.tick(at(1)).await.errors.is_empty());
        assert!(watcher.tick(at(2)).await.errors.is_empty());
        let requests = rig.server.received_requests().await.unwrap();
        assert_eq!(requests.iter().filter(|r| r.method.as_str() == "POST").count(), 2);
    }

    /// A NextDNS that keeps its rewrites, as the real one does.
    struct StatefulRewrites(Arc<Mutex<Vec<serde_json::Value>>>);

    impl wiremock::Respond for StatefulRewrites {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let mut list = self.0.lock().unwrap();
            match request.method.as_str() {
                "GET" => ResponseTemplate::new(200).set_body_json(json!({"data": *list})),
                "POST" => {
                    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    let id = format!("rw{}", list.len() + 1);
                    list.push(json!({"id": id, "name": body["name"], "type": "A", "content": body["content"]}));
                    ResponseTemplate::new(200).set_body_json(json!({"data": {"id": id}}))
                }
                "DELETE" => {
                    let id = request.url.path().rsplit('/').next().unwrap().to_string();
                    list.retain(|r| r["id"] != id.as_str());
                    ResponseTemplate::new(204)
                }
                other => panic!("unexpected {other}"),
            }
        }
    }

    #[tokio::test]
    async fn rewrite_mode_payment_expiry_restart_roundtrip() {
        let rig = Rig::new(vec![client(SLUG, ADDR, Mode::RewriteToGate, &["a.example"])]).await;
        let state = Arc::new(Mutex::new(Vec::new()));
        Mock::given(wiremock::matchers::path_regex("^/profiles/abc123/rewrites"))
            .respond_with(StatefulRewrites(state.clone()))
            .mount(&rig.server)
            .await;
        let rewrites = || state.lock().unwrap().len();

        // Never paid: closed on start, the domain is rewritten to the gate.
        let (mut watcher, ledger) = rig.start();
        let report = watcher.tick(at(0)).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(rewrites(), 1);
        assert_eq!(state.lock().unwrap()[0]["content"], "192.168.1.10");

        // Payment: the rewrite goes, the window is open.
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        assert_eq!(watcher.tick(at(1)).await.opened, [SLUG]);
        assert_eq!(rewrites(), 0);
        assert!(window(&ledger).applied);

        // A restart inside the window keeps it open.
        let (mut watcher, ledger) = rig.start();
        assert!(watcher.tick(at(2)).await.errors.is_empty());
        assert_eq!(rewrites(), 0);

        // Expiry: rewritten again, exactly once.
        assert_eq!(watcher.tick(at(61)).await.closed, [SLUG]);
        assert_eq!(rewrites(), 1);
        assert_eq!(window(&ledger).open_until, None);

        // A restart after the window finds the rewrite and adds nothing.
        let (mut watcher, ledger) = rig.start();
        assert!(watcher.tick(at(62)).await.errors.is_empty());
        assert_eq!(rewrites(), 1);
        assert_eq!(ledger.rewrites().unwrap().len(), 1);

        let requests = rig.server.received_requests().await.unwrap();
        let writes: Vec<&str> = requests
            .iter()
            .map(|r| r.method.as_str())
            .filter(|m| *m != "GET")
            .collect();
        assert_eq!(writes, ["POST", "DELETE", "POST"]);
    }

    #[tokio::test]
    async fn closed_state_is_reasserted_periodically() {
        let rig = Rig::new(vec![paused()]).await;
        rig.accept_all().await;
        let (mut watcher, _ledger) = rig.start();
        // Closed at start, then left alone for a while.
        for minute in 0..60 {
            watcher.tick(at(minute)).await;
        }
        assert_eq!(rig.patches().await, [change("a.example", BLOCK)]);
        watcher.tick(at(60)).await;
        assert_eq!(
            rig.patches().await,
            [change("a.example", BLOCK), change("a.example", BLOCK)]
        );
        watcher.tick(at(61)).await;
        assert_eq!(rig.patches().await.len(), 2);
    }

    #[tokio::test]
    async fn repeated_close_failure_fires_webhook_once() {
        let mut rig = Rig::new(vec![paused()]).await;
        rig.cfg.clients[0].webhook = Some(format!("{}/hook", rig.server.uri()));
        Mock::given(method("POST"))
            .and(path("/hook"))
            .and(body_json(json!({"event": "close_failed", "slug": SLUG})))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&rig.server)
            .await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&rig.server)
            .await;
        Mock::given(method("PATCH"))
            .and(body_json(json!({"active": true})))
            .respond_with(ResponseTemplate::new(500))
            .mount(&rig.server)
            .await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        let (mut watcher, _ledger) = rig.start();
        watcher.tick(at(0)).await;
        for minute in [60, 61, 62, 63, 64] {
            watcher.tick(at(minute)).await;
        }
    }

    #[tokio::test]
    async fn open_fires_webhook_once() {
        let mut rig = Rig::new(vec![paused()]).await;
        rig.cfg.clients[0].webhook = Some(format!("{}/hook", rig.server.uri()));
        Mock::given(method("POST"))
            .and(path("/hook"))
            .and(body_json(json!({"event": "open", "slug": SLUG, "open_until": at(60)})))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&rig.server)
            .await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        let (mut watcher, _ledger) = rig.start();
        assert!(watcher.tick(at(0)).await.errors.is_empty());
        watcher.tick(at(1)).await;
        watcher.tick(at(60)).await;
    }

    #[tokio::test]
    async fn failing_webhook_keeps_window_applied_and_hides_url() {
        let mut rig = Rig::new(vec![paused()]).await;
        rig.cfg.clients[0].webhook = Some(format!("{}/hook?apikey=test-key", rig.server.uri()));
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&rig.server)
            .await;
        rig.accept_all().await;
        rig.chain.set(ADDR, Some(vec![tx("t1", 1000)]));
        let (mut watcher, ledger) = rig.start();

        let report = watcher.tick(at(0)).await;
        assert_eq!(report.opened, [SLUG]);
        assert!(window(&ledger).applied);
        let errors = report.errors.join("\n");
        assert!(errors.contains("webhook"), "{errors}");
        assert!(!errors.contains("test-key") && !errors.contains("/hook"), "{errors}");
    }

    #[tokio::test]
    async fn tick_and_run_can_be_spawned() {
        fn send<T: Send>(future: T) {
            drop(future);
        }
        let rig = Rig::new(vec![paused()]).await;
        let (mut watcher, _ledger) = rig.start();
        send(watcher.tick(at(0)));
        send(watcher.run());
    }
}
