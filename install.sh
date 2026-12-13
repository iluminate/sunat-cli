#!/usr/bin/env bash
# Download and install sunat-cli from GitHub Releases.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/iluminate/sunat-cli/main/install.sh | bash
#
# Environment variables:
#   SUNAT_CLI_VERSION      Release to install ("latest" by default).
#   SUNAT_CLI_INSTALL_DIR  Destination directory ("$HOME/.local/bin" by default).
#   SUNAT_CLI_REPO         "owner/repo" to download from.
set -euo pipefail

REPO="${SUNAT_CLI_REPO:-iluminate/sunat-cli}"
VERSION="${SUNAT_CLI_VERSION:-latest}"
INSTALL_DIR="${SUNAT_CLI_INSTALL_DIR:-${HOME}/.local/bin}"
BINARY="sunat-cli"

info() {
    printf '%s\n' "$*"
}

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || fail "required command not found: $1"
}

need curl
need tar
need install
need mktemp
need sed

os="$(uname -s)"
arch="$(uname -m)"
if [ "$os" != "Linux" ]; then
    fail "unsupported operating system: $os (only Linux binaries are published)"
fi
case "$arch" in
    x86_64 | amd64) target="x86_64-unknown-linux-gnu" ;;
    *) fail "unsupported architecture: $arch (only x86_64 Linux binaries are published)" ;;
esac

asset="${BINARY}-${target}.tar.gz"
if [ "$VERSION" = "latest" ]; then
    base="https://github.com/${REPO}/releases/latest/download"
else
    case "$VERSION" in
        v*) tag="$VERSION" ;;
        *) tag="v${VERSION}" ;;
    esac
    base="https://github.com/${REPO}/releases/download/${tag}"
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

info "Downloading ${asset}..."
curl -fsSL "${base}/${asset}" -o "${tmp}/${asset}" ||
    fail "could not download ${base}/${asset}; check that version ${VERSION} exists"

# Verify the checksum when the release publishes it.
if curl -fsSL "${base}/sha256sums.txt" -o "${tmp}/sha256sums.txt" 2>/dev/null; then
    expected="$(sed -n "s/^\([0-9a-fA-F]\{64\}\)  ${asset}$/\1/p" "${tmp}/sha256sums.txt")"
    if [ -n "$expected" ]; then
        if command -v sha256sum >/dev/null 2>&1; then
            actual="$(sha256sum "${tmp}/${asset}" | sed 's/ .*//')"
        elif command -v shasum >/dev/null 2>&1; then
            actual="$(shasum -a 256 "${tmp}/${asset}" | sed 's/ .*//')"
        else
            actual=""
            info "warning: no sha256sum/shasum available, skipping checksum verification"
        fi
        if [ -n "$actual" ] && [ "$actual" != "$expected" ]; then
            fail "checksum mismatch for ${asset}"
        fi
    fi
else
    info "warning: the release does not publish sha256sums.txt, skipping checksum verification"
fi

tar -xzf "${tmp}/${asset}" -C "${tmp}"
[ -f "${tmp}/${BINARY}" ] || fail "the archive does not contain ${BINARY}"

mkdir -p "${INSTALL_DIR}"
install -m 755 "${tmp}/${BINARY}" "${INSTALL_DIR}/${BINARY}"
info "Installed ${INSTALL_DIR}/${BINARY}"

version="$("${INSTALL_DIR}/${BINARY}" --version 2>/dev/null || true)"
[ -n "$version" ] && info "$version"

case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *) info "Add ${INSTALL_DIR} to your PATH to run ${BINARY} from anywhere." ;;
esac
