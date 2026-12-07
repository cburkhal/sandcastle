#!/bin/bash
# Checks for v0.4.2 on the Mac: the firewall service and the Keychain cache.
#
#   e2e/unlock-check.sh            # checks; uses your real config and vault
#   e2e/unlock-check.sh --forget   # also removes the stored keys at the end
#
# Starts one box per vendor in your config, each from the CLI, and fails on
# any password prompt. Lock the app before running this.
# SANDCASTLE_BIN picks another CLI.
#
# macOS may ask once whether the CLI may read a key the app stored: click
# Always Allow. Any password prompt from sandcastle itself is a failure.
set -uo pipefail

BIN="${SANDCASTLE_BIN:-/Applications/sandcastle.app/Contents/MacOS/sandcastle}"
APP="${BIN%/Contents/MacOS/*}"
CONFIG="$HOME/.config/sandcastle/config.toml"
SOCKET=/var/run/sandcastle/firewall.sock
LABEL=io.github.cburkhal.sandcastle.firewall
PLIST="$APP/Contents/Library/LaunchDaemons/$LABEL.plist"
LOG=/var/log/sandcastle-firewall.log
CACHE_SERVICE="sandcastle key cache"
FORGET=no
[ "${1:-}" = "--forget" ] && FORGET=yes

passed=0
failed=0
pass() { echo "PASS  $*"; passed=$((passed + 1)); }
fail() { echo "FAIL  $*"; failed=$((failed + 1)); }
info() { echo "      $*"; }
finish() {
  echo
  echo "$passed passed, $failed failed."
  [ "$failed" -eq 0 ]
  exit
}

[ -x "$BIN" ] || { echo "No sandcastle CLI at $BIN (set SANDCASTLE_BIN)"; exit 1; }
[ -f "$CONFIG" ] || { echo "No config at $CONFIG: open the app once first"; exit 1; }
version="$("$BIN" --version 2>/dev/null)"
case "$version" in
  *0.4.2*) pass "CLI is $version" ;;
  *) fail "CLI is \"$version\", expected 0.4.2" ;;
esac

# --- 1. The firewall service ------------------------------------------------
service=on
if [ -f "$PLIST" ]; then
  pass "the app bundle has the service plist"
else
  fail "no service plist at $PLIST: this app build has no firewall service"
  service=off
fi
launchd="$(launchctl print "system/$LABEL" 2>/dev/null)"
if [ -S "$SOCKET" ]; then
  pass "service socket $SOCKET exists"
else
  fail "no service socket"
  service=off
fi

if [ "$service" = off ]; then
  echo
  echo "Why the service is not running:"
  if [ -n "$launchd" ]; then
    info "launchd knows the service. Its state:"
    echo "$launchd" | grep -E "^[[:space:]]*(state|last exit code|runs|program|pid) =" | sed 's/^[[:space:]]*/        /'
    info "It is registered and allowed but does not answer: it fails at start."
  else
    info "launchd does not know the service: it was never turned on, or is waiting"
    info "for your approval in System Settings."
  fi
  if [ -r "$LOG" ]; then
    info "Last lines of $LOG:"
    tail -15 "$LOG" | sed 's/^/        /'
  else
    info "No service log at $LOG (the service never ran)."
  fi
  ls -ld /var/run/sandcastle 2>/dev/null | sed 's/^/      /'
  cat <<EOF

What to do:
  1. Open the app, Settings > Unlocking. It shows the service as off, waiting, or on.
     - off:     click Turn on. System Settings opens.
     - waiting: System Settings > General > Login Items & Extensions, under
                "Allow in the Background", turn on sandcastle.
     - on:      the service is allowed but failing. Send me the output above and of
                  sudo launchctl print system/$LABEL
  2. Run this script again.

Stopped here: without the service, every box below would ask for sudo.
EOF
  finish
fi

if [ -n "$launchd" ]; then
  pass "launchd runs $LABEL"
fi

# The service must refuse anything but a box's own addresses. perl is part of
# macOS; this opens one connection per request and reads the answers.
probe() {
  perl -MIO::Socket::UNIX -e '
    my $s = IO::Socket::UNIX->new(Peer => $ARGV[0]) or die "connect: $!\n";
    my $greeting = <$s>; my $status = <$s>;
    print $s "$ARGV[1]\n";
    my $answer = <$s>;
    chomp($greeting, $status, $answer);
    print "$greeting|$status|$answer\n";
  ' "$SOCKET" "$1" 2>&1
}
for request in "pass in all" \
               "load test en0 192.168.250.0/24 192.168.250.1 4181 -" \
               "load test bridge999 8.8.8.0/24 8.8.8.1 4181 -" \
               "load test bridge999 192.168.250.0/24 192.168.250.1 4181 -"; do
  answer="$(probe "$request")"
  case "$answer" in
    "sandcastle-firewall 1|ready|failed") pass "service refuses: $request" ;;
    *) fail "service answered \"$answer\" to: $request" ;;
  esac
done

# --- 2. The Keychain cache --------------------------------------------------
# Every vault reference in the config, as "vendor reference". A session reads
# all vendors at once, so one missing reference means a master password prompt
# for every box.
vendors=()
while read -r vendor; do vendors+=("$vendor"); done < <(
  sed -n 's/^[[:space:]]*\[vendors\.\([A-Za-z0-9_-]*\)\][[:space:]]*$/\1/p' "$CONFIG")
missing=0
while read -r vendor reference; do
  [ -n "$reference" ] || continue
  # Attributes only (no -w): this never makes macOS ask for access.
  if security find-generic-password -s "$CACHE_SERVICE" -a "$reference" >/dev/null 2>&1; then
    pass "vendor $vendor: key cached in the Keychain"
  else
    fail "vendor $vendor: key not cached; unlock the app once with your master password"
    missing=$((missing + 1))
  fi
done < <(awk '
  /^[[:space:]]*\[/ { vendor = ""; if (match($0, /^[[:space:]]*\[vendors\.[A-Za-z0-9_-]+\]/)) { v = $0; sub(/^[[:space:]]*\[vendors\./, "", v); sub(/\].*/, "", v); vendor = v } }
  vendor != "" && /^[[:space:]]*(api_key|base_url)[[:space:]]*=/ {
    if (match($0, /"bitwarden:\/\/[^"]*"/)) print vendor, substr($0, RSTART + 1, RLENGTH - 2)
  }' "$CONFIG")

# --- 3. One box per vendor from the CLI, without any prompt -----------------
start_box() {
  local label="$1"; shift
  local repo out up_pid result
  repo="$(mktemp -d /tmp/sandcastle-unlock-check.XXXXXX)"
  git -C "$repo" init -q
  git -C "$repo" -c user.name=check -c user.email=check@example.invalid commit -q --allow-empty -m "check"
  out="$repo.out"
  info "starting a box for $label (this takes a little while)..."
  "$BIN" up --no-browser "$repo" "$@" </dev/null >"$out" 2>&1 &
  up_pid=$!
  result=timeout
  for _ in $(seq 1 180); do
    if grep -q ">> macOS login password\|>> Bitwarden MASTER password" "$out"; then result=prompt; break; fi
    if grep -q "Press Ctrl-C to stop the box" "$out"; then result=up; break; fi
    kill -0 "$up_pid" 2>/dev/null || { result=exited; break; }
    sleep 1
  done
  case "$result" in
    up) pass "$label: box started without a sudo or master password prompt" ;;
    prompt) fail "$label: sandcastle asked for a password:"; grep ">>" "$out" | sed 's/^/      /' ;;
    exited) fail "$label: up stopped:"; tail -15 "$out" | sed 's/^/      /' ;;
    timeout) fail "$label: box not up after 3 minutes:"; tail -15 "$out" | sed 's/^/      /' ;;
  esac
  "$BIN" down "$repo" >/dev/null 2>&1
  for _ in $(seq 1 30); do kill -0 "$up_pid" 2>/dev/null || break; sleep 1; done
  kill "$up_pid" 2>/dev/null
  wait "$up_pid" 2>/dev/null
  "$BIN" reset --yes "$repo" >/dev/null 2>&1
  rm -rf "$repo" "$out"
}

if [ "$missing" -gt 0 ]; then
  info "Skipping the boxes: with a key not cached, each would ask for the master password."
else
  for vendor in ${vendors[@]+"${vendors[@]}"}; do
    start_box "vendor $vendor" --vendor "$vendor"
  done
  # A config from before vendors has one [llm] gateway and no names.
  [ "${#vendors[@]}" -eq 0 ] && grep -q '^[[:space:]]*\[llm\]' "$CONFIG" && start_box "the [llm] gateway"
fi

if "$BIN" doctor 2>&1 | grep -q "firewall service is on"; then
  pass "doctor reports the firewall service as on"
else
  fail "doctor does not report the firewall service as on"
fi

# --- 4. Forget the keys (optional) ------------------------------------------
if [ "$FORGET" = yes ]; then
  "$BIN" forget-keys | sed 's/^/      /'
  if security find-generic-password -s "$CACHE_SERVICE" >/dev/null 2>&1; then
    fail "keys still stored after forget-keys"
  else
    pass "forget-keys removed every stored key"
  fi
  info "The next unlock (app) or up (CLI) asks for the master password once and stores the keys again."
fi

cat <<'EOF'

Still to check by hand in the app:
  - Lock, then Unlock: no Touch ID, no password dialog, no master password field.
  - Start a box and chat in the browser.
  - Settings > Forget stored keys: the next Unlock shows the master password field again.
  - e2e/run.sh --firewall: the end-to-end check, now through the service.
EOF
finish
