//! WebRTC peer connection handling and the H.264 decode / convert / output pipeline.
//!
//! Data flow:
//!   phone --RTP/H.264--> `video_loop` (depacketise -> access units)
//!        --bounded std channel--> media thread (OpenH264 decode)
//!        --> RGBA preview (watch channel -> egui) + YUYV (-> /dev/videoN)

use std::io::BufWriter;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use bytes::Bytes;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::{APIBuilder, API};
use webrtc::ice::network_type::NetworkType;
use webrtc::ice::udp_network::{EphemeralUDP, UDPNetwork};
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::track::track_remote::TrackRemote;

use crate::certs::civil_from_days;
use crate::convert::{i420_to_rgba, I420Frame, Transform};
use crate::h264_rtp::{Assembler, Reorder};
use crate::shared::{BackendHandles, OutputStatus, PreviewFrame, Settings, Status, Telemetry};
use crate::v4l2_out::{V4l2Error, V4l2Writer};

/// UDP port range used for WebRTC media (open this in your firewall).
pub const UDP_PORT_MIN: u16 = 50000;
pub const UDP_PORT_MAX: u16 = 50100;

// H.264 Level 4.0 covers 1920x1080 at 30 fps in either orientation.
const H264_RECEIVE_LEVEL: u8 = 40;
const H264_PROFILES: [(u8, &str); 3] = [(102, "42e0"), (103, "4d00"), (104, "640c")];

/// webrtc-rs 0.11 retains the offerer's fmtp when matching codecs. Advertise our own
/// receive level in the answer while keeping the negotiated payload type and profile.
fn set_h264_receive_level(codec: &mut RTCRtpCodecParameters) {
    if !codec
        .capability
        .mime_type
        .eq_ignore_ascii_case(MIME_TYPE_H264)
    {
        return;
    }
    let fmtp = &codec.capability.sdp_fmtp_line;
    let param = |name: &str| {
        fmtp.split(';')
            .filter_map(|p| p.trim().split_once('='))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    };
    if param("packetization-mode") != Some("1") {
        return;
    }
    let Some(id) = param("profile-level-id") else {
        return;
    };
    if id.len() != 6 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let profile = &id[..4];
    if !H264_PROFILES
        .iter()
        .any(|(_, supported)| profile.eq_ignore_ascii_case(supported))
    {
        return;
    }
    let asymmetric = param("level-asymmetry-allowed") == Some("1");
    let offered_level = u8::from_str_radix(&id[4..], 16).expect("validated hexadecimal level");
    let level = if asymmetric {
        H264_RECEIVE_LEVEL
    } else {
        offered_level.min(H264_RECEIVE_LEVEL)
    };
    codec.capability.sdp_fmtp_line = format!(
        "level-asymmetry-allowed={};packetization-mode=1;profile-level-id={profile}{level:02x}",
        u8::from(asymmetric)
    );
}

pub struct VideoUnit {
    generation: u64,
    data: Bytes,
}

pub struct Peer {
    pub pc: Arc<RTCPeerConnection>,
    pub connection: tokio::sync::watch::Receiver<RTCPeerConnectionState>,
    generation: u64,
}

/// Creates a peer connection for every phone that connects.
pub struct PeerFactory {
    lan_ip: std::sync::RwLock<IpAddr>,
    frames: SyncSender<VideoUnit>,
    next_generation: std::sync::atomic::AtomicU64,
    h: BackendHandles,
    shutdown: CancellationToken,
    /// Last-built `API` keyed by the LAN IP it was configured for. Building a
    /// MediaEngine/interceptor registry per offer is wasteful; the only
    /// per-IP part is the NAT-1:1 candidate address.
    api_cache: std::sync::Mutex<Option<(IpAddr, Arc<API>)>>,
}

impl PeerFactory {
    pub fn new(
        lan_ip: IpAddr,
        frames: SyncSender<VideoUnit>,
        h: BackendHandles,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            lan_ip: std::sync::RwLock::new(lan_ip),
            frames,
            next_generation: Default::default(),
            h,
            shutdown,
            api_cache: std::sync::Mutex::new(None),
        })
    }

    pub fn set_lan_ip(&self, lan_ip: IpAddr) {
        *self.lan_ip.write().unwrap_or_else(|e| e.into_inner()) = lan_ip;
    }

    fn build_api(&self) -> Result<Arc<API>> {
        let lan_ip = *self.lan_ip.read().unwrap_or_else(|e| e.into_inner());
        {
            let cache = self.api_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_ip, api)) = &*cache {
                if *cached_ip == lan_ip {
                    return Ok(Arc::clone(api));
                }
            }
        }

        let mut media = MediaEngine::default();

        let video_feedback = vec![
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: "pli".to_owned(),
            },
        ];
        // Constrained-baseline, main and high profiles, all packetization-mode=1.
        for (payload_type, profile) in H264_PROFILES {
            media
                .register_codec(
                    RTCRtpCodecParameters {
                        capability: RTCRtpCodecCapability {
                            mime_type: MIME_TYPE_H264.to_owned(),
                            clock_rate: 90_000,
                            channels: 0,
                            sdp_fmtp_line: format!(
                                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile}{H264_RECEIVE_LEVEL:02x}"
                            ),
                            rtcp_feedback: video_feedback.clone(),
                        },
                        payload_type,
                        ..Default::default()
                    },
                    RTPCodecType::Video,
                )
                .context("register H.264 codec")?;
        }

        let registry = register_default_interceptors(Registry::new(), &mut media)
            .context("register interceptors")?;

        let mut settings = SettingEngine::default();
        settings.set_nat_1to1_ips(vec![lan_ip.to_string()], RTCIceCandidateType::Host);
        settings.set_network_types(vec![NetworkType::Udp4]);
        settings.set_udp_network(UDPNetwork::Ephemeral(
            EphemeralUDP::new(UDP_PORT_MIN, UDP_PORT_MAX).context("invalid UDP port range")?,
        ));

        let api = Arc::new(
            APIBuilder::new()
                .with_media_engine(media)
                .with_interceptor_registry(registry)
                .with_setting_engine(settings)
                .build(),
        );
        *self.api_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((lan_ip, Arc::clone(&api)));
        Ok(api)
    }

    pub fn activate(&self, peer: &Peer) -> bool {
        let _guard = self
            .h
            .counters
            .peer_update
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if peer.pc.connection_state() != RTCPeerConnectionState::Connected {
            return false;
        }
        self.h
            .counters
            .generation
            .store(peer.generation, Ordering::SeqCst);
        self.h.counters.want_keyframe.store(true, Ordering::SeqCst);
        self.h.preview.send_replace(None);
        self.h.status.send_replace(Status::Connected);
        self.h.request_repaint();
        true
    }

    fn set_status(&self, generation: u64, status: Status) {
        let _guard = self
            .h
            .counters
            .peer_update
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.h.counters.generation.load(Ordering::SeqCst) == generation {
            self.h.status.send_replace(status);
            self.h.request_repaint();
        }
    }

    /// Handle an SDP offer from the phone and return the peer plus the SDP answer.
    /// ICE is non-trickle: the answer already contains all server candidates.
    pub async fn accept_offer(self: &Arc<Self>, offer_sdp: String) -> Result<(Peer, String)> {
        let offer = RTCSessionDescription::offer(offer_sdp).context("parse SDP offer")?;
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;

        let api = self.build_api()?;
        let pc = Arc::new(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .context("create peer connection")?,
        );

        let (states, connection) = tokio::sync::watch::channel(RTCPeerConnectionState::New);
        let this = Arc::clone(self);
        pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
            let this = Arc::clone(&this);
            let states = states.clone();
            Box::pin(async move {
                info!("peer connection state: {state}");
                match state {
                    RTCPeerConnectionState::Connected => {
                        this.set_status(generation, Status::Connected)
                    }
                    // `Disconnected` is transient in WebRTC (ICE may recover on
                    // its own); only terminal states reset the UI status. If
                    // frames stop arriving, the pipeline's stale-frame path
                    // downgrades Streaming -> Connected on its own.
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        this.set_status(generation, Status::WaitingForPhone)
                    }
                    _ => {}
                }
                states.send_replace(state);
            })
        }));

        let this = Arc::clone(self);
        let weak_pc = Arc::downgrade(&pc);
        pc.on_track(Box::new(move |track, _receiver, _transceiver| {
            let this = Arc::clone(&this);
            let weak_pc = Weak::clone(&weak_pc);
            Box::pin(async move {
                info!("remote {} track started", track.kind());
                if track.kind() == RTPCodecType::Video {
                    tokio::spawn(video_loop(this, weak_pc, track, generation));
                }
            })
        }));

        let answer = async {
            pc.set_remote_description(offer)
                .await
                .context("set remote description")?;
            for transceiver in pc.get_transceivers().await {
                if transceiver.kind() == RTPCodecType::Video {
                    let mut codecs = transceiver.receiver().await.get_parameters().await.codecs;
                    codecs.iter_mut().for_each(set_h264_receive_level);
                    transceiver.set_codec_preferences(codecs).await?;
                }
            }
            let answer = pc.create_answer(None).await.context("create answer")?;
            let mut gathered = pc.gathering_complete_promise().await;
            pc.set_local_description(answer)
                .await
                .context("set local description")?;
            if tokio::time::timeout(Duration::from_secs(5), gathered.recv())
                .await
                .is_err()
            {
                warn!("ICE gathering did not complete within 5s; the answer may be missing candidates");
            }
            let local = pc
                .local_description()
                .await
                .context("no local description after ICE gathering")?;
            Ok(local.sdp)
        }
        .await;
        match answer {
            Ok(sdp) => Ok((
                Peer {
                    pc,
                    connection,
                    generation,
                },
                sdp,
            )),
            Err(error) => {
                let _ = pc.close().await;
                Err(error)
            }
        }
    }
}

/// Depacketises H.264 RTP into Annex-B access units and feeds the media thread.
async fn video_loop(
    this: Arc<PeerFactory>,
    pc: Weak<RTCPeerConnection>,
    track: Arc<TrackRemote>,
    generation: u64,
) {
    let counters = Arc::clone(&this.h.counters);
    let media_ssrc = track.ssrc();

    // Retry while waiting for video. Healthy streams only need PLIs when loss is detected.
    let status = Arc::clone(&this.h.status);
    let recovery = Arc::new(tokio::sync::Notify::new());
    // A PLI's sender SSRC should be our own; derive a stable non-zero value
    // from the media SSRC instead of sending the nonstandard 0.
    let sender_ssrc = (media_ssrc ^ 0x9e37_79b9).max(1);
    let pli_pc = pc.clone();
    let pli_shutdown = this.shutdown.clone();
    let pli_task = tokio::spawn({
        let recovery = Arc::clone(&recovery);
        let counters = Arc::clone(&counters);
        async move {
            let mut tick = tokio::time::interval(Duration::from_millis(500));

            let mut last_request: Option<Instant> = None;
            loop {
                tokio::select! {
                    _ = pli_shutdown.cancelled() => break,
                    _ = tick.tick() => {},
                    _ = recovery.notified() => {},
                }
                if last_request.is_some_and(|t| t.elapsed() < Duration::from_millis(450)) {
                    continue;
                }
                let active = counters.generation.load(Ordering::SeqCst);
                if active > generation {
                    break;
                }
                if active != generation {
                    continue;
                }
                // `want_keyframe` is re-stored by the receive loop after every
                // packet processed while recovery is outstanding, so a lost or
                // ignored PLI is retried on a later tick until a complete IDR
                // clears the assembler's recovery state.
                let wanted = counters.want_keyframe.swap(false, Ordering::SeqCst);
                if wanted || *status.borrow() == Status::Connected {
                    let Some(pc) = pli_pc.upgrade() else { break };
                    let pli = PictureLossIndication {
                        sender_ssrc,
                        media_ssrc,
                    };
                    last_request = Some(Instant::now());
                    if pc.write_rtcp(&[Box::new(pli)]).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut reorder = Reorder::default();
    let mut assembler = Assembler::default();
    let read = track.read_rtp();
    tokio::pin!(read);
    let mut last_pc_check = Instant::now();
    'receive: loop {
        // Periodically abandon a dead peer even when no packets are arriving:
        // without this a silently failed connection would leave this task (and
        // the PLI task) waiting on `read_rtp()` forever.
        if last_pc_check.elapsed() >= Duration::from_secs(1) {
            last_pc_check = Instant::now();
            match pc.upgrade() {
                Some(pc)
                    if matches!(
                        pc.connection_state(),
                        RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                    ) =>
                {
                    break 'receive;
                }
                Some(_) => {}
                None => break 'receive,
            }
        }
        // Keep the pending read alive if a reorder deadline expires first, and
        // wake at least once a second for the peer-state check above.
        let wake = Instant::now() + Duration::from_secs(1);
        let deadline = reorder.deadline().map(|d| d.min(wake)).unwrap_or(wake);
        let incoming = tokio::select! {
            _ = this.shutdown.cancelled() => break 'receive,
            result = &mut read => Some(result),
            _ = tokio::time::sleep_until(deadline.into()) => None,
        };
        let now = Instant::now();
        if let Some(result) = incoming {
            let Ok((packet, _)) = result else { break };
            read.as_mut().set(track.read_rtp());
            let active = counters.generation.load(Ordering::SeqCst);
            if active > generation {
                break;
            }
            if active != generation {
                continue;
            }
            counters
                .video_bytes
                .fetch_add(packet.payload.len() as u64, Ordering::Relaxed);
            reorder.push(packet, now);
        }
        while let Some((packet, gap)) = reorder.pop(now) {
            if gap {
                counters.rtp_sequence_gaps.fetch_add(1, Ordering::Relaxed);
            }
            let already_recovering = assembler.need_keyframe;
            let unit = assembler.push(&packet, gap);
            if assembler.need_keyframe {
                counters.want_keyframe.store(true, Ordering::SeqCst);
            }
            if assembler.need_keyframe && !already_recovering {
                recovery.notify_one();
            }
            let Some(data) = unit else { continue };
            counters
                .received_video_units
                .fetch_add(1, Ordering::Relaxed);
            match this.frames.try_send(VideoUnit { generation, data }) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    counters.queue_drops.fetch_add(1, Ordering::Relaxed);
                    assembler.need_keyframe = true;
                    counters.want_keyframe.store(true, Ordering::SeqCst);
                    recovery.notify_one();
                }
                Err(TrySendError::Disconnected(_)) => break 'receive,
            }
        }
    }
    pli_task.abort();
    debug!("video loop finished");
}

// ---------------------------------------------------------------------------
// Media thread: decode -> preview + V4L2
// ---------------------------------------------------------------------------

/// Spawn the dedicated decode/convert/output thread.
pub fn spawn_pipeline(
    rx: Receiver<VideoUnit>,
    h: BackendHandles,
    shutdown: CancellationToken,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("cambridge-media".to_owned())
        .spawn(move || {
            // A panic (or a fatal-looking error such as decoder init) in the
            // decode/convert/V4L2 code must not take the whole app (or the
            // phone connection) down: log it, release the camera device and
            // start over. Only *consecutive quick* failures exhaust the
            // restart budget — a run that stayed up for a minute proves the
            // pipeline can work, so its budget resets.
            let mut restarts = 0u32;
            loop {
                let started = Instant::now();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_pipeline(&rx, &h, &shutdown)
                }));
                if shutdown.is_cancelled() {
                    break;
                }
                if started.elapsed() >= Duration::from_secs(60) {
                    restarts = 0;
                }
                match outcome {
                    Ok(Ok(())) => break,
                    Ok(Err(e)) => {
                        restarts += 1;
                        warn!("media pipeline stopped (restart {restarts}): {e:#}");
                        if restarts > 5 {
                            h.fatal.send_replace(Some(format!("{e:#}")));
                            h.request_repaint();
                            break;
                        }
                    }
                    Err(_) => {
                        restarts += 1;
                        warn!("media pipeline panicked (restart {restarts}); details are in crash.log");
                        if restarts > 5 {
                            h.fatal.send_replace(Some(
                                "The media pipeline crashed repeatedly. See crash.log in the CamBridge config folder."
                                    .to_owned(),
                            ));
                            h.request_repaint();
                            break;
                        }
                    }
                }
                h.output.send_replace(OutputStatus::Idle);
                h.request_repaint();
                thread::sleep(Duration::from_secs(1));
            }
        })
}

#[derive(Default)]
struct Buffers {
    yuyv: Vec<u8>,
    rgba: Vec<u8>,
}

struct Meter {
    profile_since: Instant,
    units_base: u64,
    profile_bytes_base: u64,
    drops_base: u64,
    gaps_base: u64,
    decode_errors: u32,
    no_picture: u32,
    processed: u32,
    decode_calls: u32,
    decode_time: Duration,
    process_time: Duration,
    since: Instant,
    frames: u32,
    bytes_base: u64,
    width: u32,
    height: u32,
}

impl Meter {
    fn new(h: &BackendHandles) -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            profile_since: Instant::now(),
            profile_bytes_base: h.counters.video_bytes.load(Ordering::Relaxed),
            units_base: h.counters.received_video_units.load(Ordering::Relaxed),
            gaps_base: h.counters.rtp_sequence_gaps.load(Ordering::Relaxed),
            decode_errors: 0,
            no_picture: 0,
            drops_base: h.counters.queue_drops.load(Ordering::Relaxed),
            processed: 0,
            decode_calls: 0,
            decode_time: Duration::ZERO,
            process_time: Duration::ZERO,
            bytes_base: h.counters.video_bytes.load(Ordering::Relaxed),
            width: 0,
            height: 0,
        }
    }

    fn frame(&mut self, width: usize, height: usize) {
        self.frames += 1;
        self.width = width as u32;
        self.height = height as u32;
    }

    fn tick(&mut self, h: &BackendHandles) {
        let elapsed = self.since.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let secs = elapsed.as_secs_f32();
        let window = self.profile_since.elapsed().as_secs_f32();
        if window >= 5.0 {
            let units = h.counters.received_video_units.load(Ordering::Relaxed);
            let drops = h.counters.queue_drops.load(Ordering::Relaxed);
            let bytes = h.counters.video_bytes.load(Ordering::Relaxed);
            let received = units - self.units_base;
            let gaps = h.counters.rtp_sequence_gaps.load(Ordering::Relaxed);
            if received > 0 || self.decode_calls > 0 || bytes != self.profile_bytes_base {
                info!(
                    "video performance: {:.1} complete AU/s, {:.2} Mbit/s received, {:.1} decoded fps, {} queue drops, {:.1} ms/decode, {:.1} ms/output+preview, {} RTP sequence gaps, {} decode errors, {} units without a picture",
                    received as f32 / window, (bytes - self.profile_bytes_base) as f32 * 8.0 / window / 1e6, self.processed as f32 / window,
                    drops - self.drops_base,
                    self.decode_time.as_secs_f32() * 1000.0 / self.decode_calls.max(1) as f32,
                    self.process_time.as_secs_f32() * 1000.0 / self.processed.max(1) as f32,
                    gaps - self.gaps_base, self.decode_errors, self.no_picture,
                );
            }
            self.profile_since = Instant::now();
            self.units_base = units;
            self.profile_bytes_base = bytes;
            self.drops_base = drops;
            self.gaps_base = gaps;
            self.decode_errors = 0;
            self.no_picture = 0;
            self.processed = 0;
            self.decode_calls = 0;
            self.decode_time = Duration::ZERO;
            self.process_time = Duration::ZERO;
        }
        let bytes = h.counters.video_bytes.load(Ordering::Relaxed);
        let kbps = bytes.saturating_sub(self.bytes_base) as f32 * 8.0 / 1000.0 / secs;
        h.telemetry.send_replace(Telemetry {
            fps: self.frames as f32 / secs,
            kbps,
            width: self.width,
            height: self.height,
        });
        h.request_repaint();
        self.since = Instant::now();
        self.frames = 0;
        self.bytes_base = bytes;
    }
}

/// Owns the (re)openable V4L2 writer and reports its status to the UI.
struct OutputManager {
    writer: Option<V4l2Writer>,
    key: Option<(String, u32, u32)>,
    last_attempt: Option<Instant>,
    unsupported: bool,
}

impl OutputManager {
    fn new() -> Self {
        Self {
            writer: None,
            key: None,
            last_attempt: None,
            unsupported: false,
        }
    }

    fn publish(h: &BackendHandles, status: OutputStatus) {
        let changed = h.output.send_if_modified(|current| {
            if *current == status {
                false
            } else {
                *current = status;
                true
            }
        });
        if changed {
            h.request_repaint();
        }
    }

    /// Size of the frames really sent to the virtual webcam (the driver may differ from the request).
    fn frame_dims(&self, settings: &Settings) -> (u32, u32) {
        match &self.writer {
            Some(writer) => (writer.width(), writer.height()),
            None => settings.output_dims(),
        }
    }

    fn open_writer(path: &str, width: u32, height: u32) -> Result<V4l2Writer, V4l2Error> {
        let mut writer = V4l2Writer::open(path, width, height)?;
        writer.write_black()?;
        Ok(writer)
    }

    fn activate(
        &mut self,
        h: &BackendHandles,
        path: &str,
        writer: V4l2Writer,
        note: Option<String>,
    ) {
        info!(
            "virtual webcam {path} ready ({}x{})",
            writer.width(),
            writer.height()
        );
        Self::publish(
            h,
            OutputStatus::Active {
                path: path.to_owned(),
                width: writer.width(),
                height: writer.height(),
                note,
            },
        );
        self.writer = Some(writer);
    }

    fn ensure(&mut self, settings: &Settings, h: &BackendHandles) {
        let (w, hgt) = settings.output_dims();
        let want = (settings.device_path.clone(), w, hgt);
        let forced = h.counters.retry_output.swap(false, Ordering::SeqCst);
        let changed = forced || self.key.as_ref() != Some(&want);
        if !changed {
            if self.writer.is_some() || self.unsupported {
                return;
            }
            if self
                .last_attempt
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
            {
                return;
            }
        }
        self.unsupported = false;
        self.last_attempt = Some(Instant::now());

        let old_path = self.key.as_ref().map(|key| key.0.clone());
        let old_dims = self
            .writer
            .as_ref()
            .map(|writer| (writer.width(), writer.height()));
        // `key` tracks the last attempted configuration: after a failed switch
        // that restores the old device, keeping `want` here prevents a retry
        // on every frame (the note tells the user to press Retry when ready).
        self.key = Some(want);
        let path = settings.device_path.as_str();

        // v4l2loopback keeps its current format while another app is using the camera.
        let mismatch_note = |writer: &V4l2Writer| {
            ((writer.width(), writer.height()) != (w, hgt)).then(|| {
                format!(
                    "The driver kept {}x{} because another app is using the camera. Close that app (or restart it), then press Retry format change.",
                    writer.width(),
                    writer.height()
                )
            })
        };

        // Switching to a different device: open the new device while the old
        // one stays live, so a bad path cannot kill a working camera.
        let path_changed = old_dims.is_some() && old_path.as_deref() != Some(path);
        if path_changed {
            if let Ok(writer) = Self::open_writer(path, w, hgt) {
                let note = mismatch_note(&writer);
                self.activate(h, path, writer, note);
                return;
            }
            // The new device could not be opened alongside the old writer
            // (e.g. the Windows publisher mutex our own writer holds). Close
            // the old writer and retry once before giving up on the switch.
            self.writer = None;
            match Self::open_writer(path, w, hgt) {
                Ok(writer) => {
                    let note = mismatch_note(&writer);
                    self.activate(h, path, writer, note);
                    return;
                }
                Err(e) => {
                    debug!("virtual webcam unavailable: {e}");
                    if let (Some(oldp), Some((pw, ph))) = (old_path.clone(), old_dims) {
                        if let Ok(writer) = Self::open_writer(&oldp, pw, ph) {
                            let note = Some(format!(
                                "Could not switch to {path} {w}x{hgt}: {e}. Still sending {pw}x{ph} on {oldp}."
                            ));
                            self.activate(h, &oldp, writer, note);
                            return;
                        }
                    }
                    self.unsupported = e.is_unsupported();
                    Self::publish(
                        h,
                        OutputStatus::Unavailable {
                            reason: e.to_string(),
                            needs_setup: e.needs_setup(),
                        },
                    );
                    return;
                }
            }
        }

        // Same device: a live format change has to close the current handle
        // first. Remember what was running so it can be restored if the
        // driver refuses the new format.
        let previous = if changed {
            self.writer
                .take()
                .map(|writer| (writer.width(), writer.height()))
        } else {
            None
        };

        match Self::open_writer(path, w, hgt) {
            Ok(writer) => {
                let note = mismatch_note(&writer);
                self.activate(h, path, writer, note);
            }
            Err(e) => {
                debug!("virtual webcam unavailable: {e}");
                if let Some((pw, ph)) = previous {
                    if let Ok(writer) = Self::open_writer(path, pw, ph) {
                        let note = Some(format!(
                            "Could not switch to {w}x{hgt}: {e}. Still sending {pw}x{ph}. Close the app using the camera, then press Retry format change."
                        ));
                        self.activate(h, path, writer, note);
                        return;
                    }
                }
                self.unsupported = e.is_unsupported();
                Self::publish(
                    h,
                    OutputStatus::Unavailable {
                        reason: e.to_string(),
                        needs_setup: e.needs_setup(),
                    },
                );
            }
        }
    }

    /// Black frame so consumer apps keep seeing a live camera while no phone streams.
    fn keep_alive(&mut self, h: &BackendHandles) {
        let Some(writer) = self.writer.as_mut() else {
            return;
        };
        if let Err(e) = writer.write_black() {
            warn!("{e}");
            self.writer = None;
            Self::publish(
                h,
                OutputStatus::Unavailable {
                    reason: e.to_string(),
                    needs_setup: false,
                },
            );
        }
    }

    fn write(
        &mut self,
        frame: &I420Frame,
        transform: Transform,
        buf: &mut Vec<u8>,
        h: &BackendHandles,
    ) -> bool {
        let Some(writer) = self.writer.as_mut() else {
            return false;
        };
        #[cfg(target_os = "linux")]
        crate::convert::i420_to_yuyv(
            frame,
            writer.width() as usize,
            writer.height() as usize,
            transform,
            buf,
        );
        #[cfg(windows)]
        crate::convert::i420_to_bgr24_bottom_up(
            frame,
            writer.width() as usize,
            writer.height() as usize,
            transform,
            buf,
        );
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = (frame, transform, buf);
        if let Err(e) = writer.write_frame(buf) {
            warn!("{e}");
            self.writer = None;
            Self::publish(
                h,
                OutputStatus::Unavailable {
                    reason: e.to_string(),
                    needs_setup: false,
                },
            );
            return false;
        }
        true
    }
}

fn handle_frame(
    frame: &I420Frame,
    settings: &Settings,
    out: &mut OutputManager,
    bufs: &mut Buffers,
    h: &BackendHandles,
) {
    let transform = Transform {
        mirror: settings.mirror,
        flip_v: settings.flip_vertical,
        rotation: settings.rotation,
    };

    // Virtual webcam first: lowest latency for the consumer apps.
    let wrote = out.write(frame, transform, &mut bufs.yuyv, h);

    // Bound the preview upload in portrait as well as landscape.
    // The preview shows exactly what viewers receive: same shape and crop as the virtual webcam.
    let (dw, dh) = out.frame_dims(settings);
    let longest = dw.max(dh) as usize;
    let preview_side = |side: u32| ((side as usize * longest.min(960) / longest) & !1).max(2);
    let (pw, ph) = (preview_side(dw), preview_side(dh));
    #[cfg(windows)]
    if wrote && !bufs.yuyv.is_empty() {
        crate::convert::bgr24_bottom_up_to_rgba(
            &bufs.yuyv,
            dw as usize,
            dh as usize,
            pw,
            ph,
            &mut bufs.rgba,
        );
    } else {
        i420_to_rgba(frame, pw, ph, transform, &mut bufs.rgba);
    }
    #[cfg(not(windows))]
    {
        let _ = wrote;
        i420_to_rgba(frame, pw, ph, transform, &mut bufs.rgba);
    }
    let prev = h.preview.send_replace(Some(Arc::new(PreviewFrame {
        width: pw,
        height: ph,
        rgba: std::mem::take(&mut bufs.rgba),
    })));
    if let Some(old) = prev {
        if let Ok(frame) = Arc::try_unwrap(old) {
            bufs.rgba = frame.rgba;
        }
    }
    h.request_repaint();

    if h.counters.screenshot.swap(false, Ordering::SeqCst) {
        take_screenshot(frame, transform, h);
    }
}

/// UTC timestamp for file names (`YYYYMMDD-HHMMSS`).
fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn save_png(rgba: &[u8], width: usize, height: usize) -> Result<PathBuf> {
    let dir = dirs::picture_dir().unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;

    // Reserve the filename atomically with create_new: screenshots run on
    // detached threads, and a check-then-create race could make two rapid
    // captures in the same second truncate each other's file.
    let stamp = timestamp();
    let mut n = 1u32;
    let (path, file) = loop {
        let name = if n == 1 {
            format!("CamBridge-{stamp}.png")
        } else {
            format!("CamBridge-{stamp}-{n}.png")
        };
        let candidate = dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => {
                return Err(e).with_context(|| format!("create {}", candidate.display()));
            }
        }
    };
    let mut encoder = png::Encoder::new(BufWriter::new(file), width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().context("write PNG header")?;
    writer.write_image_data(rgba).context("write PNG data")?;
    writer.finish().context("finish PNG")?;
    Ok(path)
}

/// Full-resolution screenshot of the current frame, encoded on a short-lived thread so the
/// live pipeline is not stalled by PNG compression.
fn take_screenshot(frame: &I420Frame, transform: Transform, h: &BackendHandles) {
    let (width, height) = transform.rotation.oriented(frame.width, frame.height);
    let mut rgba = Vec::new();
    i420_to_rgba(frame, width, height, transform, &mut rgba);

    let handles = h.clone();
    thread::spawn(move || {
        let message = match save_png(&rgba, width, height) {
            Ok(path) => format!("Saved {}", path.display()),
            Err(e) => format!("Screenshot failed: {e:#}"),
        };
        handles.screenshot.send_replace(Some(message));
        handles.request_repaint();
    });
}

fn run_pipeline(
    rx: &Receiver<VideoUnit>,
    h: &BackendHandles,
    shutdown: &CancellationToken,
) -> Result<()> {
    let mut decoder = Decoder::new().context("initialise OpenH264 decoder")?;
    let mut seen_generation = h.counters.generation.load(Ordering::SeqCst);
    let mut out = OutputManager::new();
    let mut bufs = Buffers::default();
    let mut meter = Meter::new(h);
    let mut last_frame = Instant::now();
    let mut last_idle_write = Instant::now();

    while !shutdown.is_cancelled() {
        let settings = h.settings.borrow().clone();
        out.ensure(&settings, h);

        let timeout = if last_frame.elapsed() > Duration::from_secs(1) {
            Duration::from_millis(200)
        } else {
            Duration::from_millis(500)
        };
        match rx.recv_timeout(timeout) {
            Ok(unit) => {
                let generation = unit.generation;
                if generation != h.counters.generation.load(Ordering::SeqCst) {
                    continue;
                }
                if generation != seen_generation {
                    // A failed re-init must not kill the pipeline: keep the
                    // old generation marker so the next unit retries, and ask
                    // the phone for a keyframe in case it succeeds partway.
                    match Decoder::new() {
                        Ok(fresh) => {
                            decoder = fresh;
                            seen_generation = generation;
                        }
                        Err(e) => {
                            debug!("could not re-initialise OpenH264 decoder ({e}); will retry on the next frame");
                            h.counters.want_keyframe.store(true, Ordering::SeqCst);
                            continue;
                        }
                    }
                }
                let started = Instant::now();
                let decoded = decoder.decode(&unit.data);
                meter.decode_time += started.elapsed();
                meter.decode_calls += 1;
                match decoded {
                    Ok(Some(yuv)) => {
                        let (width, height) = yuv.dimensions();
                        let (y_stride, u_stride, v_stride) = yuv.strides();
                        let frame = I420Frame {
                            y: yuv.y(),
                            u: yuv.u(),
                            v: yuv.v(),
                            y_stride,
                            u_stride,
                            v_stride,
                            width,
                            height,
                        };
                        let _guard = h
                            .counters
                            .peer_update
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if generation != h.counters.generation.load(Ordering::SeqCst) {
                            continue;
                        }
                        if frame.is_valid() {
                            let started = Instant::now();
                            handle_frame(&frame, &settings, &mut out, &mut bufs, h);
                            meter.process_time += started.elapsed();
                            meter.processed += 1;
                            meter.frame(width, height);
                            last_frame = Instant::now();
                            h.status.send_if_modified(|s| {
                                if *s == Status::Connected {
                                    *s = Status::Streaming;
                                    true
                                } else {
                                    false
                                }
                            });
                        } else {
                            debug!("decoder returned an inconsistent frame; skipped");
                        }
                    }
                    Ok(None) => {
                        meter.no_picture += 1;
                        // No picture from a stream that previously produced
                        // frames usually means the decoder lost its reference;
                        // ask for a keyframe instead of waiting for the
                        // stale-frame downgrade below.
                        if meter.processed > 0 {
                            h.counters.want_keyframe.store(true, Ordering::SeqCst);
                        }
                    }
                    Err(e) => {
                        meter.decode_errors += 1;
                        debug!("decode error (waiting for key-frame): {e}");
                        h.counters.want_keyframe.store(true, Ordering::SeqCst);
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if last_frame.elapsed() > Duration::from_secs(1)
            && last_idle_write.elapsed() > Duration::from_millis(200)
        {
            out.keep_alive(h);
            last_idle_write = Instant::now();
        }

        if last_frame.elapsed() > Duration::from_secs(3) {
            let _guard = h
                .counters
                .peer_update
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if seen_generation != h.counters.generation.load(Ordering::SeqCst) {
                continue;
            }
            h.counters.screenshot.store(false, Ordering::SeqCst); // nothing to capture
            let changed = h.status.send_if_modified(|s| {
                if *s == Status::Streaming {
                    *s = Status::Connected;
                    true
                } else {
                    false
                }
            });
            if changed {
                h.request_repaint();
            }
        }
        meter.tick(h);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{channels, Orientation, Resolution};

    #[tokio::test]
    async fn answer_advertises_1080p30_and_respects_symmetric_offers() -> Result<()> {
        let (h, _ui) = channels(
            Settings {
                device_path: String::new(),
                mirror: false,
                flip_vertical: false,
                rotation: Default::default(),
                orientation: Orientation::Landscape,
                resolution: Resolution::Hd1080,
            },
            std::net::Ipv4Addr::LOCALHOST.into(),
            "test-token".to_owned(),
            Arc::new(|| {}),
        );
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let factory = PeerFactory::new(
            std::net::Ipv4Addr::LOCALHOST.into(),
            tx,
            h,
            CancellationToken::new(),
        );
        let mut media = MediaEngine::default();
        for (payload_type, profile, asymmetric) in [(117, "42e01f", 1), (118, "4d001f", 0)] {
            media.register_codec(RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.into(),
                    clock_rate: 90000,
                    sdp_fmtp_line: format!("packetization-mode=1;profile-level-id={profile};level-asymmetry-allowed={asymmetric}"),
                    ..Default::default()
                },
                payload_type,
                ..Default::default()
            }, RTPCodecType::Video)?;
        }
        let phone = APIBuilder::new()
            .with_media_engine(media)
            .build()
            .new_peer_connection(RTCConfiguration::default())
            .await?;
        phone
            .add_transceiver_from_kind(RTPCodecType::Video, None)
            .await?;
        let offer = phone.create_offer(None).await?;
        let sdp = offer.sdp.clone();
        phone.set_local_description(offer).await?;
        let (peer, answer) = factory.accept_offer(sdp).await?;
        for (pt, profile) in [(117, "42e028"), (118, "4d001f")] {
            assert!(
                answer
                    .lines()
                    .any(|line| line.starts_with(&format!("a=fmtp:{pt} "))
                        && line.contains(&format!("profile-level-id={profile}"))),
                "{answer}"
            );
        }
        phone
            .set_remote_description(RTCSessionDescription::answer(answer)?)
            .await?;
        phone.close().await?;
        peer.pc.close().await?;
        Ok(())
    }
}
