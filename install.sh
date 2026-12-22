#!/usr/bin/env bash
# Install cctabs — Claude Code tab manager. One program, no Node needed.
#   curl -fsSL https://raw.githubusercontent.com/generativereality/cctabs/main/install.sh | bash
# Puts `cctabs` in ~/.local/bin (or $CCTABS_INSTALL_DIR). Set CCTABS_VERSION=0.10.0 for a given release.
set -euo pipefail

REPO="generativereality/cctabs"
DIR="${CCTABS_INSTALL_DIR:-$HOME/.local/bin}"

case "$(uname -s)" in
  Darwin) os=darwin ;;
  Linux) os=linux ;;
  *) echo "Error: this script is for macOS and Linux. On Windows, get cctabs.exe from the zip at https://github.com/$REPO/releases/latest" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  arm64|aarch64) arch=arm64 ;;
  x86_64|amd64) arch=x64 ;;
  *) echo "Error: no cctabs build for $(uname -m)" >&2; exit 1 ;;
esac

if [ -n "${CCTABS_VERSION:-}" ]; then
  url="https://github.com/$REPO/releases/download/v${CCTABS_VERSION#v}/cctabs-$os-$arch.tar.gz"
else
  url="https://github.com/$REPO/releases/latest/download/cctabs-$os-$arch.tar.gz"
fi

echo "Installing cctabs ($os-$arch) into $DIR..."
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl -fsSL "$url" -o "$tmp/cctabs.tar.gz"
tar -xzf "$tmp/cctabs.tar.gz" -C "$tmp"
mkdir -p "$DIR"
install -m 755 "$tmp/cctabs" "$DIR/cctabs"
ln -sf "$DIR/cctabs" "$DIR/cctab"

echo ""
echo "✓ cctabs $("$DIR/cctabs" --version) installed"
case ":$PATH:" in
  *":$DIR:"*) ;;
  *) echo "  Add $DIR to your PATH to run it as \`cctabs\`." ;;
esac
echo ""
echo "Prerequisites:"
echo "  • A terminal cctabs drives: Tabby (https://tabby.sh), Orca or Herdr TUI (https://herdr.dev/tui)"
echo "  • In Tabby, the cctabs companion plugin, installed from inside a Tabby tab:"
echo "    cctabs install-tabby-plugin"
echo ""
echo "Quick start:"
echo "  cctabs sessions                        # see what's running"
echo "  cctabs new myproject ~/Dev/myproj      # open a new session"
echo ""
echo "Claude Code skill:"
echo "  mkdir -p .claude/skills"
echo "  curl -fsSL https://codeload.github.com/generativereality/cctabs/tar.gz/main \\"
echo "    | tar -xz --strip-components=2 -C .claude/skills cctabs-main/skills/cctabs"
