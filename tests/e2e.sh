#!/usr/bin/env bash
# End-to-end test against real package managers.
#
#   tests/e2e.sh <work-dir>
#
# Builds sample npm, pnpm, bun, uv and cargo repos inside <work-dir>, then
# exercises `copytree new`, `list`, `rm`, hook mode and rollback. Run it once
# with a work dir on a copy-on-write volume (APFS, btrfs, XFS reflink=1) and
# once on one without (ext4) to cover both clone paths. Needs network the first
# time so npm, pnpm, bun and uv can fill their caches. Cargo 1.91+ for
# `build.build-dir`.
set -euo pipefail

ROOT="$(cd "$1" && pwd)/ct-e2e-$$"
BIN="${COPYTREE_BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/debug/copytree}"
mkdir -p "$ROOT"
trap 'rm -rf "$ROOT"' EXIT
pass() { printf '  \033[32mok\033[0m  %s\n' "$*"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$*"; exit 1; }
ct() { "$BIN" -q "$@"; }

init_repo() {
  mkdir -p "$1" && cd "$1"
  git init -q -b main
  git config user.email t@example.com && git config user.name test
  printf 'node_modules/\n.env\n.turbo/\n.venv/\n.mypy_cache/\n__pycache__/\n' > .gitignore
}

echo "== npm repo"
init_repo "$ROOT/npm-app"
cat > package.json <<'EOF'
{ "name": "npm-app", "version": "1.0.0", "private": true, "dependencies": { "is-number": "7.0.0" } }
EOF
npm install --silent --no-audit --no-fund >/dev/null
echo 'SECRET=hunter2-not-real' > .env
mkdir -p .turbo && echo cache > .turbo/blob
git add -A && git commit -qm init

P=$(ct new feat-a --print-path)
[ -d "$P" ] || fail "workspace dir missing"
[ "$(git -C "$P" branch --show-current)" = ct/feat-a ] && pass "branch ct/feat-a"
[ -f "$P/node_modules/is-number/package.json" ] && pass "node_modules present" || fail "node_modules missing"
[ "$(cat "$P/.env")" = "SECRET=hunter2-not-real" ] && pass ".env carried" || fail ".env not carried"
[ "$(cat "$P/.turbo/blob")" = cache ] && pass ".turbo seeded" || fail ".turbo not seeded"
ct list | grep -q 'feat-a.*ready' && pass "list shows ready" || fail "list"
ct list --json | python3 -c 'import json,sys; assert json.load(sys.stdin)[0]["status"]=="ready"' && pass "list --json"

echo "dirty" >> "$P/package.json"
echo "new" > "$P/untracked.txt"
ct rm feat-a 2>/dev/null && fail "rm should refuse untracked files" || pass "rm refuses untracked files"
rm "$P/untracked.txt"
ct rm feat-a --wait >/dev/null
[ ! -e "$P" ] && pass "workspace removed" || fail "still there"
git show refs/copytree/feat-a:package.json | grep -q dirty && pass "uncommitted edit saved in refs/copytree/feat-a"
git worktree list | grep -q feat-a && fail "git still lists worktree" || pass "git worktree metadata pruned"

echo "== rollback on failure"
printf '[hooks]\npost_create = ["exit 3"]\n' > .copytree.toml
ct new broken 2>/dev/null && fail "should fail" || true
[ ! -e "$(dirname "$P")/broken" ] && ! git rev-parse -q --verify ct/broken >/dev/null && pass "failed workspace rolled back"
rm .copytree.toml

echo "== hook mode (plain git worktree add)"
ct install-hook >/dev/null
git worktree add -q -b other "$ROOT/npm-other" 2>/dev/null
[ -f "$ROOT/npm-other/node_modules/is-number/package.json" ] && pass "hook installed deps" || fail "hook deps"
[ -f "$ROOT/npm-other/.env" ] && pass "hook carried .env" || fail "hook carry"
ct list | grep -q 'npm-other.*ready' && pass "hook worktree listed as ready"
git checkout -q -b scratch && git checkout -q main && pass "ordinary checkout untouched"
ct uninstall-hook >/dev/null
git worktree remove --force "$ROOT/npm-other"
ct list --json | grep -q npm-other && fail "stale state kept" || pass "state cleaned after git worktree remove"

echo "== paths and unmanaged worktrees"
P=$(ct new rel --no-deps --path "../npm-app/../rel-ws")
ct list | grep -q 'rel .*ready' && pass "relative --path with .. is tracked" || fail "relative --path"
ct rm rel --wait >/dev/null
git worktree add -q --detach "$ROOT/my tree"
ct list | grep -q 'unmanaged' && pass "plain worktree listed as unmanaged"
ct rm "my tree" --wait >/dev/null && git rev-parse -q --verify refs/copytree/my-tree >/dev/null \
  && pass "unmanaged worktree removed with a valid saved ref" || fail "unmanaged rm"
ls -A "$ROOT" | grep -q trash && fail "trash left behind" || pass "no trash left behind"

echo "== pnpm repo"
init_repo "$ROOT/pnpm-app"
cat > package.json <<'EOF'
{ "name": "pnpm-app", "version": "1.0.0", "private": true, "dependencies": { "is-number": "7.0.0" } }
EOF
pnpm install --silent >/dev/null
git add -A && git commit -qm init
P=$(ct new p1 --print-path)
node -e "require('$P/node_modules/is-number')" && pass "pnpm deps resolve in workspace"

echo "== bun repo"
init_repo "$ROOT/bun-app"
cat > package.json <<'EOF'
{ "name": "bun-app", "version": "1.0.0", "private": true, "dependencies": { "is-number": "7.0.0" } }
EOF
bun install --silent >/dev/null
git add -A && git commit -qm init
OUT=$("$BIN" new b1 2>&1)
if grep -q 'copy-on-write clones available' <<<"$OUT"; then
  grep -q 'cloned 1 node_modules' <<<"$OUT" && pass "bun node_modules cloned from main" || fail "bun clone"
else
  grep -q 'bun install --frozen-lockfile' <<<"$OUT" && pass "bun install without copy-on-write" || fail "bun install"
fi
P=$(ct path b1)
node -e "require('$P/node_modules/is-number')" && pass "bun deps resolve in workspace" || fail "bun deps"

echo "== uv repo (editable install must point at the workspace)"
init_repo "$ROOT/uv-app"
mkdir -p src/uvapp && echo 'WHO = "main"' > src/uvapp/__init__.py
cat > pyproject.toml <<'EOF'
[project]
name = "uvapp"
version = "0.1.0"
requires-python = ">=3.9"
dependencies = ["six"]
[build-system]
requires = ["hatchling"]
build-backend = "hatchling.build"
EOF
uv sync -q 2>/dev/null
git add -A && git commit -qm init
P=$(ct new u1 --print-path)
echo 'WHO = "workspace"' > "$P/src/uvapp/__init__.py"
[ "$("$P/.venv/bin/python" -c 'import uvapp; print(uvapp.WHO)')" = workspace ] \
  && pass "workspace venv imports the workspace's own source" || fail "venv points at main"
"$P/.venv/bin/python" -c 'import six' && pass "uv deps installed"
ct rm u1 --force --wait >/dev/null && pass "rm uv workspace"

echo "== cargo repo (external build-dir is cloned per workspace)"
build_dir() { (cd "$1" && cargo metadata -q --format-version 1 --no-deps --offline \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["build_directory"])'); }
export CARGO_BUILD_BUILD_DIR="$ROOT/cargo-build/{workspace-path-hash}"
init_repo "$ROOT/cargo-app"
printf 'target/\n' >> .gitignore
cargo init -q --vcs none --name cargoapp
cargo build -q
git add -A && git commit -qm init
MAIN_BUILD=$(build_dir .)
P=$(ct new c1 --print-path)
WS_BUILD=$(build_dir "$P")
[ "$WS_BUILD" != "$MAIN_BUILD" ] && [ -d "$WS_BUILD/debug/.fingerprint" ] \
  && pass "main's build-dir cloned to the workspace's own" || fail "build-dir not seeded"
(cd "$P" && cargo build -q) && pass "workspace builds"
ct rm c1 --wait -D >/dev/null
[ ! -e "$WS_BUILD" ] && pass "rm deletes the workspace's build-dir" || fail "build-dir left behind"
[ -d "$MAIN_BUILD/debug/.fingerprint" ] && pass "main's build-dir kept" || fail "main's build-dir deleted"
mkdir -p "$WS_BUILD" && echo keep > "$WS_BUILD/marker"
P=$(ct new c1 --print-path)
[ "$(build_dir "$P")" = "$WS_BUILD" ] || fail "same path should resolve to the same build-dir"
ct rm c1 --wait >/dev/null
[ "$(cat "$WS_BUILD/marker" 2>/dev/null)" = keep ] \
  && pass "rm keeps a build-dir that existed before new" || fail "rm deleted a pre-existing build-dir"
P=$(ct new c3 --print-path)
C3_BUILD=$(build_dir "$P")
git worktree add -q -b other-c3 "$ROOT/elsewhere/c3" 2>/dev/null
ct rm "$ROOT/elsewhere/c3" --wait >/dev/null
[ -d "$C3_BUILD/debug/.fingerprint" ] && ct list | grep -q 'c3 .*ready' \
  && pass "rm of an unmanaged namesake keeps the workspace's build-dir and record" \
  || fail "rm of an unmanaged namesake took c3's build-dir or record"
ct rm c3 --wait -D >/dev/null
[ ! -e "$C3_BUILD" ] && pass "rm deletes it once c3 itself goes" || fail "c3's build-dir left behind"
perl -pi -e 's/Hello, world!/v2/' src/main.rs
git commit -qam v2 && cargo build -q
P=$(ct new old --base HEAD~1 --print-path)
[ "$(cd "$P" && cargo run -q)" = "Hello, world!" ] \
  && pass "a workspace at an older commit runs its own code" || fail "workspace ran main's newer code"
ct rm old --wait -D >/dev/null
find "$MAIN_BUILD/debug/.fingerprint" -exec touch -t 203001010000 {} +
J=$("$BIN" -q new c4 --json)
P=$(echo "$J" | python3 -c 'import json,sys; print(json.load(sys.stdin)["workspace"]["path"])')
echo "$J" | grep -q '"detail": "main built after this checkout' || fail "fresh fingerprints cloned"
[ ! -e "$(build_dir "$P")" ] && pass "fingerprints newer than the checkout are not cloned" || fail "build-dir created"
ct rm c4 --wait -D >/dev/null
export CARGO_BUILD_BUILD_DIR="$ROOT/cargo-shared"
cargo build -q
ct new c2 >/dev/null
ct rm c2 --wait -D >/dev/null
[ -d "$ROOT/cargo-shared/debug/.fingerprint" ] && pass "rm keeps a build-dir main shares" || fail "shared build-dir deleted"
unset CARGO_BUILD_BUILD_DIR

# Main and the pool resolve differently, so pool siblings share one build-dir
# that is not main's. The first to seed it records it; rm must still keep it.
mkdir -p .cargo "$ROOT/.copytree/cargo-app/.cargo"
printf '[build]\nbuild-dir = "%s/cargo-build/{workspace-path-hash}"\n' "$ROOT" > .cargo/config.toml
printf '[build]\nbuild-dir = "%s/pool-shared"\n' "$ROOT" > "$ROOT/.copytree/cargo-app/.cargo/config.toml"
echo .cargo/ >> .git/info/exclude
[ "$(build_dir .)" = "$MAIN_BUILD" ] || fail "main should keep its build-dir"
rm -rf "$MAIN_BUILD" && cargo build -q
P5=$(ct new c5 --print-path); P6=$(ct new c6 --print-path)
[ "$(build_dir "$P5")" = "$ROOT/pool-shared" ] && [ "$(build_dir "$P6")" = "$ROOT/pool-shared" ] \
  && [ -d "$ROOT/pool-shared/debug/.fingerprint" ] || fail "pool siblings should share a seeded build-dir"
ct rm c5 --wait -D >/dev/null
[ -d "$ROOT/pool-shared/debug/.fingerprint" ] \
  && pass "rm keeps a build-dir another worktree resolves to" || fail "shared build-dir deleted"
ct rm c6 --wait -D >/dev/null

echo "all e2e checks passed"
