# CamBridge

CamBridge is a native Rust desktop app that turns an Android phone or an iPhone into a low-latency HD webcam over your local network. Scan a QR code to stream from your phone's browser over WebRTC. There's no mobile app or account to set up.

On Linux, the CamBridge virtual webcam works with apps such as OBS, Discord, Microsoft Teams, and Google Meet. On Windows, CamBridge provides a per-user DirectShow virtual camera.

## Installation Guide

Download the x86-64 build for your computer from this repository's **Releases** page.

### Linux

1. Download `CamBridge-linux-x86_64.AppImage` and run these commands from your download folder.

   ```sh
   chmod +x CamBridge-linux-x86_64.AppImage
   ./CamBridge-linux-x86_64.AppImage
   ```

   If the AppImage reports a FUSE error, see the [AppImage troubleshooting guide](https://docs.appimage.org/user-guide/troubleshooting/fuse.html).
2. For virtual webcam output, install `v4l2loopback` and the kernel headers for your running kernel:
   - **Ubuntu / Debian:**
     ```sh
     sudo apt install v4l2loopback-dkms "linux-headers-$(uname -r)"
     ```
   - **Arch Linux:** (replace `linux-headers` if you use another kernel such as `linux-lts`)
     ```sh
     sudo pacman -S v4l2loopback-dkms linux-headers
     ```
   - **Fedora** (with RPM Fusion enabled):
     ```sh
     sudo dnf install v4l2loopback kernel-devel
     ```
   - **NixOS** (`configuration.nix`):
     ```nix
     boot.extraModulePackages = [ config.boot.kernelPackages.v4l2loopback ];
     boot.kernelModules = [ "v4l2loopback" ];
     ```

   With Secure Boot enabled, the kernel module must be signed and trusted.
3. In CamBridge, select **Set up automatically** under **Virtual webcam** if the device is offline. Choose **Set up + load at boot** to load the module on startup. If automatic setup is unavailable, load it manually:

   ```sh
   sudo modprobe v4l2loopback devices=1 video_nr=10 card_label=CamBridge exclusive_caps=1
   ```

### Windows

1. Run `CamBridge-windows-x86_64.exe`, or extract `CamBridge-windows-x86_64.zip` and run `cambridge.exe`.
2. If Windows Firewall prompts you, allow CamBridge on **Private networks**.
3. Under **Virtual webcam**, select **Set up automatically** to register the DirectShow camera for your Windows account before streaming. Run setup again if CamBridge offers it after an upgrade, then restart any apps that were already using the camera.

## Usage Guide

1. Connect the phone and computer to the same local network, open CamBridge, and make sure the **Virtual webcam** / DirectShow camera is set up first (**Set up automatically** if it shows offline) — streaming before the virtual camera is set up can cause FPS stutter or lag.
2. Scan the QR code and open the link on your phone (use **Refresh QR** if your computer's network or IP changes). Your browser may show an HTTPS certificate warning on the first connection. If the page or camera is blocked, see [INSTALL-CA.md](INSTALL-CA.md) or [TRUSTED-CERT.md](TRUSTED-CERT.md).
3. Allow camera access, choose landscape or portrait, select 720p or 1080p and a quality setting, then tap **Start streaming**.
4. Select the feed on your computer:
   - **Linux:** Choose **CamBridge** in your app's camera settings. In OBS, add a **Video Capture Device (V4L2)** source and select **CamBridge**.
   - **Windows:** Choose **CamBridge** in your app's camera settings. In OBS, add a **Video Capture Device** source and select **CamBridge**.

If a Windows app cannot see the DirectShow camera, enable **Clean preview window** in CamBridge. In OBS, add a **Window Capture** source for **CamBridge Preview**, click **Start Virtual Camera**, and select **OBS Virtual Camera** in the other app.

Use the desktop controls to rotate, mirror, or flip the picture. **Take Screenshot** saves a full-resolution PNG to your Pictures folder.

If the phone cannot connect, check that the network allows devices to reach each other. If your computer has a firewall, allow TCP port `8443` and UDP ports `50000–50100` on your local network.

## Limitations

- CamBridge streams video only. Select your computer's microphone separately.
- The built-in virtual webcam requires `v4l2loopback` on Linux. Windows apps need DirectShow support to open the CamBridge camera directly.
- Desktop release builds are available for x86-64 Linux and Windows. Android and iOS are supported as camera sources.
- CamBridge accepts H.264 video. Available capture resolutions depend on the phone and browser.
- On Linux, an app using the camera may hold the current resolution or orientation. Close that app, then select **Retry format change** in CamBridge.

## Licensing

CamBridge is licensed under the GNU General Public License, version 3.0 only (`GPL-3.0-only`). See [LICENSE](LICENSE) for the full text.
