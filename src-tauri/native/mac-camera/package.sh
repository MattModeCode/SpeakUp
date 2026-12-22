#!/bin/bash
# Embed the system extension before signing the containing app and creating the DMG.
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
bundle="${1:-$src/../../target/release/bundle}"
app="$bundle/macos/SpeakUp!.app"
id=com.mattmodecode.speakup.camera
ext="$app/Contents/Library/SystemExtensions/$id.systemextension"
version=$(plutil -extract CFBundleShortVersionString raw "$app/Contents/Info.plist")
build=$(plutil -extract CFBundleVersion raw "$app/Contents/Info.plist")
exe=$(plutil -extract CFBundleExecutable raw "$app/Contents/Info.plist")
archs=$(lipo -archs "$app/Contents/MacOS/$exe")
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
identity="${SPEAKUP_CAMERA_SIGN_IDENTITY:--}"
team=""
sign=(--force --sign "$identity")
if [[ "$identity" != "-" ]]; then
    team="${SPEAKUP_TEAM_ID:?Set the Apple team ID}"
    [[ "$team" =~ ^[A-Z0-9]{10}$ ]] || { echo 'Invalid team ID' >&2; exit 1; }
    : "${SPEAKUP_APP_PROFILE:?Set the host provisioning profile path}"
    : "${SPEAKUP_CAMERA_PROFILE:?Set the camera provisioning profile path}"
    sign+=(--options runtime --timestamp)
fi

mkdir -p "$ext/Contents/MacOS"
sed "s/TEAMID/$team/g" "$src/Info.plist" > "$ext/Contents/Info.plist"
plutil -insert CFBundleShortVersionString -string "$version" "$ext/Contents/Info.plist"
plutil -insert CFBundleVersion -string "$build" "$ext/Contents/Info.plist"
plutil -lint "$ext/Contents/Info.plist"
binaries=()
for arch in $archs; do
    xcrun swiftc -O -target "$arch-apple-macosx14.2" "$src/CameraExtension.swift" -o "$scratch/$arch"
    binaries+=("$scratch/$arch")
done
lipo -create "${binaries[@]}" -output "$ext/Contents/MacOS/SpeakUpCamera"

sign_bundle() {
    local target="$1" kind="$2" profile="$3"
    if [[ "$identity" == "-" ]]; then
        # Restricted entitlements without provisioning would prevent the app from launching.
        codesign "${sign[@]}" "$target"
        return
    fi
    local identifier
    identifier=$(plutil -extract CFBundleIdentifier raw "$target/Contents/Info.plist")
    security cms -D -i "$profile" -o "$scratch/$kind.plist"
    [[ $(/usr/libexec/PlistBuddy -c 'Print :Entitlements:com.apple.application-identifier' "$scratch/$kind.plist") == "$team.$identifier" ]] ||
        { echo "Wrong provisioning profile for $identifier" >&2; exit 1; }
    cp "$profile" "$target/Contents/embedded.provisionprofile"
    sed "s/TEAMID/$team/g" "$src/$kind.entitlements" > "$scratch/$kind.entitlements"
    codesign "${sign[@]}" --entitlements "$scratch/$kind.entitlements" "$target"
    codesign -dv --verbose=4 "$target" 2>&1 | grep -Fx "TeamIdentifier=$team"
}
sign_bundle "$ext" extension "${SPEAKUP_CAMERA_PROFILE:-}"
sign_bundle "$app" app "${SPEAKUP_APP_PROFILE:-}"
codesign --verify --deep --strict "$app"

mkdir -p "$bundle/dmg" "$scratch/image"
ditto "$app" "$scratch/image/SpeakUp!.app"
ln -s /Applications "$scratch/image/Applications"
dmg="$bundle/dmg/SpeakUp!_${version}_${archs// /-}.dmg"
hdiutil create -ov -format UDZO -volname 'SpeakUp!' -srcfolder "$scratch/image" "$dmg"
if [[ "$identity" != "-" ]]; then
    codesign --sign "$identity" --timestamp "$dmg"
else
    echo 'Ad hoc build. Camera sharing and preview work without system extension activation.'
fi
