# Installing the CamBridge certificate on your phone

This is optional. It removes the browser's certificate warning and fixes browsers that refuse to give
camera access on a page with an untrusted certificate. You do it once per phone.

## Why there is no certificate inside the download

Each CamBridge install creates its **own** certificate authority (CA) the first time it runs, in
`~/.config/cambridge/`. A CA bundled with the app would share one private key between all users, and anyone
with the app could then impersonate your server to a phone that trusted it. Only the public certificate
(`cambridge-ca.crt`) ever leaves your PC. Never share `ca-key.pem`.

## Step 1: get the certificate file onto the phone

Pick whichever works:

- **In the app:** open *Certificate help* in the left panel and press
  **Save cambridge-ca.crt to Downloads**.
- **From a terminal:** `cambridge --export-ca` (or `cambridge --export-ca /some/folder`).
- **Direct download:** `https://<pc-ip>:8443/ca.crt` in the phone's browser (tap through the warning).

Then move `cambridge-ca.crt` to the phone: USB cable, AirDrop (Apple), email to yourself, a cloud drive,
KDE Connect, or `adb push cambridge-ca.crt /sdcard/Download/`.

## Step 2a: Android

Android will not install certificates from a browser download prompt; use the system settings:

1. Open **Settings**. Search for **"CA certificate"** (the fastest route), or go to
   *Security (or Security & privacy) > More security settings > Encryption & credentials*.
2. Tap **Install a certificate > CA certificate**.
3. Tap **Install anyway** on the warning. This is expected, because you created this CA yourself.
4. Select `cambridge-ca.crt` (usually in *Downloads*).
5. Open `https://<pc-ip>:8443` in **Chrome or Samsung Internet**; the warning should be gone.

Notes: Firefox for Android ignores user-installed certificates unless
*Settings > Advanced > Use third party CA certificates* is on. The menu names differ a little between
manufacturers. You may need to set a screen lock first; Android requires one before installing a CA.

## Step 2b: iOS / iPadOS

1. Get the file onto the iPhone: AirDrop it, email it, or put it in iCloud Drive and open it in **Files**.
   (Or open `https://<pc-ip>:8443/ca.crt` in **Safari** and tap Allow when asked to download a profile.)
2. Tap the file. iOS says **"Profile Downloaded"**.
3. Open **Settings > General > VPN & Device Management**, tap **CamBridge Local CA**, tap **Install**,
   and enter your passcode.
4. **This step is easy to miss:** go to **Settings > General > About > Certificate Trust Settings** and turn
   **on** the switch for *CamBridge Local CA*. Installing alone does not make it trusted.
5. Open `https://<pc-ip>:8443` in Safari. If the camera was blocked before, check
   *Settings > Safari > Camera* is set to Ask or Allow.

## Removing it later

- **Android:** Settings > Security > Encryption & credentials > User credentials (or *Trusted credentials >
  User*) > CamBridge Local CA > Remove.
- **iOS:** Settings > General > VPN & Device Management > CamBridge Local CA > Remove Profile.
- **PC:** delete `~/.config/cambridge/` to create a brand-new CA on the next start. Phones that trusted the
  old one will need the new file.
