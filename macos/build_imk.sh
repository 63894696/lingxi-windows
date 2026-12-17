#!/usr/bin/env bash
# build_imk.sh — 在 macOS 上把引擎 + IMK 壳编译成 .bundle
# 供本地 Mac / Codemagic 共用。产物: macos/dist/PrisirIME.bundle
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MACOS="$ROOT/macos"
IME="$MACOS/ime"
DIST="$MACOS/dist"
BUNDLE="$DIST/PrisirIME.bundle"
CONTENTS="$BUNDLE/Contents"
MACOS_DIR="$CONTENTS/MacOS"
RES="$CONTENTS/Resources"
FRAM="$CONTENTS/Frameworks"

echo "=== [1/5] Rust 工具链 ==="
source "$HOME/.cargo/env" 2>/dev/null || true
rustc --version
cargo --version

echo "=== [2/5] 编译引擎 dylib (arm64) ==="
cd "$ROOT/prisir_ime"
cargo build --release --lib
ENGINE_DYLIB="$ROOT/prisir_ime/target/release/libprisir_ime.dylib"
test -f "$ENGINE_DYLIB" || { echo "engine dylib missing"; exit 1; }

echo "=== [3/5] 组装 bundle 目录 ==="
rm -rf "$BUNDLE"
mkdir -p "$MACOS_DIR" "$RES" "$FRAM"

echo "=== [4/5] 编译 IMK Objective-C++ 源文件 ==="
cd "$IME"
SDK="$(xcrun --show-sdk-path)"
clang++ -ObjC++ -std=c++17 -fobjc-arc -arch arm64 \
  -isysroot "$SDK" -framework Cocoa -framework InputMethodKit \
  -I"$IME" \
  main.mm InputController.mm EngineBridge.mm \
  -o "$MACOS_DIR/LingxiIME"
test -x "$MACOS_DIR/LingxiIME" || { echo "bundle executable missing"; exit 1; }

echo "=== [5/5] 拷贝资源 (dylib + 词库 + plist) ==="
cp "$ENGINE_DYLIB" "$FRAM/libprisir_ime.dylib"
mkdir -p "$RES/models"
cp "$ROOT/installer/stage/models/ciku.db" "$RES/models/ciku.db"
cp "$IME/Info.plist" "$CONTENTS/Info.plist"
printf 'APPL????' > "$CONTENTS/PkgInfo"

echo "=== BUNDLE_OK ==="
find "$BUNDLE" -type f | sed "s|$DIST/||"
echo "size:"
du -sh "$BUNDLE"
