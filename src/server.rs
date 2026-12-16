//! Self-signed HTTPS server: serves the mobile web client and relays WebRTC
//! signalling (SDP offer/answer) over a WebSocket.

use std::net::SocketAddr;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::Request;
use axum::extract::State;
use axum::http::{header, HeaderName, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use axum_server::Handle;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::RTCPeerConnection;

use crate::certs;
use crate::shared::{AppConfig, BackendHandles};
use crate::webrtc_peer::{self, Peer, PeerFactory};

const MOBILE_HTML: &str = include_str!("../assets/mobile.html");
const MOBILE_CSS: &str = include_str!("../assets/mobile.css");
const MOBILE_JS: &str = include_str!("../assets/mobile.js");
const APP_ICON_SVG: &str = include_str!("../assets/icons/cambridge.svg");

struct AppState {
    ca_pem: Option<Arc<String>>,
    /// Rotatable pairing token; WebSocket upgrades must present the current one.
    pairing_token: Arc<std::sync::RwLock<String>>,
    factory: Arc<PeerFactory>,
    negotiate: Arc<Mutex<()>>,
    shutdown: CancellationToken,
    current: Mutex<Option<Arc<RTCPeerConnection>>>,
}

#[derive(Deserialize)]
struct WsQuery {
    token: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ClientMsg {
    Offer { sdp: String },
    Bye,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ServerMsg {
    Answer { sdp: String },
    Error { message: String },
}

fn generate_pairing_token() -> Result<String> {
    let mut token = [0u8; 32];
    rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut token)
        .map_err(|_| anyhow::anyhow!("could not generate the pairing token"))?;
    Ok(token.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Constant-time-ish equality for the pairing token (length is not secret:
/// tokens are always 64 hex chars, but do not short-circuit on content).
fn token_matches(provided: &str, expected: &str) -> bool {
    let (a, b) = (provided.as_bytes(), expected.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u32;
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= u32::from(x ^ y);
    }
    diff == 0
}

/// Start the Tokio runtime on a dedicated thread; the UI thread is never blocked.
pub fn spawn_backend(
    cfg: AppConfig,
    handles: BackendHandles,
    shutdown: CancellationToken,
) -> Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("cambridge-tokio".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    error!("cannot start Tokio runtime: {e}");
                    handles
                        .fatal
                        .send_replace(Some(format!("Tokio runtime: {e}")));
                    handles.request_repaint();
                    return;
                }
            };
            if let Err(e) = runtime.block_on(run(cfg, handles.clone(), shutdown)) {
                error!("backend stopped: {e:#}");
                handles.fatal.send_replace(Some(format!("{e:#}")));
                handles.request_repaint();
            }
        })
        .context("spawn backend thread")
}

async fn run(cfg: AppConfig, h: BackendHandles, shutdown: CancellationToken) -> Result<()> {
    let local = shutdown.child_token();

    // rustls 0.23 needs a process-wide crypto provider; Err just means one is already installed.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let material = match &cfg.tls_files {
        Some((cert, key)) => certs::from_files(cert, key)?,
        None => certs::load_or_create(cfg.lan_ip)?,
    };
    let tls = RustlsConfig::from_pem(
        material.server_cert_pem.into_bytes(),
        material.server_key_pem.into_bytes(),
    )
    .await
    .context("load TLS configuration")?;

    let ca_pem = material.ca_cert_pem.map(Arc::new);

    // Plain-HTTP helper so a phone can download the CA without a certificate warning.
    if let Some(pem) = &ca_pem {
        let ca_addr = SocketAddr::from(([0, 0, 0, 0], cfg.ca_port()));
        match TcpListener::bind(ca_addr).await {
            Ok(listener) => {
                let ca_app = Router::new()
                    .route("/ca.crt", get(ca_cert))
                    .with_state(Arc::clone(pem));
                let token = local.clone();
                tokio::spawn(async move {
                    let _ = axum::serve(listener, ca_app)
                        .with_graceful_shutdown(async move { token.cancelled().await })
                        .await;
                });
                info!("CA certificate download: {}", cfg.ca_url());
            }
            Err(e) => warn!("cannot serve CA download on port {}: {e}", cfg.ca_port()),
        }
    }

    let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel(8);
    let pipeline = webrtc_peer::spawn_pipeline(frame_rx, h.clone(), local.clone())
        .context("spawn media thread")?;

    let state = Arc::new(AppState {
        ca_pem,
        pairing_token: Arc::new(std::sync::RwLock::new(cfg.pairing_token.clone())),
        factory: PeerFactory::new(cfg.lan_ip, frame_tx, h.clone(), local.clone()),
        negotiate: Arc::new(Mutex::new(())),
        shutdown: local.clone(),
        current: Mutex::new(None),
    });

    // Token rotation: the UI's Refresh QR button asks for a fresh pairing
    // token so previously displayed/scanned QR codes stop working for new
    // connections. Already-established streams are unaffected.
    {
        let state = Arc::clone(&state);
        let h = h.clone();
        let token = local.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = h.rotate_token.notified() => {}
                }
                match generate_pairing_token() {
                    Ok(new_token) => {
                        *state
                            .pairing_token
                            .write()
                            .unwrap_or_else(|e| e.into_inner()) = new_token.clone();
                        h.pairing_token.send_replace(new_token);
                        h.request_repaint();
                        info!("pairing token rotated");
                    }
                    Err(e) => warn!("could not rotate pairing token: {e}"),
                }
            }
        });
    }

    {
        let mut active_ip = cfg.lan_ip;
        // IP the currently served certificate was issued for. Kept separate
        // from `active_ip`: a failed reload must be retried on the next
        // refresh instead of being marked done.
        let mut cert_ip = cfg.lan_ip;
        let has_custom_tls = cfg.has_custom_tls();
        let tls = tls.clone();
        let state = Arc::clone(&state);
        let h = h.clone();
        let token = local.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = h.refresh_network.notified() => {}
                }
                let note = match local_ip_address::local_ip() {
                    Ok(new_ip) => {
                        state.factory.set_lan_ip(new_ip);
                        let mut tls_err = None;
                        if !has_custom_tls && new_ip != cert_ip {
                            match certs::load_or_create(new_ip) {
                                Ok(material) => {
                                    match tls
                                        .reload_from_pem(
                                            material.server_cert_pem.into_bytes(),
                                            material.server_key_pem.into_bytes(),
                                        )
                                        .await
                                    {
                                        Ok(()) => cert_ip = new_ip,
                                        Err(e) => {
                                            warn!("failed to reload TLS certificate for {new_ip}: {e}");
                                            tls_err = Some(format!("TLS reload failed: {e}"));
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!("failed to issue TLS certificate for {new_ip}: {e:#}");
                                    tls_err = Some(format!("Certificate update failed: {e:#}"));
                                }
                            }
                        }
                        if new_ip != active_ip {
                            info!("network IP updated: {active_ip} -> {new_ip}");
                            active_ip = new_ip;
                        }
                        tls_err
                    }
                    Err(e) => {
                        warn!("network IP refresh failed: {e}");
                        Some(format!("Could not detect LAN IP: {e}"))
                    }
                };
                h.network.send_replace(crate::shared::NetworkState {
                    lan_ip: active_ip,
                    note,
                });
                h.request_repaint();
            }
        });
    }

    let app = Router::new()
        .route("/", get(index))
        .route("/app.css", get(asset_css))
        .route("/app.js", get(asset_js))
        .route("/icon.svg", get(asset_icon))
        .route("/ws", get(ws_handler))
        .route("/ca.crt", get(ca_cert_https))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(Arc::clone(&state))
        .layer(axum::middleware::from_fn(security_headers));

    let handle = Handle::new();
    {
        let handle = handle.clone();
        let token = local.clone();
        tokio::spawn(async move {
            token.cancelled().await;
            handle.graceful_shutdown(Some(Duration::from_secs(1)));
        });
    }

    let addr = SocketAddr::from(([0, 0, 0, 0], cfg.port));
    info!("CamBridge listening on https://{}:{}", cfg.lan_ip, cfg.port);
    let served = axum_server::bind_rustls(addr, tls)
        .handle(handle)
        .serve(app.into_make_service())
        .await;

    local.cancel();
    if let Some(pc) = state.current.lock().await.take() {
        let _ = pc.close().await;
    }
    drop(state);
    let _ = pipeline.join();

    served.with_context(|| format!("HTTPS server on port {} failed", cfg.port))
}

/// Baseline security headers for the phone client. `Referrer-Policy: no-referrer`
/// also keeps the pairing token (in the page URL) out of outbound referrers.
async fn security_headers(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self'; \
             img-src 'self' data:; media-src 'self' blob:; connect-src 'self' wss:; \
             frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

async fn ca_cert(State(pem): State<Arc<String>>) -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/x-x509-ca-cert".to_owned(),
            ),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"cambridge-ca.crt\"".to_owned(),
            ),
        ],
        pem.as_str().to_owned(),
    )
}

async fn ca_cert_https(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match &state.ca_pem {
        Some(pem) => ca_cert(State(Arc::clone(pem))).await.into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn asset_css() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        MOBILE_CSS,
    )
}

async fn asset_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        MOBILE_JS,
    )
}

async fn asset_icon() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        APP_ICON_SVG,
    )
}

async fn index() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        MOBILE_HTML,
    )
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    axum::extract::Query(query): axum::extract::Query<WsQuery>,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let expected = state
        .pairing_token
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if !query
        .token
        .as_deref()
        .is_some_and(|t| token_matches(t, &expected))
    {
        warn!("rejected unauthorized WebSocket connection (invalid or missing pairing token)");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, state))
        .into_response()
}

async fn send_msg(socket: &mut WebSocket, msg: &ServerMsg) -> bool {
    match serde_json::to_string(msg) {
        Ok(text) => matches!(
            timeout(Duration::from_secs(5), socket.send(Message::Text(text))).await,
            Ok(Ok(()))
        ),
        Err(e) => {
            warn!("cannot serialise signalling message: {e}");
            false
        }
    }
}

struct PendingPeer {
    peer: Peer,
    deadline: Instant,
    _slot: OwnedMutexGuard<()>,
}

impl PendingPeer {
    async fn connected(&mut self) -> bool {
        use RTCPeerConnectionState::{Closed, Connected, Failed};

        timeout_at(self.deadline, async {
            loop {
                match *self.peer.connection.borrow_and_update() {
                    Connected => return true,
                    Failed | Closed => return false,
                    _ => {}
                }
                if self.peer.connection.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false)
    }
}

async fn handle_socket(mut socket: WebSocket, state: Arc<AppState>) {
    let mut own: Option<Arc<RTCPeerConnection>> = None;
    let mut pending: Option<PendingPeer> = None;

    loop {
        // Evaluated before `select!` so the idle branch does not borrow
        // `pending` while the connected branch mutably borrows it.
        let idle_eligible = pending.is_none() && own.is_none();
        let message = tokio::select! {
            _ = state.shutdown.cancelled() => break,
            // Reap sockets that never negotiated (half-open connections from
            // dropped networks would otherwise leak a task forever). A socket
            // with a promoted peer legitimately stays idle while streaming.
            _ = async move {
                if idle_eligible {
                    tokio::time::sleep(Duration::from_secs(300)).await;
                } else {
                    std::future::pending::<()>().await
                }
            } => break,
            message = socket.recv() => message,
            connected = async {
                match &mut pending {
                    Some(candidate) => candidate.connected().await,
                    None => std::future::pending().await,
                }
            } => {
                let candidate = pending.take().expect("a pending peer was polled");
                let mut current = state.current.lock().await;
                if connected && !state.shutdown.is_cancelled() && state.factory.activate(&candidate.peer) {
                    let pc = Arc::clone(&candidate.peer.pc);
                    let previous = current.replace(Arc::clone(&pc));
                    own = Some(pc);
                    drop(current);
                    if let Some(old) = previous {
                        let _ = old.close().await;
                    }
                } else {
                    drop(current);
                    let _ = candidate.peer.pc.close().await;
                    if !send_msg(&mut socket, &ServerMsg::Error {
                        message: "Phone connection timed out or ended before it was ready.".to_owned(),
                    }).await || own.is_none() {
                        break;
                    }
                }
                continue;
            }
        };
        let Some(Ok(message)) = message else { break };
        let text = match message {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };
        let reply = match serde_json::from_str::<ClientMsg>(&text) {
            Ok(ClientMsg::Offer { sdp }) => match Arc::clone(&state.negotiate).try_lock_owned() {
                Ok(slot) => match state.factory.accept_offer(sdp).await {
                    Ok((peer, answer)) => {
                        if !send_msg(&mut socket, &ServerMsg::Answer { sdp: answer }).await {
                            let _ = peer.pc.close().await;
                            break;
                        }
                        pending = Some(PendingPeer {
                            peer,
                            deadline: Instant::now() + Duration::from_secs(15),
                            _slot: slot,
                        });
                        continue;
                    }
                    Err(e) => {
                        warn!("negotiation failed: {e:#}");
                        ServerMsg::Error {
                            message: format!("{e:#}"),
                        }
                    }
                },
                Err(_) => ServerMsg::Error {
                    message: "Another phone is connecting. Try again shortly.".to_owned(),
                },
            },
            Ok(ClientMsg::Bye) => break,
            Err(e) => ServerMsg::Error {
                message: format!("bad message: {e}"),
            },
        };
        if !send_msg(&mut socket, &reply).await {
            break;
        }
    }

    if let Some(candidate) = pending {
        let _ = candidate.peer.pc.close().await;
    }
    if let Some(pc) = own {
        let mut current = state.current.lock().await;
        if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &pc)) {
            *current = None;
        }
        drop(current);
        let _ = pc.close().await;
    }
}
