#!/bin/bash
# Item 11 (2026-12-06): one Claude login per Mac instead of one per box.
# `claude setup-token` makes a long-lived subscription token; sandcastle would
# keep it in Bitwarden and hand it to Claude Code boxes as
# CLAUDE_CODE_OAUTH_TOKEN. Follows item 10.
#
# Questions:
#   a. Does `claude setup-token` work in a box (through the proxy, no DNS)?
#   b. Does `claude -p` answer with only the token, in a box with a fresh home
#      volume that never logged in? Is the token written to the home volume?
#   c. Does Remote Control work with only the token?
#   d. Can the Remote Control session create a file in /workspace (the check
#      that failed in item 10 because of the script)?
#   e. Does anything break with only api.anthropic.com and platform.claude.com
#      allowed (no downloads.claude.ai, no mcp-proxy.anthropic.com)?
#
# Needs tinyproxy on the host (brew install tinyproxy), a Claude Pro or Max
# login, and you at the keyboard for three interactive steps. No sudo.
#
# The token is asked for with a hidden prompt, kept in this script's memory,
# and in the box only in /tmp (memory). It is never printed and never written
# to the Mac's disk. Both volumes are deleted at the end.
source "$(dirname "$0")/lib.sh"

BOX=sc-spike-11
ANCHOR=sc-spike-11-anchor
HOME_VOL=sc-spike-11-home
WORK_VOL=sc-spike-11-work
IMAGE=sc-spike-claude:dev
PROXY_PORT=18811
PROXY_PID=""
TOKEN=""

cleanup() {
  [ -n "$PROXY_PID" ] && kill "$PROXY_PID" 2>/dev/null || true
  box_rm "$BOX"; box_rm "$ANCHOR"
  net_down
  for v in "$HOME_VOL" "$WORK_VOL"; do container volume rm "$v" >/dev/null 2>&1 || true; done
}
trap cleanup EXIT
box_rm "$BOX"; box_rm "$ANCHOR"; net_down
for v in "$HOME_VOL" "$WORK_VOL"; do container volume rm "$v" >/dev/null 2>&1 || true; done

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
# The gateway address exists only while a box runs on the network (item 2).
container run -d --name "$ANCHOR" --network "$NET" --no-dns --read-only --cap-drop ALL -u 1001 \
  "$IMAGE" sleep infinity >/dev/null 2>&1 || { fail "anchor box start"; finish; exit; }
command -v tinyproxy >/dev/null || { fail "tinyproxy is not installed (brew install tinyproxy)"; finish; exit; }
# Question e: only the two hosts item 10 showed as needed.
start_proxy "$GW" "$PROXY_PORT" "$SUBNET" '^api\.anthropic\.com$' '^platform\.claude\.com$' ||
  { fail "tinyproxy did not start on $GW:$PROXY_PORT (log: $STATE_DIR/tinyproxy.log)"; finish; exit; }
pass "proxy on $PROXY, allowing api.anthropic.com and platform.claude.com only"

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
# The token goes into the box through stdin into /tmp (memory), never on a
# command line, so it is not in the process list or the container's config.
put_token() { container exec -i "$BOX" sh -c 'umask 077; cat > /tmp/claude-token' <<<"$TOKEN"; }
with_token='export CLAUDE_CODE_OAUTH_TOKEN="$(cat /tmp/claude-token)";'
# shell [with-token]: an interactive shell in the box, on the terminal.
shell() {
  if [ "${1:-}" = with-token ]; then
    container exec -i -t "$BOX" bash -c "$with_token exec bash -l" </dev/tty >/dev/tty 2>&1
  else
    container exec -i -t "$BOX" bash -l </dev/tty >/dev/tty 2>&1
  fi
}

step "a. setup-token (interactive)"
start_box || { fail "box start"; finish; exit; }
cat >/dev/tty <<'TEXT'

   A shell in the box opens now. In it:
     1. Run:  claude setup-token
     2. Open the link it shows in a browser on this Mac, approve with your
        Claude subscription, and paste the code back if it asks for one.
     3. It prints a token (starts with sk-ant-oat). Copy it.
     4. Leave the shell (exit). The script then asks for the token with a
        hidden prompt.
TEXT
shell || true
printf '\n>> Claude token from setup-token (input hidden)\n   Needed to: run Claude Code in the box without a login.\n   Token: ' >/dev/tty
read -rs TOKEN </dev/tty; printf '\n' >/dev/tty
if [ -n "$TOKEN" ]; then pass "a token was created"; else fail "a token was created"; finish; exit; fi

step "b. A fresh box with only the token"
# Start over with an empty home volume, so nothing from setup-token helps.
box_rm "$BOX"
container volume rm "$HOME_VOL" >/dev/null 2>&1 || true
SPIKE_IMAGE="$IMAGE" volume_init "$HOME_VOL"
start_box || { fail "box start"; finish; exit; }
put_token
OUT="$(container exec "$BOX" bash -c "$with_token timeout 120 claude -p 'Reply with exactly: SANDCASTLE-OK'" 2>&1 || true)"
if grep -q SANDCASTLE-OK <<<"$OUT"; then pass "claude -p answered with only the token"; else fail "claude -p answered with only the token"; note "output: $(head -c 600 <<<"$OUT")"; fi
# The token goes in on stdin here too, not on the command line.
if container exec -i "$BOX" grep -rqsF -f - /home/agent <<<"$TOKEN" >/dev/null 2>&1; then
  fail "the token is not written to the home volume"
else
  pass "the token is not written to the home volume"
fi
observe "a credentials file exists in the home volume" container exec "$BOX" test -e /home/agent/.claude/.credentials.json

step "c, d. Remote Control with only the token (interactive)"
cat >/dev/tty <<'TEXT'

   A shell in the box opens again, with the token set. In it:
     1. Run:  claude remote-control
        (if that command is unknown: run  claude  and type  /remote-control)
        If it asks you to log in, or says Remote Control needs a full login,
        note the exact message, stop (Ctrl-C) and leave the shell (exit).
     2. Otherwise, on your phone or in a browser, open the Claude app or
        claude.ai/code and find the session. Send it:
        "create the file /workspace/hello.txt with the text hi"
     3. Wait for the answer, then stop Remote Control (Ctrl-C) and leave
        the shell (exit).
TEXT
shell with-token || true
ask_yes "Remote Control started without asking for a login"
ask_yes "The session showed up in claude.ai or the Claude app and answered"
expect_ok "the file the session created is in the box" container exec "$BOX" test -f /workspace/hello.txt
printf '\n?? If Remote Control refused or asked for a login, type its message (else press Enter): ' >/dev/tty
read -r MESSAGE </dev/tty
[ -n "$MESSAGE" ] && note "Remote Control said: $MESSAGE"

step "e. Hosts"
LOG="$STATE_DIR/tinyproxy.log"
note "asked for (CONNECT, allowed or not):"
grep -oE 'CONNECT [A-Za-z0-9.-]+:[0-9]+' "$LOG" | sort | uniq -c | sort -rn | sed 's/^/      /' || true
note "refused:"
grep -iE 'refused|filtered|denied' "$LOG" | grep -oE '[A-Za-z0-9.-]+\.[a-z]{2,}' | sort | uniq -c | sort -rn | sed 's/^/      /' || echo "      none"
ask_yes "Nothing visibly broke with only the two hosts allowed"

TOKEN=""
note "The token stays valid until you revoke it in your Claude account settings, if you do not keep it."
finish
