#!/usr/bin/env bash

# This file is part of Edgehog.
#
# Copyright 2026 SECO Mind Srl
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
#
# SPDX-License-Identifier: Apache-2.0

set -eEuo pipefail

trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND" >&2' ERR

http_pid=""
tmpdir=""

cleanup() {
    if [[ -n ${http_pid:-} ]]; then
        kill "$http_pid" 2>/dev/null || true
        wait "$http_pid" 2>/dev/null || true
    fi
    if [[ -n ${tmpdir:-} ]]; then
        rm -rf "$tmpdir"
    fi
}

trap cleanup EXIT

usage() {
    cat <<EOF
Usage: $(basename "$0") <config.toml> [options]

Deploy an nginx container with a bind-mounted transferred file via edgehogctl,
transfer an updated file, and move it in place over the bound file.

Options:
  --token <TOKEN>          Astarte JWT token (default: generated via \`astartectl utils gen-jwt all-realm-apis\`)
  --http-host <HOST>       Host address used in ServerToDevice download URLs (default: 127.0.0.1)
  --http-port <PORT>       Port for the local HTTP server (default: auto-selected free port)
  --nginx-port <PORT>      Host port mapped to nginx container port 8080 (default: 9080)
  --bind-options <OPTS>    Bind mount options for CreateFileBindRequest (default: ro,z if SELinux enforcing, else ro)
  --timeout <SECONDS>      Polling timeout in seconds for each step (default: 60)
  --edgehogctl <PATH>      Path to edgehogctl binary (default: \`edgehogctl\` in PATH, or \`cargo run -p edgehogctl --\`)
  -h, --help               Show this help message
EOF
}

require_cmd() {
    local cmd="$1"
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "Error: required command '$cmd' not found in PATH" >&2
        exit 1
    fi
}

config=""
token=""
http_host="127.0.0.1"
http_port=""
nginx_port="9080"
bind_options=""
timeout="60"
edgehogctl_bin=""

while [[ $# -gt 0 ]]; do
    case "$1" in
    -h | --help)
        usage
        exit 0
        ;;
    --token)
        if [[ $# -lt 2 ]]; then
            echo "Error: --token requires a value" >&2
            exit 1
        fi
        token="$2"
        shift 2
        ;;
    --http-host)
        if [[ $# -lt 2 ]]; then
            echo "Error: --http-host requires a value" >&2
            exit 1
        fi
        http_host="$2"
        shift 2
        ;;
    --http-port)
        if [[ $# -lt 2 ]]; then
            echo "Error: --http-port requires a value" >&2
            exit 1
        fi
        http_port="$2"
        shift 2
        ;;
    --nginx-port)
        if [[ $# -lt 2 ]]; then
            echo "Error: --nginx-port requires a value" >&2
            exit 1
        fi
        nginx_port="$2"
        shift 2
        ;;
    --bind-options)
        if [[ $# -lt 2 ]]; then
            echo "Error: --bind-options requires a value" >&2
            exit 1
        fi
        bind_options="$2"
        shift 2
        ;;
    --timeout)
        if [[ $# -lt 2 ]]; then
            echo "Error: --timeout requires a value" >&2
            exit 1
        fi
        timeout="$2"
        shift 2
        ;;
    --edgehogctl)
        if [[ $# -lt 2 ]]; then
            echo "Error: --edgehogctl requires a value" >&2
            exit 1
        fi
        edgehogctl_bin="$2"
        shift 2
        ;;
    -*)
        echo "Error: unknown option '$1'" >&2
        usage >&2
        exit 1
        ;;
    *)
        if [[ -n $config ]]; then
            echo "Error: unexpected positional argument '$1'" >&2
            usage >&2
            exit 1
        fi
        config="$1"
        shift
        ;;
    esac
done

if [[ -z $config ]]; then
    echo "Error: missing required <config.toml> argument" >&2
    usage >&2
    exit 1
fi

if [[ ! -f $config ]]; then
    echo "Error: config file '$config' not found" >&2
    exit 1
fi

if ! [[ $timeout =~ ^[1-9][0-9]*$ ]]; then
    echo "Error: --timeout must be a positive integer, got '$timeout'" >&2
    exit 1
fi

if ! [[ $nginx_port =~ ^[1-9][0-9]*$ ]]; then
    echo "Error: --nginx-port must be a positive integer, got '$nginx_port'" >&2
    exit 1
fi

require_cmd python3
require_cmd curl
require_cmd id
require_cmd sha256sum
require_cmd uuidgen

edgehogctl_cmd=()
if [[ -n $edgehogctl_bin ]]; then
    if [[ $edgehogctl_bin == */* ]]; then
        if [[ ! -x $edgehogctl_bin ]]; then
            echo "Error: edgehogctl binary '$edgehogctl_bin' is not executable" >&2
            exit 1
        fi
    else
        require_cmd "$edgehogctl_bin"
    fi
    edgehogctl_cmd=("$edgehogctl_bin")
elif command -v edgehogctl >/dev/null 2>&1; then
    edgehogctl_cmd=("edgehogctl")
else
    require_cmd cargo
    edgehogctl_cmd=("cargo" "run" "-p" "edgehogctl" "--")
fi

selinux_enabled() {
    if command -v getenforce >/dev/null 2>&1 && [[ "$(getenforce 2>/dev/null || true)" == "Enforcing" ]]; then
        return 0
    fi
    if command -v podman >/dev/null 2>&1 && [[ "$(podman info --format '{{.Host.Security.SELinuxEnabled}}' 2>/dev/null || true)" == "true" ]]; then
        return 0
    fi
    if command -v docker >/dev/null 2>&1 && [[ "$(docker info --format '{{.SecurityOptions}}' 2>/dev/null || true)" == *selinux* ]]; then
        return 0
    fi
    return 1
}

if [[ -z $bind_options ]]; then
    if selinux_enabled; then
        bind_options="ro,z"
    else
        bind_options="ro"
    fi
fi

if [[ -z $token ]]; then
    require_cmd astartectl
    token=$(astartectl utils gen-jwt all-realm-apis)
fi

parsed_config=$(
    python3 - "$config" <<'PY'
import sys
import tomllib
from urllib.parse import urlparse, urlunparse

with open(sys.argv[1], "rb") as f:
    data = tomllib.load(f)

sdk = data.get("astarte_device_sdk")
if not isinstance(sdk, dict):
    sys.exit("missing [astarte_device_sdk] section in config")

realm = sdk.get("realm")
device_id = sdk.get("device_id")
pairing_url = sdk.get("pairing_url")
ignore_ssl = bool(sdk.get("ignore_ssl", False))

if not realm or not device_id or not pairing_url:
    sys.exit("missing realm, device_id, or pairing_url in [astarte_device_sdk]")

parsed = urlparse(pairing_url)
segments = [s for s in parsed.path.split("/") if s]
if segments:
    segments.pop()
new_path = "/" + "/".join(
    segments + ["appengine", "v1", realm, "devices", device_id, "interfaces"]
)
base_url = urlunparse((parsed.scheme, parsed.netloc, new_path, "", "", ""))

print(base_url)
print("true" if ignore_ssl else "false")
PY
)

appengine_interfaces_url=$(printf '%s\n' "$parsed_config" | sed -n '1p')
ignore_ssl=$(printf '%s\n' "$parsed_config" | sed -n '2p')

curl_tls_args=()
if [[ $ignore_ssl == "true" ]]; then
    curl_tls_args=("-k")
fi

tmpdir=$(mktemp -d)
mkdir -p "$tmpdir/files"

cat >"$tmpdir/files/v1.html" <<'EOF'
<!doctype html><html><body><h1>Edgehog file transfer v1</h1></body></html>
EOF

cat >"$tmpdir/files/v2.html" <<'EOF'
<!doctype html><html><body><h1>Edgehog file transfer v2 (updated)</h1></body></html>
EOF

v1_size=$(wc -c <"$tmpdir/files/v1.html" | tr -d ' ')
v1_sha256=$(sha256sum "$tmpdir/files/v1.html" | awk '{print $1}')
v2_size=$(wc -c <"$tmpdir/files/v2.html" | tr -d ' ')
v2_sha256=$(sha256sum "$tmpdir/files/v2.html" | awk '{print $1}')

if [[ -z $http_port ]]; then
    http_port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')
elif ! [[ $http_port =~ ^[1-9][0-9]*$ ]]; then
    echo "Error: --http-port must be a positive integer, got '$http_port'" >&2
    exit 1
fi

if [[ $http_host == "127.0.0.1" || $http_host == "localhost" ]]; then
    http_bind="127.0.0.1"
else
    http_bind="0.0.0.0"
fi

python3 -m http.server "$http_port" --bind "$http_bind" --directory "$tmpdir/files" >"$tmpdir/http.log" 2>&1 &
http_pid=$!

http_ready=false
for _ in $(seq 1 50); do
    if curl -fsS "http://127.0.0.1:${http_port}/v1.html" >/dev/null 2>&1; then
        http_ready=true
        break
    fi
    sleep 0.2
done

if [[ $http_ready != "true" ]]; then
    echo "Error: local HTTP server failed to start on ${http_bind}:${http_port}" >&2
    cat "$tmpdir/http.log" >&2 || true
    exit 1
fi

old_file_id=$(uuidgen)
new_file_id=$(uuidgen)
move_req_id=$(uuidgen)
image_id=$(uuidgen)
file_bind_id=$(uuidgen)
container_id=$(uuidgen)
deployment_id=$(uuidgen)
container_user="$(id -u)"

send_events() {
    local json_file="$1"
    "${edgehogctl_cmd[@]}" astarte send-data --config "$config" --token "$token" "$json_file"
}

write_transfer_json() {
    local out_json="$1"
    local file_id="$2"
    local url="$3"
    local file_size="$4"
    local sha256_hex="$5"

    python3 - "$out_json" "$file_id" "$url" "$file_size" "$sha256_hex" <<'PY'
import json
import sys

out_json, file_id, url, file_size, sha256_hex = sys.argv[1:6]

payload = {
    "events": [
        {
            "interface": "io.edgehog.devicemanager.fileTransfer.ServerToDevice",
            "path": "/request",
            "data": {
                "id": file_id,
                "url": url,
                "httpHeaderKeys": [],
                "httpHeaderValues": [],
                "encoding": "",
                "fileSizeBytes": int(file_size),
                "progress": False,
                "digest": f"sha256:{sha256_hex}",
                "ttlSeconds": 0,
                "fileMode": 420,
                "userId": -1,
                "groupId": -1,
                "destinationType": "storage",
                "destination": "index.html",
            },
        }
    ]
}

with open(out_json, "w", encoding="utf-8") as f:
    json.dump(payload, f, indent=2)
PY
}

write_deploy_json() {
    local out_json="$1"

    python3 - "$out_json" "$image_id" "$deployment_id" "$file_bind_id" "$old_file_id" "$bind_options" "$container_id" "$nginx_port" "$container_user" <<'PY'
import json
import sys

(
    out_json,
    image_id,
    deployment_id,
    file_bind_id,
    old_file_id,
    bind_options,
    container_id,
    nginx_port,
    container_user,
) = sys.argv[1:10]

payload = {
    "events": [
        {
            "interface": "io.edgehog.devicemanager.apps.CreateImageRequest",
            "path": "/image",
            "data": {
                "id": image_id,
                "deploymentId": deployment_id,
                "reference": "docker.io/nginx/nginx-unprivileged:stable-alpine",
                "registryAuth": "",
                "pullPolicy": "IfNotPresent",
            },
        },
        {
            "interface": "io.edgehog.devicemanager.apps.CreateFileBindRequest",
            "path": "/bind",
            "data": {
                "id": file_bind_id,
                "deploymentId": deployment_id,
                "targetId": old_file_id,
                "targetType": "storage",
                "mountpoint": "/usr/share/nginx/html/index.html",
                "options": bind_options,
            },
        },
        {
            "interface": "io.edgehog.devicemanager.apps.CreateContainerRequest",
            "path": "/container",
            "data": {
                "id": container_id,
                "deploymentId": deployment_id,
                "imageId": image_id,
                "networkIds": [],
                "volumeIds": [],
                "deviceMappingIds": [],
                "deviceRequestIds": [],
                "fileBindIds": [file_bind_id],
                "envFileIds": [],
                "user": container_user,
                "hostname": "",
                "restartPolicy": "",
                "env": [],
                "binds": [],
                "portBindings": [f"{nginx_port}:8080"],
                "networkMode": "bridge",
                "extraHosts": [],
                "capAdd": [],
                "capDrop": [],
                "cpuPeriod": -1,
                "cpuQuota": -1,
                "cpuRealtimePeriod": -1,
                "cpuRealtimeRuntime": -1,
                "memory": -1,
                "memoryReservation": -1,
                "memorySwap": -2,
                "memorySwappiness": -1,
                "volumeDriver": "",
                "storageOptKeys": [],
                "storageOptValues": [],
                "readOnlyRootfs": False,
                "tmpfsPaths": [],
                "tmpfsOptions": [],
                "privileged": False,
            },
        },
        {
            "interface": "io.edgehog.devicemanager.apps.CreateDeploymentRequest",
            "path": "/deployment",
            "data": {
                "id": deployment_id,
                "containers": [container_id],
            },
        },
        {
            "interface": "io.edgehog.devicemanager.apps.DeploymentCommand",
            "path": f"/{deployment_id}/command",
            "data": "Start",
        },
    ]
}

with open(out_json, "w", encoding="utf-8") as f:
    json.dump(payload, f, indent=2)
PY
}

write_move_json() {
    local out_json="$1"

    python3 - "$out_json" "$move_req_id" "$new_file_id" "$old_file_id" <<'PY'
import json
import sys

out_json, move_req_id, new_file_id, old_file_id = sys.argv[1:5]

payload = {
    "events": [
        {
            "interface": "io.edgehog.devicemanager.storage.MoveFile",
            "path": "/request",
            "data": {
                "id": move_req_id,
                "source": new_file_id,
                "destination": old_file_id,
                "force": True,
            },
        }
    ]
}

with open(out_json, "w", encoding="utf-8") as f:
    json.dump(payload, f, indent=2)
PY
}

wait_for_stored_file() {
    local file_id="$1"
    local expected_size="${2:-}"
    local url="${appengine_interfaces_url}/io.edgehog.devicemanager.storage.File"
    local deadline=$((SECONDS + timeout))
    local resp

    while ((SECONDS < deadline)); do
        if resp=$(curl -fsS "${curl_tls_args[@]+"${curl_tls_args[@]}"}" \
            -H "Authorization: Bearer $token" \
            -H "Accept: application/json" \
            "$url" 2>/dev/null); then
            if python3 -c '
import json
import sys

file_id = sys.argv[1]
expected_size = sys.argv[2]

payload = json.load(sys.stdin)
entry = payload.get("data", {}).get(file_id)
if not isinstance(entry, dict):
    sys.exit(1)

path = entry.get("pathOnDevice")
if not isinstance(path, str) or not path:
    sys.exit(1)

if expected_size and entry.get("sizeBytes") != int(expected_size):
    sys.exit(1)
' "$file_id" "$expected_size" <<<"$resp"; then
                return 0
            fi
        fi
        sleep 1
    done

    echo "Error: timed out waiting for storage.File entry '$file_id'" >&2
    return 1
}

wait_for_stored_file_absent() {
    local file_id="$1"
    local url="${appengine_interfaces_url}/io.edgehog.devicemanager.storage.File"
    local deadline=$((SECONDS + timeout))
    local resp

    while ((SECONDS < deadline)); do
        if resp=$(curl -fsS "${curl_tls_args[@]+"${curl_tls_args[@]}"}" \
            -H "Authorization: Bearer $token" \
            -H "Accept: application/json" \
            "$url" 2>/dev/null); then
            if python3 -c '
import json
import sys

file_id = sys.argv[1]
payload = json.load(sys.stdin)
entry = payload.get("data", {}).get(file_id)
if entry is not None and entry != {}:
    sys.exit(1)
' "$file_id" <<<"$resp"; then
                return 0
            fi
        fi
        sleep 1
    done

    echo "Error: timed out waiting for storage.File entry '$file_id' to be unset" >&2
    return 1
}

wait_for_nginx_body() {
    local expected_file="$1"
    local url="http://127.0.0.1:${nginx_port}/"
    local deadline=$((SECONDS + timeout))
    local resp_file="$tmpdir/nginx-resp.html"

    while ((SECONDS < deadline)); do
        if curl -fsS "$url" -o "$resp_file" 2>/dev/null; then
            if cmp -s "$resp_file" "$expected_file"; then
                return 0
            fi
        fi
        sleep 1
    done

    echo "Error: timed out waiting for nginx at $url to serve $(basename "$expected_file")" >&2
    if [[ -f $resp_file ]]; then
        echo "Last received body:" >&2
        cat "$resp_file" >&2
    fi
    return 1
}

echo "==> [1/4] Transferring initial file (v1.html) as $old_file_id"
write_transfer_json "$tmpdir/transfer-v1.json" "$old_file_id" "http://${http_host}:${http_port}/v1.html" "$v1_size" "$v1_sha256"
send_events "$tmpdir/transfer-v1.json"
wait_for_stored_file "$old_file_id" "$v1_size"
echo "    Stored v1.html ($v1_size bytes)"

echo "==> [2/4] Deploying nginx container with bind-mounted file $old_file_id"
write_deploy_json "$tmpdir/deploy-nginx.json"
send_events "$tmpdir/deploy-nginx.json"
wait_for_nginx_body "$tmpdir/files/v1.html"
echo "    nginx is serving v1.html on http://127.0.0.1:${nginx_port}/"

echo "==> [3/4] Transferring updated file (v2.html) as $new_file_id"
write_transfer_json "$tmpdir/transfer-v2.json" "$new_file_id" "http://${http_host}:${http_port}/v2.html" "$v2_size" "$v2_sha256"
send_events "$tmpdir/transfer-v2.json"
wait_for_stored_file "$new_file_id" "$v2_size"
echo "    Stored v2.html ($v2_size bytes)"

echo "==> [4/4] Moving $new_file_id -> $old_file_id in place"
write_move_json "$tmpdir/move-file.json"
send_events "$tmpdir/move-file.json"
wait_for_nginx_body "$tmpdir/files/v2.html"
wait_for_stored_file "$old_file_id" "$v2_size"
wait_for_stored_file_absent "$new_file_id"
echo "    nginx is now serving v2.html live on http://127.0.0.1:${nginx_port}/"

cat <<EOF

File transfer update completed successfully!
  Deployment ID : $deployment_id
  Container ID  : $container_id
  File Bind ID  : $file_bind_id
  Bound File ID : $old_file_id
  Source File ID: $new_file_id (moved & unset)
  Move Req ID   : $move_req_id
  Nginx URL     : http://127.0.0.1:${nginx_port}/
EOF
