//! System tray integration (Linux StatusNotifierItem / Windows notification area)
//! and Linux XDG desktop-icon registration for Wayland compositors.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    Show,
    Quit,
}

const TRAY_ICON_24_PNG: &[u8] = include_bytes!("../assets/icons/cambridge-status-light-24.png");
#[cfg(target_os = "linux")]
const TRAY_ICON_32_PNG: &[u8] = include_bytes!("../assets/icons/cambridge-status-light-32.png");
#[cfg(target_os = "linux")]
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icons/cambridge.png");
#[cfg(target_os = "linux")]
const APP_ICON_SVG: &[u8] = include_bytes!("../assets/icons/cambridge.svg");

pub fn decode_png_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(info.buffer_size());
    Some((info.width, info.height, buf))
}

#[cfg(target_os = "linux")]
fn desktop_string(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(' ', "\\s")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

#[cfg(target_os = "linux")]
fn desktop_exec(path: &str) -> String {
    // The result is placed inside double quotes in `Exec="..."`. Per the
    // desktop-entry spec, only `"`, `` ` ``, `$`, and `\` need backslash
    // escapes inside quotes; spaces are literal there. Do NOT also run the
    // unquoted escaping (`desktop_string`) over it — that double-escapes
    // backslashes and turns spaces into an invalid `\s` inside the quotes.
    path.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
        .replace('`', "\\`")
        .replace('\n', "\\n")
        .replace('%', "%%")
}

/// On Linux, Wayland compositors match the window's `app_id` ("cambridge") against a `.desktop`
/// file to pick the taskbar/dock icon. Installing into `~/.local/share/` makes source builds
/// show the CamBridge icon instead of the generic Wayland icon.
pub fn ensure_desktop_icon() {
    #[cfg(target_os = "linux")]
    {
        let Some(data_dir) = dirs::data_local_dir() else {
            return;
        };
        let png_dir = data_dir.join("icons/hicolor/512x512/apps");
        let svg_dir = data_dir.join("icons/hicolor/scalable/apps");
        let app_dir = data_dir.join("applications");

        let _ = std::fs::create_dir_all(&png_dir);
        let _ = std::fs::create_dir_all(&svg_dir);
        let _ = std::fs::create_dir_all(&app_dir);

        // Refresh installed icons when they differ, so upgrades are not
        // stuck with stale artwork forever.
        let png_path = png_dir.join("cambridge.png");
        if std::fs::read(&png_path).ok().as_deref() != Some(APP_ICON_PNG) {
            let _ = std::fs::write(&png_path, APP_ICON_PNG);
        }
        let svg_path = svg_dir.join("cambridge.svg");
        if std::fs::read(&svg_path).ok().as_deref() != Some(APP_ICON_SVG) {
            let _ = std::fs::write(&svg_path, APP_ICON_SVG);
        }

        let default_exec = || {
            std::env::current_exe()
                .ok()
                .and_then(|p| {
                    let s = p.into_os_string().into_string().ok()?;
                    if s.starts_with("/tmp/") || s.starts_with("/run/user/") {
                        None
                    } else {
                        Some(s)
                    }
                })
                .unwrap_or_else(|| "cambridge".to_owned())
        };
        let exec = if let Ok(appimage) = std::env::var("APPIMAGE") {
            if !appimage.is_empty() {
                appimage
            } else {
                default_exec()
            }
        } else {
            default_exec()
        };
        let executable = desktop_exec(&exec);
        let try_exec = desktop_string(&exec);
        let desktop = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=CamBridge\n\
             Comment=Turn any phone into a low-latency HD webcam\n\
             Exec=\"{executable}\"\n\
             TryExec={try_exec}\n\
             Icon=cambridge\n\
             StartupWMClass=cambridge\n\
             Categories=AudioVideo;Video;\n\
             Terminal=false\n"
        );
        let desktop_path = app_dir.join("cambridge.desktop");
        if std::fs::read_to_string(&desktop_path).ok().as_deref() != Some(desktop.as_str()) {
            let _ = std::fs::write(&desktop_path, desktop);
        }
    }
}

pub struct Tray {
    pub rx: Receiver<TrayCommand>,
    _inner: imp::Handle,
}

impl Tray {
    pub fn new(repaint: Arc<dyn Fn() + Send + Sync>, hwnd: Option<isize>) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let inner = imp::spawn(tx, repaint, hwnd)?;
        Some(Self { rx, _inner: inner })
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use ksni::menu::StandardItem;
    use ksni::{Icon, MenuItem, Tray, TrayService};
    use tracing::warn;

    use super::{decode_png_rgba, Arc, Sender, TrayCommand, TRAY_ICON_24_PNG, TRAY_ICON_32_PNG};

    pub struct Handle(ksni::Handle<CamBridgeTray>);

    impl Drop for Handle {
        fn drop(&mut self) {
            self.0.shutdown();
        }
    }

    struct CamBridgeTray {
        tx: Sender<TrayCommand>,
        repaint: Arc<dyn Fn() + Send + Sync>,
        pixmaps: Vec<Icon>,
    }

    impl CamBridgeTray {
        fn send(&self, cmd: TrayCommand) {
            let _ = self.tx.send(cmd);
            (self.repaint)();
        }
    }

    fn to_argb_icon(bytes: &[u8]) -> Option<Icon> {
        let (w, h, mut data) = decode_png_rgba(bytes)?;
        for px in data.as_chunks_mut::<4>().0 {
            // RGBA -> ARGB (network byte order for StatusNotifierItem)
            let [r, g, b, a] = *px;
            *px = [a, r, g, b];
        }
        Some(Icon {
            width: w as i32,
            height: h as i32,
            data,
        })
    }

    impl Tray for CamBridgeTray {
        fn id(&self) -> String {
            "cambridge".to_owned()
        }

        fn title(&self) -> String {
            "CamBridge".to_owned()
        }

        fn icon_name(&self) -> String {
            "cambridge".to_owned()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            self.pixmaps.clone()
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.send(TrayCommand::Show);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            vec![
                StandardItem {
                    label: "Show CamBridge".to_owned(),
                    activate: Box::new(|this: &mut Self| this.send(TrayCommand::Show)),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Quit".to_owned(),
                    activate: Box::new(|this: &mut Self| this.send(TrayCommand::Quit)),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub fn spawn(
        tx: Sender<TrayCommand>,
        repaint: Arc<dyn Fn() + Send + Sync>,
        _hwnd: Option<isize>,
    ) -> Option<Handle> {
        let pixmaps = [TRAY_ICON_24_PNG, TRAY_ICON_32_PNG]
            .into_iter()
            .filter_map(to_argb_icon)
            .collect();
        let service = TrayService::new(CamBridgeTray {
            tx,
            repaint,
            pixmaps,
        });
        let handle = service.handle();
        if let Err(e) = std::thread::Builder::new()
            .name("cambridge-tray".to_owned())
            .spawn(move || {
                if let Err(e) = service.run() {
                    warn!("system tray unavailable: {e}");
                }
            })
        {
            warn!("could not start system tray thread: {e}");
            return None;
        }
        Some(Handle(handle))
    }
}

#[cfg(windows)]
mod imp {
    use tracing::warn;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    use super::{decode_png_rgba, Arc, Sender, TrayCommand, TRAY_ICON_24_PNG};

    pub struct Handle(#[allow(dead_code)] TrayIcon);

    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;
    const WM_CLOSE: u32 = 0x0010;

    #[link(name = "user32")]
    extern "system" {
        fn ShowWindow(hwnd: isize, cmd_show: i32) -> i32;
        fn IsIconic(hwnd: isize) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    }

    fn restore_window(hwnd: isize) {
        unsafe {
            let cmd = if IsIconic(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            ShowWindow(hwnd, cmd);
            SetForegroundWindow(hwnd);
        }
    }

    fn quit_window(hwnd: isize) {
        unsafe {
            // Hidden windows do not receive WM_PAINT, which eframe needs to process Quit.
            ShowWindow(hwnd, SW_SHOW);
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }

    pub fn spawn(
        tx: Sender<TrayCommand>,
        repaint: Arc<dyn Fn() + Send + Sync>,
        hwnd: Option<isize>,
    ) -> Option<Handle> {
        let hwnd = hwnd.filter(|&h| h != 0)?;
        let (w, h, rgba) = decode_png_rgba(TRAY_ICON_24_PNG)?;
        let icon = match Icon::from_rgba(rgba, w, h) {
            Ok(i) => i,
            Err(e) => {
                warn!("could not create tray icon: {e}");
                return None;
            }
        };

        let menu = Menu::new();
        let show_item = MenuItem::new("Show CamBridge", true, None);
        let quit_item = MenuItem::new("Quit", true, None);
        let show_id = show_item.id().clone();
        let quit_id = quit_item.id().clone();
        let _ = menu.append(&show_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit_item);

        let tray = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("CamBridge")
            .with_icon(icon)
            .build()
        {
            Ok(t) => t,
            Err(e) => {
                warn!("could not create Windows tray icon: {e}");
                return None;
            }
        };

        let tx_click = tx.clone();
        let repaint_click = Arc::clone(&repaint);
        TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
            let show = matches!(
                ev,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if show {
                restore_window(hwnd);
                let _ = tx_click.send(TrayCommand::Show);
                (repaint_click)();
            }
        }));

        MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
            if ev.id == show_id {
                restore_window(hwnd);
                let _ = tx.send(TrayCommand::Show);
                (repaint)();
            } else if ev.id == quit_id {
                let _ = tx.send(TrayCommand::Quit);
                quit_window(hwnd);
                (repaint)();
            }
        }));

        Some(Handle(tray))
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use super::{Arc, Sender, TrayCommand};
    pub struct Handle;
    pub fn spawn(
        _tx: Sender<TrayCommand>,
        _repaint: Arc<dyn Fn() + Send + Sync>,
        _hwnd: Option<isize>,
    ) -> Option<Handle> {
        None
    }
}
