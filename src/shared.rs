//! Types and channels shared between the egui front-end and the async/media back-end.
//!
//! The UI never blocks on the back-end: it only ever reads the latest value of a
//! `tokio::sync::watch` channel (`borrow`) and writes settings through another one.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use tokio::sync::{watch, Notify};

use crate::convert::Rotation;

/// Static configuration resolved at start-up.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub lan_ip: IpAddr,
    pub port: u16,
    pub device: String,
    /// Hostname to put in the URL/QR code (needed with a custom certificate).
    pub host: Option<String>,
    /// Custom `(certificate chain, private key)` PEM files.
    pub tls_files: Option<(PathBuf, PathBuf)>,
    /// Ephemeral pairing token required for WebSocket signaling.
    pub pairing_token: String,
}

impl AppConfig {
    pub fn base_url(&self) -> String {
        match &self.host {
            Some(host) => format!("https://{host}:{}", self.port),
            None => format!("https://{}", SocketAddr::new(self.lan_ip, self.port)),
        }
    }

    pub fn url(&self) -> String {
        format!("{}/?token={}", self.base_url(), self.pairing_token)
    }

    pub fn has_custom_tls(&self) -> bool {
        self.tls_files.is_some()
    }

    /// Plain-HTTP port that only serves the CA certificate download.
    pub fn ca_port(&self) -> u16 {
        if self.port == u16::MAX {
            self.port - 1
        } else {
            self.port + 1
        }
    }

    pub fn ca_https_url(&self) -> String {
        format!("{}/ca.crt", self.base_url())
    }

    pub fn ca_url(&self) -> String {
        format!(
            "http://{}/ca.crt",
            SocketAddr::new(self.lan_ip, self.ca_port())
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    WaitingForPhone,
    Connected,
    Streaming,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::WaitingForPhone => "Waiting for Phone",
            Status::Connected => "Connected",
            Status::Streaming => "Streaming",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Resolution {
    Hd720,
    Hd1080,
}

impl Resolution {
    pub const ALL: [Resolution; 2] = [Resolution::Hd720, Resolution::Hd1080];

    pub fn dims(self) -> (u32, u32) {
        match self {
            Resolution::Hd720 => (1280, 720),
            Resolution::Hd1080 => (1920, 1080),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Resolution::Hd720 => "1280x720 (720p)",
            Resolution::Hd1080 => "1920x1080 (1080p)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Orientation {
    Landscape,
    Portrait,
}

impl Orientation {
    pub const ALL: [Orientation; 2] = [Orientation::Landscape, Orientation::Portrait];

    pub fn label(self) -> &'static str {
        match self {
            Orientation::Landscape => "Landscape",
            Orientation::Portrait => "Portrait",
        }
    }
}

/// User-adjustable settings (UI -> back-end).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Settings {
    pub device_path: String,
    pub mirror: bool,
    pub flip_vertical: bool,
    pub rotation: Rotation,
    /// Shape of the virtual webcam picture (landscape 16:9 or portrait 9:16).
    pub orientation: Orientation,
    pub resolution: Resolution,
}

impl Settings {
    /// Virtual webcam frame size for the chosen resolution and orientation.
    pub fn output_dims(&self) -> (u32, u32) {
        let (w, h) = self.resolution.dims();
        match self.orientation {
            Orientation::Landscape => (w, h),
            Orientation::Portrait => (h, w),
        }
    }
}

/// State of the V4L2 loopback writer (back-end -> UI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputStatus {
    Idle,
    /// `note` explains a mismatch between the requested and the actual format.
    Active {
        path: String,
        width: u32,
        height: u32,
        note: Option<String>,
    },
    Unavailable {
        reason: String,
        needs_setup: bool,
    },
}

/// One RGBA8 preview frame for the GUI.
#[derive(Debug)]
pub struct PreviewFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Telemetry {
    pub fps: f32,
    pub kbps: f32,
    pub width: u32,
    pub height: u32,
}

/// State shared between the WebRTC tasks and the media thread.
#[derive(Debug, Default)]
pub struct Counters {
    /// Total RTP video payload bytes received (for bitrate telemetry).
    pub video_bytes: AtomicU64,
    pub received_video_units: AtomicU64,
    pub queue_drops: AtomicU64,
    pub rtp_sequence_gaps: AtomicU64,
    /// Set whenever the decoder needs a fresh key-frame (a PLI is then sent).
    pub want_keyframe: AtomicBool,
    /// Generation of the active peer, zero before the first promotion.
    pub generation: AtomicU64,
    pub peer_update: std::sync::Mutex<()>,
    /// Set by the UI; the media thread saves the next decoded frame as a PNG.
    pub screenshot: AtomicBool,
    /// Set by the UI: reopen the virtual webcam and request the configured format again.
    pub retry_output: AtomicBool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkState {
    pub lan_ip: IpAddr,
    pub note: Option<String>,
}

/// Back-end side of all channels.
#[derive(Clone)]
pub struct BackendHandles {
    pub status: Arc<watch::Sender<Status>>,
    pub preview: Arc<watch::Sender<Option<Arc<PreviewFrame>>>>,
    pub telemetry: Arc<watch::Sender<Telemetry>>,
    pub output: Arc<watch::Sender<OutputStatus>>,
    pub fatal: Arc<watch::Sender<Option<String>>>,
    pub screenshot: Arc<watch::Sender<Option<String>>>,
    pub network: Arc<watch::Sender<NetworkState>>,
    pub refresh_network: Arc<Notify>,
    /// Current pairing token (changes when the user rotates it).
    pub pairing_token: Arc<watch::Sender<String>>,
    /// UI requests a fresh pairing token (old QR codes stop working for new connections).
    pub rotate_token: Arc<Notify>,
    pub settings: watch::Receiver<Settings>,
    pub counters: Arc<Counters>,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

impl BackendHandles {
    /// Wake the egui event loop so it picks up the newest state.
    pub fn request_repaint(&self) {
        (self.repaint)();
    }
}

/// UI side of all channels.
pub struct UiHandles {
    pub status: watch::Receiver<Status>,
    pub preview: watch::Receiver<Option<Arc<PreviewFrame>>>,
    pub telemetry: watch::Receiver<Telemetry>,
    pub output: watch::Receiver<OutputStatus>,
    pub fatal: watch::Receiver<Option<String>>,
    pub screenshot: watch::Receiver<Option<String>>,
    pub network: watch::Receiver<NetworkState>,
    pub refresh_network: Arc<Notify>,
    pub pairing_token: watch::Receiver<String>,
    pub rotate_token: Arc<Notify>,
    pub counters: Arc<Counters>,
    pub settings: watch::Sender<Settings>,
}

pub fn channels(
    initial: Settings,
    initial_ip: IpAddr,
    initial_token: String,
    repaint: Arc<dyn Fn() + Send + Sync>,
) -> (BackendHandles, UiHandles) {
    let (status_tx, status_rx) = watch::channel(Status::WaitingForPhone);
    let (preview_tx, preview_rx) = watch::channel(None);
    let (telemetry_tx, telemetry_rx) = watch::channel(Telemetry::default());
    let (output_tx, output_rx) = watch::channel(OutputStatus::Idle);
    let (fatal_tx, fatal_rx) = watch::channel(None);
    let (shot_tx, shot_rx) = watch::channel(None);
    let (network_tx, network_rx) = watch::channel(NetworkState {
        lan_ip: initial_ip,
        note: None,
    });
    let refresh_network = Arc::new(Notify::new());
    let rotate_token = Arc::new(Notify::new());
    let (pairing_tx, pairing_rx) = watch::channel(initial_token);
    let counters = Arc::new(Counters::default());
    let (settings_tx, settings_rx) = watch::channel(initial);

    let backend = BackendHandles {
        status: Arc::new(status_tx),
        preview: Arc::new(preview_tx),
        telemetry: Arc::new(telemetry_tx),
        output: Arc::new(output_tx),
        fatal: Arc::new(fatal_tx),
        screenshot: Arc::new(shot_tx),
        network: Arc::new(network_tx),
        refresh_network: Arc::clone(&refresh_network),
        pairing_token: Arc::new(pairing_tx),
        rotate_token: Arc::clone(&rotate_token),
        settings: settings_rx,
        counters: Arc::clone(&counters),
        repaint,
    };
    let ui = UiHandles {
        status: status_rx,
        preview: preview_rx,
        telemetry: telemetry_rx,
        output: output_rx,
        fatal: fatal_rx,
        screenshot: shot_rx,
        network: network_rx,
        refresh_network,
        pairing_token: pairing_rx,
        rotate_token,
        counters,
        settings: settings_tx,
    };
    (backend, ui)
}
