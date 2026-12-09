#!/usr/bin/env bash
# Herdr on Windows, end to end through the cctabs CLI (CI: .github/workflows/herdr-windows.yml).
# A stand-in `claude` on Git Bash's PATH records the argv and folder it was started with, so the
# run needs no signed-in Claude: what is tested is cctabs -> herdr -> the PowerShell pane -> Git
# Bash -> the program, plus list, rename and close. Live Claude on Windows is the winarm walk.
set -uo pipefail
CCTABS="node $(pwd)/dist/index.js"
export CCTABS_TERMINAL=herdr
fail=0
step() { printf '\n== %s\n' "$*"; }
ok() { printf 'PASS %s\n' "$*"; }
bad() { printf 'FAIL %s\n' "$*"; fail=1; }

mkdir -p "$HOME/bin"
cat > "$HOME/bin/claude" <<'FAKE'
#!/usr/bin/env bash
printf '%s\n' "$@" > "$HOME/claude-argv-$$.txt"
pwd -W > "$HOME/claude-cwd-$$.txt" 2>/dev/null || pwd > "$HOME/claude-cwd-$$.txt"
echo "stand-in claude, args: $*"
exec sleep 3600
FAKE
chmod +x "$HOME/bin/claude"
rm -f "$HOME"/claude-argv-*.txt "$HOME"/claude-cwd-*.txt

WORK="$(mktemp -d)/it's a dir"
mkdir -p "$WORK"
( cd "$WORK" && git init -q . )

step "herdr status"
herdr status || true

step "cctabs new"
timeout 120 $CCTABS new herdr-smoke "$WORK" --model 'opus[1m]' ; echo "exit $?"
for i in $(seq 1 30); do ls "$HOME"/claude-argv-*.txt >/dev/null 2>&1 && break; sleep 2; done
if ls "$HOME"/claude-argv-*.txt >/dev/null 2>&1; then
  ok "the program started in the Herdr pane"; echo "argv:"; cat "$HOME"/claude-argv-*.txt; echo "cwd: $(cat "$HOME"/claude-cwd-*.txt)"
  grep -qx 'opus\[1m\]' "$HOME"/claude-argv-*.txt && ok "--model opus[1m] arrived intact" || bad "--model value mangled"
  grep -q "it's a dir" "$HOME"/claude-cwd-*.txt && ok "folder with a quote and spaces" || bad "wrong folder"
else
  bad "nothing started in the pane"
fi

step "herdr panes"
herdr pane list 2>&1 | head -40

step "cctabs list"
out="$($CCTABS list 2>&1)"; echo "$out"
echo "$out" | grep -q herdr-smoke && ok "list shows the tab" || bad "list misses the tab"

step "cctabs rename"
$CCTABS rename herdr-smoke herdr-smoke-2; echo "exit $?"
$CCTABS list 2>&1 | grep -q herdr-smoke-2 && ok "renamed" || bad "rename not seen"

step "cctabs close"
$CCTABS close herdr-smoke-2 2>&1; echo "exit $?"
sleep 2
$CCTABS list 2>&1 | grep -q herdr-smoke-2 && bad "still listed after close" || ok "closed"

step "result"
[ $fail = 0 ] && echo "ALL PASS" || echo "SOME FAILED"
exit $fail
