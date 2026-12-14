#!/usr/bin/env bash
set -euo pipefail
: "${RLT_PREBUILT_DIR:?Set RLT_PREBUILT_DIR}"
case "${1:-}" in
  resolve)
    cargo metadata --manifest-path crates/engine-native/Cargo.toml --format-version 1 > "$RUNNER_TEMP/flux-native-metadata.json"
    python3 - "$RUNNER_TEMP/flux-native-metadata.json" <<'PY' >> "$GITHUB_ENV"
import json, pathlib, sys
data=json.load(open(sys.argv[1]))
items=[p for p in data["packages"] if p["name"]=="frostwire-rlibtorrent-sys"]
assert len(items)==1 and items[0]["version"]=="0.2.0",items
print("FLUX_RLT_SOURCE="+str(pathlib.Path(items[0]["manifest_path"]).parent))
PY
    source_dir="$(sed -n 's/^FLUX_RLT_SOURCE=//p' "$GITHUB_ENV" | tail -1)"
    key="$( { echo "native-ci-v2"; sha256sum "$source_dir/Cargo.toml"; cat "$source_dir/libtorrent/REVISION"; sha256sum "$source_dir/native/CMakeLists.txt" "$source_dir/native/rlt.cpp" "$source_dir/native/rlt.h" scripts/ci/native-prebuild.sh; c++ --version; cmake --version; dpkg-query -W libboost-dev libssl-dev; rustc -Vv; } | sha256sum | cut -d' ' -f1)"
    echo "key=$key" >> "$GITHUB_OUTPUT"
    ;;
  build)
    : "${FLUX_RLT_SOURCE:?Resolve first}"
    cmake -S "$FLUX_RLT_SOURCE/native" -B "$RLT_PREBUILT_DIR" -G Ninja \
      -DCMAKE_BUILD_TYPE=Release \
      -DRLT_LIBTORRENT_DIR="$FLUX_RLT_SOURCE/libtorrent" \
      -DRLT_WEBTORRENT=OFF \
      -DRLT_LT_REVISION="$(cat "$FLUX_RLT_SOURCE/libtorrent/REVISION")" \
      -DCMAKE_POLICY_VERSION_MINIMUM=3.5
    jobs="$(nproc)"
    # Bound C++ compiler concurrency to keep memory pressure predictable.
    if (( jobs > 4 )); then jobs=4; fi
    cmake --build "$RLT_PREBUILT_DIR" --target rlt --parallel "$jobs"
    ;;
  verify)
    test -s "$RLT_PREBUILT_DIR/librlt.a"
    test -s "$RLT_PREBUILT_DIR/libtorrent/libtorrent-rasterbar.a"
    test -s "$RLT_PREBUILT_DIR/CMakeCache.txt"
    ar t "$RLT_PREBUILT_DIR/librlt.a" >/dev/null
    ar t "$RLT_PREBUILT_DIR/libtorrent/libtorrent-rasterbar.a" >/dev/null
    du -sh "$RLT_PREBUILT_DIR"
    ;;
  *) echo "Usage: $0 resolve|build|verify" >&2; exit 2;;
esac
