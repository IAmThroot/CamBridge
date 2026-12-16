//! Virtual webcam output.
//!
//! Linux: writes YUYV frames into a `v4l2loopback` device. Other platforms have no equivalent
//! driver that an ordinary program can feed, so the writer reports "unsupported" there.

pub use imp::{find_cambridge_device, setup_module, V4l2Error, V4l2Writer};

/// Trailing digits of `/dev/videoN` (falls back to 10).
#[cfg(target_os = "linux")]
pub fn video_nr(device_path: &str) -> String {
    let reversed: String = device_path
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect();
    let digits: String = reversed.chars().rev().collect();
    if digits.is_empty() {
        "10".to_owned()
    } else {
        digits
    }
}

#[cfg(target_os = "linux")]
pub fn modprobe_options(device_path: &str) -> String {
    format!(
        "devices=1 video_nr={} card_label=\"CamBridge\" exclusive_caps=1",
        video_nr(device_path)
    )
}

#[cfg(target_os = "linux")]
pub fn modprobe_command(device_path: &str) -> String {
    format!(
        "sudo modprobe v4l2loopback {}",
        modprobe_options(device_path)
    )
}

/// Result of the automatic virtual-camera setup.
#[allow(dead_code)]
pub struct SetupReport {
    pub message: String,
    /// Set when a different, already existing CamBridge device should be used instead.
    pub device: Option<String>,
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs;
    use std::io;
    use std::os::raw::c_int;
    use std::path::Path;
    use std::process::Command;

    use anyhow::{bail, Context};
    use thiserror::Error;
    use v4l::format::{Format, FourCC};
    use v4l::video::Output;
    use v4l::Device;

    use super::{modprobe_options, video_nr, SetupReport};

    #[derive(Debug, Error)]
    pub enum V4l2Error {
        #[error("device {0} does not exist (is the v4l2loopback module loaded?)")]
        NotFound(String),
        #[error("permission denied opening {0} (add your user to the `video` group and re-login)")]
        PermissionDenied(String),
        #[error("could not open {path}: {source}")]
        Open {
            path: String,
            #[source]
            source: io::Error,
        },
        #[error("{path} did not accept YUYV {width}x{height}: {reason}")]
        Format {
            path: String,
            width: u32,
            height: u32,
            reason: String,
        },
        #[error("writing to the V4L2 device failed: {0}")]
        Write(#[source] io::Error),
    }

    impl V4l2Error {
        /// True when the user most likely needs to load the `v4l2loopback` module.
        pub fn needs_setup(&self) -> bool {
            matches!(self, V4l2Error::NotFound(_))
        }

        pub fn is_unsupported(&self) -> bool {
            false
        }
    }

    /// Writes raw YUYV frames into a v4l2loopback output device.
    pub struct V4l2Writer {
        _dev: Device,
        fd: c_int,
        width: u32,
        height: u32,
        frame_len: usize,
        black_frame: Vec<u8>,
    }

    impl V4l2Writer {
        pub fn open(path: &str, width: u32, height: u32) -> Result<Self, V4l2Error> {
            if !Path::new(path).exists() {
                return Err(V4l2Error::NotFound(path.to_owned()));
            }
            let dev = Device::with_path(path).map_err(|e| match e.kind() {
                io::ErrorKind::PermissionDenied => V4l2Error::PermissionDenied(path.to_owned()),
                _ => V4l2Error::Open {
                    path: path.to_owned(),
                    source: e,
                },
            })?;

            let yuyv = FourCC::new(b"YUYV");
            let fmt_err = |reason: String| V4l2Error::Format {
                path: path.to_owned(),
                width,
                height,
                reason,
            };
            let got = Output::set_format(&dev, &Format::new(width, height, yuyv))
                .map_err(|e| fmt_err(e.to_string()))?;

            if got.fourcc != yuyv {
                return Err(fmt_err(format!("driver selected {} instead", got.fourcc)));
            }
            if got.width == 0 || got.height == 0 || got.width % 2 != 0 {
                return Err(fmt_err(format!(
                    "unusable size {}x{}",
                    got.width, got.height
                )));
            }
            if got.stride != 0 && got.stride != got.width * 2 {
                return Err(fmt_err(format!("unsupported line stride {}", got.stride)));
            }

            let fd = dev.handle().fd();
            let frame_len = got.width as usize * got.height as usize * 2;
            let black_frame = [16u8, 128, 16, 128]
                .iter()
                .copied()
                .cycle()
                .take(frame_len)
                .collect();
            Ok(Self {
                _dev: dev,
                fd,
                width: got.width,
                height: got.height,
                frame_len,
                black_frame,
            })
        }

        pub fn width(&self) -> u32 {
            self.width
        }

        pub fn height(&self) -> u32 {
            self.height
        }

        /// Write one full YUYV frame.
        pub fn write_frame(&mut self, data: &[u8]) -> Result<(), V4l2Error> {
            self.write_raw(data)
        }

        fn write_raw(&self, data: &[u8]) -> Result<(), V4l2Error> {
            if data.len() != self.frame_len {
                return Err(V4l2Error::Write(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("frame is {} bytes, expected {}", data.len(), self.frame_len),
                )));
            }
            let mut written = 0usize;
            while written < data.len() {
                let rest = &data[written..];
                // SAFETY: `rest` is a valid, initialised slice for `rest.len()` bytes and
                // `self.fd` stays open for as long as `self._dev` is alive.
                let n = unsafe { libc::write(self.fd, rest.as_ptr().cast(), rest.len()) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(V4l2Error::Write(err));
                }
                if n == 0 {
                    return Err(V4l2Error::Write(io::ErrorKind::WriteZero.into()));
                }
                written += n as usize;
            }
            Ok(())
        }

        /// One black frame: keeps consumers alive while no phone is streaming.
        pub fn write_black(&mut self) -> Result<(), V4l2Error> {
            self.write_raw(&self.black_frame)
        }
    }

    /// Finds an existing loopback device whose card label is "CamBridge".
    pub fn find_cambridge_device() -> Option<String> {
        let mut found: Vec<String> = fs::read_dir("/sys/class/video4linux")
            .ok()?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let name = fs::read_to_string(entry.path().join("name")).ok()?;
                name.trim()
                    .eq_ignore_ascii_case("cambridge")
                    .then(|| format!("/dev/{}", entry.file_name().to_string_lossy()))
            })
            .collect();
        // Numeric sort on the video number: lexicographic order would pick
        // /dev/video10 ahead of /dev/video2.
        found.sort_by(|a, b| {
            let num = |p: &String| video_nr(p).parse::<u64>().unwrap_or(u64::MAX);
            num(a).cmp(&num(b)).then_with(|| a.cmp(b))
        });
        found.into_iter().next()
    }

    /// Shell run as root by `setup_module` (placeholders: DEVICE, MODOPTS).
    const LOAD_SCRIPT: &str = r#"modprobe v4l2loopback MODOPTS || exit 1
i=0; while [ ! -e DEVICE ] && [ $i -lt 20 ]; do sleep 0.2; i=$((i+1)); done
[ -e DEVICE ] || exit 3
"#;

    /// Boot configuration, appended when `persist` is requested. Module options and boot loading are
    /// decided separately, every write is checked, and existing configuration is never modified.
    /// Only active `*.conf` files count (backups such as `local.conf.bak` are ignored, like systemd and
    /// modprobe do); the legacy `/etc/modules` file is checked on its own.
    const PERSIST_SCRIPT: &str = r#"OPTS_RE='^[[:space:]]*options[[:space:]]+v4l2loopback([[:space:]]|$)'
LOAD_RE='^[[:space:]]*v4l2loopback[[:space:]]*$'
if grep -rqsE --include='*.conf' --exclude=cambridge-v4l2loopback.conf "$OPTS_RE" /etc/modprobe.d /run/modprobe.d; then
  echo OPTIONS_EXISTS
else
  printf 'options v4l2loopback %s\n' 'MODOPTS' > /etc/modprobe.d/cambridge-v4l2loopback.conf || exit 4
  echo OPTIONS_WRITTEN
fi
if grep -rqsE --include='*.conf' --exclude=cambridge-v4l2loopback.conf "$LOAD_RE" /etc/modules-load.d /run/modules-load.d \
   || grep -qsE "$LOAD_RE" /etc/modules; then
  echo LOAD_EXISTS
else
  printf 'v4l2loopback\n' > /etc/modules-load.d/cambridge-v4l2loopback.conf || exit 5
  echo LOAD_WRITTEN
fi
"#;

    /// Load the v4l2loopback module through polkit (graphical password prompt) and verify that the
    /// requested device really appeared. With `persist`, also set it up to load at boot.
    pub fn setup_module(device_path: &str, persist: bool) -> anyhow::Result<SetupReport> {
        // The path ends up in a root shell script, so accept nothing but /dev/video<digits>.
        let Some(nr) = device_path
            .strip_prefix("/dev/video")
            .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        else {
            bail!("automatic setup supports device paths like /dev/video10 only");
        };
        let dev = format!("/dev/video{nr}");
        let opts = modprobe_options(device_path);

        let mut script = LOAD_SCRIPT
            .replace("DEVICE", &dev)
            .replace("MODOPTS", &opts);
        if persist {
            script.push_str(&PERSIST_SCRIPT.replace("MODOPTS", &opts));
        }

        let output = Command::new("pkexec")
            .args(["sh", "-c", &script])
            .output()
            .context("could not run `pkexec` (install polkit, or run the modprobe command in a terminal)")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();

        match output.status.code() {
            Some(0) => {
                let mut notes: Vec<String> = Vec::new();
                if persist {
                    if stdout.contains("OPTIONS_WRITTEN") {
                        notes.push("Boot options saved.".to_owned());
                    } else if stdout.contains("OPTIONS_EXISTS") {
                        notes.push(format!(
                            "Existing v4l2loopback boot options were left unchanged; they should contain: options v4l2loopback {opts}."
                        ));
                    }
                    if stdout.contains("LOAD_WRITTEN") {
                        notes.push("It will load at every boot.".to_owned());
                    } else if stdout.contains("LOAD_EXISTS") {
                        notes.push("An existing boot entry already loads it.".to_owned());
                    }
                }
                let message = if notes.is_empty() {
                    format!("Virtual camera ready at {dev}.")
                } else {
                    format!("Virtual camera ready at {dev}. {}", notes.join(" "))
                };
                Ok(SetupReport {
                    message,
                    device: None,
                })
            }
            // modprobe succeeded but the requested device did not appear: the module was already
            // loaded and keeps its old device configuration.
            Some(3) => match find_cambridge_device() {
                Some(existing) => Ok(SetupReport {
                    message: format!(
                        "v4l2loopback was already loaded with different settings. Switched to the existing CamBridge camera at {existing}. Boot configuration was not changed."
                    ),
                    device: Some(existing),
                }),
                None => bail!(
                    "The v4l2loopback module is already loaded with different settings, so {dev} was not created. Close apps that use cameras, run `sudo modprobe -r v4l2loopback`, then try again, or pick an existing device path."
                ),
            },
            Some(4) => bail!(
                "The camera loaded, but the boot options could not be saved, so nothing was set up for boot: {stderr}"
            ),
            Some(5) => bail!(
                "The boot options were saved, but the entry that loads the module at boot could not be written: {stderr}"
            ),
            _ => {
                if stderr.is_empty() {
                    bail!("setup was cancelled or failed ({})", output.status)
                }
                bail!("setup failed: {stderr}")
            }
        }
    }
}

#[cfg(windows)]
#[allow(dead_code)]
mod imp {
    use std::ffi::c_void;
    use std::fs;
    use std::hash::{Hash, Hasher};
    use std::io::Write;
    use std::path::PathBuf;

    use anyhow::{bail, Context};
    use thiserror::Error;

    use super::SetupReport;

    const VCAM_DLL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cambridge_vcam.dll"));
    const SHM_MAGIC: u32 = 0x4341_4D42; // "CAMB"
    const SHM_VERSION: u32 = 3;
    const FRAME_MAPPING: &str = "Local\\CamBridgeVCam_v3";
    const FRAME_MUTEX: &str = "Local\\CamBridgeVCamFrame_v3";
    const PUBLISHER: &str = "Local\\CamBridgeVCamPublisher_v3";
    const MAX_FRAME_BYTES: usize = 1920 * 1080 * 3;
    const SHM_SIZE: usize = std::mem::size_of::<SharedHeader>() + MAX_FRAME_BYTES;

    const HKEY_CURRENT_USER: isize = -2147483647i32 as isize;
    const KEY_READ: u32 = 0x20019;
    const PAGE_READWRITE: u32 = 0x04;
    const FILE_MAP_ALL_ACCESS: u32 = 0xF001F;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_ABANDONED: u32 = 0x80;
    const WAIT_TIMEOUT: u32 = 258;
    const REG_SZ: u32 = 1;
    const REG_BINARY: u32 = 3;

    #[repr(C)]
    struct SharedHeader {
        magic: u32,
        version: u32,
        width: u32,
        height: u32,
        active: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileMappingW(
            hfile: *mut c_void,
            attrs: *const c_void,
            protect: u32,
            max_high: u32,
            max_low: u32,
            name: *const u16,
        ) -> *mut c_void;
        fn MapViewOfFile(
            mapping: *mut c_void,
            access: u32,
            offset_high: u32,
            offset_low: u32,
            bytes: usize,
        ) -> *mut c_void;
        fn UnmapViewOfFile(base: *const c_void) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn CreateMutexW(attrs: *const c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
        fn ReleaseMutex(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }

    struct Handle(*mut c_void);

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    impl Handle {
        fn named_mutex(name: &str) -> std::io::Result<(Self, bool)> {
            let name = wide(name);
            let raw = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
            let error = unsafe { GetLastError() };
            if raw.is_null() {
                return Err(std::io::Error::from_raw_os_error(error as i32));
            }
            Ok((Self(raw), error == ERROR_ALREADY_EXISTS))
        }

        fn lock(&self, millis: u32) -> std::io::Result<Option<MutexGuard<'_>>> {
            match unsafe { WaitForSingleObject(self.0, millis) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(MutexGuard(self))),
                WAIT_TIMEOUT => Ok(None),
                _ => Err(std::io::Error::last_os_error()),
            }
        }
    }

    struct MutexGuard<'a>(&'a Handle);

    impl Drop for MutexGuard<'_> {
        fn drop(&mut self) {
            unsafe { ReleaseMutex(self.0 .0) };
        }
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            subkey: *const u16,
            options: u32,
            sam: u32,
            result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            name: *const u16,
            reserved: *mut u32,
            typ: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn expected_dll() -> Option<PathBuf> {
        let mut fingerprint = std::collections::hash_map::DefaultHasher::new();
        VCAM_DLL.hash(&mut fingerprint);
        Some(dirs::data_local_dir()?.join("CamBridge").join(format!(
            "cambridge_vcam_v3-{:016x}.dll",
            fingerprint.finish()
        )))
    }

    fn register_dll(path: &std::path::Path) -> anyhow::Result<()> {
        const SEARCH_DLL_DIRECTORY: u32 = 0x100;
        const SEARCH_SYSTEM32: u32 = 0x800;
        let name = wide(path.to_str().context("invalid Windows camera DLL path")?);
        let module = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                SEARCH_DLL_DIRECTORY | SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(std::io::Error::last_os_error()).context("load the virtual camera DLL");
        }
        let address = unsafe { GetProcAddress(module, c"DllRegisterServer".as_ptr()) };
        let result = if address.is_null() {
            Err(std::io::Error::last_os_error()).context("find the DLL registration entry point")
        } else {
            // The bundled DLL exports this parameterless COM registration entry point.
            let register: unsafe extern "system" fn() -> i32 =
                unsafe { std::mem::transmute(address) };
            let status = unsafe { register() };
            if status < 0 {
                Err(anyhow::anyhow!(
                    "DirectShow registration failed (HRESULT 0x{:08x})",
                    status as u32
                ))
            } else {
                Ok(())
            }
        };
        unsafe { FreeLibrary(module) };
        result
    }

    fn is_registered(expected: &std::path::Path) -> bool {
        let inproc_key = wide(
            "Software\\Classes\\CLSID\\{7B4C1D90-6E2A-4A5B-9C3E-1F2A3B4C5D6E}\\InprocServer32",
        );
        let mut hk = 0;
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, inproc_key.as_ptr(), 0, KEY_READ, &mut hk) }
            != 0
        {
            return false;
        }
        let mut buf = [0u16; 32768];
        let mut len = std::mem::size_of_val(&buf) as u32;
        let mut kind = 0;
        let rc = unsafe {
            RegQueryValueExW(
                hk,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut kind,
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        unsafe { RegCloseKey(hk) };
        if rc != 0 || kind != REG_SZ || len % 2 != 0 || len < 2 {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..(len as usize / 2)])
            .trim_end_matches('\0')
            .to_owned();
        let path_obj = std::path::Path::new(&path);
        let matches = path_obj == expected
            || expected
                .to_str()
                .is_some_and(|exp| exp.eq_ignore_ascii_case(&path));
        if !matches || fs::read(expected).ok().as_deref() != Some(VCAM_DLL) {
            return false;
        }

        let cat_key = wide(
            "Software\\Classes\\CLSID\\{860BB310-5D01-11d0-BD3B-00A0C911CE86}\\Instance\\{7B4C1D90-6E2A-4A5B-9C3E-1F2A3B4C5D6E}",
        );
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, cat_key.as_ptr(), 0, KEY_READ, &mut hk) } != 0
        {
            return false;
        }
        let name = wide("FilterData");
        let mut data = [0u8; 256];
        let mut len = data.len() as u32;
        let rc = unsafe {
            RegQueryValueExW(
                hk,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                data.as_mut_ptr(),
                &mut len,
            )
        };
        unsafe { RegCloseKey(hk) };
        // A REGFILTER2 header followed by a serialized output pin.
        rc == 0
            && kind == REG_BINARY
            && len >= 24
            && data[..4] == 2u32.to_le_bytes()
            && data[8..12] == 1u32.to_le_bytes()
            && data[16..20] == *b"0pi3"
            && data[20] & 8 != 0
    }

    #[derive(Debug, Error)]
    pub enum V4l2Error {
        #[error("DirectShow virtual camera is not registered yet")]
        NotRegistered,
        #[error("DirectShow virtual camera DLL was not bundled in this build")]
        Unsupported,
        #[error("could not open Windows shared memory: {0}")]
        Open(String),
        #[error("invalid frame size: {0}")]
        Write(String),
    }

    impl V4l2Error {
        pub fn needs_setup(&self) -> bool {
            matches!(self, V4l2Error::NotRegistered)
        }

        pub fn is_unsupported(&self) -> bool {
            matches!(self, V4l2Error::Unsupported)
        }
    }

    pub struct V4l2Writer {
        _mapping: Handle,
        _publisher: Handle,
        frame_mutex: Handle,
        view: *mut u8,
        width: u32,
        height: u32,
        frame_len: usize,
        black_frame: Vec<u8>,
    }

    impl Drop for V4l2Writer {
        fn drop(&mut self) {
            if let Ok(Some(_guard)) = self.frame_mutex.lock(10) {
                unsafe { (*self.view.cast::<SharedHeader>()).active = 0 };
            }
            unsafe { UnmapViewOfFile(self.view.cast()) };
        }
    }

    impl V4l2Writer {
        pub fn open(_path: &str, width: u32, height: u32) -> Result<Self, V4l2Error> {
            if VCAM_DLL.is_empty() {
                return Err(V4l2Error::Unsupported);
            }
            if !expected_dll().is_some_and(|path| is_registered(&path)) {
                return Err(V4l2Error::NotRegistered);
            }
            let frame_len = width as usize * height as usize * 3;
            if frame_len == 0 || frame_len > MAX_FRAME_BYTES {
                return Err(V4l2Error::Write(format!("{width}x{height} exceeds 1080p")));
            }

            let open_error = |error: std::io::Error| V4l2Error::Open(error.to_string());
            let (frame_mutex, _) = Handle::named_mutex(FRAME_MUTEX).map_err(open_error)?;
            let guard = frame_mutex
                .lock(10)
                .map_err(open_error)?
                .ok_or_else(|| V4l2Error::Open("virtual camera frame is busy".to_owned()))?;
            let (publisher, already_exists) = Handle::named_mutex(PUBLISHER).map_err(open_error)?;
            if already_exists {
                return Err(V4l2Error::Open(
                    "another CamBridge instance owns the virtual camera".to_owned(),
                ));
            }
            let name = wide(FRAME_MAPPING);
            let mapping = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    std::ptr::null(),
                    PAGE_READWRITE,
                    0,
                    SHM_SIZE as u32,
                    name.as_ptr(),
                )
            };
            if mapping.is_null() {
                return Err(open_error(std::io::Error::last_os_error()));
            }
            let mapping = Handle(mapping);
            let view = unsafe { MapViewOfFile(mapping.0, FILE_MAP_ALL_ACCESS, 0, 0, SHM_SIZE) }
                .cast::<u8>();
            if view.is_null() {
                return Err(open_error(std::io::Error::last_os_error()));
            }
            unsafe {
                view.cast::<SharedHeader>().write(SharedHeader {
                    magic: SHM_MAGIC,
                    version: SHM_VERSION,
                    width,
                    height,
                    active: 0,
                });
            }
            drop(guard);

            Ok(Self {
                _mapping: mapping,
                _publisher: publisher,
                frame_mutex,
                view,
                width,
                height,
                frame_len,
                black_frame: vec![0u8; frame_len],
            })
        }

        pub fn width(&self) -> u32 {
            self.width
        }

        pub fn height(&self) -> u32 {
            self.height
        }

        pub fn write_frame(&mut self, data: &[u8]) -> Result<(), V4l2Error> {
            self.write_raw(data)
        }

        pub fn write_black(&mut self) -> Result<(), V4l2Error> {
            self.write_raw(&self.black_frame)
        }

        fn write_raw(&self, data: &[u8]) -> Result<(), V4l2Error> {
            if data.len() != self.frame_len {
                return Err(V4l2Error::Write(format!(
                    "frame is {} bytes, expected {}",
                    data.len(),
                    self.frame_len
                )));
            }
            let Some(_guard) = self
                .frame_mutex
                .lock(2)
                .map_err(|e| V4l2Error::Write(e.to_string()))?
            else {
                return Ok(()); // Skip a busy write and keep the last complete snapshot.
            };
            unsafe {
                let dst = self.view.add(std::mem::size_of::<SharedHeader>());
                std::ptr::copy_nonoverlapping(data.as_ptr(), dst, self.frame_len);
                (*self.view.cast::<SharedHeader>()).active = 1;
            }
            Ok(())
        }
    }

    pub fn find_cambridge_device() -> Option<String> {
        Some("CamBridge (DirectShow)".to_owned())
    }

    pub fn setup_module(_device_path: &str, _persist: bool) -> anyhow::Result<SetupReport> {
        if VCAM_DLL.is_empty() {
            bail!("DirectShow virtual camera DLL was not bundled in this build");
        }
        let dll_path = expected_dll().context("cannot determine the local app data directory")?;
        let dir = dll_path
            .parent()
            .context("missing virtual camera installation directory")?;
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let already_valid = fs::read(&dll_path).ok().as_deref() == Some(VCAM_DLL);
        if !already_valid {
            let tmp_path = dir.join(format!("cambridge_vcam_v3.tmp-{}", std::process::id()));
            let write_result = (|| -> anyhow::Result<()> {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&tmp_path)
                    .with_context(|| format!("create {}", tmp_path.display()))?;
                file.write_all(VCAM_DLL)
                    .with_context(|| format!("write {}", tmp_path.display()))?;
                file.sync_all()
                    .with_context(|| format!("sync {}", tmp_path.display()))?;
                drop(file);
                anyhow::ensure!(
                    fs::read(&tmp_path)? == VCAM_DLL,
                    "temporary virtual camera DLL verification failed"
                );
                fs::rename(&tmp_path, &dll_path)
                    .with_context(|| format!("install {}", dll_path.display()))?;
                Ok(())
            })();
            if let Err(error) = write_result {
                let _ = fs::remove_file(&tmp_path);
                if fs::read(&dll_path).ok().as_deref() != Some(VCAM_DLL) {
                    return Err(error);
                }
            }
        }

        register_dll(&dll_path)?;
        anyhow::ensure!(
            is_registered(&dll_path),
            "DirectShow registration did not match the installed camera DLL"
        );
        // Best-effort cleanup: hash-named DLLs from previous versions (and
        // temp files from interrupted setups) otherwise accumulate forever.
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let stale = (name.starts_with("cambridge_vcam_v3-") && name.ends_with(".dll"))
                    || name.starts_with("cambridge_vcam_v3.tmp-");
                if stale && entry.path() != dll_path {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(SetupReport {
            message: "DirectShow virtual camera registered. Restart Discord, Teams, or your browser if it was already open.".to_owned(),
            device: Some("CamBridge (DirectShow)".to_owned()),
        })
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
#[allow(dead_code)]
mod imp {
    use anyhow::bail;
    use thiserror::Error;

    #[derive(Debug, Error)]
    pub enum V4l2Error {
        #[error("a virtual webcam device is not available on this operating system yet. Use \"Clean preview window\" with OBS Window Capture and OBS Virtual Camera")]
        Unsupported,
    }

    impl V4l2Error {
        pub fn needs_setup(&self) -> bool {
            false
        }

        pub fn is_unsupported(&self) -> bool {
            true
        }
    }

    pub struct V4l2Writer;

    impl V4l2Writer {
        pub fn open(_path: &str, _width: u32, _height: u32) -> Result<Self, V4l2Error> {
            Err(V4l2Error::Unsupported)
        }

        pub fn width(&self) -> u32 {
            0
        }

        pub fn height(&self) -> u32 {
            0
        }

        pub fn write_frame(&mut self, _data: &[u8]) -> Result<(), V4l2Error> {
            Err(V4l2Error::Unsupported)
        }

        pub fn write_black(&mut self) -> Result<(), V4l2Error> {
            Err(V4l2Error::Unsupported)
        }
    }

    pub fn find_cambridge_device() -> Option<String> {
        None
    }

    pub fn setup_module(_device_path: &str, _persist: bool) -> anyhow::Result<super::SetupReport> {
        bail!("virtual camera setup is only available on Linux")
    }
}
