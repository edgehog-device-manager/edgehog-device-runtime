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

## [0.12.6](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-containers-v0.12.5...edgehog-device-runtime-containers-v0.12.6) - 2026-11-30

### Fixed

- _(containers)_ bump bollard to latest version


## [0.12.5](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-containers-v0.12.4...edgehog-device-runtime-containers-v0.12.5) - 2026-11-30

### Fixed

- _(containers)_ bump bollard to latest version


## [0.12.3](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-containers-v0.12.2...edgehog-device-runtime-containers-v0.12.3) - 2026-10-30

### Fixed

- _(containers)_ unset resources without the Create trait

### Other

- _(v0.11.3)_ forward port the release

## [0.11.3] - 2026-10-29

### Other

- (v0.10.7): forward port the release

## [0.10.7] - 2026-10-29

### Fixed

- (containers): unset resources without the Create trait

## [0.12.2](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-containers-v0.12.1...edgehog-device-runtime-containers-v0.12.2) - 2026-08-25

### Added

- _(astarte)_ update to v0.15 and make fields optional


## [0.12.1](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/v0.12.0...v0.12.1) - 2026-07-30

## [0.12.0](https://github.com/edgehog-device-manager/edgehog-device-runtime/compare/edgehog-device-runtime-containers-v0.11.1...edgehog-device-runtime-containers-v0.12.0) - 2026-07-23

### Added

- _(container)_ support create container with device request

### Other

- _(v0.11.1)_ forward port the release

## [0.11.2] - 2026-06-12

## [0.11.1] - 2026-05-27

## [0.11.0] - 2026-05-26

### Changed

- (containers): keep track of the deployment's container id index received from Astarte

## [0.10.6] - 2026-05-13

## [0.10.5] - 2026-04-07

### Fixed

- (containers): change port bindings primary key

## [0.10.4] - 2026-02-11

### Fixed

- Make port bindings work for different protocols
  [#668](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/668)

## [0.10.3] - 2025-12-19

## [0.9.2] - 2025-12-18

### Added

- Add the bingen feature

## [0.10.1] - 2025-11-28

## [0.10.0] - 2025-11-05

### Changed

- Implement the new Container features and statistics.

## [0.9.1] - 2025-09-12

### Changed

- Forward port release v0.8.4
  [#596](https://github.com/edgehog-device-manager/edgehog-device-runtime/pull/596)

## [0.9.0] - 2025-03-11

### Added

- Store the information into a SQLite database
- Create the container service to manage and deploy containers
- Added support for the following container interfaces:
  - `io.edgehog.devicemanager.apps.AvailableContainers`
  - `io.edgehog.devicemanager.apps.AvailableDeployments`
  - `io.edgehog.devicemanager.apps.AvailableImages`
  - `io.edgehog.devicemanager.apps.AvailableNetworks`
  - `io.edgehog.devicemanager.apps.AvailableVolumes`
  - `io.edgehog.devicemanager.apps.CreateContainerRequest`
  - `io.edgehog.devicemanager.apps.CreateDeploymentRequest`
  - `io.edgehog.devicemanager.apps.CreateImageRequest`
  - `io.edgehog.devicemanager.apps.CreateNetworkRequest`
  - `io.edgehog.devicemanager.apps.CreateVolumeRequest`
  - `io.edgehog.devicemanager.apps.DeploymentCommand`
  - `io.edgehog.devicemanager.apps.DeploymentEvent`
  - `io.edgehog.devicemanager.apps.DeploymentUpdate`
