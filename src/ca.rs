//! Local certificate authority limited (X.509 Name Constraints) to the client domains.
//! `ca.key` never leaves the gate machine.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, GeneralSubtree, IsCa, KeyPair,
    KeyUsagePurpose, NameConstraints,
};
use sha2::{Digest, Sha256};

pub const KEY_FILE: &str = "ca.key";
pub const CERT_FILE: &str = "ca.crt";
/// Non-secret list of the domains the CA was constrained to at `init`.
pub const DOMAINS_FILE: &str = "ca.domains";

/// True when `name` equals `permitted` or is a subdomain of it (DNS name constraint semantics).
pub fn is_permitted(permitted: &[String], name: &str) -> bool {
    permitted
        .iter()
        .any(|p| name == p || name.ends_with(&format!(".{p}")))
}

fn write_secret(path: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    // An existing file keeps its old mode on open; force 600.
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(data)?;
    Ok(())
}

pub fn init(dir: &Path, domains: &[String]) -> Result<()> {
    if domains.is_empty() {
        bail!("no client domains: the CA would have nothing to be constrained to");
    }
    std::fs::create_dir_all(dir)?;
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Paygate local CA");
    params.distinguished_name = dn;
    params.not_before = time_now() - time::Duration::days(1);
    params.not_after = time_now() + time::Duration::days(730);
    params.name_constraints = Some(NameConstraints {
        permitted_subtrees: domains
            .iter()
            .map(|d| GeneralSubtree::DnsName(d.clone()))
            .collect(),
        excluded_subtrees: vec![],
    });
    let cert = params.self_signed(&key)?;
    write_secret(&dir.join(KEY_FILE), key.serialize_pem().as_bytes())?;
    std::fs::write(dir.join(CERT_FILE), cert.pem())?;
    std::fs::write(dir.join(DOMAINS_FILE), domains.join("\n") + "\n")?;
    Ok(())
}

pub(crate) fn time_now() -> time::OffsetDateTime {
    time::OffsetDateTime::now_utc()
}

/// Path of the public certificate to install on the devices.
pub fn export(dir: &Path) -> PathBuf {
    dir.join(CERT_FILE)
}

/// SHA-256 of the DER certificate, hex with colons.
pub fn fingerprint(dir: &Path) -> Result<String> {
    let pem =
        std::fs::read_to_string(export(dir)).context("ca.crt missing; run paygate ca init")?;
    let der = rustls_pemfile::certs(&mut pem.as_bytes())
        .next()
        .context("no certificate in ca.crt")??;
    let hash = Sha256::digest(der.as_ref());
    Ok(hash
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use x509_parser::extensions::{GeneralName, ParsedExtension};

    fn doms(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn ca_has_critical_name_constraints_for_client_domains() {
        let dir = tempfile::tempdir().unwrap();
        init(dir.path(), &doms(&["a.example", "b.example"])).unwrap();
        let pem = std::fs::read_to_string(export(dir.path())).unwrap();
        let der = rustls_pemfile::certs(&mut pem.as_bytes())
            .next()
            .unwrap()
            .unwrap();
        let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref()).unwrap();
        let nc = cert
            .extensions()
            .iter()
            .find(|e| matches!(e.parsed_extension(), ParsedExtension::NameConstraints(_)))
            .expect("name constraints present");
        assert!(nc.critical, "name constraints must be critical");
        let ParsedExtension::NameConstraints(n) = nc.parsed_extension() else {
            unreachable!()
        };
        let mut got: Vec<String> = n
            .permitted_subtrees
            .as_ref()
            .unwrap()
            .iter()
            .map(|s| match &s.base {
                GeneralName::DNSName(d) => d.to_string(),
                other => panic!("unexpected constraint {other:?}"),
            })
            .collect();
        got.sort();
        assert_eq!(got, vec!["a.example", "b.example"]);
        assert!(n.excluded_subtrees.is_none());
        assert!(cert.is_ca());
        assert_eq!(
            cert.subject()
                .iter_common_name()
                .next()
                .unwrap()
                .as_str()
                .unwrap(),
            "Paygate local CA"
        );
        let days = (cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp())
            / 86400;
        assert!((729..=732).contains(&days), "validity {days} days");
    }

    #[test]
    fn ca_key_file_mode_600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        init(dir.path(), &doms(&["a.example"])).unwrap();
        let mode = |f: &str| {
            std::fs::metadata(dir.path().join(f))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(KEY_FILE), 0o600);
        // Re-init over a file with a looser mode must tighten it again.
        std::fs::set_permissions(
            dir.path().join(KEY_FILE),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        init(dir.path(), &doms(&["a.example"])).unwrap();
        assert_eq!(mode(KEY_FILE), 0o600);
    }

    #[test]
    fn init_rejects_empty_domains_and_fingerprint_is_sha256() {
        let dir = tempfile::tempdir().unwrap();
        assert!(init(dir.path(), &[]).is_err());
        init(dir.path(), &doms(&["a.example"])).unwrap();
        let fp = fingerprint(dir.path()).unwrap();
        assert_eq!(fp.split(':').count(), 32);
    }

    #[test]
    fn permitted_matches_domain_and_subdomains_only() {
        let p = doms(&["a.example"]);
        assert!(is_permitted(&p, "a.example"));
        assert!(is_permitted(&p, "www.a.example"));
        assert!(!is_permitted(&p, "nota.example"));
        assert!(!is_permitted(&p, "google.com"));
    }
}
