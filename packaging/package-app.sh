#!/bin/bash
# @s5d:component comp.headset-dictation
# Build VoxKite.app: voice-runtime without a window, signed.
#
# macOS gives the Microphone and Accessibility permissions to a signed app and
# keeps them over updates with the same identity. A bare binary loses them at
# each build.
#
# VOXKITE_SIGN_IDENTITY  identity to sign with; default: the first Developer ID
#                        Application identity. "-" signs for this Mac only.
# CARGO_TARGET_DIR       as for cargo; default: target/ of this checkout.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
APP="$ROOT/packaging/build/VoxKite.app"

IDENTITY="${VOXKITE_SIGN_IDENTITY:-}"
if [[ -z "$IDENTITY" ]]; then
    IDENTITY="$(security find-identity -v -p codesigning |
        sed -n 's/.*"\(Developer ID Application: [^"]*\)".*/\1/p' | sed -n '1p')"
fi
if [[ -z "$IDENTITY" ]]; then
    echo 'No Developer ID Application identity. Set VOXKITE_SIGN_IDENTITY, or set it to - to sign for this Mac only.' >&2
    exit 1
fi

cargo build --release --locked --manifest-path "$ROOT/Cargo.toml" --target-dir "$TARGET" -p voice-runtime --bin serve
cargo build --release --locked --manifest-path "$ROOT/sidecars/meeting-asr/Cargo.toml" --target-dir "$TARGET/meeting-asr"

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
install -m 644 "$ROOT/packaging/Info.plist" "$APP/Contents/Info.plist"
install -m 755 "$TARGET/release/serve" "$APP/Contents/MacOS/VoxKite"
install -m 755 "$TARGET/meeting-asr/release/meeting-asr" "$APP/Contents/MacOS/meeting-asr"

# The sidecar is GPL-3.0-or-later: its license and source go where it goes.
install -m 644 "$ROOT/sidecars/meeting-asr/LICENSE" "$APP/Contents/Resources/meeting-asr-LICENSE.txt"
cat > "$APP/Contents/Resources/meeting-asr-SOURCE.txt" <<EOF
Contents/MacOS/meeting-asr is a separate program under GPL-3.0-or-later
(see meeting-asr-LICENSE.txt). It recognises speech with TinyASR.

Source: https://github.com/diana-random1st/VoxKite, revision $(git -C "$ROOT" rev-parse HEAD), directory sidecars/meeting-asr
TinyASR: https://github.com/dkaraush/tinyasr, the revision in that directory's Cargo.lock
EOF

SIGN=(codesign --force --options runtime --sign "$IDENTITY")
if [[ "$IDENTITY" == - ]]; then
    SIGN+=(--timestamp=none)
else
    SIGN+=(--timestamp)
fi
"${SIGN[@]}" --identifier dev.random1st.voxkite.meeting-asr "$APP/Contents/MacOS/meeting-asr"
"${SIGN[@]}" --entitlements "$ROOT/packaging/VoxKite.entitlements" "$APP"
codesign --verify --deep --strict "$APP"
echo "$APP"
