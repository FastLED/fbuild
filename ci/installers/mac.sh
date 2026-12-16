#!/bin/bash
set -euo pipefail
arch_label="${ARCH_LABEL:-arm64}"
lipo_arch="${LIPO_ARCH:-arm64}"
root="$RUNNER_TEMP/fbuild"
app="$root/Install fbuild.app"
dmg="$PWD/fbuild-$TAG-macos-$arch_label.dmg"
keychain="$RUNNER_TEMP/fbuild.keychain-db"
mount="$RUNNER_TEMP/volume"
password=$(openssl rand -hex 24)
cleanup() {
  if mount | grep -Fq " on $mount "; then
    hdiutil detach "$mount" || true
  fi
  if [[ -f "$keychain" ]]; then
    security delete-keychain "$keychain" || true
  fi
}
trap cleanup EXIT
mkdir -p "$root"
osacompile -o "$app" ci/installers/install.applescript
cp ci/installers/install.sh "$app/Contents/Resources/"
helpers="$app/Contents/Helpers"
mkdir -p "$helpers"
tar -xzf "$ARCHIVE" -C "$helpers" --strip-components 1 \
  "${ARCHIVE%.tar.gz}/fbuild" "${ARCHIVE%.tar.gz}/fbuild-daemon"
chmod 755 "$helpers"/fbuild*
info="$app/Contents/Info.plist"
plutil -replace CFBundleIdentifier -string dev.fbuild.installer "$info"
plutil -replace CFBundleVersion -string "${TAG#v}" "$info"
plutil -replace CFBundleShortVersionString -string "${TAG#v}" "$info"

security create-keychain -p "$password" "$keychain"
security unlock-keychain -p "$password" "$keychain"
security list-keychains -d user -s "$keychain" login.keychain-db
printf '%s' "$MACOS_SIGNING_CERT" | base64 -D > "$RUNNER_TEMP/sign.p12"
security import "$RUNNER_TEMP/sign.p12" -k "$keychain" -P "$MACOS_SIGNING_CERT_PASSWORD" -T /usr/bin/codesign
rm "$RUNNER_TEMP/sign.p12"
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$keychain" >/dev/null
identity=$(security find-identity -v -p codesigning "$keychain" | awk '/Developer ID Application:/ {print $2; exit}')
test -n "$identity"
for tool in "$helpers"/fbuild*; do
  lipo "$tool" -verify_arch "$lipo_arch"
  codesign --force --timestamp --options runtime --sign "$identity" "$tool"
done
codesign --force --timestamp --options runtime --sign "$identity" "$app"
codesign --verify --strict --deep "$app"
team=$(codesign -dv --verbose=4 "$app" 2>&1 | sed -n 's/^TeamIdentifier=//p')
test -n "$team"
hdiutil create -volname "Install fbuild" -srcfolder "$root" -format UDZO -fs HFS+ "$dmg"
codesign --timestamp --sign "$identity" "$dmg"
xcrun notarytool submit "$dmg" --apple-id "$APPLE_NOTARY_USER" --team-id "$team" \
  --password "$APPLE_NOTARY_PASSWORD" --wait --timeout 30m --output-format json > submission.json
jq '{id,status,message}' submission.json
jq -e '.status == "Accepted"' submission.json
xcrun stapler staple "$dmg"
xcrun stapler validate "$dmg"
spctl --assess --type open --context context:primary-signature --verbose "$dmg"
hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$dmg"
installed="$mount/Install fbuild.app"
spctl --assess --type execute --verbose "$installed"
bash "$installed/Contents/Resources/install.sh" path
"$HOME/.local/bin/fbuild" --version | grep -F "${TAG#v}"
test -x "$HOME/.local/bin/fbuild-daemon"
hdiutil detach "$mount"
shasum -a 256 "$dmg"
