#!/usr/bin/env bash

# This file is part of Edgehog.
#
# Copyright 2025, 2026 SECO Mind Srl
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

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Check if the crate can be compiled with only the files that will be packaged when publishing

target_dir=$(cargo metadata --no-deps --format-version 1 | jq '.target_directory' --raw-output)

workingDir="$target_dir/check-publish"

rm -rf "$workingDir" || true
mkdir -p "$workingDir"

# List files in a package
listPackage() {
    cargo package --allow-dirty -l -p "$1" | xargs -I '{}' echo "$1/{}"
}

pkgsFiles=$(
    cat <(cargo package --allow-dirty -l -p "edgehog-device-runtime") \
        <(listPackage "cellular-modems-service") \
        <(listPackage "e2e-test") \
        <(listPackage "e2e-test-forwarder") \
        <(listPackage "e2e-test-forwarder") \
        <(listPackage "edgehog-device-forwarder-proto") \
        <(listPackage "edgehog-device-runtime-config") \
        <(listPackage "edgehog-device-runtime-containers") \
        <(listPackage "edgehog-device-runtime-forwarder") \
        <(listPackage "edgehog-device-runtime-proto") \
        <(listPackage "edgehog-device-runtime-service") \
        <(listPackage "edgehog-device-runtime-store") \
        <(listPackage "edgehogctl") \
        <(listPackage "hardware-id-service") \
        <(listPackage "led-manager-service") \
        <(listPackage "ota-service") \
        <(listPackage "proto-codegen") |
        sort -i |
        uniq
)
localFiles=$(
    git ls-files --recurse-submodules --cached --no-deleted | sort -i | uniq
)

# List files unique to localFiles and not present in pkgsFiles
toCopy=$(comm -12 <(echo "$localFiles") <(echo "$pkgsFiles"))

if [[ -z $toCopy ]]; then
    echo Nothing to check
    exit
fi

cp -v Cargo.toml Cargo.lock "$workingDir"

echo "$toCopy" | while read -r file; do
    parent=$(dirname "$file")
    mkdir -p "$workingDir/${parent}"

    cp -v "$file" "$workingDir/$file"
done

cargo publish --dry-run --manifest-path "$workingDir/Cargo.toml" --workspace --all-features --locked

# So it doesn't get cached in CI
rm -rf "$workingDir"
