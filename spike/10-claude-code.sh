#!/bin/bash
# Item 10 (2026-12-06): Claude Code with the owner's subscription in a box,
# driven from claude.ai or the Claude app through Remote Control (variant 1).
#
# Questions:
#   a. Does Claude Code run under the box's hardening (read-only root, tmpfs
#      /tmp, no capabilities, non-root, home on a volume)?
#   b. Which hosts does it need? The proxy allows Anthropic's domains and npm,
#      and logs every host asked for, allowed or refused.
#   c. Does the subscription login work through the proxy, without DNS?
#   d. Does `claude -p` answer after login, and again after the box restarts
#      with the same home volume (login kept, no new prompt)?
#   e. Does Remote Control work: does the session show up in claude.ai or the
#      Claude app, and does a message from there get an answer?
#
# Needs tinyproxy on the host (brew install tinyproxy), a Claude Pro or Max
# login, and you at the keyboard for two interactive steps. No sudo.
#
# The login token is stored in the box's home volume. The script deletes the
# volume at the end unless KEEP_VOLUME=1, and it never prints the token.
#
# Version: SPIKE_CLAUDE_CODE_VERSION=<x.y.z> picks the Claude Code version;
# default is npm's latest, recorded in the output.
source "$(dirname "$0")/lib.sh"

BOX=sc-spike-10
ANCHOR=sc-spike-10-anchor
HOME_VOL=sc-spike-10-home
WORK_VOL=sc-spike-10-work
IMAGE=sc-spike-claude:dev
PROXY_PORT=18810
PROXY_PID=""

cleanup() {
  [ -n "$PROXY_PID" ] && kill "$PROXY_PID" 2>/dev/null || true
  box_rm "$BOX"; box_rm "$ANCHOR"
  net_down
  if [ "${KEEP_VOLUME:-0}" = 1 ]; then
    note "kept volume $HOME_VOL (it holds the Claude login); remove it with: container volume rm $HOME_VOL"
  else
    container volume rm "$HOME_VOL" >/dev/null 2>&1 || true
  fi
  container volume rm "$WORK_VOL" >/dev/null 2>&1 || true
}
trap cleanup EXIT
box_rm "$BOX"; box_rm "$ANCHOR"; net_down

# ask_yes "question" : records the owner's answer as PASS or FAIL.
ask_yes() {
  local answer
  printf '\n?? %s [y/n] ' "$1" >/dev/tty
  read -r answer </dev/tty
  case "$answer" in y|Y|yes) pass "$1";; *) fail "$1";; esac
}

step "Image"
container build -t "$IMAGE" --build-arg "CLAUDE_CODE_VERSION=${SPIKE_CLAUDE_CODE_VERSION:-latest}" \
  -f "$SPIKE_DIR/Containerfile.claude" "$SPIKE_DIR" >/dev/null ||
  { fail "image build"; finish; exit; }
pass "image built"
note "Claude Code version: $(container run --rm --network none "$IMAGE" \
  node -p 'require("/usr/local/lib/node_modules/@anthropic-ai/claude-code/package.json").version' 2>&1)"

step "Network and proxy"
net_up
GW="$(net_field ipv4Gateway)"; SUBNET="$(net_field ipv4Subnet)"
PROXY="http://$GW:$PROXY_PORT"
# The gateway address exists on the host only while a box runs on the network
# (item 2). A small anchor box keeps it there for the whole run, also while
# the box itself restarts in step d.
container run -d --name "$ANCHOR" --network "$NET" --no-dns --read-only --cap-drop ALL -u 1001 \
  "$IMAGE" sleep infinity >/dev/null || { fail "anchor box start"; finish; exit; }
command -v tinyproxy >/dev/null || { fail "tinyproxy is not installed (brew install tinyproxy)"; finish; exit; }
# Allowed: Anthropic's domains and npm. Everything else is refused and logged,
# so the log answers question b.
start_proxy "$GW" "$PROXY_PORT" "$SUBNET" \
  '(^|\.)anthropic\.com$' '(^|\.)claude\.ai$' '(^|\.)claude\.com$' '^registry\.npmjs\.org$' ||
  { fail "tinyproxy did not start on $GW:$PROXY_PORT (log: $STATE_DIR/tinyproxy.log)"; finish; exit; }
pass "proxy on $PROXY"

# The box as sandcastle would run it. SPIKE_IMAGE is what volume_init uses.
SPIKE_IMAGE="$IMAGE" volume_init "$HOME_VOL" "$WORK_VOL"
start_box() {
  container run -d --name "$BOX" --network "$NET" --no-dns --read-only --tmpfs /tmp \
    --cap-drop ALL -u 1001 -c 2 -m 2G \
    -v "$HOME_VOL:/home/agent" -v "$WORK_VOL:/workspace" \
    -e HOME=/home/agent \
    -e "HTTP_PROXY=$PROXY" -e "HTTPS_PROXY=$PROXY" -e "http_proxy=$PROXY" -e "https_proxy=$PROXY" \
    -e NO_PROXY=localhost,127.0.0.1 -e no_proxy=localhost,127.0.0.1 -e NODE_USE_ENV_PROXY=1 \
    -e DISABLE_AUTOUPDATER=1 -e CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
    "$IMAGE" sleep infinity >/dev/null 2>&1
}
# shell: an interactive shell in the box, with the same environment. On the
# terminal directly: lib.sh sends the script's output through tee, and
# Claude Code's screen needs a real terminal.
shell() { container exec -i -t "$BOX" bash -l </dev/tty >/dev/tty 2>&1; }

step "a. Hardening"
start_box || { fail "box start"; finish; exit; }
expect_ok "claude --version runs with a read-only root" container exec "$BOX" claude --version
expect_fail "root filesystem is read-only" container exec "$BOX" touch /usr/local/lib/x
expect_ok "home volume is writable" container exec "$BOX" touch /home/agent/.write-test

step "c. Login (interactive)"
cat >/dev/tty <<'TEXT'

   A shell in the box opens now. In it:
     1. Run:  claude
     2. Choose to log in with your Claude subscription (Pro or Max), not an API key.
     3. Open the link it shows in a browser on this Mac, approve, and paste the
        code back if it asks for one.
     4. Once logged in, quit Claude Code (/exit), then leave the shell (exit).
   Nothing you type here is recorded by this script.
TEXT
shell || true
expect_ok "a login is stored in the home volume" container exec "$BOX" test -s /home/agent/.claude/.credentials.json
observe "login stored somewhere under ~/.claude (other file name)" \
  container exec "$BOX" bash -c 'ls -A /home/agent/.claude | grep -q .'

step "d. Prompt through the proxy"
OUT="$(container exec "$BOX" timeout 120 claude -p "Reply with exactly: SANDCASTLE-OK" 2>&1 || true)"
if grep -q SANDCASTLE-OK <<<"$OUT"; then pass "claude -p answered"; else fail "claude -p answered"; note "output: $(head -c 600 <<<"$OUT")"; fi
grep -qiE 'EROFS|read-only file system' <<<"$OUT" && note "Claude Code tried to write outside home and /tmp: $(grep -iE 'EROFS|read-only' <<<"$OUT" | head -3)"

step "d. Restart with the same home volume"
box_rm "$BOX"; start_box
OUT="$(container exec "$BOX" timeout 120 claude -p "Reply with exactly: SANDCASTLE-OK" 2>&1 || true)"
if grep -q SANDCASTLE-OK <<<"$OUT"; then pass "login kept across a restart"; else fail "login kept across a restart"; note "output: $(head -c 600 <<<"$OUT")"; fi

step "e. Remote Control (interactive)"
cat >/dev/tty <<'TEXT'

   A shell in the box opens again. In it:
     1. Run:  claude remote-control
        (if that command is unknown: run  claude  and type  /remote-control)
     2. On your phone or in a browser, open the Claude app or claude.ai/code and
        find the session. Send it: "list the files in /workspace and create hello.txt"
     3. Check that it answers and that the file appears:  ls /workspace
        (open a second Terminal and run:  container exec sc-spike-10 ls /workspace)
     4. Stop Remote Control (Ctrl-C), then leave the shell (exit).
TEXT
shell || true
ask_yes "The session showed up in claude.ai or the Claude app"
ask_yes "A message sent from there was answered by Claude Code in the box"
expect_ok "the file the session created is in the box" container exec "$BOX" test -f /workspace/hello.txt

step "b. Hosts asked for"
LOG="$STATE_DIR/tinyproxy.log"
note "asked for (CONNECT, allowed or not):"
grep -oE 'CONNECT [A-Za-z0-9.-]+:[0-9]+' "$LOG" | sort | uniq -c | sort -rn | sed 's/^/      /' || true
note "refused:"
grep -iE 'refused|filtered|denied' "$LOG" | grep -oE '[A-Za-z0-9.-]+\.[a-z]{2,}' | sort | uniq -c | sort -rn | sed 's/^/      /' || echo "      none"
note "full proxy log: $LOG"

finish
