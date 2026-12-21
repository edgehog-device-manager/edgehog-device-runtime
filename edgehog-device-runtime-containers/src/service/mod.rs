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
use std::path::PathBuf;

use astarte_device_sdk::astarte_device_error::Error;
use astarte_device_sdk::event::FromEventError;
use astarte_device_sdk::properties::PropAccess;
use edgehog_store::conversions::SqlUuid;
use edgehog_store::models::containers::deployment::DeploymentStatus;
use tracing::{debug, error, info, instrument};
use uuid::Uuid;

use crate::resource::network_options::NetworkOptionsResource;
use crate::service::image_policy::{
    ContainerPolicy, ImagePolicyService, PolicySnapshot, PublicKeyUpdate,
};
use crate::{
    Docker,
    error::DockerError,
    events::{
        DatastreamEvent,
        deployment::{DeploymentEvent, DeploymentEventStatus},
    },
    properties::{
        AvailableProp, Client, PropertyError, deployment::AvailableDeployment,
        image::AvailableImage,
    },
    requests::{
        ReqError,
        deployment::{CommandValue, DeploymentCommand, DeploymentUpdate},
        image_policy::ImagePolicy,
        public_key::PublicKey,
        volume::{self, VolumeCommand},
    },
    resource::{
        Context, Create, Resource, ResourceError, container::ContainerResource,
        deployment::Deployment, device_mapping::DeviceMappingResource,
        device_request::DeviceRequestResource, env_file::EnvFileResource,
        file_bind::FileBindResource, image::ImageResource, network::NetworkResource,
        secret::SecretResource, secret_ref::SecretRefResource, volume::VolumeResource,
    },
    store::{StateStore, StoreError},
    util::Sha256Digest,
};

use self::events::ContainerEvent;

pub mod events;
pub mod image_policy;
pub mod sigstore;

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
    /// couldn't update deployment {message}
    Update {
        /// Error message for the update
        message: String,
    },
    /// couldn't send or unset a property
    Property(#[from] PropertyError),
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
    store: StateStore,
    store_dir: PathBuf,
    policies: ImagePolicyService,
}

impl<D> Service<D> {
    /// Create a new service
    #[must_use]
    pub fn new(
        client: Docker,
        device: D,
        store: StateStore,
        store_dir: impl Into<PathBuf>,
        policies: ImagePolicyService,
    ) -> Self {
        Self {
            client,
            device,
            store,
            store_dir: store_dir.into(),
            policies,
        }
    }

    fn context(&mut self, id: impl Into<Uuid>) -> Context<'_, D> {
        Context {
            id: id.into(),
            store: &mut self.store,
            device: &mut self.device,
            client: &self.client,
            store_dir: &self.store_dir,
            policies: &self.policies,
        }
    }

    /// Initialize the service, it will load all the already stored properties
    #[instrument(skip_all)]
    pub async fn initialize(&mut self) -> Result<()>
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        self.policies
            .sync_policies_and_keys(&mut self.device)
            .await?;
        self.reevaluate_pulled_images(None).await;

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
        D: Client + PropAccess + Send + Sync + 'static,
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
        for id in self.store.load_network_options_to_publish().await? {
            let mut context = self.context(id);

            NetworkOptionsResource::publish(&mut context).await?;
        }

        for id in self.store.load_file_binds_to_publish().await? {
            let mut context = self.context(id);

            FileBindResource::publish(&mut context).await?;
        }

        for id in self.store.load_env_files_to_publish().await? {
            let mut context = self.context(id);

            EnvFileResource::publish(&mut context).await?;
        }

        for id in self.store.load_secrets_to_publish().await? {
            let mut context = self.context(id);

            SecretResource::publish(&mut context).await?;
        }

        for id in self.store.load_secret_refs_to_publish().await? {
            let mut context = self.context(id);

            SecretRefResource::publish(&mut context).await?;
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
        D: Client + PropAccess + Send + Sync + 'static,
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
        D: Client + PropAccess + Send + Sync + 'static,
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
        D: Client + PropAccess + Send + Sync + 'static,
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

    /// Call that will handle the events from Astarte and the containers.
    #[instrument(skip_all)]
    pub async fn on_event(&mut self, event: ContainerEvent)
    where
        D: Client + PropAccess + Send + Sync + 'static,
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
            ContainerEvent::VolumeCmd(cmd) => self.handle_volume_command(cmd).await,
            ContainerEvent::ImagePolicy(policy) => {
                self.handle_image_policy(policy).await;
            }
            ContainerEvent::PublicKey(key) => {
                self.handle_public_key(key).await;
            }
        }
    }

    #[instrument(skip_all)]
    async fn handle_volume_command(&mut self, cmd: VolumeCommand)
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        match cmd.command {
            volume::CommandValue::Delete => self.delete_volume(cmd.volume_id).await,
        }
    }

    /// Call that will handle the events from Astarte and the containers.
    #[instrument(skip_all)]
    async fn delete_volume(&mut self, volume_id: Uuid)
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        let res = VolumeResource::down(self.context(volume_id)).await;

        // TODO add a volume delete security event and a security event in case of a failed delete

        if let Err(err) = res {
            let error = eyre::Report::new(err);

            error!(error = format!("{:#}", error), "couldn't delete deployment");
        }
    }

    #[instrument(skip_all)]
    async fn handle_image_policy(&mut self, policy: ImagePolicy)
    where
        D: Client + Send + Sync + 'static,
    {
        if let Some(prev) = self
            .policies
            .handle_image_policy(&mut self.device, policy)
            .await
        {
            self.reevaluate_pulled_images(Some(&prev)).await;
        }
    }

    /// Re-evaluates already-pulled images against the active [`ImagePolicyService`] and publishes
    /// `/%{image_id}/verified` on `AvailableImages` for each image whose status changed.
    #[instrument(skip_all)]
    async fn reevaluate_pulled_images(&mut self, prev: Option<&PolicySnapshot>)
    where
        D: Client + Send + Sync + 'static,
    {
        let images = match self.store.load_pulled_images().await {
            Ok(images) => images,
            Err(err) => {
                error!(
                    error = %eyre::Report::new(err),
                    "couldn't load pulled images to re-evaluate policies"
                );

                return;
            }
        };

        for (id, reference) in images {
            let cur_policy = self.policies.policy_for(&reference);
            let prev_policy = prev.map(|p| p.policy_for(&reference));
            if prev_policy == Some(cur_policy) {
                continue;
            }

            let prev_static = prev_policy.and_then(|p| p.static_verified());
            self.evaluate_and_publish_verified(id, cur_policy, prev_static)
                .await;
        }
    }

    /// Re-evaluates already-pulled images governed by `SignedBy(key_id)` when `key_id`'s
    /// availability changes.
    #[instrument(skip_all)]
    async fn reevaluate_pulled_images_for_key(&mut self, key_id: Sha256Digest)
    where
        D: Client + Send + Sync + 'static,
    {
        let images = match self.store.load_pulled_images().await {
            Ok(images) => images,
            Err(err) => {
                error!(
                    error = %eyre::Report::new(err),
                    "couldn't load pulled images to re-evaluate key update"
                );

                return;
            }
        };

        for (id, reference) in images {
            let cur_policy = self.policies.policy_for(&reference);
            if cur_policy == ContainerPolicy::SignedBy(key_id) {
                self.evaluate_and_publish_verified(id, cur_policy, None)
                    .await;
            }
        }
    }

    async fn evaluate_and_publish_verified(
        &mut self,
        id: Uuid,
        cur_policy: ContainerPolicy,
        prev_static: Option<bool>,
    ) where
        D: Client + Send + Sync + 'static,
    {
        let verified = match self.policies.known_verified(cur_policy) {
            Some(v) => v,
            None => {
                let Some(mut img_res) = (match self.store.find_image(id).await {
                    Ok(res) => res,
                    Err(err) => {
                        error!(
                            error = format!("{:#}", eyre::Report::new(err)),
                            %id,
                            "couldn't load stored image during policy re-evaluation"
                        );
                        return;
                    }
                }) else {
                    return;
                };

                match img_res.image.inspect(&self.client).await {
                    Ok(Some(inspect)) => {
                        self.policies
                            .verify_pulled_image(&img_res.image, &inspect)
                            .await
                    }
                    Ok(None) => return,
                    Err(err) => {
                        error!(
                            error = format!("{:#}", eyre::Report::new(err)),
                            %id,
                            "couldn't inspect pulled image during policy re-evaluation"
                        );
                        return;
                    }
                }
            }
        };

        if prev_static.is_some_and(|old_v| old_v == verified) {
            return;
        }

        if let Err(err) = AvailableImage::new(&id)
            .send_verified(&mut self.device, verified)
            .await
        {
            error!(
                error = %eyre::Report::new(err),
                %id,
                "couldn't publish verified status for image"
            );
        }
    }

    #[instrument(skip_all)]
    async fn handle_public_key(&mut self, key: PublicKey)
    where
        D: Client + Send + Sync + 'static,
    {
        let key_id = key.key_id;
        if self.policies.handle_public_key(&mut self.device, key).await == PublicKeyUpdate::Updated
        {
            self.reevaluate_pulled_images_for_key(key_id).await;
        }
    }

    #[instrument(skip_all, fields(%id))]
    async fn resource_req(&mut self, id: Id, deployment_id: Uuid)
    where
        D: Client + PropAccess + Send + Sync + 'static,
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
            ResourceType::NetworkOptions => {
                NetworkOptionsResource::publish(&mut self.context(*id.uuid())).await
            }
            ResourceType::FileBind => {
                FileBindResource::publish(&mut self.context(*id.uuid())).await
            }
            ResourceType::EnvFile => EnvFileResource::publish(&mut self.context(*id.uuid())).await,
            ResourceType::Secret => SecretResource::publish(&mut self.context(*id.uuid())).await,
            ResourceType::SecretRef => {
                SecretRefResource::publish(&mut self.context(*id.uuid())).await
            }
            ResourceType::Container => {
                ContainerResource::publish(&mut self.context(*id.uuid())).await
            }
            ResourceType::Deployment => Deployment::publish(&mut self.context(*id.uuid())).await,
        };

        if let Err(err) = res {
            let error = eyre::Report::new(err);
            error!(error = format!("{:#}", error), "failed to create resource");

            DeploymentEvent::with_error(DeploymentEventStatus::Error, error.as_ref())
                .send(&deployment_id, &mut self.device)
                .await;
        }
    }

    /// Will start a Deployment
    #[instrument(skip(self))]
    pub async fn start(&mut self, id: Uuid)
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentInit);

        let deployment = match self.store.find_complete_deployment(id).await {
            Ok(Some(deployment)) => deployment,
            Ok(None) => {
                error!("{id} not found");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

                DeploymentEvent::with_message(
                    DeploymentEventStatus::Error,
                    format!("{id} not found"),
                )
                .send(&id, &mut self.device)
                .await;

                return;
            }
            Err(err) => {
                let error = eyre::Report::new(err);

                error!(error = format!("{:#}", error), "couldn't start deployment");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

                DeploymentEvent::with_error(DeploymentEventStatus::Error, error.as_ref())
                    .send(&id, &mut self.device)
                    .await;

                return;
            }
        };

        info!("starting deployment");

        DeploymentEvent::with_message(DeploymentEventStatus::Starting, "")
            .send(&id, &mut self.device)
            .await;

        if let Err(err) = self.start_deployment(id, &deployment).await {
            let error = eyre::Report::new(err);

            error!(error = format!("{:#}", error), "couldn't start deployment");

            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStartFail);
            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

            DeploymentEvent::with_error(DeploymentEventStatus::Error, error.as_ref())
                .send(&id, &mut self.device)
                .await;

            return;
        }

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentOk);

        DeploymentEvent::with_message(DeploymentEventStatus::Started, "")
            .send(&id, &mut self.device)
            .await;

        info!("deployment started");
    }

    async fn start_deployment(&mut self, deployment_id: Uuid, deployment: &Deployment) -> Result<()>
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStartInit);

        for id in &deployment.images {
            ImageResource::up(self.context(*id)).await?;
        }

        for id in &deployment.volumes {
            VolumeResource::up(self.context(*id)).await?;
        }

        for id in &deployment.networks {
            NetworkResource::up(self.context(*id)).await?;
        }

        for id in &deployment.file_binds {
            FileBindResource::check(&mut self.context(*id)).await?;
        }

        for id in &deployment.env_files {
            EnvFileResource::check(&mut self.context(*id)).await?;
        }

        for id in &deployment.secrets {
            SecretResource::check(&mut self.context(*id)).await?;
        }

        for id in &deployment.secret_refs {
            SecretRefResource::up(self.context(*id)).await?;
        }

        // Create all the containers and then start theme
        let mut containers = Vec::new();
        for id in deployment.containers.values().copied() {
            let resources = ContainerResource::up(self.context(id)).await?;

            containers.push((id, resources));
        }

        for (id, mut container) in containers {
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
        D: Client + PropAccess + Send + Sync + 'static,
    {
        let containers = match self.store.load_deployment_containers(id).await {
            Ok(Some(containers)) => containers,
            Ok(None) => {
                error!("{id} not found");

                DeploymentEvent::with_message(
                    DeploymentEventStatus::Error,
                    format!("{id} not found"),
                )
                .send(&id, &mut self.device)
                .await;

                return;
            }
            Err(err) => {
                let error = eyre::Report::new(err);

                error!(error = format!("{:#}", error), "couldn't start deployment");

                DeploymentEvent::with_error(DeploymentEventStatus::Error, error.as_ref())
                    .send(&id, &mut self.device)
                    .await;

                return;
            }
        };

        info!("stopping deployment");

        DeploymentEvent::with_message(DeploymentEventStatus::Stopping, "")
            .send(&id, &mut self.device)
            .await;

        if let Err(err) = self.stop_deployment(id, &containers).await {
            let error = eyre::Report::new(err);

            error!(error = format!("{:#}", error), "couldn't stop deployment");

            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStopFail);

            DeploymentEvent::with_error(DeploymentEventStatus::Error, error.as_ref())
                .send(&id, &mut self.device)
                .await;

            return;
        }

        DeploymentEvent::with_message(DeploymentEventStatus::Stopped, "")
            .send(&id, &mut self.device)
            .await;

        info!("deployment stopped");
    }

    #[instrument(skip(self, containers))]
    async fn stop_deployment(&mut self, deployment: Uuid, containers: &[SqlUuid]) -> Result<()>
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStopInit);

        for id in containers {
            debug!(%id, "stopping container");

            ContainerResource::stop(self.context(*id)).await?;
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
        D: Client + PropAccess + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentInit);

        let deployment = match self.store.find_deployment_for_delete(id).await {
            Ok(Some(deployment)) => deployment,
            Ok(None) => {
                error!("{id} not found");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentFail);

                DeploymentEvent::with_message(
                    DeploymentEventStatus::Error,
                    format!("{id} not found"),
                )
                .send(&id, &mut self.device)
                .await;

                return;
            }
            Err(err) => {
                let error = eyre::Report::new(err);

                error!(error = format!("{:#}", error), "couldn't delete deployment");

                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentFail);

                DeploymentEvent::with_error(DeploymentEventStatus::Error, error.as_ref())
                    .send(&id, &mut self.device)
                    .await;

                return;
            }
        };

        info!("deleting deployment");

        DeploymentEvent::with_message(DeploymentEventStatus::Deleting, "")
            .send(&id, &mut self.device)
            .await;

        if let Err(err) = self.delete_deployment(id, deployment).await {
            let error = eyre::Report::new(err);

            error!(error = format!("{:#}", error), "couldn't delete deployment");

            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentFail);

            DeploymentEvent::with_error(DeploymentEventStatus::Error, error.as_ref())
                .send(&id, &mut self.device)
                .await;

            return;
        }

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerUndeploymentOk);

        info!("deployment deleted");
    }

    async fn delete_deployment(&mut self, deployment_id: Uuid, deployment: Deployment) -> Result<()>
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        // Stop and remove the containers in reverse order before cleaning up mounted secret files
        for id in deployment.containers.values().rev().copied() {
            if !ContainerResource::is_missing(&self.context(id)).await? {
                ContainerResource::remove(self.context(id)).await?;
            }
        }

        for id in deployment.network_options {
            NetworkOptionsResource::clean_up(&mut self.context(id)).await?;
        }

        for id in deployment.secret_refs {
            SecretRefResource::teardown(self.context(id)).await?;
        }

        for id in deployment.secrets {
            SecretResource::clean_up(&mut self.context(id)).await?;
        }

        for id in deployment.containers.values().rev().copied() {
            ContainerResource::clean_up(&mut self.context(id)).await?;
        }

        for id in deployment.volumes {
            VolumeResource::reclaim(self.context(id)).await?;
        }

        for id in deployment.networks {
            NetworkResource::teardown(self.context(id)).await?;
        }

        for id in deployment.images {
            ImageResource::teardown(self.context(id)).await?;
        }

        for id in deployment.device_mappings {
            DeviceMappingResource::clean_up(&mut self.context(id)).await?;
        }

        for id in deployment.device_requests {
            DeviceRequestResource::clean_up(&mut self.context(id)).await?;
        }

        for id in deployment.file_binds {
            FileBindResource::clean_up(&mut self.context(id)).await?;
        }

        for id in deployment.env_files {
            EnvFileResource::clean_up(&mut self.context(id)).await?;
        }

        Deployment::unset(&mut self.context(deployment_id)).await?;

        Ok(())
    }

    /// Will update an application between deployments
    #[instrument(skip(self))]
    pub async fn update(&mut self, bundle: DeploymentUpdate)
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentInit);

        let change = match self.deployment_change(bundle).await {
            Ok(change) => change,
            Err(error) => {
                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

                error!(%error, "couldn't get deployment change");

                DeploymentEvent::with_error(DeploymentEventStatus::Error, &error)
                    .send(&bundle.from, &mut self.device)
                    .await;

                return;
            }
        };

        info!("updating deployment");

        DeploymentEvent::with_message(DeploymentEventStatus::Updating, "")
            .send(&bundle.from, &mut self.device)
            .await;

        if let Err(err) = self.update_deployment(bundle, &change).await {
            let err = eyre::Report::new(err);

            error!(error = format!("{:#}", err), "couldn't update deployment");

            crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentFail);

            DeploymentEvent::with_error(DeploymentEventStatus::Error, err.as_ref())
                .send(&bundle.from, &mut self.device)
                .await;

            // Start the old deployment on error
            if let Err(error) = self.rollback_update(bundle).await {
                error!(%error, "couldn't rollback deployment after failed update")
            }

            return;
        }

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentOk);

        info!("deployment updated");
    }

    async fn deployment_change(&mut self, bundle: DeploymentUpdate) -> Result<DeploymentChange> {
        let to_stop = self
            .store
            .load_deployment_containers_update_from(bundle)
            .await?
            .ok_or(ServiceError::Update {
                message: format!("deployment {} not found", bundle.from),
            })?;

        let to_start = self
            .store
            .find_complete_deployment(bundle.to)
            .await?
            .ok_or(ServiceError::Update {
                message: format!("deployment {} not found", bundle.from),
            })?;

        Ok(DeploymentChange { to_stop, to_start })
    }

    async fn update_deployment(
        &mut self,
        bundle: DeploymentUpdate,
        change: &DeploymentChange,
    ) -> Result<()>
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        self.stop_deployment(bundle.from, &change.to_stop)
            .await
            .inspect_err(|_| {
                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStartFail)
            })?;

        self.start_deployment(bundle.to, &change.to_start)
            .await
            .inspect_err(|_| {
                crate::tracing::notify(crate::tracing::SecurityEvent::ContainerStartFail)
            })?;

        Ok(())
    }

    #[instrument(skip_all, fields(%id))]
    async fn refresh(&mut self, id: Id)
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        let mut ctx = self.context(*id.uuid());
        let res = match id.resource_type() {
            ResourceType::Image => ImageResource::refresh(&mut ctx).await,
            ResourceType::Volume => VolumeResource::refresh(&mut ctx).await,
            ResourceType::Network => NetworkResource::refresh(&mut ctx).await,
            ResourceType::SecretRef => SecretRefResource::refresh(&mut ctx).await,
            ResourceType::Container => ContainerResource::refresh(&mut ctx).await,
            ResourceType::Deployment
            | ResourceType::DeviceMapping
            | ResourceType::DeviceRequest
            | ResourceType::NetworkOptions
            | ResourceType::FileBind
            | ResourceType::EnvFile
            | ResourceType::Secret => {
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
    async fn rollback_update(&mut self, bundle: DeploymentUpdate) -> Result<()>
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        let bundle = bundle.into_rollback();

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentInit);

        let change = self.deployment_change(bundle).await?;

        info!("rollbacking deployment");

        self.update_deployment(bundle, &change).await?;

        crate::tracing::notify(crate::tracing::SecurityEvent::ContainerDeploymentOk);

        info!("deployment rollbacked");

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
    /// Network option resource.
    NetworkOptions,
    /// File bind resource.
    FileBind,
    /// Env file resource.
    EnvFile,
    /// Secret resource.
    Secret,
    /// Secret reference resource.
    SecretRef,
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
            ResourceType::NetworkOptions => write!(f, "NetworkOptions"),
            ResourceType::Container => write!(f, "Container"),
            ResourceType::Deployment => write!(f, "Deployment"),
            ResourceType::FileBind => write!(f, "FileBind"),
            ResourceType::EnvFile => write!(f, "EnvFile"),
            ResourceType::Secret => write!(f, "Secret"),
            ResourceType::SecretRef => write!(f, "SecretRef"),
        }
    }
}

/// Deployment update.
///
/// Specifies the deployment to start and the containers to stop.
#[derive(Debug)]
struct DeploymentChange {
    to_stop: Vec<SqlUuid>,
    to_start: Deployment,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use astarte_device_sdk::aggregate::AstarteObject;
    use astarte_device_sdk::{AstarteData, FromEvent};
    use astarte_device_sdk_mock::MockDeviceClient;
    use astarte_device_sdk_mock::mockall::Sequence;
    use bollard::container::{StartContainerResult, StopContainerResult};
    use bollard::query_parameters::CreateImageOptions;
    use edgehog_store::db;
    use edgehog_store::models::containers::file_bind::{EnvFileStatus, FileBindStatus};
    use edgehog_store::models::containers::secret::SecretStatus;
    use edgehog_store::models::containers::secret_ref::SecretRefStatus;
    use futures::{StreamExt, stream};
    use mockall::predicate;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use crate::container::tests::create_container_resource;
    use crate::image::Image;
    use crate::network::{Network, NetworkId};
    use crate::properties::deployment::DeploymentStatus;
    use crate::properties::image::{AvailableImage, AvailableImageStatus};
    use crate::properties::network::tests::{
        expect_available_network_send, expect_available_network_send_status,
        expect_available_network_unset,
    };
    use crate::properties::network::{AvailableNetwork, AvailableNetworkStatus};
    use crate::properties::network_options::AvailableNetworkOptionsStatus;
    use crate::properties::secret::SecretStatus as PropertySecretStatus;
    use crate::properties::secret::tests::{
        expect_available_secret_send_status, expect_available_secret_unset,
    };
    use crate::properties::secret_ref::SecretRefStatus as PropertySecretRefStatus;
    use crate::properties::secret_ref::tests::{
        expect_available_secret_ref_send_status, expect_available_secret_ref_unset,
    };
    use crate::properties::volume::AvailableVolumeStatus;
    use crate::properties::{
        container::{
            AvailableContainer, ContainerStatus,
            tests::{
                expect_available_container_send, expect_available_container_send_status,
                expect_available_container_unset,
            },
        },
        image::tests::{
            expect_available_image_send, expect_available_image_unset, expect_status_send,
        },
    };
    use crate::requests::ContainerRequest;
    use crate::requests::container::tests::{create_container_req, create_container_request_event};
    use crate::requests::deployment::tests::create_deployment_request_event;
    use crate::requests::device_mapping::CreateDeviceMapping;
    use crate::requests::device_mapping::tests::create_device_mapping_req;
    use crate::requests::device_request::CreateDeviceRequest;
    use crate::requests::env_file::CreateEnvFile;
    use crate::requests::env_file::tests::{create_env_file_event, create_env_file_req};
    use crate::requests::file_bind::CreateFileBind;
    use crate::requests::file_bind::tests::{create_file_bind_event, create_file_bind_req};
    use crate::requests::image::tests::create_image_req;
    use crate::requests::image::tests::create_image_request_event;
    use crate::requests::network::tests::create_network_req;
    use crate::requests::network::tests::create_network_request_event;
    use crate::requests::network_options::tests::{
        create_network_options_req, create_network_options_request_event,
    };
    use crate::requests::secret::tests::{create_secret_event, create_secret_req};
    use crate::requests::secret_ref::tests::{create_secret_ref_event, create_secret_ref_req};
    use crate::requests::volume::tests::create_volume_req;
    use crate::requests::volume::tests::create_volume_request_event;
    use crate::requests::{
        device_mapping::tests::create_device_mapping_request_event,
        device_request::tests::{create_device_request, create_device_request_event},
    };
    use crate::store::env_file::tests::env_file_to_store;
    use crate::store::file_bind::tests::file_bind_to_store;
    use crate::store::secret::tests::secret_to_store;
    use crate::store::secret_ref::tests::secret_ref_to_store;
    use crate::tests::not_found_response;
    use crate::volume::{Volume, VolumeId};

    use super::events::ServiceHandle;
    use super::*;

    pub(crate) async fn mock_service(
        tempdir: &TempDir,
        client: Docker,
        device: MockDeviceClient,
    ) -> (
        Service<MockDeviceClient>,
        ServiceHandle<MockDeviceClient>,
        mpsc::Receiver<ContainerEvent>,
    ) {
        mock_service_with_policies(tempdir, client, device, ImagePolicyService::default()).await
    }

    pub(crate) async fn mock_service_with_policies(
        tempdir: &TempDir,
        client: Docker,
        device: MockDeviceClient,
        policies: ImagePolicyService,
    ) -> (
        Service<MockDeviceClient>,
        ServiceHandle<MockDeviceClient>,
        mpsc::Receiver<ContainerEvent>,
    ) {
        let db_file = tempdir.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let (tx, rx) = tokio::sync::mpsc::channel(64);

        let handle = ServiceHandle::new(device.clone(), store.clone(), tx);
        let service = Service::new(client, device, store, tempdir.path(), policies);

        (service, handle, rx)
    }

    pub(crate) fn expect_fetch_image(
        id: Uuid,
        reference: &str,
        seq: &mut Sequence,
        device: &mut MockDeviceClient,
        client: &mut Docker,
    ) {
        client
            .expect_inspect_image()
            .once()
            .in_sequence(seq)
            .with(predicate::eq(reference.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_image_send(
            device,
            seq,
            AvailableImage::new(&id),
            AvailableImageStatus::Missing,
        );
    }

    pub(crate) fn expect_image(
        id: Uuid,
        reference: &str,
        seq: &mut Sequence,
        device: &mut MockDeviceClient,
        client: &mut Docker,
    ) {
        expect_status_send(
            device,
            seq,
            AvailableImage::new(&id),
            AvailableImageStatus::Received,
        );

        expect_fetch_image(id, reference, seq, device, client);
    }

    fn expect_volume(
        id: Uuid,
        seq: &mut Sequence,
        device: &mut MockDeviceClient,
        client: &mut Docker,
    ) {
        let endpoint = format!("/{id}/created");
        let endpoint_status = format!("/{id}/status");

        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(endpoint_status.clone()),
                predicate::eq(AstarteData::from(AvailableVolumeStatus::Received)),
            )
            .returning(|_, _, _| Ok(()));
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
                predicate::eq(endpoint_status.clone()),
                predicate::eq(AstarteData::from(AvailableVolumeStatus::Missing)),
            )
            .returning(|_, _, _| Ok(()));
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
        device: &mut MockDeviceClient,
        client: &mut Docker,
    ) {
        expect_available_network_send_status(device, seq, &id, AvailableNetworkStatus::Received);

        client
            .expect_inspect_network()
            .once()
            .in_sequence(seq)
            .with(predicate::eq(id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_network_send_status(device, seq, &id, AvailableNetworkStatus::Missing);
    }

    fn expect_other_res(
        device_mapping: &CreateDeviceMapping,
        device_request: &CreateDeviceRequest,
        file_bind: &CreateFileBind,
        env_file: &CreateEnvFile,
        seq: &mut Sequence,
        device: &mut MockDeviceClient,
    ) {
        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeviceMappings"),
                predicate::eq(format!("/{}/present", device_mapping.id)),
                predicate::eq(AstarteData::Boolean(true)),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeviceRequests"),
                predicate::eq(format!("/{}/present", device_request.id)),
                predicate::eq(AstarteData::Boolean(true)),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableFileBinds"),
                predicate::eq(format!("/{}/present", file_bind.id)),
                predicate::eq(AstarteData::Boolean(true)),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableEnvFiles"),
                predicate::eq(format!("/{}/present", env_file.id)),
                predicate::eq(AstarteData::Boolean(true)),
            )
            .returning(|_, _, _| Ok(()));
    }

    fn expect_container(
        id: Uuid,
        seq: &mut Sequence,
        device: &mut MockDeviceClient,
        client: &mut Docker,
    ) {
        let prop = AvailableContainer::new(&id);
        expect_available_container_send(device, seq, &prop, ContainerStatus::Received);

        client
            .expect_inspect_container()
            .once()
            .in_sequence(seq)
            .with(predicate::eq(id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_container_send(device, seq, &prop, ContainerStatus::Missing);
    }

    #[tokio::test]
    async fn should_add_an_image() {
        let tmpdir = TempDir::new().unwrap();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        expect_image(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );

        let (mut service, mut handle, mut events) = mock_service(&tmpdir, client, device).await;

        let create_image_req = create_image_request_event(&image);

        let req = ContainerRequest::from_event(create_image_req).unwrap();

        handle
            .on_event(&CancellationToken::new(), req)
            .await
            .unwrap();

        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        let resource = service.store.find_image(image.id.0).await.unwrap().unwrap();

        let exp = Image::new(None, image.reference.to_string(), None);

        assert_eq!(resource.image, exp);
    }

    #[tokio::test]
    async fn should_add_a_volume() {
        let tempdir = TempDir::new().unwrap();

        let deployment_id = Uuid::new_v4();
        let volume = create_volume_req(deployment_id);

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        expect_volume(volume.id.0, &mut seq, &mut device, &mut client);

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        let create_volume_req = create_volume_request_event(&volume);

        let req = ContainerRequest::from_event(create_volume_req).unwrap();

        handle
            .on_event(&CancellationToken::new(), req)
            .await
            .unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        let resource = service
            .store
            .find_volume(volume.id.0)
            .await
            .unwrap()
            .unwrap();

        let exp = Volume {
            id: VolumeId::new(volume.id.0),
            driver: "local".to_string(),
            driver_opts: HashMap::from_iter(
                [
                    ("device", "tmpfs"),
                    ("o", "size=100m,uid=1000"),
                    ("type", "tmpfs"),
                    ("empty", ""),
                ]
                .map(|(k, v)| (k.to_string(), v.to_string())),
            ),
        };

        assert_eq!(resource.volume, exp);
    }

    #[tokio::test]
    async fn should_add_a_network() {
        let tempdir = TempDir::new().unwrap();

        let deployment_id = Uuid::new_v4();
        let network = create_network_req(deployment_id);

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        expect_network(network.id.0, &mut seq, &mut device, &mut client);

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        let create_network_req = create_network_request_event(&network);

        let req = ContainerRequest::from_event(create_network_req).unwrap();

        handle
            .on_event(&CancellationToken::new(), req)
            .await
            .unwrap();

        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        let resource = service
            .store
            .find_network(network.id.0)
            .await
            .unwrap()
            .unwrap();

        let exp = Network {
            id: NetworkId::new(None, network.id.0),
            driver: "bridge".to_string(),
            internal: true,
            enable_ipv6: false,
            driver_opts: HashMap::from_iter([("isolate".to_string(), "true".to_string())]),
        };

        assert_eq!(resource.network, exp);
    }

    #[tokio::test]
    async fn should_add_a_container() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);
        let secret = create_secret_req(deployment_id);
        let container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        let secret_ref = create_secret_ref_req(container.id.0, deployment_id, secret.id.0);

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        expect_image(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );
        expect_network(network.id.0, &mut seq, &mut device, &mut client);
        expect_volume(volume.id.0, &mut seq, &mut device, &mut client);
        expect_other_res(
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
            &mut seq,
            &mut device,
        );
        expect_available_secret_send_status(
            &mut device,
            &mut seq,
            &secret.id.0,
            PropertySecretStatus::Received,
        );
        expect_container(container.id.0, &mut seq, &mut device, &mut client);
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Received,
        );
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Missing,
        );

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        // Image
        let create_image_req = create_image_request_event(&image);

        let req = ContainerRequest::from_event(create_image_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Network
        let create_network_req = create_network_request_event(&network);
        let req = ContainerRequest::from_event(create_network_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Volume
        let create_volume_req = create_volume_request_event(&volume);
        let req = ContainerRequest::from_event(create_volume_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Device mapping
        let create_device_mapping_req = create_device_mapping_request_event(&device_mapping);
        let req = ContainerRequest::from_event(create_device_mapping_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Device request
        let create_device_request_req = create_device_request_event(&device_request);
        let req = ContainerRequest::from_event(create_device_request_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // File bind
        let create_file_bind_req = create_file_bind_event(&file_bind);
        let req = ContainerRequest::from_event(create_file_bind_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Env file
        let create_env_file_req = create_env_file_event(&env_file);
        let req = ContainerRequest::from_event(create_env_file_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Secret
        let create_secret_req_ev = create_secret_event(&secret);
        let req = ContainerRequest::from_event(create_secret_req_ev).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Container
        let create_container_req = create_container_request_event(&container);
        let req = ContainerRequest::from_event(create_container_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Secret ref
        let create_secret_ref_req_ev = create_secret_ref_event(&secret_ref);
        let req = ContainerRequest::from_event(create_secret_ref_req_ev).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        let resource = service
            .store
            .find_container(container.id.0)
            .await
            .unwrap()
            .unwrap();

        let mut store_file_bind = file_bind_to_store(file_bind);
        store_file_bind.status = FileBindStatus::Published;
        let mut store_env_file = env_file_to_store(env_file);
        store_env_file.status = EnvFileStatus::Published;
        let mut store_secret = secret_to_store(secret);
        store_secret.status = SecretStatus::Published;
        let mut store_secret_ref = secret_ref_to_store(secret_ref);
        store_secret_ref.status = SecretRefStatus::Published;
        let exp = ContainerResource::new(
            create_container_resource(&container),
            vec![FileBindResource::new(store_file_bind)],
            vec![EnvFileResource::new(store_env_file)],
            vec![SecretRefResource::new(store_secret_ref, store_secret)],
        );

        assert_eq!(resource, exp);
    }

    #[tokio::test]
    async fn should_start_deployment() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);
        let secret = create_secret_req(deployment_id);
        let container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        let mut secret_ref = create_secret_ref_req(container.id.0, deployment_id, secret.id.0);
        secret_ref.uid = None;
        secret_ref.gid = None;

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        expect_image(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );
        expect_network(network.id.0, &mut seq, &mut device, &mut client);
        expect_volume(volume.id.0, &mut seq, &mut device, &mut client);
        expect_other_res(
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
            &mut seq,
            &mut device,
        );
        expect_available_secret_send_status(
            &mut device,
            &mut seq,
            &secret.id.0,
            PropertySecretStatus::Received,
        );
        expect_container(container.id.0, &mut seq, &mut device, &mut client);
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Received,
        );
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Missing,
        );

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

        expect_fetch_image(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );

        expect_status_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&Uuid::from(image.id)),
            AvailableImageStatus::Pulling,
        );

        client
            .expect_create_image()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(Some(CreateImageOptions {
                    from_image: Some(image.reference.clone()),
                    ..Default::default()
                })),
                predicate::always(),
                predicate::eq(None),
            )
            .returning(|_, _, _| stream::empty().boxed());

        client
            .expect_inspect_image()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(image.reference.clone()), predicate::always())
            .returning(|_, _| {
                Ok(bollard::models::ImageInspect {
                    id: Some(
                        "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"
                            .to_string(),
                    ),
                    ..Default::default()
                })
            });

        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::with_inspect(
                &Uuid::from(image.id),
                bollard::plugin::ImageInspect {
                    id: Some(
                        "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"
                            .to_string(),
                    ),
                    ..Default::default()
                },
                true,
            ),
            AvailableImageStatus::Pulled,
        );

        client
            .expect_inspect_volume()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(volume.id.to_string()))
            .returning(|_| Err(not_found_response()));

        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{}/status", volume.id)),
                predicate::eq(AstarteData::from(AvailableVolumeStatus::Missing)),
            )
            .returning(|_, _, _| Ok(()));
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{}/created", volume.id)),
                predicate::eq(AstarteData::from(false)),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_create_volume()
            .once()
            .in_sequence(&mut seq)
            .withf({
                let vol_id = volume.id.to_string();
                move |opt| opt.name == Some(vol_id.clone())
            })
            .returning(|_| Ok(Default::default()));

        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{}/status", volume.id)),
                predicate::eq(AstarteData::from(AvailableVolumeStatus::Present)),
            )
            .returning(|_, _, _| Ok(()));
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{}/created", volume.id)),
                predicate::eq(AstarteData::from(true)),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_inspect_network()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(network.id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_network_send_status(
            &mut device,
            &mut seq,
            &network.id.0,
            AvailableNetworkStatus::Missing,
        );

        client
            .expect_create_network()
            .once()
            .in_sequence(&mut seq)
            .withf({
                let net_id = network.id.to_string();
                move |opt| opt.name == net_id.clone()
            })
            .returning(|_| {
                Ok(bollard::models::NetworkCreateResponse {
                    id: "local-network-id".to_string(),
                    warning: String::new(),
                })
            });

        let created_network_inspect = bollard::models::NetworkInspect {
            id: Some("local-network-id".to_string()),
            ..Default::default()
        };

        client
            .expect_inspect_network()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-network-id"), predicate::always())
            .returning({
                let created_network_inspect = created_network_inspect.clone();
                move |_, _| Ok(created_network_inspect.clone())
            });

        expect_available_network_send(
            &mut device,
            &mut seq,
            &AvailableNetwork::with_inspect(&network.id.0, created_network_inspect),
            AvailableNetworkStatus::Present,
        );

        let stored_file = tempdir.path().join("stored_file");
        tokio::fs::write(&stored_file, "Hello world!")
            .await
            .unwrap();
        device
            .expect_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.File"),
                predicate::eq(format!("/{}/pathOnDevice", file_bind.target_id)),
            )
            .returning({
                let stored_file = stored_file.clone();
                move |_, _| {
                    Ok(Some(AstarteData::String(
                        stored_file.to_string_lossy().into_owned(),
                    )))
                }
            });
        let stored_env_file = tempdir.path().join("env_file");
        tokio::fs::write(&stored_env_file, "ENV_FILE_KEY=value")
            .await
            .unwrap();
        device
            .expect_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.File"),
                predicate::eq(format!("/{}/pathOnDevice", env_file.target_id)),
            )
            .returning({
                let stored_env_file = stored_env_file.clone();
                move |_, _| {
                    Ok(Some(AstarteData::String(
                        stored_env_file.to_string_lossy().into_owned(),
                    )))
                }
            });

        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Missing,
        );
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Available,
        );

        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(container.id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        let container_prop = AvailableContainer::new(&container.id);
        expect_available_container_send(
            &mut device,
            &mut seq,
            &container_prop,
            ContainerStatus::Missing,
        );

        expect_available_container_send(
            &mut device,
            &mut seq,
            &container_prop,
            ContainerStatus::Creating,
        );

        device
            .expect_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.File"),
                predicate::eq(format!("/{}/pathOnDevice", file_bind.target_id)),
            )
            .returning(move |_, _| {
                Ok(Some(AstarteData::String(
                    stored_file.to_string_lossy().into_owned(),
                )))
            });

        device
            .expect_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.File"),
                predicate::eq(format!("/{}/pathOnDevice", env_file.target_id)),
            )
            .returning(move |_, _| {
                Ok(Some(AstarteData::String(
                    stored_env_file.to_string_lossy().into_owned(),
                )))
            });

        client
            .expect_create_container()
            .once()
            .in_sequence(&mut seq)
            .withf({
                let container_id = Some(container.id.to_string());
                let store_dir = tempdir.path().to_path_buf();
                let secret_ref_id = secret_ref.id.0;
                move |opt, body| {
                    let canonical_secret_path = std::fs::canonicalize(
                        SecretRefResource::file_path(&store_dir, secret_ref_id),
                    )
                    .unwrap();
                    let expected_bind = format!(
                        "{}:/run/secrets/my_secret:ro,rprivate,Z",
                        canonical_secret_path.to_str().unwrap()
                    );

                    opt.as_ref().unwrap().name == container_id
                        && body
                            .host_config
                            .as_ref()
                            .and_then(|hc| hc.binds.as_ref())
                            .is_some_and(|binds| binds.contains(&expected_bind))
                }
            })
            .returning(|_, _| {
                Ok(bollard::models::ContainerCreateResponse {
                    id: "local-container-id".to_string(),
                    warnings: Vec::new(),
                })
            });

        let created_inspect = bollard::models::ContainerInspectResponse {
            id: Some("local-container-id".to_string()),
            image: Some(
                "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"
                    .to_string(),
            ),
            restart_count: Some(0),
            state: Some(bollard::models::ContainerState {
                status: Some(bollard::models::ContainerStateStatusEnum::CREATED),
                exit_code: Some(0),
                health: Some(bollard::models::Health {
                    status: Some(bollard::models::HealthStatusEnum::STARTING),
                    failing_streak: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let created_prop = AvailableContainer::with_inspect(&container.id, &created_inspect);

        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("local-container-id".to_string()),
                predicate::always(),
            )
            .return_once(move |_, _| Ok(created_inspect));

        expect_available_container_send(
            &mut device,
            &mut seq,
            &created_prop,
            ContainerStatus::Created,
        );

        expect_available_container_send_status(
            &mut device,
            &mut seq,
            &container.id,
            ContainerStatus::Starting,
        );

        client
            .expect_start_container()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("local-container-id".to_string()),
                predicate::always(),
            )
            .returning(|_, _| Ok(StartContainerResult::Started));

        let running_inspect = bollard::models::ContainerInspectResponse {
            id: Some("local-container-id".to_string()),
            image: Some(
                "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"
                    .to_string(),
            ),
            restart_count: Some(0),
            state: Some(bollard::models::ContainerState {
                status: Some(bollard::models::ContainerStateStatusEnum::RUNNING),
                exit_code: Some(0),
                health: Some(bollard::models::Health {
                    status: Some(bollard::models::HealthStatusEnum::HEALTHY),
                    failing_streak: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let running_prop = AvailableContainer::with_inspect(&container.id, &running_inspect);

        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("local-container-id".to_string()),
                predicate::always(),
            )
            .return_once(move |_, _| Ok(running_inspect));

        expect_available_container_send(
            &mut device,
            &mut seq,
            &running_prop,
            ContainerStatus::Running,
        );

        let endpoint = format!("/{}/status", deployment_id);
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

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        // image
        let create_image_req = create_image_request_event(&image);

        let req = ContainerRequest::from_event(create_image_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Network
        let create_network_req = create_network_request_event(&network);
        let req = ContainerRequest::from_event(create_network_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Volume
        let create_volume_req = create_volume_request_event(&volume);
        let req = ContainerRequest::from_event(create_volume_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Device mapping
        let create_device_mapping_req = create_device_mapping_request_event(&device_mapping);
        let req = ContainerRequest::from_event(create_device_mapping_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Device request
        let create_device_request_req = create_device_request_event(&device_request);
        let req = ContainerRequest::from_event(create_device_request_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // File bind
        let create_file_bind_req = create_file_bind_event(&file_bind);
        let req = ContainerRequest::from_event(create_file_bind_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Env file
        let create_env_file_req = create_env_file_event(&env_file);
        let req = ContainerRequest::from_event(create_env_file_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Secret
        let create_secret_req_ev = create_secret_event(&secret);
        let req = ContainerRequest::from_event(create_secret_req_ev).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Container
        let create_container_req = create_container_request_event(&container);
        let req = ContainerRequest::from_event(create_container_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Secret ref
        let create_secret_ref_req_ev = create_secret_ref_event(&secret_ref);
        let req = ContainerRequest::from_event(create_secret_ref_req_ev).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Deployment
        let create_deployment_req = create_deployment_request_event(
            &deployment_id.to_string(),
            &[&container.id.to_string()],
        );
        let deployment_req = ContainerRequest::from_event(create_deployment_req).unwrap();

        // Start
        let start = ContainerRequest::DeploymentCommand(DeploymentCommand {
            id: deployment_id,
            command: CommandValue::Start,
        });
        handle.on_event(&cancel, deployment_req).await.unwrap();
        handle.on_event(&cancel, start).await.unwrap();

        let deployment_event = events.recv().await.unwrap();
        service.on_event(deployment_event).await;
        let start_event = events.recv().await.unwrap();
        service.on_event(start_event).await;

        let secret_file = SecretRefResource::file_path(tempdir.path(), secret_ref.id.0);
        assert_eq!(tokio::fs::read(&secret_file).await.unwrap(), secret.content);
    }

    #[tokio::test]
    async fn should_delete_deployment_no_start() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);
        let secret = create_secret_req(deployment_id);
        let container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        let mut secret_ref = create_secret_ref_req(container.id.0, deployment_id, secret.id.0);
        secret_ref.uid = None;
        secret_ref.gid = None;

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        expect_image(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );
        expect_network(network.id.0, &mut seq, &mut device, &mut client);
        expect_volume(volume.id.0, &mut seq, &mut device, &mut client);
        expect_other_res(
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
            &mut seq,
            &mut device,
        );
        expect_available_secret_send_status(
            &mut device,
            &mut seq,
            &secret.id.0,
            PropertySecretStatus::Received,
        );
        expect_container(container.id.0, &mut seq, &mut device, &mut client);
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Received,
        );
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Missing,
        );

        let endpoint = format!("/{}/status", deployment_id);
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, value| {
                interface == "io.edgehog.devicemanager.apps.AvailableDeployments"
                    && path == endpoint
                    && *value == DeploymentStatus::Stopped.to_string()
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

        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .return_once(|_, _| Err(not_found_response()));

        let container_prop = AvailableContainer::new(&container.id);
        expect_available_container_send(
            &mut device,
            &mut seq,
            &container_prop,
            ContainerStatus::Missing,
        );

        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Missing,
        );
        expect_available_secret_ref_unset(&mut device, &mut seq, &secret_ref.id.0);
        expect_available_secret_unset(&mut device, &mut seq, &secret.id.0);

        expect_available_container_unset(&mut device, &mut seq, &container.id);

        client
            .expect_inspect_volume()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(volume.id.to_string()))
            .returning(|_| Err(not_found_response()));

        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{}/status", volume.id)),
                predicate::eq(AstarteData::from(AvailableVolumeStatus::Missing)),
            )
            .returning(|_, _, _| Ok(()));
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{}/created", volume.id)),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{}/status", volume.id)),
            )
            .returning(|_, _| Ok(()));
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{}/created", volume.id)),
            )
            .returning(|_, _| Ok(()));

        client
            .expect_inspect_network()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(network.id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_network_send_status(
            &mut device,
            &mut seq,
            &network.id.0,
            AvailableNetworkStatus::Missing,
        );

        expect_available_network_unset(&mut device, &mut seq, &network.id.0);

        expect_fetch_image(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );

        expect_available_image_unset(&mut device, &mut seq, &Uuid::from(image.id));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeviceMappings"),
                predicate::eq(format!("/{}/present", device_mapping.id)),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeviceRequests"),
                predicate::eq(format!("/{}/present", device_request.id)),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableFileBinds"),
                predicate::eq(format!("/{}/present", file_bind.id)),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableEnvFiles"),
                predicate::eq(format!("/{}/present", env_file.id)),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{}/status", deployment_id)),
            )
            .returning(|_, _| Ok(()));

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        // image
        let create_image_req = create_image_request_event(&image);

        let req = ContainerRequest::from_event(create_image_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Network
        let create_network_req = create_network_request_event(&network);
        let req = ContainerRequest::from_event(create_network_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Volume
        let create_volume_req = create_volume_request_event(&volume);
        let req = ContainerRequest::from_event(create_volume_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Device mapping
        let create_device_mapping_req = create_device_mapping_request_event(&device_mapping);
        let req = ContainerRequest::from_event(create_device_mapping_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Device request
        let create_device_request_req = create_device_request_event(&device_request);
        let req = ContainerRequest::from_event(create_device_request_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // File bind
        let create_file_bind_req = create_file_bind_event(&file_bind);
        let req = ContainerRequest::from_event(create_file_bind_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Env file
        let create_env_file_req = create_env_file_event(&env_file);
        let req = ContainerRequest::from_event(create_env_file_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Secret
        let create_secret_req_ev = create_secret_event(&secret);
        let req = ContainerRequest::from_event(create_secret_req_ev).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Container
        let create_container_req = create_container_request_event(&container);

        let req = ContainerRequest::from_event(create_container_req).unwrap();

        handle.on_event(&cancel, req).await.unwrap();

        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        // Secret ref
        let create_secret_ref_req_ev = create_secret_ref_event(&secret_ref);
        let req = ContainerRequest::from_event(create_secret_ref_req_ev).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        let create_deployment_req = create_deployment_request_event(
            &deployment_id.to_string(),
            &[&container.id.to_string()],
        );

        let deployment_req = ContainerRequest::from_event(create_deployment_req).unwrap();

        let delete = ContainerRequest::DeploymentCommand(DeploymentCommand {
            id: deployment_id,
            command: CommandValue::Delete,
        });

        handle.on_event(&cancel, deployment_req).await.unwrap();
        handle.on_event(&cancel, delete).await.unwrap();

        let deployment_event = events.recv().await.unwrap();
        service.on_event(deployment_event).await;

        info!("delete event");

        let delete_event = events.recv().await.unwrap();
        service.on_event(delete_event).await;

        assert!(
            service
                .store
                .find_secret_ref(secret_ref.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .store
                .find_secret(secret.id.0)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_delete_deployment_preserving_shared_secret() {
        use crate::requests::deployment::CreateDeployment;
        use crate::requests::{ReqUuid, VecReqUuid};

        let tempdir = TempDir::new().unwrap();

        let deployment_1_id = Uuid::new_v4();
        let deployment_2_id = Uuid::new_v4();

        let image = create_image_req(deployment_1_id);
        let volume = create_volume_req(deployment_1_id);
        let network = create_network_req(deployment_1_id);
        let device_mapping = create_device_mapping_req(deployment_1_id);
        let device_request = create_device_request(deployment_1_id);
        let file_bind = create_file_bind_req(deployment_1_id);
        let env_file = create_env_file_req(deployment_1_id);

        let mut container_1 = create_container_req(
            deployment_1_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        container_1.network_ids = None;
        container_1.volume_ids = None;
        container_1.device_mapping_ids = None;
        container_1.device_request_ids = None;
        container_1.file_bind_ids = None;
        container_1.env_file_ids = None;

        let mut container_2 = create_container_req(
            deployment_2_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        container_2.network_ids = None;
        container_2.volume_ids = None;
        container_2.device_mapping_ids = None;
        container_2.device_request_ids = None;
        container_2.file_bind_ids = None;
        container_2.env_file_ids = None;

        let secret = create_secret_req(deployment_1_id);
        let mut secret_ref_1 =
            create_secret_ref_req(container_1.id.0, deployment_1_id, secret.id.0);
        secret_ref_1.uid = None;
        secret_ref_1.gid = None;
        let mut secret_ref_2 =
            create_secret_ref_req(container_2.id.0, deployment_2_id, secret.id.0);
        secret_ref_2.uid = None;
        secret_ref_2.gid = None;

        // Pre-create secret_ref_1 file on disk so remove + SecretRefResource::down deletes it.
        let secret_dir = SecretRefResource::secret_ref_dir(tempdir.path());
        tokio::fs::create_dir_all(&secret_dir).await.unwrap();
        let secret_file_1 = SecretRefResource::file_path(tempdir.path(), secret_ref_1.id.0);
        tokio::fs::write(&secret_file_1, &secret.content)
            .await
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            tokio::fs::set_permissions(&secret_file_1, std::fs::Permissions::from_mode(0o444))
                .await
                .unwrap();
        }

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.DeploymentEvent"),
                predicate::eq(format!("/{deployment_1_id}")),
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

        let running_inspect = bollard::models::ContainerInspectResponse {
            id: Some("local-container-id-1".to_string()),
            image: Some(
                "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"
                    .to_string(),
            ),
            restart_count: Some(0),
            state: Some(bollard::models::ContainerState {
                status: Some(bollard::models::ContainerStateStatusEnum::RUNNING),
                exit_code: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let running_prop = AvailableContainer::with_inspect(&container_1.id, &running_inspect);

        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(container_1.id.to_string()),
                predicate::always(),
            )
            .return_once(move |_, _| Ok(running_inspect));

        expect_available_container_send(
            &mut device,
            &mut seq,
            &running_prop,
            ContainerStatus::Running,
        );

        expect_available_container_send_status(
            &mut device,
            &mut seq,
            &container_1.id,
            ContainerStatus::Stopping,
        );

        client
            .expect_stop_container()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("local-container-id-1".to_string()),
                predicate::always(),
            )
            .returning(|_, _| Ok(StopContainerResult::Stopped));

        expect_available_container_send_status(
            &mut device,
            &mut seq,
            &container_1.id,
            ContainerStatus::Deleting,
        );

        client
            .expect_remove_container()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("local-container-id-1".to_string()),
                predicate::always(),
            )
            .returning(|_, _| Ok(()));

        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref_1.id.0,
            PropertySecretRefStatus::Available,
        );
        expect_available_secret_ref_unset(&mut device, &mut seq, &secret_ref_1.id.0);

        // No SecretResource::unset expectation here: secret is shared with deployment_2.
        expect_available_container_unset(&mut device, &mut seq, &container_1.id);

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_1_id}/status")),
            )
            .returning(|_, _| Ok(()));

        let (mut service, _handle, _events) = mock_service(&tempdir, client, device).await;

        service.store.create_image(image).await.unwrap();
        service.store.create_secret(secret.clone()).await.unwrap();
        service
            .store
            .create_container(Box::new(container_1.clone()))
            .await
            .unwrap();
        service
            .store
            .create_container(Box::new(container_2.clone()))
            .await
            .unwrap();
        service
            .store
            .create_secret_ref(secret_ref_1.clone())
            .await
            .unwrap();
        service
            .store
            .create_secret_ref(secret_ref_2.clone())
            .await
            .unwrap();
        service
            .store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_1_id),
                containers: VecReqUuid(vec![container_1.id]),
            })
            .await
            .unwrap();
        service
            .store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_2_id),
                containers: VecReqUuid(vec![container_2.id]),
            })
            .await
            .unwrap();

        service.delete(deployment_1_id).await;

        assert!(!tokio::fs::try_exists(&secret_file_1).await.unwrap());
        assert!(
            service
                .store
                .find_secret_ref(secret_ref_1.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .store
                .find_container(container_1.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .store
                .find_secret(secret.id.0)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            service
                .store
                .find_secret_ref(secret_ref_2.id.0)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn should_delete_incomplete_deployment_with_missing_resources() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);
        let container_1 = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        let missing_container_id = crate::requests::ReqUuid(Uuid::new_v4());

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        // Container 1 is published (its child resources are all Missing)
        let container_prop = AvailableContainer::new(&container_1.id);
        expect_available_container_send(
            &mut device,
            &mut seq,
            &container_prop,
            ContainerStatus::Received,
        );

        // Deployment is published
        let endpoint = format!("/{deployment_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, value| {
                interface == "io.edgehog.devicemanager.apps.AvailableDeployments"
                    && path == endpoint
                    && *value == DeploymentStatus::Stopped.to_string()
            })
            .returning(|_, _, _| Ok(()));

        // Deployment Deleting event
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

        // Container 1 is Published (with missing deps), so its Astarte property is unset.
        // Container 2 and all child resources are Missing, so none of them unset Astarte properties.
        expect_available_container_unset(&mut device, &mut seq, &container_1.id);

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_id}/status")),
            )
            .returning(|_, _| Ok(()));

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        let create_container_req = create_container_request_event(&container_1);
        let req = ContainerRequest::from_event(create_container_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let event = events.recv().await.unwrap();
        service.on_event(event).await;

        let create_deployment_req = create_deployment_request_event(
            &deployment_id.to_string(),
            &[
                &container_1.id.to_string(),
                &missing_container_id.to_string(),
            ],
        );
        let deployment_req = ContainerRequest::from_event(create_deployment_req).unwrap();
        handle.on_event(&cancel, deployment_req).await.unwrap();
        let deployment_event = events.recv().await.unwrap();
        service.on_event(deployment_event).await;

        let delete = ContainerRequest::DeploymentCommand(DeploymentCommand {
            id: deployment_id,
            command: CommandValue::Delete,
        });
        handle.on_event(&cancel, delete).await.unwrap();
        let delete_event = events.recv().await.unwrap();
        service.on_event(delete_event).await;

        // Verify all unused Missing rows were cleaned up from SQLite
        assert!(
            !service
                .store
                .is_container_missing(missing_container_id.0)
                .await
                .unwrap()
        );
        assert!(
            !service
                .store
                .check_container_exists(container_1.id.0)
                .await
                .unwrap()
        );
        assert!(!service.store.is_image_missing(image.id.0).await.unwrap());
        assert!(
            !service
                .store
                .is_network_missing(network.id.0)
                .await
                .unwrap()
        );
        assert!(!service.store.is_volume_missing(volume.id.0).await.unwrap());
        assert!(
            !service
                .store
                .is_device_mapping_missing(device_mapping.id.0)
                .await
                .unwrap()
        );
        assert!(
            !service
                .store
                .is_device_request_missing(device_request.id.0)
                .await
                .unwrap()
        );
        assert!(
            !service
                .store
                .is_file_bind_missing(file_bind.id.0)
                .await
                .unwrap()
        );
        assert!(
            !service
                .store
                .is_env_file_missing(env_file.id.0)
                .await
                .unwrap()
        );
        assert!(
            service
                .store
                .load_deployment_containers(deployment_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_not_delete_missing_volume_on_volume_command() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);
        let container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        // Cloned device for ServiceHandle: receives VolumeEvent::Error from persist_volume_request
        let volume_id = volume.id.0;
        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(move || {
                let mut handle_device = MockDeviceClient::new();
                handle_device
                    .expect_send_object_with_timestamp()
                    .once()
                    .withf(move |interface, path, obj, _| {
                        interface == "io.edgehog.devicemanager.apps.VolumeEvent"
                            && path == format!("/{volume_id}")
                            && obj.get("status") == Some(&AstarteData::from("Error"))
                    })
                    .returning(|_, _, _, _| Ok(()));
                handle_device
            });

        // Container 1 is published (its referenced volume is Missing)
        expect_available_container_send(
            &mut device,
            &mut seq,
            &AvailableContainer::new(&container.id),
            ContainerStatus::Received,
        );

        // VolumeCommand::Delete on Missing volume triggers VolumeResource::on_error (not deletion)
        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, obj, _| {
                interface == "io.edgehog.devicemanager.apps.VolumeEvent"
                    && path == format!("/{volume_id}")
                    && obj.get("status") == Some(&AstarteData::from("Error"))
            })
            .returning(|_, _, _, _| Ok(()));
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{volume_id}/status")),
                predicate::eq(AstarteData::from(AvailableVolumeStatus::Error)),
            )
            .returning(|_, _, _| Ok(()));
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableVolumes"),
                predicate::eq(format!("/{volume_id}/created")),
                predicate::eq(AstarteData::Boolean(false)),
            )
            .returning(|_, _, _| Ok(()));

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        let mut minimal_container = container.clone();
        minimal_container.network_ids = None;
        minimal_container.device_mapping_ids = None;
        minimal_container.device_request_ids = None;
        minimal_container.file_bind_ids = None;
        minimal_container.env_file_ids = None;

        let container_req =
            ContainerRequest::from_event(create_container_request_event(&minimal_container))
                .unwrap();
        handle.on_event(&cancel, container_req).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        let vol_cmd = ContainerRequest::VolumeCommand(VolumeCommand {
            volume_id,
            command: volume::CommandValue::Delete,
        });
        handle.on_event(&cancel, vol_cmd).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        // Volume must remain Missing and container must still be incomplete (cannot fetch without volume)
        assert!(service.store.is_volume_missing(volume_id).await.unwrap());
        assert!(
            service
                .store
                .find_container(minimal_container.id.0)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_delete_incomplete_deployment_with_network_options() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let network_id = Uuid::new_v4();
        let network_options = create_network_options_req(deployment_id, container_id, network_id);

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        // 1. NetworkOptions published
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworkOptions"),
                predicate::eq(format!("/{}/status", network_options.id)),
                predicate::eq(AstarteData::from(AvailableNetworkOptionsStatus::Present)),
            )
            .returning(|_, _, _| Ok(()));

        // 2. Deployment published
        let endpoint = format!("/{deployment_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, value| {
                interface == "io.edgehog.devicemanager.apps.AvailableDeployments"
                    && path == endpoint
                    && *value == DeploymentStatus::Stopped.to_string()
            })
            .returning(|_, _, _| Ok(()));

        // 3. Deployment Deleting event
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

        // 4. NetworkOptions unset before Missing container and Missing network are deleted from store
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworkOptions"),
                predicate::eq(format!("/{}/status", network_options.id)),
            )
            .returning(|_, _| Ok(()));

        // 5. Deployment unset
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_id}/status")),
            )
            .returning(|_, _| Ok(()));

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        // Receive NetworkOptions BEFORE container and network exist
        let net_opts_req =
            ContainerRequest::from_event(create_network_options_request_event(&network_options))
                .unwrap();
        handle.on_event(&cancel, net_opts_req).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        let create_deployment_req = create_deployment_request_event(
            &deployment_id.to_string(),
            &[&container_id.to_string()],
        );
        let deployment_req = ContainerRequest::from_event(create_deployment_req).unwrap();
        handle.on_event(&cancel, deployment_req).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        let delete = ContainerRequest::DeploymentCommand(DeploymentCommand {
            id: deployment_id,
            command: CommandValue::Delete,
        });
        handle.on_event(&cancel, delete).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        // Verify network_options, missing container, and missing network are all cleaned up
        assert!(
            !service
                .store
                .is_container_missing(container_id)
                .await
                .unwrap()
        );
        assert!(!service.store.is_network_missing(network_id).await.unwrap());
        assert!(
            service
                .store
                .load_deployment_containers(deployment_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_delete_incomplete_deployment_with_secret_refs() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let secret_id = Uuid::new_v4();
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret_id);

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        // 1. SecretRef published (Received only, since Secret is Missing)
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Received,
        );

        // 2. Deployment published
        let endpoint = format!("/{deployment_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, value| {
                interface == "io.edgehog.devicemanager.apps.AvailableDeployments"
                    && path == endpoint
                    && *value == DeploymentStatus::Stopped.to_string()
            })
            .returning(|_, _, _| Ok(()));

        // 3. Deployment Deleting event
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

        // 4. SecretRef unset (Missing secret and Missing container do not unset Astarte properties)
        expect_available_secret_ref_unset(&mut device, &mut seq, &secret_ref.id.0);

        // 5. Deployment unset
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_id}/status")),
            )
            .returning(|_, _| Ok(()));

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        // Receive SecretRef BEFORE container and secret exist
        let secret_ref_req =
            ContainerRequest::from_event(create_secret_ref_event(&secret_ref)).unwrap();
        handle.on_event(&cancel, secret_ref_req).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        let create_deployment_req = create_deployment_request_event(
            &deployment_id.to_string(),
            &[&container_id.to_string()],
        );
        let deployment_req = ContainerRequest::from_event(create_deployment_req).unwrap();
        handle.on_event(&cancel, deployment_req).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        let delete = ContainerRequest::DeploymentCommand(DeploymentCommand {
            id: deployment_id,
            command: CommandValue::Delete,
        });
        handle.on_event(&cancel, delete).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        assert!(
            !service
                .store
                .is_container_missing(container_id)
                .await
                .unwrap()
        );
        assert!(!service.store.is_secret_missing(secret_id).await.unwrap());
        assert!(
            service
                .store
                .find_secret_ref(secret_ref.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .store
                .load_deployment_containers(deployment_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_delete_incomplete_deployment_with_container_and_missing_secret() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let network = create_network_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);
        let mut container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        container.network_ids = None;
        container.volume_ids = None;
        container.device_mapping_ids = None;
        container.device_request_ids = None;
        container.file_bind_ids = None;
        container.env_file_ids = None;

        let secret_id = Uuid::new_v4();
        let secret_ref = create_secret_ref_req(container.id.0, deployment_id, secret_id);

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        // 1. Container published (image + secret are Missing -> Received only)
        expect_available_container_send(
            &mut device,
            &mut seq,
            &AvailableContainer::new(&container.id),
            ContainerStatus::Received,
        );

        // 2. SecretRef published (secret is Missing -> Received only)
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref.id.0,
            PropertySecretRefStatus::Received,
        );

        // 3. Deployment published
        let endpoint = format!("/{deployment_id}/status");
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, value| {
                interface == "io.edgehog.devicemanager.apps.AvailableDeployments"
                    && path == endpoint
                    && *value == DeploymentStatus::Stopped.to_string()
            })
            .returning(|_, _, _| Ok(()));

        // 4. Deployment Deleting event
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

        // 5. SecretRef unset, then Container unset (Missing image & secret do not unset Astarte)
        expect_available_secret_ref_unset(&mut device, &mut seq, &secret_ref.id.0);
        expect_available_container_unset(&mut device, &mut seq, &container.id);

        // 6. Deployment unset
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_id}/status")),
            )
            .returning(|_, _| Ok(()));

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        let req = ContainerRequest::from_event(create_container_request_event(&container)).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        let req = ContainerRequest::from_event(create_secret_ref_event(&secret_ref)).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        let create_deployment_req = create_deployment_request_event(
            &deployment_id.to_string(),
            &[&container.id.to_string()],
        );
        let req = ContainerRequest::from_event(create_deployment_req).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        let delete = ContainerRequest::DeploymentCommand(DeploymentCommand {
            id: deployment_id,
            command: CommandValue::Delete,
        });
        handle.on_event(&cancel, delete).await.unwrap();
        let ev = events.recv().await.unwrap();
        service.on_event(ev).await;

        assert!(!service.store.is_secret_missing(secret_id).await.unwrap());
        assert!(!service.store.is_image_missing(image.id.0).await.unwrap());
        assert!(
            !service
                .store
                .check_container_exists(container.id.0)
                .await
                .unwrap()
        );
        assert!(
            service
                .store
                .find_secret_ref(secret_ref.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .store
                .load_deployment_containers(deployment_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_delete_deployment_with_externally_removed_container() {
        use crate::requests::deployment::CreateDeployment;
        use crate::requests::{ReqUuid, VecReqUuid};
        use edgehog_store::models::containers::container::ContainerStatus as StoreContainerStatus;

        let tempdir = TempDir::new().unwrap();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);

        let mut container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        container.network_ids = None;
        container.volume_ids = None;
        container.device_mapping_ids = None;
        container.device_request_ids = None;
        container.file_bind_ids = None;
        container.env_file_ids = None;

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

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

        // Container has stale local_id; both local_id and UUID name return 404
        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("stale-local-id"), predicate::always())
            .returning(|_, _| Err(not_found_response()));
        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(container.id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_container_send(
            &mut device,
            &mut seq,
            &AvailableContainer::new(&container.id),
            ContainerStatus::Missing,
        );
        expect_available_container_unset(&mut device, &mut seq, &container.id);

        client
            .expect_inspect_image()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(image.reference.clone()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&Uuid::from(image.id)),
            AvailableImageStatus::Missing,
        );
        expect_available_image_unset(&mut device, &mut seq, &Uuid::from(image.id));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_id}/status")),
            )
            .returning(|_, _| Ok(()));

        let (mut service, _handle, _events) = mock_service(&tempdir, client, device).await;

        service.store.create_image(image.clone()).await.unwrap();
        service
            .store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        service
            .store
            .update_container_local_id(container.id.0, Some("stale-local-id".to_string()))
            .await
            .unwrap();
        service
            .store
            .update_container_status(container.id.0, StoreContainerStatus::Running)
            .await
            .unwrap();
        service
            .store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_id),
                containers: VecReqUuid(vec![container.id]),
            })
            .await
            .unwrap();

        service.delete(deployment_id).await;

        assert!(
            !service
                .store
                .check_container_exists(container.id.0)
                .await
                .unwrap()
        );
        assert!(
            service
                .store
                .find_image(image.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .store
                .load_deployment_containers(deployment_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_delete_deployment_with_created_container_and_missing_secret() {
        use crate::requests::deployment::CreateDeployment;
        use crate::requests::{ReqUuid, VecReqUuid};
        use edgehog_store::models::containers::container::ContainerStatus as StoreContainerStatus;

        let tempdir = TempDir::new().unwrap();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);

        let mut container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        container.network_ids = None;
        container.volume_ids = None;
        container.device_mapping_ids = None;
        container.device_request_ids = None;
        container.file_bind_ids = None;
        container.env_file_ids = None;

        let secret_id = Uuid::new_v4();
        let secret_ref = create_secret_ref_req(container.id.0, deployment_id, secret_id);

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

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

        let running_inspect = bollard::models::ContainerInspectResponse {
            id: Some("local-container-id".to_string()),
            image: Some(
                "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"
                    .to_string(),
            ),
            restart_count: Some(0),
            state: Some(bollard::models::ContainerState {
                status: Some(bollard::models::ContainerStateStatusEnum::RUNNING),
                exit_code: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let running_prop = AvailableContainer::with_inspect(&container.id, &running_inspect);

        // Even though secret is Missing, container has local_id so runtime removal must run
        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-container-id"), predicate::always())
            .return_once(move |_, _| Ok(running_inspect));

        expect_available_container_send(
            &mut device,
            &mut seq,
            &running_prop,
            ContainerStatus::Running,
        );
        expect_available_container_send_status(
            &mut device,
            &mut seq,
            &container.id,
            ContainerStatus::Stopping,
        );

        client
            .expect_stop_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-container-id"), predicate::always())
            .returning(|_, _| Ok(StopContainerResult::Stopped));

        expect_available_container_send_status(
            &mut device,
            &mut seq,
            &container.id,
            ContainerStatus::Deleting,
        );

        client
            .expect_remove_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-container-id"), predicate::always())
            .returning(|_, _| Ok(()));

        expect_available_secret_ref_unset(&mut device, &mut seq, &secret_ref.id.0);
        expect_available_container_unset(&mut device, &mut seq, &container.id);

        client
            .expect_inspect_image()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(image.reference.clone()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&Uuid::from(image.id)),
            AvailableImageStatus::Missing,
        );
        expect_available_image_unset(&mut device, &mut seq, &Uuid::from(image.id));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_id}/status")),
            )
            .returning(|_, _| Ok(()));

        let (mut service, _handle, _events) = mock_service(&tempdir, client, device).await;

        service.store.create_image(image.clone()).await.unwrap();
        service
            .store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        service
            .store
            .update_container_local_id(container.id.0, Some("local-container-id".to_string()))
            .await
            .unwrap();
        service
            .store
            .update_container_status(container.id.0, StoreContainerStatus::Running)
            .await
            .unwrap();
        service
            .store
            .create_secret_ref(secret_ref.clone())
            .await
            .unwrap();
        service
            .store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_id),
                containers: VecReqUuid(vec![container.id]),
            })
            .await
            .unwrap();

        service.delete(deployment_id).await;

        assert!(!service.store.is_secret_missing(secret_id).await.unwrap());
        assert!(
            service
                .store
                .find_secret_ref(secret_ref.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !service
                .store
                .check_container_exists(container.id.0)
                .await
                .unwrap()
        );
        assert!(
            service
                .store
                .find_image(image.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .store
                .load_deployment_containers(deployment_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_delete_deployment_when_container_disappears_during_stop() {
        use crate::requests::deployment::CreateDeployment;
        use crate::requests::{ReqUuid, VecReqUuid};
        use edgehog_store::models::containers::container::ContainerStatus as StoreContainerStatus;

        let tempdir = TempDir::new().unwrap();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);

        let mut container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        container.network_ids = None;
        container.volume_ids = None;
        container.device_mapping_ids = None;
        container.device_request_ids = None;
        container.file_bind_ids = None;
        container.env_file_ids = None;

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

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

        let running_inspect = bollard::models::ContainerInspectResponse {
            id: Some("local-container-id".to_string()),
            image: Some(
                "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"
                    .to_string(),
            ),
            restart_count: Some(0),
            state: Some(bollard::models::ContainerState {
                status: Some(bollard::models::ContainerStateStatusEnum::RUNNING),
                exit_code: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let running_prop = AvailableContainer::with_inspect(&container.id, &running_inspect);

        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-container-id"), predicate::always())
            .return_once(move |_, _| Ok(running_inspect));

        expect_available_container_send(
            &mut device,
            &mut seq,
            &running_prop,
            ContainerStatus::Running,
        );
        expect_available_container_send_status(
            &mut device,
            &mut seq,
            &container.id,
            ContainerStatus::Stopping,
        );

        client
            .expect_stop_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-container-id"), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        // remove_container must not be called after stop returns 404
        expect_available_container_unset(&mut device, &mut seq, &container.id);

        client
            .expect_inspect_image()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(image.reference.clone()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&Uuid::from(image.id)),
            AvailableImageStatus::Missing,
        );
        expect_available_image_unset(&mut device, &mut seq, &Uuid::from(image.id));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_id}/status")),
            )
            .returning(|_, _| Ok(()));

        let (mut service, _handle, _events) = mock_service(&tempdir, client, device).await;

        service.store.create_image(image.clone()).await.unwrap();
        service
            .store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        service
            .store
            .update_container_local_id(container.id.0, Some("local-container-id".to_string()))
            .await
            .unwrap();
        service
            .store
            .update_container_status(container.id.0, StoreContainerStatus::Running)
            .await
            .unwrap();
        service
            .store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_id),
                containers: VecReqUuid(vec![container.id]),
            })
            .await
            .unwrap();

        service.delete(deployment_id).await;

        assert!(
            !service
                .store
                .check_container_exists(container.id.0)
                .await
                .unwrap()
        );
        assert!(
            service
                .store
                .find_image(image.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .store
                .load_deployment_containers(deployment_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_delete_deployment_when_removal_already_in_progress() {
        use crate::requests::deployment::CreateDeployment;
        use crate::requests::{ReqUuid, VecReqUuid};
        use bollard::errors::Error as BollardError;
        use edgehog_store::models::containers::container::ContainerStatus as StoreContainerStatus;

        let tempdir = TempDir::new().unwrap();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);

        let mut container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        container.network_ids = None;
        container.volume_ids = None;
        container.device_mapping_ids = None;
        container.device_request_ids = None;
        container.file_bind_ids = None;
        container.env_file_ids = None;

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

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

        let running_inspect = bollard::models::ContainerInspectResponse {
            id: Some("local-container-id".to_string()),
            image: Some(
                "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"
                    .to_string(),
            ),
            restart_count: Some(0),
            state: Some(bollard::models::ContainerState {
                status: Some(bollard::models::ContainerStateStatusEnum::RUNNING),
                exit_code: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let running_prop = AvailableContainer::with_inspect(&container.id, &running_inspect);

        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-container-id"), predicate::always())
            .return_once(move |_, _| Ok(running_inspect));

        expect_available_container_send(
            &mut device,
            &mut seq,
            &running_prop,
            ContainerStatus::Running,
        );
        expect_available_container_send_status(
            &mut device,
            &mut seq,
            &container.id,
            ContainerStatus::Stopping,
        );

        client
            .expect_stop_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-container-id"), predicate::always())
            .returning(|_, _| Ok(StopContainerResult::Stopped));

        expect_available_container_send_status(
            &mut device,
            &mut seq,
            &container.id,
            ContainerStatus::Deleting,
        );

        client
            .expect_remove_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-container-id"), predicate::always())
            .returning(|_, _| {
                Err(BollardError::DockerResponseServerError {
                    status_code: 409,
                    message: "removal of container local-container-id is already in progress"
                        .to_string(),
                })
            });

        // wait_for_removal polls inspect until 404
        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("local-container-id"), predicate::always())
            .returning(|_, _| Err(not_found_response()));
        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(container.id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_container_unset(&mut device, &mut seq, &container.id);

        client
            .expect_inspect_image()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(image.reference.clone()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&Uuid::from(image.id)),
            AvailableImageStatus::Missing,
        );
        expect_available_image_unset(&mut device, &mut seq, &Uuid::from(image.id));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_id}/status")),
            )
            .returning(|_, _| Ok(()));

        let (mut service, _handle, _events) = mock_service(&tempdir, client, device).await;

        service.store.create_image(image.clone()).await.unwrap();
        service
            .store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        service
            .store
            .update_container_local_id(container.id.0, Some("local-container-id".to_string()))
            .await
            .unwrap();
        service
            .store
            .update_container_status(container.id.0, StoreContainerStatus::Running)
            .await
            .unwrap();
        service
            .store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_id),
                containers: VecReqUuid(vec![container.id]),
            })
            .await
            .unwrap();

        service.delete(deployment_id).await;

        assert!(
            !service
                .store
                .check_container_exists(container.id.0)
                .await
                .unwrap()
        );
        assert!(
            service
                .store
                .find_image(image.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .store
                .load_deployment_containers(deployment_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_stop_deployment_when_container_never_created() {
        use crate::requests::deployment::CreateDeployment;
        use crate::requests::{ReqUuid, VecReqUuid};
        use edgehog_store::models::containers::container::ContainerStatus as StoreContainerStatus;

        let tempdir = TempDir::new().unwrap();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let network = create_network_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);

        let mut container = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        container.network_ids = None;
        container.volume_ids = None;
        container.device_mapping_ids = None;
        container.device_request_ids = None;
        container.file_bind_ids = None;
        container.env_file_ids = None;

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::new);

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.DeploymentEvent"),
                predicate::eq(format!("/{deployment_id}")),
                predicate::eq(AstarteObject::from_iter([
                    ("status".to_string(), AstarteData::from("Stopping")),
                    ("message".to_string(), AstarteData::from("")),
                    (
                        "addInfo".to_string(),
                        AstarteData::from(Vec::<String>::new()),
                    ),
                ])),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        client
            .expect_inspect_container()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(container.id.to_string()), predicate::always())
            .returning(|_, _| Err(not_found_response()));

        expect_available_container_send(
            &mut device,
            &mut seq,
            &AvailableContainer::new(&container.id),
            ContainerStatus::Missing,
        );

        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableDeployments"),
                predicate::eq(format!("/{deployment_id}/status")),
                predicate::eq(AstarteData::from(DeploymentStatus::Stopped.to_string())),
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
                    ("status".to_string(), AstarteData::from("Stopped")),
                    ("message".to_string(), AstarteData::from("")),
                    (
                        "addInfo".to_string(),
                        AstarteData::from(Vec::<String>::new()),
                    ),
                ])),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        let (mut service, _handle, _events) = mock_service(&tempdir, client, device).await;

        service.store.create_image(image).await.unwrap();
        service
            .store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        service
            .store
            .update_container_status(container.id.0, StoreContainerStatus::Published)
            .await
            .unwrap();
        service
            .store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_id),
                containers: VecReqUuid(vec![container.id]),
            })
            .await
            .unwrap();

        service.stop(deployment_id).await;

        assert!(
            service
                .store
                .load_containers_in_state(vec![StoreContainerStatus::Stopped])
                .await
                .unwrap()
                .is_empty()
        );
    }
}
