#!/usr/bin/env bash
# Build a double-clickable macOS application bundle (dist/Cliprs.app) and optional
# drag-to-Applications disk image (dist/cliprs-<version>-macos-<arch>.dmg).
#
# Usage:
#   ./scripts/bundle-macos.sh                  # Build dist/Cliprs.app
#   ./scripts/bundle-macos.sh --dmg            # Build dist/Cliprs.app + .dmg installer
#   ./scripts/bundle-macos.sh --dmg --tag v0.3.1

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "Error: scripts/bundle-macos.sh must be run on macOS (Darwin)." >&2
    exit 1
fi

BUNDLE_ID=org.cliprs.app
DISPLAY_NAME=cliprs
BUILD_DMG=0
SKIP_BUILD=0
TAG_OVERRIDE=""
TARGET_TRIPLE="${CARGO_BUILD_TARGET:-}"

usage() {
    cat <<'EOF'
Usage: ./scripts/bundle-macos.sh [OPTIONS]

Build a double-clickable macOS Cliprs.app bundle and optional .dmg installer.

Options:
  --local           Use a separate Cliprs Local identity for development
  --dmg             Also package a compressed .dmg with an Applications symlink
  --tag <label>     Override version/tag label used in the DMG filename (e.g. v0.3.1)
  --target <triple> Optional Cargo target triple (defaults to host architecture)
  --skip-build      Skip `cargo build --release` and reuse existing release binary
  -h, --help        Show this help message

Set CLIPRS_SIGN_IDENTITY to a signing certificate fingerprint. Defaults to ad hoc.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --local)
            BUNDLE_ID=org.cliprs.app.local
            DISPLAY_NAME="Cliprs Local"
            shift
            ;;
        --dmg)
            BUILD_DMG=1
            shift
            ;;
        --tag|--version)
            if [[ $# -lt 2 ]]; then
                echo "Error: $1 requires a value." >&2
                exit 1
            fi
            TAG_OVERRIDE="$2"
            shift 2
            ;;
        --target)
            if [[ $# -lt 2 ]]; then
                echo "Error: --target requires a value." >&2
                exit 1
            fi
            TARGET_TRIPLE="$2"
            shift 2
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Error: unknown option '$1'" >&2
            usage >&2
            exit 1
            ;;
    esac
done

# Extract [workspace.package] version from root Cargo.toml.
CARGO_VERSION="$(awk '
    /^\[workspace\.package\]/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[[:space:]]*=/ {
        sub(/^[^"]*"/, "", $0)
        sub(/".*$/, "", $0)
        print
        exit
    }
' "${REPO_ROOT}/Cargo.toml")"

if [[ -z "${CARGO_VERSION}" ]]; then
    echo "Error: could not read workspace version from ${REPO_ROOT}/Cargo.toml" >&2
    exit 1
fi

# CFBundleShortVersionString / CFBundleVersion should be numeric (strip optional leading 'v').
PLIST_VERSION="${CARGO_VERSION#v}"
DMG_LABEL="${TAG_OVERRIDE:-${PLIST_VERSION}}"

ARCH="$(uname -m)"
if [[ "${TARGET_TRIPLE}" == aarch64-* ]]; then
    ARCH="arm64"
elif [[ "${TARGET_TRIPLE}" == x86_64-* ]]; then
    ARCH="x86_64"
fi

ICON_SOURCE="${REPO_ROOT}/crates/app/assets/icon/cliprs_1024.png"
if [[ ! -f "${ICON_SOURCE}" ]]; then
    echo "Error: missing source icon at ${ICON_SOURCE}" >&2
    exit 1
fi

if [[ "${SKIP_BUILD}" -eq 0 ]]; then
    echo "==> Building release binary (cliprs ${PLIST_VERSION})..."
    if [[ -n "${TARGET_TRIPLE}" ]]; then
        cargo build --release --manifest-path "${REPO_ROOT}/Cargo.toml" --target "${TARGET_TRIPLE}" -p cliprs
    else
        cargo build --release --manifest-path "${REPO_ROOT}/Cargo.toml" -p cliprs
    fi
fi

if [[ -n "${TARGET_TRIPLE}" ]]; then
    BINARY_PATH="${REPO_ROOT}/target/${TARGET_TRIPLE}/release/cliprs"
else
    BINARY_PATH="${REPO_ROOT}/target/release/cliprs"
fi

if [[ ! -x "${BINARY_PATH}" ]]; then
    echo "Error: expected compiled binary at ${BINARY_PATH}" >&2
    exit 1
fi

DIST_DIR="${REPO_ROOT}/dist"
APP_BUNDLE="${DIST_DIR}/Cliprs.app"

if [[ "${BUNDLE_ID}" == org.cliprs.app.local ]]; then
    if [[ "${BUILD_DMG}" == 1 ]]; then
        echo "Error: --local cannot be combined with --dmg." >&2
        exit 1
    fi
    APP_BUNDLE="${DIST_DIR}/Cliprs Local.app"
    SIGN_FILE="${HOME}/.config/cliprs/signing-identity"
    if [[ -z "${CLIPRS_SIGN_IDENTITY:-}" && -f "${SIGN_FILE}" ]]; then
        CLIPRS_SIGN_IDENTITY="$(cat "${SIGN_FILE}")"
    fi
    if [[ ! "${CLIPRS_SIGN_IDENTITY:-}" =~ ^[0-9a-fA-F]{40}$ ]]; then
        echo "Error: --local requires a signing certificate fingerprint in CLIPRS_SIGN_IDENTITY or ${SIGN_FILE}." >&2
        exit 1
    fi
fi

WORK_TMP="$(mktemp -d "${TMPDIR:-/tmp}/cliprs-bundle.XXXXXX")"
trap 'rm -rf "${WORK_TMP}"' EXIT

# Stage and sign inside a local temporary directory first so iCloud Drive / FileProvider
# extended attributes (e.g. when the repo lives in ~/Desktop or ~/Documents) never break codesign.
STAGED_APP="${WORK_TMP}/Cliprs.app"
CONTENTS_DIR="${STAGED_APP}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"

echo "==> Generating AppIcon.icns from ${ICON_SOURCE}..."
ICONSET_DIR="${WORK_TMP}/AppIcon.iconset"
mkdir -p "${ICONSET_DIR}"

sips -z 16 16     "${ICON_SOURCE}" --out "${ICONSET_DIR}/icon_16x16.png" >/dev/null
sips -z 32 32     "${ICON_SOURCE}" --out "${ICONSET_DIR}/icon_16x16@2x.png" >/dev/null
sips -z 32 32     "${ICON_SOURCE}" --out "${ICONSET_DIR}/icon_32x32.png" >/dev/null
sips -z 64 64     "${ICON_SOURCE}" --out "${ICONSET_DIR}/icon_32x32@2x.png" >/dev/null
sips -z 128 128   "${ICON_SOURCE}" --out "${ICONSET_DIR}/icon_128x128.png" >/dev/null
sips -z 256 256   "${ICON_SOURCE}" --out "${ICONSET_DIR}/icon_128x128@2x.png" >/dev/null
sips -z 256 256   "${ICON_SOURCE}" --out "${ICONSET_DIR}/icon_256x256.png" >/dev/null
sips -z 512 512   "${ICON_SOURCE}" --out "${ICONSET_DIR}/icon_256x256@2x.png" >/dev/null
sips -z 512 512   "${ICON_SOURCE}" --out "${ICONSET_DIR}/icon_512x512.png" >/dev/null
cp "${ICON_SOURCE}" "${ICONSET_DIR}/icon_512x512@2x.png"

echo "==> Assembling Cliprs.app..."
mkdir -p "${MACOS_DIR}" "${RESOURCES_DIR}"

cp "${REPO_ROOT}/crates/app/assets/fonts/"*.txt "${RESOURCES_DIR}/"
cp "${BINARY_PATH}" "${MACOS_DIR}/cliprs"
chmod +x "${MACOS_DIR}/cliprs"
iconutil -c icns "${ICONSET_DIR}" -o "${RESOURCES_DIR}/AppIcon.icns"

cat > "${CONTENTS_DIR}/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Cliprs</string>
    <key>CFBundleDisplayName</key>
    <string>${DISPLAY_NAME}</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleShortVersionString</key>
    <string>${PLIST_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${PLIST_VERSION}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleExecutable</key>
    <string>cliprs</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.video</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSAppSleepDisabled</key>
    <true/>
    <key>NSScreenCaptureUsageDescription</key>
    <string>cliprs needs Screen Recording permission to capture gameplay and desktop clips into its in-memory replay buffer.</string>
    <key>NSMicrophoneUsageDescription</key>
    <string>cliprs needs Microphone access to record your voice track alongside gameplay audio.</string>
</dict>
</plist>
EOF

# Validate Info.plist syntax using macOS plutil when available.
if command -v plutil >/dev/null 2>&1; then
    plutil -lint "${CONTENTS_DIR}/Info.plist" >/dev/null
fi

echo "==> Code signing Cliprs.app..."
xattr -cr "${STAGED_APP}" 2>/dev/null || true
codesign --force --sign "${CLIPRS_SIGN_IDENTITY:--}" "${STAGED_APP}"
codesign --verify --deep --strict "${STAGED_APP}"

mkdir -p "${DIST_DIR}"
rm -rf "${APP_BUNDLE}"
ditto --norsrc "${STAGED_APP}" "${APP_BUNDLE}"
echo "==> Created ${APP_BUNDLE}"

if [[ "${BUILD_DMG}" -eq 1 ]]; then
    DMG_PATH="${DIST_DIR}/cliprs-${DMG_LABEL}-macos-${ARCH}.dmg"
    DMG_STAGE="${WORK_TMP}/dmg-stage"
    mkdir -p "${DMG_STAGE}"

    ditto --norsrc "${STAGED_APP}" "${DMG_STAGE}/Cliprs.app"
    ln -s /Applications "${DMG_STAGE}/Applications"

    rm -f "${DMG_PATH}"
    echo "==> Building ${DMG_PATH}..."
    hdiutil create \
        -volname "Cliprs ${PLIST_VERSION}" \
        -srcfolder "${DMG_STAGE}" \
        -ov \
        -format UDZO \
        "${DMG_PATH}" >/dev/null

    echo "==> Created ${DMG_PATH}"
    ls -lh "${DMG_PATH}"
    shasum -a 256 "${DMG_PATH}"
fi
