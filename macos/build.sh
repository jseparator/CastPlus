#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
source_root="$PWD"
tools="$source_root/.local/tools"
arch="${CASTPLUS_ARCH:-$(uname -m)}"
deps="$source_root/.local"
output="$source_root/outputs"
build="$source_root/target/macos"
case "$arch" in
    x86_64) rust_target=x86_64-apple-darwin ;;
    arm64)
        rust_target=aarch64-apple-darwin
        deps="$deps/arm64"
        output="$output/arm64"
        build="$build-arm64"
        ;;
    *) printf '不支持的架构 %s\n' "$arch" >&2; exit 1 ;;
esac
app_name=$(/usr/libexec/PlistBuddy -c 'Print CFBundleDisplayName' macos/Info.plist)
executable=$(/usr/libexec/PlistBuddy -c 'Print CFBundleExecutable' macos/Info.plist)
icon=$(/usr/libexec/PlistBuddy -c 'Print CFBundleIconFile' macos/Info.plist)
bundle_id=$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' macos/Info.plist)
if [[ -x "$tools/cargo/bin/cargo" ]]; then
    export RUSTUP_HOME="$tools/rustup" CARGO_HOME="$tools/cargo"
    export PATH="$CARGO_HOME/bin:$PATH"
fi
player="$deps/ffplay"
mpv="$deps/mpv-0.42.0/mpv.app"
if [[ ! -x "$mpv/Contents/MacOS/mpv" ]]; then
    printf '请将 %s 版 mpv.app 解压到 %s。\n' "$arch" "$mpv" >&2
    exit 1
fi
if [[ $# -gt 0 ]]; then player="$1"; fi
if [[ ! -x "$player" ]]; then
    printf '%s\n' "请传入 ffplay 的可执行文件路径。" >&2
    exit 1
fi
for binary in "$player" "$mpv/Contents/MacOS/mpv" "$mpv/Contents/Frameworks/libMoltenVK.dylib"; do
    lipo "$binary" -verify_arch "$arch"
done
mkdir -p "$build" "$output"
receiver="$source_root/target/release/castplus-discovery"
if [[ "$(rustc -vV | awk '/^host:/ {print $2}')" == "$rust_target" ]]; then
    cargo build --release --locked -j 3
else
    MACOSX_DEPLOYMENT_TARGET=13.0 cargo build --release --locked -j 3 --target "$rust_target"
    receiver="$source_root/target/$rust_target/release/castplus-discovery"
fi
sources=(macos/main.swift macos/Native*.swift)
for source in "${sources[@]}"; do
    if [[ ! -x "$build/$executable" || "$source" -nt "$build/$executable" ]]; then
        swiftc -swift-version 5 -O -target "$arch-apple-macosx13.0" -module-cache-path "$build/modules" "${sources[@]}" -o "$build/$executable"
        break
    fi
done
lipo "$build/$executable" -verify_arch "$arch"
lipo "$receiver" -verify_arch "$arch"
if [[ ! -f "$build/$icon.icns" || macos/icon.swift -nt "$build/$icon.icns" ]]; then
    swift -module-cache-path "$build/modules" macos/icon.swift "$build/$icon.iconset"
    iconutil -c icns "$build/$icon.iconset" -o "$build/$icon.icns"
fi
app="$output/$app_name.app"
contents="$app/Contents"
mkdir -p "$contents/MacOS" "$contents/Helpers" "$contents/Resources"
install -m 644 macos/Info.plist "$contents/Info.plist"
install -m 644 LICENSE "$contents/Resources/CastPlus-LICENSE.txt"
install -m 644 macos/castplus.lua macos/castplus-sides.glsl "$contents/Resources/"
ditto "$mpv" "$contents/Helpers/mpv.app"
install -m 644 "$build/$icon.icns" "$contents/Resources/$icon.icns"
install -m 755 "$build/$executable" "$contents/MacOS/$executable"
install -m 755 "$receiver" "$contents/Helpers/castplus-discovery"
install -m 755 "$player" "$contents/Helpers/ffplay"
for helper in castplus-discovery ffplay; do
    if [[ "$arch" == arm64 && "$helper" == ffplay ]] && codesign --verify --strict "$contents/Helpers/$helper" 2>/dev/null; then
        continue
    fi
    codesign --force --sign - --timestamp=none --identifier "$bundle_id.$helper" "$contents/Helpers/$helper"
done
codesign --force --sign - --timestamp=none "$app"
codesign --verify --strict --deep "$app"
printf '已生成 %s\n' "$app"
if [[ "${CASTPLUS_ZIP:-0}" == 1 ]]; then
    version=$(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' macos/Info.plist)
    archive="$output/$app_name-$version-macOS-$arch.zip"
    ditto -c -k --sequesterRsrc --keepParent "$app" "$archive"
    printf '已打包 %s\n' "$archive"
fi
