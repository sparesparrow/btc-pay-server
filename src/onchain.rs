//! Incoming on-chain payments per address, read from an Esplora API.
//! The server only knows addresses; it never holds any key material.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use bitcoin::Network;
use serde::Deserialize;

/// One transaction paying to a watched address.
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

pub fn parse_network(s: &str) -> Result<Network> {
    Ok(match s {
        "bitcoin" | "mainnet" => Network::Bitcoin,
        "testnet" => Network::Testnet,
        "testnet4" => Network::Testnet4,
        "signet" => Network::Signet,
        "regtest" => Network::Regtest,
        other => bail!("unknown network {other}"),
    })
}

#[derive(Deserialize)]
struct Tx {
    txid: String,
    vout: Vec<Vout>,
    status: Status,
}
#[derive(Deserialize)]
struct Vout {
    scriptpubkey_address: Option<String>,
    value: u64,
}
#[derive(Deserialize)]
struct Status {
    confirmed: bool,
    block_height: Option<u64>,
}

pub struct Esplora {
    base: String,
    http: reqwest::Client,
}

impl Esplora {
    pub fn new(base_url: &str) -> Esplora {
        Esplora {
            base: base_url.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .expect("http client"),
        }
    }

    async fn tip(&self) -> Result<u64> {
        self.http
            .get(format!("{}/blocks/tip/height", self.base))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?
            .trim()
            .parse()
            .context("tip height is not a number")
    }
}

/// Esplora returns at most this many confirmed txs per page.
const PAGE: usize = 25;
/// Upper bound on confirmed-history pages fetched per address.
const MAX_PAGES: usize = 20;

impl Esplora {
    async fn get_txs(&self, url: String) -> Result<Vec<Tx>> {
        self.http
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("unexpected esplora response")
    }

    /// Mempool txs plus confirmed history, paginated via `/txs/chain/{last_txid}`.
    async fn all_txs(&self, address: &str) -> Result<Vec<Tx>> {
        let mut txs = self
            .get_txs(format!("{}/address/{}/txs", self.base, address))
            .await?;
        let mut confirmed: Vec<&Tx> = txs.iter().filter(|t| t.status.confirmed).collect();
        let mut last = confirmed.last().map(|t| t.txid.clone());
        let mut full = confirmed.len() >= PAGE;
        confirmed.clear();
        let mut pages = 1;
        while full && pages < MAX_PAGES {
            let Some(after) = last.take() else { break };
            let page = self
                .get_txs(format!(
                    "{}/address/{}/txs/chain/{}",
                    self.base, address, after
                ))
                .await?;
            full = page.len() >= PAGE;
            last = page.last().map(|t| t.txid.clone());
            txs.extend(page);
            pages += 1;
        }
        Ok(txs)
    }
}

#[async_trait]
impl ChainSource for Esplora {
    async fn incoming(&self, address: &str) -> Result<Vec<Incoming>> {
        let txs = self.all_txs(address).await?;
        let mut seen = std::collections::HashSet::new();
        let mut tip: Option<u64> = None;
        let mut out = Vec::new();
        for tx in txs {
            if !seen.insert(tx.txid.clone()) {
                continue;
            }
            let sats: u64 = tx
                .vout
                .iter()
                .filter(|v| v.scriptpubkey_address.as_deref() == Some(address))
                .map(|v| v.value)
                .sum();
            if sats == 0 {
                continue;
            }
            let confirmations = match (tx.status.confirmed, tx.status.block_height) {
                (true, Some(h)) => {
                    let t = match tip {
                        Some(t) => t,
                        None => *tip.insert(self.tip().await?),
                    };
                    (t + 1).saturating_sub(h).min(u32::MAX as u64) as u32
                }
                _ => 0,
            };
            out.push(Incoming {
                txid: tx.txid,
                sats,
                confirmations,
            });
        }
        Ok(out)
    }
}

/// BIP21 URI; `sats = None` omits the amount.
pub fn bip21(addr: &str, sats: Option<u64>, label: &str) -> String {
    let label: String = label
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    match sats {
        Some(s) => {
            let btc = format!("{}.{:08}", s / 100_000_000, s % 100_000_000);
            let btc = btc.trim_end_matches('0').trim_end_matches('.');
            format!("bitcoin:{addr}?amount={btc}&label={label}")
        }
        None => format!("bitcoin:{addr}?label={label}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Public BIP84 test vector address.
    const ADDR: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const FIXTURE: &str = include_str!("../tests/fixtures/esplora_txs.json");

    async fn server(tip: &str) -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/address/{ADDR}/txs")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(FIXTURE, "application/json"))
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string(tip))
            .mount(&s)
            .await;
        s
    }

    fn find<'a>(v: &'a [Incoming], suffix: &str) -> Option<&'a Incoming> {
        v.iter().find(|i| i.txid.ends_with(suffix))
    }

    #[test]
    fn bip21_formats_amount() {
        assert_eq!(
            bip21("bc1x", Some(2_100), "15 min"),
            "bitcoin:bc1x?amount=0.000021&label=15%20min"
        );
        assert_eq!(
            bip21("bc1x", Some(100_000_000), "a"),
            "bitcoin:bc1x?amount=1&label=a"
        );
        assert_eq!(bip21("bc1x", None, "a"), "bitcoin:bc1x?label=a");
    }

    #[tokio::test]
    async fn incoming_sums_only_outputs_to_address() {
        let s = server("100").await;
        let v = Esplora::new(&s.uri()).incoming(ADDR).await.unwrap();
        assert_eq!(find(&v, "0001").unwrap().sats, 1000);
        // outgoing tx (no output to the address) is ignored
        assert!(find(&v, "0003").is_none());
        assert_eq!(v.len(), 2);
    }

    #[tokio::test]
    async fn unconfirmed_has_zero_confirmations() {
        let s = server("100").await;
        let v = Esplora::new(&s.uri()).incoming(ADDR).await.unwrap();
        let t = find(&v, "0002").unwrap();
        assert_eq!((t.sats, t.confirmations), (2100, 0));
    }

    #[tokio::test]
    async fn confirmations_from_tip() {
        let s = server("100\n").await;
        let v = Esplora::new(&s.uri()).incoming(ADDR).await.unwrap();
        assert_eq!(find(&v, "0001").unwrap().confirmations, 3);
    }

    fn page_json(prefix: &str, n: usize, height: u64) -> String {
        let txs: Vec<String> = (0..n)
            .map(|i| {
                format!(
                    r#"{{"txid":"{prefix}{i:04}","vout":[{{"scriptpubkey_address":"{ADDR}","value":1000}}],"status":{{"confirmed":true,"block_height":{height}}}}}"#
                )
            })
            .collect();
        format!("[{}]", txs.join(","))
    }

    #[tokio::test]
    async fn paginates_confirmed_txs() {
        let s = MockServer::start().await;
        // first page: 25 confirmed -> must ask for the next page after the last txid
        Mock::given(method("GET"))
            .and(path(format!("/address/{ADDR}/txs")))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(page_json("a", 25, 90), "application/json"),
            )
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/address/{ADDR}/txs/chain/a0024")))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(page_json("b", 3, 80), "application/json"),
            )
            .expect(1)
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string("100"))
            .mount(&s)
            .await;
        let v = Esplora::new(&s.uri()).incoming(ADDR).await.unwrap();
        assert_eq!(v.len(), 28);
        assert_eq!(find(&v, "b0002").unwrap().confirmations, 21);
    }

    #[tokio::test]
    async fn short_first_page_does_not_paginate() {
        let s = server("100").await;
        // server() mounts no /txs/chain route; an extra request would 404 -> Err
        assert!(Esplora::new(&s.uri()).incoming(ADDR).await.is_ok());
    }

    #[tokio::test]
    async fn confirmed_without_height_counts_as_unconfirmed() {
        let body = format!(
            r#"[{{"txid":"cc01","vout":[{{"scriptpubkey_address":"{ADDR}","value":5000}}],"status":{{"confirmed":true}}}}]"#
        );
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/address/{ADDR}/txs")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&s)
            .await;
        // no tip route mounted: the tip must not be needed here
        let v = Esplora::new(&s.uri()).incoming(ADDR).await.unwrap();
        assert_eq!((v[0].sats, v[0].confirmations), (5000, 0));
    }

    #[tokio::test]
    async fn block_above_tip_gives_zero_confirmations() {
        // a lagging tip (load-balanced backend) must never overstate confirmations
        let s = server("97").await;
        let v = Esplora::new(&s.uri()).incoming(ADDR).await.unwrap();
        assert_eq!(find(&v, "0001").unwrap().confirmations, 0);
    }

    #[tokio::test]
    async fn tip_error_is_err() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/address/{ADDR}/txs")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(FIXTURE, "application/json"))
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&s)
            .await;
        assert!(Esplora::new(&s.uri()).incoming(ADDR).await.is_err());
    }

    #[tokio::test]
    async fn garbage_or_error_response_is_err() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>nope</html>"))
            .mount(&s)
            .await;
        assert!(Esplora::new(&s.uri()).incoming(ADDR).await.is_err());
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&s)
            .await;
        assert!(Esplora::new(&s.uri()).incoming(ADDR).await.is_err());
    }
}
