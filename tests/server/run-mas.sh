#!/bin/bash
# Like run.sh, but the server signs people in with the browser, through the
# Matrix Authentication Service that matrix.org uses.
#
#   MAS=/path/to/unpacked/mas tests/server/run-mas.sh cargo test -- --ignored
#
# Needs Synapse, PostgreSQL's server programs, and a release of
# https://github.com/element-hq/matrix-authentication-service in $MAS.
# Makes the user "olive" with the password "password".
set -eu

mas=${MAS:-/opt/mas}
python=${PYTHON:-python3}
pg=$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | tail -n 1)
dir=$(mktemp -d)
chmod 755 "$dir"
synapse_port=18018
mas_port=18019
pg_port=18020

# PostgreSQL refuses to run as root.
as_pg() { if [ "$(id -u)" = 0 ]; then setpriv --reuid=postgres --regid=postgres --clear-groups "$@"; else "$@"; fi; }

pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    as_pg "$pg/pg_ctl" -D "$dir/pg/data" -m immediate stop >/dev/null 2>&1 || true
    rm -rf "$dir"
}
trap cleanup EXIT INT TERM
wait_port() {
    for _ in $(seq 300); do
        (echo >"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return
        sleep 0.1
    done
    echo "nothing on port $1:" >&2
    tail -n 30 "$dir"/*.log >&2
    exit 1
}

mkdir "$dir/pg"
if [ "$(id -u)" = 0 ]; then chown postgres "$dir/pg"; fi
(
    cd /
    as_pg "$pg/initdb" -D "$dir/pg/data" -U mas -A trust
    as_pg "$pg/pg_ctl" -D "$dir/pg/data" -w -l "$dir/pg/log" \
        -o "-p $pg_port -c listen_addresses=127.0.0.1 -c unix_socket_directories=$dir/pg -c fsync=off" start
) >"$dir/pg.log" 2>&1
"$pg/createdb" -h 127.0.0.1 -p "$pg_port" -U mas mas

cat >"$dir/homeserver.yaml" <<YAML
server_name: localhost
public_baseurl: http://127.0.0.1:$synapse_port/
report_stats: false
signing_key_path: $dir/signing.key
macaroon_secret_key: test
media_store_path: $dir/media
log_config: $dir/log.yaml
trusted_key_servers: []
matrix_authentication_service:
  enabled: true
  endpoint: http://127.0.0.1:$mas_port/
  secret: "0123456789abcdef"
listeners:
  - port: $synapse_port
    type: http
    bind_addresses: [127.0.0.1]
    resources: [{names: [client]}]
database: {name: sqlite3, args: {database: "$dir/synapse.db"}}
YAML
cat >"$dir/log.yaml" <<YAML
version: 1
handlers: {file: {class: logging.FileHandler, filename: "$dir/synapse-log.log"}}
root: {level: WARNING, handlers: [file]}
YAML
"$python" -m synapse.app.homeserver -c "$dir/homeserver.yaml" --generate-keys >"$dir/synapse.log" 2>&1
"$python" -m synapse.app.homeserver -c "$dir/homeserver.yaml" >>"$dir/synapse.log" 2>&1 &
pids+=($!)

(cd "$mas" && ./mas-cli config generate 2>/dev/null) >"$dir/generated.yaml"
"$python" - "$dir" "$mas" "$mas_port" "$synapse_port" "$pg_port" <<'PY'
import sys, yaml
d, mas, port, synapse, pg = sys.argv[1:]
c = yaml.safe_load(open(f"{d}/generated.yaml"))
c["http"]["public_base"] = c["http"]["issuer"] = f"http://127.0.0.1:{port}/"
c["http"]["listeners"] = [{
    "name": "web",
    "resources": [{"name": n} for n in ("discovery", "human", "oauth", "compat", "graphql")]
    + [{"name": "assets", "path": f"{mas}/share/assets"}],
    "binds": [{"address": f"127.0.0.1:{port}"}],
}]
c["database"] = {"uri": f"postgresql://mas@127.0.0.1:{pg}/mas"}
c["matrix"] = {"kind": "synapse", "homeserver": "localhost", "secret": "0123456789abcdef",
               "endpoint": f"http://127.0.0.1:{synapse}/"}
c["templates"] = {"path": f"{mas}/share/templates", "assets_manifest": f"{mas}/share/manifest.json",
                  "translations_path": f"{mas}/share/translations"}
c.setdefault("policy", {})["wasm_module"] = f"{mas}/share/policy.wasm"
# Short enough for a test to see the tokens being renewed.
c["experimental"] = {"access_token_ttl": 60}
yaml.safe_dump(c, open(f"{d}/mas.yaml", "w"))
PY
"$mas/mas-cli" -c "$dir/mas.yaml" server >"$dir/mas.log" 2>&1 &
pids+=($!)
wait_port "$synapse_port"
wait_port "$mas_port"
"$mas/mas-cli" -c "$dir/mas.yaml" manage register-user --yes \
    --password password --ignore-password-complexity olive >"$dir/register.log" 2>&1 ||
    { tail -n 30 "$dir"/register.log "$dir"/mas.log >&2; exit 1; }

export SPOON_TEST_MAS="http://127.0.0.1:$synapse_port"
status=0
"$@" || status=$?
[ -z "${SPOON_SHOW_SERVER_LOG:-}" ] || tail -n 60 "$dir/mas.log" "$dir/synapse-log.log" >&2
exit "$status"
