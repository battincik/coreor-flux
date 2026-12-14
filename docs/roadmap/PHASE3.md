# Phase 3 — Remote access and media

Phase 2 default-engine switch and physical LAN qualification are intentionally deferred, not marked complete.

## Existing implementation
- HTTPS reverse-proxy origin, configurable loopback port, origin-bound sessions, remote disable.
- Admin/operator/viewer roles, isolated account directories and torrent ownership.
- TOTP, recovery codes, session revoke, local account recovery, read-only API keys.
- Remote file listing, directory creation, rename, non-recursive deletion, HTTP Range, subtitles and playback positions.
- Optional bounded FFmpeg, WebSocket updates, existing-client Tailscale/Cloudflare tunnel management.

## Current increment
- Shared transfer concurrency ceiling, active stream authorization revalidation and real revocation regression test.

## Remaining gates
- Actual HTTPS reverse-proxy and mobile browser acceptance, including real TLS and revoked credentials.
- Actual Tailscale/Cloudflare provider integration; no public exposure before security review.
- Better file manager navigation, search, download filenames, file operations and playback library.
- Media bandwidth profiles, transcode seeking and browser playback verification.
- Passkeys and write-scoped API credentials only with explicit least-privilege design.
- Complete audit coverage, role isolation and cross-platform regression tests.

No phase completion until mandatory gates are verified.

## Latest implementation increment
- Bounded directory usage and media library scans, Turkish/English UI, direct playback and three fixed FFmpeg quality profiles.
- Remaining: real TLS/provider acceptance, passkeys, advanced API scopes, quotas, transcode seeking/hardware acceleration, bulk operations and final regression.

- Multi-selection and bounded batch file copy/move/delete with independent outcomes implemented; recursive directory copying and durable jobs still outstanding.

- Bounded recursive folder copy implemented; durable jobs and cross-device move remain outstanding.
