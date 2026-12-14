//! NextDNS API client: a closed window rewrites the client's domains to the gate.
//! The API key goes only into the request header, never into errors or logs.

use crate::config::{covers, normalize_domain, Client, Config, Mode};
use crate::ledger::Ledger;
use anyhow::{anyhow, bail, Context, Result};
use log::{info, warn};
use reqwest::header::HeaderValue;
use reqwest::{redirect, Method};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

pub const BASE_URL: &str = "https://api.nextdns.io";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// NextDNS allows about 60 writes a minute per profile and answers 429 beyond that.
const RATE_LIMIT_RETRIES: u32 = 3;
const RATE_LIMIT_DELAY: Duration = Duration::from_secs(2);
// Short enough that a tick in GitHub Actions (4 min limit) still finishes.
const RATE_LIMIT_MAX_DELAY: Duration = Duration::from_secs(20);

// No `Debug`: it would print the key.
pub struct NextDns {
    api_key: String,
    profile: String,
    base_url: String,
    dry_run: bool,
    http: reqwest::Client,
    /// First wait after a 429 when the server sends no `Retry-After`; doubles each retry.
    retry_delay: Duration,
    /// Remembers which rewrites are ours; without it only `content == gate_ip` says so.
    ledger: Option<Arc<Ledger>>,
}

impl NextDns {
    pub fn new(api_key: String, profile: String, base_url: String, dry_run: bool) -> NextDns {
        NextDns {
            api_key: api_key.trim().to_string(),
            profile,
            base_url: base_url.trim_end_matches('/').to_string(),
            dry_run,
            http: http_client(HTTP_TIMEOUT),
            retry_delay: RATE_LIMIT_DELAY,
            ledger: None,
        }
    }

    /// Records every rewrite created, so that a changed `gate_ip` or a removed domain
    /// does not leave rewrites behind that nothing would recognise as ours.
    pub fn with_ledger(mut self, ledger: Arc<Ledger>) -> NextDns {
        self.ledger = Some(ledger);
        self
    }

    /// Replaces the request timeout (tests use a short one).
    #[cfg(test)]
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> NextDns {
        self.http = http_client(timeout);
        self
    }

    /// Makes NextDNS match the window. Idempotent; tries every domain and
    /// reports all failures in one error. `dry_run` only logs.
    pub async fn apply(&self, client: &Client, open: bool, gate_ips: &[IpAddr]) -> Result<()> {
        let action = if open { "open" } else { "close" };
        if self.dry_run {
            for domain in &client.domains {
                info!("dry run: would {action} {domain}");
            }
            return Ok(());
        }
        let failures = match client.mode {
            Mode::RewriteToGate => self.apply_rewrites(&client.slug, &client.domains, open, gate_ips).await,
            Mode::DenylistPause => self.apply_denylist(&client.domains, open).await,
        };
        if !open {
            self.disable_overriding_allowlist(&client.domains).await;
        }
        if !failures.is_empty() {
            bail!("NextDNS {action} failed: {}", failures.join("; "));
        }
        Ok(())
    }

    /// Closed = a rewrite to every gate IP exists. Returns one line per failure.
    async fn apply_rewrites(
        &self,
        slug: &str,
        domains: &[String],
        open: bool,
        gate_ips: &[IpAddr],
    ) -> Vec<String> {
        let path = format!("/profiles/{}/rewrites", self.profile);
        let rewrites: Vec<Rewrite> = match self.list(&path).await {
            Ok(rewrites) => rewrites,
            Err(e) => return vec![format!("{}: cannot list rewrites: {e:#}", domains.join(", "))],
        };
        let tracked = self.tracked(slug);
        let is_tracked = |domain: &str, id: &str| tracked.iter().any(|(d, i)| d == domain && i == id);
        let to_gate = |r: &Rewrite| gate_ips.iter().any(|ip| r.points_to(*ip));
        // Plain loops: a lazy iterator held across `.await` makes the future unspawnable.
        let mut failures = Vec::new();
        for domain in domains {
            let same_name: Vec<&Rewrite> = rewrites
                .iter()
                .filter(|r| normalize_domain(&r.name) == *domain)
                .collect();
            // Ours: created here (whatever it points to now), or, for rewrites from
            // before the ledger kept track, pointing to a gate IP.
            let (ours, foreign): (Vec<&Rewrite>, Vec<&Rewrite>) = same_name
                .into_iter()
                .partition(|r| is_tracked(domain, &r.id) || to_gate(r));
            if open {
                for rewrite in ours {
                    let target = format!("{path}/{}", rewrite.id);
                    match self.call(Method::DELETE, &target, None).await {
                        Ok(_) => self.forget(&rewrite.id),
                        Err(e) => failures.push(format!("{domain}: {e:#}")),
                    }
                }
                if let Some(rewrite) = foreign.first() {
                    failures.push(format!(
                        "{domain}: rewrite to {} is not ours, domain stays redirected",
                        rewrite.content
                    ));
                }
                continue;
            }
            if !foreign.is_empty() {
                warn!("{domain} has a rewrite to another target, the gate page is not shown");
                continue;
            }
            for ip in gate_ips {
                if let Some(good) = ours.iter().find(|r| r.points_to(*ip)) {
                    // Created before the ledger existed: adopt it.
                    if !is_tracked(domain, &good.id) {
                        self.remember(slug, domain, &good.id, *ip);
                    }
                    continue;
                }
                let body = json!({"name": domain, "content": ip.to_string()});
                match self.call(Method::POST, &path, Some(body)).await {
                    Ok(created) => {
                        let id = created
                            .as_ref()
                            .and_then(|body| body.pointer("/data/id")?.as_str());
                        match id {
                            Some(id) => self.remember(slug, domain, id, *ip),
                            None => warn!("{domain}: NextDNS did not return the id of the rewrite"),
                        }
                    }
                    Err(e) => failures.push(format!("{domain}: {e:#}")),
                }
            }
        }
        failures
    }

    /// `(domain, id)` of the rewrites the ledger holds for `slug`.
    fn tracked(&self, slug: &str) -> Vec<(String, String)> {
        let Some(ledger) = &self.ledger else {
            return Vec::new();
        };
        match ledger.rewrites() {
            Ok(rows) => rows
                .into_iter()
                .filter(|row| row.slug == slug)
                .map(|row| (row.domain, row.id))
                .collect(),
            Err(e) => {
                warn!("cannot read the rewrite ledger: {e:#}");
                Vec::new()
            }
        }
    }

    fn remember(&self, slug: &str, domain: &str, id: &str, gate_ip: IpAddr) {
        if let Some(ledger) = &self.ledger {
            if let Err(e) = ledger.record_rewrite(slug, domain, id, &gate_ip.to_string()) {
                warn!("cannot record the rewrite of {domain}: {e:#}");
            }
        }
    }

    fn forget(&self, id: &str) {
        if let Some(ledger) = &self.ledger {
            if let Err(e) = ledger.forget_rewrite(id) {
                warn!("cannot forget rewrite {id}: {e:#}");
            }
        }
    }

    /// Deletes the rewrites this daemon made that the config no longer wants: a domain
    /// or client that is gone, a client that left rewrite mode, or an IP no longer in `gate_ips`.
    async fn remove_stale_rewrites(&self, cfg: &Config) -> Vec<String> {
        let Some(ledger) = &self.ledger else {
            return Vec::new();
        };
        let rows = match ledger.rewrites() {
            Ok(rows) => rows,
            Err(e) => return vec![format!("rewrite ledger: {e:#}")],
        };
        let gate_ips = &cfg.nextdns.gate_ips;
        let stale: Vec<_> = rows
            .into_iter()
            .filter(|row| {
                let wanted = cfg.clients.iter().any(|c| {
                    c.slug == row.slug
                        && c.mode == Mode::RewriteToGate
                        && c.domains.contains(&row.domain)
                }) && row.content.parse().is_ok_and(|ip| gate_ips.contains(&ip));
                !wanted
            })
            .collect();
        if stale.is_empty() {
            return Vec::new();
        }
        let path = format!("/profiles/{}/rewrites", self.profile);
        let listed: Vec<Rewrite> = match self.list(&path).await {
            Ok(listed) => listed,
            Err(e) => return vec![format!("cannot list rewrites: {e:#}")],
        };
        let mut failures = Vec::new();
        for row in stale {
            if listed.iter().any(|r| r.id == row.id) {
                let target = format!("{path}/{}", row.id);
                if let Err(e) = self.call(Method::DELETE, &target, None).await {
                    failures.push(format!("{}: {e:#}", row.domain));
                    continue;
                }
                info!("{}: removed a rewrite that the config no longer wants", row.domain);
            }
            self.forget(&row.id);
        }
        failures
    }

    /// Makes every wanted `(domain, active)` denylist entry exist with that state
    /// (active = blocked). Missing entries are created, others with a different state
    /// patched, the rest of the denylist is left alone. Sends nothing in a dry run.
    pub async fn ensure_denylist(&self, wanted: &[(String, bool)]) -> Result<()> {
        if self.dry_run || wanted.is_empty() {
            return Ok(());
        }
        let list = format!("/profiles/{}/denylist", self.profile);
        let existing: Vec<DenyEntry> = self.list(&list).await.context("cannot list the denylist")?;
        let mut failures = Vec::new();
        for (domain, active) in wanted {
            let current = existing
                .iter()
                .find(|e| normalize_domain(&e.id) == *domain)
                .map(|e| e.active);
            let result = match current {
                None => {
                    let entry = json!({"id": domain, "active": active});
                    self.call(Method::POST, &list, Some(entry)).await
                }
                Some(current) if current != *active => {
                    let path = format!("{list}/{domain}");
                    self.call(Method::PATCH, &path, Some(json!({"active": active}))).await
                }
                Some(_) => Ok(None),
            };
            if let Err(e) = result {
                failures.push(format!("{domain}: {e:#}"));
            }
        }
        let blocked: Vec<String> = wanted
            .iter()
            .filter(|(_, active)| *active)
            .map(|(domain, _)| domain.clone())
            .collect();
        self.disable_overriding_allowlist(&blocked).await;
        if !failures.is_empty() {
            bail!("NextDNS denylist failed: {}", failures.join("; "));
        }
        Ok(())
    }

    /// An active allowlist entry for a domain, a parent or a subdomain of it wins over the
    /// denylist (NextDNS docs), so one click in the NextDNS UI would open the domain for
    /// good. Closing deactivates such entries. Best effort: a failure is only logged,
    /// because the close itself has already been applied, and the next close tries again.
    async fn disable_overriding_allowlist(&self, domains: &[String]) {
        if self.dry_run || domains.is_empty() {
            return;
        }
        let list = format!("/profiles/{}/allowlist", self.profile);
        let entries: Vec<DenyEntry> = match self.list(&list).await {
            Ok(entries) => entries,
            Err(e) => return warn!("cannot check the allowlist: {e:#}"),
        };
        for entry in entries.iter().filter(|e| e.active) {
            let id = normalize_domain(&entry.id);
            if !domains.iter().any(|d| overlaps(d, &id)) {
                continue;
            }
            let path = format!("{list}/{}", entry.id);
            match self
                .call(Method::PATCH, &path, Some(json!({"active": false})))
                .await
            {
                Ok(_) => warn!("{id}: allowlist entry would bypass the gate; deactivated it"),
                Err(e) => warn!(
                    "{id}: allowlist entry would bypass the gate, cannot deactivate it: {e:#}"
                ),
            }
        }
    }

    /// Closed = the denylist entry is active; a missing entry is created when closing.
    async fn apply_denylist(&self, domains: &[String], open: bool) -> Vec<String> {
        let mut failures = Vec::new();
        for domain in domains {
            let path = format!("/profiles/{}/denylist/{domain}", self.profile);
            let body = json!({"active": !open});
            let result = match self.call(Method::PATCH, &path, Some(body)).await {
                // Nothing to unblock when there is no entry; closing creates it.
                Err(e) if open && is_missing_entry(&e) => Ok(None),
                Err(e) if !open && is_not_found(&e) => {
                    let list = format!("/profiles/{}/denylist", self.profile);
                    let entry = json!({"id": domain, "active": true});
                    self.call(Method::POST, &list, Some(entry)).await
                }
                other => other,
            };
            if let Err(e) = result {
                failures.push(format!("{domain}: {e:#}"));
            }
        }
        failures
    }

    /// Closes every client without an open window, whatever NextDNS has now.
    pub async fn ensure_closed_on_start(&self, cfg: &Config, open_slugs: &[String]) -> Result<()> {
        let mut failures = Vec::new();
        if !self.dry_run {
            failures.extend(self.remove_stale_rewrites(cfg).await);
        }
        for client in &cfg.clients {
            if open_slugs.contains(&client.slug) {
                continue;
            }
            if let Err(e) = self.apply(client, false, &cfg.nextdns.gate_ips).await {
                failures.push(format!("{e:#}"));
            }
        }
        if !failures.is_empty() {
            bail!("closing on start failed: {}", failures.join("; "));
        }
        Ok(())
    }

    /// Every profile the key can see.
    pub async fn profiles(&self) -> Result<Vec<Profile>> {
        self.list("/profiles")
            .await
            .context("cannot list NextDNS profiles")
    }

    /// Settings that would break the gate: a gate domain on the denylist (NextDNS
    /// would block it before the rewrite applies) and an enabled NextDNS block page
    /// (certificate errors on blocked HTTPS sites without the NextDNS Root CA).
    /// An API failure is an error, never an empty list.
    pub async fn profile_warnings(&self, cfg: &Config) -> Result<Vec<String>> {
        let body = self
            .call(Method::GET, &format!("/profiles/{}", self.profile), None)
            .await
            .context("cannot read the NextDNS profile")?
            .context("empty response")?;
        let data = body.get("data").context("unexpected response shape")?;
        let denylist: Vec<String> = data
            .get("denylist")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.get("id")?.as_str())
            .map(normalize_domain)
            .collect();
        let mut warnings = Vec::new();
        for client in cfg.clients.iter().filter(|c| c.mode == Mode::RewriteToGate) {
            for domain in &client.domains {
                let related = denylist
                    .iter()
                    .find(|entry| covers(entry, domain) || covers(domain, entry));
                if let Some(entry) = related {
                    warnings.push(format!(
                        "{domain} is rewritten to the gate, but the denylist has {entry}; remove it from the denylist"
                    ));
                }
            }
        }
        let allowlist: Vec<String> = data
            .get("allowlist")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|entry| entry.get("active").and_then(Value::as_bool) != Some(false))
            .filter_map(|entry| entry.get("id")?.as_str())
            .map(normalize_domain)
            .collect();
        for domain in cfg.clients.iter().flat_map(|c| &c.domains) {
            if let Some(entry) = allowlist.iter().find(|entry| overlaps(domain, entry)) {
                warnings.push(format!(
                    "{domain} is gated, but the allowlist has {entry} active, which bypasses the gate; deactivate it (the next close does)"
                ));
            }
        }
        let block_page = data
            .pointer("/settings/blockPage/enabled")
            .and_then(Value::as_bool)
            == Some(true);
        if block_page {
            warnings.push(
                "NextDNS block page is enabled; turn it off, otherwise blocked HTTPS sites show a certificate error without the NextDNS Root CA".into(),
            );
        }
        Ok(warnings)
    }

    async fn list<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>> {
        let body = self
            .call(Method::GET, path, None)
            .await?
            .context("empty response")?;
        // The parser's message could repeat the body, so it is dropped.
        serde_json::from_value::<List<T>>(body)
            .map(|list| list.data)
            .map_err(|_| anyhow!("unexpected response shape"))
    }

    /// Replaces the first wait after a 429 (tests use a short one).
    #[cfg(test)]
    pub(crate) fn with_retry_delay(mut self, delay: Duration) -> NextDns {
        self.retry_delay = delay;
        self
    }

    /// `call_once`, repeated after a 429 (rate limit): it waits `Retry-After`, or an
    /// exponential delay, at most `RATE_LIMIT_MAX_DELAY`, and gives up after
    /// `RATE_LIMIT_RETRIES` retries with the 429 as the error.
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Option<Value>> {
        let mut delay = self.retry_delay;
        let mut retries = 0;
        loop {
            match self.call_once(method.clone(), path, body.clone()).await {
                Err(e) if retries < RATE_LIMIT_RETRIES && rate_limited(&e).is_some() => {
                    let wait = rate_limited(&e)
                        .flatten()
                        .unwrap_or(delay)
                        .min(RATE_LIMIT_MAX_DELAY);
                    warn!("NextDNS rate limit, retrying in {}s", wait.as_secs_f32());
                    tokio::time::sleep(wait).await;
                    delay = delay.saturating_mul(2);
                    retries += 1;
                }
                other => return other,
            }
        }
    }

    /// The JSON body of a successful call, if there is one. A non-empty
    /// `errors` member is a failure whatever the status says.
    async fn call_once(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Option<Value>> {
        let mut key = HeaderValue::from_str(&self.api_key)
            .map_err(|_| anyhow!("NEXTDNS_API_KEY has characters not allowed in a header"))?;
        key.set_sensitive(true);
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base_url))
            .header("X-Api-Key", key);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.map_err(|e| e.without_url())?;
        let status = response.status();
        if status.as_u16() == 429 {
            let after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            return Err(RateLimited(after).into());
        }
        let text = response.text().await.map_err(|e| e.without_url())?;
        let parsed: Option<Value> = serde_json::from_str(&text).ok();

        if let Some(errors) = parsed.as_ref().and_then(|body| body.get("errors")) {
            if !errors.is_null() && errors.as_array().is_none_or(|list| !list.is_empty()) {
                return Err(ApiError(status.as_u16(), Some(self.error_codes(errors))).into());
            }
        }
        if !status.is_success() {
            return Err(ApiError(status.as_u16(), None).into());
        }
        if parsed.is_none() && !text.trim().is_empty() {
            bail!("HTTP {}: response is not JSON", status.as_u16());
        }
        Ok(parsed)
    }

    /// Only the `code`s, and never the key even if the server repeats it.
    fn error_codes(&self, errors: &Value) -> String {
        let codes: Vec<&str> = errors
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|error| error.get("code")?.as_str())
            .collect();
        let mut codes = codes.join(", ");
        if !self.api_key.is_empty() {
            codes = codes.replace(&self.api_key, "***");
        }
        if codes.is_empty() {
            return "errors in the response".into();
        }
        codes.chars().take(100).collect()
    }
}

/// One of the two names is the other or a subdomain of it.
fn overlaps(a: &str, b: &str) -> bool {
    covers(a, b) || covers(b, a)
}

fn http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        // A redirect would carry the key header to another host.
        .redirect(redirect::Policy::none())
        .build()
        .expect("TLS backend of the HTTP client")
}

/// HTTP status (and error codes) of a failed call, so callers can tell a 404 apart.
#[derive(Debug)]
struct ApiError(u16, Option<String>);

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.1 {
            Some(codes) => write!(f, "HTTP {}: {codes}", self.0),
            None => write!(f, "HTTP {}", self.0),
        }
    }
}

impl std::error::Error for ApiError {}

/// A 429, with the server's `Retry-After` when it sent one in seconds.
#[derive(Debug)]
struct RateLimited(Option<Duration>);

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP 429: rate limited")
    }
}

impl std::error::Error for RateLimited {}

/// `Some(retry_after)` for a 429.
fn rate_limited(error: &anyhow::Error) -> Option<Option<Duration>> {
    error.downcast_ref::<RateLimited>().map(|e| e.0)
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ApiError>().is_some_and(|e| e.0 == 404)
}

/// A 404 that says the entry is missing, as opposed to a wrong profile or path.
fn is_missing_entry(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ApiError>()
        .is_some_and(|e| e.0 == 404 && e.1.as_deref().is_some_and(|codes| codes.contains("notFound")))
}

#[derive(Deserialize)]
struct List<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct Rewrite {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    content: String,
}

impl Rewrite {
    fn points_to(&self, ip: IpAddr) -> bool {
        self.content.parse() == Ok(ip)
    }
}

#[derive(Deserialize)]
struct DenyEntry {
    id: String,
    #[serde(default)]
    active: bool,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct Profile {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub role: String,
}

/// Why the key's reach is wider or weaker than it should be; empty when fine.
pub fn scope_warnings(profiles: &[Profile], wanted: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    let others: Vec<&str> = profiles
        .iter()
        .filter(|p| p.id != wanted)
        .map(|p| p.id.as_str())
        .collect();
    if !others.is_empty() {
        warnings.push(format!(
            "the API key also reaches other profiles: {}",
            others.join(", ")
        ));
    }
    match profiles.iter().find(|p| p.id == wanted) {
        None => warnings.push(format!("the API key does not see profile {wanted}")),
        Some(Profile { role, .. }) if role != "owner" && role != "editor" => warnings.push(format!(
            "role on profile {wanted} is {role:?}, not owner or editor"
        )),
        Some(_) => {}
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChainConfig, NextDnsConfig};
    use wiremock::matchers::{body_json, header, method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const KEY: &str = "test-key";
    const REWRITES: &str = "/profiles/abc123/rewrites";

    fn gate() -> IpAddr {
        "192.168.1.10".parse().unwrap()
    }

    fn client(slug: &str, mode: Mode, domains: &[&str]) -> Client {
        Client {
            slug: slug.into(),
            label: "Test".into(),
            address: "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu".into(),
            domains: domains.iter().map(|d| d.to_string()).collect(),
            mode,
            price_sats_per_hour: 1000,
            min_sats: 500,
            links: Vec::new(),
            webhook: None,
        }
    }

    fn rewriting(domains: &[&str]) -> Client {
        client("slug-aaaaaaaa", Mode::RewriteToGate, domains)
    }

    fn pausing(domains: &[&str]) -> Client {
        client("slug-aaaaaaaa", Mode::DenylistPause, domains)
    }

    fn dns_at(url: &str, dry_run: bool) -> NextDns {
        NextDns::new(KEY.into(), "abc123".into(), url.into(), dry_run)
    }

    fn dns(server: &MockServer) -> NextDns {
        dns_at(&server.uri(), false)
    }

    fn rewrite(id: &str, name: &str, content: &str) -> Value {
        json!({"id": id, "name": name, "type": "A", "content": content})
    }

    async fn mount_list(server: &MockServer, rewrites: Vec<Value>) {
        Mock::given(method("GET"))
            .and(path(REWRITES))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": rewrites})))
            .mount(server)
            .await;
    }

    fn created() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"data": {"id": "new1"}}))
    }

    /// "METHOD /path" of everything the server got, listing excluded.
    async fn writes(server: &MockServer) -> Vec<String> {
        let requests = server.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    #[tokio::test]
    async fn close_creates_rewrite_to_gate_ip() {
        let server = MockServer::start().await;
        mount_list(&server, vec![]).await;
        for domain in ["a.example", "b.example"] {
            Mock::given(method("POST"))
                .and(path(REWRITES))
                .and(body_json(json!({"name": domain, "content": "192.168.1.10"})))
                .respond_with(created())
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = rewriting(&["a.example", "b.example"]);
        dns(&server).apply(&client, false, &[gate()]).await.unwrap();
    }

    #[tokio::test]
    async fn every_gate_ip_gets_a_rewrite_and_open_removes_them_all() {
        let tailnet: IpAddr = "100.64.0.7".parse().unwrap();
        let server = MockServer::start().await;
        // One rewrite already points to the LAN gate; only the tailnet one is missing.
        mount_list(&server, vec![rewrite("r1", "a.example", "192.168.1.10")]).await;
        Mock::given(method("POST"))
            .and(path(REWRITES))
            .and(body_json(json!({"name": "a.example", "content": "100.64.0.7"})))
            .respond_with(created())
            .expect(1)
            .mount(&server)
            .await;
        let client = rewriting(&["a.example"]);
        dns(&server).apply(&client, false, &[gate(), tailnet]).await.unwrap();

        let server = MockServer::start().await;
        mount_list(
            &server,
            vec![
                rewrite("r1", "a.example", "192.168.1.10"),
                rewrite("r2", "a.example", "100.64.0.7"),
            ],
        )
        .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;
        dns(&server).apply(&client, true, &[gate(), tailnet]).await.unwrap();
    }

    #[tokio::test]
    async fn close_is_idempotent_when_rewrite_exists() {
        let server = MockServer::start().await;
        let existing = rewrite("r1", "A.Example.", "192.168.1.10");
        mount_list(&server, vec![existing]).await;
        let client = rewriting(&["a.example"]);
        dns(&server).apply(&client, false, &[gate()]).await.unwrap();
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn open_deletes_only_own_rewrites() {
        let server = MockServer::start().await;
        let listed = vec![
            rewrite("own", "a.example", "192.168.1.10"),
            rewrite("foreign-ip", "a.example", "10.0.0.1"),
            rewrite("foreign-name", "other.example", "192.168.1.10"),
            rewrite("foreign-cname", "a.example", "elsewhere.example"),
        ];
        mount_list(&server, listed).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = rewriting(&["a.example"]);
        let error = dns(&server).apply(&client, true, &[gate()]).await.unwrap_err();
        // Foreign rewrites are left alone, but the domain stays redirected.
        assert_eq!(writes(&server).await, [format!("DELETE {REWRITES}/own")]);
        let error = format!("{error:#}");
        assert!(
            error.contains("a.example: rewrite to 10.0.0.1 is not ours, domain stays redirected"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn open_without_foreign_rewrites_succeeds() {
        let server = MockServer::start().await;
        let listed = vec![
            rewrite("own", "a.example", "192.168.1.10"),
            rewrite("other-name", "other.example", "10.0.0.1"),
        ];
        mount_list(&server, listed).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = rewriting(&["a.example"]);
        dns(&server).apply(&client, true, &[gate()]).await.unwrap();
    }

    fn ledger_in(dir: &tempfile::TempDir) -> Arc<Ledger> {
        Arc::new(Ledger::open(&dir.path().join("paygate.db")).unwrap())
    }

    /// Rewrites held by a stateful fake of the NextDNS API.
    struct Rewrites(std::sync::Mutex<Vec<Value>>);

    impl wiremock::Respond for Rewrites {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let mut list = self.0.lock().unwrap();
            match request.method.as_str() {
                "GET" => ResponseTemplate::new(200).set_body_json(json!({"data": *list})),
                "POST" => {
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    let id = format!("id{}", list.len() + 1);
                    list.push(rewrite(&id, body["name"].as_str().unwrap(), body["content"].as_str().unwrap()));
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

    async fn mount_stateful(server: &MockServer, initial: Vec<Value>) {
        Mock::given(path_regex("^/profiles/abc123/rewrites"))
            .respond_with(Rewrites(std::sync::Mutex::new(initial)))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn gate_ip_change_moves_own_rewrites() {
        let server = MockServer::start().await;
        let dir = tempfile::TempDir::new().unwrap();
        let ledger = ledger_in(&dir);
        mount_stateful(&server, vec![]).await;
        let old = dns(&server).with_ledger(ledger.clone());
        let cfg_old = config(vec![rewriting(&["a.example"])]);
        old.ensure_closed_on_start(&cfg_old, &[]).await.unwrap();
        assert_eq!(ledger.rewrites().unwrap().len(), 1);

        // The gate moves: a new process finds the old rewrite by id, not by its content.
        let mut cfg_new = config(vec![rewriting(&["a.example"])]);
        cfg_new.nextdns.gate_ips = vec!["192.168.1.99".parse().unwrap()];
        dns(&server).with_ledger(ledger.clone()).ensure_closed_on_start(&cfg_new, &[]).await.unwrap();
        let rows = ledger.rewrites().unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].content, "192.168.1.99");
        let requests = server.received_requests().await.unwrap();
        let writes: Vec<String> = requests
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect();
        assert_eq!(writes, [format!("POST {REWRITES}"), format!("DELETE {REWRITES}/id1"), format!("POST {REWRITES}")]);
        // Opening later removes the new one although it points to a changed address.
        let mut open_cfg = cfg_new.clone();
        open_cfg.nextdns.gate_ips = vec!["192.168.1.5".parse().unwrap()];
        dns(&server)
            .with_ledger(ledger.clone())
            .apply(&open_cfg.clients[0], true, &open_cfg.nextdns.gate_ips)
            .await
            .unwrap();
        assert!(ledger.rewrites().unwrap().is_empty());
    }

    #[tokio::test]
    async fn removed_domain_rewrite_is_deleted_on_start() {
        let server = MockServer::start().await;
        let dir = tempfile::TempDir::new().unwrap();
        let ledger = ledger_in(&dir);
        ledger.record_rewrite("slug-aaaaaaaa", "gone.example", "r-gone", "192.168.1.10").unwrap();
        ledger.record_rewrite("slug-zzzzzzzz", "x.example", "r-client", "192.168.1.10").unwrap();
        mount_stateful(
            &server,
            vec![
                rewrite("r-gone", "gone.example", "192.168.1.10"),
                rewrite("r-client", "x.example", "192.168.1.10"),
                rewrite("r-foreign", "other.example", "192.168.1.10"),
            ],
        )
        .await;
        let cfg = config(vec![rewriting(&["a.example"])]);
        dns(&server).with_ledger(ledger.clone()).ensure_closed_on_start(&cfg, &[]).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        let mut deleted: Vec<String> = requests
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| r.url.path().to_string())
            .collect();
        deleted.sort();
        assert_eq!(deleted, [format!("{REWRITES}/r-client"), format!("{REWRITES}/r-gone")]);
        assert!(ledger.rewrites().unwrap().iter().all(|r| r.domain == "a.example"));
    }

    #[tokio::test]
    async fn denylist_pause_open_sends_active_false() {
        for (open, active) in [(true, false), (false, true)] {
            let server = MockServer::start().await;
            Mock::given(method("PATCH"))
                .and(path("/profiles/abc123/denylist/a.example"))
                .and(body_json(json!({"active": active})))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            let client = pausing(&["a.example"]);
            dns(&server).apply(&client, open, &[gate()]).await.unwrap();
        }
    }

    #[tokio::test]
    async fn denylist_close_creates_missing_entry() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/a.example"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"errors": [{"code": "notFound"}]})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/profiles/abc123/denylist"))
            .and(body_json(json!({"id": "a.example", "active": true})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        dns(&server).apply(&pausing(&["a.example"]), false, &[gate()]).await.unwrap();

        // A failing create is a failure, and an errors body is one even on 200.
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"errors": [{"code": "invalid"}]})))
            .mount(&server)
            .await;
        let error = dns(&server).apply(&pausing(&["a.example"]), false, &[gate()]).await.unwrap_err();
        assert!(format!("{error:#}").contains("a.example"), "{error:#}");
    }

    #[tokio::test]
    async fn denylist_open_missing_entry_is_ok() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"errors": [{"code": "notFound"}]})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(500)).expect(0).mount(&server).await;
        dns(&server).apply(&pausing(&["a.example"]), true, &[gate()]).await.unwrap();
        // A 404 without the notFound code is something else (wrong profile, wrong path).
        for body in [None, Some(json!({"errors": [{"code": "invalid"}]}))] {
            let server = MockServer::start().await;
            let response = match body {
                Some(body) => ResponseTemplate::new(404).set_body_json(body),
                None => ResponseTemplate::new(404),
            };
            Mock::given(method("PATCH")).respond_with(response).expect(1).mount(&server).await;
            Mock::given(method("POST")).respond_with(ResponseTemplate::new(204)).expect(0).mount(&server).await;
            let error = dns(&server).apply(&pausing(&["a.example"]), true, &[gate()]).await.unwrap_err();
            assert!(format!("{error:#}").contains("404"), "{error:#}");
        }
        // Other failures still count.
        let server = MockServer::start().await;
        Mock::given(method("PATCH")).respond_with(ResponseTemplate::new(500)).mount(&server).await;
        assert!(dns(&server).apply(&pausing(&["a.example"]), true, &[gate()]).await.is_err());
    }

    #[tokio::test]
    async fn error_lists_failed_domains() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/bad.example"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/good.example"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = pausing(&["bad.example", "good.example"]);
        let error = dns(&server).apply(&client, true, &[gate()]).await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("bad.example") && text.contains("500"), "{text}");
        assert!(!text.contains("good.example"), "{text}");

        // A 404 that is not "entry missing" (wrong profile or path) is a failure too, and
        // the other domain is still handled.
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/bad.example"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/good.example"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = pausing(&["bad.example", "good.example"]);
        let error = dns(&server).apply(&client, true, &[gate()]).await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("bad.example") && text.contains("404"), "{text}");
        assert!(!text.contains("good.example"), "{text}");
    }

    #[tokio::test]
    async fn errors_in_a_200_body_are_failures() {
        let server = MockServer::start().await;
        mount_list(&server, vec![]).await;
        Mock::given(method("POST"))
            .and(body_json(json!({"name": "bad.example", "content": "192.168.1.10"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"errors": [{"code": "conflict"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_json(json!({"name": "good.example", "content": "192.168.1.10"})))
            .respond_with(created())
            .expect(1)
            .mount(&server)
            .await;
        let client = rewriting(&["bad.example", "good.example"]);
        let error = dns(&server).apply(&client, false, &[gate()]).await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("bad.example") && text.contains("conflict"), "{text}");
        assert!(!text.contains("good.example"), "{text}");
    }

    #[tokio::test]
    async fn unusable_rewrite_list_fails_without_writing() {
        let bad = [
            ResponseTemplate::new(500),
            ResponseTemplate::new(200).set_body_string("<html>portal</html>"),
            ResponseTemplate::new(200).set_body_json(json!({})),
            ResponseTemplate::new(200),
        ];
        for response in bad {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(response)
                .mount(&server)
                .await;
            let client = rewriting(&["a.example"]);
            let error = dns(&server).apply(&client, false, &[gate()]).await.unwrap_err();
            assert!(format!("{error:#}").contains("a.example"));
            assert!(writes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn sends_api_key_header() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(REWRITES))
            .and(header("X-Api-Key", KEY))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("X-Api-Key", KEY))
            .respond_with(created())
            .expect(1)
            .mount(&server)
            .await;
        let client = rewriting(&["a.example"]);
        dns(&server).apply(&client, false, &[gate()]).await.unwrap();
    }

    #[tokio::test]
    async fn errors_never_contain_api_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(403).set_body_json(json!({"errors": [{"code": KEY}]})),
            )
            .mount(&server)
            .await;
        // A server echoing the key, and one that is not there at all.
        for dns in [dns(&server), dns_at("http://127.0.0.1:1", false)] {
            let client = rewriting(&["a.example"]);
            let applied = dns.apply(&client, false, &[gate()]).await.unwrap_err();
            let listed = dns.profiles().await.unwrap_err();
            for error in [applied, listed] {
                let text = format!("{error} / {error:#} / {error:?}");
                assert!(!text.contains(KEY), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let elsewhere = MockServer::start().await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("Location", elsewhere.uri().as_str()),
            )
            .mount(&server)
            .await;
        assert!(dns(&server).profiles().await.is_err());
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn dry_run_sends_nothing() {
        let server = MockServer::start().await;
        let dns = dns_at(&server.uri(), true);
        for client in [rewriting(&["a.example"]), pausing(&["a.example"])] {
            for open in [true, false] {
                dns.apply(&client, open, &[gate()]).await.unwrap();
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    fn config(clients: Vec<Client>) -> Config {
        Config {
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
                gate_ips: vec![gate()],
            },
            clients,
        }
    }

    #[tokio::test]
    async fn ensure_closed_on_start_closes_all_but_open_clients() {
        let server = MockServer::start().await;
        for domain in ["a.example", "c.example"] {
            Mock::given(method("PATCH"))
                .and(path(format!("/profiles/abc123/denylist/{domain}")))
                .and(body_json(json!({"active": true})))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
        }
        let cfg = config(vec![
            client("slug-aaaaaaaa", Mode::DenylistPause, &["a.example"]),
            client("slug-bbbbbbbb", Mode::DenylistPause, &["b.example"]),
            client("slug-cccccccc", Mode::DenylistPause, &["c.example"]),
        ]);
        let open = ["slug-bbbbbbbb".to_string()];
        dns(&server).ensure_closed_on_start(&cfg, &open).await.unwrap();
        assert_eq!(writes(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn ensure_closed_on_start_tries_every_client_and_fails() {
        let server = MockServer::start().await;
        let cfg = config(vec![
            client("slug-aaaaaaaa", Mode::DenylistPause, &["a.example"]),
            client("slug-bbbbbbbb", Mode::DenylistPause, &["b.example"]),
        ]);
        // Nothing is mounted, so every call gets a 404.
        let error = dns(&server).ensure_closed_on_start(&cfg, &[]).await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("a.example") && text.contains("b.example"), "{text}");
    }

    #[tokio::test]
    async fn profiles_lists_id_name_role() {
        let server = MockServer::start().await;
        let body = json!({"data": [{"id": "abc123", "name": "Home", "role": "editor"}]});
        Mock::given(method("GET"))
            .and(path("/profiles"))
            .and(header("X-Api-Key", KEY))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let profiles = dns(&server).profiles().await.unwrap();
        let home = Profile { id: "abc123".into(), name: "Home".into(), role: "editor".into() };
        assert_eq!(profiles, [home]);
    }

    #[test]
    fn scope_warnings_for_wide_or_weak_keys() {
        let p = |id: &str, role: &str| Profile { id: id.into(), name: "n".into(), role: role.into() };
        assert!(scope_warnings(&[p("abc123", "editor")], "abc123").is_empty());
        assert!(scope_warnings(&[p("abc123", "owner")], "abc123").is_empty());
        let wide = scope_warnings(&[p("abc123", "owner"), p("zzz999", "owner")], "abc123");
        assert!(wide.len() == 1 && wide[0].contains("zzz999"), "{wide:?}");
        let weak = scope_warnings(&[p("abc123", "viewer")], "abc123");
        assert!(weak.len() == 1 && weak[0].contains("viewer"), "{weak:?}");
        assert!(!scope_warnings(&[], "abc123").is_empty());
    }
    async fn mount_profile(server: &MockServer, data: Value) {
        Mock::given(method("GET"))
            .and(path("/profiles/abc123"))
            .and(header("X-Api-Key", KEY))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": data})))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn check_warns_gate_domain_in_denylist() {
        let server = MockServer::start().await;
        mount_profile(
            &server,
            json!({"denylist": [
                {"id": "example.com", "active": true},
                {"id": "sub.b.example", "active": true},
                {"id": "unrelated.example", "active": true}
            ], "settings": {"blockPage": {"enabled": false}}}),
        )
        .await;
        let cfg = config(vec![
            rewriting(&["www.example.com", "b.example"]),
            pausing(&["unrelated.example"]),
        ]);
        let warnings = dns(&server).profile_warnings(&cfg).await.unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("www.example.com") && w.contains("example.com")));
        assert!(warnings.iter().any(|w| w.contains("b.example")));
        assert!(warnings.iter().all(|w| !w.contains("unrelated.example") && !w.contains(KEY)));
    }

    #[tokio::test]
    async fn check_warns_block_page_enabled() {
        let server = MockServer::start().await;
        mount_profile(&server, json!({"denylist": [], "settings": {"blockPage": {"enabled": true}}})).await;
        let cfg = config(vec![rewriting(&["a.example"])]);
        let warnings = dns(&server).profile_warnings(&cfg).await.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("block page") && warnings[0].contains("Root CA"));
        assert!(!warnings[0].contains(KEY));
    }

    #[tokio::test]
    async fn check_clean_profile_has_no_warnings() {
        let server = MockServer::start().await;
        mount_profile(
            &server,
            json!({"denylist": [{"id": "other.example"}], "settings": {"blockPage": {"enabled": false}}}),
        )
        .await;
        let cfg = config(vec![rewriting(&["a.example"])]);
        assert!(dns(&server).profile_warnings(&cfg).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn check_api_error_is_error_not_silence() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/profiles/abc123"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let cfg = config(vec![rewriting(&["a.example"])]);
        let error = dns(&server).profile_warnings(&cfg).await.unwrap_err();
        assert!(!format!("{error:#}").contains(KEY));
    }

    #[tokio::test]
    async fn close_deactivates_allowlist_entries_that_bypass_the_gate() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/a.example"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/profiles/abc123/allowlist"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "a.example", "active": true},
                {"id": "www.a.example", "active": true},
                {"id": "parent.example", "active": false},
                {"id": "other.example", "active": true}
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path_regex("^/profiles/abc123/allowlist/"))
            .and(body_json(json!({"active": false})))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        dns(&server)
            .apply(&pausing(&["a.example"]), false, &[gate()])
            .await
            .unwrap();
        let mut sent = writes(&server).await;
        sent.sort();
        assert_eq!(
            sent,
            [
                "PATCH /profiles/abc123/allowlist/a.example",
                "PATCH /profiles/abc123/allowlist/www.a.example",
                "PATCH /profiles/abc123/denylist/a.example",
            ]
        );
    }

    #[tokio::test]
    async fn open_leaves_the_allowlist_alone() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/a.example"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        dns(&server)
            .apply(&pausing(&["a.example"]), true, &[gate()])
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| !r.url.path().contains("allowlist")));
    }

    #[tokio::test]
    async fn allowlist_failure_does_not_fail_the_close() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/a.example"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        // GET allowlist is not mounted: 404.
        dns(&server)
            .apply(&pausing(&["a.example"]), false, &[gate()])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ensure_denylist_deactivates_overriding_allowlist() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/profiles/abc123/denylist"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "a.example", "active": true},
                {"id": "b.example", "active": true}
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/profiles/abc123/denylist/b.example"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/profiles/abc123/allowlist"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "a.example", "active": true},
                {"id": "b.example", "active": true}
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path_regex("^/profiles/abc123/allowlist/"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        // a.example stays blocked, b.example is in an open window.
        let wanted = [
            ("a.example".to_string(), true),
            ("b.example".to_string(), false),
        ];
        dns(&server).ensure_denylist(&wanted).await.unwrap();
        let mut sent = writes(&server).await;
        sent.sort();
        assert_eq!(
            sent,
            [
                "PATCH /profiles/abc123/allowlist/a.example",
                "PATCH /profiles/abc123/denylist/b.example",
            ]
        );
    }

    #[tokio::test]
    async fn check_warns_active_allowlist_entry() {
        let server = MockServer::start().await;
        mount_profile(
            &server,
            json!({"denylist": [], "allowlist": [
                {"id": "sazka.example", "active": true},
                {"id": "tipsport.example", "active": false},
                {"id": "unrelated.example", "active": true}
            ], "settings": {"blockPage": {"enabled": false}}}),
        )
        .await;
        let cfg = config(vec![pausing(&["www.sazka.example", "tipsport.example"])]);
        let warnings = dns(&server).profile_warnings(&cfg).await.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("www.sazka.example") && warnings[0].contains("allowlist"));
    }

    #[tokio::test]
    async fn rate_limit_is_retried_after_a_wait() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(204))
            .with_priority(2)
            .mount(&server)
            .await;
        let dns = dns(&server).with_retry_delay(Duration::from_millis(5));
        dns.apply(&pausing(&["a.example"]), true, &[gate()])
            .await
            .unwrap();
        let patches = writes(&server).await.len();
        assert_eq!(patches, 3);
    }

    #[tokio::test]
    async fn rate_limit_gives_up_after_the_retries() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .mount(&server)
            .await;
        let dns = dns(&server).with_retry_delay(Duration::from_millis(5));
        let error = dns
            .apply(&pausing(&["a.example"]), true, &[gate()])
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("429"), "{error:#}");
        assert_eq!(writes(&server).await.len(), 1 + RATE_LIMIT_RETRIES as usize);
    }
}
