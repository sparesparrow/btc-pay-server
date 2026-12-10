//! End-to-end checks of `paygate tick` as a subprocess against a local mock Esplora.
//! NextDNS is never contacted: the config uses `dry_run = true`.

use std::path::Path;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

// Sentinels: must never appear in the output of `tick` (public Actions logs).
const SLUG: &str = "sentinel-slug-123";
const DOMAIN: &str = "sentinel-domain.example";
// Public BIP84 test-vector address (already public in this repo).
const ADDR: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";

fn write_config(dir: &Path, esplora: &str, db: &Path) -> std::path::PathBuf {
    let p = dir.join("paygate.toml");
    std::fs::write(
        &p,
        format!(
            r#"db_path = "{db}"
[chain]
esplora_url = "{esplora}"
[nextdns]
profile = "p1"
gate_ip = "192.168.1.10"
dry_run = true
[[clients]]
slug = "{SLUG}"
label = "L"
address = "{ADDR}"
domains = ["{DOMAIN}"]
mode = "denylist_pause"
price_sats_per_hour = 1000
min_sats = 500
"#,
            db = db.display()
        ),
    )
    .unwrap();
    p
}

async fn tick(cfg: &Path, extra: &[&str]) -> (i32, String) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_paygate"))
        .arg("tick")
        .arg("--config")
        .arg(cfg)
        .args(extra)
        .env("NEXTDNS_API_KEY", "test-key")
        .env("RUST_LOG", "trace")
        .output()
        .await
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code().unwrap(), text)
}

fn assert_clean(out: &str) {
    for s in [SLUG, DOMAIN, ADDR, "test-key", "127.0.0.1", "/address/"] {
        assert!(!out.contains(s), "leaked {s}: {out}");
    }
}

#[tokio::test]
async fn failing_chain_exits_1_and_logs_nothing_sensitive() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex("^/address/"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&s)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(dir.path(), &s.uri(), &dir.path().join("a.db"));
    let (code, out) = tick(&cfg, &[]).await;
    assert_eq!(code, 1, "{out}");
    assert_eq!(
        out.trim(),
        "credited=0 opened=0 closed=0 errors=1 kind=chain"
    );
    assert_clean(&out);
}

#[tokio::test]
async fn db_flag_overrides_config_db_path() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex("^/address/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&s)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let cfg_db = dir.path().join("from_config.db");
    let flag_db = dir.path().join("from_flag.db");
    let cfg = write_config(dir.path(), &s.uri(), &cfg_db);
    let (code, out) = tick(&cfg, &["--db", flag_db.to_str().unwrap()]).await;
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.trim(), "credited=0 opened=0 closed=0 errors=0");
    assert!(flag_db.exists());
    assert!(!cfg_db.exists());
    assert_clean(&out);
}
