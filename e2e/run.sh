#!/bin/bash
# End-to-end check of the real binary: starts a box for a throwaway repo and
# checks the security properties from CLAUDE.md section 5 from outside.
#
#   e2e/run.sh              without the firewall: needs no root, prompts for nothing
#   e2e/run.sh --firewall   with the pf rules: asks for sudo once at the start
#
# It uses its own HOME, so your config, your boxes and your vault are not
# touched: the LLM gateway is a local fake and the key comes from an
# environment variable. Needs the box image (`sandcastle init`) and, for the
# egress checks, internet access.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FIREWALL=0
[ "${1:-}" = "--firewall" ] && FIREWALL=1

FAILS=0
step() { printf '\n== %s\n' "$*"; }
pass() { printf 'PASS  %s\n' "$*"; }
fail() { printf 'FAIL  %s\n' "$*"; FAILS=$((FAILS + 1)); }
note() { printf 'NOTE  %s\n' "$*"; }
expect_ok() { local d="$1"; shift; if "$@" >/dev/null 2>&1; then pass "$d"; else fail "$d"; fi; }
expect_fail() { local d="$1"; shift; if "$@" >/dev/null 2>&1; then fail "$d"; else pass "$d"; fi; }
# expect_text "description" needle haystack
expect_text() { if printf '%s' "$3" | grep -qF -- "$2"; then pass "$1"; else fail "$1 (got: $(printf '%s' "$3" | head -c 300))"; fi; }
expect_no_text() { if printf '%s' "$3" | grep -qF -- "$2"; then fail "$1"; else pass "$1"; fi; }

step "Build"
# SANDCASTLE_BIN checks a binary that is already built, such as the CLI in an
# installed app: no Rust needed. Otherwise the checkout is built with cargo.
APP_CLI="/Applications/sandcastle.app/Contents/MacOS/sandcastle"
if [ -n "${SANDCASTLE_BIN:-}" ]; then
  BIN="$SANDCASTLE_BIN"
elif command -v cargo >/dev/null; then
  (cd "$ROOT" && cargo build --release --quiet) || { echo "build failed"; exit 1; }
  BIN="$ROOT/target/release/sandcastle"
elif [ -x "$APP_CLI" ]; then
  BIN="$APP_CLI"
  note "cargo not found: checking the CLI of the installed app"
else
  echo "cargo not found and no app installed; set SANDCASTLE_BIN to a sandcastle binary"; exit 1
fi
note "checking $("$BIN" --version) at $BIN"

WORK="$(mktemp -d)"
REAL_HOME="$HOME"
export HOME="$WORK/home"
REPO="$WORK/e2e-repo"
KEY="e2e-real-key-$RANDOM$RANDOM"
ANSWER="pineapple-$RANDOM"
SEEN="$WORK/gateway-seen.log"
UP_LOG="$WORK/up.log"
JAR="$WORK/cookies"
GATEWAY_PORT=$((20000 + RANDOM % 20000))
HOST_PORT=$((GATEWAY_PORT + 1))
UP_PID="" GATEWAY_PID="" LISTENER_PID="" BOX=""
mkdir -p "$HOME/.config/sandcastle" "$REPO"
: >"$SEEN"

cleanup() {
  [ -n "$UP_PID" ] && kill -INT "$UP_PID" 2>/dev/null && wait "$UP_PID" 2>/dev/null
  (cd "$REPO" && "$BIN" reset --yes >/dev/null 2>&1)
  [ -n "$GATEWAY_PID" ] && kill "$GATEWAY_PID" 2>/dev/null
  [ -n "$LISTENER_PID" ] && kill "$LISTENER_PID" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT

cat >"$HOME/.config/sandcastle/config.toml" <<CONFIG
[agent]
kind = "opencode"
[runtime]
kind = "apple-container"
[llm]
base_url = "http://127.0.0.1:$GATEWAY_PORT"
api_key  = "env://SANDCASTLE_E2E_KEY"
[egress]
allow = ["registry.npmjs.org"]
CONFIG

git -C "$REPO" init --quiet -b main
echo "tracked" >"$REPO/tracked.txt"
echo "SECRET=never-in-the-box" >"$REPO/.env"
git -C "$REPO" add tracked.txt
git -C "$REPO" -c user.name=e2e -c user.email=e2e@example.invalid commit --quiet -m "first"
# The owner's remote, for the push checks.
REMOTE_REPO="$WORK/remote.git"
git init --quiet --bare "$REMOTE_REPO"
git -C "$REPO" remote add origin "$REMOTE_REPO"
git -C "$REPO" push --quiet origin main

python3 "$ROOT/e2e/fake_gateway.py" "$GATEWAY_PORT" "$ANSWER" "$SEEN" >"$WORK/gateway.log" 2>&1 &
GATEWAY_PID=$!
# A host service on all addresses: the box must not reach it once pf is loaded.
python3 -m http.server "$HOST_PORT" --bind 0.0.0.0 --directory "$WORK/home" >/dev/null 2>&1 &
LISTENER_PID=$!

step "sandcastle up"
UP_ARGS=(up --no-browser)
if [ "$FIREWALL" -eq 1 ]; then
  echo ">> macOS login password or Touch ID (sudo, to load the firewall rules for the test box)"
  sudo -p "   macOS password for %u: " -v || exit 1
else
  UP_ARGS+=(--no-firewall)
  note "running without the firewall; use --firewall to check the pf rules too"
fi
(cd "$REPO" && SANDCASTLE_E2E_KEY="$KEY" exec "$BIN" "${UP_ARGS[@]}") >"$UP_LOG" 2>&1 &
UP_PID=$!
LINK=""
for _ in $(seq 1 240); do
  LINK="$(grep -o 'http://127\.0\.0\.1:[0-9]*/[^ ]*' "$UP_LOG" | head -1)"
  [ -n "$LINK" ] && break
  kill -0 "$UP_PID" 2>/dev/null || break
  sleep 0.5
done
if [ -z "$LINK" ]; then
  fail "up printed a login link"; cat "$UP_LOG"; exit 1
fi
pass "up printed a login link"
UI="$(printf '%s' "$LINK" | grep -o 'http://127\.0\.0\.1:[0-9]*')"
UI_PORT="${UI##*:}"
BOX="$(cd "$REPO" && "$BIN" ls | awk '$1 ~ /^sc-/ {print $1}')"
box() { container exec "$BOX" "$@"; }
status() { curl -s -o /dev/null -w '%{http_code}' --max-time 10 "$@"; }

step "UI gateway"
expect_text "no cookie: refused" 401 "$(status "$UI/")"
expect_text "login link with a foreign Host: refused" 403 "$(status -H "Host: evil.example:$UI_PORT" "$LINK")"
LANDING="$(curl -s -o /dev/null -c "$JAR" -w '%{redirect_url}' --max-time 10 "$LINK")"
expect_text "login lands in a chat session" "/session/ses_" "$LANDING"
expect_ok "login link sets the session cookie" grep -q sandcastle_session "$JAR"
expect_text "login link works only once" 403 "$(status "$LINK")"
expect_text "with the cookie: UI answers" 200 "$(status -b "$JAR" "$UI/")"
expect_text "with the cookie: API answers (relay adds the agent's password)" 200 "$(status -b "$JAR" "$UI/api/session")"
expect_text "foreign Origin: refused" 403 "$(status -b "$JAR" -H 'Origin: https://evil.example' "$UI/")"
expect_text "foreign Host (DNS rebinding): refused" 403 "$(status -b "$JAR" -H "Host: evil.example:$UI_PORT" "$UI/")"
BOX_IP="$(container inspect "$BOX" | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["status"]["networks"][0]["ipv4Address"].split("/")[0])')"
expect_text "agent API without the relay: 401" 401 "$(status "http://$BOX_IP:4096/api/session")"
expect_fail "no port published on 127.0.0.1:4096" nc -z -G 2 127.0.0.1 4096

step "Box hardening"
expect_text "runs as uid 1001" 1001 "$(box id -u)"
expect_fail "root filesystem is read-only" box touch /usr/local/bin/x
expect_text "no capabilities" "0000000000000000" "$(box grep CapEff /proc/self/status)"
expect_fail "config mount is read-only" box touch /etc/sandcastle/x
ENVIRON="$(box env)"
expect_no_text "real key is not in the box environment" "$KEY" "$ENVIRON"
expect_no_text "real key is not in the agent config" "$KEY" "$(box cat /etc/sandcastle/opencode.json)"

step "Clone"
expect_ok "tracked file is in the box's clone" box test -f /workspace/repo/tracked.txt
expect_fail "untracked .env is not in the box" box test -e /workspace/repo/.env
expect_fail "source mount is read-only" box touch /source.git/x

step "Egress"
expect_ok "allowlisted host through the proxy (npm)" box npm view left-pad version
expect_fail "other host is refused" box timeout 30 node -e 'fetch("https://example.com").then(()=>process.exit(0),()=>process.exit(1))'
expect_fail "direct connection, no proxy: no route out" box timeout 8 bash -c 'exec 3<>/dev/tcp/1.1.1.1/443'
GATEWAY_IP="$(box bash -c 'echo ${NO_PROXY}')"
expect_fail "proxy refuses CONNECT to a host address" box timeout 10 bash -c \
  "exec 3<>/dev/tcp/$GATEWAY_IP/4181 && printf 'CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\n\r\n' >&3 && head -1 <&3 | grep -q ' 200'"
RELAY_LOG="$(cat "$HOME/Library/Application Support/sandcastle/boxes/$BOX/relay.log")"
expect_text "refused host is in the relay log" example.com "$RELAY_LOG"
if [ "$FIREWALL" -eq 1 ]; then
  expect_fail "pf: box cannot reach another service on the Mac" box timeout 8 bash -c "exec 3<>/dev/tcp/$GATEWAY_IP/$HOST_PORT"
  expect_ok "pf: rules are loaded for the box" sudo -n pfctl -a "sandcastle/$BOX" -sr
else
  note "pf checks skipped (no --firewall)"
fi

step "LLM relay"
MODELS="$(box bash -c 'cd /workspace/repo && opencode models' 2>&1)"
expect_text "gateway model is offered" "relay/e2e-model" "$MODELS"
expect_text "only gateway models are offered" 0 "$(printf '%s\n' "$MODELS" | grep -c -v '^relay/')"
REPLY="$(box bash -c 'cd /workspace/repo && timeout 120 opencode run -m relay/e2e-model "Say the word."' 2>&1)"
expect_text "opencode answers through the relay" "$ANSWER" "$REPLY"
expect_ok "sandcastle's instructions are part of the chat" grep -q "INSTRUCTIONS present" "$SEEN"
expect_ok "gateway saw the real key" grep -q "POST /v1/chat/completions Bearer $KEY" "$SEEN"
expect_fail "gateway never saw the placeholder key" grep -q "sandcastle-placeholder" "$SEEN"
expect_no_text "real key is not in the relay log" "$KEY" "$(cat "$HOME/Library/Application Support/sandcastle/boxes/$BOX/relay.log")"
expect_no_text "real key is not in up's output" "$KEY" "$(cat "$UP_LOG")"
expect_fail "relay forwards only /v1/" box timeout 10 node -e \
  "fetch('http://$GATEWAY_IP:4180/other').then(r=>process.exit(r.ok?0:1),()=>process.exit(1))"

step "Fetch"
box bash -c 'cd /workspace/repo && git checkout --quiet -b agent-work && echo change >agent.txt && git add agent.txt && git commit --quiet -m "agent commit" \
  && printf "#!/bin/sh\ntouch /tmp/sandcastle-e2e-hook-ran\n" >.git/hooks/post-checkout && chmod +x .git/hooks/post-checkout \
  && git config core.fsmonitor "touch /tmp/sandcastle-e2e-fsmonitor-ran"'
HEAD_BEFORE="$(git -C "$REPO" rev-parse HEAD)"
expect_ok "sandcastle fetch succeeds" bash -c "cd '$REPO' && '$BIN' fetch"
expect_text "the agent's commit arrives as sandcastle/agent-work" "agent commit" "$(git -C "$REPO" log -1 --format=%s sandcastle/agent-work 2>&1)"
expect_text "host HEAD is unchanged" "$HEAD_BEFORE" "$(git -C "$REPO" rev-parse HEAD)"
expect_fail "host working tree is untouched" test -e "$REPO/agent.txt"
expect_fail "the box's hook did not reach the host repo" test -e "$REPO/.git/hooks/post-checkout"
expect_fail "the box's core.fsmonitor did not reach the host repo" git -C "$REPO" config --get core.fsmonitor

step "Push"
sc() { (cd "$REPO" && "$BIN" "$@"); }
remote_refs() { git -C "$REMOTE_REPO" for-each-ref --format='%(refname)'; }
box_push() { box bash -c "cd /workspace/repo && PATH=/etc/sandcastle/bin:\$PATH git push origin $1" 2>&1; }
MAIN_BEFORE="$(git -C "$REMOTE_REPO" rev-parse refs/heads/main)"
expect_ok "the agent's processes find the Git helper" box bash -c 'cat /proc/[0-9]*/environ 2>/dev/null | tr "\0" "\n" | grep -q "^PATH=/etc/sandcastle/bin:"'
expect_text "the default mode is ask" "ask" "$(sc push-mode)"
OUT="$(box_push agent-work)"
expect_text "ask: the agent is told that the owner decides" "waits for their approval" "$OUT"
expect_text "ask: git reports the push as not done" "rejected" "$OUT"
expect_no_text "ask: nothing is on the remote yet" "sandcastle/agent-work" "$(remote_refs)"
expect_text "ask: the request is listed" "agent-work" "$(sc push)"
expect_text "review shows the commit" "agent commit" "$(sc push agent-work --review)"
expect_no_text "review publishes nothing" "sandcastle/agent-work" "$(remote_refs)"
expect_ok "the owner publishes the branch" sc push agent-work
expect_text "the branch is on the remote under the prefix" "refs/heads/sandcastle/agent-work" "$(remote_refs)"
expect_no_text "no other branch was created" "refs/heads/agent-work" "$(remote_refs)"
expect_text "the remote's main is unchanged" "$MAIN_BEFORE" "$(git -C "$REMOTE_REPO" rev-parse refs/heads/main)"
expect_text "the request is gone" "has not asked" "$(sc push)"

expect_text "the agent cannot push to another branch name" "rejected" "$(box bash -c 'cd /workspace/repo && PATH=/etc/sandcastle/bin:$PATH git push origin agent-work:main' 2>&1)"
expect_text "the remote's main is still unchanged" "$MAIN_BEFORE" "$(git -C "$REMOTE_REPO" rev-parse refs/heads/main)"
sc push agent-work --deny >/dev/null 2>&1
expect_text "the agent cannot delete a branch" "failed to push" "$(box bash -c 'cd /workspace/repo && PATH=/etc/sandcastle/bin:$PATH git push origin :main' 2>&1)"
expect_text "the remote's main still exists" "$MAIN_BEFORE" "$(git -C "$REMOTE_REPO" rev-parse refs/heads/main)"
expect_text "a request from outside the helper with a bad name is refused" 403 "$(box bash -c 'exec 3<>/dev/tcp/'"$GATEWAY_IP"'/4182; printf "POST /push HTTP/1.1\r\nHost: x\r\nContent-Length: 9\r\nConnection: close\r\n\r\n--force x" >&3; head -1 <&3' 2>&1)"

sc push-mode off >/dev/null
box bash -c 'cd /workspace/repo && echo more >more.txt && git add more.txt && git commit --quiet -m "second agent commit"' 2>/dev/null
OUT="$(box_push agent-work)"
expect_text "off: the push is refused" "Publishing is off" "$OUT"
expect_text "off: nothing is queued" "has not asked" "$(sc push)"
expect_text "off: the refused branch is recorded for the owner" "agent-work" "$(cat "$HOME/Library/Application Support/sandcastle/boxes/$BOX/push-refused.json" 2>&1)"

sc push-mode always >/dev/null
OUT="$(box_push agent-work)"
expect_text "always: the push is published at once" "Published as sandcastle/agent-work" "$OUT"
expect_text "always: the new commit is on the remote" "second agent commit" "$(git -C "$REMOTE_REPO" log -1 --format=%s refs/heads/sandcastle/agent-work 2>&1)"
box bash -c 'cd /workspace/repo && mkdir -p .github/workflows && echo "on: push" >.github/workflows/x.yml && git add .github && git commit --quiet -m "change ci"' 2>/dev/null
OUT="$(box_push agent-work)"
expect_text "always: a change to CI configuration waits for the owner" "waits for their approval" "$OUT"
expect_text "always: the reason is shown to the owner" "CI configuration" "$(sc push)"
expect_text "always: the CI change is not on the remote" "second agent commit" "$(git -C "$REMOTE_REPO" log -1 --format=%s refs/heads/sandcastle/agent-work 2>&1)"
expect_text "the host working tree is still untouched" "$HEAD_BEFORE" "$(git -C "$REPO" rev-parse HEAD)"
expect_fail "no file of the agent is in the host working tree" test -e "$REPO/more.txt"

step "Stop and reset"
kill -INT "$UP_PID"; wait "$UP_PID" 2>/dev/null; UP_PID=""
expect_fail "Ctrl-C removes the box" container inspect "$BOX"
expect_fail "UI port is closed" nc -z -G 2 127.0.0.1 "$UI_PORT"
[ "$FIREWALL" -eq 1 ] && expect_text "pf: rules are gone" 0 "$(sudo -n pfctl -a "sandcastle/$BOX" -sr 2>/dev/null | wc -l | tr -d ' ')"
expect_ok "volumes survive a stop" bash -c "container volume list --quiet | grep -q '^$BOX'"
expect_ok "reset succeeds" bash -c "cd '$REPO' && '$BIN' reset --yes"
expect_fail "reset removes the volumes" bash -c "container volume list --quiet | grep -q '^$BOX'"
expect_fail "reset removes the network" bash -c "container network list --quiet | grep -q '^$BOX'"
expect_no_text "nothing was written to the real home" "$BOX" "$(ls "$REAL_HOME/Library/Application Support/sandcastle/boxes" 2>/dev/null)"

step "A folder that is not a Git repository"
PLAIN="$WORK/plain-folder"
mkdir -p "$PLAIN"
echo "stays on the host" >"$PLAIN/notes.txt"
PLAIN_LOG="$WORK/up-plain.log"
(cd "$PLAIN" && SANDCASTLE_E2E_KEY="$KEY" exec "$BIN" "${UP_ARGS[@]}") >"$PLAIN_LOG" 2>&1 &
UP_PID=$!
REPO="$PLAIN"   # cleanup resets this box
for _ in $(seq 1 240); do
  grep -q 'http://127\.0\.0\.1:[0-9]*/' "$PLAIN_LOG" && break
  kill -0 "$UP_PID" 2>/dev/null || break
  sleep 0.5
done
if grep -q 'http://127\.0\.0\.1:[0-9]*/' "$PLAIN_LOG"; then
  pass "up starts a box for a plain folder"
  BOX="$(cd "$PLAIN" && "$BIN" ls | awk '$1 ~ /^sc-plain-folder/ {print $1}')"
  expect_ok "the box has an empty workspace folder" box bash -c 'test -d /workspace/repo && [ -z "$(ls -A /workspace/repo)" ]'
  expect_fail "nothing from the host folder is mounted" box test -e /source.git
  expect_fail "fetch explains that the host folder is not a repository" bash -c "cd '$PLAIN' && '$BIN' fetch"
  box bash -c 'cd /workspace/repo && git init --quiet -b main && echo new >made.txt && git add made.txt && git commit --quiet -m "made in the box"'
  git -C "$PLAIN" init --quiet -b main
  expect_ok "after git init on the host, fetch succeeds" bash -c "cd '$PLAIN' && '$BIN' fetch"
  expect_text "the box's commit arrives" "made in the box" "$(git -C "$PLAIN" log -1 --format=%s sandcastle/main 2>&1)"
  expect_fail "host folder is otherwise untouched" test -e "$PLAIN/made.txt"
  kill -INT "$UP_PID"; wait "$UP_PID" 2>/dev/null; UP_PID=""
  expect_ok "reset succeeds" bash -c "cd '$PLAIN' && '$BIN' reset --yes"
else
  fail "up starts a box for a plain folder"; cat "$PLAIN_LOG"
fi

step "A folder that holds repositories"
FOLDER="$WORK/repos-folder"
# tests uses SHA-256 object IDs, as repos created on GitHub with that option do.
format() { [ "$1" = tests ] && echo sha256 || echo sha1; }
for name in stack tests "has space" deep/inner; do
  git init --quiet -b main --object-format="$(format "$name")" "$FOLDER/$name"
  echo "$name" >"$FOLDER/$name/tracked.txt"
  git -C "$FOLDER/$name" add tracked.txt
  git -C "$FOLDER/$name" -c user.name=e2e -c user.email=e2e@example.invalid commit --quiet -m "first in $name"
done
echo "SECRET=never-in-the-box" >"$FOLDER/stack/.env"
for name in stack tests; do
  git init --quiet --bare --object-format="$(format "$name")" "$WORK/remote-$name.git"
  git -C "$FOLDER/$name" remote add origin "$WORK/remote-$name.git"
  git -C "$FOLDER/$name" push --quiet origin main
done
FOLDER_LOG="$WORK/up-folder.log"
(cd "$FOLDER" && SANDCASTLE_E2E_KEY="$KEY" exec "$BIN" "${UP_ARGS[@]}") >"$FOLDER_LOG" 2>&1 &
UP_PID=$!
REPO="$FOLDER"   # cleanup resets this box
for _ in $(seq 1 240); do
  grep -q 'http://127\.0\.0\.1:[0-9]*/' "$FOLDER_LOG" && break
  kill -0 "$UP_PID" 2>/dev/null || break
  sleep 0.5
done
if grep -q 'http://127\.0\.0\.1:[0-9]*/' "$FOLDER_LOG"; then
  pass "up starts a box for a folder of repositories"
  BOX="$(cd "$FOLDER" && "$BIN" ls | awk '$1 ~ /^sc-repos-folder/ {print $1}')"
  in_dir() { local dir="$1"; shift; (cd "$dir" && "$BIN" "$@") 2>&1; }
  push_from() { box bash -c "cd /workspace/repo/$1 && PATH=/etc/sandcastle/bin:\$PATH git push origin $2" 2>&1; }
  expect_text "up names both repositories" "stack, tests" "$(cat "$FOLDER_LOG")"
  expect_text "a repository with an unusable folder name is left out with a note" "has space: left out" "$(cat "$FOLDER_LOG")"
  expect_ok "stack is cloned into its own folder" box test -f /workspace/repo/stack/tracked.txt
  expect_ok "tests is cloned into its own folder" box test -f /workspace/repo/tests/tracked.txt
  expect_text "the SHA-256 repository is cloned as SHA-256" sha256 "$(box git -C /workspace/repo/tests rev-parse --show-object-format 2>&1)"
  expect_fail "a repository two levels down is not in the box" box test -e /workspace/repo/deep
  expect_fail "the left-out repository is not in the box" box test -e "/workspace/repo/has space"
  expect_fail "untracked .env is not in the box" box test -e /workspace/repo/stack/.env
  expect_fail "source mounts are read-only" box touch /source-stack.git/x
  expect_text "the agent is told about both folders" '`stack`, `tests`' "$(box cat /etc/sandcastle/instructions.md)"

  box bash -c 'cd /workspace/repo/stack && git checkout --quiet -b s-work && echo s >s.txt && git add s.txt && git commit --quiet -m "stack commit"'
  box bash -c 'cd /workspace/repo/tests && git checkout --quiet -b t-work && echo t >t.txt && git add t.txt && git commit --quiet -m "tests commit"'
  OUT="$(in_dir "$FOLDER" fetch)"
  expect_text "fetch lists the stack branch by repository" "stack: sandcastle/s-work" "$OUT"
  expect_text "fetch lists the tests branch by repository" "tests: sandcastle/t-work" "$OUT"
  expect_text "stack's commit arrives in the stack repository" "stack commit" "$(git -C "$FOLDER/stack" log -1 --format=%s sandcastle/s-work 2>&1)"
  expect_text "tests' commit arrives in the tests repository" "tests commit" "$(git -C "$FOLDER/tests" log -1 --format=%s sandcastle/t-work 2>&1)"
  expect_fail "stack's branch is not in the tests repository" git -C "$FOLDER/tests" rev-parse --verify --quiet sandcastle/s-work
  expect_ok "fetch inside one of the repositories finds the folder's box" bash -c "cd '$FOLDER/stack' && '$BIN' fetch"

  OUT="$(push_from tests t-work)"
  expect_text "a push from a repository folder waits for the owner" "waits for their approval" "$OUT"
  expect_text "the request names its repository" "tests: t-work" "$(in_dir "$FOLDER" push)"
  expect_ok "the owner publishes it without naming the repository (only one asked)" in_dir "$FOLDER" push t-work
  expect_text "it lands on the tests repository's remote" "refs/heads/sandcastle/t-work" "$(git -C "$WORK/remote-tests.git" for-each-ref --format='%(refname)')"
  expect_no_text "nothing lands on the stack repository's remote" "sandcastle/" "$(git -C "$WORK/remote-stack.git" for-each-ref --format='%(refname)')"
  push_from stack s-work >/dev/null
  expect_ok "inside the stack repository, push publishes its request" in_dir "$FOLDER/stack" push s-work
  expect_text "it lands on the stack repository's remote" "refs/heads/sandcastle/s-work" "$(git -C "$WORK/remote-stack.git" for-each-ref --format='%(refname)')"
  expect_text "a push for a repository the box does not have is refused" "rejected" \
    "$(box bash -c 'cd /workspace/repo/stack && PATH=/etc/sandcastle/bin:$PATH git -c remote.origin.pushurl=sandcastle::other push origin s-work' 2>&1)"
  expect_fail "the host working trees are untouched" bash -c "test -e '$FOLDER/stack/s.txt' || test -e '$FOLDER/tests/t.txt'"
  kill -INT "$UP_PID"; wait "$UP_PID" 2>/dev/null; UP_PID=""
  expect_ok "reset succeeds" bash -c "cd '$FOLDER' && '$BIN' reset --yes"
else
  fail "up starts a box for a folder of repositories"; cat "$FOLDER_LOG"
fi

printf '\n%d failed check(s)\n' "$FAILS"
[ "$FAILS" -eq 0 ]
