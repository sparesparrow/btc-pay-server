//! `paygate tick`: one watcher pass for scheduled runs (GitHub Actions).
//!
//! PUBLIC-LOG RULE: the output of this module may only contain counts and generic
//! error classes. Never addresses, slugs, domains, txids, amounts or raw error strings.

use std::collections::BTreeSet;
use std::io::Write;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::config::Config;
use crate::ledger::Ledger;
use crate::nextdns::NextDns;
use crate::onchain::ChainSource;
use crate::watcher::{TickReport, Watcher};

/// Generic class of an internal error string, derived from its fixed prefix only.
fn kind(err: &str) -> &'static str {
    match err.split_whitespace().next() {
        Some("chain") => "chain",
        Some("ledger") => "ledger",
        Some("open" | "close" | "drift" | "nextdns") => "nextdns",
        _ => "other",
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

/// Runs exactly one tick and writes a one-line summary. Returns the exit code.
pub async fn run(
    cfg: Arc<Config>,
    chain: Arc<dyn ChainSource>,
    ledger: Arc<Ledger>,
    nextdns: Arc<NextDns>,
    now: DateTime<Utc>,
    out: &mut dyn Write,
) -> i32 {
    let w = Watcher::new(cfg, chain, ledger, nextdns);
    let rep = w.tick(now).await;
    let _ = writeln!(out, "{}", summary(&rep));
    i32::from(!rep.errors.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onchain::Incoming;
    use async_trait::async_trait;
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

    #[async_trait]
    impl ChainSource for Chain {
        async fn incoming(&self, address: &str) -> anyhow::Result<Vec<Incoming>> {
            if self.fail {
                anyhow::bail!("esplora down for {address} {DOMAIN}");
            }
            Ok(vec![Incoming {
                txid: TXID.into(),
                sats: 123_456_789,
                confirmations: 3,
            }])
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
        let (code, out) = go(&s, "rewrite_to_gate", true, true).await;
        assert_eq!(code, 1);
        assert_eq!(out.trim(), "credited=0 opened=0 closed=0 errors=1 kind=chain");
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
}
