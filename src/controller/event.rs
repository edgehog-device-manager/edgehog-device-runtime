// This file is part of Edgehog.
//
// Copyright 2024, 2026 SECO Mind Srl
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

use std::fmt::Display;

use astarte_device_sdk::astarte_device_error::Error;
use astarte_device_sdk::error::InterfaceError;
use astarte_device_sdk::{DeviceEvent, FromEvent, event::FromEventError};

use crate::{commands::Commands, telemetry::event::TelemetryEvent};

#[derive(Debug, Clone, PartialEq)]
pub enum RuntimeEvent {
    Command(Commands),
    Telemetry(TelemetryEvent),
    #[cfg(feature = "file-transfer")]
    FileTransfer(Box<crate::file_transfer::interface::request::FileTransferRequest>),
    #[cfg(feature = "file-transfer")]
    Storage(crate::storage::interface::StorageRequest),
    #[cfg(all(feature = "zbus", target_os = "linux"))]
    Ota(crate::ota::event::OtaRequest),
    #[cfg(all(feature = "zbus", target_os = "linux"))]
    Led(crate::led_behavior::LedEvent),
    #[cfg(feature = "containers")]
    Container(Box<edgehog_containers::requests::ContainerRequest>),
    #[cfg(feature = "containers")]
    SystemPrune(crate::containers::interface::SystemPruneRequest),
    #[cfg(feature = "forwarder")]
    Forwarder(edgehog_forwarder::astarte::SessionInfo),
}

impl Display for RuntimeEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeEvent::Command(_commands) => {
                write!(f, "Command")
            }
            RuntimeEvent::Telemetry(_telemetry_event) => {
                write!(f, "Telemetry")
            }
            #[cfg(feature = "file-transfer")]
            RuntimeEvent::FileTransfer(_file_transfer_event) => {
                write!(f, "FileTransfer")
            }
            #[cfg(feature = "file-transfer")]
            RuntimeEvent::Storage(_storage_event) => {
                write!(f, "Storage")
            }
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            RuntimeEvent::Ota(_ota_request) => {
                write!(f, "Ota")
            }
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            RuntimeEvent::Led(_led_event) => {
                write!(f, "Led")
            }
            #[cfg(feature = "containers")]
            RuntimeEvent::Container(_container_request) => {
                write!(f, "Container")
            }
            #[cfg(feature = "containers")]
            RuntimeEvent::SystemPrune(_system_prune) => {
                write!(f, "SystemPrune")
            }
            #[cfg(feature = "forwarder")]
            RuntimeEvent::Forwarder(_session_info) => {
                write!(f, "Forwarder")
            }
        }
    }
}

impl FromEvent for RuntimeEvent {
    type Err = Error<FromEventError>;

    fn from_event(event: DeviceEvent) -> Result<Self, Self::Err> {
        match event.interface.as_str() {
            "io.edgehog.devicemanager.Commands" => {
                Commands::from_event(event).map(RuntimeEvent::Command)
            }
            "io.edgehog.devicemanager.config.Telemetry" => {
                TelemetryEvent::from_event(event).map(RuntimeEvent::Telemetry)
            }
            #[cfg(feature = "file-transfer")]
            interface if interface.starts_with("io.edgehog.devicemanager.fileTransfer") => {
                crate::file_transfer::interface::request::FileTransferRequest::from_event(event)
                    .map(Box::new)
                    .map(RuntimeEvent::FileTransfer)
            }
            #[cfg(feature = "file-transfer")]
            interface if interface.starts_with("io.edgehog.devicemanager.storage") => {
                crate::storage::interface::StorageRequest::from_event(event)
                    .map(RuntimeEvent::Storage)
            }
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            "io.edgehog.devicemanager.LedBehavior" => {
                crate::led_behavior::LedEvent::from_event(event).map(RuntimeEvent::Led)
            }
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            "io.edgehog.devicemanager.OTARequest" => {
                crate::ota::event::OtaRequest::from_event(event).map(RuntimeEvent::Ota)
            }
            #[cfg(feature = "containers")]
            "io.edgehog.devicemanager.apps.SystemPruneRequest" => {
                crate::containers::interface::SystemPruneRequest::from_event(event)
                    .map(RuntimeEvent::SystemPrune)
            }
            #[cfg(feature = "containers")]
            interface
                if interface.starts_with("io.edgehog.devicemanager.apps")
                    || (interface
                        == edgehog_containers::requests::public_key::PublicKey::INTERFACE
                        && event.path.starts_with("/image/signing/")) =>
            {
                edgehog_containers::requests::ContainerRequest::from_event(event)
                    .map(|event| RuntimeEvent::Container(Box::new(event)))
            }
            #[cfg(feature = "forwarder")]
            "io.edgehog.devicemanager.ForwarderSessionRequest" => {
                edgehog_forwarder::astarte::SessionInfo::from_event(event)
                    .map(RuntimeEvent::Forwarder)
            }
            _ => Err(Error::with(
                FromEventError::Interface(InterfaceError::InterfaceNotFound),
                "unrecognized runtime interface",
            )
            .set_ctx(event.interface)),
        }
    }
}

#[cfg(all(test, feature = "containers"))]
mod tests {
    use astarte_device_sdk::Timestamp;
    use astarte_device_sdk::aggregate::AstarteObject;
    use astarte_device_sdk::{AstarteData, DeviceEvent, FromEvent, Value};
    use edgehog_containers::{
        requests::{
            ContainerRequest,
            image_policy::ImagePolicy,
            public_key::{self, PublicKey},
        },
        util::Sha256Digest,
    };
    use pretty_assertions::assert_eq;
    use uuid::Uuid;

    use crate::containers::interface::SystemPruneRequest;

    use super::RuntimeEvent;

    #[test]
    fn from_event_routes_system_prune_request() {
        let id = Uuid::new_v4().to_string();
        let data = AstarteObject::from_iter([
            ("requestId".to_string(), AstarteData::String(id.clone())),
            ("image".to_string(), AstarteData::Boolean(true)),
            ("container".to_string(), AstarteData::Boolean(false)),
        ]);

        let event = DeviceEvent {
            interface: "io.edgehog.devicemanager.apps.SystemPruneRequest".to_string(),
            path: "/prune".to_string(),
            data: Value::Object {
                data,
                timestamp: Timestamp::now(),
            },
        };

        assert_eq!(
            RuntimeEvent::from_event(event).unwrap(),
            RuntimeEvent::SystemPrune(SystemPruneRequest {
                request_id: id,
                image: Some(true),
                container: Some(false),
            })
        );
    }

    #[test]
    fn should_parse_image_policy_runtime_event() {
        let repository_id = Sha256Digest::hash(b"quay.io/my-org");
        let raw_event = DeviceEvent {
            interface: ImagePolicy::INTERFACE.to_string(),
            path: format!("/policy/{repository_id}/type"),
            data: Value::Property(Some(AstarteData::String("Reject".to_string()))),
        };
        let expected_policy = ImagePolicy::from_event(raw_event.clone()).unwrap();

        let runtime_event = RuntimeEvent::from_event(raw_event).unwrap();

        assert_eq!(
            runtime_event,
            RuntimeEvent::Container(Box::new(ContainerRequest::ImagePolicy(expected_policy)))
        );
    }

    #[test]
    fn should_parse_unset_image_policy_runtime_event() {
        let repository_id = Sha256Digest::hash(b"quay.io/my-org");
        let raw_event = DeviceEvent {
            interface: ImagePolicy::INTERFACE.to_string(),
            path: format!("/policy/{repository_id}/repository"),
            data: Value::Property(None),
        };
        let expected_policy = ImagePolicy::from_event(raw_event.clone()).unwrap();

        let runtime_event = RuntimeEvent::from_event(raw_event).unwrap();

        assert_eq!(
            runtime_event,
            RuntimeEvent::Container(Box::new(ContainerRequest::ImagePolicy(expected_policy)))
        );
    }

    #[test]
    fn should_parse_public_key_runtime_event() {
        let raw_key = vec![0x30, 0x82];
        let key_id = Sha256Digest::hash(&raw_key);
        let raw_event = DeviceEvent {
            interface: public_key::INTERFACE.to_string(),
            path: format!("/image/signing/{key_id}"),
            data: Value::Property(Some(AstarteData::BinaryBlob(raw_key))),
        };
        let expected_key = PublicKey::from_event(raw_event.clone()).unwrap();

        let runtime_event = RuntimeEvent::from_event(raw_event).unwrap();

        assert_eq!(
            runtime_event,
            RuntimeEvent::Container(Box::new(ContainerRequest::PublicKey(expected_key)))
        );
    }

    #[test]
    fn should_parse_unset_public_key_runtime_event() {
        let key_id = Sha256Digest::hash(b"some-key");
        let raw_event = DeviceEvent {
            interface: public_key::INTERFACE.to_string(),
            path: format!("/image/signing/{key_id}"),
            data: Value::Property(None),
        };
        let expected_key = PublicKey::from_event(raw_event.clone()).unwrap();

        let runtime_event = RuntimeEvent::from_event(raw_event).unwrap();

        assert_eq!(
            runtime_event,
            RuntimeEvent::Container(Box::new(ContainerRequest::PublicKey(expected_key)))
        );
    }
}
