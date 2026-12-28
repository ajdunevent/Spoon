#!/bin/bash
# Starts a throwaway Synapse on 127.0.0.1 with open registration, runs the given
# command with SPOON_TEST_SERVER set to its URL, then stops it.
#
#   tests/server/run.sh cargo test
#
# With LiveKit's server in $LIVEKIT_SERVER, there are calls too, through that,
# and SPOON_TEST_LIVEKIT is its address.
#
# Needs Synapse (pip install matrix-synapse), for the Python in $PYTHON.
set -eu

python=${PYTHON:-python3}
port=${SPOON_TEST_PORT:-18008}
dir=$(mktemp -d)
pid=
calls=
cleanup() {
    # LiveKit's would wait for everyone to hang up.
    [ -z "$calls" ] || kill -9 $calls 2>/dev/null || true
    [ -z "$pid" ] || kill "$pid" 2>/dev/null || true
    if [ -n "$pid" ]; then
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf "$dir"
}
trap cleanup EXIT INT TERM

cat >"$dir/homeserver.yaml" <<YAML
server_name: localhost
report_stats: false
signing_key_path: $dir/signing.key
macaroon_secret_key: test
registration_shared_secret: test
pid_file: $dir/synapse.pid
media_store_path: $dir/media
log_config: $dir/log.yaml
trusted_key_servers: []
enable_registration: true
enable_registration_without_verification: true
listeners:
  - port: $port
    type: http
    bind_addresses: [127.0.0.1]
    resources: [{names: [client, openid]}]
max_event_delay_duration: 24h
serve_server_wellknown: false
database: {name: sqlite3, args: {database: "$dir/synapse.db"}}
room_list_publication_rules: [{action: allow}]
rc_message: &fast {per_second: 1000, burst_count: 1000}
rc_registration: *fast
rc_login: {address: *fast, account: *fast, failed_attempts: *fast}
rc_joins: {local: *fast, remote: *fast}
rc_joins_per_room: *fast
rc_invites: {per_room: *fast, per_user: *fast, per_issuer: *fast}
rc_room_creation: *fast
YAML
# Only for calls: with an address of its own to tell, clients would use that
# instead of the one they're given.
if [ -n "${LIVEKIT_SERVER:-}" ]; then
    cat >>"$dir/homeserver.yaml" <<YAML
public_baseurl: http://127.0.0.1:$port/
extra_well_known_client_content:
  org.matrix.msc4143.rtc_foci:
    - {type: livekit, livekit_service_url: "http://127.0.0.1:$((port + 1000))"}
YAML
fi
cat >"$dir/log.yaml" <<YAML
version: 1
handlers: {file: {class: logging.FileHandler, filename: "$dir/synapse.log"}}
root: {level: WARNING, handlers: [file]}
YAML

"$python" -m synapse.app.homeserver -c "$dir/homeserver.yaml" --generate-keys >"$dir/out" 2>&1
"$python" -m synapse.app.homeserver -c "$dir/homeserver.yaml" >>"$dir/out" 2>&1 &
pid=$!

i=0
until (echo >"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do
    i=$((i + 1))
    if [ "$i" -gt 300 ] || ! kill -0 "$pid" 2>/dev/null; then
        echo "Synapse did not start:" >&2
        tail -n 40 "$dir/out" "$dir/synapse.log" >&2 || true
        exit 1
    fi
    sleep 0.1
done

export SPOON_TEST_SERVER="http://127.0.0.1:$port"
if [ -n "${LIVEKIT_SERVER:-}" ]; then
    export SPOON_TEST_LIVEKIT="ws://127.0.0.1:$((port + 1001))"
    "$python" "$(dirname "$0")/calls.py" "$((port + 1000))" "$SPOON_TEST_LIVEKIT" &
    calls=$!
    "$LIVEKIT_SERVER" --dev --bind 127.0.0.1 --node-ip 127.0.0.1 --port "$((port + 1001))" \
        --rtc.tcp_port "$((port + 1002))" --udp-port "$((port + 1003))" >"$dir/livekit.log" 2>&1 &
    calls="$calls $!"
fi
status=0
"$@" || status=$?
if [ "$status" -ne 0 ] && [ -n "${SPOON_SHOW_SERVER_LOG:-}" ]; then
    tail -n 200 "$dir/synapse.log" >&2
fi
exit "$status"
