#!/usr/bin/env bash
# End-to-end UI tests for Lore working copies, against a real Lore server on
# 127.0.0.1: clone, stage and commit, push, sync, branches, merge with a
# conflict, locks, history, file history, revert, bisect, login, download of
# lore, working without the
# server. Drives the real app
# through scripted input (GK_DX11_INPUT_SCRIPT) and checks the working copies
# with the lore command line tool.
# Needs lore and loreserver from scripts/fetch-lore.sh (or GITKWAKEN_LORE and
# GITKWAKEN_LORESERVER); without them the suite is skipped, or fails when
# GITKWAKEN_REQUIRE_LORE is set.
# The login needs target/release/examples/fake_issuer.exe next to the app:
#   cargo build --release -p gk-lore --example fake_issuer
# Usage: scripts/run-e2e-lore.sh <path to gitkwaken.exe> [scenario filter]
set -uo pipefail
EXE="$1"
FILTER="${2:-}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK="$ROOT/bench-data/e2e-lore"
# Safety: git and the app must never climb out of the test area into a real
# repository.
export GIT_CEILING_DIRECTORIES="$(cygpath -m "$(dirname "$WORK")")"
LORE="${GITKWAKEN_LORE:-$ROOT/target/lore-bin/lore.exe}"
SERVER="${GITKWAKEN_LORESERVER:-$ROOT/target/lore-bin/loreserver.exe}"
if [ ! -f "$LORE" ] || [ ! -f "$SERVER" ]; then
  if [ -n "${GITKWAKEN_REQUIRE_LORE:-}" ]; then echo "FAIL lore: no lore / loreserver"; exit 1; fi
  echo "SKIPPED: lore and loreserver not found; run scripts/fetch-lore.sh first"
  exit 0
fi
mkdir -p "$(dirname "$WORK")"
if ! mkdir "$WORK.lock" 2>/dev/null; then echo "another run of this suite is active ($WORK.lock)"; exit 3; fi
server_pid=
issuer_pid=
stop_issuer() {
  [ -n "$issuer_pid" ] || return 0
  kill "$issuer_pid" 2>/dev/null
  wait "$issuer_pid" 2>/dev/null
  issuer_pid=
}
stop_server() {
  [ -n "$server_pid" ] || return 0
  kill "$server_pid" 2>/dev/null
  wait "$server_pid" 2>/dev/null
  server_pid=
}
trap 'stop_server; stop_issuer; rmdir "$WORK.lock" 2>/dev/null' EXIT
OUT="$WORK/shots"
rm -rf "$WORK"; mkdir -p "$OUT" "$WORK/config"
W="$(cygpath -m "$WORK")"
pass=0; fail=0
ok() { echo "PASS $1"; pass=$((pass + 1)); }
bad() { echo "FAIL $1: $2"; fail=$((fail + 1)); }
want() { [ -z "$FILTER" ] || [[ "$1" == *"$FILTER"* ]]; }

# Nothing of the tests in the user's profile, and no background service.
export GITKWAKEN_LORE="$(cygpath -w "$LORE")"
export LORE_GLOBAL_PATH="$W/global" LORE_AUTH_PATH="$W/auth" LORE_AUTH_STORE=fallback LORE_USE_SERVICE=0
unset LORE_ENV
export GITKWAKEN_NO_BROWSER=1

listening() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
start_server() { # [more configuration]
  local try
  for try in 1 2 3; do
    PORT=$((20000 + RANDOM % 10000)); local http=$((PORT + 10001))
    cat > "$WORK/config/local.toml" <<TOML
[server.quic]
host = "127.0.0.1"
port = $PORT
[server.quic_internal]
host = "127.0.0.1"
[server.grpc]
host = "127.0.0.1"
port = $PORT
[server.grpc_internal]
host = "127.0.0.1"
[server.http]
host = "127.0.0.1"
port = $http
[immutable_store.local]
path = "$W/store"
[mutable_store.local]
path = "$W/store"
${1:-}
TOML
    (cd "$WORK" && exec "$SERVER" --config "$W/config") > "$WORK/server.log" 2>&1 < /dev/null &
    server_pid=$!
    for _ in $(seq 1 100); do
      if listening "$PORT" && listening "$http"; then return 0; fi
      kill -0 "$server_pid" 2>/dev/null || break
      sleep 0.2
    done
    stop_server
  done
  echo "FAIL server: did not start"; tail -20 "$WORK/server.log"; exit 1
}

# l <working copy> <arguments>: the lore command line tool, checked output.
l() { local d="$1"; shift; (cd "$WORK/$d" && "$LORE" --no-pager --non-interactive "$@" 2>&1); }
lj() { local d="$1"; shift; l "$d" --json "$@"; }
# Number and message of the newest revision; with --remote the server's.
number() { lj "$1" ${2:-} history 1 | grep -o '"revisionNumber":[0-9]*' | head -1 | cut -d: -f2; }
message() { lj "$1" ${2:-} history 1 | grep -o '"data":"[^"]*"' | tr '\n' ' '; }
branch() { lj "$1" --offline status | grep -o '"branchName":"[^"]*"' | head -1 | cut -d'"' -f4; }

# from_git <working copy> <date> <commit>: marks what is staged as imported.
from_git() { l "$1" revision metadata set git-date "$2" git-author "Cleo <cleo@example.com>" git-commit "$3"; }

# project <name>: a repository on the server with a few revisions and two
# working copies, <name>/ann and <name>/bob.
project() {
  local a="$WORK/$1/ann" u="lore://127.0.0.1:$PORT/$1"
  mkdir -p "$a/docs" "$a/src" "$a/maps"
  {
    l "$1/ann" --identity "Ann <ann@example.com>" repository create "$u"
    printf 'My project\n\nHow to build it:\n1. Get the tools.\n2. Run the build.\n' > "$a/docs/guide.md"
    printf 'speed = 1\njump = 2\n' > "$a/src/player.txt"
    printf 'town\0\1\2\3map' > "$a/maps/town.map"
    l "$1/ann" stage --scan docs src maps
    from_git "$1/ann" 2021-03-04T05:06:07+03:00 0123456789abcdef0123456789abcdef01234567
    l "$1/ann" commit "First files"
    printf 'speed = 2\njump = 2\n' > "$a/src/player.txt"
    printf 'forest\0\1\2\3map' > "$a/maps/forest.map"
    l "$1/ann" stage --scan src maps
    from_git "$1/ann" 2021-05-06T17:08:09+03:00 89abcdef0123456789abcdef0123456789abcdef
    l "$1/ann" commit "Faster player and a forest"
    printf 'My project\n\nHow to build it:\n1. Get the tools.\n2. Run the build.\n3. Play.\n' > "$a/docs/guide.md"
    l "$1/ann" stage --scan docs && l "$1/ann" commit "Guide: how to play"
    l "$1/ann" push
    l "$1" clone --identity "Bob <bob@example.com>" "$u" "$W/$1/bob"
  } > "$WORK/$1.log" || { echo "ABORT: cannot set up $1"; cat "$WORK/$1.log"; exit 2; }
}

# run <script name> <working copy> <view> [VAR=value ...]
run() {
  local name="$1" repo="$WORK/$2" view="$3"; shift 3
  if [ ! -e "$repo/.lore/config.toml" ]; then echo "ABORT $name: $repo is not a Lore working copy"; exit 2; fi
  local cfg="$WORK/cfg-$name"
  mkdir -p "$cfg"
  printf 'auto_fetch_minutes = 0\n' > "$cfg/settings.toml"
  sed -e "s#\$OUT#$W/shots#g" -e "s#\$WORK#$W#g" -e "s#\$PORT#$PORT#g" \
    "$ROOT/scripts/e2e/$name.script" > "$WORK/$name.script"
  env "$@" GK_DX11_INPUT_SCRIPT="$W/$name.script" \
    GITKWAKEN_CONFIG_DIR="$(cygpath -w "$cfg")" \
    GITKWAKEN_START_VIEW="$view" GITKWAKEN_NO_UPDATE_CHECK=1 \
    timeout 120 "$EXE" "$(cygpath -m "$repo")"
}

# file <working copy> <path>: one line, for comparisons.
file() { tr '\n' ' ' < "$WORK/$1/$2"; }

start_server

# ---------------------------------------------------------------- clone
if want clone; then
  project clone
  mkdir -p "$WORK/clones"
  run l-clone clone/ann status
  [ -f "$WORK/clones/clone/docs/guide.md" ] && [ -f "$WORK/clones/clone/.lore/config.toml" ] \
    && grep -q 'clones.*clone' "$WORK/cfg-l-clone/settings.toml" \
    && ok clone || bad clone "no working copy, or it did not open"
fi

# ---------------------------------------------------------------- only some folders
if want folders; then
  project parts
  mkdir -p "$WORK/parts/clones"
  run l-clone-folders parts/ann status
  c="$WORK/parts/clones/parts"
  [ "$(ls "$c")" = src ] && grep -q "use_shared_store = true" "$c/.lore/config.toml" \
    && ok clone-folders || bad clone-folders "$(ls -a "$c"; cat "$c/.lore/config.toml")"
  run l-folders parts/ann status
  [ "$(ls "$WORK/parts/ann")" = src ] && [[ "$(lj parts/ann --offline status --scan)" != *repositoryStatusFile* ]] \
    && ok folders || bad folders "$(ls -a "$WORK/parts/ann"; lj parts/ann --offline status --scan)"
fi

# ---------------------------------------------------------------- only some files
if want clone-files; then
  project files
  mkdir -p "$WORK/files/clones"
  {
    l files/ann file dependency add maps/town.map src/player.txt
    # Lore does not commit a dependency alone: it needs a changed file with it.
    printf 'town2\0map' > "$WORK/files/ann/maps/town.map"
    l files/ann stage --scan maps && l files/ann commit "What the town needs" && l files/ann push
  } >> "$WORK/files.log"
  run l-clone-files files/ann status
  c="$WORK/files/clones/files"
  [ "$(cd "$c" && find . -name .lore -prune -o -type f -print | sort | tr '\n' ' ')" = "./maps/town.map ./src/player.txt " ] \
    && [[ "$(lj files/clones/files --offline status --scan)" != *repositoryStatusFile* ]] \
    && ok clone-files || bad clone-files "$(ls -R "$c")"
fi

# ---------------------------------------------------------------- workspaces
if want workspace; then
  project spaces
  l spaces clone --use-shared-store --identity "Cleo <cleo@example.com>" "lore://127.0.0.1:$PORT/spaces" "$W/spaces/cleo" >> "$WORK/spaces.log"
  run l-workspace spaces/cleo status
  [ -f "$WORK/spaces/cleo-2/docs/guide.md" ] && [ "$(lj spaces/cleo repository instance list | grep -c '"repositoryInstance"')" = 2 ] \
    && grep -q cleo-2 "$WORK/cfg-l-workspace/settings.toml" \
    && ok workspace-new || bad workspace-new "$(lj spaces/cleo repository instance list)"
  printf 'speed = 3\n' > "$WORK/spaces/cleo-2/src/player.txt"
  run l-workspace-delete spaces/cleo-2 status
  [ ! -e "$WORK/spaces/cleo-2" ] && [ -f "$WORK/spaces/cleo/docs/guide.md" ] \
    && [ "$(lj spaces/cleo repository instance list | grep -c '"repositoryInstance"')" = 1 ] \
    && ok workspace-delete || bad workspace-delete "$(lj spaces/cleo repository instance list)"
fi

# ---------------------------------------------------------------- commit, push, discard
if want commit-push; then
  project commit
  printf 'speed = 5\njump = 2\n' > "$WORK/commit/ann/src/player.txt"
  printf 'not yet\n' > "$WORK/commit/ann/notes.txt"
  run l-commit-push commit/ann status
  m=$(message commit/bob --remote)
  [[ "$m" == *"Faster player"* ]] && [ "$(number commit/bob --remote)" = 4 ] \
    && ok commit-push || bad commit-push "newest on the server: $m"
  left=$(lj commit/ann --offline status --scan)
  [[ "$left" == *notes.txt* ]] && [[ "$left" != *player.txt* ]] \
    && ok commit-only-staged || bad commit-only-staged "$left"
fi

if want discard; then
  project discard
  printf 'broken\n' > "$WORK/discard/ann/docs/guide.md"
  run l-discard discard/ann status
  [[ "$(file discard/ann docs/guide.md)" == *"3. Play."* ]] \
    && ok discard || bad discard "$(file discard/ann docs/guide.md)"
fi

# ---------------------------------------------------------------- sync
if want sync; then
  project sync
  printf 'speed = 9\njump = 2\n' > "$WORK/sync/bob/src/player.txt"
  { l sync/bob stage --scan src && l sync/bob commit "Bob is faster" && l sync/bob push; } >> "$WORK/sync.log"
  run l-sync sync/ann history
  [ "$(file sync/ann src/player.txt)" = "speed = 9 jump = 2 " ] && [ "$(number sync/ann)" = 4 ] \
    && ok sync || bad sync "$(file sync/ann src/player.txt)"
fi

# ---------------------------------------------------------------- branches
if want branch; then
  project branch
  run l-branch branch/ann status
  [ "$(branch branch/ann)" = feature/trees ] && ok branch-create || bad branch-create "on $(branch branch/ann)"
  printf 'trees\n' > "$WORK/branch/ann/maps/trees.txt"
  { l branch/ann stage --scan maps && l branch/ann commit "Trees"; } >> "$WORK/branch.log"
  run l-switch branch/ann status
  [ "$(branch branch/ann)" = main ] && [ ! -e "$WORK/branch/ann/maps/trees.txt" ] \
    && ok branch-switch || bad branch-switch "on $(branch branch/ann)"
  run l-merge branch/ann history
  [ "$(branch branch/ann)" = main ] && [ -f "$WORK/branch/ann/maps/trees.txt" ] \
    && [[ "$(message branch/ann)" == *"Merge feature/trees into main"* ]] \
    && ok branch-merge || bad branch-merge "$(message branch/ann)"
fi

if want tools; then
  project tools
  a="$WORK/tools/ann"
  {
    l tools/ann branch create feature/trees
    printf 'trees\n' > "$a/maps/trees.txt"
    printf 'speed = 9\njump = 2\n' > "$a/src/player.txt"
    l tools/ann stage --scan maps src && l tools/ann commit "Trees" && l tools/ann push
    l tools/ann branch switch main
    printf 'speed = 7\njump = 2\n' > "$a/src/player.txt"
    l tools/ann stage --scan src && l tools/ann commit "Main speed"
  } >> "$WORK/tools.log"
  run l-branch-tools tools/ann status
  l tools/bob push > /dev/null
  [[ "$(lj tools/bob --remote branch metadata get --branch=main protect)" == *'"data":true'* ]] \
    && [ "$(number tools/bob --remote)" = 3 ] \
    && ok branch-protect || bad branch-protect "$(number tools/bob --remote)"
  [[ "$(lj tools/bob --remote branch list)" != *feature/trees* ]] \
    && ok branch-archive || bad branch-archive "$(lj tools/bob --remote branch list)"
  run l-reset tools/ann history
  [ "$(number tools/ann --offline)" = 3 ] && [ "$(file tools/ann src/player.txt)" = "speed = 2 jump = 2 " ] \
    && ok branch-reset || bad branch-reset "$(number tools/ann --offline) $(file tools/ann src/player.txt)"
fi

if want dependencies; then
  project needs
  run l-dependencies needs/ann status
  [[ "$(lj needs/ann file dependency list maps/town.map)" == *src/player.txt* ]] \
    && [[ "$(message needs/ann --offline)" == *"What the town needs"* ]] \
    && ok dependencies || bad dependencies "$(message needs/ann --offline)"
  [ "$(cd "$WORK/needs/ann" && find . -name .lore -prune -o -type f -print | sort | tr '\n' ' ')" = "./maps/town.map ./src/player.txt " ] \
    && [[ "$(lj needs/ann --offline status --scan)" != *repositoryStatusFile* ]] \
    && ok keep-files || bad keep-files "$(ls -R "$WORK/needs/ann")"
fi

if want conflict; then
  project conflict
  a="$WORK/conflict/ann"
  {
    l conflict/ann branch create feature/trees
    printf 'speed = 50\njump = 2\n' > "$a/src/player.txt"
    l conflict/ann stage --scan src && l conflict/ann commit "Branch speed"
    l conflict/ann branch switch main
    printf 'speed = 7\njump = 2\n' > "$a/src/player.txt"
    l conflict/ann stage --scan src && l conflict/ann commit "Main speed"
  } >> "$WORK/conflict.log"
  run l-conflict conflict/ann status
  [ "$(file conflict/ann src/player.txt)" = "speed = 50 jump = 2 " ] \
    && [[ "$(message conflict/ann)" == *"Merge into main"* ]] \
    && [[ "$(lj conflict/ann --offline status --scan)" != *repositoryStatusFile* ]] \
    && ok conflict || bad conflict "$(file conflict/ann src/player.txt) / $(message conflict/ann)"
fi

# ---------------------------------------------------------------- locks
if want lock; then
  project lock
  printf 'town2' > "$WORK/lock/ann/maps/town.map"
  run l-lock lock/ann status
  [[ "$(lj lock/bob lock query)" == *maps/town.map* ]] && ok lock || bad lock "$(lj lock/bob lock query)"
  run l-unlock lock/ann locks
  [[ "$(lj lock/bob lock query)" != *maps/town.map* ]] && ok unlock || bad unlock "$(lj lock/bob lock query)"
fi

# ---------------------------------------------------------------- files that cannot be merged
if want unmergeable; then
  project never
  l never/ann repository metadata set unmergeable .map >> "$WORK/never.log"
  printf 'town2' > "$WORK/never/ann/maps/town.map"
  run l-unmergeable-lock never/ann status
  [[ "$(lj never/bob lock query)" == *maps/town.map* ]] \
    && ok unmergeable-lock || bad unmergeable-lock "$(lj never/bob lock query)"
  printf 'My guide\n' > "$WORK/never/ann/docs/guide.md"
  run l-unmergeable-set never/ann status
  rule=$(lj never/ann file unmergeable show docs/guide.md)
  [[ "$rule" == *'"unmergeable":true,"source":"file"'* ]] \
    && ok unmergeable-set || bad unmergeable-set "$rule"
fi

# ---------------------------------------------------------------- history
if want history; then
  project history
  run l-history history/ann history
  [ -s "$OUT/history.png" ] && ok history || bad history "no screenshot"
fi

# ---------------------------------------------------------------- history of a file, blame
if want file-history; then
  project filehistory
  printf 'speed = 3\njump = 2\n' > "$WORK/filehistory/ann/src/player.txt"
  run l-file-history filehistory/ann status
  [ -s "$OUT/file-history.png" ] && [ -s "$OUT/blame.png" ] \
    && ok file-history || bad file-history "no screenshot"
fi

# ---------------------------------------------------------------- revert with a conflict
if want revert; then
  project revert
  printf 'speed = 7\njump = 2\n' > "$WORK/revert/ann/src/player.txt"
  { l revert/ann stage --scan src && l revert/ann commit "Main speed"; } >> "$WORK/revert.log"
  run l-revert revert/ann history
  [[ "$(lj revert/ann --offline status)" == *'"flagConflictUnresolved":true'* ]] \
    && ok revert-conflict || bad revert-conflict "$(lj revert/ann --offline status)"
  run l-revert-abort revert/ann status
  [ "$(file revert/ann src/player.txt)" = "speed = 7 jump = 2 " ] && [ "$(number revert/ann)" = 4 ] \
    && [ -f "$WORK/revert/ann/maps/forest.map" ] \
    && [[ "$(lj revert/ann --offline status --scan)" != *repositoryStatusFile* ]] \
    && ok revert-abort || bad revert-abort "$(file revert/ann src/player.txt) / $(message revert/ann)"
  run l-revert-commit revert/ann history
  [ "$(number revert/ann)" = 5 ] && [[ "$(message revert/ann)" == *"Take the guide back"* ]] \
    && [[ "$(file revert/ann docs/guide.md)" != *Play* ]] \
    && ok revert || bad revert "$(message revert/ann)"
fi

# ---------------------------------------------------------------- cherry-pick, restore, message
if want cherry-pick; then
  project pick
  a="$WORK/pick/ann"
  {
    l pick/ann branch create trees
    printf 'trees\n' > "$a/maps/trees.txt"
    l pick/ann stage --scan maps && l pick/ann commit "Trees"
    l pick/ann branch switch main
  } >> "$WORK/pick.log"
  run l-cherry-pick pick/ann history
  [ "$(branch pick/ann)" = main ] && [ "$(number pick/ann)" = 4 ] && [ "$(file pick/ann maps/trees.txt)" = "trees " ] \
    && [[ "$(message pick/ann)" == *'"Trees"'* ]] \
    && ok cherry-pick || bad cherry-pick "$(branch pick/ann) $(message pick/ann)"
fi

if want restore; then
  project restore
  run l-restore restore/ann history
  [ "$(number restore/bob --remote)" = 4 ] && [[ "$(message restore/bob --remote)" == *"Restore revision #2"* ]] \
    && [[ "$(file restore/ann docs/guide.md)" != *Play* ]] \
    && ok restore || bad restore "$(message restore/bob --remote)"
fi

if want amend; then
  project amend
  printf 'speed = 2\njump = 4\n' > "$WORK/amend/ann/src/player.txt"
  { l amend/ann stage --scan src && l amend/ann commit "Jmup"; } >> "$WORK/amend.log"
  run l-amend amend/ann history
  [ "$(number amend/ann)" = 4 ] && [[ "$(message amend/ann)" == *"Player with better jumps"* ]] \
    && [ "$(file amend/ann src/player.txt)" = "speed = 2 jump = 4 " ] \
    && ok amend || bad amend "$(message amend/ann)"
fi

# ---------------------------------------------------------------- compare, bisect
if want bisect; then
  project bisect
  run l-bisect bisect/ann history
  at() { lj bisect/ann --offline status | grep -o '"revisionNumber":[0-9]*' | head -1 | cut -d: -f2; }
  [ "$(at)" = 2 ] && ok bisect || bad bisect "on #$(at)"
  run l-newest bisect/ann history
  [ "$(at)" = 3 ] && ok bisect-back || bad bisect-back "on #$(at)"
  run l-bisect-end bisect/ann history
  [ "$(at)" = 3 ] && [ -s "$OUT/bisect-end.png" ] && ok bisect-end || bad bisect-end "on #$(at)"
fi

# ---------------------------------------------------------------- download of lore
# A computer without lore: the app installs the release it is pinned to, from
# a folder here instead of GitHub, and refuses anything else.
if want download; then
  zip="$(ls "$(dirname "$LORE")"/archive/lore-v*.zip 2>/dev/null | head -n 1)"
  if [ -z "$zip" ]; then
    bad download "no archive next to $LORE; delete the folder and run scripts/fetch-lore.sh"
  else
    project download
    printf "speed = 3\n" > "$WORK/download/ann/src/player.txt"
    mkdir -p "$WORK/releases" "$WORK/wrong" "$WORK/home/AppData/Local"
    cp "$zip" "$WORK/releases/"
    head -c 1000000 "$zip" > "$WORK/wrong/$(basename "$zip")"
    bare="$(dirname "$(command -v git)"):/usr/bin:/c/Windows/System32:/c/Windows"
    for s in wrong releases; do
      run l-download-$s download/ann status GITKWAKEN_LORE= PATH="$bare" \
        USERPROFILE="$(cygpath -w "$WORK/home")" GITKWAKEN_LORE_DOWNLOAD="$W/$s"
    done
    [ -z "$(ls -A "$WORK/cfg-l-download-wrong/tools" 2>/dev/null)" ] \
      && ok download-wrong-file || bad download-wrong-file "$(ls -R "$WORK/cfg-l-download-wrong/tools")"
    t="$WORK/cfg-l-download-releases/tools"
    [ "$(ls "$t")" = lore-0.16.0 ] && cmp -s "$t/lore-0.16.0/lore.exe" "$LORE" \
      && [ -s "$t/lore-0.16.0/LICENSE.txt" ] && [ -s "$WORK/cfg-l-download-releases/settings.toml" ] \
      && [[ "$(lj download/ann --offline status)" == *'"flagStaged":true'* ]] \
      && ok download || bad download "$(ls -R "$t") $(lj download/ann --offline status)"
  fi
fi

# ---------------------------------------------------------------- login
# A server with a login provider; the provider approves after some polls. The
# push that needs the login goes on after it, and so does a clone.
if want login; then
  issuer="$(dirname "$EXE")/examples/fake_issuer.exe"
  if [ ! -f "$issuer" ]; then
    bad login "$issuer is missing: cargo build --release -p gk-lore --example fake_issuer"
  else
    stop_server
    "$issuer" $((30001 + RANDOM % 5000)) 5 > "$WORK/issuer.toml" &
    issuer_pid=$!
    for _ in $(seq 1 50); do [ -s "$WORK/issuer.toml" ] && break; sleep 0.1; done
    start_server "$(cat "$WORK/issuer.toml")"
    a="$WORK/login/ann" u="lore://127.0.0.1:$PORT/login"
    mkdir -p "$a" "$WORK/logins"
    {
      l login login --no-browser "$u"
      l login/ann repository create "$u"
      echo one > "$a/a.txt"
      l login/ann stage --scan a.txt && l login/ann commit "One" && l login/ann push
      echo two > "$a/a.txt"
      l login/ann stage --scan a.txt && l login/ann commit "Two"
      l login/ann auth clear
    } > "$WORK/login.log" || { echo "ABORT: cannot set up login"; cat "$WORK/login.log"; exit 2; }
    run l-login login/ann history
    [ "$(number login/ann --remote)" = 2 ] && ok login-push || bad login-push "$(message login/ann --remote)"
    l login/ann auth clear > /dev/null
    run l-login-clone login/ann status
    [ -f "$WORK/logins/login/a.txt" ] && ok login-clone || bad login-clone "no working copy"
    l login/ann auth clear > /dev/null
    stop_server
    stop_issuer
    start_server
  fi
fi

# ---------------------------------------------------------------- no server
if want offline; then
  project offline
  stop_server
  printf 'offline\n' > "$WORK/offline/ann/docs/guide.md"
  run l-offline offline/ann status
  m=$(lj offline/ann --offline history 1)
  [[ "$m" == *"Made offline"* ]] && ok offline || bad offline "$m"
fi

echo "passed: $pass, failed: $fail"
[ "$fail" = 0 ]
