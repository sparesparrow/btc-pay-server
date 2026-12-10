//! Watch-only on-chain helpers: network names and BIP21 payment URIs.
//! The server only ever sees public addresses.

use anyhow::{bail, Result};
use bitcoin::Network;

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

    #[test]
    fn bip21_amount() {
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
