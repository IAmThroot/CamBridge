//! CamBridge: use a phone as a low-latency webcam on Linux.
//!
//! The egui event loop owns the main thread; the Tokio runtime (HTTPS + WebRTC)
//! and the media thread (decode + V4L2) run in the background and talk to the UI
//! exclusively through `tokio::sync::watch` channels.

mod certs;
mod convert;
mod h264_rtp;
mod server;
mod shared;
mod tray;
mod ui;
mod v4l2_out;
mod webrtc_peer;

use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use eframe::egui;
use tracing_subscriber::EnvFilter;

use crate::shared::AppConfig;

const USAGE: &str = "\
CamBridge - phone as a Linux webcam

USAGE:
    cambridge [--port <PORT>] [--device </dev/videoN>]
    cambridge --host <NAME> --cert <FULLCHAIN.pem> --key <PRIVKEY.pem>
    cambridge --export-ca [DIR]

OPTIONS:
    --port <PORT>        HTTPS port for the phone web client (default 8443)
    --device <PATH>      v4l2loopback output device (default: the device labelled CamBridge, else /dev/video10; Linux only)
    --host <NAME>        Hostname for the URL/QR code (use with --cert/--key)
    --cert <FILE>        Trusted certificate chain for that hostname (PEM), e.g. Let's Encrypt
    --key <FILE>         Matching private key (PEM)
    --export-ca [DIR]    Write cambridge-ca.crt (default ~/Downloads) for installing on phones, then exit
    -h, --help           Show this help

Set RUST_LOG=debug for verbose logs.";

struct Args {
    port: u16,
    device: Option<String>,
    export_ca: Option<PathBuf>,
    host: Option<String>,
    tls_files: Option<(PathBuf, PathBuf)>,
}

fn parse_port(raw: &str) -> Result<u16> {
    raw.parse::<u16>()
        .ok()
        .filter(|&p| p >= 1)
        .context("--port must be a number between 1 and 65535")
}

fn parse_args() -> Result<Args> {
    let mut port = 8443u16;
    let mut device = None;
    let mut export_ca = None;
    let mut host = None;
    let mut cert = None;
    let mut key = None;
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                port = parse_port(&args.next().context("--port needs a value")?)?;
            }
            "--device" => device = Some(args.next().context("--device needs a value")?),
            "--host" => host = Some(args.next().context("--host needs a value")?),
            "--cert" => cert = Some(PathBuf::from(args.next().context("--cert needs a value")?)),
            "--key" => key = Some(PathBuf::from(args.next().context("--key needs a value")?)),
            "--export-ca" => {
                export_ca = Some(match args.next_if(|a| !a.starts_with('-')) {
                    Some(dir) => PathBuf::from(dir),
                    None => certs::default_export_dir(),
                });
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => bail!("unknown argument `{other}`\n\n{USAGE}"),
        }
    }
    let tls_files = match (cert, key) {
        (Some(c), Some(k)) => {
            if host.is_none() {
                bail!("--cert/--key need --host <name> so the QR code uses the certificate's hostname");
            }
            Some((c, k))
        }
        (None, None) => None,
        _ => bail!("--cert and --key must be given together"),
    };
    Ok(Args {
        port,
        device,
        export_ca,
        host,
        tls_files,
    })
}

/// OS-level single-instance lock. The held handle's lifetime is the lock;
/// the OS releases it if the process dies, so no stale-lock handling needed.
struct InstanceLock {
    #[allow(dead_code)]
    inner: InstanceInner,
}

enum InstanceInner {
    #[cfg(target_os = "linux")]
    #[allow(dead_code)] // held purely for the flock side effect
    File(std::fs::File),
    #[cfg(windows)]
    Handle(*mut std::ffi::c_void),
    #[cfg(not(any(target_os = "linux", windows)))]
    None,
}

#[cfg(windows)]
impl Drop for InstanceLock {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        if let InstanceInner::Handle(handle) = &self.inner {
            unsafe { CloseHandle(*handle) };
        }
    }
}

fn instance_lock_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("cambridge").join("instance.lock"))
}

#[cfg(target_os = "linux")]
fn acquire_single_instance() -> Result<Option<InstanceLock>> {
    use std::os::unix::io::AsRawFd;

    let Some(path) = instance_lock_path() else {
        return Ok(None);
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    // SAFETY: `file` owns the fd for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            bail!("CamBridge is already running");
        }
        return Err(error).context("lock the single-instance file");
    }
    Ok(Some(InstanceLock {
        inner: InstanceInner::File(file),
    }))
}

#[cfg(windows)]
fn acquire_single_instance() -> Result<Option<InstanceLock>> {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            attrs: *const c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
        fn LockFileEx(
            handle: *mut c_void,
            flags: u32,
            reserved: u32,
            bytes_to_lock_low: u32,
            bytes_to_lock_high: u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut c_void,
    }

    let Some(path) = instance_lock_path() else {
        return Ok(None);
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_ALWAYS: u32 = 4;
    // SAFETY: `wide` is NUL-terminated and outlives the call.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_ALWAYS,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == -1isize as *mut c_void {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("open {}", path.display()));
    }
    let mut overlapped = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    // SAFETY: `handle` is a valid file handle and `overlapped` outlives the call.
    let locked = unsafe {
        LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped as *mut Overlapped as *mut c_void,
        )
    };
    if locked == 0 {
        let error = unsafe { GetLastError() };
        unsafe { CloseHandle(handle) };
        // ERROR_LOCK_VIOLATION
        if error == 33 {
            bail!("CamBridge is already running");
        }
        bail!("could not lock the single-instance file (error {error})");
    }
    Ok(Some(InstanceLock {
        inner: InstanceInner::Handle(handle),
    }))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn acquire_single_instance() -> Result<Option<InstanceLock>> {
    let _ = InstanceInner::None;
    Ok(None)
}

/// Print panics and append them (with a backtrace) to `crash.log` in the config folder.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let report = format!(
            "[unix time {secs}] CamBridge panic in thread '{}': {info}\n{}\n",
            thread.name().unwrap_or("unnamed"),
            std::backtrace::Backtrace::force_capture()
        );
        eprintln!("{report}");
        if let Some(dir) = dirs::config_dir().map(|d| d.join("cambridge")) {
            let _ = std::fs::create_dir_all(&dir);
            // Keep crash.log bounded: rotate once past ~1 MB.
            let log_path = dir.join("crash.log");
            if std::fs::metadata(&log_path).is_ok_and(|m| m.len() > 1_000_000) {
                let _ = std::fs::rename(&log_path, dir.join("crash.log.1"));
            }
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)
            {
                use std::io::Write;
                let _ = file.write_all(report.as_bytes());
            }
        }
    }));
}

fn main() -> Result<()> {
    install_panic_hook();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            EnvFilter::new(
                "info,webrtc=warn,webrtc_ice=warn,webrtc_mdns=warn,webrtc_dtls=warn,webrtc_sctp=warn,webrtc_srtp=warn",
            )
        }))
        .init();

    let args = parse_args()?;
    if let Some(dir) = &args.export_ca {
        let path = certs::export_ca(dir)?;
        println!("CA certificate written to {}", path.display());
        println!("Send it to your phone and follow INSTALL-CA.md (Android and iOS steps).");
        return Ok(());
    }
    // Held until the GUI exits: a second instance would fight over the HTTPS
    // port, certificate files, and the virtual camera device.
    let _instance_lock = acquire_single_instance()?;
    let device = args.device.unwrap_or_else(|| {
        v4l2_out::find_cambridge_device().unwrap_or_else(|| {
            if cfg!(target_os = "linux") {
                "/dev/video10".to_owned()
            } else {
                String::new()
            }
        })
    });
    let port = args.port;
    let (host, tls_files) = (args.host, args.tls_files);
    let lan_ip = local_ip_address::local_ip()
        .context("could not detect the LAN IP address (are you connected to a network?)")?;
    let mut token = [0u8; 32];
    rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut token)
        .map_err(|_| anyhow!("could not generate the pairing token"))?;
    let pairing_token = token.iter().map(|byte| format!("{byte:02x}")).collect();
    let cfg = AppConfig {
        lan_ip,
        port,
        device,
        host,
        tls_files,
        pairing_token,
    };

    tray::ensure_desktop_icon();

    let icon =
        eframe::icon_data::from_png_bytes(include_bytes!("../assets/icons/cambridge-window.png"))
            .context("could not decode the CamBridge window icon")?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("CamBridge")
            .with_app_id("cambridge")
            .with_icon(icon)
            .with_inner_size([1240.0, 760.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };

    eframe::run_native(
        "CamBridge",
        options,
        Box::new(move |cc| Ok(Box::new(ui::CamBridgeApp::new(cc, cfg)?))),
    )
    .map_err(|e| anyhow!("GUI error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_parser_rejects_zero_and_accepts_valid_range() {
        assert!(parse_port("0").is_err());
        assert!(parse_port("65536").is_err());
        assert_eq!(parse_port("1").unwrap(), 1);
        assert_eq!(parse_port("8443").unwrap(), 8443);
        assert_eq!(parse_port("65535").unwrap(), 65535);
    }
}
