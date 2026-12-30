#!/usr/bin/env bash
# The public install steps, followed on a clean computer (a GitHub runner), with the time of each step.
# In Tabby, or in Orca with WALK_IN=orca.
# Follows the published pages and program; with $CCTABS_WALK_BIN, that program and this checkout's install scripts.
# Claude Code is the real one; standin.py answers for the model, because a runner has no Claude sign-in.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"; ROOT="$(cd "$HERE/../.." && pwd)"; NEW="${CCTABS_WALK_BIN:-}"
OUT="$1"; mkdir -p "$OUT"; command -v cygpath >/dev/null && OUT="$(cygpath -u "$OUT")"
WIN=0; case "$(uname -s)" in MINGW*|MSYS*) WIN=1 ;; esac
native() { if [ $WIN = 1 ]; then cygpath -m "$1"; else echo "$1"; fi; }
T0=$(date +%s)
say() { printf '\n######## [%ss] %s\n' "$(( $(date +%s) - T0 ))" "$*"; }
run() { say "\$ $*"; "$@" </dev/null 2>&1; echo "-- exit $?"; }
PY=python3; command -v python3 >/dev/null || PY=python
PROJECT="$HOME/code/shop"; mkdir -p "$PROJECT"; ( cd "$PROJECT" && git init -q . && echo "# shop" > README.md )
export WALK_PROJECT="$(native "$PROJECT")" STANDIN_LOG="$(native "$OUT/standin.log")"
nohup $PY "$(native "$HERE/standin.py")" > "$OUT/standin.err" 2>&1 &
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787 ANTHROPIC_AUTH_TOKEN=stand-in CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1

say "BEFORE THE WALK: Claude Code, as its own page installs it"
if [ $WIN = 1 ]; then powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://claude.ai/install.ps1 | iex" 2>&1
else curl -fsSL https://claude.ai/install.sh | bash 2>&1; fi
# The reader uses Claude Code every day: it is on PATH, past its welcome screens, and has worked in this folder.
export PATH="$HOME/.local/bin:$PATH"
if [ $WIN = 1 ]; then
  powershell -NoProfile -Command "[Environment]::SetEnvironmentVariable('Path', \"\$env:USERPROFILE\\.local\\bin;\" + [Environment]::GetEnvironmentVariable('Path','User'), 'User')"
else
  printf 'export PATH="$HOME/.local/bin:$PATH"\n' >> "$HOME/.zprofile"
fi
$PY - <<P
import json, os
f = os.path.join(os.path.expanduser("~"), ".claude.json")
d = json.load(open(f)) if os.path.exists(f) else {}
d.update(hasCompletedOnboarding=True, theme="dark", lastOnboardingVersion="99.0.0")
d.setdefault("projects", {})["$WALK_PROJECT"] = {"hasTrustDialogAccepted": True}
json.dump(d, open(f, "w"))
P
run claude --version
say "npm here: $(command -v npm || echo none)"

T0=$(date +%s)
say "STEP 1: THE PLUGIN"
say "the home page's copy button on its own"; run claude plugin install cctabs@generativereality
run claude plugin marketplace add generativereality/plugins
run claude plugin install cctabs@generativereality
run cctabs --version

say "STEP 2: THE PROGRAM"
[ -n "$NEW" ] && cp "$ROOT/install.sh" "$OUT/install.sh" || curl -fsSL https://raw.githubusercontent.com/generativereality/cctabs/main/install.sh -o "$OUT/install.sh"
if [ $WIN = 1 ] && [ -n "$NEW" ]; then
  run powershell -NoProfile -ExecutionPolicy Bypass -File "$(native "$ROOT/install.ps1")"
  say "the user PATH now"; powershell -NoProfile -Command "[Environment]::GetEnvironmentVariable('Path','User')"
elif [ $WIN = 1 ]; then
  run bash "$OUT/install.sh"
  curl -fsSL https://github.com/generativereality/cctabs/releases/latest/download/cctabs-win32-x64.zip -o "$OUT/c.zip"
  powershell -NoProfile -Command "Expand-Archive -Force '$(native "$OUT/c.zip")' '$(native "$OUT/zip")'"
  cp "$(find "$OUT/zip" -name cctabs.exe | head -1)" "$HOME/.local/bin/"
else
  say "install.sh for someone without ~/.local/bin on PATH"; SHELL=/bin/zsh PATH=/usr/bin:/bin:/usr/sbin:/sbin bash "$OUT/install.sh" 2>&1
fi
[ -n "$NEW" ] && cp "$NEW" "$HOME/.local/bin/"
run cctabs --version
say "in a terminal cctabs does not support"; run cctabs sessions

if [ "${WALK_IN:-tabby}" = orca ]; then
say "STEP 3: ORCA"
O=https://github.com/stablyai/orca/releases/latest/download
if [ $WIN = 1 ]; then
  curl -fsSL -o "$OUT/o.exe" $O/orca-windows-setup.exe; MSYS2_ARG_CONV_EXCL="*" run "$OUT/o.exe" /S
  ORCA="$(find "$LOCALAPPDATA/Programs" -maxdepth 2 -iname orca.exe 2>/dev/null | head -1)"
else
  a=arm64; [ "$(uname -m)" = x86_64 ] && a=x64
  curl -fsSL -o "$OUT/o.dmg" $O/orca-macos-$a.dmg; hdiutil attach -nobrowse -quiet -mountpoint "$OUT/dmg" "$OUT/o.dmg"
  cp -R "$OUT"/dmg/*.app /Applications/; ORCA=/Applications/Orca.app/Contents/MacOS/Orca
fi
say "Orca: $ORCA"
export TERM_PROGRAM=Orca
run cctabs doctor
nohup "$ORCA" > "$OUT/orca.log" 2>&1 &
for _ in $(seq 1 20); do cctabs sessions >/dev/null 2>&1 && break; sleep 2; done
run cctabs doctor
else
say "STEP 3: TABBY"
if [ $WIN = 1 ]; then
  curl -fsSL -o "$OUT/t.exe" https://github.com/Eugeny/tabby/releases/download/v1.0.238/tabby-1.0.238-setup-x64.exe
  MSYS2_ARG_CONV_EXCL="*" run "$OUT/t.exe" /S
  TABBY="$(find "$LOCALAPPDATA/Programs" "/c/Program Files" -maxdepth 2 -name Tabby.exe 2>/dev/null | head -1)"
  NONPM="$HOME/.local/bin:/usr/bin:/c/Windows/system32:/c/Windows"
else
  run brew install --cask tabby
  TABBY=/Applications/Tabby.app/Contents/MacOS/Tabby
  NONPM="$HOME/.local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
fi
say "Tabby: $TABBY"
export TERM_PROGRAM=Tabby
run cctabs sessions
run cctabs doctor
say "the Tabby plugin with no npm (Claude Code's own installer needs none)"
( export PATH="$NONPM"; command -v npm; cctabs install-tabby-plugin --no-restart 2>&1; echo "-- exit $?" )
say "and with npm: the command the message above names, on a first install"; run cctabs install-tabby-plugin --yes
nohup "$TABBY" > "$OUT/tabby.log" 2>&1 &
for _ in $(seq 1 40); do curl -fsS --max-time 2 http://127.0.0.1:3300/api/health 2>/dev/null && break; sleep 2; done
run cctabs doctor

fi

# What the README tells people who use auto mode to add.
$PY - <<P
import json, os
f = os.path.join(os.path.expanduser("~"), ".claude", "settings.json")
d = json.load(open(f)) if os.path.exists(f) else {}
d.setdefault("permissions", {}).setdefault("allow", []).append("Bash(cctabs:*)")
json.dump(d, open(f, "w"))
P

say "STEP 4: cctabs new, ON THE DEFAULTS"
run cctabs new first "$WALK_PROJECT" --prompt "SAY-DONE"
sleep 5; run cctabs sessions; run cctabs scrollback first 40

say "STEP 5: CLAUDE, ASKED IN A TAB, OPENS ANOTHER ONE"
run cctabs new driver "$WALK_PROJECT"
sleep 5
run cctabs send driver "OPEN-A-SECOND-TAB: with cctabs, open a tab called tests and ask it to say hello"
sleep 25; run cctabs sessions; run cctabs scrollback tests 40; run cctabs scrollback driver 40; run cctabs scrollback first 40
say "WHAT THE STAND-IN SAW"; tail -c 5000 "$OUT/standin.log"
say "THE OTHER WAYS IN"
if [ $WIN = 1 ] && [ -n "$NEW" ]; then
  for _ in 1 2; do CCTABS_INSTALL_DIR="$(cygpath -w "$OUT/fresh folder")" run powershell -NoProfile -ExecutionPolicy Bypass -File "$(native "$ROOT/install.ps1")"; done
  powershell -NoProfile -Command "(Get-Item HKCU:\Environment).GetValue('Path','','DoNotExpandEnvironmentNames')"
fi
run npm install -g @generativereality/cctabs
( cd "$OUT"; "$(npm prefix -g)$([ $WIN = 1 ] || echo /bin)/cctabs" --version )
say "RESULT"
# The conversation file, not the screen: a runner's hidden tab can draw late.
answered() { grep -rl --include='*.jsonl' HELLO-FROM-THE-NEW-TAB "$HOME/.claude/projects" 2>/dev/null; }
for _ in $(seq 1 15); do answered >/dev/null && break; sleep 2; done
if answered; then
  echo "PASS: Claude opened a second tab, and that tab answered"
  # Every turn is over by now, so no tab may still read as working, shown or not.
  for _ in $(seq 1 10); do cctabs sessions > "$OUT/after.txt" 2>&1; grep -q 'turn in flight' "$OUT/after.txt" || break; sleep 3; done
  cat "$OUT/after.txt"
  if [ -n "$NEW" ] && grep -q 'turn in flight' "$OUT/after.txt"; then
    head -c 700 "$HOME"/.claude/sessions/*.json; echo; cctabs sessions --json
    echo "FAIL: a finished tab still reads as active"; exit 1
  fi
else
  echo "FAIL: no answer from a second tab"; exit 1
fi
