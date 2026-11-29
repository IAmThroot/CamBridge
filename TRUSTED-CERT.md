# No warning, nothing to install on the phone

A browser only trusts a certificate signed by a public authority (e.g. Let's Encrypt) for the exact
hostname in the address. So the only way to get a clean, silent HTTPS page is a real hostname with a real
certificate. This is a one-time setup on the **PC**. The phone needs nothing.

You need a domain name you control (about 10 USD a year; Cloudflare's DNS is free).

## 1. Point a hostname at your PC's LAN IP

Create a DNS **A record**, for example `cam.example.com -> 192.168.1.50` (the PC's local address).
Give the PC a fixed address in your router (DHCP reservation) so the record stays correct.
It is fine for the record to point at a private address; the page is only reachable on your Wi-Fi.

## 2. Get a certificate with the DNS challenge (works for private addresses)

Certbot with the Cloudflare plugin:

```bash
sudo apt install certbot python3-certbot-dns-cloudflare
printf 'dns_cloudflare_api_token = YOUR_TOKEN\n' > ~/.cf.ini && chmod 600 ~/.cf.ini
sudo certbot certonly --dns-cloudflare --dns-cloudflare-credentials ~/.cf.ini -d cam.example.com
```

or [lego](https://go-acme.github.io/lego/) (supports most DNS providers):
`CLOUDFLARE_DNS_API_TOKEN=... lego --email you@example.com --dns cloudflare --domains cam.example.com run`

## 3. Start CamBridge with it

```bash
sudo cp /etc/letsencrypt/live/cam.example.com/{fullchain,privkey}.pem ~/ && sudo chown "$USER" ~/*.pem
cambridge --host cam.example.com --cert ~/fullchain.pem --key ~/privkey.pem
```

The QR code now holds `https://cam.example.com:8443`. Scan it: no warning, no installation.
Let's Encrypt certificates last 90 days; renew with `sudo certbot renew` and copy the files again.

## If the page does not open

- Some routers (FRITZ!Box, OpenWrt, pfSense, many ISP routers) block DNS answers that point to private
  addresses ("DNS rebinding protection"). Add `cam.example.com` to the router's exception list.
- Turn off Android *Private DNS* or a VPN that bypasses your router's DNS.
- The phone needs normal DNS (any resolver) and the same Wi-Fi network as the PC.

## Why not a free shared service?

Services that hand out a certificate for `*.some-service` mostly shared one private key with everyone
(anyone could impersonate the page) and several have been revoked or shut down (traefik.me's shared
certificate was revoked in 2025; LSaaS is offline). CamBridge deliberately does not depend on one.
