#![allow(dead_code)] // consumed by the watcher and main (plan tasks 5, 7)
use crate::config::{Client, Config, Mode};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::header::HeaderValue;
use serde::Deserialize;
use std::net::IpAddr;
use std::time::Duration;

/// Never derive Debug: the struct holds the API key.
pub struct NextDns {
    api_key: String,
    profile: String,
    base: String,
    dry_run: bool,
    http: reqwest::Client,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileInfo {
    pub id: String,
    pub name: String,
    pub role: String,
}

#[derive(Deserialize)]
struct Rewrite {
    id: String,
    name: String,
    content: String,
}

fn norm(d: &str) -> String {
    d.trim().trim_end_matches('.').to_ascii_lowercase()
}

impl NextDns {
    pub fn new(api_key: String, profile: String, base_url: String, dry_run: bool) -> NextDns {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().expect("http client");
        NextDns { api_key, profile, base: base_url.trim_end_matches('/').to_string(), dry_run, http }
    }

    fn url(&self, rest: &str) -> String {
        format!("{}/profiles{}", self.base, rest)
    }
    fn purl(&self, rest: &str) -> String {
        format!("{}/profiles/{}{}", self.base, self.profile, rest)
    }

    async fn send(&self, rb: reqwest::RequestBuilder) -> Result<serde_json::Value> {
        let mut key = HeaderValue::from_str(&self.api_key).map_err(|_| anyhow!("NEXTDNS_API_KEY contains invalid characters"))?;
        key.set_sensitive(true);
        let resp = rb.header("X-Api-Key", key).send().await?.error_for_status()?;
        let text = resp.text().await?;
        Ok(serde_json::from_str(&text).unwrap_or(serde_json::Value::Null))
    }

    async fn rewrites(&self) -> Result<Vec<Rewrite>> {
        let v = self.send(self.http.get(self.purl("/rewrites"))).await?;
        serde_json::from_value(v.get("data").cloned().unwrap_or_default()).context("unexpected rewrites answer")
    }

    async fn create_rewrite(&self, domain: &str, gate_ip: IpAddr) -> Result<()> {
        let body = serde_json::json!({"name": domain, "content": gate_ip.to_string()});
        let v = self.send(self.http.post(self.purl("/rewrites")).json(&body)).await?;
        // A duplicate comes back as 200 with an error entry: the desired state already holds.
        match v.get("errors").and_then(|e| e.as_array()) {
            Some(errs) if !errs.is_empty() => {
                let dup = errs.iter().all(|e| matches!(e.get("code").and_then(|c| c.as_str()), Some("conflict" | "duplicate")));
                if dup { Ok(()) } else { bail!("NextDNS refused the rewrite: {}", serde_json::Value::Array(errs.clone())) }
            }
            _ => Ok(()),
        }
    }

    /// `open == false` -> the client's domains are blocked (rewrite to the gate / denylist active).
    /// Idempotent. Every domain is tried; failures are returned as one error naming the domains.
    pub async fn apply(&self, client: &Client, open: bool, gate_ip: IpAddr) -> Result<()> {
        if self.dry_run {
            log::info!("dry-run: client {} -> {} ({:?}, gate {gate_ip}), nothing sent", client.slug, if open { "open" } else { "closed" }, client.domains);
            return Ok(());
        }
        let mut errs: Vec<String> = Vec::new();
        match client.mode {
            Mode::RewriteToGate => {
                let existing = self.rewrites().await.context("listing NextDNS rewrites")?;
                if open {
                    // Only our own rewrites (same domain and pointing at the gate) are ever removed.
                    let own = existing.iter().filter(|r| {
                        client.domains.contains(&norm(&r.name)) && r.content.parse::<IpAddr>().ok() == Some(gate_ip)
                    });
                    for r in own {
                        if let Err(e) = self.send(self.http.delete(self.purl(&format!("/rewrites/{}", r.id)))).await {
                            errs.push(format!("{}: {e:#}", r.name));
                        }
                    }
                } else {
                    for d in &client.domains {
                        if existing.iter().any(|r| norm(&r.name) == *d) {
                            continue;
                        }
                        if let Err(e) = self.create_rewrite(d, gate_ip).await {
                            errs.push(format!("{d}: {e:#}"));
                        }
                    }
                }
            }
            Mode::DenylistPause => {
                for d in &client.domains {
                    let body = serde_json::json!({"active": !open});
                    if let Err(e) = self.send(self.http.patch(self.purl(&format!("/denylist/{d}"))).json(&body)).await {
                        errs.push(format!("{d}: {e:#}"));
                    }
                }
            }
        }
        if errs.is_empty() { Ok(()) } else { bail!("NextDNS failed for client {}: {}", client.slug, errs.join("; ")) }
    }

    /// After a restart, bring NextDNS in line with the ledger: slugs in `open_slugs` open, all others closed.
    pub async fn ensure_closed_on_start(&self, cfg: &Config, open_slugs: &[String]) -> Result<()> {
        let mut errs = Vec::new();
        for c in &cfg.clients {
            if let Err(e) = self.apply(c, open_slugs.contains(&c.slug), cfg.nextdns.gate_ip).await {
                errs.push(format!("{e:#}"));
            }
        }
        if errs.is_empty() { Ok(()) } else { bail!("{}", errs.join(" | ")) }
    }

    pub async fn profiles(&self) -> Result<Vec<ProfileInfo>> {
        let v = self.send(self.http.get(self.url(""))).await?;
        let arr = v.get("data").and_then(|d| d.as_array()).ok_or_else(|| anyhow!("unexpected profiles answer"))?;
        let field = |p: &serde_json::Value, k: &str| p.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        Ok(arr.iter().map(|p| ProfileInfo {
            id: field(p, "id"),
            name: field(p, "name"),
            role: { let r = field(p, "role"); if r.is_empty() { "unknown".into() } else { r } },
        }).collect())
    }
}

/// (report lines, ok). Not ok when the key sees more than `wanted`, can't see it, or lacks write rights.
pub fn check_report(profiles: &[ProfileInfo], wanted: &str) -> (Vec<String>, bool) {
    let mut lines: Vec<String> = profiles.iter().map(|p| format!("{}  {}  {}", p.id, p.name, p.role)).collect();
    let mut ok = true;
    match profiles.iter().find(|p| p.id == wanted) {
        None => { ok = false; lines.push(format!("WARNING: the key does not see profile {wanted}")); }
        Some(p) if !matches!(p.role.as_str(), "owner" | "editor") => {
            ok = false;
            lines.push(format!("WARNING: role {:?} on {wanted} cannot change rewrites (need owner or editor)", p.role));
        }
        _ => {}
    }
    if profiles.iter().any(|p| p.id != wanted) {
        ok = false;
        lines.push(format!("WARNING: the key sees more than {wanted}; use a second account invited to {wanted} as editor"));
    }
    if ok { lines.push(format!("OK: key sees only {wanted} with write access")); }
    (lines, ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const GATE: &str = "192.168.1.10";
    fn gate() -> IpAddr { GATE.parse().unwrap() }
    fn nd(s: &MockServer, dry: bool) -> NextDns { NextDns::new("k123".into(), "e5837e".into(), s.uri(), dry) }
    fn client(slug: &str, domains: &[&str], mode: Mode) -> Client {
        Client {
            slug: slug.into(), label: slug.into(), address: "x".into(),
            domains: domains.iter().map(|d| d.to_string()).collect(), mode,
            price_sats_per_hour: 1000, min_sats: 500, links: vec![], webhook: None,
        }
    }
    async fn list(s: &MockServer, rewrites: serde_json::Value) {
        Mock::given(method("GET")).and(path("/profiles/e5837e/rewrites")).and(header("x-api-key", "k123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": rewrites})))
            .mount(s).await;
    }
    async fn post_ok(s: &MockServer, domain: &str, times: u64) {
        Mock::given(method("POST")).and(path("/profiles/e5837e/rewrites"))
            .and(body_json(json!({"name": domain, "content": GATE})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"id": "new"}})))
            .expect(times).mount(s).await;
    }

    #[tokio::test]
    async fn close_creates_rewrite_to_gate_ip() {
        let s = MockServer::start().await;
        list(&s, json!([])).await;
        post_ok(&s, "a.example", 1).await;
        post_ok(&s, "b.example", 1).await;
        nd(&s, false).apply(&client("c1", &["a.example", "b.example"], Mode::RewriteToGate), false, gate()).await.unwrap();
    }
    #[tokio::test]
    async fn close_is_idempotent_when_rewrite_exists() {
        let s = MockServer::start().await;
        list(&s, json!([{"id": "r1", "name": "a.example", "content": GATE}])).await;
        post_ok(&s, "a.example", 0).await;
        post_ok(&s, "b.example", 1).await;
        nd(&s, false).apply(&client("c1", &["a.example", "b.example"], Mode::RewriteToGate), false, gate()).await.unwrap();
    }
    #[tokio::test]
    async fn conflict_answer_on_create_counts_as_success() {
        let s = MockServer::start().await;
        list(&s, json!([])).await;
        Mock::given(method("POST")).and(path("/profiles/e5837e/rewrites"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"errors": [{"code": "conflict"}]})))
            .mount(&s).await;
        nd(&s, false).apply(&client("c1", &["a.example"], Mode::RewriteToGate), false, gate()).await.unwrap();
    }
    #[tokio::test]
    async fn open_deletes_only_own_rewrites() {
        let s = MockServer::start().await;
        list(&s, json!([
            {"id": "r1", "name": "a.example", "content": GATE},
            {"id": "r2", "name": "b.example", "content": "10.0.0.9"},
            {"id": "r3", "name": "other.com", "content": GATE},
        ])).await;
        for (id, n) in [("r1", 1), ("r2", 0), ("r3", 0)] {
            Mock::given(method("DELETE")).and(path(format!("/profiles/e5837e/rewrites/{id}")))
                .respond_with(ResponseTemplate::new(204)).expect(n).mount(&s).await;
        }
        nd(&s, false).apply(&client("c1", &["a.example", "b.example"], Mode::RewriteToGate), true, gate()).await.unwrap();
    }
    #[tokio::test]
    async fn denylist_pause_open_sends_active_false_and_close_true() {
        let s = MockServer::start().await;
        for (active, n) in [(false, 1), (true, 1)] {
            Mock::given(method("PATCH")).and(path("/profiles/e5837e/denylist/a.example")).and(body_json(json!({"active": active})))
                .respond_with(ResponseTemplate::new(204)).expect(n).mount(&s).await;
        }
        let c = client("c1", &["a.example"], Mode::DenylistPause);
        nd(&s, false).apply(&c, true, gate()).await.unwrap();
        nd(&s, false).apply(&c, false, gate()).await.unwrap();
    }
    #[tokio::test]
    async fn error_lists_failed_domains_but_still_handles_the_rest() {
        let s = MockServer::start().await;
        list(&s, json!([])).await;
        Mock::given(method("POST")).and(path("/profiles/e5837e/rewrites")).and(body_json(json!({"name": "bad.example", "content": GATE})))
            .respond_with(ResponseTemplate::new(500)).expect(1).mount(&s).await;
        post_ok(&s, "good.example", 1).await;
        let e = nd(&s, false).apply(&client("c1", &["bad.example", "good.example"], Mode::RewriteToGate), false, gate()).await.unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("bad.example") && !msg.contains("good.example"), "{msg}");
    }
    #[tokio::test]
    async fn not_found_on_denylist_names_the_domain_and_continues() {
        let s = MockServer::start().await;
        Mock::given(method("PATCH")).and(path("/profiles/e5837e/denylist/missing.example"))
            .respond_with(ResponseTemplate::new(404)).expect(1).mount(&s).await;
        Mock::given(method("PATCH")).and(path("/profiles/e5837e/denylist/ok.example"))
            .respond_with(ResponseTemplate::new(204)).expect(1).mount(&s).await;
        let e = nd(&s, false).apply(&client("c1", &["missing.example", "ok.example"], Mode::DenylistPause), true, gate()).await.unwrap_err();
        assert!(format!("{e:#}").contains("missing.example"));
    }
    #[tokio::test]
    async fn sends_api_key_header_and_parses_profiles() {
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/profiles")).and(header("x-api-key", "k123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "e5837e", "name": "Home", "role": "editor"}]})))
            .expect(1).mount(&s).await;
        let p = nd(&s, false).profiles().await.unwrap();
        assert_eq!(p, vec![ProfileInfo { id: "e5837e".into(), name: "Home".into(), role: "editor".into() }]);
    }
    #[tokio::test]
    async fn dry_run_sends_nothing() {
        let s = MockServer::start().await;
        let c = client("c1", &["a.example"], Mode::RewriteToGate);
        nd(&s, true).apply(&c, false, gate()).await.unwrap();
        nd(&s, true).apply(&c, true, gate()).await.unwrap();
        assert!(s.received_requests().await.unwrap().is_empty());
    }
    #[tokio::test]
    async fn ensure_closed_on_start_follows_the_ledger() {
        let s = MockServer::start().await;
        list(&s, json!([{"id": "r9", "name": "open.example", "content": GATE}])).await;
        post_ok(&s, "closed.example", 1).await;
        Mock::given(method("DELETE")).and(path("/profiles/e5837e/rewrites/r9"))
            .respond_with(ResponseTemplate::new(204)).expect(1).mount(&s).await;
        let mut cfg = Config::from_toml(include_str!("../paygate.example.toml"), &|_| None).unwrap();
        let mut c1 = cfg.clients[0].clone();
        c1.slug = "open-client-0001".into(); c1.address = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq".into(); c1.domains = vec!["open.example".into()];
        let mut c0 = cfg.clients[0].clone();
        c0.slug = "closed-client-01".into(); c0.domains = vec!["closed.example".into()];
        cfg.clients = vec![c0, c1];
        cfg.nextdns.gate_ip = gate();
        nd(&s, false).ensure_closed_on_start(&cfg, &["open-client-0001".to_string()]).await.unwrap();
    }

    fn p(id: &str, role: &str) -> ProfileInfo { ProfileInfo { id: id.into(), name: id.into(), role: role.into() } }
    #[test]
    fn check_report_accepts_only_the_wanted_profile_with_write_role() {
        assert!(check_report(&[p("e5837e", "editor")], "e5837e").1);
        assert!(check_report(&[p("e5837e", "owner")], "e5837e").1);
        assert!(!check_report(&[p("e5837e", "editor"), p("zzzzzz", "owner")], "e5837e").1, "extra profile");
        assert!(!check_report(&[p("e5837e", "viewer")], "e5837e").1, "read-only role");
        assert!(!check_report(&[p("zzzzzz", "owner")], "e5837e").1, "profile not visible");
        assert!(!check_report(&[], "e5837e").1);
    }
}
