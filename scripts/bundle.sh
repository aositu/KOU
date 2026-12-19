#!/usr/bin/env bash
# 把 release 版二进制打成 macOS .app 包。
#
# 为什么必须打 .app：相机权限（TCC）是按「责任进程」记录的。从终端跑
# `cargo run` 时责任进程是终端或 IDE，没有 NSCameraUsageDescription，
# 系统会直接拒绝（甚至杀掉进程）；只有带 Info.plist 的 .app 才能被授权。
set -euo pipefail

cd "$(dirname "$0")/.."
APP_NAME="KVM Card Mini"
BIN_NAME="kvm-card-mini"
OUT_DIR="${1:-dist}"
APP="$OUT_DIR/$APP_NAME.app"

echo "==> 编译 release"
cargo build --release

echo "==> 组装 $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/fonts"

cp "target/release/$BIN_NAME" "$APP/Contents/MacOS/$BIN_NAME"
cp resources/Info.plist "$APP/Contents/Info.plist"
printf 'APPL????' > "$APP/Contents/PkgInfo"

# 内置一份中文字体，换到没有该字体的机器上界面也不会变方框。
FONT_SRC="/System/Library/Fonts/Supplemental/Arial Unicode.ttf"
if [[ -f "$FONT_SRC" ]]; then
  cp "$FONT_SRC" "$APP/Contents/Resources/fonts/cjk.ttf"
fi

echo "==> ad-hoc 签名"
codesign --force --deep --sign - --timestamp=none "$APP" >/dev/null

echo "==> 完成：$APP"
du -sh "$APP"
