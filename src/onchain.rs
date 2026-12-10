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

#[async_trait]
impl ChainSource for Esplora {
    async fn incoming(&self, address: &str) -> Result<Vec<Incoming>> {
        let txs: Vec<Tx> = self
            .http
            .get(format!("{}/address/{}/txs", self.base, address))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("unexpected esplora response")?;
        let mut tip: Option<u64> = None;
        let mut out = Vec::new();
        for tx in txs {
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
