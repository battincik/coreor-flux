# Engine capability gate (librqbit 9.1.0)
The current Rust engine is pinned at 9.1.0. Upstream documentation: https://docs.rs/crate/rqbit/9.1.0 ; source: https://github.com/ikatson/rqbit.
- Verified in previous CI: V1 single-file loopback transfer and byte equality, daemon build/security smoke, Linux/Windows/macOS. Not evidence of internet throughput or multi-file resume.
- Upstream advertises DHT, PEX, uTP, IPv6 DHT, private torrents, sequential downloads and rate limits. Coreor Flux still must verify each feature with controlled fixtures; upstream support does not imply product support.
- Upstream documents sequential downloading as its only strategy. The current metadata types are V1-oriented; full BEP 52 V2/hybrid, WebSeed, arbitrary file priorities and protocol encryption are not verified. Do not silently claim support or downgrade requirements.
- Investigate libtorrent Rasterbar adapter for missing mandatory capabilities before declaring Phase 2 complete. Keep engine-independent API/data model, run protocol matrix and choose the adapter that actually passes all required V1 gates. License audit for any linked dependency is mandatory.
- Incoming listeners and UPnP remain disabled in the current development daemon. No remote exposure until Phase 3/4 safeguards pass.
