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

WORKDIR="${WORKDIR:-./.tmp/signing}"
CERTS_DIR="$WORKDIR/certs"
OUTPUT_JSON="${1:-$WORKDIR/signed-image.json}"
REGISTRY="${REGISTRY:-localhost:5000}"
IMAGE_REPO="${IMAGE_REPO:-test/alpine}"
REPOSITORY="${REGISTRY}/${IMAGE_REPO}"

if [[ -n "${DIGEST:-}" ]]; then
    :
elif [[ -f "$WORKDIR/push.digest" ]]; then
    DIGEST="$(tr -d '[:space:]' <"$WORKDIR/push.digest")"
else
    DIGEST="$(grep -Eo 'digest: sha256:[0-9a-f]{64}' "$WORKDIR/push.log" | tail -n1 | cut -d' ' -f2)"
fi

openssl verify -CAfile "$CERTS_DIR/ca.crt" -untrusted "$CERTS_DIR/intermediate.crt" "$CERTS_DIR/leaf.crt" >/dev/null

POLICY_ID="$(printf '%s' "$REPOSITORY" | sha256sum | cut -d' ' -f1)"
LEAF_KEY_ID="$(openssl x509 -in "$CERTS_DIR/leaf.crt" -outform DER | sha256sum | cut -d' ' -f1)"
LEAF_CERT_B64="$(openssl x509 -in "$CERTS_DIR/leaf.crt" -outform DER | base64 | tr -d '\n')"
REGISTRY_AUTH="$(printf '{"username":"%s","password":"%s"}' "${REGISTRY_USERNAME:-testuser}" "${REGISTRY_PASSWORD:-testpassword}" | base64 | tr -d '\n')"

mkdir -p "$(dirname -- "$OUTPUT_JSON")"

cat >"$OUTPUT_JSON" <<EOF
{
  "events": [
    {
      "interface": "io.edgehog.devicemanager.PublicKey",
      "path": "/image/signing/${LEAF_KEY_ID}",
      "data": "${LEAF_CERT_B64}"
    },
    {
      "interface": "io.edgehog.devicemanager.apps.ImagePolicy",
      "path": "/policy/${POLICY_ID}/repository",
      "data": "${REPOSITORY}"
    },
    {
      "interface": "io.edgehog.devicemanager.apps.ImagePolicy",
      "path": "/policy/${POLICY_ID}/type",
      "data": "SignedBy"
    },
    {
      "interface": "io.edgehog.devicemanager.apps.ImagePolicy",
      "path": "/policy/${POLICY_ID}/keyId",
      "data": "${LEAF_KEY_ID}"
    },
    {
      "interface": "io.edgehog.devicemanager.apps.CreateImageRequest",
      "path": "/image",
      "data": {
        "id": "a3e6f9b5-2d4c-4e8f-8b32-7c9d5f1a4b23",
        "deploymentId": "8c5d0f31-7a2b-49e4-a6f0-2e3a4b5c6d7e",
        "reference": "${REPOSITORY}@${DIGEST}",
        "registryAuth": "${REGISTRY_AUTH}",
        "pullPolicy": "Always"
      }
    },
    {
      "interface": "io.edgehog.devicemanager.apps.CreateContainerRequest",
      "path": "/container",
      "data": {
        "id": "5f7b2e04-9c3a-4d6f-8e2b-4a8c3d9f5b16",
        "deploymentId": "8c5d0f31-7a2b-49e4-a6f0-2e3a4b5c6d7e",
        "imageId": "a3e6f9b5-2d4c-4e8f-8b32-7c9d5f1a4b23",
        "networkIds": [],
        "volumeIds": [],
        "deviceMappingIds": [],
        "hostname": "",
        "restartPolicy": "",
        "cmd": ["sleep", "infinity"],
        "env": [],
        "binds": [],
        "portBindings": [],
        "networkMode": "bridge",
        "extraHosts": ["host.docker.internal:host-gateway"],
        "capAdd": ["CAP_CHOWN"],
        "capDrop": ["CAP_KILL"],
        "cpuPeriod": -1,
        "cpuQuota": -1,
        "cpuRealtimePeriod": -1,
        "cpuRealtimeRuntime": -1,
        "memory": -1,
        "memoryReservation": -2,
        "memorySwap": -2,
        "memorySwappiness": -1,
        "volumeDriver": "local",
        "storageOptKeys": [],
        "storageOptValues": [],
        "readOnlyRootfs": false,
        "tmpfsPaths": [],
        "tmpfsOptions": [],
        "privileged": false
      }
    },
    {
      "interface": "io.edgehog.devicemanager.apps.CreateDeploymentRequest",
      "path": "/deployment",
      "data": {
        "id": "8c5d0f31-7a2b-49e4-a6f0-2e3a4b5c6d7e",
        "containers": ["5f7b2e04-9c3a-4d6f-8e2b-4a8c3d9f5b16"]
      }
    },
    {
      "interface": "io.edgehog.devicemanager.apps.DeploymentCommand",
      "path": "/8c5d0f31-7a2b-49e4-a6f0-2e3a4b5c6d7e/command",
      "data": "Start"
    }
  ]
}
EOF

printf 'Truststore CA bundle: %s\n' "$CERTS_DIR/ca-bundle.crt"
printf 'Events JSON:          %s\n' "$OUTPUT_JSON"
printf 'Send with edgehogctl:\n  cargo run -p edgehogctl -- astarte send-data --config <path/to/edgehog-config.toml> %s\n' "$OUTPUT_JSON"
