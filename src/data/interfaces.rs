// This file is part of Edgehog.
//
// Copyright 2026 SECO Mind Srl
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// SPDX-License-Identifier: Apache-2.0

//! Edgehog interfaces to files to embed into the program.

use astarte_device_sdk::builder::DeviceBuilder;

use crate::DeviceRuntimeOptions;

const BASE_IMAGE: &str =
    include_str!("../../deps/interfaces/io.edgehog.devicemanager.BaseImage.json");
const BATTERY_STATUS: &str =
    include_str!("../../deps/interfaces/io.edgehog.devicemanager.BatteryStatus.json");
const COMMANDS: &str = include_str!("../../deps/interfaces/io.edgehog.devicemanager.Commands.json");
const HARDWARE_INFO: &str =
    include_str!("../../deps/interfaces/io.edgehog.devicemanager.HardwareInfo.json");
const OS_INFO: &str = include_str!("../../deps/interfaces/io.edgehog.devicemanager.OSInfo.json");
const RUNTIME_INFO: &str =
    include_str!("../../deps/interfaces/io.edgehog.devicemanager.RuntimeInfo.json");
const STORAGE_USAGE: &str =
    include_str!("../../deps/interfaces/io.edgehog.devicemanager.StorageUsage.json");
const SYSTEM_INFO: &str =
    include_str!("../../deps/interfaces/io.edgehog.devicemanager.SystemInfo.json");
const SYSTEM_STATUS: &str =
    include_str!("../../deps/interfaces/io.edgehog.devicemanager.SystemStatus.json");
const CONFIG_TELEMETRY: &str =
    include_str!("../../deps/interfaces/io.edgehog.devicemanager.config.Telemetry.json");

/// Add the enabled interfaces
pub(crate) fn add_interfaces<C, S>(
    mut builder: DeviceBuilder<C, S>,
    #[cfg_attr(
        not(any(
            feature = "zbus",
            feature = "forwarder",
            feature = "containers",
            feature = "file-transfer"
        )),
        expect(unused)
    )]
    config: &DeviceRuntimeOptions,
) -> eyre::Result<DeviceBuilder<C, S>> {
    builder = builder
        .interface_str(BASE_IMAGE)?
        .interface_str(BATTERY_STATUS)?
        .interface_str(COMMANDS)?
        .interface_str(HARDWARE_INFO)?
        .interface_str(OS_INFO)?
        .interface_str(RUNTIME_INFO)?
        .interface_str(STORAGE_USAGE)?
        .interface_str(SYSTEM_INFO)?
        .interface_str(SYSTEM_STATUS)?
        .interface_str(CONFIG_TELEMETRY)?;

    #[cfg(all(feature = "zbus", target_os = "linux"))]
    {
        builder = add_zbus_linux(builder)?;
    }

    #[cfg(all(feature = "udev", target_os = "linux"))]
    {
        builder = add_udev_linux(builder)?;
    }

    #[cfg(feature = "wifiscanner")]
    {
        builder = add_wifi_scan(builder)?;
    }

    #[cfg(all(feature = "zbus", target_os = "linux"))]
    {
        builder = add_ota(builder, &config.ota)?;
    }

    #[cfg(feature = "forwarder")]
    {
        builder = add_forwarder(builder, &config.forwarder)?;
    }

    #[cfg(feature = "containers")]
    {
        builder = add_containers(builder, &config.containers)?;
    }

    #[cfg(feature = "file-transfer")]
    {
        builder = add_file_transfer(builder, &config.file_transfer)?;
    }

    Ok(builder)
}

#[cfg(feature = "forwarder")]
fn add_forwarder<S, C>(
    mut builder: DeviceBuilder<C, S>,
    config: &crate::forwarder::ForwarderArgs,
) -> Result<DeviceBuilder<C, S>, eyre::Error> {
    const FORWARDER_SESSION_REQUEST: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.ForwarderSessionRequest.json");
    const FORWARDER_SESSION_STATE: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.ForwarderSessionState.json");

    if config.enabled {
        builder = builder
            .interface_str(FORWARDER_SESSION_REQUEST)?
            .interface_str(FORWARDER_SESSION_STATE)?;
    }

    Ok(builder)
}

#[cfg(all(feature = "zbus", target_os = "linux"))]
fn add_zbus_linux<C, S>(
    mut builder: DeviceBuilder<C, S>,
) -> Result<DeviceBuilder<C, S>, eyre::Error> {
    const CELLULAR_CONNECTION_PROPERTIES: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.CellularConnectionProperties.json"
    );
    const GEOLOCATION: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.Geolocation.json");
    const CELLULAR_CONNECTION_STATUS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.CellularConnectionStatus.json"
    );
    const LED_BEHAVIOR: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.LedBehavior.json");

    builder = builder
        .interface_str(CELLULAR_CONNECTION_PROPERTIES)?
        .interface_str(GEOLOCATION)?
        .interface_str(CELLULAR_CONNECTION_STATUS)?
        .interface_str(LED_BEHAVIOR)?;

    Ok(builder)
}

#[cfg(all(feature = "zbus", target_os = "linux"))]
fn add_ota<C, S>(
    mut builder: DeviceBuilder<C, S>,
    config: &crate::ota::config::OtaArgs,
) -> Result<DeviceBuilder<C, S>, eyre::Error> {
    const OTA_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.OTAEvent.json");
    const OTA_REQUEST: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.OTARequest.json");

    if config.enabled {
        builder = builder
            .interface_str(OTA_EVENT)?
            .interface_str(OTA_REQUEST)?;
    }

    Ok(builder)
}

#[cfg(all(feature = "udev", target_os = "linux"))]
fn add_udev_linux<C, S>(
    mut builder: DeviceBuilder<C, S>,
) -> Result<DeviceBuilder<C, S>, eyre::Error> {
    const NETWORK_INTERFACE_PROPERTIES: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.NetworkInterfaceProperties.json"
    );

    builder = builder.interface_str(NETWORK_INTERFACE_PROPERTIES)?;

    Ok(builder)
}

#[cfg(feature = "wifiscanner")]
fn add_wifi_scan<C, S>(
    mut builder: DeviceBuilder<C, S>,
) -> Result<DeviceBuilder<C, S>, eyre::Error> {
    const WIFI_SCAN_RESULTS: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.WiFiScanResults.json");

    builder = builder.interface_str(WIFI_SCAN_RESULTS)?;

    Ok(builder)
}

#[cfg(feature = "containers")]
fn add_containers<C, S>(
    mut builder: DeviceBuilder<C, S>,
    config: &crate::containers::ContainersArgs,
) -> Result<DeviceBuilder<C, S>, eyre::Error> {
    const APPS_AVAILABLE_CONTAINERS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableContainers.json"
    );
    const APPS_AVAILABLE_DEPLOYMENTS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableDeployments.json"
    );
    const APPS_AVAILABLE_DEVICE_MAPPINGS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableDeviceMappings.json"
    );
    const APPS_AVAILABLE_DEVICE_REQUESTS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableDeviceRequests.json"
    );
    const APPS_AVAILABLE_NETWORK_OPTIONS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableNetworkOptions.json"
    );
    const APPS_AVAILABLE_IMAGES: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableImages.json");
    const APPS_AVAILABLE_NETWORKS: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableNetworks.json");
    const APPS_AVAILABLE_VOLUMES: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableVolumes.json");
    const APPS_CREATE_CONTAINER_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateContainerRequest.json"
    );
    const APPS_CREATE_DEPLOYMENT_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateDeploymentRequest.json"
    );
    const APPS_CREATE_DEVICE_MAPPING_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateDeviceMappingRequest.json"
    );
    const APPS_CREATE_DEVICE_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateDeviceRequest.json"
    );
    const APPS_CREATE_IMAGE_REQUEST: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.CreateImageRequest.json");
    const APPS_CREATE_NETWORK_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateNetworkRequest.json"
    );
    const APPS_CREATE_VOLUME_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateVolumeRequest.json"
    );
    const APPS_CREATE_FILE_BIND_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateFileBindRequest.json"
    );
    const APPS_CREATE_NETWORK_OPTIONS_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateNetworkOptionsRequest.json"
    );
    const APPS_AVAILABLE_FILE_BINDS: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableFileBinds.json");
    const APPS_CREATE_ENV_FILE_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateEnvFileRequest.json"
    );
    const APPS_AVAILABLE_ENV_FILES: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableEnvFiles.json");
    const APPS_CREATE_SECRET_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateSecretRequest.json"
    );
    const APPS_AVAILABLE_SECRETS: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableSecrets.json");
    const APPS_CREATE_SECRET_REF_REQUEST: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.CreateSecretRefRequest.json"
    );
    const APPS_AVAILABLE_SECRET_REFS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableSecretRefs.json"
    );
    const APPS_IMAGE_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.ImageEvent.json");
    const APPS_NETWORK_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.NetworkEvent.json");
    const APPS_FILE_BIND_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.FileBindEvent.json");
    const APPS_ENV_FILE_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.EnvFileEvent.json");
    const APPS_CONTAINER_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.ContainerEvent.json");
    const APPS_DEPLOYMENT_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.DeploymentEvent.json");
    const APPS_DEPLOYMENT_COMMAND: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.DeploymentCommand.json");
    const APPS_DEPLOYMENT_UPDATE: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.DeploymentUpdate.json");
    const APPS_IMAGE_POLICY: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.ImagePolicy.json");
    const APPS_AVAILABLE_IMAGE_POLICIES: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.AvailableImagePolicies.json"
    );
    const APPS_IMAGE_POLICY_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.ImagePolicyEvent.json");
    const APPS_PUBLIC_KEY: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.PublicKey.json");
    const APPS_AVAILABLE_PUBLIC_KEYS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.AvailablePublicKeys.json"
    );
    const APPS_PUBLIC_KEY_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.PublicKeyEvent.json");
    const APPS_STATS_CONTAINER_BLKIO: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.stats.ContainerBlkio.json"
    );
    const APPS_STATS_CONTAINER_CPU: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.stats.ContainerCpu.json");
    const APPS_STATS_CONTAINER_MEMORY: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.stats.ContainerMemory.json"
    );
    const APPS_STATS_CONTAINER_MEMORY_STATS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.stats.ContainerMemoryStats.json"
    );
    const APPS_STATS_CONTAINER_NETWORKS: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.stats.ContainerNetworks.json"
    );
    const APPS_STATS_CONTAINER_PROCESSES: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.stats.ContainerProcesses.json"
    );
    const APPS_STATS_VOLUME_USAGE: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.stats.VolumeUsage.json");
    const APPS_VOLUME_COMMAND: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.VolumeCommand.json");
    const APPS_VOLUME_EVENT: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.VolumeEvent.json");
    const APPS_SYSTEM_PRUNE_REQUEST: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.apps.SystemPruneRequest.json");
    const APPS_SYSTEM_PRUNE_RESPONSE: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.apps.SystemPruneResponse.json"
    );

    if config.enabled {
        builder = builder
            .interface_str(APPS_AVAILABLE_CONTAINERS)?
            .interface_str(APPS_AVAILABLE_DEPLOYMENTS)?
            .interface_str(APPS_AVAILABLE_DEVICE_MAPPINGS)?
            .interface_str(APPS_AVAILABLE_DEVICE_REQUESTS)?
            .interface_str(APPS_AVAILABLE_IMAGES)?
            .interface_str(APPS_AVAILABLE_NETWORKS)?
            .interface_str(APPS_AVAILABLE_VOLUMES)?
            .interface_str(APPS_AVAILABLE_NETWORK_OPTIONS)?
            .interface_str(APPS_CREATE_CONTAINER_REQUEST)?
            .interface_str(APPS_CREATE_DEPLOYMENT_REQUEST)?
            .interface_str(APPS_CREATE_DEVICE_MAPPING_REQUEST)?
            .interface_str(APPS_CREATE_DEVICE_REQUEST)?
            .interface_str(APPS_CREATE_IMAGE_REQUEST)?
            .interface_str(APPS_CREATE_NETWORK_REQUEST)?
            .interface_str(APPS_CREATE_VOLUME_REQUEST)?
            .interface_str(APPS_CREATE_FILE_BIND_REQUEST)?
            .interface_str(APPS_CREATE_NETWORK_OPTIONS_REQUEST)?
            .interface_str(APPS_AVAILABLE_FILE_BINDS)?
            .interface_str(APPS_CREATE_ENV_FILE_REQUEST)?
            .interface_str(APPS_AVAILABLE_ENV_FILES)?
            .interface_str(APPS_CREATE_SECRET_REQUEST)?
            .interface_str(APPS_AVAILABLE_SECRETS)?
            .interface_str(APPS_CREATE_SECRET_REF_REQUEST)?
            .interface_str(APPS_AVAILABLE_SECRET_REFS)?
            .interface_str(APPS_IMAGE_EVENT)?
            .interface_str(APPS_VOLUME_EVENT)?
            .interface_str(APPS_NETWORK_EVENT)?
            .interface_str(APPS_FILE_BIND_EVENT)?
            .interface_str(APPS_ENV_FILE_EVENT)?
            .interface_str(APPS_CONTAINER_EVENT)?
            .interface_str(APPS_DEPLOYMENT_EVENT)?
            .interface_str(APPS_DEPLOYMENT_COMMAND)?
            .interface_str(APPS_DEPLOYMENT_UPDATE)?
            .interface_str(APPS_IMAGE_POLICY)?
            .interface_str(APPS_AVAILABLE_IMAGE_POLICIES)?
            .interface_str(APPS_IMAGE_POLICY_EVENT)?
            .interface_str(APPS_PUBLIC_KEY)?
            .interface_str(APPS_AVAILABLE_PUBLIC_KEYS)?
            .interface_str(APPS_PUBLIC_KEY_EVENT)?
            .interface_str(APPS_STATS_CONTAINER_BLKIO)?
            .interface_str(APPS_STATS_CONTAINER_CPU)?
            .interface_str(APPS_STATS_CONTAINER_MEMORY)?
            .interface_str(APPS_STATS_CONTAINER_MEMORY_STATS)?
            .interface_str(APPS_STATS_CONTAINER_NETWORKS)?
            .interface_str(APPS_STATS_CONTAINER_PROCESSES)?
            .interface_str(APPS_STATS_VOLUME_USAGE)?
            .interface_str(APPS_VOLUME_COMMAND)?
            .interface_str(APPS_SYSTEM_PRUNE_REQUEST)?
            .interface_str(APPS_SYSTEM_PRUNE_RESPONSE)?;
    }

    Ok(builder)
}

#[cfg(feature = "file-transfer")]
fn add_file_transfer<C, S>(
    mut builder: DeviceBuilder<C, S>,
    config: &crate::file_transfer::config::FileTransferArgs,
) -> Result<DeviceBuilder<C, S>, eyre::Error> {
    const FILE_TRANSFER_CAPABILITIES: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.fileTransfer.Capabilities.json"
    );
    const FILE_TRANSFER_DEVICE_TO_SERVER: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.fileTransfer.DeviceToServer.json"
    );
    const FILE_TRANSFER_PROGRESS: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.fileTransfer.Progress.json");
    const FILE_TRANSFER_RESPONSE: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.fileTransfer.Response.json");
    const FILE_TRANSFER_SERVER_TO_DEVICE: &str = include_str!(
        "../../deps/interfaces/io.edgehog.devicemanager.fileTransfer.ServerToDevice.json"
    );
    const STORAGE_DELETE_FILE: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.storage.DeleteFile.json");
    const STORAGE_FILE: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.storage.File.json");
    const STORAGE_MOVE_FILE: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.storage.MoveFile.json");
    const STORAGE_RESPONSE: &str =
        include_str!("../../deps/interfaces/io.edgehog.devicemanager.storage.Response.json");

    if config.enabled {
        builder = builder
            .interface_str(FILE_TRANSFER_CAPABILITIES)?
            .interface_str(FILE_TRANSFER_DEVICE_TO_SERVER)?
            .interface_str(FILE_TRANSFER_PROGRESS)?
            .interface_str(FILE_TRANSFER_RESPONSE)?
            .interface_str(FILE_TRANSFER_SERVER_TO_DEVICE)?
            .interface_str(STORAGE_DELETE_FILE)?
            .interface_str(STORAGE_FILE)?
            .interface_str(STORAGE_MOVE_FILE)?
            .interface_str(STORAGE_RESPONSE)?;
    }

    Ok(builder)
}
