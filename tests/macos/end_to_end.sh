#!/bin/bash
# Sets up, upgrades and removes dd-ferryman for real, with the system keychain,
# /etc/resolver, launchd and port 443. For throwaway Macs only.
#
# Usage: end_to_end.sh <path to dd-ferryman>
set -euo pipefail

if [ "${GITHUB_ACTIONS:-}" != true ]; then
    echo "This changes what macOS trusts and removes ~/.dd-ferryman. It only runs on GitHub Actions." >&2
    exit 1
fi

NEW=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
OLD_URL=https://github.com/yizyace/dd_ferryman/releases/download/v0.1.1/dd-ferryman-0.1.1-universal-apple-darwin.tar.gz
OLD_SHA256=e7aa9543cd8a39834f4037651a12e02db61ca4c15465aa45266aa7d9f7b17c6b

DATA=$HOME/.dd-ferryman
RESOLVER=/etc/resolver/test
AGENT=$HOME/Library/LaunchAgents/com.dd-ferryman.plist
OLD_SERVICE=/Library/LaunchDaemons/com.dd-ferryman.plist
WORK=$(mktemp -d)

# As with Homebrew, the path stays the same while the version behind it changes.
FERRYMAN=$WORK/bin/dd-ferryman
use_version() { ln -sfn "$1" "$FERRYMAN"; }

step() { printf '\n=== %s\n' "$*"; }

fail() {
    echo "FAILED: $*" >&2
    ps -axo user,pid,etime,command | grep '[d]d-ferryman' >&2 || true
    tail -30 "$DATA/ferryman.log" >&2 || true
    exit 1
}

# expect <exit code> <text in the output> <command...>
expect() {
    local code=$1 text=$2 actual=0
    shift 2
    echo "\$ ${*//$WORK\/bin\//}"
    "$@" 2>&1 | tee "$WORK/output" || actual=$?
    [ "$actual" = "$code" ] || fail "exit code $actual instead of $code"
    grep -qF -- "$text" "$WORK/output" || fail "the output does not say: $text"
}

daemon_pid() { pgrep -x dd-ferryman || true; }

runs_as() {
    local users
    users=$(ps -axco user=,command= | awk '$2 == "dd-ferryman" { print $1 }' | sort -u)
    [ "$users" = "$1" ] || fail "dd-ferryman runs as '$users' instead of '$1'"
}

is_running_as_me() {
    expect 0 "dd-ferryman is running (v" "$FERRYMAN" status
    runs_as "$USER"
}

# Like a browser tab on a .test page: hangs up when the daemon does. macOS then
# remembers the connection, and keeps the port for whoever ran that daemon.
stay_connected() {
    exec 3<>/dev/tcp/127.0.0.1/443
    cat <&3 >/dev/null &
    exec 3>&-
}

lookup_seconds() {
    curl -s -o /dev/null --max-time 20 -w '%{time_namelookup}' "https://fresh-$RANDOM$RANDOM.test/"
}

serves_the_app() {
    local body
    # Without -k, so this also proves that macOS trusts the certificate.
    body=$(curl -sS --max-time 20 https://e2e.test/) || fail "https://e2e.test does not work"
    [ "$body" = "hello from the app" ] || fail "https://e2e.test says: $body"
}

passes_websockets_through() {
    local reply
    # Node checks what the app answers, as a browser would.
    reply=$(NODE_EXTRA_CA_CERTS=$DATA/ca/ca.crt node -e '
        const socket = new WebSocket("wss://e2e.test/");
        socket.onopen = () => socket.send("hello through a WebSocket");
        socket.onmessage = ({ data }) => process.stdout.write(data, () => process.exit());
        socket.onerror = () => process.exit(1);
        setTimeout(() => process.exit(1), 20000);
    ') || fail "wss://e2e.test does not work"
    [ "$reply" = "hello through a WebSocket" ] || fail "wss://e2e.test says: $reply"
}

# macOS takes a moment to notice a new file in /etc/resolver.
wait_for_resolver() {
    for _ in $(seq 20); do lookup_seconds >/dev/null && break; sleep 0.5; done
}

looks_names_up_quickly() {
    local seconds
    wait_for_resolver
    for _ in 1 2 3; do
        seconds=$(lookup_seconds) || fail "a .test name does not resolve"
        echo "looked up a new name in ${seconds}s"
        awk -v s="$seconds" 'BEGIN { exit !(s < 1) }' || fail "that is too slow"
    done
}

everything_is_gone() {
    local left
    for left in "$DATA" "$RESOLVER" "$AGENT" "$OLD_SERVICE"; do
        [ ! -e "$left" ] || fail "$left is still there"
    done
    [ -z "$(daemon_pid)" ] || fail "dd-ferryman is still running"
    ! launchctl print "gui/$UID/com.dd-ferryman" >/dev/null 2>&1 || fail "the service is still loaded"
}

macos_trusts() { security verify-cert -l -L -p basic -c "$1" >/dev/null 2>&1; }

uninstall() {
    keep_certificate
    macos_trusts "$WORK/ca.crt" || fail "macOS does not trust it to begin with"
    expect 0 "dd-ferryman is uninstalled" sudo env "PATH=$WORK/meanwhile:$PATH" "$FERRYMAN" uninstall
    ! grep "still trusts" "$WORK/output" || fail "uninstall is wrong about that"
    ! macos_trusts "$WORK/ca.crt" || fail "macOS still trusts the certificate authority"
    macos_trusts "$WORK/other.crt" || fail "the certificate of another tool is not trusted any more"
    everything_is_gone
}

# Runs the commands that uninstall recommends, just as it prints them.
follow_the_advice_about_trust() {
    local list remove hash
    { read -r list && read -r remove; } < <(grep '^  ' "$WORK/output")
    for hash in $(bash -c "$list" | awk '{ print $3 }'); do
        bash -c "${remove/<hash>/$hash}"
    done
}

keep_certificate() { cp "$DATA/ca/ca.crt" "$WORK/ca.crt"; }
same_certificate() { cmp "$DATA/ca/ca.crt" "$WORK/ca.crt" || fail "the certificate authority changed"; }

nothing_belongs_to_root() {
    [ -z "$(find "$DATA" -user root)" ] || fail "root still owns something in $DATA"
}

upgraded_cleanly() {
    is_running_as_me
    same_certificate
    [ ! -e "$OLD_SERVICE" ] || fail "the old service is still there"
    nothing_belongs_to_root
    looks_names_up_quickly
    serves_the_app
    passes_websockets_through
}

step "Prepare"
mkdir -p "$WORK/bin" "$WORK/old" "$WORK/site" "$WORK/meanwhile" "$WORK/refuses"
# Before macOS stops trusting the last certificate, it opens a window and wants
# a password. Nobody is here to type it, so there is one more, as with mkcert.
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=another tool" \
    -keyout "$WORK/other.key" -out "$WORK/other.crt" 2>/dev/null
sudo security add-trusted-cert -d -k /Library/Keychains/System.keychain "$WORK/other.crt"
# Where that window does open, it can take a while until somebody notices. This
# does what an agent might do in the meantime.
cat >"$WORK/meanwhile/security" <<EOF
#!/bin/bash
[ "\$1" != remove-trusted-cert ] || sudo -u "$USER" "$FERRYMAN" start
exec /usr/bin/security "\$@"
EOF
printf '#!/bin/bash\nexit 1\n' >"$WORK/refuses/security"
chmod +x "$WORK/meanwhile/security" "$WORK/refuses/security"
curl -sSfL "$OLD_URL" -o "$WORK/old.tar.gz"
echo "$OLD_SHA256  $WORK/old.tar.gz" | shasum -a 256 -c -
tar xzf "$WORK/old.tar.gz" -C "$WORK/old"
OLD=$WORK/old/dd-ferryman
echo "hello from the app" >"$WORK/site/index.html"
# Not python3 -m http.server, which looks its own name up before it listens.
# That can take a minute here.
(cd "$WORK/site" && exec python3 -c '
from base64 import b64encode
from hashlib import sha1
from http.server import SimpleHTTPRequestHandler
from socketserver import ThreadingTCPServer

class App(SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        key = self.headers["Sec-WebSocket-Key"]
        if key is None:
            return super().do_GET()
        accept = sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode())
        self.send_response(101)
        self.send_header("Connection", "Upgrade")
        self.send_header("Upgrade", "websocket")
        self.send_header("Sec-WebSocket-Accept", b64encode(accept.digest()).decode())
        self.end_headers()
        # Sends one short message back. Browsers mask what they send, apps do not.
        size = self.rfile.read(2)[1] & 127
        mask = self.rfile.read(4)
        text = bytes(byte ^ mask[i % 4] for i, byte in enumerate(self.rfile.read(size)))
        self.wfile.write(bytes([0x81, size]) + text)
        self.close_connection = True

ThreadingTCPServer(("127.0.0.1", 3000), App).serve_forever()
') >/dev/null 2>&1 &
trap 'kill %1' EXIT
curl -sS --retry 30 --retry-connrefused --retry-delay 1 http://127.0.0.1:3000/

step "A new Mac"
use_version "$NEW"
expect 1 "sudo dd-ferryman install" "$FERRYMAN" start
[ ! -e "$DATA" ] || fail "start left something behind"
expect 1 "did not accept the certificate" sudo env "PATH=$WORK/refuses:$PATH" "$FERRYMAN" install
nothing_belongs_to_root
sudo mkdir -p "$(dirname "$RESOLVER")"
echo "nameserver 127.0.0.1" | sudo tee "$RESOLVER" >/dev/null
expect 0 "pointed to another DNS server" sudo "$FERRYMAN" install
expect 0 "starts at login" "$FERRYMAN" status
keep_certificate
expect 0 "e2e.test" "$FERRYMAN" link --port 3000 --name e2e
upgraded_cleanly

step "It comes back after a crash"
crashed=$(daemon_pid)
stay_connected
kill -9 "$crashed"
for _ in $(seq 60); do "$FERRYMAN" status >/dev/null && break; sleep 0.25; done
is_running_as_me
[ "$(daemon_pid)" != "$crashed" ] || fail "it was not restarted"

step "Stopping and starting needs no root"
expect 0 "dd-ferryman stopped" "$FERRYMAN" stop
expect 1 "dd-ferryman is not running" "$FERRYMAN" status
expect 0 "dd-ferryman is running" "$FERRYMAN" start
expect 0 "dd-ferryman is running" "$FERRYMAN" install

step "Installing it again undoes launchctl disable"
launchctl disable "gui/$UID/com.dd-ferryman"
expect 0 "dd-ferryman stopped" "$FERRYMAN" stop
expect 0 "plain background process" "$FERRYMAN" start
expect 0 "does not start at login" "$FERRYMAN" status
expect 0 "starts at login" "$FERRYMAN" install
launchctl print "gui/$UID/com.dd-ferryman" >/dev/null || fail "launchd does not run it"

step "Using sudo out of habit does not bring the root daemon back"
expect 0 "dd-ferryman is running" sudo "$FERRYMAN" start
expect 0 "dd-ferryman stopped" sudo "$FERRYMAN" stop
expect 0 "dd-ferryman is running" sudo "$FERRYMAN" start
expect 0 "other.test" sudo "$FERRYMAN" link --port 3001 --name other
upgraded_cleanly

step "Uninstall"
expect 1 "sudo dd-ferryman uninstall" "$FERRYMAN" uninstall
serves_the_app
uninstall
expect 0 "dd-ferryman is not installed" sudo "$FERRYMAN" uninstall
echo "nameserver 127.0.0.1" | sudo tee "$RESOLVER" >/dev/null
expect 0 "dd-ferryman is not installed" sudo "$FERRYMAN" uninstall
[ -e "$RESOLVER" ] || fail "the resolver file of another tool is gone"
sudo rm "$RESOLVER"

step "Uninstall after somebody has deleted ~/.dd-ferryman"
expect 0 "dd-ferryman is running" sudo "$FERRYMAN" install
keep_certificate
rm -r "$DATA"
expect 0 "macOS still trusts" sudo "$FERRYMAN" uninstall
everything_is_gone
macos_trusts "$WORK/ca.crt" || fail "uninstall is wrong about that"
follow_the_advice_about_trust
! macos_trusts "$WORK/ca.crt" || fail "the advice does not help"
expect 0 "dd-ferryman is not installed" sudo "$FERRYMAN" uninstall
! grep "still trusts" "$WORK/output" || fail "uninstall is wrong about that"

step "Upgrade from 0.1.1, started by hand"
use_version "$OLD"
sudo "$FERRYMAN" start
sleep 2
runs_as root
"$FERRYMAN" link --port 3000 --name e2e
sudo "$FERRYMAN" link --port 3001 --name with-sudo
keep_certificate
wait_for_resolver
if seconds=$(lookup_seconds); then
    echo "0.1.1 looked up a new name in ${seconds}s"
else
    echo "0.1.1 failed to look up a new name"
fi
use_version "$NEW"
expect 0 "older version that runs as root" "$FERRYMAN" status
expect 0 "will not survive a restart" "$FERRYMAN" start
runs_as root
stay_connected
expect 0 "Waiting for macOS to release port 443" sudo "$FERRYMAN" install
upgraded_cleanly
rm "$AGENT" # launchd remembers it all the same.
uninstall

step "Upgrade from 0.1.1, installed as a service"
use_version "$OLD"
sudo "$FERRYMAN" install
sleep 2
runs_as root
"$FERRYMAN" link --port 3000 --name e2e
keep_certificate
use_version "$NEW"
expect 0 "older version that runs as root" "$FERRYMAN" status
stay_connected
expect 0 "Waiting for macOS to release port 443" sudo "$FERRYMAN" install
upgraded_cleanly
uninstall

step "Upgrade from 0.1.1, installed as a service, after a reboot"
use_version "$OLD"
sudo "$FERRYMAN" install
sleep 2
"$FERRYMAN" link --port 3000 --name e2e
keep_certificate
use_version "$NEW"
# What a reboot does: the old service starts the new version, as root.
sudo launchctl kickstart -k system/com.dd-ferryman
for _ in $(seq 60); do "$FERRYMAN" status | grep -q "(v" && break; sleep 0.25; done
is_running_as_me
serves_the_app
expect 0 "no hurry" "$FERRYMAN" status
expect 1 "only root can stop it" "$FERRYMAN" stop
expect 1 "sudo dd-ferryman install" "$FERRYMAN" install
stay_connected
expect 0 "dd-ferryman is running (v" sudo "$FERRYMAN" install
upgraded_cleanly
uninstall

step "All good"
