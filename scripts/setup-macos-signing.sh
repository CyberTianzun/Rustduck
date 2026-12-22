#!/usr/bin/env bash
# CI 专用:把 Developer ID 证书导入临时 keychain,并把签名/公证需要的变量写进 $GITHUB_ENV,
# 供 scripts/bundle-macos.sh 使用。
#
# 输入(GitHub Secrets):
#   MACOS_CERTIFICATE_P12_BASE64  Developer ID Application 证书 + 私钥(含 G2 中间证书)的 .p12,base64
#   MACOS_CERTIFICATE_PASSWORD    .p12 密码
#   APPLE_API_KEY_P8_BASE64       App Store Connect API key(.p8)base64,用于 notarytool
#   APPLE_API_KEY_ID / APPLE_API_ISSUER
#   REQUIRE_SIGNING=true          缺少凭据时直接失败(正式 tag 发布时设置);否则退回 ad-hoc
set -euo pipefail

: "${RUNNER_TEMP:?RUNNER_TEMP is required}"
: "${GITHUB_ENV:?GITHUB_ENV is required}"

if [ -z "${MACOS_CERTIFICATE_P12_BASE64:-}" ] || [ -z "${MACOS_CERTIFICATE_PASSWORD:-}" ]; then
  if [ "${REQUIRE_SIGNING:-false}" = "true" ]; then
    echo "::error::缺少 MACOS_CERTIFICATE_P12_BASE64 / MACOS_CERTIFICATE_PASSWORD,正式发布必须签名"
    exit 1
  fi
  echo "::warning::未配置 macOS 签名证书,本次构建使用 ad-hoc 签名(无法通过 Gatekeeper,也不能自动更新)"
  exit 0
fi

keychain="$RUNNER_TEMP/rustduck-signing.keychain-db"
kc_pass="$(openssl rand -base64 32)"
p12="$RUNNER_TEMP/developer-id.p12"
trap 'rm -f -- "$p12"' EXIT

security create-keychain -p "$kc_pass" "$keychain"
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$kc_pass" "$keychain"
(umask 077; printf '%s' "$MACOS_CERTIFICATE_P12_BASE64" | base64 --decode > "$p12")
security import "$p12" -k "$keychain" -P "$MACOS_CERTIFICATE_PASSWORD" \
  -T /usr/bin/codesign -T /usr/bin/security
# 允许 codesign 无交互地使用私钥
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$kc_pass" "$keychain" >/dev/null
# 加入搜索列表,codesign 才能找到中间证书链
existing="$(security list-keychains -d user | sed 's/^ *"//; s/"$//')"
# shellcheck disable=SC2086
security list-keychains -d user -s "$keychain" $existing

identity="$(security find-identity -v -p codesigning "$keychain" \
  | sed -n 's/.*"\(Developer ID Application: .*\)"$/\1/p' | head -1)"
if [ -z "$identity" ]; then
  echo "::error::证书里没有 Developer ID Application 签名身份"
  security find-identity -v -p codesigning "$keychain" || true
  exit 1
fi
echo "macOS signing identity: $identity"
{
  echo "MACOS_SIGN_IDENTITY=$identity"
  echo "MACOS_SIGN_KEYCHAIN=$keychain"
} >> "$GITHUB_ENV"

if [ -n "${APPLE_API_KEY_P8_BASE64:-}" ] && [ -n "${APPLE_API_KEY_ID:-}" ] && [ -n "${APPLE_API_ISSUER:-}" ]; then
  key="$RUNNER_TEMP/AuthKey_notary.p8"
  (umask 077; printf '%s' "$APPLE_API_KEY_P8_BASE64" | base64 --decode > "$key")
  {
    echo "MACOS_NOTARIZE=1"
    echo "APPLE_API_KEY_PATH=$key"
    echo "APPLE_API_KEY_ID=$APPLE_API_KEY_ID"
    echo "APPLE_API_ISSUER=$APPLE_API_ISSUER"
  } >> "$GITHUB_ENV"
  echo "notarization enabled"
elif [ "${REQUIRE_SIGNING:-false}" = "true" ]; then
  echo "::error::缺少 APPLE_API_KEY_P8_BASE64 / APPLE_API_KEY_ID / APPLE_API_ISSUER,正式发布必须公证"
  exit 1
else
  echo "::warning::未配置公证凭据,本次构建只签名不公证"
fi
