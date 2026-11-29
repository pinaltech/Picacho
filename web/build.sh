#!/bin/sh
# Builds Picacho itself for the browser.
#
#   web/build.sh [OUT]      (OUT defaults to web/dist)
#
# Writes OUT/picacho/: the wasm module (pkg/), the loading screen and its
# browser glue (shell/). When OUT has no index.html yet, Picacho's own page
# and default host.js are copied there too; a site embedding Picacho
# (mail.pinal.tech, say) keeps its own page and host.js and only takes
# OUT/picacho/.
#
# GPUI's web platform runs Picacho's background work in Web Workers sharing
# the module's memory, which needs a nightly toolchain to rebuild the
# standard library with atomics, and SQLite (SQLCipher) is C, built with
# LLVM's clang for wasm32 (Apple's has no wasm32 target):
#   rustup toolchain install nightly --component rust-src --target wasm32-unknown-unknown
#   cargo install wasm-bindgen-cli --version "$(grep -A1 'name = "wasm-bindgen"$' Cargo.lock | sed -n 's/version = "\(.*\)"/\1/p')" --locked
#   brew install llvm     (or set CC_wasm32_unknown_unknown and AR_wasm32_unknown_unknown)
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
out="${1:-$root/web/dist}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
cd "$root"
target_dir="${CARGO_TARGET_DIR:-$root/target/wasm}"
llvm="$(brew --prefix llvm 2>/dev/null || echo /usr/lib/llvm)"
export CC_wasm32_unknown_unknown="${CC_wasm32_unknown_unknown:-$llvm/bin/clang}"
export AR_wasm32_unknown_unknown="${AR_wasm32_unknown_unknown:-$llvm/bin/llvm-ar}"
# C code shares the module's memory with the workers too.
export CFLAGS_wasm32_unknown_unknown="${CFLAGS_wasm32_unknown_unknown:--matomics -mbulk-memory -mmutable-globals}"
RUSTFLAGS='-C target-feature=+atomics,+bulk-memory,+mutable-globals
 -C link-arg=--shared-memory -C link-arg=--max-memory=4294967296 -C link-arg=--import-memory
 -C link-arg=--export=__wasm_init_tls -C link-arg=--export=__tls_size
 -C link-arg=--export=__tls_align -C link-arg=--export=__tls_base
 --cfg getrandom_backend="wasm_js"' \
CARGO_TARGET_DIR="$target_dir" \
	cargo +nightly build --locked --profile "${PICACHO_WEB_PROFILE:-web}" -Z build-std=std,panic_abort \
	--target wasm32-unknown-unknown --no-default-features --bin picacho
profile_dir="${PICACHO_WEB_PROFILE:-web}"
rm -rf "$out/picacho"
mkdir -p "$out/picacho"
# Function names stay in trial builds, for readable stack traces.
strip_names=--remove-name-section
[ "$profile_dir" = web ] || strip_names=--keep-debug
wasm-bindgen --target web --no-typescript $strip_names --remove-producers-section \
	--out-dir "$out/picacho/pkg" "$target_dir/wasm32-unknown-unknown/$profile_dir/picacho.wasm"
# The loading screen's progress bar: servers may compress the module, so
# its size is not always in the response.
wc -c < "$out/picacho/pkg/picacho_bg.wasm" | tr -d ' ' > "$out/picacho/pkg/picacho_bg.size"
# Hosts limit a file's size (Cloudflare's assets: 25 MiB), so the module is
# served in pieces that boot.js streams back together (picacho_bg.parts
# lists them). PICACHO_WEB_PART=0 keeps it whole.
part="${PICACHO_WEB_PART:-20m}"
if [ "$part" != 0 ]; then
	(cd "$out/picacho/pkg" && split -b "$part" picacho_bg.wasm picacho_bg.wasm.part- && rm picacho_bg.wasm && ls picacho_bg.wasm.part-* > picacho_bg.parts)
fi
cp -R web/shell/. "$out/picacho/"
rm -f "$out/picacho/index.html" "$out/picacho/host.js"
if [ ! -e "$out/index.html" ]; then
	cp web/shell/index.html web/shell/host.js "$out/"
fi
ls -l "$out/picacho/pkg"
