//! NextDNS API client: rewrites to the gate IP (or denylist pause) per client.
//! The API key is only ever sent as the `X-Api-Key` header and never logged.

use std::collections::HashMap;
use std::net::IpAddr;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;

use crate::config::{normalize_domain, Client, Config, Mode};

pub struct NextDns {
    http: reqwest::Client,
    api_key: String,
    profile: String,
    base_url: String,
    dry_run: bool,
}

#[derive(Deserialize)]
struct Rewrite {
    id: String,
    name: String,
    content: String,
}

#[derive(Deserialize)]
struct DenyEntry {
    id: String,
    #[serde(default = "default_true")]
    active: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize)]
struct ProfileRow {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    role: String,
}

impl NextDns {
    pub fn new(api_key: String, profile: String, base_url: String, dry_run: bool) -> NextDns {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("reqwest client");
        NextDns {
            http,
            api_key,
            profile,
            base_url: base_url.trim_end_matches('/').to_string(),
            dry_run,
        }
    }

    /// The API key as a header value that reqwest/hyper never print in debug output.
    fn key_header(&self) -> reqwest::header::HeaderValue {
        let mut v = reqwest::header::HeaderValue::from_str(&self.api_key).expect("valid key");
        v.set_sensitive(true);
        v
    }

    fn url(&self, tail: &str) -> String {
        format!("{}/profiles/{}{}", self.base_url, self.profile, tail)
    }

    async fn check(resp: reqwest::Response) -> Result<reqwest::Response> {
        let status = resp.status();
        if status.is_success() {
            Ok(resp)
        } else {
            bail!("HTTP {status}")
        }
    }

    async fn rewrites(&self) -> Result<Vec<Rewrite>> {
        let resp = self
            .http
            .get(self.url("/rewrites"))
            .header("X-Api-Key", self.key_header())
            .send()
            .await?;
        let body: Data<Vec<Rewrite>> = Self::check(resp).await?.json().await?;
        Ok(body.data)
    }

    pub async fn profiles(&self) -> Result<Vec<(String, String, String)>> {
        let resp = self
            .http
            .get(format!("{}/profiles", self.base_url))
            .header("X-Api-Key", self.key_header())
            .send()
            .await?;
        let body: Data<Vec<ProfileRow>> = Self::check(resp).await?.json().await?;
        Ok(body
            .data
            .into_iter()
            .map(|p| (p.id, p.name, p.role))
            .collect())
    }

    pub async fn apply(&self, client: &Client, open: bool, gate_ips: &[IpAddr]) -> Result<()> {
        if self.dry_run {
            log::info!(
                "dry-run: would set client {} {} ({:?})",
                client.slug,
                if open { "open" } else { "closed" },
                client.mode
            );
            return Ok(());
        }
        let mut errors: Vec<String> = Vec::new();
        match client.mode {
            Mode::RewriteToGate => {
                let existing = match self.rewrites().await {
                    Ok(r) => r,
                    Err(e) => bail!("listing rewrites failed: {e:#}"),
                };
                for d in &client.domains {
                    for gate_ip in gate_ips {
                        let ip = gate_ip.to_string();
                        let res = if open {
                            self.delete_own(&existing, d, &ip).await
                        } else if existing.iter().any(|r| &r.name == d && r.content == ip) {
                            Ok(())
                        } else {
                            self.create(d, &ip).await
                        };
                        if let Err(e) = res {
                            errors.push(format!("{d} ({ip}): {e:#}"));
                        }
                    }
                }
            }
            Mode::DenylistPause => {
                for d in &client.domains {
                    if let Err(e) = self.patch_denylist(d, !open).await {
                        errors.push(format!("{d}: {e:#}"));
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow!("nextdns errors: {}", errors.join("; ")))
        }
    }

    async fn create(&self, domain: &str, ip: &str) -> Result<()> {
        let resp = self
            .http
            .post(self.url("/rewrites"))
            .header("X-Api-Key", self.key_header())
            .json(&serde_json::json!({"name": domain, "content": ip}))
            .send()
            .await?;
        Self::check(resp).await.map(|_| ())
    }

    async fn delete_own(&self, existing: &[Rewrite], domain: &str, ip: &str) -> Result<()> {
        for r in existing
            .iter()
            .filter(|r| r.name == domain && r.content == ip)
        {
            let resp = self
                .http
                .delete(self.url(&format!("/rewrites/{}", r.id)))
                .header("X-Api-Key", self.key_header())
                .send()
                .await?;
            Self::check(resp).await?;
        }
        Ok(())
    }

    async fn patch_denylist(&self, domain: &str, active: bool) -> Result<()> {
        let resp = self
            .http
            .patch(self.url(&format!("/denylist/{domain}")))
            .header("X-Api-Key", self.key_header())
            .json(&serde_json::json!({"active": active}))
            .send()
            .await?;
        Self::check(resp).await.map(|_| ())
    }

    /// Makes sure every wanted denylist entry exists and has the wanted `active` state
    /// (`(domain, active)`; blocked = active). Missing entries are created, entries
    /// with a different state are patched, all other entries are left alone.
    /// PATCH on a missing entry is a 404, hence the list first. Sends nothing in dry-run.
    pub async fn ensure_denylist(&self, wanted: &[(String, bool)]) -> Result<()> {
        if self.dry_run || wanted.is_empty() {
            return Ok(());
        }
        let resp = self
            .http
            .get(self.url("/denylist"))
            .header("X-Api-Key", self.key_header())
            .send()
            .await?;
        let body: Data<Vec<DenyEntry>> = Self::check(resp).await?.json().await?;
        let existing: HashMap<String, bool> = body
            .data
            .into_iter()
            .map(|e| (normalize_domain(&e.id), e.active))
            .collect();
        let mut errors: Vec<String> = Vec::new();
        for (domain, active) in wanted {
            let domain = normalize_domain(domain);
            let res = match existing.get(&domain) {
                None => self.create_denylist(&domain, *active).await,
                Some(cur) if cur != active => self.patch_denylist(&domain, *active).await,
                Some(_) => Ok(()),
            };
            if let Err(e) = res {
                errors.push(format!("{domain}: {e:#}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow!("denylist errors: {}", errors.join("; ")))
        }
    }

    async fn create_denylist(&self, domain: &str, active: bool) -> Result<()> {
        let resp = self
            .http
            .post(self.url("/denylist"))
            .header("X-Api-Key", self.key_header())
            .json(&serde_json::json!({"id": domain, "active": active}))
            .send()
            .await?;
        Self::check(resp).await.map(|_| ())
    }

    /// Reconcile NextDNS with the DB at startup: closed unless the slug has an open window.
    pub async fn ensure_closed_on_start(&self, cfg: &Config, open_slugs: &[String]) {
        for c in &cfg.clients {
            let open = open_slugs.iter().any(|s| s == &c.slug);
            if let Err(e) = self
                .apply(c, open, &cfg.nextdns.gate_ips)
                .await
                .context(c.slug.clone())
            {
                log::error!("startup reconcile failed: {e:#}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const GATE: &str = "192.168.1.10";

    fn client(mode: Mode, domains: &[&str]) -> Client {
        Client {
            slug: "abcdefghijkl".into(),
            label: "Test".into(),
            address: "x".into(),
            domains: domains.iter().map(|s| s.to_string()).collect(),
            mode,
            price_sats_per_hour: 1000,
            min_sats: 500,
            links: vec![],
            webhook: None,
        }
    }

    fn nd(s: &MockServer, dry: bool) -> NextDns {
        NextDns::new("test-key".into(), "p1".into(), s.uri(), dry)
    }

    fn gate() -> IpAddr {
        GATE.parse().unwrap()
    }

    async fn list(s: &MockServer, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(s)
            .await;
    }

    #[test]
    fn api_key_header_is_marked_sensitive() {
        let nd = NextDns::new("test-key".into(), "e5837e".into(), "http://x".into(), false);
        assert!(nd.key_header().is_sensitive());
        assert_eq!(nd.key_header().to_str().unwrap(), "test-key");
    }

    #[tokio::test]
    async fn close_creates_rewrite_to_gate_ip() {
        let s = MockServer::start().await;
        list(&s, serde_json::json!({"data": []})).await;
        Mock::given(method("POST"))
            .and(path("/profiles/p1/rewrites"))
            .and(body_json(
                serde_json::json!({"name":"a.example","content":GATE}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":"r1"}})),
            )
            .expect(1)
            .mount(&s)
            .await;
        nd(&s, false)
            .apply(
                &client(Mode::RewriteToGate, &["a.example"]),
                false,
                &[gate()],
            )
            .await
            .unwrap();
    }

    const GATE2: &str = "100.64.0.7";

    fn gates() -> Vec<IpAddr> {
        vec![GATE.parse().unwrap(), GATE2.parse().unwrap()]
    }

    #[tokio::test]
    async fn close_creates_one_rewrite_per_domain_and_gate_ip() {
        let s = MockServer::start().await;
        list(&s, serde_json::json!({"data": []})).await;
        Mock::given(method("POST"))
            .and(path("/profiles/p1/rewrites"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":"r"}})),
            )
            .expect(4)
            .mount(&s)
            .await;
        nd(&s, false)
            .apply(
                &client(Mode::RewriteToGate, &["a.example", "b.example"]),
                false,
                &gates(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn close_adds_only_missing_gate_ip() {
        let s = MockServer::start().await;
        list(
            &s,
            serde_json::json!({"data":[{"id":"r1","name":"a.example","content":GATE}]}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/profiles/p1/rewrites"))
            .and(body_json(
                serde_json::json!({"name":"a.example","content":GATE2}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":"r2"}})),
            )
            .expect(1)
            .mount(&s)
            .await;
        nd(&s, false)
            .apply(
                &client(Mode::RewriteToGate, &["a.example"]),
                false,
                &gates(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn open_deletes_all_gate_ip_rewrites_of_client() {
        let s = MockServer::start().await;
        list(
            &s,
            serde_json::json!({"data":[
                {"id":"m1","name":"a.example","content":GATE},
                {"id":"m2","name":"a.example","content":GATE2},
                {"id":"foreign","name":"a.example","content":"10.9.9.9"}
            ]}),
        )
        .await;
        for id in ["m1", "m2"] {
            Mock::given(method("DELETE"))
                .and(path(format!("/profiles/p1/rewrites/{id}")))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&s)
                .await;
        }
        Mock::given(method("DELETE"))
            .and(path("/profiles/p1/rewrites/foreign"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&s)
            .await;
        nd(&s, false)
            .apply(&client(Mode::RewriteToGate, &["a.example"]), true, &gates())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn close_is_idempotent_when_rewrite_exists() {
        let s = MockServer::start().await;
        list(
            &s,
            serde_json::json!({"data":[{"id":"r1","name":"a.example","content":GATE}]}),
        )
        .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&s)
            .await;
        nd(&s, false)
            .apply(
                &client(Mode::RewriteToGate, &["a.example"]),
                false,
                &[gate()],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn open_deletes_only_own_rewrites() {
        let s = MockServer::start().await;
        list(
            &s,
            serde_json::json!({"data":[
                {"id":"mine","name":"a.example","content":GATE},
                {"id":"foreign","name":"a.example","content":"10.9.9.9"}
            ]}),
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path("/profiles/p1/rewrites/mine"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&s)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/profiles/p1/rewrites/foreign"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&s)
            .await;
        nd(&s, false)
            .apply(
                &client(Mode::RewriteToGate, &["a.example"]),
                true,
                &[gate()],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn denylist_pause_open_sends_active_false() {
        let s = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/p1/denylist/a.example"))
            .and(body_json(serde_json::json!({"active": false})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&s)
            .await;
        nd(&s, false)
            .apply(
                &client(Mode::DenylistPause, &["a.example"]),
                true,
                &[gate()],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn error_lists_failed_domains() {
        let s = MockServer::start().await;
        list(&s, serde_json::json!({"data": []})).await;
        Mock::given(method("POST"))
            .and(body_json(
                serde_json::json!({"name":"bad.example","content":GATE}),
            ))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(body_json(
                serde_json::json!({"name":"ok.example","content":GATE}),
            ))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&s)
            .await;
        let err = nd(&s, false)
            .apply(
                &client(Mode::RewriteToGate, &["bad.example", "ok.example"]),
                false,
                &[gate()],
            )
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("bad.example"), "{msg}");
        assert!(!msg.contains("ok.example"), "{msg}");
    }

    #[tokio::test]
    async fn sends_api_key_header() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/profiles"))
            .and(header("X-Api-Key", "test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data":[{"id":"p1","name":"Home","role":"owner"}]}),
            ))
            .expect(1)
            .mount(&s)
            .await;
        let p = nd(&s, false).profiles().await.unwrap();
        assert_eq!(p, vec![("p1".into(), "Home".into(), "owner".into())]);
    }

    #[tokio::test]
    async fn dry_run_sends_nothing() {
        let s = MockServer::start().await;
        nd(&s, true)
            .apply(
                &client(Mode::RewriteToGate, &["a.example"]),
                false,
                &[gate()],
            )
            .await
            .unwrap();
        nd(&s, true)
            .apply(
                &client(Mode::DenylistPause, &["a.example"]),
                true,
                &[gate()],
            )
            .await
            .unwrap();
        assert!(s.received_requests().await.unwrap().is_empty());
    }

    fn denylist_get(entries: serde_json::Value) -> Mock {
        Mock::given(method("GET"))
            .and(path("/profiles/p1/denylist"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": entries})),
            )
    }

    fn want(d: &str, active: bool) -> Vec<(String, bool)> {
        vec![(d.to_string(), active)]
    }

    #[tokio::test]
    async fn ensure_denylist_creates_only_missing_entries() {
        let s = MockServer::start().await;
        denylist_get(serde_json::json!([
            {"id":"here.example","active":true},
            {"id":"foreign.example","active":false}
        ]))
        .mount(&s)
        .await;
        Mock::given(method("POST"))
            .and(path("/profiles/p1/denylist"))
            .and(body_json(
                serde_json::json!({"id":"new.example","active":true}),
            ))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&s)
            .await;
        let w = vec![
            ("here.example".to_string(), true),
            ("New.Example".to_string(), true),
        ];
        nd(&s, false).ensure_denylist(&w).await.unwrap();
        let reqs = s.received_requests().await.unwrap();
        // GET + one POST; foreign.example and here.example untouched.
        assert_eq!(reqs.len(), 2, "{reqs:?}");
    }

    #[tokio::test]
    async fn ensure_denylist_creates_with_desired_active_state() {
        let s = MockServer::start().await;
        denylist_get(serde_json::json!([])).mount(&s).await;
        Mock::given(method("POST"))
            .and(path("/profiles/p1/denylist"))
            .and(body_json(
                serde_json::json!({"id":"a.example","active":false}),
            ))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&s)
            .await;
        nd(&s, false)
            .ensure_denylist(&want("a.example", false))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ensure_denylist_repairs_state_of_existing_entry() {
        let s = MockServer::start().await;
        denylist_get(serde_json::json!([
            {"id":"a.example","active":false},
            {"id":"b.example","active":true}
        ]))
        .mount(&s)
        .await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/p1/denylist/a.example"))
            .and(body_json(serde_json::json!({"active": true})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&s)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/p1/denylist/b.example"))
            .and(body_json(serde_json::json!({"active": false})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&s)
            .await;
        let w = vec![
            ("a.example".to_string(), true),
            ("b.example".to_string(), false),
        ];
        nd(&s, false).ensure_denylist(&w).await.unwrap();
    }

    #[tokio::test]
    async fn ensure_denylist_dry_run_sends_nothing() {
        let s = MockServer::start().await;
        nd(&s, true)
            .ensure_denylist(&want("a.example", true))
            .await
            .unwrap();
        assert!(s.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn ensure_denylist_list_failure_is_error() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&s)
            .await;
        assert!(nd(&s, false)
            .ensure_denylist(&want("a.example", true))
            .await
            .is_err());
    }
}
