#!/bin/bash
set -euo pipefail

REPO="mikewang817/Prelude"
INSTALL_DIR="${PRELUDE_INSTALL_DIR:-$HOME/.local/bin}"
FZF_VERSION="0.74.2"

say() { printf '  %s\n' "$*"; }
die() { printf 'prelude: %s\n' "$*" >&2; exit 1; }

[[ "$(uname -s)" == "Darwin" ]] || die "Prelude currently supports macOS only"
case "$(uname -m)" in
  arm64)
    PRELUDE_TARGET="aarch64-apple-darwin"
    FZF_ARCH="arm64"
    ;;
  x86_64)
    PRELUDE_TARGET="x86_64-apple-darwin"
    FZF_ARCH="amd64"
    ;;
  *) die "unsupported Mac architecture: $(uname -m)" ;;
esac

case "$INSTALL_DIR" in
  *$'\n'*|*'"'*) die "PRELUDE_INSTALL_DIR may not contain a newline or double quote" ;;
esac

TMP="$(mktemp -d "${TMPDIR:-/tmp}/prelude-install.XXXXXX")"
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT INT TERM

verify() {
  local file="$1" expected="$2" actual
  actual="$(shasum -a 256 "$file" | awk '{print $1}')"
  [[ "$actual" == "$expected" ]] || die "checksum verification failed for $(basename "$file")"
}

printf '\nPrelude installer (Rex-style client–server · zero Ghostty required)\n\n'
mkdir -p "$INSTALL_DIR"

ASSET="prelude-${PRELUDE_TARGET}.tar.gz"
BASE="https://github.com/${REPO}/releases/latest/download"
say "Downloading Prelude for $(uname -m)…"
curl -fL --retry 3 --progress-bar "$BASE/$ASSET" -o "$TMP/$ASSET"
curl -fsSL --retry 3 "$BASE/checksums.txt" -o "$TMP/checksums.txt"
EXPECTED="$(awk -v name="$ASSET" '$2 == name { print $1 }' "$TMP/checksums.txt")"
[[ -n "$EXPECTED" ]] || die "the release does not contain a checksum for $ASSET"
verify "$TMP/$ASSET" "$EXPECTED"
tar -xzf "$TMP/$ASSET" -C "$TMP"
install -m 755 "$TMP/prelude" "$INSTALL_DIR/prelude"

# Optional fzf for the Ctrl+R zsh terminal widget. The native macOS global
# panel does not need fzf or Ghostty.
if ! command -v fzf >/dev/null 2>&1 || ! fzf --help 2>&1 | grep -q -- '--footer'; then
  FZF_ASSET="fzf-${FZF_VERSION}-darwin_${FZF_ARCH}.tar.gz"
  FZF_BASE="https://github.com/junegunn/fzf/releases/download/v${FZF_VERSION}"
  say "Installing optional fzf ${FZF_VERSION} for Ctrl+R…"
  curl -fL --retry 3 --progress-bar "$FZF_BASE/$FZF_ASSET" -o "$TMP/$FZF_ASSET"
  curl -fsSL --retry 3 "$FZF_BASE/fzf_${FZF_VERSION}_checksums.txt" -o "$TMP/fzf-checksums.txt"
  FZF_EXPECTED="$(awk -v name="$FZF_ASSET" '$2 == name { print $1 }' "$TMP/fzf-checksums.txt")"
  [[ -n "$FZF_EXPECTED" ]] || die "could not verify the fzf download"
  verify "$TMP/$FZF_ASSET" "$FZF_EXPECTED"
  tar -xzf "$TMP/$FZF_ASSET" -C "$TMP" fzf
  install -m 755 "$TMP/fzf" "$INSTALL_DIR/fzf"
else
  say "Using $(command -v fzf)"
fi

ZSHRC="$HOME/.zshrc"
MARKER="# >>> Prelude >>>"
if ! grep -Fq "$MARKER" "$ZSHRC" 2>/dev/null; then
  {
    printf '\n%s\n' "$MARKER"
    printf 'export PATH="%s:$PATH"\n' "$INSTALL_DIR"
    printf 'eval "$(prelude init zsh)"\n'
    printf '# <<< Prelude <<<\n'
  } >> "$ZSHRC"
  say "Added Ctrl+R integration to ~/.zshrc"
else
  say "Ctrl+R integration is already in ~/.zshrc"
fi

export PATH="$INSTALL_DIR:$PATH"
say "Building native PreludePanel.app and starting prelude server…"
"$INSTALL_DIR/prelude" global install

printf '\nReady.\n'
printf '  Cmd+Shift+Space  opens the native Prelude panel anywhere (no Ghostty or Accessibility needed)\n'
printf '  Ctrl+R           opens Prelude inside any terminal (Rex, iTerm2, Terminal.app, Ghostty…)\n\n'
