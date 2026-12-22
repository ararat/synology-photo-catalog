#!/usr/bin/env bash
set -euo pipefail

# Build an installable Synology DSM 7 .spk package for DS418play (apollolake / x86_64).
# Automatically increments the 0.1.xx patch/build version on every build.
#
# Usage:
#   ./synology/build-spk.sh [path-to-prebuilt-linux-x86_64-binary]

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
DIST_DIR="${PROJECT_DIR}/dist"
STAGE_DIR="${DIST_DIR}/spk-stage"
PKG_ROOT="${STAGE_DIR}/pkg-root"

# Auto-increment 0.1.xx version on every build
VERSION_FILE="${SCRIPT_DIR}/VERSION"
if [ -f "${VERSION_FILE}" ]; then
    BUILD_NUM=$(( $(cat "${VERSION_FILE}" | tr -d '[:space:]') + 1 ))
else
    BUILD_NUM=1
fi
printf "%s\n" "${BUILD_NUM}" > "${VERSION_FILE}"

PKG_SEMVER="0.1.${BUILD_NUM}"
PKG_BUILD="$(printf '%04d' "${BUILD_NUM}")"
DSM_VERSION="${PKG_SEMVER}-${PKG_BUILD}"

echo "Building PhotoCatalog version ${DSM_VERSION}..."

TARGET="x86_64-unknown-linux-musl"
BIN_PATH="${1:-${PROJECT_DIR}/target/${TARGET}/release/synology-photo-catalog}"

ensure_rust_target() {
    if ! rustup target list --installed | grep -qx "${TARGET}"; then
        echo "Installing Rust target ${TARGET}..."
        rustup target add "${TARGET}"
    fi
}

if [ -z "${1:-}" ]; then
    HOST_OS="$(uname -s)"
    HOST_ARCH="$(uname -m)"

    if [ "${HOST_OS}" = "Linux" ] && [ "${HOST_ARCH}" = "x86_64" ]; then
        echo "Building native Linux x86_64 binary..."
        ensure_rust_target
        cargo build --manifest-path "${PROJECT_DIR}/Cargo.toml" --release --target "${TARGET}"

    elif command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
        echo "Cross-compiling static Linux x86_64 binary using x86_64-linux-musl-gcc..."
        ensure_rust_target
        CC_x86_64_unknown_linux_musl=x86_64-linux-musl-gcc \
        AR_x86_64_unknown_linux_musl=x86_64-linux-musl-ar \
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-musl-gcc \
        cargo build --manifest-path "${PROJECT_DIR}/Cargo.toml" --release --target "${TARGET}"

    elif command -v cargo-zigbuild >/dev/null 2>&1 && command -v zig >/dev/null 2>&1; then
        echo "Cross-compiling static Linux x86_64 binary using cargo-zigbuild..."
        ensure_rust_target
        cargo zigbuild --manifest-path "${PROJECT_DIR}/Cargo.toml" --release --target "${TARGET}"

    elif command -v cross >/dev/null 2>&1; then
        echo "Cross-compiling static Linux x86_64 binary using cross..."
        cross build --manifest-path "${PROJECT_DIR}/Cargo.toml" --release --target "${TARGET}"

    elif command -v docker >/dev/null 2>&1; then
        echo "Cross-compiling static Linux x86_64 binary inside Docker..."
        docker run --rm \
            -v "${PROJECT_DIR}:/src" \
            -w /src \
            rust:alpine \
            sh -c "apk add --no-cache musl-dev gcc && rustup target add ${TARGET} && cargo build --release --target ${TARGET}"

    else
        cat >&2 <<EOF
Error: Cannot cross-compile for Linux x86_64 (${TARGET}) from ${HOST_OS}/${HOST_ARCH}.
No Linux cross-compiler was found on this machine.

Install ONE of the following on macOS, then re-run ./synology/build-spk.sh:

  Option 1 (Native Homebrew musl cross-compiler):
    brew install FiloSottile/musl-cross/musl-cross
    rustup target add ${TARGET}

  Option 2 (Zig cross-compiler):
    brew install zig
    cargo install cargo-zigbuild
    rustup target add ${TARGET}

  Option 3 (Docker):
    Install/start Docker Desktop, then re-run ./synology/build-spk.sh
EOF
        exit 1
    fi
fi

if [ ! -f "${BIN_PATH}" ]; then
    echo "Error: Binary not found at ${BIN_PATH}" >&2
    exit 1
fi

rm -rf "${STAGE_DIR}"
mkdir -p "${PKG_ROOT}/bin" "${STAGE_DIR}/spk"

cp "${BIN_PATH}" "${PKG_ROOT}/bin/synology-photo-catalog"
chmod 755 "${PKG_ROOT}/bin/synology-photo-catalog"

# Create inner package.tgz (COPYFILE_DISABLE prevents macOS ._ resource forks)
COPYFILE_DISABLE=1 tar -C "${PKG_ROOT}" -czf "${STAGE_DIR}/spk/package.tgz" .

# Generate INFO with the new auto-incremented version
sed "s/^version=.*/version=\"${DSM_VERSION}\"/" "${SCRIPT_DIR}/INFO" > "${STAGE_DIR}/spk/INFO"
cp "${STAGE_DIR}/spk/INFO" "${SCRIPT_DIR}/INFO"

# Copy DSM 7 privilege/resource configs, install+upgrade wizards, and lifecycle scripts
cp -R "${SCRIPT_DIR}/conf" "${STAGE_DIR}/spk/conf"
cp -R "${SCRIPT_DIR}/scripts" "${STAGE_DIR}/spk/scripts"
cp -R "${SCRIPT_DIR}/WIZARD_UIFILES" "${STAGE_DIR}/spk/WIZARD_UIFILES"
chmod 755 "${STAGE_DIR}/spk/scripts/"*
cp "${SCRIPT_DIR}/PACKAGE_ICON.PNG" "${SCRIPT_DIR}/PACKAGE_ICON_256.PNG" "${STAGE_DIR}/spk/"

# Assemble final .spk (standard uncompressed tar archive)
OUT_SPK="${DIST_DIR}/PhotoCatalog-${PKG_SEMVER}-apollolake.spk"
COPYFILE_DISABLE=1 tar -C "${STAGE_DIR}/spk" -cf "${OUT_SPK}" INFO PACKAGE_ICON.PNG PACKAGE_ICON_256.PNG conf scripts WIZARD_UIFILES package.tgz

echo "Built Synology DSM 7 SPK: ${OUT_SPK} (version ${DSM_VERSION})"
echo "Archive contents:"
tar -tf "${OUT_SPK}"
echo "Install via: DSM Package Center -> Manual Install"
