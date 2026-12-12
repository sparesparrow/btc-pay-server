//! Per-SNI leaf certificates signed by the local CA, for the https replacement page.

use crate::ca;
use crate::config::{covers, normalize_domain};
use anyhow::{anyhow, bail, ensure, Context, Result};
use log::warn;
use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use time::{Duration, OffsetDateTime};
use x509_parser::extensions::{GeneralName, ParsedExtension};
use x509_parser::prelude::{FromDer, X509Certificate};

const LEAF_VALID_DAYS: i64 = 30;
/// A leaf with less than this left is replaced on its next use.
const RENEW_BEFORE_DAYS: i64 = 2;
/// Names covered by a domain are unbounded (`a.youtube.com`, `b.youtube.com`, ...); never
/// let a client make the cache grow without limit.
const CACHE_LIMIT: usize = 256;
/// Warn at start-up when the CA has less than this left.
const CA_WARN_DAYS: i64 = 30;

/// The ring provider, which keeps aws-lc (a C build) out of the tree. ring has no
/// post-quantum groups, hence the deprecation that is accepted here.
#[allow(deprecated)]
pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Issues (and caches) a short-lived certificate for each requested name that belongs to a
/// client; every other server name gets no certificate at all.
pub struct Resolver {
    domains: Vec<String>,
    issuer: rcgen::Certificate,
    key: KeyPair,
    /// `int.crt`, sent after the leaf.
    int_der: CertificateDer<'static>,
    /// The end of the chain: the earlier `notAfter` of `ca.crt` and `int.crt`.
    chain_end: OffsetDateTime,
    cache: Mutex<HashMap<String, (Arc<CertifiedKey>, OffsetDateTime)>>,
}

impl std::fmt::Debug for Resolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolver").field("domains", &self.domains).finish_non_exhaustive()
    }
}

impl Resolver {
    pub fn new(ca_dir: &Path, domains: Vec<String>) -> Result<Resolver> {
        Self::new_at(ca_dir, domains, OffsetDateTime::now_utc())
    }

    fn new_at(ca_dir: &Path, domains: Vec<String>, now: OffsetDateTime) -> Result<Resolver> {
        let key_path = ca_dir.join(ca::INT_KEY_FILE);
        let pem = std::fs::read_to_string(&key_path)
            .with_context(|| format!("cannot read {}", key_path.display()))?;
        let key = KeyPair::from_pem(&pem).context("int.key is not a usable private key")?;
        let root_der = ca::read_cert_der(ca_dir)?;
        let der = ca::read_int_cert_der(ca_dir)?;
        let (_, root) = X509Certificate::from_der(&root_der)
            .map_err(|_| anyhow!("ca.crt is not a valid certificate"))?;
        let (_, cert) = X509Certificate::from_der(&der)
            .map_err(|_| anyhow!("int.crt is not a valid certificate"))?;
        ensure!(
            cert.public_key().subject_public_key.data.as_ref() == rcgen::PublicKeyData::der_bytes(&key),
            "int.key does not belong to int.crt"
        );
        // Same CA name is not enough (every root here is called alike): check the signature.
        ensure!(
            ring::signature::UnparsedPublicKey::new(
                &ring::signature::ECDSA_P256_SHA256_ASN1,
                root.public_key().subject_public_key.data.as_ref(),
            )
            .verify(cert.tbs_certificate.as_ref(), cert.signature_value.as_ref())
            .is_ok(),
            "int.crt was not issued by ca.crt (run paygate ca init --force)"
        );

        let end = |c: &X509Certificate| {
            OffsetDateTime::from_unix_timestamp(c.validity().not_after.timestamp())
                .map_err(|e| anyhow!("bad notAfter: {e}"))
        };
        let chain_end = end(&root)?.min(end(&cert)?);
        ensure!(
            chain_end > now,
            "the local CA has expired ({chain_end}); run paygate ca init --force and install ca.crt again"
        );
        if chain_end - now < Duration::days(CA_WARN_DAYS) {
            warn!(
                "the local CA expires on {chain_end}; run paygate ca init --force and install ca.crt again before that"
            );
        }

        let permitted = permitted_dns(&cert);
        let domains: Vec<String> = domains.iter().map(|d| normalize_domain(d)).collect();
        for domain in &domains {
            if !permitted.iter().any(|p| covers(p, domain)) {
                bail!(
                    "domain {domain} is not covered by the name constraints of ca.crt: \
                     spusť paygate ca init a znovu nainstaluj ca.crt"
                );
            }
        }
        // Only the name and key usage of the issuer are used when signing a leaf.
        let issuer = ca::intermediate_params().self_signed(&key)?;
        Ok(Resolver {
            domains,
            issuer,
            key,
            int_der: CertificateDer::from(der),
            chain_end,
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// The certificate for `sni`, or `None` when it is not a client domain or a subdomain.
    pub fn certified_key(&self, sni: &str) -> Option<Arc<CertifiedKey>> {
        self.certified_key_at(sni, OffsetDateTime::now_utc())
    }

    fn certified_key_at(&self, sni: &str, now: OffsetDateTime) -> Option<Arc<CertifiedKey>> {
        let name = normalize_domain(sni);
        if now >= self.chain_end {
            warn!("the local CA has expired: no certificate for {name}");
            return None;
        }
        if !is_issuable_name(&name) || !self.domains.iter().any(|d| covers(d, &name)) {
            return None;
        }
        // A poisoned lock only means another handshake panicked; the map is still sound.
        let lock = || self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((key, expires)) = lock().get(&name) {
            if *expires - now > Duration::days(RENEW_BEFORE_DAYS) {
                return Some(key.clone());
            }
        }
        // Issued outside the lock: key generation must not stall other handshakes.
        let (key, expires) = match self.issue(&name, now) {
            Ok(issued) => issued,
            Err(e) => {
                warn!("no certificate for {name}: {e:#}");
                return None;
            }
        };
        let mut cache = lock();
        if cache.len() >= CACHE_LIMIT && !cache.contains_key(&name) {
            let oldest = cache.iter().min_by_key(|(_, (_, expires))| *expires).map(|(n, _)| n.clone());
            if let Some(oldest) = oldest {
                cache.remove(&oldest);
            }
        }
        cache.insert(name, (key.clone(), expires));
        Some(key)
    }

    fn issue(&self, name: &str, now: OffsetDateTime) -> Result<(Arc<CertifiedKey>, OffsetDateTime)> {
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::DnsName(name.to_string().try_into()?)];
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.not_before = now - Duration::hours(1);
        params.not_after = (now + Duration::days(LEAF_VALID_DAYS)).min(self.chain_end);
        let expires = params.not_after;

        let leaf_key = KeyPair::generate()?;
        let cert = params.signed_by(&leaf_key, &self.issuer, &self.key)?;
        let signing_key = rustls::crypto::ring::sign::any_supported_type(
            &PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
        )?;
        let chain = vec![CertificateDer::from(cert.der().to_vec()), self.int_der.clone()];
        Ok((Arc::new(CertifiedKey::new(chain, signing_key)), expires))
    }
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.certified_key(client_hello.server_name()?)
    }
}

/// A plain host name: no wildcard, no empty label, letters, digits, `-` and `_` only, and
/// something rustls itself accepts as a DNS name.
fn is_issuable_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        && rustls::pki_types::DnsName::try_from(name).is_ok()
}

/// DNS names the CA is permitted to vouch for.
fn permitted_dns(cert: &X509Certificate) -> Vec<String> {
    let mut names = Vec::new();
    for ext in cert.extensions() {
        if let ParsedExtension::NameConstraints(nc) = ext.parsed_extension() {
            for subtree in nc.permitted_subtrees.iter().flatten() {
                if let GeneralName::DNSName(name) = &subtree.base {
                    names.push(normalize_domain(name));
                }
            }
        }
    }
    names
}

pub fn server_config(resolver: Arc<Resolver>) -> Result<rustls::ServerConfig> {
    Ok(rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(resolver))
}

/// The https configuration, or `None` (with a warning) when port 443 should stay off.
pub fn load_server_config(dir: &Path, domains: &[String]) -> Option<Arc<rustls::ServerConfig>> {
    if !dir.join(ca::CERT_FILE).exists()
        || !dir.join(ca::INT_CERT_FILE).exists()
        || !dir.join(ca::INT_KEY_FILE).exists()
    {
        warn!(
            "no {} / {} / {} in {}: https on port 443 is off (run `paygate ca init`)",
            ca::CERT_FILE,
            ca::INT_CERT_FILE,
            ca::INT_KEY_FILE,
            dir.display()
        );
        return None;
    }
    match Resolver::new(dir, domains.to_vec()).and_then(|r| server_config(Arc::new(r))) {
        Ok(config) => Some(Arc::new(config)),
        Err(e) => {
            warn!("https on port 443 is off: {e:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::danger::ServerCertVerifier;
    use rustls::client::WebPkiServerVerifier;
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::RootCertStore;

    fn domains() -> Vec<String> {
        vec!["youtube.com".into(), "paygate-test.example".into()]
    }

    fn setup() -> (tempfile::TempDir, Resolver) {
        let dir = tempfile::tempdir().unwrap();
        ca::init(dir.path(), &domains()).unwrap();
        let resolver = Resolver::new(dir.path(), domains()).unwrap();
        (dir, resolver)
    }

    fn roots(dir: &Path) -> Arc<RootCertStore> {
        let mut roots = RootCertStore::empty();
        roots.add(ca::read_cert_der(dir).unwrap().into()).unwrap();
        Arc::new(roots)
    }

    /// Verifies the chain as a client would: `ca.crt` is the only root, the rest of the chain
    /// the server sent are the intermediates.
    fn verify(dir: &Path, key: &CertifiedKey, name: &str) -> Result<(), rustls::Error> {
        verify_chain(dir, &key.cert[0], &key.cert[1..], name)
    }

    fn verify_chain(
        dir: &Path,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &str,
    ) -> Result<(), rustls::Error> {
        let verifier = WebPkiServerVerifier::builder_with_provider(roots(dir), provider())
            .build()
            .unwrap();
        verifier
            .verify_server_cert(
                leaf,
                intermediates,
                &ServerName::try_from(name.to_string()).unwrap(),
                &[],
                UnixTime::now(),
            )
            .map(|_| ())
    }

    #[test]
    fn leaf_for_gated_domain_verifies_against_ca() {
        let (dir, resolver) = setup();
        for name in ["youtube.com", "www.youtube.com", "paygate-test.example"] {
            let key = resolver.certified_key(name).expect(name);
            verify(dir.path(), &key, name).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        // The chain is leaf + intermediate, and the root alone does not vouch for the leaf.
        let key = resolver.certified_key("youtube.com").unwrap();
        assert_eq!(key.cert.len(), 2);
        assert!(verify_chain(dir.path(), &key.cert[0], &[], "youtube.com").is_err());
        // A certificate for one name is not valid for another.
        let key = resolver.certified_key("youtube.com").unwrap();
        assert!(verify(dir.path(), &key, "www.youtube.com").is_err());
    }

    /// A leaf that someone with a stolen `int.key` signs, bypassing the resolver.
    fn forged(dir: &Path, san: SanType) -> CertificateDer<'static> {
        let pem = std::fs::read_to_string(dir.join(ca::INT_KEY_FILE)).unwrap();
        let key = KeyPair::from_pem(&pem).unwrap();
        let issuer = ca::intermediate_params().self_signed(&key).unwrap();
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![san];
        params.is_ca = IsCa::ExplicitNoCa;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_key = KeyPair::generate().unwrap();
        CertificateDer::from(params.signed_by(&leaf_key, &issuer, &key).unwrap().der().to_vec())
    }

    #[test]
    fn stolen_intermediate_key_cannot_vouch_for_other_names() {
        let (dir, _resolver) = setup();
        let int = CertificateDer::from(ca::read_int_cert_der(dir.path()).unwrap());
        let dns = |n: &str| SanType::DnsName(n.to_string().try_into().unwrap());
        let check = |san: SanType, name: &str| {
            let leaf = forged(dir.path(), san);
            verify_chain(dir.path(), &leaf, std::slice::from_ref(&int), name)
        };
        for name in ["google.com", "notyoutube.com"] {
            assert!(check(dns(name), name).is_err(), "{name}");
        }
        let ip = SanType::IpAddress("10.0.0.1".parse().unwrap());
        assert!(check(ip, "10.0.0.1").is_err(), "IP address");
        check(dns("www.youtube.com"), "www.youtube.com").expect("a client domain still verifies");
    }

    #[test]
    fn resolver_refuses_unlisted_sni() {
        let (_dir, resolver) = setup();
        for sni in ["google.com", "notyoutube.com", "youtube.com.evil.test", "com", "", "10.0.0.1", "evil.test/youtube.com"] {
            assert!(resolver.certified_key(sni).is_none(), "{sni:?}");
        }
        // Wildcards, empty labels and names that are not valid DNS names get nothing, even
        // under a client domain.
        for sni in ["*.youtube.com", "a..youtube.com", "a b.youtube.com", "a\u{0}.youtube.com", "-.youtube.com", "ü.youtube.com"] {
            assert!(resolver.certified_key(sni).is_none(), "{sni:?}");
        }
        // Case and a trailing dot do not matter.
        assert!(resolver.certified_key("WWW.YouTube.com.").is_some());
    }

    #[test]
    fn leaf_has_only_requested_san_and_30_days() {
        let (_dir, resolver) = setup();
        let key = resolver.certified_key("www.youtube.com").unwrap();
        let (_, cert) = X509Certificate::from_der(&key.cert[0]).unwrap();
        let san = cert.subject_alternative_name().unwrap().unwrap().value;
        assert_eq!(san.general_names.len(), 1);
        assert!(matches!(&san.general_names[0], GeneralName::DNSName("www.youtube.com")));
        let days = (cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp()) / 86400;
        assert!((30..=31).contains(&days), "{days}");
        assert!(!cert.basic_constraints().unwrap().is_some_and(|bc| bc.value.ca));
    }

    #[test]
    fn expired_ca_switches_https_off_and_leaf_never_outlives_the_chain() {
        let dir = tempfile::tempdir().unwrap();
        ca::init(dir.path(), &domains()).unwrap();
        let now = OffsetDateTime::now_utc();
        let err = Resolver::new_at(dir.path(), domains(), now + ::time::Duration::days(800))
            .unwrap_err()
            .to_string();
        assert!(err.contains("expired"), "{err}");
        // Ten days before the end it still works (with a warning), but only until then.
        let late = now + ::time::Duration::days(720);
        let resolver = Resolver::new_at(dir.path(), domains(), late).unwrap();
        let key = resolver.certified_key_at("youtube.com", late).unwrap();
        let (_, leaf) = X509Certificate::from_der(&key.cert[0]).unwrap();
        let (_, int) = X509Certificate::from_der(&key.cert[1]).unwrap();
        assert!(leaf.validity().not_after.timestamp() <= int.validity().not_after.timestamp());
        assert!(leaf.validity().not_after.timestamp() < (late + ::time::Duration::days(30)).unix_timestamp());
        // After the end of the chain no certificate is issued at all.
        assert!(resolver.certified_key_at("youtube.com", now + ::time::Duration::days(800)).is_none());
    }

    #[test]
    fn poisoned_cache_lock_does_not_stop_https() {
        let (_dir, resolver) = setup();
        let resolver = Arc::new(resolver);
        let r = resolver.clone();
        let _ = std::thread::spawn(move || {
            let _guard = r.cache.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        assert!(resolver.cache.is_poisoned());
        assert!(resolver.certified_key("youtube.com").is_some());
    }

    #[test]
    fn full_cache_evicts_only_the_oldest_entry() {
        let (_dir, resolver) = setup();
        let start = OffsetDateTime::now_utc();
        for i in 0..=CACHE_LIMIT {
            let at = start + ::time::Duration::seconds(i as i64);
            assert!(resolver.certified_key_at(&format!("n{i}.youtube.com"), at).is_some());
        }
        let cache = resolver.cache.lock().unwrap();
        assert_eq!(cache.len(), CACHE_LIMIT);
        assert!(!cache.contains_key("n0.youtube.com"), "the oldest entry goes");
        assert!(cache.contains_key("n1.youtube.com") && cache.contains_key(&format!("n{CACHE_LIMIT}.youtube.com")));
    }

    #[test]
    fn leaf_is_cached_and_renewed_before_expiry() {
        let (_dir, resolver) = setup();
        let a = resolver.certified_key("youtube.com").unwrap();
        let b = resolver.certified_key("youtube.com").unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        let later = OffsetDateTime::now_utc() + ::time::Duration::days(29);
        let c = resolver.certified_key_at("youtube.com", later).unwrap();
        assert!(!Arc::ptr_eq(&a, &c), "a certificate close to expiry must be replaced");
    }

    #[test]
    fn adding_domain_requires_reinit() {
        let dir = tempfile::tempdir().unwrap();
        ca::init(dir.path(), &domains()).unwrap();
        let mut more = domains();
        more.push("vimeo.com".into());
        let err = Resolver::new(dir.path(), more).unwrap_err().to_string();
        assert!(err.contains("vimeo.com"), "{err}");
        assert!(err.contains("spusť paygate ca init a znovu nainstaluj ca.crt"), "{err}");
    }

    #[test]
    fn key_that_does_not_match_certificate_is_rejected() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        ca::init(a.path(), &domains()).unwrap();
        ca::init(b.path(), &domains()).unwrap();
        std::fs::copy(b.path().join("int.key"), a.path().join("int.key")).unwrap();
        let err = Resolver::new(a.path(), domains()).unwrap_err().to_string();
        assert!(err.contains("does not belong"), "{err}");
        // An intermediate of another CA does not chain to this root.
        let c = tempfile::tempdir().unwrap();
        ca::init(c.path(), &domains()).unwrap();
        std::fs::copy(b.path().join("int.key"), c.path().join("int.key")).unwrap();
        std::fs::copy(b.path().join("int.crt"), c.path().join("int.crt")).unwrap();
        let err = Resolver::new(c.path(), domains()).unwrap_err().to_string();
        assert!(err.contains("not issued by ca.crt"), "{err}");
    }

    #[test]
    fn handshake_works_for_client_domain_and_fails_otherwise() {
        let (dir, resolver) = setup();
        let server = Arc::new(server_config(Arc::new(resolver)).unwrap());
        let client = Arc::new(
            rustls::ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots(dir.path()))
                .with_no_client_auth(),
        );
        let handshake = |name: &str| -> bool {
            let mut c = rustls::ClientConnection::new(
                client.clone(),
                ServerName::try_from(name.to_string()).unwrap(),
            )
            .unwrap();
            let mut s = rustls::ServerConnection::new(server.clone()).unwrap();
            for _ in 0..10 {
                let mut buf = Vec::new();
                while c.wants_write() {
                    c.write_tls(&mut buf).unwrap();
                }
                s.read_tls(&mut buf.as_slice()).unwrap();
                if s.process_new_packets().is_err() {
                    return false;
                }
                let mut buf = Vec::new();
                while s.wants_write() {
                    s.write_tls(&mut buf).unwrap();
                }
                if !buf.is_empty() {
                    c.read_tls(&mut buf.as_slice()).unwrap();
                    if c.process_new_packets().is_err() {
                        return false;
                    }
                }
                if !c.is_handshaking() && !s.is_handshaking() {
                    return true;
                }
            }
            false
        };
        assert!(handshake("youtube.com"));
        assert!(handshake("www.youtube.com"));
        assert!(!handshake("google.com"));
    }

    #[test]
    fn missing_ca_means_no_tls_config() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_server_config(dir.path(), &domains()).is_none());
        ca::init(dir.path(), &domains()).unwrap();
        assert!(load_server_config(dir.path(), &domains()).is_some());
        // A certificate that does not cover the configured domains is only a warning too.
        let mut more = domains();
        more.push("vimeo.com".into());
        assert!(load_server_config(dir.path(), &more).is_none());
    }
}
