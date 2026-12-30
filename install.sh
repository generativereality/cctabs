#!/usr/bin/env bash
# Install cctabs — Claude Code tab manager. One program, no Node needed.
#   curl -fsSL https://raw.githubusercontent.com/generativereality/cctabs/main/install.sh | bash
# On Windows, in PowerShell: irm https://raw.githubusercontent.com/generativereality/cctabs/main/install.ps1 | iex
# (this script starts that one when it is run in Git Bash).
# Puts `cctabs` in ~/.local/bin (or $CCTABS_INSTALL_DIR). Set CCTABS_VERSION=0.10.0 for a given release.
set -euo pipefail

REPO="generativereality/cctabs"
DIR="${CCTABS_INSTALL_DIR:-$HOME/.local/bin}"

case "$(uname -s)" in
  Darwin) os=darwin ;;
  Linux) os=linux ;;
  MINGW*|MSYS*|CYGWIN*)
    exec powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "irm https://raw.githubusercontent.com/$REPO/main/install.ps1 | iex" ;;
  *) echo "Error: no cctabs build for $(uname -s). It runs on macOS, Linux and Windows 11." >&2; exit 1 ;;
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
  *)
    # The file the shell reads for every new tab.
    case "$(basename "${SHELL:-sh}")" in
      zsh) add="echo 'export PATH=\"$DIR:\$PATH\"' >> ~/.zshrc" ;;
      bash) if [ "$os" = darwin ]; then rc="~/.bash_profile"; else rc="~/.bashrc"; fi
            add="echo 'export PATH=\"$DIR:\$PATH\"' >> $rc" ;;
      fish) add="fish_add_path $DIR" ;;
      *) add="export PATH=\"$DIR:\$PATH\"   # in the file your shell reads at start" ;;
    esac
    echo ""
    echo "! Your shell can't find cctabs yet: $DIR is not on your PATH. Run this, then open a new tab:"
    echo "    $add"
    ;;
esac
cat <<NEXT

Next, in Tabby (https://tabby.sh), Orca (https://onorca.dev), Herdr TUI (https://herdr.dev/tui) or the Herdr app (https://herdr.dev):
  1. Only in Tabby: run  cctabs install-tabby-plugin  in a Tabby tab, then quit Tabby and open it again
  2. cctabs sessions                  # what is running
  3. cctabs new shop ~/code/shop      # a new tab, with Claude in that folder

So that Claude can use cctabs itself, type these two in Claude Code:
  /plugin marketplace add generativereality/plugins
  /plugin install cctabs@generativereality

Stuck? Run  cctabs doctor  and ask at https://github.com/$REPO/issues/new
NEXT
