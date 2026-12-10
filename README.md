# Coreor Flux

Lightweight, secure, local-first Rust torrent client. Apache-2.0.

**Development snapshot — not a production release.** Use localhost only. V1 development uses one branch (`v1`) and one draft PR to `main`. No demo data or claims of completed features without verification.

## Run locally
```sh
npm --prefix apps/web install
npm --prefix apps/web run build
cargo test --workspace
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
