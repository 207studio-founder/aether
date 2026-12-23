#!/bin/sh
set -eu

REPO="${AETHER_REPO:-207studio-oss/aether}"
BIN_NAME="aether"
INSTALL_DIR="${AETHER_INSTALL_DIR:-$HOME/.local/bin}"
TAG="${AETHER_TAG:-nightly}"
USE_STABLE=0

while [ $# -gt 0 ]; do
  case "$1" in
    --nightly) TAG="nightly"; USE_STABLE=0; shift ;;
    --stable)  USE_STABLE=1; shift ;;
    --tag)     TAG="$2"; USE_STABLE=0; shift 2 ;;
    --dir)     INSTALL_DIR="$2"; shift 2 ;;
    --repo)    REPO="$2"; shift 2 ;;
    -h|--help)
      printf 'Usage: install.sh [--nightly | --stable | --tag TAG] [--dir DIR] [--repo OWNER/NAME]\n'
      exit 0
      ;;
    *)
      printf 'error: unknown option: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

log() {
  printf '%s\n' "$1"
}

err() {
  printf 'error: %s\n' "$1" >&2
  exit 1
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    err "neither sha256sum nor shasum found; cannot verify SHA-256 checksum"
  fi
}

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Darwin) TARGET_OS="apple-darwin" ;;
  Linux)  TARGET_OS="unknown-linux-gnu" ;;
  MINGW*|MSYS*|CYGWIN*|Windows_NT)
    err "Windows detected: run PowerShell one-liner: irm https://raw.githubusercontent.com/$REPO/main/install.ps1 | iex"
    ;;
  *)
    err "unsupported OS: $OS (build from source with: cargo install --git https://github.com/$REPO --bin $BIN_NAME --locked)"
    ;;
esac

case "$ARCH" in
  arm64|aarch64) TARGET_ARCH="aarch64" ;;
  x86_64|amd64)  TARGET_ARCH="x86_64" ;;
  *) err "unsupported architecture: $ARCH" ;;
esac

TARGET="${TARGET_ARCH}-${TARGET_OS}"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

mkdir -p "$INSTALL_DIR"

if ! command -v curl >/dev/null 2>&1; then
  err "curl is required to download prebuilt binaries"
fi

if [ "$USE_STABLE" -eq 1 ]; then
  LATEST_STATUS="$(curl -sSL -o "$TMP_DIR/latest.json" -w '%{http_code}' -H 'Accept: application/vnd.github+json' "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null || true)"
  if [ "$LATEST_STATUS" = "404" ]; then
    err "no stable (v*) release has been published yet for $REPO; omit --stable or pass --nightly for rolling main builds"
  fi
  if [ "$LATEST_STATUS" != "200" ]; then
    err "failed to resolve latest stable release tag for $REPO (HTTP ${LATEST_STATUS:-unknown}); pass --nightly for rolling main builds"
  fi
  TAG="$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$TMP_DIR/latest.json" | head -n 1)"
  if [ -z "$TAG" ]; then
    err "latest stable release response for $REPO is missing tag_name"
  fi
fi

BASE_URL="https://github.com/$REPO/releases/download/$TAG"
MANIFEST="$TMP_DIR/manifest.json"
SUMS="$TMP_DIR/SHA256SUMS.txt"
ASSET_NAME="${BIN_NAME}-${TARGET}"

log "Installing Aether ($TARGET, tag=$TAG) into $INSTALL_DIR..."

if curl -fsSL "$BASE_URL/SHA256SUMS.txt" -o "$SUMS" 2>/dev/null \
  && EXPECTED_SHA="$(awk -v name="$ASSET_NAME" '$2 == name {print $1; exit}' "$SUMS")" \
  && [ -n "$EXPECTED_SHA" ]; then
  STAGE="$INSTALL_DIR/.aether-install-$$.tmp"
  trap 'rm -rf "$TMP_DIR" "$STAGE"' EXIT
  curl -fsSL "$BASE_URL/$ASSET_NAME" -o "$STAGE"
  ACTUAL_SHA="$(sha256_file "$STAGE")"
  if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
    err "SHA-256 mismatch for $ASSET_NAME: expected $EXPECTED_SHA, got $ACTUAL_SHA"
  fi
  chmod 0755 "$STAGE"
  VER="$("$STAGE" --version)" || err "staged binary failed --version smoke check"
  mv -f "$STAGE" "$INSTALL_DIR/$BIN_NAME"
  log "Verified SHA-256 (${ACTUAL_SHA}) and installed $VER -> $INSTALL_DIR/$BIN_NAME"
elif curl -fsSL "$BASE_URL/${BIN_NAME}-${TARGET}.tar.gz" -o "$TMP_DIR/archive.tar.gz" 2>/dev/null; then
  tar -xzf "$TMP_DIR/archive.tar.gz" -C "$TMP_DIR"
  if [ -f "$TMP_DIR/$BIN_NAME" ]; then
    STAGE="$INSTALL_DIR/.aether-install-$$.tmp"
    trap 'rm -rf "$TMP_DIR" "$STAGE"' EXIT
    cp "$TMP_DIR/$BIN_NAME" "$STAGE"
    chmod 0755 "$STAGE"
    VER="$("$STAGE" --version)" || err "staged binary failed --version smoke check"
    mv -f "$STAGE" "$INSTALL_DIR/$BIN_NAME"
    log "Installed $VER -> $INSTALL_DIR/$BIN_NAME"
  else
    err "release archive missing $BIN_NAME binary"
  fi
elif command -v cargo >/dev/null 2>&1; then
  log "No prebuilt binary found for $TARGET in tag=$TAG; building from source with cargo..."
  cargo install --git "https://github.com/$REPO" --bin "$BIN_NAME" --locked
  CARGO_BIN="${CARGO_HOME:-$HOME/.cargo}/bin/$BIN_NAME"
  if [ -f "$CARGO_BIN" ]; then
    INSTALL_DIR="$(dirname "$CARGO_BIN")"
  fi
else
  err "prebuilt binary not published for $TARGET (tag=$TAG) and 'cargo' was not found. Install Rust from https://rustup.rs and re-run."
fi

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    log ""
    log "Add $INSTALL_DIR to your PATH:"
    log "  export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac

log ""
log "Next steps:"
log "  1. aether setup     # Connect OpenAI OAuth, OpenRouter, or API key"
log "  2. aether doctor    # Verify vault, sandbox, and local toolchains"
log "  3. aether update    # Latest stable release by default, use --nightly for rolling builds"
