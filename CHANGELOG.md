<!--
This file is part of Edgehog.

Copyright 2025, 2026 SECO Mind Srl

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

# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/v0.13.3...v0.14.0) - 2026-12-18
### `edgehog-device-runtime` - [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/v0.13.3...v0.14.0) - 2026-12-18

#### Added

- _(sdk)_ update to the astarte-device-sdk v0.16.0
- _(config)_ dynamically configure the device runtime
- _(container)_ add secrets and secret refs
- _(containers)_ add prune command and housekeeping job
- _(file_transfer)_ update a previously transfered file
- _(containers)_ add network options
- _(edgehogctl)_ add an astarte send-data command
- _(containers)_ add volume reclaim policy
- _(container)_ add events to each container resource

#### Changed

- _(config)_ move the edgehog config to it's own crate
- _(containers)_ use separate queries for the deployment resource

#### Fixed

- _(ci)_ change permissions

#### Other

- _(v0.13.3)_ forward port the release


## [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-service-v0.13.3...edgehog-device-runtime-service-v0.14.0) - 2026-12-18
### `edgehog-device-runtime-service` - [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-service-v0.13.3...edgehog-device-runtime-service-v0.14.0) - 2026-12-18

#### Added

- _(config)_ dynamically configure the device runtime

#### Changed

- _(config)_ move the edgehog config to it's own crate

#### Other

- _(v0.13.3)_ forward port the release


## [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-proto-v0.13.3...edgehog-device-runtime-proto-v0.14.0) - 2026-12-18
### `edgehog-device-runtime-proto` - [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-proto-v0.13.3...edgehog-device-runtime-proto-v0.14.0) - 2026-12-18

#### Added

- _(config)_ dynamically configure the device runtime


## [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-forwarder-v0.13.3...edgehog-device-runtime-forwarder-v0.14.0) - 2026-12-18
### `edgehog-device-runtime-forwarder` - [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-forwarder-v0.13.3...edgehog-device-runtime-forwarder-v0.14.0) - 2026-12-18

#### Added

- _(sdk)_ update to the astarte-device-sdk v0.16.0
- _(config)_ dynamically configure the device runtime

#### Other

- _(v0.13.2)_ forward port the release



## [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-containers-v0.13.3...edgehog-device-runtime-containers-v0.14.0) - 2026-12-18
### `edgehog-device-runtime-containers` - [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-containers-v0.13.3...edgehog-device-runtime-containers-v0.14.0) - 2026-12-18

#### Added

- _(sdk)_ update to the astarte-device-sdk v0.16.0
- _(config)_ dynamically configure the device runtime
- _(container)_ add secrets and secret refs
- _(containers)_ add prune command and housekeeping job
- _(file_transfer)_ update a previously transfered file
- _(containers)_ improve the rollback logic
- _(containers)_ add network options
- _(containers)_ add volume reclaim policy
- _(containers)_ add fields to available images
- _(container)_ add more information to the AvailableContainer property
- _(container)_ add events to each container resource
- _(containers)_ add image pull policy
- _(containers)_ add unset method to all resources

#### Changed

- _(containers)_ change the missing resources behaviour
- _(containers)_ use separate queries for the deployment resource

#### Other

- _(v0.13.3)_ forward port the release


## [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-store-v0.13.3...edgehog-device-runtime-store-v0.14.0) - 2026-12-18
### `edgehog-device-runtime-store` - [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-store-v0.13.3...edgehog-device-runtime-store-v0.14.0) - 2026-12-18

#### Added

- _(config)_ dynamically configure the device runtime
- _(container)_ add secrets and secret refs
- _(containers)_ add prune command and housekeeping job
- _(containers)_ add network options
- _(containers)_ add volume reclaim policy
- _(container)_ add more information to the AvailableContainer property
- _(containers)_ add image pull policy

#### Changed

- _(containers)_ change the missing resources behaviour

#### Other

- _(v0.13.2)_ forward port the release


## [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-config-v0.13.3...edgehog-device-runtime-config-v0.14.0) - 2026-12-18
### `edgehog-device-runtime-config` - [0.14.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-config-v0.13.3...edgehog-device-runtime-config-v0.14.0) - 2026-12-18

#### Added

- _(config)_ dynamically configure the device runtime
- _(containers)_ add prune command and housekeeping job


## [0.13.3](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-store-v0.13.2...edgehog-device-runtime-store-v0.13.3) - 2026-11-30

### `edgehog-device-runtime-store` - [0.13.3](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-store-v0.13.2...edgehog-device-runtime-store-v0.13.3) - 2026-11-30

#### Other

- _(v0.12.5)_ forward port the release

## [0.12.5](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/v0.12.4...v0.12.5) - 2026-11-30

### Fixed

- _(containers)_ bump bollard to latest version

## [0.13.2](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-containers-v0.13.1...edgehog-device-runtime-containers-v0.13.2) - 2026-11-03

### `edgehog-device-runtime-containers` - [0.13.2](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-containers-v0.13.1...edgehog-device-runtime-containers-v0.13.2) - 2026-11-03

#### Fixed

- _(containers)_ add latest if a image tag or digest is missing

#### Other

- _(v0.12.4)_ forward port the release

## [0.12.4] - 2026-11-03

### Other

- (v0.11.4): forward port the release

## [0.11.4] - 2026-11-03

### Other

- (v0.10.8): forward port the release

## [0.10.8] - 2026-11-03

### Other

- (v0.9.3): forward port the release

## [0.9.3] - 2026-11-03

### Fixed

- (containers): add latest if a image tag or digest is missing

## [0.13.1](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-store-v0.13.0...edgehog-device-runtime-store-v0.13.1) - 2026-10-30

### `edgehog-device-runtime-store` - [0.13.1](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-store-v0.13.0...edgehog-device-runtime-store-v0.13.1) - 2026-10-30

#### Other

- _(v0.12.3)_ forward port the release

## [0.12.3](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/v0.12.2...v0.12.3) - 2026-10-30

### Other

- _(v0.11.3)_ forward port the release

## [0.11.3] - 2026-10-29

### Other

- (v0.10.7): forward port the release

## [0.10.7] - 2026-10-29

### Fixed

- (containers): unset resources without the Create trait

## [0.13.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-store-v0.12.2...edgehog-device-runtime-store-v0.13.0) - 2026-10-09

### `edgehog-device-runtime-store` - [0.13.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-store-v0.12.2...edgehog-device-runtime-store-v0.13.0) - 2026-10-09

#### Added

- _(containers)_ add file transfer binds
- _(container)_ add additional fields

#### Changed

- _(proto)_ move the service proto to the repo

## [0.12.2](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/v0.12.1...v0.12.2) - 2026-08-25

### Added

- _(astarte)_ update to v0.15 and make fields optional

## [0.12.1](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/v0.12.0...v0.12.1) - 2026-07-30

## [0.12.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/v0.11.1...v0.12.0) - 2026-07-23

### Changed

- _(fileTransfer)_ add the file transfer interface

## [0.11.2] - 2026-06-12

### Changed

- (securityEvents) don't forward sdk events

## [0.11.1] - 2026-05-27

## [0.11.0] - 2026-05-26

## [0.10.6] - 2026-05-13

### Added

- (telemetry) read base image from ENV

## [0.10.5] - 2026-04-07

### Fixed

- (containers): change port bindings primary key

## [0.10.4] - 2026-02-11

### Changed

- Update the container library

## [0.10.3] - 2025-12-19

### Fixed

- Save the state file in the deployment step to fix the streaming feature
  [#663](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/663)

## [0.9.2] - 2025-12-18

### Added

- Add HTTP user-agent for the HTTP ota requests with the runtime version [#660]
- Add an HTTP header with the ota request id [#660]

### Changed

- Configure the TLS to use the system verifier and make [#660]

### Fixed

- Pairing token was passed as credential secret
  [#659](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/659)

[#660]: https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/660

## [0.10.2] - 2025-12-02

### Fixed

- Improve query to prevent conflicts when deleting shared resources (volume, networks, ...)
  [#654](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/654)

## [0.10.1] - 2025-11-28

### Added

- Configuration option `[ota.rauc]` with field `dbus_socket` to select either the session or system
  bus [#651](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/651)

## [0.10.0] - 2025-11-05

### Changed

- Update the astarte-device-sdk to version v0.10
  [#540](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/540)
- Update the MSRV to rust 1.78 and do a major version bump
  [#515](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/515)
- Forward port release v0.9.1 with OTA reboot fix
  [#598](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/598)
- Implement the new Containers features and interfaces, including container statistics.
- Create a local service gRPC to communicate with the edgehog-device-runtime.

## [0.9.1] - 2025-09-12

### Changed

- Forward port release v0.8.4
  [#596](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/596)

## [0.8.4] - 2025-09-11

### Changed

- Forward port release v0.7.3
  [#593](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/593)

## [0.7.3] - 2025-09-10

### Fixed

- Wait for reboot to happen before continuing the OTA procedure.
  [#591](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/591)

## [0.9.0] - 2025-03-11

### Added

- Add support for the `edgehog-device-runtime-containers` [#504]

### Changed

- Update OS requirements to specify ttyd minimum version
- Update the astarte-device-sdk to v0.9.6 [#504]
- Add support for the
  [`CellularConnectionProperties`](https://github.com/edgehog-device-manager/edgehog-astarte-interfaces/blob/ed3b0a413a3d5586267d88d10f85c310584cb80b/io.edgehog.devicemanager.CellularConnectionProperties.json)
  via the D-Bus service `CellularModems`
  [#402](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/402)

[#504]: https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/504

[0.8.3] - 2025-02-28

### Changed

- Bump the `astarte-device-sdk-rust` version to `v0.8.5`.

## [0.8.2] - 2025-02-27

### Changed

- Bump the `astarte-device-sdk-rust` version to `v0.8.4`.
  [#493](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/493)

## [0.8.1] - 2024-06-10

### Changed

- Substitute alpha version with 0.1.0 of edgehog-device-forwarder-proto dependency

## [0.7.2] - 2024-05-28

### Fixed

- Update sdk dependency to fix a purge property bug
  [#341](https://github.com/astarte-platform/astarte-device-sdk-rust/issues/341)

## [0.8.0] - 2024-03-25

### Added

- Add support for `io.edgehog.devicemanager.ForwarderSessionRequest` interface
- Add support for `io.edgehog.devicemanager.ForwarderSessionState` interface
- Add remote terminal support

### Changed

- Update the MSRV to rust 1.72.0

## [0.7.1] - 2023-07-03

### Added

- Add Astarte Message Hub library support.

## [0.7.0] - 2023-06-05

### Added

- Add support for `io.edgehog.devicemanager.OTAEvent` interface.
- Add support for update/cancel operation in `io.edgehog.devicemanager.OTARequest` interface.

### Removed

- Remove support for `io.edgehog.devicemanager.OTAResponse` interface.

## [0.6.0] - 2023-02-10

### Changed

- Update Astarte Device SDK to 0.5.1 release.

## [0.5.0] - 2022-10-10

### Added

- Initial Edgehog Device Runtime release.
