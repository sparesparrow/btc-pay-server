//! A local CA that can only vouch for the clients' domains (X.509 Name Constraints).

use anyhow::{anyhow, bail, ensure, Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, KeyPair, KeyUsagePurpose, NameConstraints,
};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use time::{Duration, OffsetDateTime};

pub const KEY_FILE: &str = "ca.key";
pub const CERT_FILE: &str = "ca.crt";
const CA_COMMON_NAME: &str = "Paygate local CA";
const CA_VALID_DAYS: i64 = 730;

/// Creates `ca.key` (mode 600) and `ca.crt`; refuses to replace an existing key.
pub fn init(dir: &Path, domains: &[String]) -> Result<()> {
    init_with(dir, domains, false)
}

/// Like [`init`]; `force` replaces an existing key and certificate.
pub fn init_with(dir: &Path, domains: &[String], force: bool) -> Result<()> {
    ensure!(!domains.is_empty(), "no client domains: the CA would sign nothing");
    let key_path = dir.join(KEY_FILE);
    if key_path.exists() {
        ensure!(
            force,
            "{} already exists; use --force to replace it (ca.crt must then be installed again)",
            key_path.display()
        );
        std::fs::remove_file(&key_path)?;
    }
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;

    let mut params = issuer_params();
    let dns = |d: &String| GeneralSubtree::DnsName(d.trim().trim_end_matches('.').to_lowercase());
    params.name_constraints = Some(NameConstraints {
        permitted_subtrees: domains.iter().map(dns).collect(),
        // No certificate for an IP address, whatever the DNS constraints say.
        excluded_subtrees: vec![
            GeneralSubtree::IpAddress(CidrSubnet::from_str("0.0.0.0/0").map_err(|()| anyhow!("cidr"))?),
            GeneralSubtree::IpAddress(CidrSubnet::from_str("::/0").map_err(|()| anyhow!("cidr"))?),
        ],
    });
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(CA_VALID_DAYS);

    let key = KeyPair::generate()?;
    let cert = params.self_signed(&key)?;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&key_path)
        .with_context(|| format!("cannot create {}", key_path.display()))?;
    file.write_all(key.serialize_pem().as_bytes())?;
    std::fs::write(dir.join(CERT_FILE), cert.pem())?;
    Ok(())
}

/// What the issuer must look like to sign leaves (name, key usage); no constraints needed.
pub(crate) fn issuer_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, CA_COMMON_NAME);
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
}

/// The file to install in the browser or the system trust store.
pub fn export(dir: &Path) -> PathBuf {
    dir.join(CERT_FILE)
}

/// DER of `ca.crt`.
pub(crate) fn read_cert_der(dir: &Path) -> Result<Vec<u8>> {
    let path = export(dir);
    let pem = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let first = rustls_pemfile::certs(&mut pem.as_slice()).next();
    match first {
        Some(Ok(der)) => Ok(der.to_vec()),
        _ => bail!("{} holds no certificate", path.display()),
    }
}

/// SHA-256 of the certificate as `AA:BB:...`.
pub fn fingerprint(dir: &Path) -> Result<String> {
    let digest = ring::digest::digest(&ring::digest::SHA256, &read_cert_der(dir)?);
    let hex: Vec<String> = digest.as_ref().iter().map(|b| format!("{b:02X}")).collect();
    Ok(hex.join(":"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use x509_parser::extensions::{GeneralName, ParsedExtension};
    use x509_parser::prelude::*;

    fn domains() -> Vec<String> {
        vec!["youtube.com".into(), "paygate-test.example".into()]
    }

    fn make() -> (tempfile::TempDir, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        init(dir.path(), &domains()).unwrap();
        let pem = std::fs::read(dir.path().join(CERT_FILE)).unwrap();
        let der = rustls_pemfile::certs(&mut pem.as_slice())
            .next()
            .unwrap()
            .unwrap()
            .to_vec();
        (dir, der)
    }

    fn nc(cert: &X509Certificate) -> (bool, Vec<String>, Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let ext = cert
            .extensions()
            .iter()
            .find(|e| matches!(e.parsed_extension(), ParsedExtension::NameConstraints(_)))
            .expect("name constraints extension");
        let ParsedExtension::NameConstraints(nc) = ext.parsed_extension() else {
            unreachable!()
        };
        let mut dns = Vec::new();
        for s in nc.permitted_subtrees.iter().flatten() {
            match &s.base {
                GeneralName::DNSName(d) => dns.push(d.to_string()),
                other => panic!("unexpected permitted subtree {other:?}"),
            }
        }
        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        for s in nc.excluded_subtrees.iter().flatten() {
            match &s.base {
                GeneralName::IPAddress(b) if b.len() == 8 => v4.push(b.to_vec()),
                GeneralName::IPAddress(b) if b.len() == 32 => v6.push(b.to_vec()),
                other => panic!("unexpected excluded subtree {other:?}"),
            }
        }
        (ext.critical, dns, v4, v6)
    }

    #[test]
    fn ca_has_critical_name_constraints_for_client_domains() {
        let (_dir, der) = make();
        let (_, cert) = X509Certificate::from_der(&der).unwrap();
        let (critical, mut dns, _, _) = nc(&cert);
        assert!(critical, "name constraints must be critical");
        dns.sort();
        assert_eq!(dns, ["paygate-test.example", "youtube.com"]);
    }

    #[test]
    fn ca_excludes_all_ip_addresses() {
        let (_dir, der) = make();
        let (_, cert) = X509Certificate::from_der(&der).unwrap();
        let (_, _, v4, v6) = nc(&cert);
        assert_eq!(v4, [vec![0u8; 8]]);
        assert_eq!(v6, [vec![0u8; 32]]);
    }

    #[test]
    fn ca_eku_is_server_auth_only() {
        let (_dir, der) = make();
        let (_, cert) = X509Certificate::from_der(&der).unwrap();
        let eku = cert.extended_key_usage().unwrap().expect("EKU").value;
        assert!(eku.server_auth);
        assert!(!eku.any && !eku.client_auth && !eku.code_signing && !eku.email_protection);
        assert!(!eku.time_stamping && !eku.ocsp_signing && eku.other.is_empty());
    }

    #[test]
    fn ca_is_ca_with_pathlen_zero_and_two_years() {
        let (_dir, der) = make();
        let (_, cert) = X509Certificate::from_der(&der).unwrap();
        let bc = cert.basic_constraints().unwrap().expect("basicConstraints").value;
        assert!(bc.ca);
        assert_eq!(bc.path_len_constraint, Some(0));
        let cn = cert.subject().iter_common_name().next().unwrap();
        assert_eq!(cn.as_str().unwrap(), "Paygate local CA");
        let days = (cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp()) / 86400;
        assert!((729..=732).contains(&days), "validity {days} days");
    }

    #[test]
    fn ca_key_file_mode_600() {
        let (dir, _) = make();
        let mode = std::fs::metadata(dir.path().join(KEY_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn init_refuses_to_overwrite_key_without_force() {
        let (dir, _) = make();
        let before = std::fs::read(dir.path().join(KEY_FILE)).unwrap();
        let err = init(dir.path(), &domains()).unwrap_err().to_string();
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read(dir.path().join(KEY_FILE)).unwrap(), before);
        init_with(dir.path(), &domains(), true).unwrap();
        assert_ne!(std::fs::read(dir.path().join(KEY_FILE)).unwrap(), before);
        let mode = std::fs::metadata(dir.path().join(KEY_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn init_needs_at_least_one_domain() {
        let dir = tempfile::tempdir().unwrap();
        assert!(init(dir.path(), &[]).is_err());
        assert!(!dir.path().join(KEY_FILE).exists());
    }

    #[test]
    fn fingerprint_is_sha256_in_colon_hex() {
        let (dir, der) = make();
        let fp = fingerprint(dir.path()).unwrap();
        assert_eq!(fp.len(), 32 * 3 - 1);
        assert!(fp.split(':').all(|b| b.len() == 2 && b.chars().all(|c| c.is_ascii_digit() || ('A'..='F').contains(&c))));
        let digest = ring::digest::digest(&ring::digest::SHA256, &der);
        let expected: Vec<String> = digest.as_ref().iter().map(|b| format!("{b:02X}")).collect();
        assert_eq!(fp, expected.join(":"));
        assert_eq!(export(dir.path()), dir.path().join("ca.crt"));
    }
}
