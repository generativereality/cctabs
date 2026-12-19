#!/usr/bin/env bash
# Sync cctabs plugin files to the generativereality/plugins marketplace repo
# and verify everything is in sync before publishing.
#
# Usage:
#   ./scripts/sync-plugin.sh          # sync + commit + push
#   ./scripts/sync-plugin.sh --check  # just verify (used by prepack)
#
# Expects the plugins repo at ../plugins (alongside this repo).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(dirname "$SCRIPT_DIR")"
PLUGINS_DIR="$REPO_ROOT/../plugins"
CHECK_ONLY=false
[ "${1:-}" = "--check" ] && CHECK_ONLY=true

if [ ! -d "$PLUGINS_DIR/.git" ]; then
  echo "Error: plugins repo not found at $PLUGINS_DIR"
  echo "Clone it:  git clone <plugins-repo-url> $(cd "$REPO_ROOT/.." && pwd)/plugins"
  exit 1
fi

VERSION=$(node -p "require('$REPO_ROOT/package.json').version")
PLUGIN_VERSION=$(node -p "require('$PLUGINS_DIR/plugins/cctabs/.claude-plugin/plugin.json').version")

ERRORS=0

# Check version match
if [ "$VERSION" != "$PLUGIN_VERSION" ]; then
  echo "MISMATCH: package.json=$VERSION but plugins repo plugin.json=$PLUGIN_VERSION"
  ERRORS=1
fi

# Check the whole skill directory matches: SKILL.md AND the references/ files it
# links to. Checking SKILL.md alone would publish a skill whose pointers lead
# nowhere.
if ! diff -rq "$REPO_ROOT/skills/cctabs" "$PLUGINS_DIR/plugins/cctabs/skills/cctabs" >/dev/null 2>&1; then
  echo "MISMATCH: skills/cctabs/ differs from plugins repo"
  diff -rq "$REPO_ROOT/skills/cctabs" "$PLUGINS_DIR/plugins/cctabs/skills/cctabs" 2>&1 | sed 's/^/  /' || true
  ERRORS=1
fi

# The directory listing's files: the plugin's README (its page in Claude's
# plugin directory), LICENSE and icon. Sources live in .claude-plugin/ here.
# README and LICENSE go to the plugin root, where the directory reads them.
for pair in "README.md:README.md" "LICENSE:LICENSE" "icon.png:.claude-plugin/icon.png"; do
  src="$REPO_ROOT/.claude-plugin/${pair%%:*}"; dst="$PLUGINS_DIR/plugins/cctabs/${pair#*:}"
  if ! cmp -s "$src" "$dst"; then
    echo "MISMATCH: .claude-plugin/${pair%%:*} differs from plugins repo ${pair#*:}"
    ERRORS=1
  fi
done
if ! cmp -s "$REPO_ROOT/.claude-plugin/plugin.json" "$PLUGINS_DIR/plugins/cctabs/.claude-plugin/plugin.json"; then
  echo "MISMATCH: .claude-plugin/plugin.json differs from plugins repo"
  ERRORS=1
fi

# The marketplace's own catalog entry (.claude-plugin/marketplace.json in the
# plugins repo) is what `/plugin` shows when someone browses. It keeps its own
# copy of the description, which drifted for months while plugin.json was kept
# current, so it is checked and synced from plugin.json too.
MARKETPLACE="$PLUGINS_DIR/.claude-plugin/marketplace.json"
catalog_description_matches() {
  node -e '
    const want = require(process.argv[1]).description;
    const entry = require(process.argv[2]).plugins.find(p => p.name === "cctabs");
    process.exit(entry && entry.description === want ? 0 : 1);
  ' "$REPO_ROOT/.claude-plugin/plugin.json" "$MARKETPLACE"
}
if ! catalog_description_matches; then
  echo "MISMATCH: the cctabs entry in plugins repo .claude-plugin/marketplace.json has another description than plugin.json"
  ERRORS=1
fi

if [ "$CHECK_ONLY" = true ]; then
  if [ "$ERRORS" -ne 0 ]; then
    echo ""
    echo "Run: ./scripts/sync-plugin.sh"
    exit 1
  fi
  echo "Plugins repo in sync (v$VERSION)"
  exit 0
fi

# Sync files
mkdir -p "$PLUGINS_DIR/plugins/cctabs/.claude-plugin" "$PLUGINS_DIR/plugins/cctabs/skills"
cp "$REPO_ROOT/.claude-plugin/plugin.json" "$PLUGINS_DIR/plugins/cctabs/.claude-plugin/plugin.json"
cp "$REPO_ROOT/.claude-plugin/icon.png" "$PLUGINS_DIR/plugins/cctabs/.claude-plugin/icon.png"
cp "$REPO_ROOT/.claude-plugin/README.md" "$PLUGINS_DIR/plugins/cctabs/README.md"
cp "$REPO_ROOT/.claude-plugin/LICENSE" "$PLUGINS_DIR/plugins/cctabs/LICENSE"
# Replace the skill directory wholesale, so a reference file removed here is
# removed there too.
rm -rf "$PLUGINS_DIR/plugins/cctabs/skills/cctabs"
cp -R "$REPO_ROOT/skills/cctabs" "$PLUGINS_DIR/plugins/cctabs/skills/cctabs"

# Carry plugin.json's description into the catalog entry, touching nothing else
# in the file (key order, indentation and the other plugins' entries stay as
# they are).
if ! catalog_description_matches; then
  node -e '
    const fs = require("fs");
    const [src, file] = process.argv.slice(1);
    const want = require(src).description;
    const text = fs.readFileSync(file, "utf8");
    const data = JSON.parse(text);
    const entry = data.plugins.find(p => p.name === "cctabs");
    if (!entry) { console.error("no cctabs entry in " + file); process.exit(1); }
    const old = JSON.stringify(entry.description);
    if (text.split(old).length !== 2) { console.error("cctabs description not unique in " + file); process.exit(1); }
    fs.writeFileSync(file, text.replace(old, JSON.stringify(want)));
  ' "$REPO_ROOT/.claude-plugin/plugin.json" "$MARKETPLACE"
fi

cd "$PLUGINS_DIR"
# `git status`, not `git diff`: a sync that only ADDS files (the README,
# LICENSE and icon, the first time) is invisible to `git diff`, and would be
# reported as up to date and never pushed.
if [ -z "$(git status --porcelain -- plugins/cctabs .claude-plugin/marketplace.json)" ]; then
  echo "Plugins repo already up to date (v$VERSION)"
  exit 0
fi

git add plugins/cctabs .claude-plugin/marketplace.json
git commit -m "chore: sync cctabs to $VERSION"
git push

echo "Synced cctabs v$VERSION to plugins repo"
