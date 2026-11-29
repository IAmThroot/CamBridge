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

/// Owner-only permissions where the platform supports them.
fn restrict_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restrict permissions of {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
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
            return Ok((cert, key_pair));
        }
    }

    let key_pair = KeyPair::generate().context("generate CA key")?;
    let cert = ca_params()?
        .self_signed(&key_pair)
        .context("self-sign CA certificate")?;
    let _ = fs::remove_file(dir.join("server.pem")); // old leaf no longer chains to the new CA
    fs::write(&cert_path, cert.pem()).with_context(|| format!("write {}", cert_path.display()))?;
    fs::write(&key_path, key_pair.serialize_pem())
        .with_context(|| format!("write {}", key_path.display()))?;
    restrict_permissions(&key_path)?;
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
    fs::write(&path, pem).with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    fs::write(path, contents).with_context(|| format!("write {}", path.display()))?;
    restrict_permissions(path)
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
    let dir = config_dir()?;
    let (ca_cert_pem, ca_key) = load_or_create_ca(&dir)?;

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
        if young && ip == cache_stamp {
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
    fs::write(&cert_path, &material.server_cert_pem)
        .with_context(|| format!("write {}", cert_path.display()))?;
    write_private(&key_path, &material.server_key_pem)?;
    fs::write(&ip_path, cache_stamp).with_context(|| format!("write {}", ip_path.display()))?;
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
}
