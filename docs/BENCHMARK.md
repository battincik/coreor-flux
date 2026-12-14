# Phase 2 physical benchmark procedure
Run on two trusted machines connected over the same controlled LAN. Do not expose the peer port to the Internet. The fixture is generated locally and contains no user data. No DHT, LSD, UPnP, NAT-PMP or trackers are enabled. Use a new empty folder for each run and a separate .torrent path.

Build:
```sh
cargo build --release --manifest-path crates/engine-native/Cargo.toml --example lan_benchmark
```

On host A (replace addresses with your actual LAN interface):
```sh
cargo run --release --manifest-path crates/engine-native/Cargo.toml --example lan_benchmark -- seed /mnt/ssd/flux-seed 192.168.1.10:51413 /tmp/flux-bench.torrent 4096
```

Copy the generated torrent metadata to host B. On host B:
```sh
cargo run --release --manifest-path crates/engine-native/Cargo.toml --example lan_benchmark -- receive /mnt/ssd/flux-receive 192.168.1.11:51414 /tmp/flux-bench.torrent 192.168.1.10:51413
```

Record the actual negotiated link speed, measured LAN baseline, OS, CPU, physical disk type, build commit, and emitted FLUX_LAN_BENCHMARK. Repeat three times per SSD/HDD and use fresh destination directories. On Linux the harness measures startup time, CPU ticks and RSS; convert CPU ticks using getconf CLK_TCK. On other platforms use OS process instrumentation separately. End-to-end target: sustained >=900 Mbit/s on a confirmed gigabit LAN and adequate SSDs, not on loopback or a slow HDD. Never claim a result for an unexecuted benchmark. Compare data integrity and aggregate speeds, not peak alone. The benchmark runs the native wrapper, not the complete daemon/UI; full-process idle targets need separate measurements.
