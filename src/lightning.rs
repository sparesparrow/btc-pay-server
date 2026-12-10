//! Lightning invoices through an LNbits wallet (self-hosted or hosted).
//! Only the invoice/read key is used: it can create invoices and read status, never spend.

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::json;

pub struct Lightning {
    base: String,
    key: String,
    http: reqwest::Client,
}

pub struct LnInvoice {
    pub bolt11: String,
    pub payment_hash: String,
}

#[derive(Deserialize)]
struct CreateResp {
    payment_hash: String,
    // LNbits renamed the field over time; accept both.
    #[serde(default)]
    bolt11: Option<String>,
    #[serde(default)]
    payment_request: Option<String>,
}

#[derive(Deserialize)]
struct StatusResp {
    paid: bool,
}

impl Lightning {
    pub fn new(base: &str, key: &str) -> Result<Self> {
        Ok(Lightning {
            base: base.trim_end_matches('/').to_string(),
            key: key.to_string(),
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build()?,
        })
    }

    pub async fn create(&self, sats: u64, memo: &str, expiry_secs: i64) -> Result<LnInvoice> {
        let r: CreateResp = self
            .http
            .post(format!("{}/api/v1/payments", self.base))
            .header("X-Api-Key", &self.key)
            .json(&json!({ "out": false, "amount": sats, "memo": memo, "expiry": expiry_secs }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let bolt11 = r.bolt11.or(r.payment_request).ok_or_else(|| anyhow!("LNbits returned no invoice"))?;
        Ok(LnInvoice { bolt11, payment_hash: r.payment_hash })
    }

    pub async fn is_paid(&self, payment_hash: &str) -> Result<bool> {
        let r: StatusResp = self
            .http
            .get(format!("{}/api/v1/payments/{}", self.base, payment_hash))
            .header("X-Api-Key", &self.key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(r.paid)
    }
}
