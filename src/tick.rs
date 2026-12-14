//! `paygate tick`: one watcher pass for scheduled runs (GitHub Actions).
//!
//! PUBLIC-LOG RULE: the output of this module may only contain counts and generic
//! error classes. Never addresses, slugs, domains, txids, amounts or raw error strings.

use std::collections::BTreeSet;
use std::io::Write;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::config::{Config, Mode};
use crate::ledger::Ledger;
use crate::nextdns::NextDns;
use crate::onchain::ChainSource;
use crate::watcher::{TickReport, Watcher};

/// Generic class of an internal error string. Only the fixed class names are ever printed.
fn kind(err: &str) -> &'static str {
    if err.to_ascii_lowercase().contains("esplora") {
        "chain"
    } else if err.starts_with("ledger") || err.contains("ledger:") {
        "ledger"
    } else if err.contains("NextDNS") || err.contains("rewrite") || err.contains("closing on start") {
        "nextdns"
    } else {
        "other"
    }
}

fn summary(rep: &TickReport) -> String {
    let mut line = format!(
        "credited={} opened={} closed={} errors={}",
        rep.credited.len(),
        rep.opened.len(),
        rep.closed.len(),
        rep.errors.len()
    );
    let kinds: BTreeSet<&str> = rep.errors.iter().map(|e| kind(e)).collect();
    if !kinds.is_empty() {
        line.push_str(" kind=");
        line.push_str(&kinds.into_iter().collect::<Vec<_>>().join(","));
    }
    line
}

/// Runs exactly one pass and writes a one-line summary. Returns the exit code.
///
/// Before the watcher: denylist clients get every domain on the denylist, blocked unless
/// a window is open, and a client seen for the first time is baselined, so that payments
/// already on its address are history and never credited. A first-sight client is only
/// baselined once it is blocked (fail closed); otherwise the next run tries again.
pub async fn run(
    cfg: Arc<Config>,
    chain: Arc<dyn ChainSource>,
    ledger: Arc<Ledger>,
    nextdns: Arc<NextDns>,
    now: DateTime<Utc>,
    out: &mut dyn Write,
) -> i32 {
    let mut rep = TickReport::default();
    let mut wanted: Vec<(String, bool)> = Vec::new();
    let mut unknown = Vec::new();
    for c in &cfg.clients {
        let known = ledger.is_known(&c.slug);
        let open = match &known {
            Ok(true) => ledger.status(&c.slug, now).map(|s| s.open_until.is_some()),
            _ => Ok(false),
        };
        match (known, open) {
            (Ok(known), Ok(open)) => {
                if !known {
                    unknown.push(c);
                }
                if c.mode == Mode::DenylistPause {
                    wanted.extend(c.domains.iter().map(|d| (d.clone(), !open)));
                }
            }
            _ => rep.errors.push("ledger state".into()),
        }
    }
    if !rep.errors.is_empty() {
        let _ = writeln!(out, "{}", summary(&rep));
        return 1;
    }
    let blocked = nextdns.ensure_denylist(&wanted).await.is_ok();
    if !blocked {
        rep.errors.push("NextDNS denylist".into());
    }
    for c in unknown {
        if c.mode == Mode::DenylistPause && !blocked {
            continue;
        }
        match chain.incoming(&c.address).await {
            Ok(history) => {
                if ledger.baseline(&c.slug, &history, now).is_err() {
                    rep.errors.push("ledger baseline".into());
                }
            }
            Err(_) => rep.errors.push("Esplora history".into()),
        }
    }
    // A client still unknown here would have its history credited: it waits for the next run.
    let mut known = (*cfg).clone();
    known.clients.retain(|c| ledger.is_known(&c.slug).unwrap_or(false));
    let cfg = Arc::new(known);

    let mut watcher = Watcher::resume(cfg, chain, ledger, nextdns);
    let t = watcher.tick(now).await;
    rep.credited = t.credited;
    rep.opened = t.opened;
    rep.closed = t.closed;
    rep.errors.extend(t.errors);
    let _ = writeln!(out, "{}", summary(&rep));
    i32::from(!rep.errors.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onchain::{Incoming, IncomingFuture};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Sentinels that must never show up in the output.
    const ADDR: &str = "bc1q-sentinel-address";
    const SLUG: &str = "sentinel-slug-123";
    const DOMAIN: &str = "sentinel-domain.example";
    const TXID: &str = "sentinel-txid-abc";

    struct Chain {
        fail: bool,
    }

    impl ChainSource for Chain {
        fn incoming<'a>(&'a self, address: &'a str) -> IncomingFuture<'a> {
            let fail = self.fail;
            Box::pin(async move {
                if fail {
                    anyhow::bail!("Esplora down for {address} {DOMAIN}");
                }
                Ok(vec![Incoming {
                    txid: TXID.into(),
                    sats: 123_456_789,
                    confirmations: 3,
                    spends: vec![],
                }])
            })
        }
    }

    fn cfg(mode: &str) -> Arc<Config> {
        let t = format!(
            "[chain]\nmin_confirmations = 1\n[nextdns]\nprofile=\"p1\"\ngate_ip=\"192.168.1.10\"\n[[clients]]\nslug=\"{SLUG}\"\nlabel=\"L\"\naddress=\"{ADDR}\"\ndomains=[\"{DOMAIN}\"]\nmode=\"{mode}\"\nprice_sats_per_hour=1000\nmin_sats=500\n"
        );
        Arc::new(toml::from_str(&t).unwrap())
    }

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    async fn go(server: &MockServer, mode: &str, fail_chain: bool, known: bool) -> (i32, String) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Ledger::open(&dir.path().join("t.db")).unwrap());
        if known {
            ledger.baseline(SLUG, &[], now()).unwrap();
        }
        let nd = Arc::new(NextDns::new(
            "test-key".into(),
            "p1".into(),
            server.uri(),
            false,
        ));
        let mut out = Vec::new();
        let code = run(
            cfg(mode),
            Arc::new(Chain { fail: fail_chain }),
            ledger,
            nd,
            now(),
            &mut out,
        )
        .await;
        (code, String::from_utf8(out).unwrap())
    }

    fn assert_clean(out: &str) {
        for s in [ADDR, SLUG, DOMAIN, TXID, "123456789", "test-key"] {
            assert!(!out.contains(s), "leaked {s}: {out}");
        }
    }

    #[tokio::test]
    async fn success_prints_only_counts_and_exits_0() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&s)
            .await;
        // Known client with a confirmed payment: credited and opened.
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&s)
            .await;
        let (code, out) = go(&s, "rewrite_to_gate", false, true).await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(out.trim(), "credited=1 opened=1 closed=0 errors=0");
        assert_clean(&out);
    }

    #[tokio::test]
    async fn chain_error_exits_1_with_generic_kind() {
        let s = MockServer::start().await;
        // NextDNS accepts the closed state that every run confirms.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": {"id": "r1"}})),
            )
            .mount(&s)
            .await;
        let (code, out) = go(&s, "rewrite_to_gate", true, true).await;
        assert_eq!(code, 1);
        assert_eq!(
            out.trim(),
            "credited=0 opened=0 closed=0 errors=1 kind=chain"
        );
        assert_clean(&out);
    }

    #[tokio::test]
    async fn nextdns_error_exits_1_and_output_has_no_domain() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_string(DOMAIN))
            .mount(&s)
            .await;
        let (code, out) = go(&s, "rewrite_to_gate", false, true).await;
        assert_eq!(code, 1);
        assert!(out.contains("kind=nextdns"), "{out}");
        assert_clean(&out);
    }

    fn denylist_cfg() -> Arc<Config> {
        cfg("denylist_pause")
    }

    async fn deny_run(
        server: &MockServer,
        ledger: Arc<Ledger>,
        client_known: bool,
    ) -> (i32, String) {
        if client_known {
            ledger.baseline(SLUG, &[], now()).unwrap();
        }
        let nd = Arc::new(NextDns::new(
            "test-key".into(),
            "p1".into(),
            server.uri(),
            false,
        ));
        let mut out = Vec::new();
        let code = run(
            denylist_cfg(),
            Arc::new(Chain { fail: false }),
            ledger,
            nd,
            now(),
            &mut out,
        )
        .await;
        (code, String::from_utf8(out).unwrap())
    }

    fn fresh_ledger() -> (tempfile::TempDir, Arc<Ledger>) {
        let dir = tempfile::tempdir().unwrap();
        let l = Arc::new(Ledger::open(&dir.path().join("t.db")).unwrap());
        (dir, l)
    }

    #[tokio::test]
    async fn first_sight_creates_missing_entry_blocked_and_ignores_history() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/profiles/p1/denylist"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/profiles/p1/denylist"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"id": DOMAIN, "active": true}),
            ))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&s)
            .await;
        // The watcher confirms the closed state once more.
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&s)
            .await;
        let (_d, l) = fresh_ledger();
        // The chain shows a confirmed old payment: baseline must not credit it.
        let (code, out) = deny_run(&s, l.clone(), false).await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(out.trim(), "credited=0 opened=0 closed=0 errors=0");
        assert!(l.is_known(SLUG).unwrap());
        assert_eq!(l.status(SLUG, now()).unwrap().open_until, None);
        assert_clean(&out);
    }

    #[tokio::test]
    async fn first_sight_blocks_entry_found_paused() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/profiles/p1/denylist"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data": [{"id": DOMAIN, "active": false}]})),
            )
            .mount(&s)
            .await;
        Mock::given(method("PATCH"))
            .and(path(format!("/profiles/p1/denylist/{DOMAIN}")))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"active": true}),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1..)
            .mount(&s)
            .await;
        let (_d, l) = fresh_ledger();
        let (code, out) = deny_run(&s, l, false).await;
        assert_eq!(code, 0, "{out}");
    }

    #[tokio::test]
    async fn bootstrap_failure_on_first_sight_does_not_baseline() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&s)
            .await;
        let (_d, l) = fresh_ledger();
        let (code, out) = deny_run(&s, l.clone(), false).await;
        assert_eq!(code, 1);
        assert_eq!(
            out.trim(),
            "credited=0 opened=0 closed=0 errors=1 kind=nextdns"
        );
        // Unknown client stays unknown, so the next run retries the fail-closed bootstrap.
        assert!(!l.is_known(SLUG).unwrap());
        assert_clean(&out);
    }

    #[tokio::test]
    async fn bootstrap_failure_for_known_client_still_credits() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&s)
            .await;
        let (_d, l) = fresh_ledger();
        let (code, out) = deny_run(&s, l.clone(), true).await;
        assert_eq!(code, 1);
        assert!(out.starts_with("credited=1 "), "{out}");
        assert!(l.status(SLUG, now()).unwrap().open_until.is_some());
        assert_clean(&out);
    }
}
