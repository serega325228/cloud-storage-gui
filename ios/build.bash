#!/bin/bash
# Xcode compiles no sources itself. Cargo builds the Slint executable and UIKit bridge.
set -euo pipefail
cd "$SRCROOT/.."
export PATH="/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="$DERIVED_FILE_DIR/cargo"
export CARGO_PROFILE_RELEASE_DEBUG="${CARGO_PROFILE_RELEASE_DEBUG:-1}"

binary=cloud-storage-gui
profile=release
output=release
if [[ "$CONFIGURATION" == Debug ]]; then
    profile=dev
    output=debug
fi

slices=()
for arch in $ARCHS; do
    case "$PLATFORM_NAME:$arch" in
        iphoneos:arm64) target=aarch64-apple-ios ;;
        iphonesimulator:arm64) target=aarch64-apple-ios-sim ;;
        iphonesimulator:x86_64)
            target=x86_64-apple-ios
            export CFLAGS_x86_64_apple_ios="-target x86_64-apple-ios"
            ;;
        *) echo "error: Unsupported iOS target: $PLATFORM_NAME $arch" >&2; exit 1 ;;
    esac
    cargo build --profile "$profile" --target "$target" --bin "$binary"
    slices+=("$CARGO_TARGET_DIR/$target/$output/$binary")
done

executable="$TARGET_BUILD_DIR/$EXECUTABLE_PATH"
mkdir -p "$(dirname "$executable")"
xcrun lipo -create "${slices[@]}" -output "$executable"

# Xcode's archive needs a matching symbol bundle for the Cargo-produced binary.
if [[ -n "${DWARF_DSYM_FOLDER_PATH:-}" && -n "${DWARF_DSYM_FILE_NAME:-}" ]]; then
    mkdir -p "$DWARF_DSYM_FOLDER_PATH"
    xcrun dsymutil "$executable" -o "$DWARF_DSYM_FOLDER_PATH/$DWARF_DSYM_FILE_NAME"
fi

if [[ "$PLATFORM_NAME" == iphoneos && "${CODE_SIGNING_ALLOWED:-YES}" != NO && -n "${EXPANDED_CODE_SIGN_IDENTITY:-}" ]]; then
    signing=(--force --sign "$EXPANDED_CODE_SIGN_IDENTITY")
    entitlements="$TARGET_TEMP_DIR/$PRODUCT_NAME.app.xcent"
    if [[ -s "$entitlements" ]]; then
        signing+=(--entitlements "$entitlements")
    fi
    codesign "${signing[@]}" "$executable"
fi
