//! Local certificate authority + short-lived server certificate.
//!
//! The CA is created once and stored in `~/.config/cambridge/`, so a phone only has to
//! trust it a single time. The server certificate (valid 1 year, with the LAN IP as a
//! subject alternative name) is renewed when necessary or when the IP changes.

use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rcgen::{
    date_time_ymd, BasicConstraints, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyIdMethod, KeyPair, KeyUsagePurpose,
};

pub struct TlsMaterial {
    pub server_cert_pem: String,
    pub server_key_pem: String,
    /// The CA certificate phones must trust (served at `/ca.crt`), when using the local CA.
    pub ca_cert_pem: Option<String>,
}

/// Days since the Unix epoch -> (year, month, day), proleptic Gregorian.
pub(crate) fn civil_from_days(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y as i32, m as u8, d as u8)
}

fn set_validity(params: &mut CertificateParams, from_days_ago: i64, valid_days: i64) -> Result<()> {
    let today = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before 1970")?
            .as_secs()
            / 86_400,
    )?;
    let (y1, m1, d1) = civil_from_days(today - from_days_ago);
    let (y2, m2, d2) = civil_from_days(today + valid_days);
    params.not_before = date_time_ymd(y1, m1, d1);
    params.not_after = date_time_ymd(y2, m2, d2);
    Ok(())
}

fn ca_params() -> Result<CertificateParams> {
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "CamBridge Local CA");
    dn.push(DnType::OrganizationName, "CamBridge");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.key_identifier_method = KeyIdMethod::Sha256;
    set_validity(&mut p, 1, 3650)?;
    Ok(p)
}

/// Write `contents` to `path` atomically (temp file in the same directory, fsync,
/// rename), so a crash mid-write can never leave a truncated certificate/key behind.
/// Private files are created owner-only from the start rather than chmodded after
/// the secret has already been written with default permissions.
fn atomic_write(path: &Path, contents: &str, private: bool) -> Result<()> {
    use std::io::Write;

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".to_owned());
    let tmp_path = path.with_file_name(format!(
        "{file_name}.tmp-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let write_result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut file = options
            .open(&tmp_path)
            .with_context(|| format!("create {}", tmp_path.display()))?;
        #[cfg(unix)]
        if private {
            // Covers a leftover temp file from a crashed run, which may have
            // been created with looser permissions.
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("restrict permissions of {}", tmp_path.display()))?;
        }
        file.write_all(contents.as_bytes())
            .with_context(|| format!("write {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", tmp_path.display()))?;
        drop(file);
        fs::rename(&tmp_path, path).with_context(|| format!("install {}", path.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

/// True when `cert_pem` parses, is currently valid, belongs to `key_pair`, and
/// (for a CA) has the CA basic constraint.
fn cert_matches_key(cert_pem: &str, key_pair: &KeyPair, expect_ca: bool) -> bool {
    let Ok((_, pem)) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes()) else {
        return false;
    };
    if pem.label != "CERTIFICATE" {
        return false;
    }
    let Ok((_, cert)) = x509_parser::parse_x509_certificate(&pem.contents) else {
        return false;
    };
    cert.validity().is_valid()
        && cert.public_key().raw == key_pair.public_key_der().as_slice()
        && (!expect_ca || cert.is_ca())
}

fn config_dir() -> Result<PathBuf> {
    let dir = dirs::config_dir()
        .context("cannot determine the user configuration directory")?
        .join("cambridge");
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

fn load_or_create_ca(dir: &Path) -> Result<(String, KeyPair)> {
    let cert_path = dir.join("ca.pem");
    let key_path = dir.join("ca-key.pem");

    if let (Ok(cert), Ok(key)) = (
        fs::read_to_string(&cert_path),
        fs::read_to_string(&key_path),
    ) {
        if let Ok(key_pair) = KeyPair::from_pem(&key) {
            // Only reuse a stored CA that actually matches its key and is still
            // valid; anything else (corruption, a mismatched pair left by an
            // interrupted write, an expired CA) is regenerated below.
            if cert_matches_key(&cert, &key_pair, true) {
                return Ok((cert, key_pair));
            }
        }
    }

    let key_pair = KeyPair::generate().context("generate CA key")?;
    let cert = ca_params()?
        .self_signed(&key_pair)
        .context("self-sign CA certificate")?;
    let _ = fs::remove_file(dir.join("server.pem")); // old leaf no longer chains to the new CA
    let _ = fs::remove_file(dir.join("server-ip.txt"));
    atomic_write(&cert_path, &cert.pem(), false)?;
    atomic_write(&key_path, &key_pair.serialize_pem(), true)?;
    Ok((cert.pem(), key_pair))
}

/// Folder the "Save CA" button and `--export-ca` use by default.
pub fn default_export_dir() -> PathBuf {
    dirs::download_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Write the CA certificate (public part only) to `dest_dir/cambridge-ca.crt`.
pub fn export_ca(dest_dir: &Path) -> Result<PathBuf> {
    let (pem, _key) = load_or_create_ca(&config_dir()?)?;
    fs::create_dir_all(dest_dir).with_context(|| format!("create {}", dest_dir.display()))?;
    let path = dest_dir.join("cambridge-ca.crt");
    atomic_write(&path, &pem, false)?;
    Ok(path)
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    atomic_write(path, contents, true)
}

/// Use a certificate you obtained yourself (e.g. Let's Encrypt for your own domain).
pub fn from_files(cert: &Path, key: &Path) -> Result<TlsMaterial> {
    Ok(TlsMaterial {
        server_cert_pem: fs::read_to_string(cert)
            .with_context(|| format!("read certificate {}", cert.display()))?,
        server_key_pem: fs::read_to_string(key)
            .with_context(|| format!("read private key {}", key.display()))?,
        ca_cert_pem: None,
    })
}

pub fn load_or_create(lan_ip: IpAddr) -> Result<TlsMaterial> {
    load_or_create_in(&config_dir()?, lan_ip)
}

fn load_or_create_in(dir: &Path, lan_ip: IpAddr) -> Result<TlsMaterial> {
    let (ca_cert_pem, ca_key) = load_or_create_ca(dir)?;

    let cert_path = dir.join("server.pem");
    let key_path = dir.join("server-key.pem");
    const CACHE_VERSION: &str = "2";
    let ip_path = dir.join("server-ip.txt");
    let cache_stamp = format!("{CACHE_VERSION}\n{lan_ip}");

    // Reuse the previous server certificate: browsers tie a "proceed anyway" exception to
    // the certificate, so a new one on every launch would bring the warning back each time.
    if let (Ok(cert), Ok(key), Ok(ip)) = (
        fs::read_to_string(&cert_path),
        fs::read_to_string(&key_path),
        fs::read_to_string(&ip_path),
    ) {
        let young = fs::metadata(&cert_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < Duration::from_secs(300 * 86_400));
        // A corrupt or mismatched cache entry must regenerate, not fail TLS
        // setup permanently: the leaf has to parse, be in validity, and
        // belong to the stored server key.
        let usable = KeyPair::from_pem(&key).is_ok_and(|kp| cert_matches_key(&cert, &kp, false));
        if young && ip == cache_stamp && usable {
            return Ok(TlsMaterial {
                server_cert_pem: cert,
                server_key_pem: key,
                ca_cert_pem: Some(ca_cert_pem),
            });
        }
    }

    // Same subject + key as the stored CA, so the leaf chains to the certificate on the phone.
    let ca_issuer = ca_params()?
        .self_signed(&ca_key)
        .context("rebuild CA issuer")?;

    let names = vec![
        lan_ip.to_string(),
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
    ];
    let mut params = CertificateParams::new(names).context("server certificate parameters")?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "CamBridge");
    params.distinguished_name = dn;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    params.key_identifier_method = KeyIdMethod::Sha256;
    set_validity(&mut params, 1, 365)?;

    let server_key = KeyPair::generate().context("generate server key")?;
    let server_cert = params
        .signed_by(&server_key, &ca_issuer, &ca_key)
        .context("sign server certificate")?;

    let material = TlsMaterial {
        server_cert_pem: server_cert.pem(),
        server_key_pem: server_key.serialize_pem(),
        ca_cert_pem: Some(ca_cert_pem),
    };
    match fs::remove_file(&ip_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("invalidate certificate cache"),
    }
    atomic_write(&cert_path, &material.server_cert_pem, false)?;
    write_private(&key_path, &material.server_key_pem)?;
    atomic_write(&ip_path, &cache_stamp, false)?;
    Ok(material)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_civil_from_days() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19723), (2024, 1, 1));
    }

    #[test]
    fn ca_and_leaf_are_reused_but_corruption_regenerates() {
        let dir = std::env::temp_dir().join(format!("cambridge-certs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // First creation writes a validated CA pair with an owner-only key.
        let (ca_pem, ca_key) = load_or_create_ca(&dir).unwrap();
        assert!(cert_matches_key(&ca_pem, &ca_key, true));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("ca-key.pem"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "CA key must not be group/world accessible");
        }

        // Leaf material is reused verbatim for the same IP.
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        let first = load_or_create_in(&dir, ip).unwrap();
        let second = load_or_create_in(&dir, ip).unwrap();
        assert_eq!(first.server_cert_pem, second.server_cert_pem);
        assert_eq!(first.server_key_pem, second.server_key_pem);

        // A corrupted cached leaf regenerates instead of being reused.
        fs::write(dir.join("server.pem"), "not a certificate").unwrap();
        let third = load_or_create_in(&dir, ip).unwrap();
        assert_ne!(third.server_cert_pem, first.server_cert_pem);
        let server_key = KeyPair::from_pem(&third.server_key_pem).unwrap();
        assert!(cert_matches_key(&third.server_cert_pem, &server_key, false));

        // A corrupted CA certificate regenerates the CA (and its leaf).
        fs::write(dir.join("ca.pem"), "garbage").unwrap();
        let (ca_pem2, ca_key2) = load_or_create_ca(&dir).unwrap();
        assert_ne!(ca_pem2, ca_pem);
        assert!(cert_matches_key(&ca_pem2, &ca_key2, true));

        let _ = fs::remove_dir_all(&dir);
    }
}
