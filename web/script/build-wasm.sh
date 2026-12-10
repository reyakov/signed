#!/bin/bash
set -e

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

echo -e "${GREEN}Building Signed Web...${NC}"

SCRIPT_DIR="$( cd "$( dirname "${BASH_SOURCE[0]}" )" && pwd )"
PROJECT_ROOT="$SCRIPT_DIR/../.."
WEB_ROOT="$SCRIPT_DIR/.."

PROFILE="web-dev"
if [[ "$1" == "--release" ]]; then
    PROFILE="web-release"
    echo -e "${YELLOW}Building in release mode${NC}"
fi

NIGHTLY="nightly-2026-10-31"

echo -e "${GREEN}Step 0: Checking toolchain...${NC}"
rustup target add wasm32-unknown-unknown --toolchain "$NIGHTLY"
rustup component add rust-src --toolchain "$NIGHTLY"

if [[ "$(uname)" == "Darwin" ]]; then
    # secp256k1-sys and sqlite-wasm-rs compile C for wasm; Apple clang has the wasm32
    # target and llvm-ar for archives comes from the rustup llvm-tools component.
    if ! xcrun --find clang &>/dev/null; then
        echo -e "${RED}Apple clang not found. Install the Xcode command line tools: xcode-select --install${NC}"
        exit 1
    fi

    rustup component add llvm-tools-preview --toolchain "$NIGHTLY"

    RUSTUP_HOME=$(rustup show home)
    if [[ "$(uname -m)" == "arm64" ]]; then
        HOST_ARCH="aarch64-apple-darwin"
    else
        HOST_ARCH="x86_64-apple-darwin"
    fi
    LLVM_BIN="$RUSTUP_HOME/toolchains/$NIGHTLY-$HOST_ARCH/lib/rustlib/$HOST_ARCH/bin"

    export CC_wasm32_unknown_unknown=clang
    export AR_wasm32_unknown_unknown="$LLVM_BIN/llvm-ar"
    echo -e "${GREEN}Using Apple clang + rustup llvm-ar for wasm32 C code${NC}"
fi

# The glue runs inside every web worker, so it has to match the crate exactly.
LOCKED_BINDGEN=$(grep -A1 '^name = "wasm-bindgen"$' "$PROJECT_ROOT/Cargo.lock" | grep version | cut -d'"' -f2)
if [[ "$(wasm-bindgen --version 2>/dev/null | awk '{print $2}')" != "$LOCKED_BINDGEN" ]]; then
    echo -e "${YELLOW}Installing wasm-bindgen-cli $LOCKED_BINDGEN to match Cargo.lock...${NC}"
    cargo install -f wasm-bindgen-cli --version "$LOCKED_BINDGEN"
fi

# The dependency graph compiles C, which must share the atomics and bulk-memory features
# that `--shared-memory` in web/.cargo/config.toml requires of every object.
export CFLAGS_wasm32_unknown_unknown="-matomics -mbulk-memory"

echo -e "${GREEN}Step 1: Building WASM...${NC}"
# The root rust-toolchain.toml pins stable, so the nightly is named explicitly; the target
# flags and build-std live in web/.cargo/config.toml, which cargo only reads from the current directory.
(cd "$WEB_ROOT" && cargo "+$NIGHTLY" build -p signed_web --profile "$PROFILE" --target wasm32-unknown-unknown)

WASM_PATH="$PROJECT_ROOT/target/wasm32-unknown-unknown/$PROFILE/signed_web.wasm"

if [[ ! -f "$WASM_PATH" ]]; then
    echo -e "${RED}Error: WASM file not found at: $WASM_PATH${NC}"
    exit 1
fi

echo -e "${GREEN}Step 2: Generating JavaScript bindings...${NC}"
# Loose files under public/: vite must not bundle the glue, wasm_thread imports it by URL.
wasm-bindgen "$WASM_PATH" \
    --out-dir "$WEB_ROOT/www/public/wasm" \
    --target web \
    --no-typescript

echo -e "${GREEN}✓ Build completed successfully!${NC}"
echo -e "${YELLOW}Next steps:${NC}"
echo -e "  cd web/www"
echo -e "  npm install"
echo -e "  npm run dev"
