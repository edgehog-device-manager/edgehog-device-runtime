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

//! Create image request

use astarte_device_sdk::astarte_device_error::{Error, WrapError};
use astarte_device_sdk::event::FromEventError;
use astarte_device_sdk::types::TypeError;
use astarte_device_sdk::{AstarteData, FromEvent};
use tracing::error;
use uuid::Uuid;

use super::{ReqUuid, VecReqUuid};

/// Request to pull a Docker Deployment.
#[derive(Debug, Clone, FromEvent, PartialEq, Eq, PartialOrd, Ord)]
#[from_event(
    interface = "io.edgehog.devicemanager.apps.CreateDeploymentRequest",
    path = "/deployment",
    rename_all = "camelCase",
    aggregation = "object"
)]
pub struct CreateDeployment {
    #[mapping(required)]
    pub(crate) id: ReqUuid,
    #[mapping(required)]
    pub(crate) containers: VecReqUuid,
}

/// Command for a previously received deployment
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeploymentCommand {
    pub(crate) id: Uuid,
    pub(crate) command: CommandValue,
}

impl FromEvent for DeploymentCommand {
    type Err = Error<FromEventError>;

    fn from_event(event: astarte_device_sdk::DeviceEvent) -> Result<Self, Self::Err> {
        let id = event
            .path
            .strip_prefix('/')
            .and_then(|path| path.strip_suffix("/command"))
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| {
                Error::with(
                    FromEventError::Interface(astarte_device_sdk::error::InterfaceError::Path),
                    "not a valid deployment command path",
                )
            })?;

        let event = DeploymentCommandEvent::from_event(event)?;

        match event {
            DeploymentCommandEvent::Command(command) => Ok(Self { id, command }),
        }
    }
}

#[derive(Debug, Clone, FromEvent)]
#[from_event(
    interface = "io.edgehog.devicemanager.apps.DeploymentCommand",
    aggregation = "individual"
)]
enum DeploymentCommandEvent {
    #[mapping(endpoint = "/%{deployment_id}/command")]
    Command(CommandValue),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandValue {
    Start,
    Stop,
    Delete,
}

impl TryFrom<AstarteData> for CommandValue {
    type Error = Error<TypeError>;

    fn try_from(value: AstarteData) -> Result<Self, Self::Error> {
        let value = String::try_from(value)?;

        match value.as_str() {
            "Start" => Ok(Self::Start),
            "Stop" => Ok(Self::Stop),
            "Delete" => Ok(Self::Delete),
            _ => {
                error!("unrecognize DeploymentCommand command value {value}");

                Err(Error::with(
                    TypeError::Conversion,
                    "unrecognize DeploymentCommand command value",
                )
                .set_ctx(value))
            }
        }
    }
}

/// Request to update between two deployments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeploymentUpdate {
    pub(crate) from: Uuid,
    pub(crate) to: Uuid,
}

impl DeploymentUpdate {
    /// Inverts the deployment into a rollback
    pub(crate) fn into_rollback(self) -> Self {
        Self {
            from: self.to,
            to: self.from,
        }
    }
}

impl FromEvent for DeploymentUpdate {
    type Err = Error<FromEventError>;

    fn from_event(event: astarte_device_sdk::DeviceEvent) -> Result<Self, Self::Err> {
        let event = DeploymentUpdateEvent::from_event(event)?;

        let from = Uuid::parse_str(&event.from).wrap_err_with(|error| {
            error!(%error, from = event.from, "invalid deployment update 'from' uuid"
            );

            Error::with(
                FromEventError::Conversion(TypeError::Conversion),
                "invalid deployment update 'from' uuid",
            )
        })?;

        let to = Uuid::parse_str(&event.to).wrap_err_with(|error| {
            error!(
                %error,
                to = event.to,
                "invalid deployment update 'to' uuid"
            );

            Error::with(
                FromEventError::Conversion(TypeError::Conversion),
                "invalid deployment update 'to' uuid",
            )
        })?;

        Ok(Self { from, to })
    }
}

#[derive(Debug, Clone, FromEvent, PartialEq, Eq, PartialOrd, Ord)]
#[from_event(
    interface = "io.edgehog.devicemanager.apps.DeploymentUpdate",
    path = "/deployment",
    rename_all = "camelCase",
    aggregation = "object"
)]
struct DeploymentUpdateEvent {
    #[mapping(required)]
    from: String,
    #[mapping(required)]
    to: String,
}

#[cfg(test)]
pub(crate) mod tests {

    use std::fmt::Display;

    use astarte_device_sdk::Timestamp;
    use astarte_device_sdk::aggregate::AstarteObject;
    use astarte_device_sdk::{AstarteData, DeviceEvent, Value};
    use pretty_assertions::assert_eq;

    use super::*;

    pub fn create_deployment_request_event<S: Display>(id: &str, containers: &[S]) -> DeviceEvent {
        let fields = [
            ("id", AstarteData::String(id.to_string())),
            (
                "containers",
                AstarteData::StringArray(containers.iter().map(|s| s.to_string()).collect()),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

        DeviceEvent {
            interface: "io.edgehog.devicemanager.apps.CreateDeploymentRequest".to_string(),
            path: "/deployment".to_string(),
            data: Value::Object {
                data: fields,
                timestamp: Timestamp::now(),
            },
        }
    }

    #[test]
    pub fn create_deployment_request() {
        let id = ReqUuid(Uuid::new_v4());
        let containers = VecReqUuid(vec![ReqUuid(Uuid::new_v4())]);
        let event = create_deployment_request_event(&id.to_string(), &containers);

        let request = CreateDeployment::from_event(event).unwrap();

        let expect = CreateDeployment { id, containers };

        assert_eq!(request, expect);
    }

    #[test]
    fn deployment_command() {
        let id = Uuid::new_v4();

        let event = DeviceEvent {
            interface: "io.edgehog.devicemanager.apps.DeploymentCommand".to_string(),
            path: format!("/{id}/command"),
            data: Value::Individual {
                data: "Start".into(),
                timestamp: Timestamp::now(),
            },
        };

        let exp = DeploymentCommand {
            id,
            command: CommandValue::Start,
        };

        let cmd = DeploymentCommand::from_event(event).unwrap();
        assert_eq!(cmd, exp);

        let event = DeviceEvent {
            interface: "io.edgehog.devicemanager.apps.DeploymentCommand".to_string(),
            path: format!("/{id}/command"),
            data: Value::Individual {
                data: "Stop".into(),
                timestamp: Timestamp::now(),
            },
        };

        let exp = DeploymentCommand {
            id,
            command: CommandValue::Stop,
        };

        let cmd = DeploymentCommand::from_event(event).unwrap();
        assert_eq!(cmd, exp);
    }

    #[test]
    fn deployment_update() {
        let from = Uuid::new_v4();
        let to = Uuid::new_v4();

        let data = AstarteObject::from_iter([
            ("from".to_string(), AstarteData::String(from.to_string())),
            ("to".to_string(), AstarteData::String(to.to_string())),
        ]);

        let event = DeviceEvent {
            interface: "io.edgehog.devicemanager.apps.DeploymentUpdate".to_string(),
            path: "/deployment".to_string(),
            data: Value::Object {
                data,
                timestamp: Timestamp::now(),
            },
        };

        let exp = DeploymentUpdate { from, to };

        let cmd = DeploymentUpdate::from_event(event).unwrap();
        assert_eq!(cmd, exp);
    }
}
