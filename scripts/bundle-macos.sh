#!/usr/bin/env bash
# 把 rustduck 组装成 macOS .app,签名(可选公证 + staple),再用 ditto 打成 zip。
# 这个 zip 既是用户下载的发布包,也是自动更新(update-manifest.json)用的安装包。
#
# 签名 / 公证由环境变量控制,本地不设置时退回 ad-hoc 签名(只能本机运行,也不能自动更新):
#   MACOS_SIGN_IDENTITY   codesign 身份,如 "Developer ID Application: ECLOSION LLC (NJDF9K3F69)";
#                         默认 "-"(ad-hoc)
#   MACOS_SIGN_KEYCHAIN   可选,指定从哪个 keychain 取身份(CI 用临时 keychain)
#   MACOS_NOTARIZE=1      提交 Apple 公证并 staple;需要下面三个变量(App Store Connect API key)
#   APPLE_API_KEY_PATH    AuthKey_XXXX.p8 路径
#   APPLE_API_KEY_ID      Key ID
#   APPLE_API_ISSUER      Issuer ID
# 产物(target/bundle/):
#   Rustduck.app
#   Rustduck.zip   `ditto -c -k --keepParent` 打包的(已公证 + staple 的).app,顶层目录就是 Rustduck.app
set -euo pipefail

# 默认值跟随本机架构:写死 aarch64 会让 Intel Mac 上的报错建议指向错误的 target
case "$(uname -m)" in
  arm64) HOST_TARGET="aarch64-apple-darwin" ;;
  *)     HOST_TARGET="x86_64-apple-darwin" ;;
esac
TARGET="${1:-$HOST_TARGET}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ICON="$ROOT/assets/icons/macos/rustduck.icns"
BUNDLE_DIR="$ROOT/target/bundle"

APP="$BUNDLE_DIR/Rustduck.app"
ZIP="$BUNDLE_DIR/Rustduck.zip"
BIN="$ROOT/target/$TARGET/release/rustduck"
VERSION="$(sed -n 's/^version *= *"\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
[ -n "$VERSION" ] || { echo "无法从 Cargo.toml 读出 version" >&2; exit 1; }
[ -f "$BIN" ] || { echo "找不到 $BIN,先跑 cargo build --release --target $TARGET" >&2; exit 1; }
[ -f "$ICON" ] || { echo "找不到图标 $ICON" >&2; exit 1; }

SIGN_IDENTITY="${MACOS_SIGN_IDENTITY:--}"
NOTARIZE="${MACOS_NOTARIZE:-0}"
KEYCHAIN_ARGS=()
[ -n "${MACOS_SIGN_KEYCHAIN:-}" ] && KEYCHAIN_ARGS=(--keychain "$MACOS_SIGN_KEYCHAIN")

if [ "$NOTARIZE" = "1" ]; then
  [ "$SIGN_IDENTITY" != "-" ] || { echo "MACOS_NOTARIZE=1 需要 Developer ID 签名身份(MACOS_SIGN_IDENTITY)" >&2; exit 1; }
  for v in APPLE_API_KEY_PATH APPLE_API_KEY_ID APPLE_API_ISSUER; do
    [ -n "${!v:-}" ] || { echo "MACOS_NOTARIZE=1 但缺少 $v" >&2; exit 1; }
  done
  [ -f "$APPLE_API_KEY_PATH" ] || { echo "找不到 $APPLE_API_KEY_PATH" >&2; exit 1; }
fi

STAGE_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/rustduck-bundle.XXXXXX")"
trap 'rm -rf "$STAGE_ROOT"' EXIT

sign_app() {
  local app_path="$1"
  if [ "$SIGN_IDENTITY" = "-" ]; then
    codesign --force --sign - "$app_path"
  else
    # 公证要求:Hardened Runtime + 安全时间戳。bundle 里只有主可执行文件一个 Mach-O,
    # 直接签 bundle 即可(不用已废弃的 --deep)。Rustduck 不需要额外的 entitlements。
    codesign --force --options runtime --timestamp \
      ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} \
      --sign "$SIGN_IDENTITY" "$app_path"
  fi
  codesign --verify --deep --strict --verbose=2 "$app_path"
}

# 提交公证并等待结果;失败时打印 Apple 的详细日志
notarize() {
  local path="$1"
  [ "$NOTARIZE" = "1" ] || return 0
  local auth=(--key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER")
  local out status id
  echo "提交公证: $path"
  out="$(xcrun notarytool submit "$path" "${auth[@]}" --wait --timeout 45m --output-format json)" || true
  echo "$out"
  status="$(plutil -extract status raw -o - - <<<"$out" 2>/dev/null || true)"
  id="$(plutil -extract id raw -o - - <<<"$out" 2>/dev/null || true)"
  if [ "$status" != "Accepted" ]; then
    echo "公证失败(status=${status:-unknown}): $path" >&2
    [ -n "$id" ] && xcrun notarytool log "$id" "${auth[@]}" >&2 || true
    return 1
  fi
}

staple() {
  local path="$1"
  [ "$NOTARIZE" = "1" ] || return 0
  local attempt
  # 公证刚通过时 CloudKit 偶尔还查不到票据,稍等重试
  for attempt in 1 2 3 4 5; do
    if xcrun stapler staple "$path"; then
      xcrun stapler validate "$path"
      return 0
    fi
    echo "stapler 第 ${attempt} 次失败,等待后重试..." >&2
    sleep 10
  done
  return 1
}

mkdir -p "$BUNDLE_DIR"
rm -rf "$APP" "$ZIP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/rustduck"
chmod 755 "$APP/Contents/MacOS/rustduck"
cp "$ICON" "$APP/Contents/Resources/rustduck.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Rustduck</string>
    <key>CFBundleDisplayName</key>
    <string>Rustduck</string>
    <key>CFBundleIdentifier</key>
    <string>com.rustduck.desktop</string>
    <key>CFBundleExecutable</key>
    <string>rustduck</string>
    <key>CFBundleIconFile</key>
    <string>rustduck.icns</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
PLIST

# 签名 -> (公证 -> staple) .app
sign_app "$APP"
if [ "$NOTARIZE" = "1" ]; then
  # notarytool 不收 .app 目录,用临时 zip 提交;票据 staple 回 .app 本身
  submit_zip="$STAGE_ROOT/Rustduck-notarize.zip"
  ditto -c -k --keepParent "$APP" "$submit_zip"
  notarize "$submit_zip"
  rm -f "$submit_zip"
  staple "$APP"
  spctl --assess --type execute --verbose=2 "$APP"
fi

# ditto 保留 .app 的权限位、扩展属性与代码签名密封(以及 staple 的票据);顶层目录就是 Rustduck.app
ditto -c -k --keepParent "$APP" "$ZIP"
echo "$APP"
echo "$ZIP"
