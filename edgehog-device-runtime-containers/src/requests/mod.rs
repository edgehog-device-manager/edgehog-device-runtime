// This file is part of Edgehog.
//
// Copyright 2024-2026 SECO Mind Srl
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

//! Container requests sent from Astarte.

use std::borrow::Cow;
use std::{borrow::Borrow, fmt::Display, num::ParseIntError, ops::Deref};

use astarte_device_sdk::astarte_device_error::{Error, WrapError};
use astarte_device_sdk::{
    AstarteData, DeviceEvent, FromEvent, event::FromEventError, types::TypeError,
};
use container::CreateContainer;
use deployment::{CreateDeployment, DeploymentCommand, DeploymentUpdate};
use tracing::error;
use uuid::Uuid;

use crate::requests::image_policy::ImagePolicy;
use crate::requests::public_key::PublicKey;
use crate::requests::volume::VolumeCommand;

use self::device_mapping::CreateDeviceMapping;
use self::device_request::CreateDeviceRequest;
use self::env_file::CreateEnvFile;
use self::file_bind::CreateFileBind;
use self::{image::CreateImage, network::CreateNetwork, volume::CreateVolume};

pub mod container;
pub mod deployment;
pub mod device_mapping;
pub mod device_request;
pub mod env_file;
pub mod file_bind;
pub mod image;
pub mod image_policy;
pub mod network;
pub mod public_key;
pub mod volume;

/// Error from handling the Astarte request.
#[non_exhaustive]
#[derive(Debug, displaydoc::Display, thiserror::Error)]
pub enum ReqError {
    /// couldn't parse option, expected key=value but got {0}
    Option(String),
    /// couldn't parse port binding
    PortBinding(#[from] BindingError),
}

/// Error from parsing a binding
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum BindingError {
    /// Couldn't parse binding port
    #[error("couldn't parse {binding} port {value}")]
    Port {
        /// Binding received
        binding: &'static str,
        /// Port of the binding
        value: String,
        /// Error converting the port
        #[source]
        source: ParseIntError,
    },
    /// Couldn't convert index for storage
    #[error("couldn't convert index for storage")]
    Idx,
}

/// Create request from Astarte.
#[derive(Debug, Clone, PartialEq)]
pub enum ContainerRequest {
    /// Request to create an image.
    Image(CreateImage),
    /// Request to create a volume.
    Volume(CreateVolume),
    /// Request to create a network.
    Network(CreateNetwork),
    /// Request to create a device mapping.
    DeviceMapping(CreateDeviceMapping),
    /// Request to create a device request.
    DeviceRequest(CreateDeviceRequest),
    /// Request to create a file bind.
    FileBind(CreateFileBind),
    /// Request to create an env file.
    EnvFile(CreateEnvFile),
    /// Request to create a container.
    Container(Box<CreateContainer>),
    /// Request to create a deployment.
    Deployment(CreateDeployment),
    /// Command for a deployment
    DeploymentCommand(DeploymentCommand),
    /// Update between two deployments
    DeploymentUpdate(DeploymentUpdate),
    /// Request to execute a command on a volume
    VolumeCommand(VolumeCommand),
    /// Image policy update
    ImagePolicy(ImagePolicy),
    /// Public key property update
    PublicKey(PublicKey),
}

impl FromEvent for ContainerRequest {
    type Err = Error<FromEventError>;

    fn from_event(value: DeviceEvent) -> Result<Self, Self::Err> {
        match value.interface.as_str() {
            "io.edgehog.devicemanager.apps.CreateImageRequest" => {
                CreateImage::from_event(value).map(ContainerRequest::Image)
            }
            "io.edgehog.devicemanager.apps.CreateVolumeRequest" => {
                CreateVolume::from_event(value).map(ContainerRequest::Volume)
            }
            "io.edgehog.devicemanager.apps.CreateNetworkRequest" => {
                CreateNetwork::from_event(value).map(ContainerRequest::Network)
            }
            "io.edgehog.devicemanager.apps.CreateDeviceMappingRequest" => {
                CreateDeviceMapping::from_event(value).map(ContainerRequest::DeviceMapping)
            }
            "io.edgehog.devicemanager.apps.CreateDeviceRequest" => {
                CreateDeviceRequest::from_event(value).map(ContainerRequest::DeviceRequest)
            }
            "io.edgehog.devicemanager.apps.CreateFileBindRequest" => {
                CreateFileBind::from_event(value).map(ContainerRequest::FileBind)
            }
            "io.edgehog.devicemanager.apps.CreateEnvFileRequest" => {
                CreateEnvFile::from_event(value).map(ContainerRequest::EnvFile)
            }
            "io.edgehog.devicemanager.apps.CreateContainerRequest" => {
                CreateContainer::from_event(value)
                    .map(|value| ContainerRequest::Container(Box::new(value)))
            }
            "io.edgehog.devicemanager.apps.CreateDeploymentRequest" => {
                CreateDeployment::from_event(value).map(ContainerRequest::Deployment)
            }
            "io.edgehog.devicemanager.apps.DeploymentCommand" => {
                DeploymentCommand::from_event(value).map(ContainerRequest::DeploymentCommand)
            }
            "io.edgehog.devicemanager.apps.DeploymentUpdate" => {
                DeploymentUpdate::from_event(value).map(ContainerRequest::DeploymentUpdate)
            }
            "io.edgehog.devicemanager.apps.VolumeCommand" => {
                VolumeCommand::from_event(value).map(ContainerRequest::VolumeCommand)
            }
            ImagePolicy::INTERFACE => {
                ImagePolicy::from_event(value).map(ContainerRequest::ImagePolicy)
            }
            public_key::INTERFACE => PublicKey::from_event(value).map(ContainerRequest::PublicKey),
            _ => Err(Error::with(
                FromEventError::Interface(
                    astarte_device_sdk::error::InterfaceError::InterfaceNotFound,
                ),
                "unrecognized interface interface",
            )
            .set_ctx(value.interface)),
        }
    }
}

/// Wrapper to convert an [`AstarteData`] to [`Uuid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ReqUuid(pub(crate) Uuid);

impl Display for ReqUuid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Borrow<Uuid> for ReqUuid {
    fn borrow(&self) -> &Uuid {
        &self.0
    }
}

impl Deref for ReqUuid {
    type Target = Uuid;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<&str> for ReqUuid {
    type Error = Error<TypeError>;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Uuid::parse_str(value).map(ReqUuid).wrap_err_with(|error| {
            error!(%error, value, "couldn't parse uuid value");

            Error::with(TypeError::Conversion, "couldn't parse uuid value")
                .set_ctx(value.to_string())
        })
    }
}

impl TryFrom<AstarteData> for ReqUuid {
    type Error = Error<TypeError>;

    fn try_from(value: AstarteData) -> Result<Self, Self::Error> {
        let value = String::try_from(value)?;

        Self::try_from(value.as_str())
    }
}

impl From<ReqUuid> for Uuid {
    fn from(value: ReqUuid) -> Self {
        value.0
    }
}

impl From<&ReqUuid> for Uuid {
    fn from(value: &ReqUuid) -> Self {
        value.0
    }
}

impl From<Uuid> for ReqUuid {
    fn from(value: Uuid) -> Self {
        ReqUuid(value)
    }
}

impl From<ReqUuid> for AstarteData {
    fn from(value: ReqUuid) -> Self {
        AstarteData::String(value.to_string())
    }
}

/// Wrapper to convert an [`AstarteData`] to [`Vec<Uuid>`].
///
/// This is required because we cannot implement [`TryFrom<AstarteData>`] for [`Vec<ReqUuid>`], because
/// of the orphan rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub(crate) struct VecReqUuid(pub(crate) Vec<ReqUuid>);

impl Deref for VecReqUuid {
    type Target = Vec<ReqUuid>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<AstarteData> for VecReqUuid {
    type Error = Error<TypeError>;

    fn try_from(value: AstarteData) -> Result<Self, Self::Error> {
        let value = Vec::<String>::try_from(value)?;

        value
            .iter()
            .map(|v| ReqUuid::try_from(v.as_str()))
            .collect::<Result<Vec<ReqUuid>, Error<TypeError>>>()
            .map(VecReqUuid)
    }
}

/// Optional non empty string
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OptString(Option<String>);

impl TryFrom<AstarteData> for OptString {
    type Error = Error<TypeError>;

    fn try_from(value: AstarteData) -> Result<Self, Self::Error> {
        let value = String::try_from(value)?;

        Ok(Self::from(value))
    }
}

impl From<String> for OptString {
    fn from(value: String) -> Self {
        if value.is_empty() {
            OptString(None)
        } else {
            OptString(Some(value))
        }
    }
}

impl<'a> From<&'a str> for OptString {
    fn from(value: &'a str) -> Self {
        Self::from(value.to_string())
    }
}

impl From<OptString> for Option<String> {
    fn from(value: OptString) -> Self {
        value.0
    }
}

impl From<OptString> for Option<Cow<'static, str>> {
    fn from(value: OptString) -> Self {
        value.0.map(Cow::Owned)
    }
}

impl From<OptString> for AstarteData {
    fn from(value: OptString) -> Self {
        AstarteData::String(value.0.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use image::tests::create_image_request_event;
    use network::tests::create_network_request_event;
    use pretty_assertions::assert_eq;

    use crate::requests::ContainerRequest;
    use crate::requests::env_file::tests::{create_env_file_event, create_env_file_req};
    use crate::requests::file_bind::tests::{create_file_bind_event, create_file_bind_req};
    use crate::requests::image::tests::create_image_req;
    use crate::requests::network::tests::create_network_req;

    #[test]
    fn from_event_image() {
        let deployment_id = Uuid::new_v4();

        let expected = create_image_req(deployment_id);
        let event = create_image_request_event(&expected);

        let request = ContainerRequest::from_event(event).unwrap();

        assert_eq!(request, ContainerRequest::Image(expected));
    }

    #[test]
    fn from_event_network() {
        let deployment_id = Uuid::new_v4();

        let expect = create_network_req(deployment_id);
        let event = create_network_request_event(&expect);

        let request = ContainerRequest::from_event(event).unwrap();

        assert_eq!(request, ContainerRequest::Network(expect));
    }

    #[test]
    fn from_event_file_bind() {
        let deployment_id = Uuid::new_v4();

        let expect = create_file_bind_req(deployment_id);
        let event = create_file_bind_event(&expect);

        let request = ContainerRequest::from_event(event).unwrap();

        assert_eq!(request, ContainerRequest::FileBind(expect));
    }

    #[test]
    fn from_event_env_file() {
        let deployment_id = Uuid::new_v4();

        let expect = create_env_file_req(deployment_id);
        let event = create_env_file_event(&expect);

        let request = ContainerRequest::from_event(event).unwrap();

        assert_eq!(request, ContainerRequest::EnvFile(expect));
    }

    #[test]
    fn from_event_image_policy() {
        let id = image_policy::tests::registry_id_for("docker.io");
        let event =
            image_policy::tests::image_policy_event(&format!("/policy/{id}/type"), Some("Reject"));
        let expect = ImagePolicy::from_event(event.clone()).unwrap();

        let request = ContainerRequest::from_event(event).unwrap();

        assert_eq!(request, ContainerRequest::ImagePolicy(expect));
    }

    #[test]
    fn from_event_public_key() {
        let raw = vec![0x30, 0x82];
        let id = public_key::tests::key_id_for(&raw);
        let event = public_key::tests::public_key_event(&format!("/image/signing/{id}"), Some(raw));
        let expect = PublicKey::from_event(event.clone()).unwrap();

        let request = ContainerRequest::from_event(event).unwrap();

        assert_eq!(request, ContainerRequest::PublicKey(expect));
    }

    #[test]
    fn optional_string() {
        let cases = [
            ("", OptString(None)),
            ("some", OptString(Some("some".to_string()))),
        ];

        for (case, exp) in cases {
            let res = OptString::try_from(AstarteData::from(case)).unwrap();

            assert_eq!(res, exp);
        }
    }
}
