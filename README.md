# Coreor Flux

Lightweight, secure, local-first Rust torrent client. Apache-2.0.

**Development snapshot — not a production release.** Use localhost only. V1 development uses one branch (`v1`) and one draft PR to `main`. No demo data or claims of completed features without verification.

## Run locally
The default daemon requires the native C++ build prerequisites described below. Use `--no-default-features` explicitly for a legacy-only development build.
```sh
npm --prefix apps/web install
npm --prefix apps/web run build
cargo test --workspace --no-default-features
cargo run -p fluxd -- --port 9091 --data ./data --downloads ./downloads
```
Open http://127.0.0.1:9091 and enter the one-time setup code printed locally. VPN-required mode remains locked until real enforcement is available. Do not expose the port via tunnels. The Tauri shell is a preliminary separate crate and requires a running daemon.

## Documentation
- [Approved project decisions](docs/PROJECT.md)
- [V1 scope](docs/roadmap/V1.md)
- [V2 scope](docs/roadmap/V2.md)
- [Six phases](docs/PHASES.md)
- [Verification](docs/VALIDATION.md)
- [Security](SECURITY.md)

### Direct-mode startup network settings
Optional CLI parameters: `--peer-port 51413` enables incoming TCP/uTP on the distinct torrent port (default 0, listener off); `--disable-dht`, `--disable-trackers`, `--enable-lsd`, `--ipv4-only`, `--peer-limit 200`. UPnP remains disabled. These settings are startup-only and currently have no web configuration page. DHT routing persistence is disabled to avoid upstream writing outside the app data root. VPN-required mode never starts the torrent session.

### Phase 3 development access
After completing setup locally, an administrator may start with `--remote-origin https://your-host.example` and configure a trusted reverse proxy to `http://127.0.0.1:9091`, preserving Host. The daemon always binds loopback. Non-local writes require the exact HTTPS Origin; remote setup is denied. Forwarded client-IP headers are not trusted as authentication. This is a development-only private-network integration; do not expose publicly until security gates pass. Accounts and sessions are local; the first username is `admin`.

### Default native engine and legacy compatibility
`cargo run -p fluxd -- --data ./native-data --downloads ./native-downloads` builds against libtorrent by default. Use a fresh data and download directory, or explicitly migrate existing librqbit data using the offline migration procedure below. `cargo run -p fluxd --no-default-features -- --data ./legacy-data --downloads ./legacy-downloads` remains available for legacy compatibility and migration preparation. Native build requires C++17, CMake, Boost headers and OpenSSL development libraries. Native backend tests are a separate CI job; this is not a stable distribution.

Authenticated `/api/events` WebSocket uses subprotocols `flux.v1` and `auth.<session token>`; browser uses same-origin WS/WSS and falls back to HTTP when unavailable. The remote access screen reads local tunnel-client status only; no command execution endpoint accepts arbitrary input.

### Optional 2FA
Open Account security after login, re-enter the password, add the displayed key to a TOTP authenticator (6 digits, SHA-1, 30 seconds), and confirm the code. Save the ten one-time recovery codes offline. Login accepts a current code or a recovery code when 2FA is enabled. Enrollment expires after ten minutes; enabling or disabling revokes other sessions. TOTP secrets are stored in the local data directory; protect it with OS permissions and disk encryption. Passkeys are not implemented yet.

### Desktop development launcher
Build `cargo build --manifest-path apps/desktop/src-tauri/Cargo.toml`. Run `coreor-flux-desktop --port 9091` to attach to a running local daemon. To launch one from the desktop use `--daemon /absolute/path/to/fluxd --data ./data --downloads ./downloads --web ./apps/web/dist`. Setup code stays in the launching console. Closing the window hides it in the tray; Exit closes a managed child through its private stdin pipe unless `--keep-daemon` is set. Existing independently started daemons are never stopped by the launcher. OS autostart, packaged installer and interactive tray testing are not yet verified.

### Experimental existing tunnel clients and FFmpeg
Configure explicit absolute `--tailscale`, `--cloudflared`, and/or `--ffmpeg` executable paths. Tunnel control is available only to the local administrator, requires password/MFA and an already configured approved HTTPS origin. Existing Tailscale Serve configuration is never overwritten; only the app-owned foreground process is stopped. For Cloudflare, set a private named tunnel and correct ingress in the provider first; tokens are not persisted. Do not expose the development daemon publicly. FFmpeg streams bounded fragmented MP4 without seeking.

Desktop tray exit options distinguish stopping an owned daemon from leaving it running. Closing the window still hides it. Reopen a retained daemon with `coreor-flux-desktop --port 9091` (without `--daemon`); an explicit managed launch refuses an occupied port. Autostart registration starts the launcher at sign-in, not a privileged OS service.

### Offline native migration (qualification stage)
Back up the entire data directory, remove queue memberships, resolve all magnet metadata, pause every transfer and stop the daemon. With a native-engine build use `fluxd --data /path/to/data --downloads /path/to/downloads --migrate-to-native` and confirm `MIGRATE` locally. The operation preserves the original librqbit JSON, metainfo, payload files, account data and IDs; it aborts on incompatible file layouts or tracker configuration rather than moving files. Migrated transfers are paused and must be rechecked before resuming. Remote access is disabled. Reverse migration and conversion of old fast-resume bitfields/lifetime counters are not supported. Do not use on valuable data until qualification has passed.
