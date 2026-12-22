#!/usr/bin/env bash
# 把 release 版二进制打成 macOS .app 包。
#
# 为什么必须打 .app：相机权限（TCC）是按「责任进程」记录的。从终端跑
# `cargo run` 时责任进程是终端或 IDE，没有 NSCameraUsageDescription，
# 系统会直接拒绝（甚至杀掉进程）；只有带 Info.plist 的 .app 才能被授权。
set -euo pipefail

cd "$(dirname "$0")/.."
APP_NAME="KOU"
BIN_NAME="kou"
OUT_DIR="${1:-dist}"
APP="$OUT_DIR/$APP_NAME.app"

echo "==> 编译 release"
cargo build --release

echo "==> 组装 $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/fonts"

cp "target/release/$BIN_NAME" "$APP/Contents/MacOS/$BIN_NAME"
cp resources/Info.plist "$APP/Contents/Info.plist"
cp resources/Kou.icns "$APP/Contents/Resources/Kou.icns"
printf 'APPL????' > "$APP/Contents/PkgInfo"

# 被控机 agent（Windows x64）一起装进 Resources：
# 主控网页的 /agent.exe 就是从这里发出去的，被控机浏览器一点就下载。
AGENT_EXE="target/x86_64-pc-windows-gnu/release/kou-agent.exe"
if [[ -f "$AGENT_EXE" ]]; then
  cp "$AGENT_EXE" "$APP/Contents/Resources/kou-agent.exe"
  echo "==> 已内置 kou-agent.exe（$(du -h "$AGENT_EXE" | cut -f1)）"
else
  echo "==> 警告：没有 $AGENT_EXE，网页下载会提示先交叉编译"
  echo "    cargo build --release -p kou-agent --target x86_64-pc-windows-gnu"
fi

# 内置一份中文字体，换到没有该字体的机器上界面也不会变方框。
FONT_SRC="/System/Library/Fonts/Supplemental/Arial Unicode.ttf"
if [[ -f "$FONT_SRC" ]]; then
  cp "$FONT_SRC" "$APP/Contents/Resources/fonts/cjk.ttf"
fi

# 签名：有自签证书就用它（TCC 授权绑定 identifier + 证书，重打包不用重新授权）；
# 没有就退回 ad-hoc（每次重编译 cdhash 变，相机/麦克风权限会重新问）。
# 证书是 2026-12 用旧名建的（CN=KVM Card Mini Self Signed），沿用它的名字，
# 换名重签会让 TCC 认定是新 App，相机/麦克风权限要重新授权。
SIGN_ID="${KOU_SIGN_ID:-KVM Card Mini Self Signed}"
if security find-identity -v -p codesigning 2>/dev/null | grep -qF "$SIGN_ID"; then
  echo "==> signed with: $SIGN_ID"
  codesign --force --deep --sign "$SIGN_ID" --timestamp=none "$APP" >/dev/null
else
  echo "==> ad-hoc signed (identity not found, TCC will ask again after rebuild)"
  codesign --force --deep --sign - --timestamp=none "$APP" >/dev/null
fi

echo "==> 完成：$APP"
du -sh "$APP"
