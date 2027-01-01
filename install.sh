#!/bin/bash
# agentic-armor (Rust) — one-command installer.
#
# Ports the TS distribution layer's spirit to the Rust architecture:
#   ./install.sh            — build binary + images, wire the MCP config (pinned DB), verify round-trip
#   ./install.sh --uninstall — remove the MCP config entry (images/binary/DB stay; see --purge)
#
# Design lessons inherited from the TS review-r2 batch (7c07788):
#   - fail honestly: no silent fallbacks; every failure exits non-zero with a message
#   - never leave the config half-written; JSON surgery is atomic + idempotent
#   - the DB (audit trail) is NEVER deleted by default
#
# The verification step drives the real MCP server over stdio — it also doubles
# as the Docker start-wedge detector (builds can work while starts hang; the
# round-trip catches that, CLI probes do not — incident 2026-12-22).

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")" && pwd)"
BINARY="$REPO_ROOT/target/release/agentic-armor"
DB_PATH="$REPO_ROOT/data/agentic_armor.db"
IMAGES=("opencode-sandbox-base:latest" "opencode-sandbox-developer:latest")
CONFIG_DIR="${HOME}/.config/opencode"
CONFIG_FILE="$CONFIG_DIR/opencode.json"
MCP_KEY="agentic-armor"

say()  { printf '[armor] %s\n' "$*"; }
ok()   { printf '[armor] \033[32m✓\033[0m %s\n' "$*"; }
bad()  { printf '[armor] \033[31m✗ %s\033[0m\n' "$*" >&2; }
die()  { bad "$*"; exit 1; }

need() { command -v "$1" >/dev/null 2>&1 || die "missing dependency: $1 — $2"; }

# ---------------------------------------------------------------- uninstall --
if [[ "${1:-}" == "--uninstall" ]]; then
  need python3 "config surgery requires python3"
  [[ -f "$CONFIG_FILE" ]] || die "no config at $CONFIG_FILE — nothing to uninstall"
  python3 - "$CONFIG_FILE" "$MCP_KEY" <<'PY' || die "failed to remove MCP entry"
import json, sys, os
path, key = sys.argv[1], sys.argv[2]
path = os.path.realpath(path)  # write THROUGH a symlink, never replace it
c = json.load(open(path))
mcp = c.setdefault("mcp", {})
if key not in mcp:
    print("[armor] no MCP entry named '%s' — already uninstalled" % key); sys.exit(0)
del mcp[key]
tmp = path + ".tmp"
with open(tmp, "w") as f: json.dump(c, f, indent=2)
os.replace(tmp, path)
print("[armor] MCP entry removed from " + path)
PY
  ok "uninstalled (config entry removed)"
  say "kept: binary, images, audit DB at $DB_PATH (never deleted by default)"
  [[ "${2:-}" == "--purge" ]] && { docker rmi "${IMAGES[@]}" 2>/dev/null || true; ok "images purged"; }
  exit 0
fi

[[ "${1:-}" != "" ]] && die "unknown flag: $1 (only --uninstall [--purge])"

# ------------------------------------------------------------------ preflight --
need docker "Docker must be installed and reachable"
need python3 "config surgery requires python3"
docker info >/dev/null 2>&1 || die "docker daemon not responding — start Docker Desktop first"

# ------------------------------------------------------------------- binary --
if [[ ! -x "$BINARY" ]] || [[ -n "$(find "$REPO_ROOT/src" -newer "$BINARY" -name '*.rs' -print -quit 2>/dev/null)" ]]; then
  need cargo "building requires cargo (rustup); or place a prebuilt binary at $BINARY"
  say "building release binary (source newer than binary or binary missing)…"
  (cd "$REPO_ROOT" && cargo build --release) || die "cargo build failed — fix above errors and re-run"
fi
[[ -x "$BINARY" ]] || die "binary missing after build: $BINARY"
ok "binary ready: $BINARY"

# ------------------------------------------------------------------- images --
for img in "${IMAGES[@]}"; do
  if ! docker image inspect "$img" >/dev/null 2>&1; then
    dockerfile="$REPO_ROOT/docker/sandbox-${img#opencode-sandbox-}.Dockerfile"
    dockerfile="${dockerfile%:latest.Dockerfile}.Dockerfile"
    [[ -f "$dockerfile" ]] || die "no Dockerfile for $img at $dockerfile"
    say "building image $img…"
    docker build -t "$img" -f "$dockerfile" "$REPO_ROOT" \
      || die "image build failed for $img — failing honestly, not continuing"
  fi
done
ok "images ready: ${IMAGES[*]}"

# A fresh checkout has no data/ and the server cannot create the directory itself.
mkdir -p "$REPO_ROOT/data"

# -------------------------------------------------------------------- config --
mkdir -p "$CONFIG_DIR"
python3 - "$CONFIG_FILE" "$MCP_KEY" "$BINARY" "$DB_PATH" <<'PY' || die "config surgery failed"
import json, sys, os
path, key, binary, db = sys.argv[1:5]
path = os.path.realpath(path)  # write THROUGH a symlink, never replace it
c = {}
if os.path.exists(path):
    try: c = json.load(open(path))
    except Exception as e: sys.exit("config %s is not valid JSON: %s" % (path, e))
mcp = c.setdefault("mcp", {})
mcp[key] = {
    "command": [binary],
    "enabled": True,
    # DB pin: the server resolves sqlite:./ relative to ITS cwd, which for
    # daemon-spawned MCP servers is NOT this repo (cwd-sprawl incident) — pin absolute.
    "environment": {"DATABASE_URL": "sqlite:" + db},
}
tmp = path + ".tmp"
with open(tmp, "w") as f: json.dump(c, f, indent=2)
os.replace(tmp, path)
print("[armor] config written: " + path + " (mcp." + key + ", DB pinned)")
PY
ok "config wired: $CONFIG_FILE"

mkdir -p "$REPO_ROOT/data"  # the server opens sqlite:<repo>/data/agentic_armor.db but never creates the directory

# -------------------------------------------------------------- round-trip --
# Drives the REAL MCP server over stdio: create → exec → delete, against the
# pinned DB (the selftest lands in the hash-chained audit trail on purpose).
say "running MCP round-trip selftest…"
SELFTEST_ID="installer-selftest-$(date +%s)"
ROUNDTRIP_OK=0
{ printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"armor-installer","version":"1.0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"task_create\",\"arguments\":{\"taskId\":\"$SELFTEST_ID\",\"name\":\"installer selftest\"}}}" \
  "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"task_exec\",\"arguments\":{\"taskId\":\"$SELFTEST_ID\",\"command\":[\"sh\",\"-c\",\"echo ARMOR_ROUNDTRIP_OK\"],\"timeout\":60000}}}" \
  "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"task_delete\",\"arguments\":{\"taskId\":\"$SELFTEST_ID\"}}}"; \
  sleep 60; } | DATABASE_URL="sqlite:$DB_PATH" "$BINARY" 2>/dev/null | python3 -c "
import sys, json
ok = {}
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    try: m = json.loads(line)
    except Exception: continue
    if m.get('id') in (2,3,4):
        r = m.get('result', {})
        txt = ''.join(c.get('text','') for c in r.get('content',[])) if 'content' in r else ''
        ok[m['id']] = (not m.get('error')) and (not r.get('isError'))
        if m['id'] == 3: ok[3] = ok[3] and ('ARMOR_ROUNDTRIP_OK' in txt)
sys.exit(0 if all(ok.get(i) for i in (2,3,4)) else 1)
" || die "round-trip selftest FAILED — the install is NOT complete. If Docker builds work but this hangs, the daemon start path is wedged: full Docker Desktop teardown + relaunch, then re-run."
ok "round-trip passed: create → exec → delete (audited in $DB_PATH)"

# ------------------------------------------------------------------ summary --
say "done."
say "  binary : $BINARY"
say "  images : ${IMAGES[*]}"
say "  config : $CONFIG_FILE (mcp.$MCP_KEY, DB pinned to $DB_PATH)"
say "next: restart opencode (new sessions get the armor MCP tools)."
