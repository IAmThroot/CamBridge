//! egui front-end: card-based layout, live preview with overlay, clean preview window,
//! virtual-camera setup helpers, screenshot and orientation controls.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use eframe::egui::{
    self, Color32, ColorImage, FontId, RichText, Stroke, TextureHandle, TextureOptions,
};
use qrcode::{Color as QrColor, QrCode};
use tokio_util::sync::CancellationToken;

use crate::certs;
use crate::convert::Rotation;
use crate::server;
use crate::shared::{
    self, AppConfig, Orientation, OutputStatus, Resolution, Settings, Status, Telemetry, UiHandles,
};
use crate::tray::{self, Tray, TrayCommand};
use crate::v4l2_out;

const BG: Color32 = Color32::from_rgb(12, 14, 19);
const PANEL: Color32 = Color32::from_rgb(18, 21, 28);
const CARD: Color32 = Color32::from_rgb(26, 30, 40);
const LINE: Color32 = Color32::from_rgb(44, 50, 64);
const ACCENT: Color32 = Color32::from_rgb(61, 139, 255);
const GOOD: Color32 = Color32::from_rgb(51, 199, 111);
const WARN: Color32 = Color32::from_rgb(233, 169, 58);
const BAD: Color32 = Color32::from_rgb(239, 91, 91);
const DIM: Color32 = Color32::from_rgb(145, 154, 172);

const WINDOW_ICON_PNG: &[u8] = include_bytes!("../assets/icons/cambridge-window.png");
const HEADER_ICON_PNG: &[u8] = include_bytes!("../assets/icons/cambridge-status-light-24.png");

/// 64x64 window icon for the main and clean preview title bars.
pub fn window_icon() -> Option<Arc<egui::IconData>> {
    let (width, height, rgba) = tray::decode_png_rgba(WINDOW_ICON_PNG)?;
    Some(Arc::new(egui::IconData {
        rgba,
        width,
        height,
    }))
}

pub struct CamBridgeApp {
    ui: UiHandles,
    cfg: AppConfig,
    url: String,
    ca_url: String,
    ca_http_url: String,
    has_custom_tls: bool,
    net_msg: Option<String>,
    ca_msg: Option<String>,
    shot_msg: Option<String>,
    setup_msg: Option<String>,
    setup_rx: Option<Receiver<(String, Option<String>)>>,
    header_icon: Option<TextureHandle>,
    window_icon: Option<Arc<egui::IconData>>,
    tray: Option<Tray>,
    can_hide_to_tray: bool,
    minimize_to_tray_on_close: bool,
    quitting: bool,
    qr: TextureHandle,
    preview_tex: Option<TextureHandle>,
    last_frame_at: Option<Instant>,
    settings: Settings,
    device_input: String,
    clean_open: bool,
    shutdown: CancellationToken,
    backend: Option<JoinHandle<()>>,
}

impl CamBridgeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, cfg: AppConfig) -> Result<Self> {
        apply_theme(&cc.egui_ctx);

        let mut settings = Settings {
            device_path: cfg.device.clone(),
            mirror: false,
            flip_vertical: false,
            rotation: Rotation::R0,
            orientation: Orientation::Landscape,
            resolution: Resolution::Hd720,
        };
        // Restore the previous session's picture settings. The device path
        // always comes from this launch (CLI flag or auto-detection), never
        // from the saved file, so a moved/renamed device cannot go stale.
        if let Some(saved) = load_saved_settings() {
            settings.mirror = saved.mirror;
            settings.flip_vertical = saved.flip_vertical;
            settings.rotation = saved.rotation;
            settings.orientation = saved.orientation;
            settings.resolution = saved.resolution;
        }

        let ctx = cc.egui_ctx.clone();
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
        let (backend_handles, ui) = shared::channels(
            settings.clone(),
            cfg.lan_ip,
            cfg.pairing_token.clone(),
            Arc::clone(&repaint),
        );

        let url = cfg.url();
        let ca_url = cfg.ca_https_url();
        let ca_http_url = cfg.ca_url();
        let has_custom_tls = cfg.has_custom_tls();
        let qr = cc
            .egui_ctx
            .load_texture("qr", qr_image(&url)?, TextureOptions::NEAREST);
        let header_icon = tray::decode_png_rgba(HEADER_ICON_PNG).map(|(w, h, rgba)| {
            let img = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            cc.egui_ctx
                .load_texture("header_icon", img, TextureOptions::LINEAR)
        });
        let window_icon = window_icon();
        #[cfg(windows)]
        let hwnd = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            match cc.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Win32(h)) => Some(h.hwnd.get()),
                _ => None,
            }
        };
        #[cfg(not(windows))]
        let hwnd = None;
        let tray = Tray::new(repaint, hwnd);
        let can_hide_to_tray = tray.is_some()
            && (!cfg!(target_os = "linux")
                || std::env::var_os("WAYLAND_DISPLAY").is_none()
                || std::env::var_os("WINIT_UNIX_BACKEND").is_some_and(|v| v == "x11"));

        let shutdown = CancellationToken::new();
        let backend = server::spawn_backend(cfg.clone(), backend_handles, shutdown.clone())?;

        Ok(Self {
            ui,
            cfg,
            url,
            ca_url,
            ca_http_url,
            has_custom_tls,
            net_msg: None,
            ca_msg: None,
            shot_msg: None,
            setup_msg: None,
            setup_rx: None,
            header_icon,
            window_icon,
            tray,
            can_hide_to_tray,
            minimize_to_tray_on_close: false,
            quitting: false,
            qr,
            preview_tex: None,
            last_frame_at: None,
            device_input: settings.device_path.clone(),
            settings,
            clean_open: false,
            shutdown,
            backend: Some(backend),
        })
    }

    fn pull_preview(&mut self, ctx: &egui::Context) {
        if !self.ui.preview.has_changed().unwrap_or(false) {
            return;
        }
        let latest = self.ui.preview.borrow_and_update().clone();
        if let Some(frame) = latest {
            self.last_frame_at = Some(Instant::now());
            let image =
                ColorImage::from_rgba_premultiplied([frame.width, frame.height], &frame.rgba);
            match &mut self.preview_tex {
                Some(tex) => tex.set(image, TextureOptions::LINEAR),
                None => {
                    self.preview_tex =
                        Some(ctx.load_texture("preview", image, TextureOptions::LINEAR));
                }
            }
        } else {
            self.last_frame_at = None;
        }
    }

    /// True while live frames are arriving; a stale picture is never shown as if it were live.
    fn fresh(&self) -> bool {
        self.last_frame_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
    }

    fn poll_background(&mut self) {
        if self.ui.pairing_token.has_changed().unwrap_or(false) {
            let token = self.ui.pairing_token.borrow_and_update().clone();
            if token != self.cfg.pairing_token {
                self.cfg.pairing_token = token;
                self.url = self.cfg.url();
                if let Ok(img) = qr_image(&self.url) {
                    self.qr.set(img, TextureOptions::NEAREST);
                }
            }
        }
        if self.ui.network.has_changed().unwrap_or(false) {
            let net = self.ui.network.borrow_and_update().clone();
            self.net_msg = net.note;
            if net.lan_ip != self.cfg.lan_ip {
                self.cfg.lan_ip = net.lan_ip;
                self.url = self.cfg.url();
                self.ca_url = self.cfg.ca_https_url();
                self.ca_http_url = self.cfg.ca_url();
                if let Ok(img) = qr_image(&self.url) {
                    self.qr.set(img, TextureOptions::NEAREST);
                }
            }
        }
        if self.ui.screenshot.has_changed().unwrap_or(false) {
            self.shot_msg = self.ui.screenshot.borrow_and_update().clone();
        }
        if let Some(rx) = &self.setup_rx {
            match rx.try_recv() {
                Ok((msg, device)) => {
                    self.setup_msg = Some(msg);
                    self.setup_rx = None;
                    if let Some(path) = device {
                        self.settings.device_path = path.clone();
                        self.device_input = path;
                        let _ = self.ui.settings.send_replace(self.settings.clone());
                        save_saved_settings(&self.settings);
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.setup_msg = Some("Setup failed unexpectedly.".to_owned());
                    self.setup_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    fn start_setup(&mut self, ctx: &egui::Context, persist: bool) {
        let (tx, rx) = mpsc::channel();
        let path = self.settings.device_path.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = match v4l2_out::setup_module(&path, persist) {
                Ok(report) => (report.message, report.device),
                Err(e) => (format!("{e:#}"), None),
            };
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.setup_rx = Some(rx);
        self.setup_msg = Some("Waiting for the password prompt...".to_owned());
    }

    fn header(
        &self,
        ui: &mut egui::Ui,
        status: Status,
        output: &OutputStatus,
        fatal: Option<&str>,
    ) {
        ui.horizontal(|ui| {
            if let Some(icon) = &self.header_icon {
                ui.image((icon.id(), egui::vec2(22.0, 22.0)));
            }
            ui.label(RichText::new("CamBridge").size(22.0).strong());
            ui.add_space(8.0);
            let color = match status {
                Status::WaitingForPhone => WARN,
                Status::Connected => ACCENT,
                Status::Streaming => GOOD,
            };
            pill(ui, &format!("● {}", status.label()), color);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.can_hide_to_tray
                    && ui
                        .button("Minimize to tray")
                        .on_hover_text("Hide from taskbar and keep running in the system tray")
                        .clicked()
                {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
                match output {
                    OutputStatus::Active { path, .. } => {
                        pill(ui, &format!("Virtual cam: {path}"), GOOD)
                    }
                    OutputStatus::Unavailable { .. } => pill(ui, "Virtual cam offline", WARN),
                    OutputStatus::Idle => pill(ui, "Virtual cam: starting", DIM),
                }
            });
        });
        if let Some(err) = fatal {
            ui.add_space(6.0);
            ui.colored_label(BAD, format!("Error: {err}"));
        }
    }

    fn side_panel(
        &mut self,
        ui: &mut egui::Ui,
        status: Status,
        output: &OutputStatus,
        telemetry: Telemetry,
    ) {
        let mut changed = false;
        ui.add_space(8.0);

        card(ui, "Connect your phone", |ui| {
            ui.vertical_centered(|ui| {
                ui.image((self.qr.id(), egui::vec2(220.0, 220.0)));
            });
            ui.label(
                RichText::new("Scan with the phone camera, open the link and tap through the certificate warning once.")
                    .color(DIM),
            );
            ui.hyperlink_to(self.url.clone(), self.url.clone());
            ui.horizontal(|ui| {
                if ui.button("Copy URL").clicked() {
                    ui.ctx().copy_text(self.url.clone());
                }
                if ui
                    .button("Refresh QR")
                    .on_hover_text(
                        "Re-detect your LAN IP, issue a new pairing code, and update the QR code after switching networks (old QR codes stop working for new connections; a phone that is already streaming keeps its connection)",
                    )
                    .clicked()
                {
                    self.net_msg = Some("Refreshing network address and pairing code...".to_owned());
                    self.ui.refresh_network.notify_one();
                    self.ui.rotate_token.notify_one();
                }
            });
            if let Some(msg) = &self.net_msg {
                ui.label(RichText::new(msg).small().color(WARN));
            }
            if !self.has_custom_tls {
                ui.collapsing("Certificate help", |ui| {
                    ui.label(
                        "Optional: install CamBridge's certificate on the phone to remove the warning.",
                    );
                    ui.hyperlink_to(self.ca_url.clone(), self.ca_url.clone());
                    ui.hyperlink_to(self.ca_http_url.clone(), self.ca_http_url.clone());
                    if ui.button("Save cambridge-ca.crt to Downloads").clicked() {
                        self.ca_msg = Some(match certs::export_ca(&certs::default_export_dir()) {
                            Ok(path) => format!("Saved {}", path.display()),
                            Err(e) => format!("Could not save: {e:#}"),
                        });
                    }
                    if let Some(msg) = &self.ca_msg {
                        ui.label(msg);
                    }
                    ui.label("See INSTALL-CA.md for Android and iOS steps.");
                });
            }
        });

        card(ui, "Picture", |ui| {
            changed |= combo(
                ui,
                "Orientation",
                &mut self.settings.orientation,
                &Orientation::ALL,
                Orientation::label,
            );
            changed |= combo(
                ui,
                "Rotate",
                &mut self.settings.rotation,
                &Rotation::ALL,
                Rotation::label,
            );
            changed |= combo(
                ui,
                "Resolution",
                &mut self.settings.resolution,
                &Resolution::ALL,
                Resolution::label,
            );
            changed |= ui
                .checkbox(&mut self.settings.mirror, "Mirror (flip horizontally)")
                .changed();
            changed |= ui
                .checkbox(&mut self.settings.flip_vertical, "Flip vertically")
                .changed();
            ui.label(
                RichText::new("Portrait makes a tall virtual webcam. Rotate fixes a sideways picture. The preview shows what viewers receive (cropped to the output shape).")
                    .small()
                    .color(DIM),
            );
        });

        card(ui, "Virtual webcam", |ui| {
            #[cfg(target_os = "linux")]
            ui.horizontal(|ui| {
                let edit =
                    ui.add(egui::TextEdit::singleline(&mut self.device_input).desired_width(190.0));
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Apply").clicked() || enter {
                    self.settings.device_path = self.device_input.trim().to_owned();
                    changed = true;
                }
            });
            match output {
                OutputStatus::Idle => {
                    ui.label(RichText::new("Opening device...").color(DIM));
                }
                OutputStatus::Active {
                    path,
                    width,
                    height,
                    note,
                } => {
                    ui.colored_label(GOOD, format!("Writing {width}x{height} to {path}"));
                    if let Some(note) = note {
                        ui.colored_label(WARN, note);
                        if ui.button("Retry format change").clicked() {
                            self.ui.counters.retry_output.store(true, Ordering::SeqCst);
                        }
                    }
                    ui.label(
                        RichText::new(
                            "Pick the \"CamBridge\" camera in OBS, Teams, Discord or your browser.",
                        )
                        .small()
                        .color(DIM),
                    );
                }
                OutputStatus::Unavailable {
                    reason,
                    needs_setup,
                } => {
                    ui.colored_label(BAD, reason);
                    if *needs_setup {
                        let busy = self.setup_rx.is_some();
                        let ctx = ui.ctx().clone();
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(!busy, egui::Button::new("Set up automatically"))
                                .clicked()
                            {
                                self.start_setup(&ctx, false);
                            }
                            #[cfg(target_os = "linux")]
                            if ui
                                .add_enabled(!busy, egui::Button::new("Set up + load at boot"))
                                .clicked()
                            {
                                self.start_setup(&ctx, true);
                            }
                        });
                        #[cfg(target_os = "linux")]
                        {
                            let cmd = v4l2_out::modprobe_command(&self.settings.device_path);
                            ui.label(RichText::new("Or run in a terminal:").small().color(DIM));
                            ui.code(&cmd);
                            if ui.button("Copy command").clicked() {
                                ui.ctx().copy_text(cmd);
                            }
                        }
                    }
                }
            }
            if let Some(msg) = &self.setup_msg {
                ui.label(msg);
            }
        });

        card(ui, "Capture", |ui| {
            if ui
                .add_enabled(
                    status == Status::Streaming,
                    egui::Button::new("Take Screenshot"),
                )
                .on_disabled_hover_text("Available while the phone is streaming")
                .clicked()
            {
                self.ui.counters.screenshot.store(true, Ordering::SeqCst);
                self.shot_msg = Some("Capturing...".to_owned());
            }
            if let Some(msg) = &self.shot_msg {
                ui.label(msg);
            }
            ui.checkbox(&mut self.clean_open, "Clean preview window")
                .on_hover_text("A window with only the video, ideal for OBS Window Capture");
            if self.can_hide_to_tray {
                ui.checkbox(
                    &mut self.minimize_to_tray_on_close,
                    "Minimize to tray on close",
                )
                .on_hover_text(
                    "Closing the window hides it to the system tray instead of quitting",
                );
            }
        });

        card(ui, "Audio", |ui| {
            ui.label("CamBridge sends video only. In Discord, Teams, OBS or Meet, choose your PC's microphone as usual. The phone's microphone is not used.");
        });

        card(ui, "Stats", |ui| {
            egui::Grid::new("telemetry").num_columns(2).show(ui, |ui| {
                ui.label("FPS");
                ui.monospace(format!("{:.1}", telemetry.fps));
                ui.end_row();
                ui.label("Bitrate");
                ui.monospace(format!("{:.2} Mbit/s", telemetry.kbps / 1000.0));
                ui.end_row();
                ui.label("Source");
                if telemetry.width > 0 {
                    ui.monospace(format!("{}x{}", telemetry.width, telemetry.height));
                } else {
                    ui.monospace("-");
                }
                ui.end_row();
            });
        });

        if changed {
            let _ = self.ui.settings.send_replace(self.settings.clone());
            save_saved_settings(&self.settings);
        }
    }

    fn preview_panel(&self, ui: &mut egui::Ui, status: Status, telemetry: Telemetry) {
        let live = status != Status::WaitingForPhone && self.fresh();
        match (&self.preview_tex, live) {
            (Some(tex), true) => {
                ui.vertical_centered(|ui| {
                    let rect = fit_image(ui, tex);
                    ui.painter()
                        .rect_stroke(rect, 4.0, Stroke::new(1.0_f32, LINE));
                    let text = format!(
                        "{}x{}   {:.0} fps   {:.1} Mbit/s",
                        tex.size()[0],
                        tex.size()[1],
                        telemetry.fps,
                        telemetry.kbps / 1000.0
                    );
                    let galley =
                        ui.painter()
                            .layout_no_wrap(text, FontId::monospace(13.0), Color32::WHITE);
                    let bg = egui::Rect::from_min_size(
                        rect.left_top() + egui::vec2(8.0, 8.0),
                        galley.size() + egui::vec2(14.0, 8.0),
                    );
                    ui.painter()
                        .rect_filled(bg, 6.0, Color32::from_black_alpha(160));
                    ui.painter()
                        .galley(bg.min + egui::vec2(7.0, 4.0), galley, Color32::WHITE);
                });
            }
            _ => {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Waiting for phone...\n\nScan the QR code on the left to start streaming")
                            .size(22.0)
                            .color(DIM),
                    );
                });
            }
        }
    }

    /// Separate window with nothing but the video (for OBS Window Capture).
    fn clean_window(&mut self, ctx: &egui::Context, show: bool) {
        if !self.clean_open {
            return;
        }
        // Black instead of a frozen last frame once live video stops (OBS keeps capturing this window).
        let tex = if show { self.preview_tex.clone() } else { None };
        let mut close = false;
        let mut builder = egui::ViewportBuilder::default()
            .with_title("CamBridge Preview")
            .with_inner_size([1280.0, 720.0]);
        if let Some(icon) = &self.window_icon {
            builder = builder.with_icon(Arc::clone(icon));
        }
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("cambridge_clean_preview"),
            builder,
            |ctx, _class| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none().fill(Color32::BLACK))
                    .show(ctx, |ui| {
                        ui.vertical_centered(|ui| {
                            if let Some(tex) = &tex {
                                fit_image(ui, tex);
                            }
                        });
                    });
                if ctx.input(|i| i.viewport().close_requested()) {
                    close = true;
                }
            },
        );
        if close {
            self.clean_open = false;
        }
    }
}

impl eframe::App for CamBridgeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(tray) = &self.tray {
            while let Ok(cmd) = tray.rx.try_recv() {
                match cmd {
                    TrayCommand::Show => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    TrayCommand::Quit => {
                        self.quitting = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
            if !self.quitting
                && self.can_hide_to_tray
                && self.minimize_to_tray_on_close
                && ctx.input(|i| i.viewport().close_requested())
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }

        self.pull_preview(ctx);
        self.poll_background();

        let status = *self.ui.status.borrow();
        let output = self.ui.output.borrow().clone();
        let telemetry = *self.ui.telemetry.borrow();
        let fatal = self.ui.fatal.borrow().clone();

        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::none()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0)),
            )
            .show(ctx, |ui| self.header(ui, status, &output, fatal.as_deref()));

        egui::SidePanel::left("side")
            .resizable(false)
            .exact_width(372.0)
            .frame(
                egui::Frame::none()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(12.0, 0.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    self.side_panel(ui, status, &output, telemetry);
                });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG).inner_margin(16.0))
            .show(ctx, |ui| self.preview_panel(ui, status, telemetry));

        let show = status != Status::WaitingForPhone && self.fresh();
        self.clean_window(ctx, show);
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

impl Drop for CamBridgeApp {
    /// Window closed: stop the server, WebRTC peer, media thread and V4L2 writer.
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.backend.take() {
            let _ = handle.join();
        }
    }
}

fn saved_settings_path() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("cambridge").join("settings.json"))
}

fn load_saved_settings() -> Option<Settings> {
    let text = std::fs::read_to_string(saved_settings_path()?).ok()?;
    serde_json::from_str(&text).ok()
}

/// Best-effort persistence (temp file + rename); failures are silently
/// ignored because the settings still apply for this session.
fn save_saved_settings(settings: &Settings) {
    let Some(path) = saved_settings_path() else {
        return;
    };
    let Ok(text) = serde_json::to_string(settings) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp_path = path.with_extension("json.tmp");
    if std::fs::write(&tmp_path, text).is_ok() {
        let _ = std::fs::rename(&tmp_path, &path);
    }
}

fn apply_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = PANEL;
    v.window_fill = CARD;
    v.extreme_bg_color = BG;
    v.faint_bg_color = CARD;
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT.gamma_multiply(0.6);
    let round = egui::Rounding::same(8.0);
    v.widgets.noninteractive.rounding = round;
    v.widgets.inactive.rounding = round;
    v.widgets.hovered.rounding = round;
    v.widgets.active.rounding = round;
    v.widgets.open.rounding = round;
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(40, 46, 60);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(52, 60, 78);
    ctx.set_visuals(v);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(12.0, 6.0);
    });
}

fn card(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, LINE))
        .rounding(10.0)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(15.0).color(ACCENT));
            ui.add_space(2.0);
            add(ui);
        });
    ui.add_space(10.0);
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::none()
        .fill(color.gamma_multiply(0.22))
        .stroke(Stroke::new(1.0_f32, color))
        .rounding(12.0)
        .inner_margin(egui::Margin::symmetric(10.0, 3.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).strong());
        });
}

/// Drop-down for a small `Copy` enum; returns true when the value changed.
fn combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut T,
    options: &[T],
    name: fn(T) -> &'static str,
) -> bool {
    let mut changed = false;
    egui::ComboBox::from_label(label)
        .width(170.0)
        .selected_text(name(*value))
        .show_ui(ui, |ui| {
            for &option in options {
                changed |= ui.selectable_value(value, option, name(option)).changed();
            }
        });
    changed
}

/// Draw `tex` as large as fits (keeping aspect), vertically centred; returns its rectangle.
fn fit_image(ui: &mut egui::Ui, tex: &TextureHandle) -> egui::Rect {
    let size = tex.size_vec2();
    let avail = ui.available_size();
    let scale = (avail.x / size.x).min(avail.y / size.y).max(0.01);
    let target = size * scale;
    ui.add_space(((avail.y - target.y) / 2.0).max(0.0));
    let (rect, _) = ui.allocate_exact_size(target, egui::Sense::hover());
    ui.painter().image(
        tex.id(),
        rect,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        Color32::WHITE,
    );
    rect
}

/// Render `url` as a crisp black-on-white QR code with a quiet zone.
fn qr_image(url: &str) -> Result<ColorImage> {
    const SCALE: usize = 8;
    const MARGIN: usize = 4;

    let code = QrCode::new(url.as_bytes()).context("encode URL as QR code")?;
    let modules = code.width();
    let size = (modules + 2 * MARGIN) * SCALE;
    let mut image = ColorImage::new([size, size], Color32::WHITE);

    for (i, color) in code.to_colors().into_iter().enumerate() {
        if color != QrColor::Dark {
            continue;
        }
        let (mx, my) = (i % modules, i / modules);
        for dy in 0..SCALE {
            let row = (my + MARGIN) * SCALE + dy;
            for dx in 0..SCALE {
                image.pixels[row * size + (mx + MARGIN) * SCALE + dx] = Color32::BLACK;
            }
        }
    }
    Ok(image)
}
