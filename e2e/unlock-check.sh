#!/bin/bash
# Checks for v0.4.2 on the Mac: the firewall service and the Keychain cache.
#
#   e2e/unlock-check.sh            # checks; uses your real config and vault
#   e2e/unlock-check.sh --forget   # also removes the stored keys at the end
#
# Before: install the app, turn on the firewall service in its settings and
# allow it in System Settings, then unlock the app once (that stores the keys).
# Lock the app again before running this: a box started here needs no app.
# With several vendors set VENDOR=<name>. SANDCASTLE_BIN picks another CLI.
#
# macOS may ask once whether the CLI may read a key the app stored: click
# Always Allow. Any password prompt from sandcastle itself is a failure.
set -uo pipefail

BIN="${SANDCASTLE_BIN:-/Applications/sandcastle.app/Contents/MacOS/sandcastle}"
SOCKET=/var/run/sandcastle/firewall.sock
LABEL=io.github.cburkhal.sandcastle.firewall
FORGET=no
[ "${1:-}" = "--forget" ] && FORGET=yes

passed=0
failed=0
pass() { echo "PASS  $*"; passed=$((passed + 1)); }
fail() { echo "FAIL  $*"; failed=$((failed + 1)); }
info() { echo "      $*"; }

[ -x "$BIN" ] || { echo "No sandcastle CLI at $BIN (set SANDCASTLE_BIN)"; exit 1; }
version="$("$BIN" --version 2>/dev/null)"
case "$version" in
  *0.4.2*) pass "CLI is $version" ;;
  *) fail "CLI is \"$version\", expected 0.4.2" ;;
esac

# --- 1. The firewall service ------------------------------------------------
if [ -S "$SOCKET" ]; then
  pass "service socket $SOCKET exists"
else
  fail "no service socket: is the service on (app settings) and allowed in System Settings?"
fi
if launchctl print "system/$LABEL" >/dev/null 2>&1; then
  pass "launchd runs $LABEL"
else
  info "launchctl print system/$LABEL failed (may need admin rights to show); not counted"
fi
ls -ld /var/run/sandcastle "$SOCKET" 2>/dev/null | sed 's/^/      /'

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
if [ -S "$SOCKET" ]; then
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
fi

# --- 2. The Keychain cache --------------------------------------------------
count_keys() {
  # Attributes only: this never makes macOS ask for access.
  security dump-keychain 2>/dev/null | grep -c '"svce"<blob>="sandcastle key cache"'
}
keys="$(count_keys)"
if [ "$keys" -gt 0 ]; then
  pass "$keys key(s) in the Keychain (service \"sandcastle key cache\")"
else
  fail "no keys in the Keychain: unlock the app once first (with your master password)"
fi

# --- 3. A box from the CLI without any prompt -------------------------------
repo="$(mktemp -d /tmp/sandcastle-unlock-check.XXXXXX)"
git -C "$repo" init -q
git -C "$repo" -c user.name=check -c user.email=check@example.invalid commit -q --allow-empty -m "check"
out="$repo.out"
args=(up --no-browser "$repo")
[ -n "${VENDOR:-}" ] && args+=(--vendor "$VENDOR")
echo "      starting a box for $repo (this takes a little while)..."
"$BIN" "${args[@]}" </dev/null >"$out" 2>&1 &
up_pid=$!
result=timeout
for _ in $(seq 1 180); do
  if grep -q ">> macOS login password\|>> Bitwarden MASTER password" "$out"; then result=prompt; break; fi
  if grep -q "Press Ctrl-C to stop the box" "$out"; then result=up; break; fi
  kill -0 "$up_pid" 2>/dev/null || { result=exited; break; }
  sleep 1
done
case "$result" in
  up) pass "box started from the CLI without a sudo or master password prompt" ;;
  prompt) fail "sandcastle asked for a password:"; grep ">>" "$out" | sed 's/^/      /' ;;
  exited) fail "up stopped:"; tail -15 "$out" | sed 's/^/      /' ;;
  timeout) fail "box not up after 3 minutes:"; tail -15 "$out" | sed 's/^/      /' ;;
esac
"$BIN" down "$repo" >/dev/null 2>&1
for _ in $(seq 1 30); do kill -0 "$up_pid" 2>/dev/null || break; sleep 1; done
kill "$up_pid" 2>/dev/null
wait "$up_pid" 2>/dev/null
"$BIN" reset --yes "$repo" >/dev/null 2>&1
rm -rf "$repo" "$out"

if "$BIN" doctor 2>&1 | grep -q "firewall service is on"; then
  pass "doctor reports the firewall service as on"
else
  fail "doctor does not report the firewall service as on"
fi

# --- 4. Forget the keys (optional) ------------------------------------------
if [ "$FORGET" = yes ]; then
  "$BIN" forget-keys | sed 's/^/      /'
  keys="$(count_keys)"
  [ "$keys" -eq 0 ] && pass "forget-keys removed every stored key" || fail "$keys key(s) still stored"
  info "The next unlock (app) or up (CLI) asks for the master password once and stores the keys again."
fi

echo
echo "$passed passed, $failed failed."
cat <<'EOF'

Still to check by hand in the app:
  - Settings > Unlocking says "Firewall service: on".
  - Lock, then Unlock: no Touch ID, no password dialog, no master password field.
  - Start a box and chat in the browser.
  - Settings > Forget stored keys: the next Unlock shows the master password field again.
  - e2e/run.sh --firewall: the end-to-end check, now through the service.
EOF
[ "$failed" -eq 0 ]
