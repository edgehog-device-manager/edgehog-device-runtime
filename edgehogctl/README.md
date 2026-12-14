<!--
This file is part of Edgehog.

Copyright 2026 SECO Mind Srl

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.

SPDX-License-Identifier: Apache-2.0
-->

# edgehogctl

Local tool to interact with the Edgehog Device Runtime.

## Configuration

All commands accept the global `-c, --config <PATH>` option pointing to an Edgehog Device Runtime
TOML configuration file. If omitted, `edgehogctl` looks for `edgehog-config.toml` in the current
working directory and then `/etc/edgehog/config.toml` (matching `edgehog-device-runtime`).

Commands that talk to the Astarte AppEngine API (`astarte send-data`, `ota`, and
`file-transfer download` / `upload`) read `astarte_device_sdk.pairing_url`,
`astarte_device_sdk.realm`, and `astarte_device_sdk.device_id` from the loaded configuration and
accept optional CLI overrides layered on top:

- `--astarte-url <URL>`: overrides the base Astarte API URL (defaults to `pairing_url` without `/pairing`).
- `--realm <REALM>`: overrides `astarte_device_sdk.realm`.
- `--device-id <DEVICE_ID>`: overrides `astarte_device_sdk.device_id`.
- `--token <TOKEN>`: optional Astarte JWT token. If omitted, `edgehogctl` generates one via
  `astartectl utils gen-jwt all-realm-apis`.

## File Transfer

To use the file transfer feature you'll need an Astarte instance, an HTTP server to download the
file and an S3 bucket for the upload.

You can follow
[Astarte in 5 minutes](https://docs.astarte-platform.org/astarte/latest/010-astarte_in_5_minutes.html)
to setup a local astarte cluster. It's necessary to create an `astartectl` context for the realm
created on the local cluster.

To setup an S3 compatible server you must use [RustFS](https://hub.docker.com/r/rustfs/rustfs) on as
a container running on local host.

> At the moment we don't let configure other provider

```bash
edgehogctl file-transfer download --config <path/to/edgehog-config.toml> <URL> <PATH>
edgehogctl file-transfer upload --config <path/to/edgehog-config.toml> <URL>
edgehogctl file-transfer storage --config <path/to/edgehog-config.toml>
edgehogctl file-transfer format-stream <FILE>
```

`file-transfer storage` inspects `file_transfer.storage_dir` from the configuration, or falls back
to `<store_directory>/file-store`. `file-transfer format-stream` does not require any configuration
fields.

## Jobs

To list jobs stored in `<store_directory>/state.db`:

```bash
edgehogctl jobs list --config <path/to/edgehog-config.toml>
```

## Astarte

To send data events from a JSON file to a device via Astarte AppEngine API:

```bash
edgehogctl astarte send-data --config <path/to/edgehog-config.toml> <path/to/data.json>
```

- `--curl`: prints the requests as a bash script of `curl` commands (using `$TOKEN`) instead of
  sending them.

## OTA

To send an `io.edgehog.devicemanager.OTARequest` v1.0 request to a device via Astarte AppEngine API:

```bash
# Using the Edgehog device runtime configuration file
edgehogctl ota update --config <path/to/edgehog-config.toml> <URL>
edgehogctl ota cancel --config <path/to/edgehog-config.toml> <REQUEST_ID>

# With overrides or without a config file
edgehogctl ota update --astarte-url <URL> --realm <REALM> --device-id <DEVICE_ID> <URL>
edgehogctl ota cancel --astarte-url <URL> --realm <REALM> --device-id <DEVICE_ID> <REQUEST_ID>
```

- `--request-id <UUID>` (`ota update` only): optional request UUID; if omitted, a random UUIDv4 is
  generated and logged so it can be reused with `ota cancel`.
