// This file is part of Edgehog.
//
// Copyright 2022-2026 SECO Mind Srl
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

#![warn(clippy::dbg_macro)]

use edgehog_config::ConfigFile;
use edgehog_config::sdk::AstarteLibrary;
use eyre::OptionExt;
use serde::Deserialize;
use tracing::{instrument, trace, warn};

use self::config::storage::{Created, NeedCreate, StoreDirs};
pub use self::controller::Runtime;
use self::data::device_sdk::DeviceSdkOptions;
#[cfg(feature = "message-hub")]
use self::data::message_hub::MessageHubOptions;
use self::telemetry::TelemetryInterfaceArgs;
pub use astarte_device_sdk::Client;

pub mod cli;
mod commands;
pub mod config;
#[cfg(feature = "containers")]
pub mod containers;
mod controller;
pub mod data;
#[cfg(all(feature = "zbus", target_os = "linux"))]
mod device;
#[cfg(feature = "file-transfer")]
pub mod file_transfer;
#[cfg(feature = "forwarder")]
pub mod forwarder;
#[cfg(any(feature = "file-transfer", feature = "containers"))]
pub(crate) mod fs;
pub(crate) mod http;
#[cfg(feature = "file-transfer")]
pub mod io;
#[cfg(any(feature = "file-transfer", feature = "containers"))]
pub(crate) mod jobs;
#[cfg(all(feature = "zbus", target_os = "linux"))]
mod led_behavior;
#[cfg(all(feature = "zbus", target_os = "linux"))]
pub mod ota;
mod power_management;
pub mod repository;
#[cfg(feature = "file-transfer")]
pub mod storage;
#[cfg(all(feature = "systemd", target_os = "linux"))]
pub mod systemd_wrapper;
pub mod tasks;
pub mod telemetry;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub enum AstarteOptions {
    Sdk(DeviceSdkOptions),
    #[cfg(feature = "message-hub")]
    MessageHub(MessageHubOptions),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRuntimeOptions<S = Created> {
    pub astarte_library: AstarteOptions,
    #[cfg(feature = "containers")]
    pub containers: containers::ContainersArgs,
    #[cfg(feature = "service")]
    pub service: edgehog_service::config::ServiceArgs,
    #[cfg(feature = "file-transfer")]
    pub file_transfer: self::file_transfer::config::FileTransferArgs,
    #[cfg(feature = "forwarder")]
    pub forwarder: self::forwarder::ForwarderArgs,
    #[cfg(all(feature = "zbus", target_os = "linux"))]
    pub ota: self::ota::config::OtaArgs,
    pub telemetry_config: Vec<TelemetryInterfaceArgs<'static>>,
    pub store_directory: StoreDirs<S>,
}

impl DeviceRuntimeOptions<NeedCreate> {
    pub fn assume_created(self) -> DeviceRuntimeOptions<Created> {
        DeviceRuntimeOptions {
            astarte_library: self.astarte_library,
            #[cfg(feature = "containers")]
            containers: self.containers,
            #[cfg(feature = "service")]
            service: self.service,
            #[cfg(feature = "file-transfer")]
            file_transfer: self.file_transfer,
            #[cfg(feature = "forwarder")]
            forwarder: self.forwarder,
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            ota: self.ota,
            telemetry_config: self.telemetry_config,
            store_directory: self.store_directory.assume_created(),
        }
    }

    #[instrument(skip_all)]
    pub async fn setup_dirs(self) -> eyre::Result<DeviceRuntimeOptions<Created>> {
        let store_directory = self.store_directory.create().await?;

        Ok(DeviceRuntimeOptions {
            astarte_library: self.astarte_library,
            #[cfg(feature = "containers")]
            containers: self.containers,
            #[cfg(feature = "service")]
            service: self.service,
            #[cfg(feature = "file-transfer")]
            file_transfer: self.file_transfer,
            #[cfg(feature = "forwarder")]
            forwarder: self.forwarder,
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            ota: self.ota,
            telemetry_config: self.telemetry_config,
            store_directory,
        })
    }
}

impl TryFrom<ConfigFile> for DeviceRuntimeOptions<NeedCreate> {
    type Error = eyre::Error;

    fn try_from(value: ConfigFile) -> Result<Self, Self::Error> {
        let ConfigFile {
            astarte_library,
            astarte_device_sdk,
            astarte_message_hub,
            containers,
            service,
            ota,
            file_transfer,
            forwarder,
            #[expect(deprecated)]
            interfaces_directory,
            store_directory,
            #[expect(deprecated)]
            download_directory,
            telemetry_config,
        } = value;

        let astarte_library = match astarte_library.unwrap_or_default() {
            AstarteLibrary::AstarteDeviceSdk => {
                trace!("configured the astarte sdk library");

                let config =
                    astarte_device_sdk.ok_or_eyre("missing Astarte device SDK configuration")?;

                let options = DeviceSdkOptions::try_from(config)?;

                AstarteOptions::Sdk(options)
            }
            #[cfg(feature = "message-hub")]
            AstarteLibrary::AstarteMessageHub => {
                trace!("configured the message hub");

                let config =
                    astarte_message_hub.ok_or_eyre("missing Astarte device SDK configuration")?;

                let options = MessageHubOptions::try_from(config)?;

                AstarteOptions::MessageHub(options)
            }
            #[cfg(not(feature = "message-hub"))]
            AstarteLibrary::AstarteMessageHub => {
                let _ = astarte_message_hub;

                return Err(eyre::eyre!(
                    "message-hub feature is disabled, you need to compile the runtime with the message-hub enable"
                ));
            }
        };

        #[cfg(not(feature = "message-hub"))]
        if astarte_message_hub.is_some() {
            warn!(
                "astarte_message_hub configuration ignored because the message-hub feature is not enabled"
            );
        }
        #[cfg(not(feature = "containers"))]
        if containers.is_some() {
            warn!("containers configuration ignored because the containers feature is not enabled");
        }
        #[cfg(not(feature = "service"))]
        if service.is_some() {
            warn!("service configuration ignored because the service feature is not enabled");
        }
        #[cfg(not(all(feature = "zbus", target_os = "linux")))]
        if ota.is_some() || download_directory.is_some() {
            warn!("ota configuration ignored because the zbus feature on linux is not enabled");
        }
        #[cfg(not(feature = "file-transfer"))]
        if file_transfer.is_some() {
            warn!(
                "file_transfer configuration ignored because the file-transfer feature is not enabled"
            );
        }
        #[cfg(not(feature = "forwarder"))]
        if forwarder.is_some() {
            warn!("forwarder configuration ignored because the forwarder feature is not enabled");
        }

        let store_directory = store_directory.ok_or_eyre("config is missing store directory")?;

        if interfaces_directory.is_some() {
            warn!(
                "DEPRECATED: the interface directory is no longer used, the interfaces are included in the binary"
            )
        }

        let telemetry_config = telemetry_config
            .unwrap_or_default()
            .into_iter()
            .map(TelemetryInterfaceArgs::from)
            .collect();

        Ok(Self {
            astarte_library,
            #[cfg(feature = "containers")]
            containers: self::containers::ContainersArgs::from(containers),
            #[cfg(feature = "service")]
            service: edgehog_service::config::ServiceArgs::from(service),
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            ota: self::ota::config::OtaArgs::from(ota).legacy_ota_config(download_directory),
            #[cfg(feature = "file-transfer")]
            file_transfer: self::file_transfer::config::FileTransferArgs::from(file_transfer),
            #[cfg(feature = "forwarder")]
            forwarder: self::forwarder::ForwarderArgs::from(forwarder),
            telemetry_config,
            store_directory: StoreDirs::new(store_directory),
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use insta::assert_snapshot;

    #[cfg(any(feature = "file-transfer", feature = "containers"))]
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct Hexdump<T>(pub(crate) T)
    where
        T: std::borrow::Borrow<[u8]>;

    #[cfg(any(feature = "file-transfer", feature = "containers"))]
    impl<T> std::fmt::Display for Hexdump<T>
    where
        T: std::borrow::Borrow<[u8]>,
    {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let buf = self.0.borrow();
            writeln!(f, "Length: {} ({:#x}) bytes", buf.len(), buf.len())?;

            for (i, b) in buf.iter().map(|b| b.to_le()).enumerate() {
                let b_h = b >> 4;
                let b_l = b & 0x0f;

                let c = if b.is_ascii_graphic() { b as char } else { '.' };

                writeln!(f, "{i:04}: | {b_h:04b} {b_l:04b} | ({b:#04x}) '{c}'")?;
            }

            Ok(())
        }
    }

    macro_rules! with_insta {
        ($asserts:block) => {
            ::insta::with_settings!({
                snapshot_path => concat!(env!("CARGO_MANIFEST_DIR"), "/snapshots")
            }, $asserts);
        };
    }

    pub(crate) use with_insta;

    use crate::DeviceRuntimeOptions;

    #[test]
    fn use_macro() {
        self::with_insta!({
            assert_snapshot!("using the macro");
        });
    }

    #[test]
    fn device_manager_options_from_sdk_config() {
        use std::path::PathBuf;

        use edgehog_config::sdk::{AstarteLibrary, DeviceSdkConfig};

        use super::ConfigFile;

        let config = ConfigFile {
            astarte_library: Some(AstarteLibrary::AstarteDeviceSdk),
            astarte_device_sdk: Some(DeviceSdkConfig {
                realm: Some("test".into()),
                device_id: Some("id".into()),
                credentials_secret: Some("secret".into()),
                pairing_token: None,
                pairing_url: Some("https://api.astarte.example.com/pairing".parse().unwrap()),
                ignore_ssl: None,
            }),
            store_directory: Some(PathBuf::from("/tmp/edgehog")),
            ..Default::default()
        };

        assert!(DeviceRuntimeOptions::try_from(config).is_ok());
    }

    #[cfg(not(feature = "message-hub"))]
    #[test]
    fn device_manager_options_msg_hub_disabled() {
        use std::path::PathBuf;

        use edgehog_config::sdk::AstarteLibrary;

        use super::{ConfigFile, DeviceRuntimeOptions};

        let config = ConfigFile {
            astarte_library: Some(AstarteLibrary::AstarteMessageHub),
            store_directory: Some(PathBuf::from("/tmp/edgehog")),
            ..Default::default()
        };

        assert!(DeviceRuntimeOptions::try_from(config).is_err());
    }
}
