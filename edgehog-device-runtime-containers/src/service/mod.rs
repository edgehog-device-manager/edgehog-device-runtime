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

//! Service to receive and handle the Astarte events.

use std::fmt::{Debug, Display};

use astarte_device_sdk::{astarte_device_error::Error, event::FromEventError};
use edgehog_store::{conversions::SqlUuid, models::containers::deployment::DeploymentStatus};
use tokio::sync::mpsc;
use tracing::{debug, error, info, instrument, warn};
use uuid::Uuid;

use crate::{
    Docker,
    error::DockerError,
    events::deployment::{DeploymentEvent, EventStatus},
    properties::{
        AvailableProp, Client, deployment::AvailableDeployment,
        device_mapping::AvailableDeviceMapping, device_request::AvailableDeviceRequest,
    },
    requests::{
        ReqError,
        deployment::{CommandValue, DeploymentCommand, DeploymentUpdate},
    },
    resource::{
        Context, Create, Resource, ResourceError, State, container::ContainerResource,
        deployment::Deployment, device_mapping::DeviceMappingResource,
        device_request::DeviceRequestResource, image::ImageResource, network::NetworkResource,
        volume::VolumeResource,
    },
    store::{StateStore, StoreError},
};

use self::events::ContainerEvent;

pub mod events;

type Result<T> = std::result::Result<T, ServiceError>;

/// Error from the [`Service`].
#[non_exhaustive]
#[derive(Debug, displaydoc::Display, thiserror::Error)]
pub enum ServiceError {
    /// error converting event
    FromEvent(#[from] Error<FromEventError>),
    /// docker operation failed
    Docker(#[source] DockerError),
    /// couldn't send data to Astarte
    Astarte(#[from] astarte_device_sdk::error::AstarteError),
    /// couldn't process request
    Request(#[from] ReqError),
    /// store operation failed
    Store(#[from] StoreError),
    /// couldn't complete operation on a resource
    Resource(#[from] ResourceError),
}

impl<T> From<T> for ServiceError
where
    T: Into<DockerError>,
{
    fn from(value: T) -> Self {
        ServiceError::Docker(value.into())
    }
}

/// Manages the state of the Nodes.
///
/// It handles the events received from Astarte, storing and updating the new container resources
/// and commands that are received by the Runtime.
#[derive(Debug)]
pub struct Service<D> {
    client: Docker,
    device: D,
    /// Queue of events received from Astarte.
    events: mpsc::UnboundedReceiver<ContainerEvent>,
    store: StateStore,
}

impl<D> Service<D> {
    /// Create a new service
    #[doc(hidden)]
    #[must_use]
    pub fn new(
        client: Docker,
        device: D,
        events: mpsc::UnboundedReceiver<ContainerEvent>,
        store: StateStore,
    ) -> Self {
        Self {
            client,
            device,
            events,
            store,
        }
    }

    fn context(&mut self, id: impl Into<Uuid>) -> Context<'_, D> {
        Context {
            id: id.into(),
            store: &mut self.store,
            device: &mut self.device,
            client: &mut self.client,
        }
    }

    /// Initialize the service, it will load all the already stored properties
    #[instrument(skip_all)]
    pub async fn init(&mut self) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        self.publish_received().await?;

        // Delete and stop must be before the start to ensure the ports and other resources are
        // freed before starting the containers.
        self.init_delete_deployments().await?;
        self.init_stop_deployments().await?;
        self.init_start_deployments().await?;

        info!("init completed");

        Ok(())
    }

    #[instrument(skip_all)]
    async fn publish_received(&mut self) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        for id in self.store.load_images_to_publish().await? {
            let mut context = self.context(id);

            ImageResource::publish(&mut context).await?;
        }

        for id in self.store.load_volumes_to_publish().await? {
            let mut context = self.context(id);

            VolumeResource::publish(&mut context).await?;
        }

        for id in self.store.load_networks_to_publish().await? {
            let mut context = self.context(id);

            NetworkResource::publish(&mut context).await?;
        }

        for id in self.store.load_device_mappings_to_publish().await? {
            let mut context = self.context(id);

            DeviceMappingResource::publish(&mut context).await?;
        }

        for id in self.store.load_device_requests_to_publish().await? {
            let mut context = self.context(id);

            DeviceRequestResource::publish(&mut context).await?;
        }

        for id in self.store.load_containers_to_publish().await? {
            let mut context = self.context(id);

            ContainerResource::publish(&mut context).await?;
        }

        for id in self
            .store
            .load_deployments_in(DeploymentStatus::Received)
            .await?
        {
            Deployment::publish(&mut self.context(id)).await?;
        }

        Ok(())
    }

    #[instrument(skip_all)]
    async fn init_start_deployments(&mut self) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        for id in self
            .store
            .load_deployments_in(DeploymentStatus::Started)
            .await?
        {
            self.start(*id).await;
        }

        Ok(())
    }

    #[instrument(skip_all)]
    async fn init_stop_deployments(&mut self) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        for id in self
            .store
            .load_deployments_in(DeploymentStatus::Stopped)
            .await?
        {
            self.stop(*id).await;
        }

        Ok(())
    }

    #[instrument(skip_all)]
    async fn init_delete_deployments(&mut self) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        for id in self
            .store
            .load_deployments_in(DeploymentStatus::Deleted)
            .await?
        {
            self.delete(*id).await;
        }

        Ok(())
    }

    /// Blocking call that will handle the events from Astarte and the containers.
    #[instrument(skip_all)]
    pub async fn handle_events(&mut self)
    where
        D: Client + Send + Sync + 'static,
    {
        while let Some(event) = self.events.recv().await {
            self.on_event(event).await;
        }

        info!("event receiver disconnected");
    }

    #[instrument(skip_all)]
    async fn on_event(&mut self, event: ContainerEvent)
    where
        D: Client + Send + Sync + 'static,
    {
        match event {
            ContainerEvent::Resource {
                resource,
                deployment,
            } => {
                self.resource_req(resource, deployment).await;
            }
            ContainerEvent::DeploymentCmd(DeploymentCommand {
                id,
                command: CommandValue::Start,
            }) => {
                self.start(id).await;
            }
            ContainerEvent::DeploymentCmd(DeploymentCommand {
                id,
                command: CommandValue::Stop,
            }) => {
                self.stop(id).await;
            }
            ContainerEvent::DeploymentCmd(DeploymentCommand {
                id,
                command: CommandValue::Delete,
            }) => {
                self.delete(id).await;
            }
            ContainerEvent::DeploymentUpdate(from_to) => {
                self.update(from_to).await;
            }
            ContainerEvent::Refresh(id) => {
                self.refresh(id).await;
            }
        }
    }

    #[instrument(skip_all, fields(%id))]
    async fn resource_req(&mut self, id: Id, deployment_id: Uuid)
    where
        D: Client + Send + Sync + 'static,
    {
        let res = match id.resource_type() {
            ResourceType::Image => ImageResource::publish(&mut self.context(*id.uuid())).await,
            ResourceType::Volume => VolumeResource::publish(&mut self.context(*id.uuid())).await,
            ResourceType::Network => NetworkResource::publish(&mut self.context(*id.uuid())).await,
            ResourceType::DeviceMapping => {
                DeviceMappingResource::publish(&mut self.context(*id.uuid())).await
            }
            ResourceType::DeviceRequest => {
                DeviceRequestResource::publish(&mut self.context(*id.uuid())).await
            }
            ResourceType::Container => {
                ContainerResource::publish(&mut self.context(*id.uuid())).await
            }
            ResourceType::Deployment => Deployment::publish(&mut self.context(*id.uuid())).await,
        };

        if let Err(err) = res {
            let error = eyre::Report::new(err);
            error!(error = format!("{:#}", error), "failed to create resource");

            DeploymentEvent::with_error(EventStatus::Error, error.as_ref())
                .send(&deployment_id, &mut self.device)
                .await;
        }
    }

    /// Will start a Deployment
    #[instrument(skip(self))]
    pub async fn start(&mut self, id: Uuid)
    where
        D: Client + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentInit);

        let deployment = match self.store.find_complete_deployment(id).await {
            Ok(Some(deployment)) => deployment,
            Ok(None) => {
                error!("{id} not found");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

                DeploymentEvent::with_message(EventStatus::Error, format!("{id} not found"))
                    .send(&id, &mut self.device)
                    .await;

                return;
            }
            Err(err) => {
                let error = eyre::Report::new(err);

                error!(error = format!("{:#}", error), "couldn't start deployment");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

                DeploymentEvent::with_error(EventStatus::Error, error.as_ref())
                    .send(&id, &mut self.device)
                    .await;

                return;
            }
        };

        info!("starting deployment");

        DeploymentEvent::with_message(EventStatus::Starting, "")
            .send(&id, &mut self.device)
            .await;

        if let Err(err) = self.start_deployment(id, deployment).await {
            let error = eyre::Report::new(err);

            error!(error = format!("{:#}", error), "couldn't start deployment");

            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStartFail);
            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

            DeploymentEvent::with_error(EventStatus::Error, error.as_ref())
                .send(&id, &mut self.device)
                .await;

            return;
        }

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentOk);

        DeploymentEvent::with_message(EventStatus::Started, "")
            .send(&id, &mut self.device)
            .await;

        info!("deployment started");
    }

    async fn start_deployment(&mut self, deployment_id: Uuid, deployment: Deployment) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStartInit);

        for id in deployment.images {
            ImageResource::up(self.context(id)).await?;
        }

        for id in deployment.volumes {
            VolumeResource::up(self.context(id)).await?;
        }

        for id in deployment.networks {
            NetworkResource::up(self.context(id)).await?;
        }

        for id in deployment.containers.values().copied() {
            let mut container = ContainerResource::up(self.context(id)).await?;

            container.start(self.context(id)).await?;
        }

        AvailableDeployment::new(&deployment_id)
            .send(
                &mut self.device,
                crate::properties::deployment::DeploymentStatus::Started,
            )
            .await
            .map_err(ResourceError::Property)?;

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStartOk);

        Ok(())
    }

    /// Will stop an application
    #[instrument(skip(self))]
    pub async fn stop(&mut self, id: Uuid)
    where
        D: Client + Send + Sync + 'static,
    {
        let containers = match self.store.load_deployment_containers(id).await {
            Ok(Some(containers)) => containers,
            Ok(None) => {
                error!("{id} not found");

                DeploymentEvent::with_message(EventStatus::Error, format!("{id} not found"))
                    .send(&id, &mut self.device)
                    .await;

                return;
            }
            Err(err) => {
                let error = eyre::Report::new(err);

                error!(error = format!("{:#}", error), "couldn't start deployment");

                DeploymentEvent::with_error(EventStatus::Error, error.as_ref())
                    .send(&id, &mut self.device)
                    .await;

                return;
            }
        };

        info!("stopping deployment");

        DeploymentEvent::with_message(EventStatus::Stopping, "")
            .send(&id, &mut self.device)
            .await;

        if let Err(err) = self.stop_deployment(id, &containers).await {
            let error = eyre::Report::new(err);

            error!(error = format!("{:#}", error), "couldn't stop deployment");

            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStopFail);

            DeploymentEvent::with_error(EventStatus::Error, error.as_ref())
                .send(&id, &mut self.device)
                .await;

            return;
        }

        DeploymentEvent::with_message(EventStatus::Stopped, "")
            .send(&id, &mut self.device)
            .await;

        info!("deployment stopped");
    }

    #[instrument(skip(self, containers))]
    async fn stop_deployment(&mut self, deployment: Uuid, containers: &[SqlUuid]) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStopInit);

        for id in containers {
            debug!(%id, "stopping container");

            let mut ctx = self.context(*id);
            let (state, mut container) =
                ContainerResource::fetch(&mut ctx).await.and_then(|opt| {
                    opt.ok_or(ResourceError::Missing {
                        id: ctx.id,
                        resource: "container",
                    })
                })?;

            match state {
                State::Missing => {
                    warn!(%id, "container already missing, cannot stop");

                    continue;
                }
                State::Created => {}
            }

            container.stop(ctx).await?;
        }

        AvailableDeployment::new(&deployment)
            .send(
                &mut self.device,
                crate::properties::deployment::DeploymentStatus::Stopped,
            )
            .await
            .map_err(ResourceError::from)?;

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStopOk);

        Ok(())
    }

    /// Will delete an application
    #[instrument(skip(self))]
    pub async fn delete(&mut self, id: Uuid)
    where
        D: Client + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentInit);

        let deployment = match self.store.find_deployment_for_delete(id).await {
            Ok(Some(deployment)) => deployment,
            Ok(None) => {
                error!("{id} not found");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentFail);

                DeploymentEvent::with_message(EventStatus::Error, format!("{id} not found"))
                    .send(&id, &mut self.device)
                    .await;

                return;
            }
            Err(err) => {
                let error = eyre::Report::new(err);

                error!(error = format!("{:#}", error), "couldn't delete deployment");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentFail);

                DeploymentEvent::with_error(EventStatus::Error, error.as_ref())
                    .send(&id, &mut self.device)
                    .await;

                return;
            }
        };

        info!("deleting deployment");

        DeploymentEvent::with_message(EventStatus::Deleting, "")
            .send(&id, &mut self.device)
            .await;

        if let Err(err) = self.delete_deployment(id, deployment).await {
            let error = eyre::Report::new(err);

            error!(error = format!("{:#}", error), "couldn't delete deployment");

            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentFail);

            DeploymentEvent::with_error(EventStatus::Error, error.as_ref())
                .send(&id, &mut self.device)
                .await;

            return;
        }

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentOk);

        info!("deployment deleted");
    }

    async fn delete_deployment(&mut self, deployment_id: Uuid, deployment: Deployment) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        // Delete the deployments in reverse order
        for id in deployment.containers.values().rev().copied() {
            ContainerResource::down(self.context(id)).await?;
        }

        for id in deployment.volumes {
            VolumeResource::down(self.context(id)).await?;
        }

        for id in deployment.networks {
            NetworkResource::down(self.context(id)).await?;
        }

        for id in deployment.images {
            ImageResource::down(self.context(id)).await?;
        }

        for id in deployment.device_mappings {
            AvailableDeviceMapping::new(&id)
                .unset(&mut self.device)
                .await
                .map_err(ResourceError::from)?;

            self.store.delete_device_mapping(id).await?;
        }

        for id in deployment.device_requests {
            AvailableDeviceRequest::new(&id)
                .unset(&mut self.device)
                .await
                .map_err(ResourceError::from)?;

            self.store.delete_device_request(id).await?;
        }

        AvailableDeployment::new(&deployment_id)
            .unset(&mut self.device)
            .await
            .map_err(ResourceError::from)?;

        self.store.delete_deployment(deployment_id).await?;

        Ok(())
    }

    /// Will update an application between deployments
    #[instrument(skip(self))]
    pub async fn update(&mut self, bundle: DeploymentUpdate)
    where
        D: Client + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentInit);

        let from_deployment = match self
            .store
            .load_deployment_containers_update_from(bundle)
            .await
        {
            Ok(Some(deployment)) => deployment,
            Ok(None) => {
                let msg = format!("{} not found", bundle.from);
                error!("{msg}");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

                DeploymentEvent::with_message(EventStatus::Error, msg)
                    .send(&bundle.from, &mut self.device)
                    .await;

                return;
            }
            Err(err) => {
                let err = eyre::Report::new(err);

                error!(error = format!("{:#}", err), "couldn't update deployment");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

                DeploymentEvent::with_error(EventStatus::Error, err.as_ref())
                    .send(&bundle.from, &mut self.device)
                    .await;

                return;
            }
        };

        let to_deployment = match self.store.find_complete_deployment(bundle.to).await {
            Ok(Some(deployment)) => deployment,
            Ok(None) => {
                let msg = format!("{} not found", bundle.to);
                error!("{msg}");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

                DeploymentEvent::with_message(EventStatus::Error, msg)
                    .send(&bundle.to, &mut self.device)
                    .await;

                return;
            }
            Err(err) => {
                let err = eyre::Report::new(err);

                error!(error = format!("{:#}", err), "couldn't update deployment");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

                DeploymentEvent::with_error(EventStatus::Error, err.as_ref())
                    .send(&bundle.to, &mut self.device)
                    .await;

                return;
            }
        };

        info!("updating deployment");

        DeploymentEvent::with_message(EventStatus::Updating, "")
            .send(&bundle.from, &mut self.device)
            .await;

        // TODO: consider if it's necessary a retry logic
        if let Err(err) = self
            .update_deployment(bundle, &from_deployment, to_deployment)
            .await
        {
            let err = eyre::Report::new(err);

            error!(error = format!("{:#}", err), "couldn't update deployment");

            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

            DeploymentEvent::with_error(EventStatus::Error, err.as_ref())
                .send(&bundle.from, &mut self.device)
                .await;

            // Start the old deployment on error
            if let Err(error) = self.restart_failed(bundle.from, &from_deployment).await {
                error!(%error, "couldn't restart deployment after failed update")
            }

            return;
        }

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentOk);

        info!("deployment updated");
    }

    async fn update_deployment(
        &mut self,
        bundle: DeploymentUpdate,
        to_stop: &[SqlUuid],
        to_start: Deployment,
    ) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        self.stop_deployment(bundle.from, to_stop)
            .await
            .inspect_err(|_| {
                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStartFail)
            })?;

        self.start_deployment(bundle.to, to_start)
            .await
            .inspect_err(|_| {
                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStartFail)
            })?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn refresh(&mut self, id: Id)
    where
        D: Client + Send + Sync + 'static,
    {
        let mut ctx = self.context(*id.uuid());
        let res = match id.resource_type() {
            ResourceType::Image => ImageResource::refresh(&mut ctx).await,
            ResourceType::Volume => VolumeResource::refresh(&mut ctx).await,
            ResourceType::Network => NetworkResource::refresh(&mut ctx).await,
            ResourceType::Container => ContainerResource::refresh(&mut ctx).await,
            ResourceType::Deployment
            | ResourceType::DeviceMapping
            | ResourceType::DeviceRequest => {
                debug!("nothing to refresh");

                return;
            }
        };

        if let Err(err) = res {
            error!(
                error = format!("{:#}", eyre::Report::new(err)),
                "couldn't refresh resource status"
            );
        }
    }

    #[instrument(skip_all)]
    async fn restart_failed(&mut self, deployment: Uuid, to_restart: &[SqlUuid]) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        for id in to_restart {
            debug!(%id, "restarting container");

            let mut ctx = self.context(*id);
            let (state, mut container) =
                ContainerResource::fetch(&mut ctx).await.and_then(|opt| {
                    opt.ok_or(ResourceError::Missing {
                        id: ctx.id,
                        resource: "container",
                    })
                })?;

            match state {
                State::Missing => {
                    warn!(%id, "container missing, cannot restart");

                    continue;
                }
                State::Created => {}
            }

            container.start(ctx).await?;
        }

        AvailableDeployment::new(&deployment)
            .send(
                &mut self.device,
                crate::properties::deployment::DeploymentStatus::Started,
            )
            .await
            .map_err(ResourceError::from)?;

        Ok(())
    }
}

/// Id of the nodes in the Service graph
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id {
    rt: ResourceType,
    id: Uuid,
}

impl Id {
    /// Create a new ID
    pub fn new(rt: ResourceType, id: Uuid) -> Self {
        Self { rt, id }
    }

    pub(crate) fn uuid(&self) -> &Uuid {
        &self.id
    }

    fn resource_type(&self) -> ResourceType {
        self.rt
    }
}

impl Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.rt, self.id)
    }
}

/// Type of the container resource [`Id`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceType {
    /// Image resource.
    Image,
    /// Volume resource.
    Volume,
    /// Network resource.
    Network,
    /// Device mapping resource.
    DeviceMapping,
    /// Device request resource.
    DeviceRequest,
    /// Container resource.
    Container,
    /// Deployment resource.
    Deployment,
}

impl Display for ResourceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResourceType::Image => write!(f, "Image"),
            ResourceType::Volume => write!(f, "Volume"),
            ResourceType::Network => write!(f, "Network"),
            ResourceType::DeviceMapping => write!(f, "DeviceMapping"),
            ResourceType::DeviceRequest => write!(f, "DeviceRequest"),
            ResourceType::Container => write!(f, "Container"),
            ResourceType::Deployment => write!(f, "Deployment"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::vec;

    use astarte_device_sdk::aggregate::AstarteObject;
    use astarte_device_sdk::pairing::api::PairingApi;
    use astarte_device_sdk::store::SqliteStore;
    use astarte_device_sdk::transport::mqtt::Mqtt;
    use astarte_device_sdk::{AstarteData, FromEvent};
    use astarte_device_sdk_mock::MockDeviceClient;
    use astarte_device_sdk_mock::mockall::Sequence;
    use bollard::query_parameters::CreateImageOptions;
    use edgehog_store::db;
    use mockall::predicate;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use crate::container::{
        Binding, Container, ContainerId, DeviceMapping, DeviceRequest, PortBindingMap,
    };
    use crate::image::Image;
    use crate::network::{Network, NetworkId};
    use crate::properties::container::ContainerStatus;
    use crate::properties::deployment::DeploymentStatus;
    use crate::requests::ContainerRequest;
    use crate::requests::container::RestartPolicy;
    use crate::requests::container::tests::create_container_request_event;
    use crate::requests::deployment::tests::create_deployment_request_event;
    use crate::requests::device_mapping::tests::create_device_mapping_request_event;
    use crate::requests::device_request::tests::create_device_request_event;
    use crate::requests::image::tests::create_image_request_event;
    use crate::requests::network::tests::create_network_request_event;
    use crate::requests::volume::tests::create_volume_request_event;
    use crate::tests::not_found_response;
    use crate::volume::{Volume, VolumeId};
    use crate::{docker, docker_mock};

    use super::events::ServiceHandle;
    use super::*;

    async fn mock_service(
        tempdir: &TempDir,
        client: Docker,
        device: MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
    ) -> (
        Service<MockDeviceClient<Mqtt<SqliteStore, PairingApi>>>,
        ServiceHandle<MockDeviceClient<Mqtt<SqliteStore, PairingApi>>>,
    ) {
        let db_file = tempdir.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let handle = ServiceHandle::new(device.clone(), store.clone(), tx);
        let service = Service::new(client, device, rx, store);

        (service, handle)
    }

    fn expect_image(
        id: Uuid,
        reference: &str,
        seq: &mut Sequence,
        device: &mut MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        client: &mut Docker,
    ) {
        let image_path = format!("/{id}/pulled");
        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImages"),
                predicate::eq(image_path.clone()),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_inspect_image()
            .once()
            .in_sequence(seq)
            .with(predicate::eq(reference.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImages"),
                predicate::eq(image_path),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));
    }

    fn expect_volume(
        id: Uuid,
        seq: &mut Sequence,
        device: &mut MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        client: &mut Docker,
    ) {
        let endpoint = format!("/{id}/created");
        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(endpoint.clone()),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_inspect_volume()
            .once()
            .in_sequence(seq)
            .with(predicate::eq(id.to_string()))
            .returning(|_| Err(not_found_response()));

        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(endpoint),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));
    }

    fn expect_network(
        id: Uuid,
        seq: &mut Sequence,
        device: &mut MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        client: &mut Docker,
    ) {
        let endpoint = format!("/{id}/created");
        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(endpoint.clone()),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_inspect_network()
            .once()
            .in_sequence(seq)
            .with(predicate::eq(id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(endpoint),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));
    }

    fn expect_container(
        id: Uuid,
        device_mapping_id: Uuid,
        seq: &mut Sequence,
        device: &mut MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        client: &mut Docker,
        device_request_id: Uuid,
    ) {
        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeviceMappings"),
                predicate::eq(format!("/{device_mapping_id}/present")),
                predicate::eq(AstarteData::Boolean(true)),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeviceRequests"),
                predicate::eq(format!("/{device_request_id}/present")),
                predicate::eq(AstarteData::Boolean(true)),
            )
            .returning(|_, _, _| Ok(()));

        let endpoint = format!("/{id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableContainers"),
                predicate::eq(endpoint.clone()),
                predicate::eq(AstarteData::from("Received")),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_inspect_container()
            .once()
            .in_sequence(seq)
            .with(predicate::eq(id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));
        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableContainers"),
                predicate::eq(endpoint),
                predicate::eq(AstarteData::from("Received")),
            )
            .returning(|_, _, _| Ok(()));
    }

    #[tokio::test]
    async fn should_add_an_image() {
        let tmpdir = TempDir::new().unwrap();

        let id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let reference = "docker.io/nginx:stable-alpine-slim";

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        expect_image(id, reference, &mut seq, &mut device, &mut client);

        let (mut service, mut handle) = mock_service(&tmpdir, client, device).await;

        let create_image_req = create_image_request_event(id, deployment_id, reference, "");

        let req = ContainerRequest::from_event(create_image_req).unwrap();

        handle.on_event(req).await.unwrap();

        let event = service.events.recv().await.unwrap();
        service.on_event(event).await;

        let resource = service.store.find_image(id).await.unwrap().unwrap();

        let exp = Image::new(None, reference.to_string(), None);

        assert_eq!(resource.image, exp);
    }

    #[tokio::test]
    async fn should_add_a_volume() {
        let tempdir = TempDir::new().unwrap();

        let id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        expect_volume(id, &mut seq, &mut device, &mut client);

        let (mut service, mut handle) = mock_service(&tempdir, client, device).await;

        let create_volume_req =
            create_volume_request_event(id, deployment_id, "local", &["foo=bar", "some="]);

        let req = ContainerRequest::from_event(create_volume_req).unwrap();

        handle.on_event(req).await.unwrap();
        let event = service.events.recv().await.unwrap();
        service.on_event(event).await;

        let resource = service.store.find_volume(id).await.unwrap().unwrap();

        let exp = Volume {
            id: VolumeId::new(id),
            driver: "local".to_string(),
            driver_opts: HashMap::from([
                ("foo".to_string(), "bar".to_string()),
                ("some".to_string(), "".to_string()),
            ]),
        };

        assert_eq!(resource.volume, exp);
    }

    #[tokio::test]
    async fn should_add_a_network() {
        let tempdir = TempDir::new().unwrap();

        let id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        expect_network(id, &mut seq, &mut device, &mut client);

        let (mut service, mut handle) = mock_service(&tempdir, client, device).await;

        let create_network_req = create_network_request_event(id, deployment_id, "bridged", &[]);

        let req = ContainerRequest::from_event(create_network_req).unwrap();

        handle.on_event(req).await.unwrap();

        let event = service.events.recv().await.unwrap();
        service.on_event(event).await;

        let resource = service.store.find_network(id).await.unwrap().unwrap();

        let exp = Network {
            id: NetworkId::new(None, id),
            driver: "bridged".to_string(),
            internal: false,
            enable_ipv6: false,
            driver_opts: HashMap::new(),
        };

        assert_eq!(resource.network, exp);
    }

    #[tokio::test]
    async fn should_add_a_container() {
        let tempdir = TempDir::new().unwrap();

        let id = Uuid::new_v4();
        let image_id = Uuid::new_v4();
        let network_id = Uuid::new_v4();
        let device_mapping_id = Uuid::new_v4();
        let device_request_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();

        let reference = "docker.io/nginx:stable-alpine-slim";

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        expect_image(image_id, reference, &mut seq, &mut device, &mut client);
        expect_network(network_id, &mut seq, &mut device, &mut client);
        expect_container(
            id,
            device_mapping_id,
            &mut seq,
            &mut device,
            &mut client,
            device_request_id,
        );

        let (mut service, mut handle) = mock_service(&tempdir, client, device).await;

        // image
        let create_image_req = create_image_request_event(image_id, deployment_id, reference, "");

        let req = ContainerRequest::from_event(create_image_req).unwrap();
        handle.on_event(req).await.unwrap();
        let event = service.events.recv().await.unwrap();
        service.on_event(event).await;

        // Network
        let create_network_req =
            create_network_request_event(network_id, deployment_id, "bridged", &[]);
        let req = ContainerRequest::from_event(create_network_req).unwrap();
        handle.on_event(req).await.unwrap();
        let event = service.events.recv().await.unwrap();
        service.on_event(event).await;

        // Device mapping
        let create_device_mapping_req = create_device_mapping_request_event(
            device_mapping_id,
            deployment_id,
            "/dev/tty12",
            "/dev/tty12",
        );
        let req = ContainerRequest::from_event(create_device_mapping_req).unwrap();
        handle.on_event(req).await.unwrap();
        let event = service.events.recv().await.unwrap();
        service.on_event(event).await;

        // Device request
        let create_device_request_req =
            create_device_request_event(device_request_id, deployment_id);
        let req = ContainerRequest::from_event(create_device_request_req).unwrap();
        handle.on_event(req).await.unwrap();
        let event = service.events.recv().await.unwrap();
        service.on_event(event).await;

        // Container
        let create_container_req = create_container_request_event(
            id,
            deployment_id,
            image_id,
            "image",
            &[network_id],
            &[device_mapping_id.to_string()],
            &[device_request_id.to_string()],
        );

        let req = ContainerRequest::from_event(create_container_req).unwrap();

        handle.on_event(req).await.unwrap();

        let event = service.events.recv().await.unwrap();
        service.on_event(event).await;

        let resource = service.store.find_container(id).await.unwrap().unwrap();

        let exp = Container {
            id: ContainerId::new(None, id),
            image: "docker.io/nginx:stable-alpine-slim".to_string(),
            network_mode: "bridge".to_string(),
            networks: vec![network_id.to_string()],
            hostname: Some("hostname".to_string()),
            restart_policy: RestartPolicy::No,
            env: vec!["env".to_string()],
            binds: vec!["binds".to_string()],
            port_bindings: PortBindingMap(HashMap::from_iter([(
                "80/tcp".to_string(),
                vec![Binding {
                    host_ip: None,
                    host_port: Some(80),
                }],
            )])),
            extra_hosts: vec!["host.docker.internal:host-gateway".to_string()],
            cap_add: vec!["CAP_CHOWN".to_string()],
            cap_drop: vec!["CAP_KILL".to_string()],
            device_mappings: vec![DeviceMapping {
                path_on_host: "/dev/tty12".to_string(),
                path_in_container: "/dev/tty12".to_string(),
                cgroup_permissions: Some("msv".to_string()),
            }],
            device_requests: vec![DeviceRequest {
                driver: Some("nvidia".to_string()),
                count: -1,
                device_ids: ["0", "1", "GPU-fef8089b-4820-abfc-e83e-94318197576e"]
                    .map(str::to_string)
                    .to_vec(),
                capabilities: vec![["compute", "gpu", "nvidia"].map(str::to_string).to_vec()],
                options: HashMap::from_iter(
                    [("property1", "string"), ("property2", "string")]
                        .map(|(k, v)| (k.to_string(), v.to_string())),
                ),
            }],
            privileged: false,
            cpu_period: Some(1000),
            cpu_quota: Some(100),
            cpu_realtime_period: Some(1000),
            cpu_realtime_runtime: Some(100),
            memory: Some(4096),
            memory_reservation: Some(1024),
            memory_swap: Some(8192),
            memory_swappiness: Some(50),
            volume_driver: Some("local".to_string()),
            read_only_rootfs: true,
            storage_opt: HashMap::from_iter([("size".to_string(), "1024k".to_string())]),
        };

        assert_eq!(resource, exp);
    }

    #[tokio::test]
    async fn should_start_deployment() {
        let tempdir = TempDir::new().unwrap();

        let image_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();

        let reference = "docker.io/nginx:stable-alpine-slim";

        let client = docker_mock!(docker::Client::connect_with_local_defaults().unwrap(), {
            use self::docker::tests::not_found_response;
            use futures::StreamExt;

            let mut mock = docker::Client::new();
            let mut seq = mockall::Sequence::new();

            mock.expect_inspect_image()
                .with(predicate::eq(reference), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _| Err(not_found_response()));

            let container_name = container_id.to_string();
            mock.expect_inspect_container()
                .times(1)
                .in_sequence(&mut seq)
                .with(predicate::eq(container_name.clone()), predicate::always())
                .returning(|_, _| Err(docker::tests::not_found_response()));

            mock.expect_inspect_image()
                .with(predicate::eq(reference), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _| Err(not_found_response()));

            mock.expect_create_image()
                .with(
                    predicate::eq(Some(CreateImageOptions {
                        from_image: Some(reference.to_string()),
                        ..Default::default()
                    })),
                    predicate::always(),
                    predicate::eq(None),
                )
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _, _| futures::stream::empty().boxed());

            mock.expect_inspect_image()
                .with(predicate::eq(reference), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_,_| {
                    Ok(bollard::models::ImageInspect {
                    id: Some(
                        "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a".to_string(),
                    ),
                    ..Default::default()
                })
                });

            mock.expect_inspect_container()
                .times(1)
                .in_sequence(&mut seq)
                .with(predicate::eq(container_name), predicate::always())
                .returning(|_, _| Err(docker::tests::not_found_response()));

            let name_exp = container_id.to_string();
            mock.expect_create_container()
                .withf(move |option, config| {
                    option
                        .as_ref()
                        .and_then(|opt| opt.name.as_ref())
                        .is_some_and(|name| *name == name_exp)
                        && config
                            .image
                            .as_ref()
                            .is_some_and(|image| image == reference)
                })
                .once()
                .in_sequence(&mut seq)
                .returning(move |_, _| {
                    Ok(bollard::models::ContainerCreateResponse {
                        id: "container_id".to_string(),
                        warnings: Vec::new(),
                    })
                });

            mock.expect_start_container()
                .withf(move |id, _| id == "container_id")
                .once()
                .in_sequence(&mut seq)
                .returning(move |_, _| Ok(bollard::container::StartContainerResult::Started));

            mock
        });
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        let image_path = format!("/{image_id}/pulled");
        device
            .expect_set_property()
            .times(2)
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImages"),
                predicate::eq(image_path),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));

        let endpoint = format!("/{container_id}/status");
        device
            .expect_set_property()
            .times(2)
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableContainers"),
                predicate::eq(endpoint),
                predicate::eq(AstarteData::from("Received")),
            )
            .returning(|_, _, _| Ok(()));

        let endpoint = format!("/{deployment_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(endpoint),
                predicate::eq(AstarteData::String("Stopped".to_string())),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.DeploymentEvent"),
                predicate::eq(format!("/{deployment_id}")),
                predicate::eq(AstarteObject::from_iter([
                    ("status".to_string(), AstarteData::from("Starting")),
                    ("message".to_string(), AstarteData::from("")),
                    (
                        "addInfo".to_string(),
                        AstarteData::from(Vec::<String>::new()),
                    ),
                ])),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        let image_path = format!("/{image_id}/pulled");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImages"),
                predicate::eq(image_path),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));

        let image_path = format!("/{image_id}/pulled");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImages"),
                predicate::eq(image_path),
                predicate::eq(AstarteData::Boolean(true)),
            )
            .returning(|_, _, _| Ok(()));

        let endpoint = format!("/{container_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableContainers"),
                predicate::eq(endpoint.clone()),
                predicate::eq(AstarteData::from("Received")),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableContainers"),
                predicate::eq(endpoint.clone()),
                predicate::eq(AstarteData::String(ContainerStatus::Created.to_string())),
            )
            .returning(|_, _, _| Ok(()));

        let endpoint = format!("/{container_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, value| {
                interface == "io.edgehog.devicemanager.apps.AvailableContainers"
                    && path == endpoint
                    && *value == ContainerStatus::Running.to_string()
            })
            .returning(|_, _, _| Ok(()));

        let endpoint = format!("/{deployment_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, value| {
                interface == "io.edgehog.devicemanager.apps.AvailableDeployments"
                    && path == endpoint
                    && *value == DeploymentStatus::Started.to_string()
            })
            .returning(|_, _, _| Ok(()));

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.DeploymentEvent"),
                predicate::eq(format!("/{deployment_id}")),
                predicate::eq(AstarteObject::from_iter([
                    ("status".to_string(), AstarteData::from("Started")),
                    ("message".to_string(), AstarteData::from("")),
                    (
                        "addInfo".to_string(),
                        AstarteData::from(Vec::<String>::new()),
                    ),
                ])),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        let (mut service, mut handle) = mock_service(&tempdir, client, device).await;

        let create_image_req = create_image_request_event(image_id, deployment_id, reference, "");

        let image_req = ContainerRequest::from_event(create_image_req).unwrap();

        let create_container_req = create_container_request_event(
            container_id,
            deployment_id,
            image_id,
            reference,
            &Vec::<Uuid>::new(),
            &Vec::<Uuid>::new(),
            &Vec::<Uuid>::new(),
        );

        let container_req = ContainerRequest::from_event(create_container_req).unwrap();

        let create_deployment_req = create_deployment_request_event(
            &deployment_id.to_string(),
            &[&container_id.to_string()],
        );

        let deployment_req = ContainerRequest::from_event(create_deployment_req).unwrap();

        let start = ContainerRequest::DeploymentCommand(DeploymentCommand {
            id: deployment_id,
            command: CommandValue::Start,
        });

        handle.on_event(image_req).await.unwrap();
        handle.on_event(container_req).await.unwrap();
        handle.on_event(deployment_req).await.unwrap();
        handle.on_event(start).await.unwrap();

        let image_event = service.events.recv().await.unwrap();
        service.on_event(image_event).await;
        let container_event = service.events.recv().await.unwrap();
        service.on_event(container_event).await;
        let deployment_event = service.events.recv().await.unwrap();
        service.on_event(deployment_event).await;
        let start_event = service.events.recv().await.unwrap();
        service.on_event(start_event).await;
    }

    #[tokio::test]
    async fn should_delete_deployment_no_start() {
        let tempdir = TempDir::new().unwrap();

        let image_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();

        let reference = "docker.io/nginx:stable-alpine-slim";

        let client = docker_mock!(docker::Client::connect_with_local_defaults().unwrap(), {
            use self::docker::tests::not_found_response;

            let mut mock = docker::Client::new();
            let mut seq = mockall::Sequence::new();

            mock.expect_inspect_image()
                .with(predicate::eq(reference), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _| Err(not_found_response()));

            let container_name = container_id.to_string();
            mock.expect_inspect_container()
                .withf(move |name, _option| name == container_name)
                .times(2)
                .in_sequence(&mut seq)
                .returning(|_, _| Err(docker::tests::not_found_response()));

            mock.expect_inspect_image()
                .with(predicate::eq(reference), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _| Err(not_found_response()));

            mock
        });
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        let image_path = format!("/{image_id}/pulled");
        device
            .expect_set_property()
            .times(2)
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImages"),
                predicate::eq(image_path),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));

        let endpoint = format!("/{container_id}/status");
        device
            .expect_set_property()
            .times(2)
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableContainers"),
                predicate::eq(endpoint),
                predicate::eq(AstarteData::from("Received")),
            )
            .returning(|_, _, _| Ok(()));

        let endpoint = format!("/{deployment_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(endpoint),
                predicate::eq(AstarteData::String("Stopped".to_string())),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.DeploymentEvent"),
                predicate::eq(format!("/{deployment_id}")),
                predicate::eq(AstarteObject::from_iter([
                    ("status".to_string(), AstarteData::from("Deleting")),
                    ("message".to_string(), AstarteData::from("")),
                    (
                        "addInfo".to_string(),
                        AstarteData::from(Vec::<String>::new()),
                    ),
                ])),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        let endpoint = format!("/{container_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableContainers"),
                predicate::eq(endpoint),
                predicate::eq(AstarteData::from("Received")),
            )
            .returning(|_, _, _| Ok(()));

        let endpoint = format!("/{container_id}/status");
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableContainers"),
                predicate::eq(endpoint),
            )
            .returning(|_, _| Ok(()));

        let image_path = format!("/{image_id}/pulled");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImages"),
                predicate::eq(image_path),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));

        let image_path = format!("/{image_id}/pulled");
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImages"),
                predicate::eq(image_path),
            )
            .returning(|_, _| Ok(()));

        let endpoint = format!("/{deployment_id}/status");
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(endpoint),
            )
            .returning(|_, _| Ok(()));

        let (mut service, mut handle) = mock_service(&tempdir, client, device).await;

        let create_image_req = create_image_request_event(image_id, deployment_id, reference, "");

        let image_req = ContainerRequest::from_event(create_image_req).unwrap();

        let create_container_req = create_container_request_event(
            container_id,
            deployment_id,
            image_id,
            reference,
            &Vec::<Uuid>::new(),
            &Vec::<Uuid>::new(),
            &Vec::<Uuid>::new(),
        );

        let container_req = ContainerRequest::from_event(create_container_req).unwrap();

        let create_deployment_req = create_deployment_request_event(
            &deployment_id.to_string(),
            &[&container_id.to_string()],
        );

        let deployment_req = ContainerRequest::from_event(create_deployment_req).unwrap();

        let delete = ContainerRequest::DeploymentCommand(DeploymentCommand {
            id: deployment_id,
            command: CommandValue::Delete,
        });

        handle.on_event(image_req).await.unwrap();
        handle.on_event(container_req).await.unwrap();
        handle.on_event(deployment_req).await.unwrap();
        handle.on_event(delete).await.unwrap();

        let image_event = service.events.recv().await.unwrap();
        service.on_event(image_event).await;
        let container_event = service.events.recv().await.unwrap();
        service.on_event(container_event).await;
        let deployment_event = service.events.recv().await.unwrap();
        service.on_event(deployment_event).await;
        let start_event = service.events.recv().await.unwrap();
        service.on_event(start_event).await;
    }
}
