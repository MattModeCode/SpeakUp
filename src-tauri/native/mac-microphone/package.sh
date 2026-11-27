#!/bin/bash
set -euo pipefail
source_dir=$(cd "$(dirname "$0")" && pwd)
output_dir="${1:-$source_dir/../../resources/macos-mic}"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
bundle="$scratch/root/Library/Audio/Plug-Ins/HAL/SpeakUpMicrophone.driver"
mkdir -p "$bundle/Contents/MacOS" "$output_dir"
cp "$source_dir/Info.plist" "$bundle/Contents/Info.plist"
xcrun clang -std=c11 -Wall -Wextra -Werror -Wno-unused-parameter -O2 \
    -arch arm64 -arch x86_64 -mmacosx-version-min=14.2 -bundle \
    -framework CoreAudio -framework CoreFoundation "$source_dir/Microphone.c" \
    -o "$bundle/Contents/MacOS/SpeakUpMicrophone"

signature=(-s "${SPEAKUP_DRIVER_SIGN_IDENTITY:--}")
package_args=(--ownership recommended)
if [[ -n "${SPEAKUP_DRIVER_SIGN_IDENTITY:-}" ]]; then
    : "${SPEAKUP_INSTALLER_SIGN_IDENTITY:?A Developer ID Installer identity is required}"
    signature+=(--timestamp --options runtime)
    package_args+=(--sign "$SPEAKUP_INSTALLER_SIGN_IDENTITY" --timestamp)
fi
codesign "${signature[@]}" --force "$bundle"
codesign --verify --strict "$bundle"
# Always upgrade the copy at the HAL path, even if a user kept an archived copy.
cat > "$scratch/components.plist" <<'COMPONENTS'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><array/></plist>
COMPONENTS
pkgbuild --root "$scratch/root" --component-plist "$scratch/components.plist" \
    --identifier com.mattmodecode.speakup.microphone.pkg --version 1.0.0 \
    "${package_args[@]}" "$output_dir/SpeakUpMicrophone.pkg"
