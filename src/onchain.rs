//! Watch-only on-chain receiving: addresses are derived from an account xpub,
//! the server never holds a private key. Payments are detected through an Esplora API.

use anyhow::{anyhow, bail, Context, Result};
use bitcoin::base58;
use bitcoin::bip32::{ChildNumber, Xpub};
use bitcoin::secp256k1::{Secp256k1, VerifyOnly};
use bitcoin::{Address, CompressedPublicKey, Network};
use serde::Deserialize;
use std::str::FromStr;

pub struct Onchain {
    xpub: Xpub,
    network: Network,
    secp: Secp256k1<VerifyOnly>,
    esplora_url: String,
    min_confirmations: u32,
    http: reqwest::Client,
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

/// Accepts xpub/tpub as well as SLIP-132 zpub/vpub (BIP84) by rewriting the version bytes.
pub fn parse_xpub(s: &str) -> Result<Xpub> {
    let s = s.trim();
    let mut data = base58::decode_check(s).map_err(|e| anyhow!("xpub is not valid base58check: {e}"))?;
    if data.len() != 78 {
        bail!("xpub has wrong length");
    }
    const XPUB: [u8; 4] = [0x04, 0x88, 0xb2, 0x1e];
    const TPUB: [u8; 4] = [0x04, 0x35, 0x87, 0xcf];
    let version: [u8; 4] = data[0..4].try_into().unwrap();
    let mapped = match version {
        XPUB | [0x04, 0xb2, 0x47, 0x46] /* zpub */ | [0x04, 0x9d, 0x7c, 0xb2] /* ypub */ => XPUB,
        TPUB | [0x04, 0x5f, 0x1c, 0xf6] /* vpub */ | [0x04, 0x4a, 0x52, 0x62] /* upub */ => TPUB,
        [0x04, 0x88, 0xad, 0xe4] | [0x04, 0xb2, 0x43, 0x0c] | [0x04, 0x35, 0x83, 0x94] | [0x04, 0x5f, 0x18, 0xbc] => {
            bail!("that is a PRIVATE extended key - never put it on the server; export the public key (xpub/zpub)")
        }
        _ => bail!("unsupported extended key version"),
    };
    data[0..4].copy_from_slice(&mapped);
    Xpub::from_str(&base58::encode_check(&data)).context("invalid xpub")
}

#[derive(Deserialize)]
struct Stats {
    funded_txo_sum: u64,
}
#[derive(Deserialize)]
struct AddressInfo {
    chain_stats: Stats,
    mempool_stats: Stats,
}

#[derive(Deserialize)]
struct Utxo {
    value: u64,
    status: UtxoStatus,
}
#[derive(Deserialize)]
struct UtxoStatus {
    confirmed: bool,
    block_height: Option<u64>,
}

impl Onchain {
    pub fn new(xpub: &str, network: &str, esplora_url: &str, min_confirmations: u32) -> Result<Self> {
        Ok(Onchain {
            xpub: parse_xpub(xpub)?,
            network: parse_network(network)?,
            secp: Secp256k1::verification_only(),
            esplora_url: esplora_url.trim_end_matches('/').to_string(),
            min_confirmations,
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build()?,
        })
    }

    /// BIP84 receive address m/<account>/0/<index> as native SegWit (bc1q...).
    pub fn address(&self, index: u32) -> Result<Address> {
        let child = self.xpub.derive_pub(
            &self.secp,
            &[ChildNumber::from_normal_idx(0)?, ChildNumber::from_normal_idx(index)?],
        )?;
        Ok(Address::p2wpkh(&CompressedPublicKey(child.public_key), self.network))
    }

    /// Total ever received by the address that counts under `min_confirmations`.
    pub async fn received_sats(&self, address: &str) -> Result<u64> {
        if self.min_confirmations <= 1 {
            let info: AddressInfo = self
                .http
                .get(format!("{}/address/{}", self.esplora_url, address))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let mut total = info.chain_stats.funded_txo_sum;
            if self.min_confirmations == 0 {
                total += info.mempool_stats.funded_txo_sum;
            }
            return Ok(total);
        }
        // Deeper confirmation requirement: count only UTXOs buried deep enough.
        let tip: u64 = self
            .http
            .get(format!("{}/blocks/tip/height", self.esplora_url))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?
            .trim()
            .parse()?;
        let utxos: Vec<Utxo> = self
            .http
            .get(format!("{}/address/{}/utxo", self.esplora_url, address))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(utxos
            .iter()
            .filter(|u| u.status.confirmed && u.status.block_height.map(|h| tip + 1 - h).unwrap_or(0) >= self.min_confirmations as u64)
            .map(|u| u.value)
            .sum())
    }

    /// Everything already sitting on the address right now, mempool included.
    /// Used as the baseline when an address is handed out.
    pub async fn baseline_sats(&self, address: &str) -> Result<u64> {
        let info: AddressInfo = self
            .http
            .get(format!("{}/address/{}", self.esplora_url, address))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(info.chain_stats.funded_txo_sum + info.mempool_stats.funded_txo_sum)
    }

    pub fn bip21(&self, address: &str, sats: u64, label: &str) -> String {
        let btc = format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000);
        let btc = btc.trim_end_matches('0').trim_end_matches('.');
        let label: String = label
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_string() } else { format!("%{:02X}", c as u32 & 0xff) })
            .collect();
        format!("bitcoin:{address}?amount={btc}&label={label}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // BIP84 test vector, mnemonic "abandon abandon ... about", account 0.
    const ZPUB: &str = "zpub6rFR7y4Q2AijBEqTUquhVz398htDFrtymD9xYYfG1m4wAcvPhXNfE3EfH1r1ADqtfSdVCToUG868RvUUkgDKf31mGDtKsAYz2oz2AGutZYs";

    #[test]
    fn bip84_vector() {
        let o = Onchain::new(ZPUB, "bitcoin", "http://x", 0).unwrap();
        assert_eq!(o.address(0).unwrap().to_string(), "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu");
        assert_eq!(o.address(1).unwrap().to_string(), "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g");
    }

    #[test]
    fn rejects_private_keys() {
        let xprv = "xprv9s21ZrQH143K3QTDL4LXw2F7HEK3wJUD2nW2nRk4stbPy6cq3jPPqjiChkVvvNKmPGJxWUtg6LnF5kejMRNNU3TGtRBeJgk33yuGBxrMPHi";
        assert!(parse_xpub(xprv).unwrap_err().to_string().contains("PRIVATE"));
    }

    #[test]
    fn bip21_amount() {
        let o = Onchain::new(ZPUB, "bitcoin", "http://x", 0).unwrap();
        assert_eq!(o.bip21("bc1x", 2_100, "15 min"), "bitcoin:bc1x?amount=0.000021&label=15%20min");
        assert_eq!(o.bip21("bc1x", 100_000_000, "a"), "bitcoin:bc1x?amount=1&label=a");
    }
}
