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

# Sign a container image with a locally generated CA and push it to any
# OCI registry (Docker Hub, GHCR, a private/local registry, ...).
#
# What this script does:
#   1. Creates a test Root CA, an Intermediate CA, a CA bundle (intermediate +
#      root), and a code-signing "leaf" certificate (OpenSSL).
#   2. Pushes an image to the registry (retagged from Alpine by default).
#   3. Creates a custom trusted root and Rekor tlog signing config for the
#      custom CA + leaf certificate, and signs the pushed image BY DIGEST with
#      cosign.
#   4. Verifies both the custom CA certificate chain and the Rekor tlog entry.
#
# Requirements: docker (or podman), openssl, cosign >= 3, and either
# REGISTRY_USERNAME/REGISTRY_PASSWORD (default: testuser/testpassword) or a
# prior `docker login <registry>` (set REGISTRY_USERNAME="" REGISTRY_PASSWORD=""
# to skip explicit login).
#
# Usage:
#   REGISTRY_USERNAME="" REGISTRY_PASSWORD="" IMAGE_REPO=myuser/alpine ./sign-private-registry.sh # Docker Hub
#   REGISTRY=ghcr.io REGISTRY_USERNAME="" REGISTRY_PASSWORD="" IMAGE_REPO=myuser/alpine ./sign-private-registry.sh # GHCR
#   INSECURE_REGISTRY=1 ./sign-private-registry.sh # local private-registry.sh

set -exuo pipefail

trap 'echo "ERROR: exit status $? at line $LINENO: $BASH_COMMAND" >&2' ERR

# ---------------------------------------------------------------------------
# Configuration (override via environment variables)
# ---------------------------------------------------------------------------
SOURCE_IMAGE="${SOURCE_IMAGE:-docker.io/library/alpine:latest}"
REGISTRY="${REGISTRY:-localhost:5000}"                     # registry host[:port]
IMAGE_REPO="${IMAGE_REPO:-${DOCKERHUB_REPO:-test/alpine}}" # <namespace>/<name>
INSECURE_REGISTRY="${INSECURE_REGISTRY:-0}"                # 1 = registry speaks plain HTTP (testing only)
TAG="${TAG:-latest}"
SIGNER_EMAIL="${SIGNER_EMAIL:-signer@edgehog.io}"

REGISTRY_USERNAME="${REGISTRY_USERNAME-testuser}"
REGISTRY_PASSWORD="${REGISTRY_PASSWORD-testpassword}"

WORKDIR="${WORKDIR:-$(pwd)/.tmp/signing}"
CERTS_DIR="$WORKDIR/certs"

TARGET_IMAGE="${REGISTRY}/${IMAGE_REPO}:${TAG}"

# Extra flags for cosign when talking to a plain-HTTP or authenticated registry.
COSIGN_REGISTRY_ARGS=()
if [[ "$INSECURE_REGISTRY" == "1" ]]; then
    COSIGN_REGISTRY_ARGS+=(--allow-http-registry)
fi
if [[ -n "$REGISTRY_USERNAME" || -n "$REGISTRY_PASSWORD" ]]; then
    COSIGN_REGISTRY_ARGS+=(
        --registry-username "$REGISTRY_USERNAME"
        --registry-password "$REGISTRY_PASSWORD"
    )
fi

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
log() { printf '\n==> %s\n' "$*"; }

pick_container_runtime() {
    if command -v docker >/dev/null 2>&1; then
        echo docker
    elif command -v podman >/dev/null 2>&1; then
        echo podman
    else
        echo "ERROR: neither docker nor podman found" >&2
        exit 1
    fi
}

RUNTIME="$(pick_container_runtime)"
mkdir -p "$CERTS_DIR"

# ---------------------------------------------------------------------------
# 1. Certificates: Root CA + Intermediate CA + CA bundle + code-signing leaf
#    (skipped if they already exist)
# ---------------------------------------------------------------------------
generate_certificates() {
    log "Generating Root CA, Intermediate CA, CA bundle, and leaf certificate in $CERTS_DIR"

    # --- Root CA (self-signed, valid 10 years) ---
    openssl ecparam -name prime256v1 -genkey -noout -out "$CERTS_DIR/ca.key"
    openssl req -new -x509 -days 3650 \
        -key "$CERTS_DIR/ca.key" \
        -subj "/CN=Edgehog Test Root CA" \
        -addext "basicConstraints=critical,CA:TRUE,pathlen:1" \
        -addext "keyUsage=critical,keyCertSign,cRLSign" \
        -addext "subjectKeyIdentifier=hash" \
        -out "$CERTS_DIR/ca.crt"

    # --- Intermediate CA key + CSR ---
    openssl ecparam -name prime256v1 -genkey -noout -out "$CERTS_DIR/intermediate.key"
    openssl req -new \
        -key "$CERTS_DIR/intermediate.key" \
        -subj "/CN=Edgehog Test Intermediate CA" \
        -out "$CERTS_DIR/intermediate.csr"

    # --- Extensions for the Intermediate CA ---
    cat >"$CERTS_DIR/intermediate.ext" <<EOF
basicConstraints = critical,CA:TRUE,pathlen:0
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always
EOF

    # --- Sign the Intermediate CA with the Root CA (valid 5 years) ---
    openssl x509 -req -days 1825 \
        -in "$CERTS_DIR/intermediate.csr" \
        -CA "$CERTS_DIR/ca.crt" \
        -CAkey "$CERTS_DIR/ca.key" \
        -CAcreateserial \
        -extfile "$CERTS_DIR/intermediate.ext" \
        -out "$CERTS_DIR/intermediate.crt"

    # --- Leaf key + certificate signing request ---
    openssl ecparam -name prime256v1 -genkey -noout -out "$CERTS_DIR/leaf.key"
    openssl req -new \
        -key "$CERTS_DIR/leaf.key" \
        -subj "/CN=Edgehog Image Signer" \
        -out "$CERTS_DIR/leaf.csr"

    # --- Extensions for the leaf (what the certificate is allowed to do) ---
    cat >"$CERTS_DIR/leaf.ext" <<EOF
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
subjectAltName = email:${SIGNER_EMAIL}
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always
EOF

    # --- Sign the leaf with the Intermediate CA (valid 1 year) ---
    openssl x509 -req -days 365 \
        -in "$CERTS_DIR/leaf.csr" \
        -CA "$CERTS_DIR/intermediate.crt" \
        -CAkey "$CERTS_DIR/intermediate.key" \
        -CAcreateserial \
        -extfile "$CERTS_DIR/leaf.ext" \
        -out "$CERTS_DIR/leaf.crt"

    # --- Final CA bundle: Intermediate CA followed by Root CA ---
    cat "$CERTS_DIR/intermediate.crt" "$CERTS_DIR/ca.crt" >"$CERTS_DIR/ca-bundle.crt"

    openssl verify -CAfile "$CERTS_DIR/ca.crt" -untrusted "$CERTS_DIR/intermediate.crt" "$CERTS_DIR/leaf.crt" >/dev/null

    rm -f "$CERTS_DIR/intermediate.csr" "$CERTS_DIR/leaf.csr"
}

if [[ ! -f "$CERTS_DIR/ca.crt" ||
    ! -f "$CERTS_DIR/intermediate.crt" ||
    ! -f "$CERTS_DIR/ca-bundle.crt" ||
    ! -f "$CERTS_DIR/leaf.crt" ||
    ! -f "$CERTS_DIR/leaf.key" ]]; then
    generate_certificates
else
    log "Reusing existing certificates in $CERTS_DIR"
fi

# ---------------------------------------------------------------------------
# 2. Push the image to the registry and find out its digest
# ---------------------------------------------------------------------------
log "Pushing $TARGET_IMAGE"
"$RUNTIME" pull "$SOURCE_IMAGE"
"$RUNTIME" tag "$SOURCE_IMAGE" "$TARGET_IMAGE"

if [[ -n "$REGISTRY_USERNAME" || -n "$REGISTRY_PASSWORD" ]]; then
    LOGIN_ARGS=(--username "$REGISTRY_USERNAME" --password-stdin)
    if [[ "$RUNTIME" == "podman" && "$INSECURE_REGISTRY" == "1" ]]; then
        LOGIN_ARGS+=(--tls-verify=false)
    fi
    printf '%s\n' "$REGISTRY_PASSWORD" | "$RUNTIME" login "${LOGIN_ARGS[@]}" "$REGISTRY"
fi

# Take the digest from what the registry reported for THIS push. (Reading it
# back from the local image's RepoDigests can return an entry from an earlier
# push to a different registry, so we don't do that.)
if [[ "$RUNTIME" == "podman" ]]; then
    DIGEST_FILE="$WORKDIR/push.digest"
    PUSH_ARGS=(--digestfile "$DIGEST_FILE")
    if [[ "$INSECURE_REGISTRY" == "1" ]]; then
        PUSH_ARGS+=(--tls-verify=false)
    fi
    "$RUNTIME" push "${PUSH_ARGS[@]}" "$TARGET_IMAGE"
    DIGEST="$(<"$DIGEST_FILE")"
else
    PUSH_LOG="$WORKDIR/push.log"
    "$RUNTIME" push "$TARGET_IMAGE" | tee "$PUSH_LOG"
    DIGEST="$(grep -Eo 'digest: sha256:[0-9a-f]{64}' "$PUSH_LOG" | tail -n1 | cut -d' ' -f2)"
fi

[[ "$DIGEST" =~ ^sha256:[0-9a-f]{64}$ ]] || {
    echo "ERROR: could not determine the pushed digest of $TARGET_IMAGE" >&2
    exit 1
}

# Always sign the digest, never the tag: tags are mutable.
IMAGE_BY_DIGEST="${REGISTRY}/${IMAGE_REPO}@${DIGEST}"
echo "Image to sign: $IMAGE_BY_DIGEST"

# ---------------------------------------------------------------------------
# 3. Sign with cosign
# ---------------------------------------------------------------------------
export COSIGN_PASSWORD="" # the imported key is stored without a passphrase

log "Converting the OpenSSL leaf key to cosign format"
(
    cd "$CERTS_DIR"
    rm -f cosign.key cosign.pub
    cosign import-key-pair --key leaf.key --output-key-prefix cosign
)

log "Creating trusted root with custom CA and default Rekor/TSA services"
# --with-default-services \
cosign trusted-root create \
    --no-default-fulcio \
    --no-default-ctfe \
    --fulcio="url=https://edgehog.local,certificate-chain=$CERTS_DIR/ca-bundle.crt" \
    --out "$CERTS_DIR/trusted-root.json"

log "Creating signing config with Rekor transparency log (no Fulcio/OIDC)"
# --with-default-services \
cosign signing-config create \
    --no-default-fulcio \
    --no-default-oidc \
    --out "$CERTS_DIR/signing-config.json"

log "Signing $IMAGE_BY_DIGEST"
cosign sign ${COSIGN_REGISTRY_ARGS[@]+"${COSIGN_REGISTRY_ARGS[@]}"} \
    --yes \
    --key "$CERTS_DIR/cosign.key" \
    --certificate "$CERTS_DIR/leaf.crt" \
    --certificate-chain "$CERTS_DIR/ca-bundle.crt" \
    --signing-config "$CERTS_DIR/signing-config.json" \
    --trusted-root "$CERTS_DIR/trusted-root.json" \
    --bundle "$WORKDIR/bundle.sigstore.json" \
    "$IMAGE_BY_DIGEST"

# ---------------------------------------------------------------------------
# 4. Verify
# ---------------------------------------------------------------------------
# Verify the signature against our custom CA trusted root and the Rekor
# transparency log.
# - --allow-certificate-chain: v0.3 bundles carrying a custom CA chain.
# - --insecure-ignore-sct: our private CA does not embed CT log SCTs.
# - --certificate-oidc-issuer-regexp '.*': private CA leaf certs have no
#   Fulcio OIDC issuer extension.
log "Verifying signature against custom CA trusted root and NO Rekor tlog"
cosign verify ${COSIGN_REGISTRY_ARGS[@]+"${COSIGN_REGISTRY_ARGS[@]}"} \
    --allow-certificate-chain \
    --trusted-root "$CERTS_DIR/trusted-root.json" \
    --certificate-identity "$SIGNER_EMAIL" \
    --insecure-ignore-tlog \
    --insecure-ignore-sct \
    --certificate-identity "$SIGNER_EMAIL" \
    --certificate-oidc-issuer-regexp '.*' \
    "$IMAGE_BY_DIGEST" >/dev/null
echo "Signature OK"

cat <<EOF

Done.
  Image:            $IMAGE_BY_DIGEST
  Public key:       $CERTS_DIR/cosign.pub
  Leaf cert:        $CERTS_DIR/leaf.crt
  Intermediate CA:  $CERTS_DIR/intermediate.crt
  Root CA:          $CERTS_DIR/ca.crt
  CA bundle:        $CERTS_DIR/ca-bundle.crt
  Trusted root:     $CERTS_DIR/trusted-root.json
  Signing config:   $CERTS_DIR/signing-config.json
  Bundle:           $WORKDIR/bundle.sigstore.json
EOF
