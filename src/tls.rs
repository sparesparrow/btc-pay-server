//! SNI-based certificate resolver: leaf certificates for client domains, signed by the local CA.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

use crate::ca;

pub struct Resolver {
    issuer: Issuer<'static, KeyPair>,
    domains: Vec<String>,
    cache: Mutex<HashMap<String, (time::OffsetDateTime, Arc<CertifiedKey>)>>,
}

impl std::fmt::Debug for Resolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolver")
            .field("domains", &self.domains)
            .finish()
    }
}

impl Resolver {
    pub fn new(ca_dir: &Path, domains: Vec<String>) -> Result<Resolver> {
        let domains: Vec<String> = domains
            .iter()
            .map(|d| crate::config::normalize_domain(d))
            .collect();
        let constrained: Vec<String> = std::fs::read_to_string(ca_dir.join(ca::DOMAINS_FILE))
            .context("ca.domains missing; run paygate ca init")?
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if let Some(d) = domains.iter().find(|d| !ca::is_permitted(&constrained, d)) {
            bail!("domain {d} is outside the CA name constraints: spusť paygate ca init a znovu nainstaluj ca.crt");
        }
        let key_pem =
            std::fs::read_to_string(ca_dir.join(ca::KEY_FILE)).context("ca.key missing")?;
        let cert_pem = std::fs::read_to_string(ca::export(ca_dir)).context("ca.crt missing")?;
        let issuer = Issuer::from_ca_cert_pem(&cert_pem, KeyPair::from_pem(&key_pem)?)?;
        Ok(Resolver {
            issuer,
            domains,
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// Leaf for an SNI from the configured list; `None` for anything else.
    pub fn certified_for(&self, sni: &str) -> Option<Arc<CertifiedKey>> {
        let name = crate::config::normalize_domain(sni);
        if !self.domains.contains(&name) {
            return None;
        }
        let now = ca::time_now();
        let mut cache = self.cache.lock().ok()?;
        // Reissue a day before expiry.
        if let Some((exp, ck)) = cache.get(&name) {
            if *exp > now + time::Duration::days(1) {
                return Some(ck.clone());
            }
        }
        match self.issue(&name) {
            Ok(ck) => {
                cache.insert(name, (now + time::Duration::days(30), ck.clone()));
                Some(ck)
            }
            Err(e) => {
                log::error!("cannot issue certificate for {name}: {e:#}");
                None
            }
        }
    }

    /// Signs a 30-day leaf for `name` without checking the list (the CA constraints still apply).
    fn issue(&self, name: &str) -> Result<Arc<CertifiedKey>> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::DnsName(name.try_into()?)];
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, name);
        params.distinguished_name = dn;
        params.is_ca = rcgen::IsCa::NoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.not_before = ca::time_now() - time::Duration::hours(1);
        params.not_after = ca::time_now() + time::Duration::days(30);
        let cert = params.signed_by(&key, &self.issuer)?;
        let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let signing = rustls::crypto::aws_lc_rs::sign::any_supported_type(&der)?;
        Ok(Arc::new(CertifiedKey::new(
            vec![cert.der().clone()],
            signing,
        )))
    }
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.certified_for(hello.server_name()?)
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

pub fn server_config(resolver: Arc<Resolver>) -> rustls::ServerConfig {
    // Both ring (via reqwest) and aws-lc-rs are linked, so name the provider explicitly.
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("default protocol versions")
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::danger::ServerCertVerifier;
    use rustls::client::WebPkiServerVerifier;
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::RootCertStore;

    fn doms(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn verifier(ca_dir: &Path) -> Arc<WebPkiServerVerifier> {
        let pem = std::fs::read_to_string(ca::export(ca_dir)).unwrap();
        let mut roots = RootCertStore::empty();
        for c in rustls_pemfile::certs(&mut pem.as_bytes()) {
            roots.add(c.unwrap()).unwrap();
        }
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
            .build()
            .unwrap()
    }

    fn verify(v: &WebPkiServerVerifier, ck: &CertifiedKey, name: &'static str) -> bool {
        v.verify_server_cert(
            &ck.cert[0],
            &ck.cert[1..],
            &ServerName::try_from(name).unwrap(),
            &[],
            UnixTime::now(),
        )
        .is_ok()
    }

    #[test]
    fn leaf_for_gated_domain_verifies_against_ca() {
        let dir = tempfile::tempdir().unwrap();
        ca::init(dir.path(), &doms(&["a.example"])).unwrap();
        let r = Resolver::new(dir.path(), doms(&["a.example"])).unwrap();
        let v = verifier(dir.path());
        let ck = r.certified_for("a.example").expect("cert");
        assert!(verify(&v, &ck, "a.example"));
        assert!(!verify(&v, &ck, "other.example"), "wrong name must fail");
        // Cached: same certificate again.
        assert!(Arc::ptr_eq(&ck, &r.certified_for("A.Example").unwrap()));
    }

    #[test]
    fn resolver_refuses_unlisted_sni() {
        let dir = tempfile::tempdir().unwrap();
        ca::init(dir.path(), &doms(&["a.example"])).unwrap();
        let r = Resolver::new(dir.path(), doms(&["a.example"])).unwrap();
        assert!(r.certified_for("google.com").is_none());
        assert!(r.certified_for("").is_none());
    }

    #[test]
    fn ca_cannot_validate_foreign_domain_even_with_key() {
        let dir = tempfile::tempdir().unwrap();
        ca::init(dir.path(), &doms(&["a.example"])).unwrap();
        let r = Resolver::new(dir.path(), doms(&["a.example"])).unwrap();
        let v = verifier(dir.path());
        // Simulates a stolen ca.key: a validly signed leaf for google.com is still rejected.
        let evil = r.issue("google.com").unwrap();
        assert!(!verify(&v, &evil, "google.com"));
        let ok = r.issue("a.example").unwrap();
        assert!(verify(&v, &ok, "a.example"));
    }

    #[test]
    fn adding_domain_requires_reinit() {
        let dir = tempfile::tempdir().unwrap();
        ca::init(dir.path(), &doms(&["a.example"])).unwrap();
        let e = Resolver::new(dir.path(), doms(&["a.example", "new.example"])).unwrap_err();
        assert!(
            format!("{e:#}").contains("spusť paygate ca init a znovu nainstaluj ca.crt"),
            "{e:#}"
        );
    }

    #[test]
    fn leaf_is_valid_about_30_days() {
        let dir = tempfile::tempdir().unwrap();
        ca::init(dir.path(), &doms(&["a.example"])).unwrap();
        let r = Resolver::new(dir.path(), doms(&["a.example"])).unwrap();
        let ck = r.certified_for("a.example").unwrap();
        let (_, c) = x509_parser::parse_x509_certificate(ck.cert[0].as_ref()).unwrap();
        let days =
            (c.validity().not_after.timestamp() - c.validity().not_before.timestamp()) / 86400;
        assert!((30..=32).contains(&days), "{days}");
        assert!(!c.is_ca());
    }
}
