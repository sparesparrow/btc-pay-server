//! Watch-only on-chain helpers: network names, BIP21 payment URIs and the
//! incoming payments of an address. The server only ever sees public addresses.

use anyhow::{bail, Context, Result};
use bitcoin::Network;
use log::warn;
use serde::Deserialize;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// Esplora returns at most this many confirmed transactions per page of
/// `/address/:addr/txs`; the further pages are not fetched.
const ESPLORA_PAGE: usize = 25;

/// A full page of confirmed transactions without a single payment: newer
/// traffic may have pushed payments off the page.
fn page_may_hide_payments(confirmed: usize, payments: usize) -> bool {
    confirmed >= ESPLORA_PAGE && payments == 0
}

/// One transaction paying a watched address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    pub txid: String,
    /// Sum of the outputs paying the address.
    pub sats: u64,
    /// 0 while the transaction is only in the mempool.
    pub confirmations: u32,
    /// "txid:vout" of every spent output, so that a replacement can be recognized.
    pub spends: Vec<String>,
}

pub type IncomingFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<Incoming>>> + Send + 'a>>;

/// Where payments are looked up. Boxed future so that it works as `dyn ChainSource`.
pub trait ChainSource: Send + Sync {
    fn incoming<'a>(&'a self, address: &'a str) -> IncomingFuture<'a>;
}

/// `ChainSource` backed by an Esplora HTTP API such as mempool.space.
pub struct Esplora {
    base_url: String,
    http: reqwest::Client,
}

impl Esplora {
    pub fn new(base_url: &str) -> Esplora {
        Esplora {
            base_url: base_url.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .build()
                .expect("TLS backend of the HTTP client"),
        }
    }

    async fn get(&self, path: &str) -> Result<String> {
        let response = self
            .http
            .get(format!("{}{path}", self.base_url))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            // The configured URL may carry credentials of a private node.
            .map_err(|e| e.without_url())
            .context("Esplora request failed")?;
        response
            .text()
            .await
            .map_err(|e| e.without_url())
            .context("Esplora response failed")
    }

    async fn fetch_incoming(&self, address: &str) -> Result<Vec<Incoming>> {
        let body = self.get(&format!("/address/{address}/txs")).await?;
        let txs: Vec<Tx> =
            serde_json::from_str(&body).context("unexpected Esplora transaction list")?;

        let mut tip = None;
        let mut incoming = Vec::new();
        let page_confirmed = txs.iter().filter(|tx| tx.status.confirmed).count();
        for tx in txs {
            let sats = tx
                .vout
                .iter()
                .filter(|out| out.scriptpubkey_address.as_deref() == Some(address))
                .try_fold(0u64, |sum, out| sum.checked_add(out.value))
                .context("output values overflow")?;
            if sats == 0 {
                continue;
            }
            // The owner of the address spending from it is moving money, not paying.
            if tx.vin.iter().any(|input| {
                input
                    .prevout
                    .as_ref()
                    .and_then(|p| p.scriptpubkey_address.as_deref())
                    == Some(address)
            }) {
                continue;
            }
            let confirmations = match (tx.status.confirmed, tx.status.block_height) {
                (false, _) => 0,
                (true, None) => bail!("Esplora: confirmed transaction without block height"),
                (true, Some(height)) => {
                    // Asked after the transaction list, so that it is not behind it.
                    let tip = match tip {
                        Some(tip) => tip,
                        None => *tip.insert(self.tip_height().await?),
                    };
                    tip.saturating_sub(height).saturating_add(1)
                }
            };
            let spends = tx
                .vin
                .iter()
                // Every coinbase input names the same null outpoint.
                .filter(|input| !input.is_coinbase)
                .map(|input| format!("{}:{}", input.txid, input.vout))
                .collect();
            incoming.push(Incoming {
                txid: tx.txid,
                sats,
                confirmations,
                spends,
            });
        }
        let confirmed = page_confirmed;
        if page_may_hide_payments(confirmed, incoming.len()) {
            warn!("{address}: {confirmed} confirmed transactions and no payment on the first Esplora page; later payments may be missed");
        }
        Ok(incoming)
    }

    async fn tip_height(&self) -> Result<u32> {
        let body = self.get("/blocks/tip/height").await?;
        body.trim().parse().context("unexpected Esplora tip height")
    }
}

impl ChainSource for Esplora {
    fn incoming<'a>(&'a self, address: &'a str) -> IncomingFuture<'a> {
        Box::pin(self.fetch_incoming(address))
    }
}

#[derive(Deserialize)]
struct Tx {
    txid: String,
    vin: Vec<Vin>,
    vout: Vec<Vout>,
    status: TxStatus,
}

#[derive(Deserialize)]
struct Vin {
    txid: String,
    vout: u32,
    #[serde(default)]
    is_coinbase: bool,
    /// Null for coinbase inputs.
    #[serde(default)]
    prevout: Option<Prevout>,
}

#[derive(Deserialize)]
struct Prevout {
    #[serde(default)]
    scriptpubkey_address: Option<String>,
}

#[derive(Deserialize)]
struct Vout {
    /// Absent for outputs without an address form, such as OP_RETURN.
    #[serde(default)]
    scriptpubkey_address: Option<String>,
    value: u64,
}

#[derive(Deserialize)]
struct TxStatus {
    confirmed: bool,
    #[serde(default)]
    block_height: Option<u32>,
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

/// `bitcoin:` URI; `amount` is in BTC and omitted when `sats` is `None`.
pub fn bip21(addr: &str, sats: Option<u64>, label: &str) -> String {
    let mut params = Vec::new();
    if let Some(sats) = sats {
        let btc = format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000);
        let btc = btc.trim_end_matches('0').trim_end_matches('.');
        params.push(format!("amount={btc}"));
    }
    if !label.is_empty() {
        params.push(format!("label={}", percent_encode(label)));
    }
    if params.is_empty() {
        format!("bitcoin:{addr}")
    } else {
        format!("bitcoin:{addr}?{}", params.join("&"))
    }
}

/// RFC 3986: everything but unreserved characters, byte by byte of the UTF-8.
fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_network_names() {
        assert_eq!(parse_network("bitcoin").unwrap(), Network::Bitcoin);
        assert_eq!(parse_network("mainnet").unwrap(), Network::Bitcoin);
        assert_eq!(parse_network("signet").unwrap(), Network::Signet);
        assert!(parse_network("litecoin").is_err());
    }

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ADDR: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const FIXTURE: &str = include_str!("../tests/fixtures/esplora_txs.json");

    async fn mock_esplora(txs: ResponseTemplate, tip: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/address/{ADDR}/txs")))
            .respond_with(txs)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(tip)
            .mount(&server)
            .await;
        server
    }

    fn ok(body: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_string(body)
    }

    async fn fixture_incoming() -> Vec<Incoming> {
        let server = mock_esplora(ok(FIXTURE), ok("100")).await;
        let esplora = Esplora::new(&format!("{}/", server.uri()));
        esplora.incoming(ADDR).await.unwrap()
    }

    fn by_txid(list: &[Incoming], c: char) -> &Incoming {
        let txid = c.to_string().repeat(64);
        list.iter().find(|i| i.txid == txid).unwrap()
    }

    #[tokio::test]
    async fn incoming_sums_only_outputs_to_address() {
        let list = fixture_incoming().await;
        assert_eq!(by_txid(&list, 'a').sats, 1000);
        // The outgoing transaction pays nothing to the address.
        assert_eq!(list.len(), 3);
        assert!(list.iter().all(|i| i.txid != "c".repeat(64)));
    }

    #[test]
    fn full_page_without_payments_is_suspicious() {
        assert!(page_may_hide_payments(ESPLORA_PAGE, 0));
        assert!(!page_may_hide_payments(ESPLORA_PAGE, 1));
        assert!(!page_may_hide_payments(ESPLORA_PAGE - 1, 0));
    }

    #[tokio::test]
    async fn self_change_is_not_a_payment() {
        // Spends from the watched address and returns change to it.
        let list = fixture_incoming().await;
        assert!(list.iter().all(|i| i.txid != "e".repeat(64)));
        assert_eq!(list.len(), 3);
    }

    #[tokio::test]
    async fn incoming_lists_spent_outpoints() {
        let list = fixture_incoming().await;
        assert_eq!(
            by_txid(&list, 'a').spends,
            [format!("{}:0", "1".repeat(64)), format!("{}:3", "2".repeat(64))]
        );
        // Every coinbase input names the same null outpoint, it is not a spend.
        assert!(by_txid(&list, 'd').spends.is_empty());
    }

    #[tokio::test]
    async fn unconfirmed_has_zero_confirmations() {
        let list = fixture_incoming().await;
        assert_eq!(by_txid(&list, 'a').confirmations, 0);
    }

    #[tokio::test]
    async fn confirmations_from_tip() {
        let list = fixture_incoming().await;
        assert_eq!(by_txid(&list, 'b').confirmations, 3);
        assert_eq!(by_txid(&list, 'd').confirmations, 1);
    }

    #[tokio::test]
    async fn bad_esplora_responses_are_errors() {
        let broken = [
            (ResponseTemplate::new(500), ok("100")),
            (ok("<html>down</html>"), ok("100")),
            (ok("{\"error\":1}"), ok("100")),
            (ok(FIXTURE), ResponseTemplate::new(503)),
            (ok(FIXTURE), ok("not a number")),
        ];
        for (txs, tip) in broken {
            let server = mock_esplora(txs, tip).await;
            assert!(Esplora::new(&server.uri()).incoming(ADDR).await.is_err());
        }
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
    }

    #[test]
    fn bip21_without_amount_encodes_utf8_label() {
        assert_eq!(bip21("bc1x", None, "Čaj"), "bitcoin:bc1x?label=%C4%8Caj");
        assert_eq!(bip21("bc1x", None, ""), "bitcoin:bc1x");
    }
}
