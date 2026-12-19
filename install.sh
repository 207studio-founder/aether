#!/bin/sh
set -eu

REPO="207studio-founder/aether"
BIN_NAME="aether"
INSTALL_DIR="${AETHER_INSTALL_DIR:-$HOME/.local/bin}"

log() {
  printf '%s\n' "$1"
}

err() {
  printf 'error: %s\n' "$1" >&2
  exit 1
}

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Darwin) TARGET_OS="apple-darwin" ;;
  Linux)  TARGET_OS="unknown-linux-gnu" ;;
  MINGW*|MSYS*|CYGWIN*|Windows_NT) err "Windows detected: download aether-x86_64-pc-windows-msvc.zip from https://github.com/$REPO/releases/latest, extract aether.exe onto your PATH, and install Git for Windows for sh.exe" ;;
  *) err "unsupported OS: $OS (build from source with: cargo install --git https://github.com/$REPO --bin $BIN_NAME --locked)" ;;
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

DOWNLOAD_URL="https://github.com/$REPO/releases/latest/download/${BIN_NAME}-${TARGET}.tar.gz"
ARCHIVE="$TMP_DIR/${BIN_NAME}.tar.gz"

log "Installing Aether ($TARGET) into $INSTALL_DIR..."

if command -v curl >/dev/null 2>&1 && curl -fsSL "$DOWNLOAD_URL" -o "$ARCHIVE" 2>/dev/null; then
  tar -xzf "$ARCHIVE" -C "$TMP_DIR"
  if [ -f "$TMP_DIR/$BIN_NAME" ]; then
    mv "$TMP_DIR/$BIN_NAME" "$INSTALL_DIR/$BIN_NAME"
    chmod 0755 "$INSTALL_DIR/$BIN_NAME"
    log "Installed prebuilt $BIN_NAME -> $INSTALL_DIR/$BIN_NAME"
  else
    err "release archive missing $BIN_NAME binary"
  fi
elif command -v cargo >/dev/null 2>&1; then
  log "No prebuilt archive found for $TARGET yet; building from GitHub source with cargo..."
  cargo install --git "https://github.com/$REPO" --bin "$BIN_NAME" --locked
  CARGO_BIN="${CARGO_HOME:-$HOME/.cargo}/bin/$BIN_NAME"
  if [ -f "$CARGO_BIN" ]; then
    INSTALL_DIR="$(dirname "$CARGO_BIN")"
  fi
else
  err "prebuilt binary not published for $TARGET and 'cargo' was not found. Install Rust from https://rustup.rs and re-run."
fi

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    log ""
    log "Add $INSTALL_DIR to your PATH if needed:"
    log "  export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac

log ""
log "Next steps:"
log "  1. aether setup     # Connect OpenAI Sign in with ChatGPT, OpenRouter, or API key"
log "  2. aether doctor    # Verify vault encryption, sandbox, and local toolchains"
log "  3. aether run \"Inspect this repository and summarize\""
