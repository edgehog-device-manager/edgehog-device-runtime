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

# RAUC Mock D-Bus Service (`ota-service`)

Mock implementation of the
[RAUC D-Bus API](https://rauc.readthedocs.io/en/latest/using.html#using-the-d-bus-api)
(`de.pengutronix.rauc.Installer`) for simulating OTA updates with `edgehog-device-runtime`.

## Setup

### Session Bus (Recommended for Local Development)

Run the mock service on the user session bus:

```bash
cargo run -p ota-service -- --session
```

Configure `edgehog-device-runtime` to use the session bus and external reboot handling:

```toml
[ota]
reboot = "external"

[ota.rauc]
dbus_socket = "session"
```

When Edgehog reaches the `Rebooting` state, restart `edgehog-device-runtime` to complete the
post-reboot verification (`BootSlot` has automatically switched from `A` to `B`) and mark the new
primary slot (`rootfs.1`) as `good`.

## CLI Options

- `-s, --session`: Connect to the D-Bus session bus instead of the system bus.
- `--compatible <STRING>`: System `Compatible` property (default: `rauc-demo-x86`).
- `--bundle-compatible <STRING>`: Compatible string returned by `Info`/`InspectBundle` (defaults to
  `--compatible`).
- `--bundle-version <STRING>`: Version returned by `Info`/`InspectBundle` and applied to
  `SystemVersion` on success (default: `2.0.0`).
- `--system-version <STRING>`: Initial `SystemVersion` property (default: `1.0.0`).
- `--variant <STRING>`: System `Variant` property (default: `""`).
- `--boot-slot <A|B>`: Initial booted slot bootname (default: `A`).
- `--step-delay-ms <MS>`: Delay in milliseconds between progress updates (default: `200`).
- `--fail-info`: Fail `Info` and `InspectBundle` calls.
- `--fail-install`: Emit `Completed(1)` and populate `LastError` without switching slots.
- `--fail-mark`: Fail `Mark` calls.
