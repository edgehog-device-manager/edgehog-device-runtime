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

set -exEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

repo_dir="$(git rev-parse --show-toplevel)"
script_dir="$repo_dir/scripts/containers"

if command -v docker >/dev/null 2>&1; then
    command="docker"
elif command -v podman >/dev/null 2>&1; then
    command="podman"
else
    echo "specify container runtime" >&2
    exit 1
fi

if [[ $# -ge 1 ]]; then
    output_json="$(realpath -m "$1")"
else
    output_json="$repo_dir/.tmp/private-registry/signed-image.json"
fi
cd "$repo_dir"

if [[ "$($command inspect -f '{{.State.Running}}' registry 2>/dev/null || true)" != "true" ]]; then
    "$script_dir/private-registry.sh"
fi

workdir=./.tmp/private-registry
certdir="$workdir/certs"
mkdir -p "$certdir" "$(dirname "$output_json")"

if [[ ! -f "$certdir/ca.crt" || ! -f "$certdir/leaf.crt" || ! -f "$certdir/leaf.key" ]]; then
    ca_cfg=$(
        cat <<'EOF'
[req]
distinguished_name = req_dn
x509_extensions = v3_ca
prompt = no

[req_dn]
CN = Edgehog Test Root CA

[v3_ca]
basicConstraints = critical,CA:TRUE,pathlen:1
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
EOF
    )
    openssl ecparam -name prime256v1 -genkey -noout -out "$certdir/ca.key"
    openssl req -new -x509 -days 3650 \
        -key "$certdir/ca.key" \
        -extensions v3_ca \
        -config <(printf "%s\n" "$ca_cfg") \
        -out "$certdir/ca.crt"

    leaf_csr_cfg=$(
        cat <<'EOF'
[req]
distinguished_name = req_dn
prompt = no

[req_dn]
CN = Edgehog Image Signer
EOF
    )
    leaf_ext=$(
        cat <<'EOF'
[v3_leaf]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
subjectAltName = email:signer@edgehog.io
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always
EOF
    )
    openssl ecparam -name prime256v1 -genkey -noout -out "$certdir/leaf.key"
    openssl req -new \
        -key "$certdir/leaf.key" \
        -config <(printf "%s\n" "$leaf_csr_cfg") \
        -out "$certdir/leaf.csr"
    openssl x509 -req -days 365 \
        -in "$certdir/leaf.csr" \
        -CA "$certdir/ca.crt" \
        -CAkey "$certdir/ca.key" \
        -CAcreateserial \
        -extensions v3_leaf \
        -extfile <(printf "%s\n" "$leaf_ext") \
        -out "$certdir/leaf.crt"
    rm -f "$certdir/leaf.csr"
fi

$command pull docker.io/library/alpine:latest
$command tag docker.io/library/alpine:latest localhost:5000/library/alpine:latest
$command login localhost:5000 --username testuser --password testpassword
$command push localhost:5000/library/alpine:latest
$command logout localhost:5000

image_ref=$($command inspect --format='{{range .RepoDigests}}{{println .}}{{end}}' localhost:5000/library/alpine:latest | grep '^localhost:5000/library/alpine@sha256:' | head -n1 || true)
if [[ -z "$image_ref" ]]; then
    image_ref="localhost:5000/library/alpine:latest"
fi

certdir_abs="$(realpath "$certdir")"

run_cosign() {
    if command -v cosign >/dev/null 2>&1; then
        COSIGN_PASSWORD="" cosign "$@"
    else
        $command run --rm \
            --network=host \
            -u "$(id -u):$(id -g)" \
            -e HOME=/tmp \
            -e COSIGN_PASSWORD="" \
            -v "$certdir_abs:/certs" \
            -w /certs \
            ghcr.io/sigstore/cosign/cosign:v2.4.1 \
            "$@"
    fi
}

rm -f "$certdir/cosign.key" "$certdir/cosign.pub" "$certdir/test.signingconfig.json"

(
    cd "$certdir_abs"
    COSIGN_PASSWORD="" run_cosign import-key-pair --key leaf.key --output-key-prefix cosign

    # sigstore-rs 0.15 verifies non-Rekor BYO-PKI signatures from legacy SimpleSigning (.sig) tags.
    extra_sign_args=(
        --new-bundle-format=false
        --tlog-upload=false
    )
    if run_cosign sign --help 2>&1 | grep -q -- '--use-signing-config'; then
        extra_sign_args+=(--use-signing-config=false)
    fi

    COSIGN_PASSWORD="" run_cosign sign --yes \
        "${extra_sign_args[@]}" \
        --allow-http-registry \
        --registry-username=testuser \
        --registry-password=testpassword \
        --key cosign.key \
        --cert leaf.crt \
        --cert-chain ca.crt \
        "$image_ref"
)

key_id=$(openssl x509 -in "$certdir/leaf.crt" -outform DER | sha256sum | cut -d' ' -f1)
cert_b64=$(openssl x509 -in "$certdir/leaf.crt" -outform DER | base64 | tr -d '\n')

jq \
    --arg key_id "$key_id" \
    --arg cert_b64 "$cert_b64" \
    '
    .events |= map(
        if .interface == "io.edgehog.devicemanager.PublicKey" then
            .path = "/image/signing/" + $key_id | .data = $cert_b64
        elif .interface == "io.edgehog.devicemanager.apps.ImagePolicy" and (.path | endswith("/keyId")) then
            .data = $key_id
        else
            .
        end
    )
    ' \
    "$repo_dir/assets/containers/signed-image.json" >"$output_json"

set +x
printf '\nTruststore CA certificate: %s\n' "$certdir_abs/ca.crt"
printf 'Events JSON generated at:  %s\n' "$output_json"
printf 'Send with edgehogctl:\n  cargo run -p edgehogctl -- astarte send-data --config <path/to/edgehog-config.toml> %s\n' "$output_json"
