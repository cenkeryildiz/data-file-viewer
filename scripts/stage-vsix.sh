#!/bin/bash
# D7.1 packaging recipe: stage a clean copy OUTSIDE the session/UUID path, add the native workers,
# generate the licence inventory, run vsce, then inspect the archive with test/package.cjs.
# Installs nothing, publishes nothing. V23 is the first permitted real run.
#
#   scripts/stage-vsix.sh build-workers          # once, under the heavy lock (cold DuckDB release build)
#   scripts/stage-vsix.sh test-native            # native tests with the same DuckDB build; copies the test program to DFV_WORKER_DIR
#   scripts/stage-vsix.sh package OUT.vsix       # stage + vsce + inspect
#   scripts/stage-vsix.sh build-pdf [COMMIT] [--repin]   # PDF engine: build the commit pinned in native/pdf-mvp-assets.json
#
# Environment (defaults are this machine's verified paths):
#   DFV_NATIVE_DIR   native Cargo workspace   (default this checkout's native/)
#   DFV_WORKER_DIR   directory holding dfv-table and dfv-mat (default $DFV_RELEASE_TARGET/release)
#   DFV_RELEASE_TARGET release target dir     (default /Users/macc/dfv-release-target)
#   DFV_RUST_BIN     bin folder of Rust 1.101.0 (default this machine's rustup toolchain)
#   DFV_PYTHON       python for the licence inventory (default myproject env)
#   DFV_ENGINE_DIR   PDF engine git checkout for build-pdf (default /Users/macc/dfv-work-20261108/engine-formula)
#   CARGO_TARGET_DIR target dir for build-pdf (default /Users/macc/dfv-release-target-pdf); delete it afterwards
set -euo pipefail

U="$(cd "$(dirname "$0")/.." && pwd)"
NATIVE="${DFV_NATIVE_DIR:-$U/native}"
TARGET="${DFV_RELEASE_TARGET:-/Users/macc/dfv-release-target}"
WORKERS="${DFV_WORKER_DIR:-$TARGET/release}"
PY="${DFV_PYTHON:-/Users/macc/miniforge3/envs/myproject/bin/python}"
RUST_BIN="${DFV_RUST_BIN:-/Users/macc/.rustup/toolchains/1.101.0-aarch64-apple-darwin/bin}"

# Runs cargo with the flags of the shipped programs, so tests and deliverable share one DuckDB build.
native_cargo() {
  # Path remaps keep /Users/... out of panic locations and the bundled DuckDB C++ __FILE__ strings.
  # DuckDB 2 ignores the old DUCKDB_SMALLER_BINARY. _ALL trims its duplicate fast paths; the ones for sorting and
  # filtering stay, because trimming those costs speed. -Os would save more but reads CSV 20-30% slower.
  cd "$NATIVE"
  PATH="$RUST_BIN:$PATH" RUSTUP_AUTO_INSTALL=0 CARGO_TARGET_DIR="$TARGET" \
  DYLD_LIBRARY_PATH="$RUST_BIN/../lib${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}" \
  CARGO_PROFILE_RELEASE_STRIP=symbols CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=4 \
  RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$NATIVE=/src --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/registry=/cargo-registry" \
  CFLAGS="-ffile-prefix-map=$HOME=/build -ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}/registry=/cargo-registry" \
  CXXFLAGS="-DDUCKDB_SMALLER_BINARY_ALL -DDUCKDB_SB_FEATURE_sort_key_layouts=DUCKDB_SB_OFF -DDUCKDB_SB_FEATURE_comparison_select=DUCKDB_SB_OFF -DDUCKDB_SB_FEATURE_between_select=DUCKDB_SB_OFF -DDUCKDB_SB_FEATURE_primitive_comparison_execute=DUCKDB_SB_OFF -DDUCKDB_SB_FEATURE_primitive_comparator_execute=DUCKDB_SB_OFF -DDUCKDB_SB_FEATURE_primitive_distinct_execute=DUCKDB_SB_OFF -DDUCKDB_SB_FEATURE_primitive_select_execute=DUCKDB_SB_OFF -ffile-prefix-map=$HOME=/build -ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}/registry=/cargo-registry" \
    cargo "$@"
}

build_workers() {
  # Default features only: the test-doc and test-mutations switches must not exist in a deliverable.
  native_cargo build --release --offline --locked -j2 -p dfv-table -p dfv-mat
  for worker in dfv-table dfv-mat; do
    /usr/bin/strip "$WORKERS/$worker"
    /usr/bin/codesign --force --sign - "$WORKERS/$worker"
  done
  ls -l "$WORKERS/dfv-table" "$WORKERS/dfv-mat"
}

test_native() {
  native_cargo test --release --workspace --offline --locked --no-fail-fast -j3 \
    --features dfv-table/test-doc,dfv-table-engine/test-detection-failure,dfv-table-db-write/test-mutations
  cp "$TARGET/release/dfv-table" "$WORKERS/dfv-table-testdoc"
}

# The PDF engine pin lives in one place: "engine.commit" in native/pdf-mvp-assets.json. To move to another engine commit:
#   scripts/stage-vsix.sh build-pdf <commit> --repin   (writes the commit, the sizes and hashes of the engine-built files, and the notices)
# Without --repin nothing in the tree changes: the commit is built into $CARGO_TARGET_DIR and compared with the manifest.
# Engine-built files: bin/dfv-pdf, ui/nativeTransport.js, licenses/*. web/static is viewer-owned and never touched here.
build_pdf() {
  local commit="" repin=0 arg
  for arg in "$@"; do case "$arg" in --repin) repin=1;; -*) echo "unknown option $arg" >&2; exit 2;; *) commit="$arg";; esac; done
  local engine="${DFV_ENGINE_DIR:-/Users/macc/dfv-work-20261108/engine-formula}"
  local manifest="$U/native/pdf-mvp-assets.json"
  [ -n "$commit" ] || commit="$(/usr/bin/python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["engine"]["commit"])' "$manifest")"
  commit="$(git -C "$engine" rev-parse --verify --quiet "$commit^{commit}")" || { echo "engine commit not found in $engine" >&2; exit 1; }
  local tgt="${CARGO_TARGET_DIR:-/Users/macc/dfv-release-target-pdf}"
  # Build from an export of exactly that commit, so a dirty or moved engine checkout cannot change the result.
  local src; src="$(mktemp -d "$HOME/dfv-pdf-src.XXXXXX")"
  trap 'rm -rf "$src"' RETURN
  git -C "$engine" archive "$commit" | tar -x -C "$src"
  (cd "$src" && PATH="$RUST_BIN:$PATH" RUSTUP_AUTO_INSTALL=0 CARGO_TARGET_DIR="$tgt" \
    DYLD_LIBRARY_PATH="$RUST_BIN/../lib${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}" \
    RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$src=/src --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/registry=/cargo-registry" \
    CFLAGS="-ffile-prefix-map=$HOME=/build" CXXFLAGS="-ffile-prefix-map=$HOME=/build" \
    nice -n 10 cargo build --release --offline --locked -j"${DFV_JOBS:-3}" -p dfv-pdf)   # default features: no test-mutations
  local staged="$tgt/dfv-pdf.staged" notices="$tgt/pdf-third-party-licenses.txt"
  cp "$tgt/release/dfv-pdf" "$staged"
  /usr/bin/strip "$staged"
  /usr/bin/codesign --force --sign - "$staged"
  PATH="$RUST_BIN:$PATH" "$PY" -I "$U/scripts/third_party_licenses.py" --pdf "$src" "$notices"
  /usr/bin/python3 "$U/scripts/pdf_pin.py" "$manifest" "$commit" "$src" "$staged" "$notices" "$U" "$repin"
  rm -f "$staged" "$notices"
}

package() {
  local out="$1"
  case "$out" in /*) ;; *) echo "OUT must be an absolute path" >&2; exit 2;; esac
  for w in dfv-table dfv-mat; do [ -x "$WORKERS/$w" ] || { echo "missing worker $WORKERS/$w (run build-workers)" >&2; exit 1; }; done
  # vsce packages 0 files from a session-UUID path, so stage under $HOME, never under the scratchpad.
  stage="$(mktemp -d "$HOME/dfv-vsix-stage.XXXXXX")"
  trap 'rm -rf "$stage"' EXIT
  # Patterns are anchored to the repo root: an unanchored 'native' or 'bin' would also drop src/native and media/pdf/bin.
  rsync -a --exclude /node_modules --exclude /out-test --exclude /test --exclude /dist --exclude '/*.vsix' \
    --exclude /.git --exclude /.serena --exclude /.tmp --exclude /docs --exclude /bin --exclude /native-pdf \
    --include '/native/' --include '/native/pdf-mvp-assets.json' --exclude '/native/*' "$U/" "$stage/"
  mkdir "$stage/bin"
  cp "$WORKERS/dfv-table" "$WORKERS/dfv-mat" "$stage/bin/"
  chmod 755 "$stage/bin/dfv-table" "$stage/bin/dfv-mat"
  (cd "$stage/bin" && /usr/bin/python3 - <<'EOF'
import hashlib, json, os, platform
w = {n: {"bytes": os.path.getsize(n), "sha256": hashlib.sha256(open(n, "rb").read()).hexdigest()} for n in ("dfv-table", "dfv-mat")}
json.dump({"platform": "darwin-arm64", "features": "default (no test-doc, no test-mutations)", "workers": w}, open("workers.json", "w"), indent=1)
EOF
  )
  cd "$stage"
  npm ci --ignore-scripts --offline --no-audit --no-fund >/dev/null  # dev tools to build; vsce ships production deps only
  "$PY" -I "$U/scripts/third_party_licenses.py" "$NATIVE" "$stage" "$stage/THIRD_PARTY_LICENSES.txt"
  cat "$U/native/pdf-third-party-licenses.txt" "$U/native/duckdb-third-party-licenses.txt" >> "$stage/THIRD_PARTY_LICENSES.txt"
  # Brotli packs the programs a third smaller than the archive does; src/packedProgram.ts unpacks each at its first use.
  # The bundle step of vsce needs the plain PDF program, so build first and package without its prepublish step.
  node esbuild.js --require-pdf
  node -e 'const f=require("fs"),z=require("zlib"),c=z.constants;for(const p of process.argv.slice(1)){const b=f.readFileSync(p);f.writeFileSync(p+".br",z.brotliCompressSync(b,{params:{[c.BROTLI_PARAM_LGWIN]:24,[c.BROTLI_PARAM_SIZE_HINT]:b.length}}));f.unlinkSync(p)}' \
    bin/dfv-table bin/dfv-mat media/pdf/bin/dfv-pdf
  node -e 'const f=require("fs"),p=JSON.parse(f.readFileSync("package.json"));delete p.scripts["vscode:prepublish"];f.writeFileSync("package.json",JSON.stringify(p,null,2)+"\n")'
  npx --no-install vsce package --target darwin-arm64 --allow-missing-repository --out "$out"
  shasum -a 256 "$out"
  DFV_WORKER_DIR="$WORKERS" node "$U/test/package.cjs" "$out"
}

case "${1:-}" in
  build-workers) build_workers ;;
  test-native) test_native ;;
  build-pdf) shift; build_pdf "$@" ;;
  package) package "${2:?usage: package /absolute/OUT.vsix}" ;;
  *) sed -n 2,18p "$0"; exit 2 ;;
esac
