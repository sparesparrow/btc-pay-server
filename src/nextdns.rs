//! NextDNS API client: rewrites to the gate IP (or denylist pause) per client.
//! The API key is only ever sent as the `X-Api-Key` header and never logged.

use std::net::IpAddr;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;

use crate::config::{Client, Config, Mode};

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
            .header("X-Api-Key", &self.api_key)
            .send()
            .await?;
        let body: Data<Vec<Rewrite>> = Self::check(resp).await?.json().await?;
        Ok(body.data)
    }

    pub async fn profiles(&self) -> Result<Vec<(String, String, String)>> {
        let resp = self
            .http
            .get(format!("{}/profiles", self.base_url))
            .header("X-Api-Key", &self.api_key)
            .send()
            .await?;
        let body: Data<Vec<ProfileRow>> = Self::check(resp).await?.json().await?;
        Ok(body
            .data
            .into_iter()
            .map(|p| (p.id, p.name, p.role))
            .collect())
    }

    pub async fn apply(&self, client: &Client, open: bool, gate_ip: IpAddr) -> Result<()> {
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
                let ip = gate_ip.to_string();
                for d in &client.domains {
                    let res = if open {
                        self.delete_own(&existing, d, &ip).await
                    } else if existing.iter().any(|r| &r.name == d) {
                        Ok(())
                    } else {
                        self.create(d, &ip).await
                    };
                    if let Err(e) = res {
                        errors.push(format!("{d}: {e:#}"));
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
            .header("X-Api-Key", &self.api_key)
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
                .header("X-Api-Key", &self.api_key)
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
            .header("X-Api-Key", &self.api_key)
            .json(&serde_json::json!({"active": active}))
            .send()
            .await?;
        Self::check(resp).await.map(|_| ())
    }

    /// Reconcile NextDNS with the DB at startup: closed unless the slug has an open window.
    pub async fn ensure_closed_on_start(&self, cfg: &Config, open_slugs: &[String]) {
        for c in &cfg.clients {
            let open = open_slugs.iter().any(|s| s == &c.slug);
            if let Err(e) = self
                .apply(c, open, cfg.nextdns.gate_ip)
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
            .apply(&client(Mode::RewriteToGate, &["a.example"]), false, gate())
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
            .apply(&client(Mode::RewriteToGate, &["a.example"]), false, gate())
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
            .apply(&client(Mode::RewriteToGate, &["a.example"]), true, gate())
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
            .apply(&client(Mode::DenylistPause, &["a.example"]), true, gate())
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
                gate(),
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
            .apply(&client(Mode::RewriteToGate, &["a.example"]), false, gate())
            .await
            .unwrap();
        nd(&s, true)
            .apply(&client(Mode::DenylistPause, &["a.example"]), true, gate())
            .await
            .unwrap();
        assert!(s.received_requests().await.unwrap().is_empty());
    }
}
