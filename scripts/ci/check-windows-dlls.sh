#!/usr/bin/env bash
# A Windows cctabs.exe may import only DLLs every Windows 10/11 PC has. The Visual C++ runtime
# (VCRUNTIME140*.dll, MSVCP140*.dll) is on GitHub's runners but not on a clean PC, so a build that needs it
# passes every test here and fails on the person's machine (0.10.0). Usage: check-windows-dlls.sh <cctabs.exe>
set -euo pipefail
exe="${1:?usage: check-windows-dlls.sh <cctabs.exe>}"
bad=$(LC_ALL=C grep -aoiE '(vcruntime|msvcp|vccorlib|concrt)[0-9a-z_]*\.dll' "$exe" | sort -uf || true)
if [ -n "$bad" ]; then
  echo "::error::$exe needs DLLs a clean Windows PC does not have: $(echo $bad)"
  exit 1
fi
echo "ok: $exe imports no Visual C++ runtime DLL"
