#![allow(dead_code)] // consumed by the watcher (plan task 5)
use anyhow::{Context, Result};
use async_trait::async_trait;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    pub txid: String,
    pub sats: u64,
    pub confirmations: u32,
}

#[async_trait]
pub trait ChainSource: Send + Sync {
    async fn incoming(&self, address: &str) -> Result<Vec<Incoming>>;
}

pub struct Esplora {
    base: String,
    http: reqwest::Client,
}

#[derive(serde::Deserialize)]
struct Tx {
    txid: String,
    #[serde(default)]
    vout: Vec<Vout>,
    status: Status,
}
#[derive(serde::Deserialize)]
struct Vout {
    #[serde(default)]
    scriptpubkey_address: Option<String>,
    value: u64,
}
#[derive(serde::Deserialize)]
struct Status {
    confirmed: bool,
    #[serde(default)]
    block_height: Option<u32>,
}

impl Esplora {
    pub fn new(base_url: &str) -> Esplora {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("http client");
        Esplora { base: base_url.trim_end_matches('/').to_string(), http }
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response> {
        let url = format!("{}{}", self.base, path);
        self.http.get(&url).send().await.with_context(|| format!("GET {url}"))?
            .error_for_status().with_context(|| format!("GET {url}"))
    }
}

#[async_trait]
impl ChainSource for Esplora {
    async fn incoming(&self, address: &str) -> Result<Vec<Incoming>> {
        let txs: Vec<Tx> = self.get(&format!("/address/{address}/txs")).await?
            .json().await.context("unexpected Esplora transaction list")?;
        let mut tip: Option<u32> = None;
        let mut out = Vec::new();
        for tx in txs {
            let sats: u64 = tx.vout.iter()
                .filter(|v| v.scriptpubkey_address.as_deref() == Some(address))
                .map(|v| v.value).sum();
            if sats == 0 {
                continue; // outgoing / unrelated
            }
            let confirmations = match (tx.status.confirmed, tx.status.block_height) {
                (true, Some(h)) => {
                    if tip.is_none() {
                        let t = self.get("/blocks/tip/height").await?.text().await?;
                        tip = Some(t.trim().parse().context("unexpected tip height")?);
                    }
                    tip.unwrap().saturating_sub(h).saturating_add(1)
                }
                _ => 0,
            };
            out.push(Incoming { txid: tx.txid, sats, confirmations });
        }
        Ok(out)
    }
}

/// `bitcoin:<addr>?amount=<BTC>&label=<label>`; amount is omitted when `None`.
pub fn bip21(addr: &str, sats: Option<u64>, label: &str) -> String {
    let mut q = Vec::new();
    if let Some(s) = sats {
        let amount = format!("{}.{:08}", s / 100_000_000, s % 100_000_000);
        q.push(format!("amount={}", amount.trim_end_matches('0').trim_end_matches('.')));
    }
    if !label.is_empty() {
        q.push(format!("label={}", pct_encode(label)));
    }
    if q.is_empty() { format!("bitcoin:{addr}") } else { format!("bitcoin:{addr}?{}", q.join("&")) }
}

fn pct_encode(s: &str) -> String {
    s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ADDR: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const FIXTURE: &str = include_str!("../tests/fixtures/esplora_txs.json");

    async fn server(txs: &str, tip: u32) -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path(format!("/address/{ADDR}/txs")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(txs.to_string(), "application/json"))
            .mount(&s).await;
        Mock::given(method("GET")).and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string(tip.to_string()))
            .mount(&s).await;
        s
    }
    async fn incoming(s: &MockServer) -> Vec<Incoming> {
        Esplora::new(&s.uri()).incoming(ADDR).await.unwrap()
    }

    #[test]
    fn bip21_formats_amount() {
        assert_eq!(bip21(ADDR, Some(2100), "Test"), format!("bitcoin:{ADDR}?amount=0.000021&label=Test"));
        assert_eq!(bip21(ADDR, Some(100_000_000), "x"), format!("bitcoin:{ADDR}?amount=1&label=x"));
        assert_eq!(bip21(ADDR, None, "Moje okno"), format!("bitcoin:{ADDR}?label=Moje%20okno"));
    }
    #[tokio::test]
    async fn incoming_sums_only_outputs_to_address() {
        let s = server(FIXTURE, 100).await;
        let tx = incoming(&s).await.into_iter().find(|i| i.txid == "aa01").unwrap();
        assert_eq!(tx.sats, 1000);
    }
    #[tokio::test]
    async fn outgoing_tx_with_zero_sum_is_ignored() {
        let s = server(FIXTURE, 100).await;
        let all = incoming(&s).await;
        assert!(all.iter().all(|i| i.txid != "cc03_outgoing"));
        assert_eq!(all.len(), 2);
    }
    #[tokio::test]
    async fn unconfirmed_has_zero_confirmations() {
        let s = server(FIXTURE, 100).await;
        let tx = incoming(&s).await.into_iter().find(|i| i.txid == "bb02").unwrap();
        assert_eq!((tx.sats, tx.confirmations), (500, 0));
    }
    #[tokio::test]
    async fn confirmations_from_tip() {
        let s = server(FIXTURE, 100).await;
        let tx = incoming(&s).await.into_iter().find(|i| i.txid == "aa01").unwrap();
        assert_eq!(tx.confirmations, 3);
    }
    #[tokio::test]
    async fn http_error_or_garbage_is_an_error_not_a_panic() {
        let s = MockServer::start().await; // every request -> 404
        assert!(Esplora::new(&s.uri()).incoming(ADDR).await.is_err());
        let s = server("not json", 100).await;
        assert!(Esplora::new(&s.uri()).incoming(ADDR).await.is_err());
    }
}
