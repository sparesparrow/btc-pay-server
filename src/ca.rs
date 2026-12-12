//! A local two-level CA that can only vouch for the clients' domains (X.509 Name Constraints).
//!
//! `init` generates a root key in memory only, signs an intermediate CA with it and drops the
//! root key. On disk stay `ca.crt` (the root, installed on the devices), `int.crt` and
//! `int.key`; the gate signs leaves with `int.key`.

use anyhow::{anyhow, bail, ensure, Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, KeyPair, KeyUsagePurpose, NameConstraints,
};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use time::{Duration, OffsetDateTime};

/// The root certificate (public; installed on the devices).
pub const CERT_FILE: &str = "ca.crt";
pub const INT_CERT_FILE: &str = "int.crt";
pub const INT_KEY_FILE: &str = "int.key";
/// Key file of the earlier single-level CA.
const LEGACY_KEY_FILE: &str = "ca.key";
const CA_COMMON_NAME: &str = "Paygate local CA";
const INT_COMMON_NAME: &str = "Paygate local CA intermediate";
const CA_VALID_DAYS: i64 = 730;

/// Creates the CA files; refuses to replace an existing key.
pub fn init(dir: &Path, domains: &[String]) -> Result<()> {
    init_with(dir, domains, false)
}

/// Like [`init`]; `force` replaces an existing key and certificates.
pub fn init_with(dir: &Path, domains: &[String], force: bool) -> Result<()> {
    ensure!(!domains.is_empty(), "no client domains: the CA would sign nothing");
    let key_path = dir.join(INT_KEY_FILE);
    let legacy_key = dir.join(LEGACY_KEY_FILE);
    if key_path.exists() || legacy_key.exists() {
        ensure!(
            force,
            "{} already exists; use --force to replace it (ca.crt must then be installed again)",
            if key_path.exists() { key_path.display() } else { legacy_key.display() }
        );
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;

    let dns = |d: &String| GeneralSubtree::DnsName(d.trim().trim_end_matches('.').to_lowercase());
    let constraints = || -> Result<NameConstraints> {
        Ok(NameConstraints {
            // `invalid` can never be satisfied: with no permitted e-mail subtree, any
            // e-mail SAN would be unconstrained.
            permitted_subtrees: domains
                .iter()
                .map(dns)
                .chain([GeneralSubtree::Rfc822Name("invalid".into())])
                .collect(),
            // No certificate for an IP address, whatever the DNS constraints say.
            excluded_subtrees: vec![
                GeneralSubtree::IpAddress(CidrSubnet::from_str("0.0.0.0/0").map_err(|()| anyhow!("cidr"))?),
                GeneralSubtree::IpAddress(CidrSubnet::from_str("::/0").map_err(|()| anyhow!("cidr"))?),
            ],
        })
    };
    let now = OffsetDateTime::now_utc();
    let validity = |params: &mut CertificateParams| {
        params.not_before = now - Duration::days(1);
        params.not_after = now + Duration::days(CA_VALID_DAYS);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    };

    // The root key exists only in this function.
    let mut root_params = ca_params(CA_COMMON_NAME, 1);
    root_params.name_constraints = Some(constraints()?);
    validity(&mut root_params);
    let root_key = KeyPair::generate()?;
    let root = root_params.self_signed(&root_key)?;

    let mut int_params = intermediate_params();
    int_params.name_constraints = Some(constraints()?);
    validity(&mut int_params);
    let int_key = KeyPair::generate()?;
    let int = int_params.signed_by(&int_key, &root, &root_key)?;
    drop(root_key);

    // Everything is written next to its final name first; nothing old is touched (or
    // removed) before all new files are complete on disk.
    let staged = [
        (stage(&key_path, int_key.serialize_pem().as_bytes(), 0o600)?, key_path),
        (stage(&dir.join(INT_CERT_FILE), int.pem().as_bytes(), 0o644)?, dir.join(INT_CERT_FILE)),
        (stage(&export(dir), root.pem().as_bytes(), 0o644)?, export(dir)),
    ];
    for (tmp, target) in &staged {
        std::fs::rename(tmp, target)
            .with_context(|| format!("cannot replace {}", target.display()))?;
    }
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    // The single-level layout kept its key in ca.key; that CA is gone now.
    match std::fs::remove_file(&legacy_key) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot remove {}", legacy_key.display())),
    }
    Ok(())
}

/// Writes `bytes` to `<path>.tmp` (new file with `mode`, synced) and returns that name.
fn stage(path: &Path, bytes: &[u8], mode: u32) -> Result<PathBuf> {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    let tmp = PathBuf::from(name);
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot remove {}", tmp.display())),
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .with_context(|| format!("cannot create {}", tmp.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(tmp)
}

fn ca_params(common_name: &str, path_len: u8) -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, common_name);
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(path_len));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
}

/// What the intermediate must look like to sign leaves (name, key usage); no constraints
/// needed, they are only read from the certificate on disk.
pub(crate) fn intermediate_params() -> CertificateParams {
    ca_params(INT_COMMON_NAME, 0)
}

/// The file to install in the browser or the system trust store.
pub fn export(dir: &Path) -> PathBuf {
    dir.join(CERT_FILE)
}

fn read_der(path: &Path) -> Result<Vec<u8>> {
    let pem = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let first = rustls_pemfile::certs(&mut pem.as_slice()).next();
    match first {
        Some(Ok(der)) => Ok(der.to_vec()),
        _ => bail!("{} holds no certificate", path.display()),
    }
}

/// DER of `ca.crt` (the root).
pub(crate) fn read_cert_der(dir: &Path) -> Result<Vec<u8>> {
    read_der(&export(dir))
}

/// DER of `int.crt`.
pub(crate) fn read_int_cert_der(dir: &Path) -> Result<Vec<u8>> {
    read_der(&dir.join(INT_CERT_FILE))
}

/// SHA-256 of the root certificate as `AA:BB:...`.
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

    fn der_of(path: std::path::PathBuf) -> Vec<u8> {
        let pem = std::fs::read(path).unwrap();
        let der = rustls_pemfile::certs(&mut pem.as_slice()).next().unwrap().unwrap().to_vec();
        der
    }

    /// The directory, the root (`ca.crt`) and the intermediate (`int.crt`) in DER.
    fn make() -> (tempfile::TempDir, Vec<u8>, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        init(dir.path(), &domains()).unwrap();
        let root = der_of(dir.path().join(CERT_FILE));
        let int = der_of(dir.path().join(INT_CERT_FILE));
        (dir, root, int)
    }

    type Nc = (bool, Vec<String>, Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<String>);

    fn nc(cert: &X509Certificate) -> Nc {
        let ext = cert
            .extensions()
            .iter()
            .find(|e| matches!(e.parsed_extension(), ParsedExtension::NameConstraints(_)))
            .expect("name constraints extension");
        let ParsedExtension::NameConstraints(nc) = ext.parsed_extension() else {
            unreachable!()
        };
        let mut dns = Vec::new();
        let mut mail = Vec::new();
        for s in nc.permitted_subtrees.iter().flatten() {
            match &s.base {
                GeneralName::DNSName(d) => dns.push(d.to_string()),
                GeneralName::RFC822Name(m) => mail.push(m.to_string()),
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
        (ext.critical, dns, v4, v6, mail)
    }

    #[test]
    fn ca_has_critical_name_constraints_for_client_domains() {
        let (_dir, root, int) = make();
        for der in [&root, &int] {
            let (_, cert) = X509Certificate::from_der(der).unwrap();
            let (critical, mut dns, _, _, _) = nc(&cert);
            assert!(critical, "name constraints must be critical");
            dns.sort();
            assert_eq!(dns, ["paygate-test.example", "youtube.com"]);
        }
    }

    #[test]
    fn ca_excludes_all_ip_addresses() {
        let (_dir, root, int) = make();
        for der in [&root, &int] {
            let (_, cert) = X509Certificate::from_der(der).unwrap();
            let (_, _, v4, v6, _) = nc(&cert);
            assert_eq!(v4, [vec![0u8; 8]]);
            assert_eq!(v6, [vec![0u8; 32]]);
        }
    }

    #[test]
    fn ca_permits_only_an_unsatisfiable_email_name() {
        let (_dir, root, int) = make();
        for der in [&root, &int] {
            let (_, cert) = X509Certificate::from_der(der).unwrap();
            let (_, _, _, _, mail) = nc(&cert);
            assert_eq!(mail, ["invalid"]);
        }
    }

    #[test]
    fn ca_eku_is_server_auth_only() {
        let (_dir, root, int) = make();
        for der in [&root, &int] {
            let (_, cert) = X509Certificate::from_der(der).unwrap();
            let eku = cert.extended_key_usage().unwrap().expect("EKU").value;
            assert!(eku.server_auth);
            assert!(!eku.any && !eku.client_auth && !eku.code_signing && !eku.email_protection);
            assert!(!eku.time_stamping && !eku.ocsp_signing && eku.other.is_empty());
        }
    }

    #[test]
    fn root_has_pathlen_one_and_intermediate_pathlen_zero_for_two_years() {
        let (_dir, root, int) = make();
        for (der, pathlen, cn) in [
            (&root, 1, "Paygate local CA"),
            (&int, 0, "Paygate local CA intermediate"),
        ] {
            let (_, cert) = X509Certificate::from_der(der).unwrap();
            let bc = cert.basic_constraints().unwrap().expect("basicConstraints").value;
            assert!(bc.ca);
            assert_eq!(bc.path_len_constraint, Some(pathlen));
            assert_eq!(cert.subject().iter_common_name().next().unwrap().as_str().unwrap(), cn);
            let days = (cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp()) / 86400;
            assert!((729..=732).contains(&days), "validity {days} days");
        }
    }

    #[test]
    fn ca_root_key_is_never_written() {
        let (dir, _, _) = make();
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["ca.crt", "int.crt", "int.key"]);
        for name in &names {
            let text = std::fs::read_to_string(dir.path().join(name)).unwrap();
            assert_eq!(text.contains("PRIVATE KEY"), name == "int.key", "{name}");
        }
    }

    #[test]
    fn intermediate_key_file_mode_600_and_new_directory_mode_700() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("tls");
        init(&dir, &domains()).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.join(INT_KEY_FILE)), 0o600);
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn init_refuses_to_overwrite_key_without_force_and_leaves_no_tmp_files() {
        let (dir, _, _) = make();
        let before = std::fs::read(dir.path().join(INT_KEY_FILE)).unwrap();
        let err = init(dir.path(), &domains()).unwrap_err().to_string();
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read(dir.path().join(INT_KEY_FILE)).unwrap(), before);
        init_with(dir.path(), &domains(), true).unwrap();
        assert_ne!(std::fs::read(dir.path().join(INT_KEY_FILE)).unwrap(), before);
        let mode = std::fs::metadata(dir.path().join(INT_KEY_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn legacy_ca_key_blocks_init_and_is_removed_only_after_force_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ca.key"), "old").unwrap();
        assert!(init(dir.path(), &domains()).unwrap_err().to_string().contains("--force"));
        assert!(!dir.path().join(INT_KEY_FILE).exists());
        init_with(dir.path(), &domains(), true).unwrap();
        assert!(!dir.path().join("ca.key").exists());
        assert!(dir.path().join(INT_KEY_FILE).exists());
    }

    #[test]
    fn stale_tmp_files_do_not_block_init_and_old_files_survive_until_the_swap() {
        let (dir, _, _) = make();
        let old_key = std::fs::read(dir.path().join(INT_KEY_FILE)).unwrap();
        // A crashed earlier run left temporary files (one of them with a wide mode).
        std::fs::write(dir.path().join("int.key.tmp"), "junk").unwrap();
        std::fs::write(dir.path().join("ca.crt.tmp"), "junk").unwrap();
        init_with(dir.path(), &domains(), true).unwrap();
        let new_key = std::fs::read_to_string(dir.path().join(INT_KEY_FILE)).unwrap();
        assert!(new_key.contains("PRIVATE KEY") && new_key.as_bytes() != old_key.as_slice());
        assert!(!dir.path().join("int.key.tmp").exists() && !dir.path().join("ca.crt.tmp").exists());
        // A failure before the swap (no domain) leaves the old files alone.
        assert!(init_with(dir.path(), &[], true).is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join(INT_KEY_FILE)).unwrap(), new_key);
    }

    #[test]
    fn init_needs_at_least_one_domain() {
        let dir = tempfile::tempdir().unwrap();
        assert!(init(dir.path(), &[]).is_err());
        assert!(!dir.path().join(INT_KEY_FILE).exists());
    }

    #[test]
    fn fingerprint_is_sha256_of_the_root_in_colon_hex() {
        let (dir, root, _) = make();
        let fp = fingerprint(dir.path()).unwrap();
        assert_eq!(fp.len(), 32 * 3 - 1);
        assert!(fp.split(':').all(|b| b.len() == 2 && b.chars().all(|c| c.is_ascii_digit() || ('A'..='F').contains(&c))));
        let digest = ring::digest::digest(&ring::digest::SHA256, &root);
        let expected: Vec<String> = digest.as_ref().iter().map(|b| format!("{b:02X}")).collect();
        assert_eq!(fp, expected.join(":"));
        assert_eq!(export(dir.path()), dir.path().join("ca.crt"));
    }
}
