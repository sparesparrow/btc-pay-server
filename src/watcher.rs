//! Payment watcher: credits confirmed payments, then reconciles NextDNS with the windows.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::config::{Client, Config};
use crate::credit::minutes_for;
use crate::ledger::{Ledger, WindowRow};
use crate::nextdns::NextDns;
use crate::onchain::ChainSource;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TickReport {
    pub credited: Vec<(String, String)>,
    pub opened: Vec<String>,
    pub closed: Vec<String>,
    pub errors: Vec<String>,
}

/// Every this many ticks, settled clients are re-applied to NextDNS to undo manual edits.
const DRIFT_EVERY: u64 = 20;

pub struct Watcher {
    cfg: Arc<Config>,
    chain: Arc<dyn ChainSource>,
    ledger: Arc<Ledger>,
    nextdns: Arc<NextDns>,
    http: reqwest::Client,
    ticks: AtomicU64,
}

impl Watcher {
    pub fn new(
        cfg: Arc<Config>,
        chain: Arc<dyn ChainSource>,
        ledger: Arc<Ledger>,
        nextdns: Arc<NextDns>,
    ) -> Watcher {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client");
        Watcher {
            cfg,
            chain,
            ledger,
            nextdns,
            http,
            ticks: AtomicU64::new(0),
        }
    }

    /// One pass: credit payments of all clients first, then reconcile windows.
    /// Never panics; failures are collected in `errors` and retried next tick.
    pub async fn tick(&self, now: DateTime<Utc>) -> TickReport {
        let mut rep = TickReport::default();
        for c in &self.cfg.clients {
            self.credit_client(c, now, &mut rep).await;
        }
        self.reconcile(now, &mut rep).await;
        if (self.ticks.fetch_add(1, Ordering::Relaxed) + 1).is_multiple_of(DRIFT_EVERY) {
            self.repair_drift(now, &mut rep).await;
        }
        for e in &rep.errors {
            log::error!("{e}");
        }
        rep
    }

    async fn credit_client(&self, c: &Client, now: DateTime<Utc>, rep: &mut TickReport) {
        let incoming = match self.chain.incoming(&c.address).await {
            Ok(i) => i,
            Err(e) => {
                rep.errors.push(format!("chain {}: {e:#}", c.slug));
                return;
            }
        };
        // First sight (no row in the DB): everything visible now is history, never credited.
        match self.ledger.is_known(&c.slug) {
            Ok(true) => {}
            Ok(false) => {
                if let Err(e) = self.ledger.baseline(&c.slug, &incoming, now) {
                    rep.errors.push(format!("ledger {}: {e:#}", c.slug));
                }
                return;
            }
            Err(e) => {
                rep.errors.push(format!("ledger {}: {e:#}", c.slug));
                return;
            }
        }
        for inc in incoming {
            if inc.confirmations < self.cfg.chain.min_confirmations {
                continue;
            }
            // Below min_sats: recorded with 0 minutes, does not open a window.
            let minutes = minutes_for(inc.sats, c.price_sats_per_hour, c.min_sats);
            match self.ledger.record_payment(&c.slug, &inc, minutes, now) {
                Ok(Some(_)) if minutes > 0 => rep.credited.push((c.slug.clone(), inc.txid.clone())),
                Ok(Some(_)) => {}
                Ok(None) => {}
                Err(e) => rep.errors.push(format!("ledger {}: {e:#}", c.slug)),
            }
        }
    }

    async fn reconcile(&self, now: DateTime<Utc>, rep: &mut TickReport) {
        let rows = match self.ledger.windows() {
            Ok(r) => r,
            Err(e) => {
                rep.errors.push(format!("ledger windows: {e:#}"));
                return;
            }
        };
        let by_slug: HashMap<&str, &Client> = self
            .cfg
            .clients
            .iter()
            .map(|c| (c.slug.as_str(), c))
            .collect();
        for mut row in rows {
            let Some(client) = by_slug.get(row.slug.as_str()) else {
                continue;
            };
            // Same thread as crediting, so no payment can land between expire and close.
            match self.ledger.expire(&row.slug, now) {
                Ok(true) => row.open_until = None,
                Ok(false) => {}
                Err(e) => {
                    rep.errors.push(format!("ledger {}: {e:#}", row.slug));
                    continue;
                }
            }
            self.reconcile_one(client, &row, now, rep).await;
        }
    }

    async fn reconcile_one(
        &self,
        c: &Client,
        row: &WindowRow,
        now: DateTime<Utc>,
        rep: &mut TickReport,
    ) {
        let open = row.open_until.is_some_and(|u| u > now);
        let gate_ips = self.cfg.nextdns.gate_ips.clone();
        if open && !row.applied {
            match self.nextdns.apply(c, true, &gate_ips).await {
                Ok(()) => {
                    if let Err(e) = self.ledger.set_applied(&c.slug, true) {
                        rep.errors.push(format!("ledger {}: {e:#}", c.slug));
                        return;
                    }
                    rep.opened.push(c.slug.clone());
                    self.webhook(c, row.open_until).await;
                }
                Err(e) => rep.errors.push(format!("open {}: {e:#}", c.slug)),
            }
        } else if !open && row.applied {
            match self.nextdns.apply(c, false, &gate_ips).await {
                // On error applied stays true and the close is retried next tick.
                Ok(()) => match self.ledger.set_applied(&c.slug, false) {
                    Ok(()) => rep.closed.push(c.slug.clone()),
                    Err(e) => rep.errors.push(format!("ledger {}: {e:#}", c.slug)),
                },
                Err(e) => rep.errors.push(format!("close {}: {e:#}", c.slug)),
            }
        }
    }

    /// Idempotently re-apply the state of every settled client (no row = closed,
    /// or `open == applied`). Pending changes are left to `reconcile_one`.
    async fn repair_drift(&self, now: DateTime<Utc>, rep: &mut TickReport) {
        let rows = match self.ledger.windows() {
            Ok(r) => r,
            Err(e) => {
                rep.errors.push(format!("ledger windows: {e:#}"));
                return;
            }
        };
        let gate_ips = self.cfg.nextdns.gate_ips.clone();
        for c in &self.cfg.clients {
            let open = match rows.iter().find(|r| r.slug == c.slug) {
                None => false,
                Some(r) => {
                    let open = r.open_until.is_some_and(|u| u > now);
                    if open != r.applied {
                        continue;
                    }
                    open
                }
            };
            if let Err(e) = self.nextdns.apply(c, open, &gate_ips).await {
                rep.errors.push(format!("drift {}: {e:#}", c.slug));
            }
        }
    }

    async fn webhook(&self, c: &Client, open_until: Option<DateTime<Utc>>) {
        let Some(url) = &c.webhook else { return };
        let body = serde_json::json!({
            "event": "open",
            "slug": c.slug,
            "open_until": open_until.map(|u| u.to_rfc3339()),
        });
        if let Err(e) = self.http.post(url).json(&body).send().await {
            log::warn!("webhook for {} failed: {e}", c.slug);
        }
    }

    pub async fn run(self) {
        let secs = self.cfg.chain.poll_seconds.max(1);
        loop {
            let rep = self.tick(Utc::now()).await;
            if !rep.credited.is_empty() || !rep.opened.is_empty() || !rep.closed.is_empty() {
                log::info!(
                    "tick: credited {} opened {:?} closed {:?}",
                    rep.credited.len(),
                    rep.opened,
                    rep.closed
                );
            }
            tokio::time::sleep(Duration::from_secs(secs)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onchain::Incoming;
    use async_trait::async_trait;
    use chrono::Duration as Dur;
    use std::sync::Mutex;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    const ADDR: &str = "bc1qtestaddr";
    const SLUG: &str = "abcdefghijkl";

    #[derive(Default)]
    struct FakeChain {
        map: Mutex<HashMap<String, Vec<Incoming>>>,
        fail: Mutex<bool>,
    }

    impl FakeChain {
        fn set(&self, v: Vec<Incoming>) {
            self.map.lock().unwrap().insert(ADDR.into(), v);
        }
    }

    #[async_trait]
    impl ChainSource for FakeChain {
        async fn incoming(&self, address: &str) -> anyhow::Result<Vec<Incoming>> {
            if *self.fail.lock().unwrap() {
                anyhow::bail!("esplora down");
            }
            Ok(self
                .map
                .lock()
                .unwrap()
                .get(address)
                .cloned()
                .unwrap_or_default())
        }
    }

    fn inc(txid: &str, sats: u64, conf: u32) -> Incoming {
        Incoming {
            txid: txid.into(),
            sats,
            confirmations: conf,
        }
    }

    fn cfg(nd_uri: &str, min_conf: u32, webhook: Option<String>) -> Arc<Config> {
        let _ = nd_uri;
        let toml = format!(
            r#"
[chain]
min_confirmations = {min_conf}
[nextdns]
profile = "p1"
gate_ip = "192.168.1.10"
[[clients]]
slug = "{SLUG}"
label = "Test"
address = "{ADDR}"
domains = ["a.example"]
price_sats_per_hour = 1000
min_sats = 500
{}
"#,
            webhook
                .map(|w| format!("webhook = \"{w}\""))
                .unwrap_or_default()
        );
        // Config::load validates the address, so build via serde directly.
        Arc::new(toml::from_str(&toml).unwrap())
    }

    struct Env {
        _dir: tempfile::TempDir,
        db: std::path::PathBuf,
        chain: Arc<FakeChain>,
        ledger: Arc<Ledger>,
        w: Watcher,
        server: MockServer,
    }

    async fn env(min_conf: u32, webhook: Option<String>) -> Env {
        let server = MockServer::start().await;
        rewrites_once(&server).await;
        Mock::given(method("GET"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .with_priority(5)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let chain = Arc::new(FakeChain::default());
        let ledger = Arc::new(Ledger::open(&db).unwrap());
        // Client already seen once with an empty address history.
        ledger.baseline(SLUG, &[], t0()).unwrap();
        let nd = Arc::new(NextDns::new(
            "test-key".into(),
            "p1".into(),
            server.uri(),
            false,
        ));
        let w = Watcher::new(
            cfg(&server.uri(), min_conf, webhook),
            chain.clone(),
            ledger.clone(),
            nd,
        );
        Env {
            _dir: dir,
            db,
            chain,
            ledger,
            w,
            server,
        }
    }

    /// First GET lists the gate rewrite (window opens); later GETs see it gone.
    async fn rewrites_once(s: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": [
                    {"id":"r1","name":"a.example","content":"192.168.1.10"}
                ]})),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(s)
            .await;
    }

    async fn delete_ok(s: &MockServer, status: u16) {
        Mock::given(method("DELETE"))
            .and(path("/profiles/p1/rewrites/r1"))
            .respond_with(ResponseTemplate::new(status))
            .mount(s)
            .await;
    }

    fn t0() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn applied(l: &Ledger) -> bool {
        l.windows().unwrap()[0].applied
    }

    #[tokio::test]
    async fn payment_opens_window_and_calls_nextdns() {
        let e = env(0, None).await;
        Mock::given(method("DELETE"))
            .and(path("/profiles/p1/rewrites/r1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&e.server)
            .await;
        e.chain.set(vec![inc("tx1", 1000, 1)]);
        let rep = e.w.tick(t0()).await;
        assert_eq!(rep.credited, vec![(SLUG.to_string(), "tx1".to_string())]);
        assert_eq!(rep.opened, vec![SLUG.to_string()]);
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert!(applied(&e.ledger));
        assert!(e.ledger.status(SLUG, t0()).unwrap().open);
    }

    #[tokio::test]
    async fn below_min_sats_does_not_open() {
        let e = env(0, None).await;
        e.chain.set(vec![inc("tx1", 499, 1)]);
        let rep = e.w.tick(t0()).await;
        assert!(rep.credited.is_empty() && rep.opened.is_empty());
        assert!(!e.ledger.status(SLUG, t0()).unwrap().open);
        assert!(!applied(&e.ledger));
    }

    #[tokio::test]
    async fn window_closes_after_expiry() {
        let e = env(0, None).await;
        delete_ok(&e.server, 204).await;
        Mock::given(method("POST"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&e.server)
            .await;
        e.chain.set(vec![inc("tx1", 1000, 1)]);
        e.w.tick(t0()).await;
        let rep = e.w.tick(t0() + Dur::minutes(61)).await;
        assert_eq!(rep.closed, vec![SLUG.to_string()]);
        assert!(!applied(&e.ledger));
        assert!(!e.ledger.status(SLUG, t0() + Dur::minutes(61)).unwrap().open);
    }

    #[tokio::test]
    async fn restart_keeps_window_and_closes_later() {
        let e = env(0, None).await;
        delete_ok(&e.server, 204).await;
        Mock::given(method("POST"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&e.server)
            .await;
        e.chain.set(vec![inc("tx1", 1000, 1)]);
        e.w.tick(t0()).await;
        // "Restart": new ledger and watcher over the same file.
        let ledger2 = Arc::new(Ledger::open(&e.db).unwrap());
        let nd = Arc::new(NextDns::new(
            "test-key".into(),
            "p1".into(),
            e.server.uri(),
            false,
        ));
        let w2 = Watcher::new(cfg("", 0, None), e.chain.clone(), ledger2.clone(), nd);
        let rep = w2.tick(t0() + Dur::minutes(30)).await;
        assert!(rep.opened.is_empty() && rep.closed.is_empty() && rep.credited.is_empty());
        assert!(ledger2.status(SLUG, t0() + Dur::minutes(30)).unwrap().open);
        let rep = w2.tick(t0() + Dur::minutes(61)).await;
        assert_eq!(rep.closed, vec![SLUG.to_string()]);
    }

    #[tokio::test]
    async fn retries_after_nextdns_error() {
        let e = env(0, None).await;
        Mock::given(method("DELETE"))
            .and(path("/profiles/p1/rewrites/r1"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&e.server)
            .await;
        rewrites_once(&e.server).await;
        delete_ok(&e.server, 204).await;
        e.chain.set(vec![inc("tx1", 1000, 1)]);
        let rep = e.w.tick(t0()).await;
        assert!(!rep.errors.is_empty());
        assert!(rep.errors[0].contains("a.example"), "{:?}", rep.errors);
        assert!(!applied(&e.ledger));
        let rep = e.w.tick(t0() + Dur::seconds(30)).await;
        assert_eq!(rep.opened, vec![SLUG.to_string()]);
        assert!(applied(&e.ledger));
    }

    #[tokio::test]
    async fn nextdns_404_names_domain_and_other_domains_still_run() {
        // Two domains: first answers 404, second must still be processed.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": [
                    {"id":"r1","name":"a.example","content":"192.168.1.10"},
                    {"id":"r2","name":"b.example","content":"192.168.1.10"}
                ]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/profiles/p1/rewrites/r1"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/profiles/p1/rewrites/r2"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Ledger::open(&dir.path().join("t.db")).unwrap());
        ledger.baseline(SLUG, &[], t0()).unwrap();
        let chain = Arc::new(FakeChain::default());
        chain.set(vec![inc("tx1", 1000, 1)]);
        let toml = format!(
            "[chain]\n[nextdns]\nprofile=\"p1\"\ngate_ip=\"192.168.1.10\"\n[[clients]]\nslug=\"{SLUG}\"\nlabel=\"T\"\naddress=\"{ADDR}\"\ndomains=[\"a.example\",\"b.example\"]\nprice_sats_per_hour=1000\nmin_sats=500\n"
        );
        let nd = Arc::new(NextDns::new(
            "test-key".into(),
            "p1".into(),
            server.uri(),
            false,
        ));
        let w = Watcher::new(
            Arc::new(toml::from_str(&toml).unwrap()),
            chain,
            ledger.clone(),
            nd,
        );
        let rep = w.tick(t0()).await;
        assert_eq!(rep.errors.len(), 1);
        assert!(rep.errors[0].contains("a.example"), "{:?}", rep.errors);
        assert!(!rep.errors[0].contains("b.example"));
        assert!(!applied(&ledger));
    }

    #[tokio::test]
    async fn chain_error_credits_nothing() {
        let e = env(0, None).await;
        e.chain.set(vec![inc("tx1", 1000, 1)]);
        *e.chain.fail.lock().unwrap() = true;
        let rep = e.w.tick(t0()).await;
        assert!(rep.credited.is_empty());
        assert_eq!(rep.errors.len(), 1);
        assert!(!e.ledger.status(SLUG, t0()).unwrap().open);
    }

    /// Credits a second payment while the close request is in flight.
    struct PayDuringClose {
        ledger: Arc<Ledger>,
        now: DateTime<Utc>,
    }

    impl Respond for PayDuringClose {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            self.ledger
                .record_payment(SLUG, &inc("tx2", 1000, 1), 60, self.now)
                .unwrap();
            ResponseTemplate::new(200)
        }
    }

    #[tokio::test]
    async fn payment_during_close_reopens() {
        let e = env(0, None).await;
        delete_ok(&e.server, 204).await;
        let later = t0() + Dur::minutes(61);
        Mock::given(method("POST"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(PayDuringClose {
                ledger: e.ledger.clone(),
                now: later,
            })
            .expect(1)
            .mount(&e.server)
            .await;
        e.chain.set(vec![inc("tx1", 1000, 1)]);
        e.w.tick(t0()).await;
        // Closing tick: payment lands mid-close. NextDNS ends up closed, the window is open.
        let rep = e.w.tick(later).await;
        assert_eq!(rep.closed, vec![SLUG.to_string()]);
        assert!(!applied(&e.ledger));
        assert!(e.ledger.status(SLUG, later).unwrap().open);
        // Next tick re-applies open (DELETE called again).
        let rep = e.w.tick(later + Dur::seconds(30)).await;
        assert_eq!(rep.opened, vec![SLUG.to_string()]);
        assert!(applied(&e.ledger));
    }

    #[tokio::test]
    async fn first_sight_baselines_history() {
        let server = MockServer::start().await;
        rewrites_once(&server).await;
        delete_ok(&server, 204).await;
        let dir = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Ledger::open(&dir.path().join("t.db")).unwrap());
        let chain = Arc::new(FakeChain::default());
        chain.set(vec![
            inc("old1", 5000, 10),
            inc("old2", 5000, 3),
            inc("old3", 5000, 0),
        ]);
        let nd = Arc::new(NextDns::new(
            "test-key".into(),
            "p1".into(),
            server.uri(),
            false,
        ));
        let w = Watcher::new(cfg("", 0, None), chain.clone(), ledger.clone(), nd);
        let rep = w.tick(t0()).await;
        assert!(rep.credited.is_empty() && rep.opened.is_empty(), "{rep:?}");
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert!(!ledger.status(SLUG, t0()).unwrap().open);
        // old txs confirming later still credit nothing; a new tx does
        chain.set(vec![
            inc("old1", 5000, 11),
            inc("old2", 5000, 4),
            inc("old3", 5000, 1),
            inc("new", 1000, 1),
        ]);
        let rep = w.tick(t0() + Dur::seconds(30)).await;
        assert_eq!(rep.credited, vec![(SLUG.to_string(), "new".to_string())]);
        assert_eq!(
            ledger.status(SLUG, t0()).unwrap().open_until,
            Some(t0() + Dur::seconds(30) + Dur::minutes(60))
        );
    }

    #[tokio::test]
    async fn respects_min_confirmations() {
        let e = env(2, None).await;
        delete_ok(&e.server, 204).await;
        e.chain.set(vec![inc("tx1", 1000, 1)]);
        let rep = e.w.tick(t0()).await;
        assert!(rep.credited.is_empty());
        e.chain.set(vec![inc("tx1", 1000, 2)]);
        let rep = e.w.tick(t0() + Dur::seconds(30)).await;
        assert_eq!(rep.credited.len(), 1);
        assert_eq!(rep.opened, vec![SLUG.to_string()]);
    }

    #[tokio::test]
    async fn open_sends_webhook() {
        let hook = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"event":"open","slug":SLUG}),
            ))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&hook)
            .await;
        let e = env(0, Some(hook.uri())).await;
        delete_ok(&e.server, 204).await;
        e.chain.set(vec![inc("tx1", 1000, 1)]);
        e.w.tick(t0()).await;
    }

    fn posts(reqs: &[Request]) -> usize {
        reqs.iter().filter(|r| r.method.as_str() == "POST").count()
    }

    #[tokio::test]
    async fn drift_is_repaired() {
        // Closed client; someone deletes the gate rewrite by hand in NextDNS.
        let e = env(0, None).await;
        e.server.reset().await;
        Mock::given(method("GET"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&e.server)
            .await;
        Mock::given(method("POST"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&e.server)
            .await;
        for i in 0..19 {
            let rep = e.w.tick(t0() + Dur::seconds(30 * i)).await;
            assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        }
        assert_eq!(posts(&e.server.received_requests().await.unwrap()), 0);
        let rep = e.w.tick(t0() + Dur::seconds(30 * 19)).await;
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!(posts(&e.server.received_requests().await.unwrap()), 1);
    }

    #[tokio::test]
    async fn drift_repair_removes_rewrite_added_during_open_window() {
        let e = env(0, None).await;
        Mock::given(method("DELETE"))
            .and(path("/profiles/p1/rewrites/r1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&e.server)
            .await;
        e.chain.set(vec![inc("tx1", 10_000, 1)]); // 10 hours
        e.w.tick(t0()).await;
        assert!(applied(&e.ledger));
        // Someone re-adds the gate rewrite by hand while the window is open.
        rewrites_once(&e.server).await;
        for i in 1..20 {
            e.w.tick(t0() + Dur::seconds(30 * i)).await;
        }
        let reqs = e.server.received_requests().await.unwrap();
        let deletes = reqs.iter().filter(|r| r.method.as_str() == "DELETE");
        assert_eq!(deletes.count(), 2);
        assert!(applied(&e.ledger));
    }

    #[tokio::test]
    async fn drift_repair_leaves_pending_windows_to_reconcile() {
        // Open window whose NextDNS change keeps failing: drift repair must not close it.
        let e = env(0, None).await;
        e.server.reset().await;
        Mock::given(method("GET"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&e.server)
            .await;
        e.chain.set(vec![inc("tx1", 10_000, 1)]);
        for i in 0..20 {
            e.w.tick(t0() + Dur::seconds(30 * i)).await;
        }
        assert_eq!(posts(&e.server.received_requests().await.unwrap()), 0);
        assert!(!applied(&e.ledger));
        assert!(e.ledger.status(SLUG, t0()).unwrap().open);
    }
}
