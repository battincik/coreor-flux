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
