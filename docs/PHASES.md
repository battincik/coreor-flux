# Six phases
1. Foundation: Rust/Tauri/React, SQLite, Axum, authenticated WebSocket, setup, real torrent transfer, selection, resume, daemon/tray, localization infrastructure, CI.
2. Torrent management: protocol capability tests, trackers/peers, priorities, queue, creation/hash, speed/seed rules, categories/tags/search/saved filters, history, cache/disk performance.
3. Remote access: HTTPS, port/tunnels, accounts/roles/folders, optional MFA, sessions, access security, remote filesystem, media.
4. Security: VPN/kill switch/interface, leak checks, proxy/blocklist, AV/quarantine, metadata and filesystem hardening, privacy, network diagnostics.
5. Analytics/automation/localization: real live/history graphs, RSS and custom sources, rule engine, notifications, backup/import, CLI and 12 complete locales.
6. Release: signed updater, rollback, custom installer, all packages, portable/headless/Docker, SBOM, 168-hour stability, benchmarks and documentation.

Each phase requires passing tests before being marked complete. Stable release requires every V1 feature implemented, no demos, no known critical/high security defects, verified rollback, full translation coverage and real platform tests.

## Implementation status (not release acceptance)
- Phase 1: foundation implementation complete; real sign-in/reboot and packaged acceptance remain pending.
- Phase 2: native libtorrent selected as the default build, legacy compatibility remains explicit; physical LAN and current-revision regression acceptance remain pending.
- Phase 3: active implementation. No release or test gate is waived.
