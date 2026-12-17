// This file is part of Edgehog.
//
// Copyright 2025, 2026 SECO Mind Srl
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

use diesel::dsl::exists;
use diesel::{
    BoolExpressionMethods, CombineDsl, ExpressionMethods, NullableExpressionMethods, QueryDsl,
    RunQueryDsl, SqliteConnection, delete, insert_or_ignore_into, select, update,
};
use edgehog_store::conversions::SqlUuid;
use edgehog_store::db::HandleError;
use edgehog_store::models::QueryModel;
use edgehog_store::models::containers::container::{Container, ContainerStatus};
use edgehog_store::models::containers::deployment::{
    Deployment, DeploymentContainer, DeploymentStatus,
};
use edgehog_store::models::containers::device_mapping::DeviceMappingStatus;
use edgehog_store::models::containers::device_request::DeviceRequestStatus;
use edgehog_store::models::containers::file_bind::{EnvFileStatus, FileBindStatus};
use edgehog_store::models::containers::image::ImageStatus;
use edgehog_store::models::containers::network::NetworkStatus;
use edgehog_store::models::containers::network_options::NetworkOptionsStatus;
use edgehog_store::models::containers::secret::SecretStatus;
use edgehog_store::models::containers::secret_ref::SecretRefStatus;
use edgehog_store::models::containers::volume::VolumeStatus;
use edgehog_store::schema::containers::{
    container_device_mappings, container_device_requests, container_env_files,
    container_file_binds, container_networks, container_volumes, containers, deployment_containers,
    deployments, device_mappings, device_requests, env_files, file_binds, images, network_options,
    networks, secret_refs, secrets, volumes,
};
use itertools::Itertools;
use tracing::{debug, instrument};
use uuid::Uuid;

use crate::requests::deployment::{CreateDeployment, DeploymentUpdate};
use crate::resource::deployment::Deployment as DeploymentResource;

use super::{Result, StateStore};

impl StateStore {
    /// Stores a received deployment
    #[instrument(skip_all, fields(%deployment.id))]
    pub(crate) async fn create_deployment(&self, deployment: CreateDeployment) -> Result<()> {
        let containers = deployment.containers.iter().map(SqlUuid::new).collect_vec();
        let deployment = Deployment::from(deployment);

        self.handle
            .for_write(move |writer| {
                let modified = insert_or_ignore_into(deployments::table)
                    .values(&deployment)
                    .execute(writer)?;

                if modified == 0 {
                    return Ok(());
                }

                for (idx, container_id) in containers.into_iter().enumerate() {
                    let idx = i64::try_from(idx).map_err(|error|{
                        tracing::error!(%error, %container_id, "couldn't convert index for deployment's container");

                        HandleError::Application(error.into())
                    })?;

                    insert_or_ignore_into(containers::table)
                        .values(Container::missing(container_id))
                        .execute(writer)?;

                    insert_or_ignore_into(deployment_containers::table)
                        .values(DeploymentContainer {
                            deployment_id: deployment.id,
                            container_id,
                            idx,
                        })
                        .execute(writer)?;
                }

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Updates the status of a deployment
    #[instrument(skip(self))]
    pub(crate) async fn update_deployment_status(
        &self,
        id: Uuid,
        status: DeploymentStatus,
    ) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(Deployment::find_id(&SqlUuid::new(id)))
                    .set(deployments::status.eq(status))
                    .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    pub(crate) async fn delete_deployment(&self, id: Uuid) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = delete(Deployment::find_id(&SqlUuid::new(id))).execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Updates the status of two deployment atomically
    #[instrument(skip(self))]
    pub(crate) async fn deployment_update(&self, from: Uuid, to: Uuid) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let status: DeploymentStatus = Deployment::find_id(&SqlUuid::new(from))
                    .select(deployments::status)
                    .first(writer)?;

                // Do nothing if the status is not started
                match status {
                    DeploymentStatus::Started => {
                        let updated = update(Deployment::find_id(&SqlUuid::new(from)))
                            .set(deployments::status.eq(DeploymentStatus::Stopped))
                            .execute(writer)?;

                        HandleError::check_modified(updated, 1)?;

                        debug!("deployment to update set to stopped")
                    }
                    DeploymentStatus::Received
                    | DeploymentStatus::Stopped
                    | DeploymentStatus::Deleted => {
                        debug!("deployment to update is in state {status}, not setting to stopped")
                    }
                }

                let updated = update(Deployment::find_id(&SqlUuid::new(to)))
                    .set(deployments::status.eq(DeploymentStatus::Started))
                    .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    pub(crate) async fn load_deployments_in(
        &self,
        status: DeploymentStatus,
    ) -> Result<Vec<SqlUuid>> {
        let deployment = self
            .handle
            .for_read(move |reader| {
                let deployments = deployments::table
                    .filter(deployments::status.eq(status))
                    .select(deployments::id)
                    .load::<SqlUuid>(reader)?;

                Ok(deployments)
            })
            .await?;

        Ok(deployment)
    }

    /// Fetches the containers for a deployment
    #[instrument(skip(self))]
    pub(crate) async fn load_deployment_containers(
        &self,
        id: Uuid,
    ) -> Result<Option<Vec<SqlUuid>>> {
        let containers = self
            .handle
            .for_read(move |reader| {
                let id = SqlUuid::new(id);
                if !Deployment::exists(&id).get_result(reader)? {
                    return Ok(None);
                }

                let containers = deployment_containers::table
                    .inner_join(containers::table)
                    .select(deployment_containers::container_id)
                    .filter(deployment_containers::deployment_id.eq(id))
                    .filter(containers::status.ne(ContainerStatus::Missing))
                    .order_by(deployment_containers::idx)
                    .load::<SqlUuid>(reader)?;

                Ok(Some(containers))
            })
            .await?;

        Ok(containers)
    }

    pub(crate) async fn find_complete_deployment(
        &self,
        id: Uuid,
    ) -> Result<Option<DeploymentResource>> {
        let deployment = self
            .handle
            .for_read(move |reader| {
                let id = SqlUuid::new(id);

                if !Deployment::exists(&id).get_result(reader)? {
                    return Ok(None);
                }

                if !is_deployment_complete(reader, &id)? {
                    return Ok(None);
                }

                let containers = deployment_containers::table
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select((
                        deployment_containers::idx,
                        deployment_containers::container_id,
                    ))
                    .order_by(deployment_containers::idx)
                    .load::<(i64, SqlUuid)>(reader)?
                    .into_iter()
                    .map(|(idx, id)| (idx, Uuid::from(id)))
                    .collect();

                let images = deployment_containers::table
                    .inner_join(containers::table)
                    .filter(deployment_containers::deployment_id.eq(id))
                    .filter(containers::image_id.is_not_null())
                    .select(containers::image_id.assume_not_null())
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let volumes = deployment_containers::table
                    .inner_join(containers::table.inner_join(container_volumes::table))
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(container_volumes::volume_id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let networks = deployment_containers::table
                    .inner_join(containers::table.inner_join(container_networks::table))
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(container_networks::network_id)
                    .union(
                        deployment_containers::table
                            .inner_join(containers::table.inner_join(network_options::table))
                            .filter(deployment_containers::deployment_id.eq(id))
                            .select(network_options::network_id),
                    )
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let device_mappings = deployment_containers::table
                    .inner_join(containers::table.inner_join(container_device_mappings::table))
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(container_device_mappings::device_mapping_id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let device_requests = deployment_containers::table
                    .inner_join(containers::table.inner_join(container_device_requests::table))
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(container_device_requests::device_request_id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let file_binds = deployment_containers::table
                    .inner_join(containers::table.inner_join(container_file_binds::table))
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(container_file_binds::file_bind_id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let env_files = deployment_containers::table
                    .inner_join(containers::table.inner_join(container_env_files::table))
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(container_env_files::env_file_id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let network_options = deployment_containers::table
                    .inner_join(containers::table.inner_join(network_options::table))
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(network_options::id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let secrets = deployment_containers::table
                    .inner_join(containers::table.inner_join(secret_refs::table))
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(secret_refs::secret_id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let secret_refs = deployment_containers::table
                    .inner_join(containers::table.inner_join(secret_refs::table))
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(secret_refs::id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                Ok(Some(DeploymentResource {
                    containers,
                    images,
                    volumes,
                    networks,
                    device_mappings,
                    device_requests,
                    file_binds,
                    env_files,
                    network_options,
                    secrets,
                    secret_refs,
                }))
            })
            .await?;

        Ok(deployment)
    }

    pub(crate) async fn find_deployment_for_delete(
        &self,
        id: Uuid,
    ) -> Result<Option<DeploymentResource>> {
        let deployment = self
            .handle
            .for_read(move |reader| {
                let id = SqlUuid::new(id);

                if !Deployment::exists(&id).get_result(reader)? {
                    return Ok(None);
                }

                // Delete only the resources present in this deployment
                let exclusive_containers: Vec<SqlUuid> = deployment_containers::table
                    .filter(deployment_containers::deployment_id.eq(id))
                    .select(deployment_containers::container_id)
                    .except(
                        deployment_containers::table
                            .filter(deployment_containers::deployment_id.ne(id))
                            .select(deployment_containers::container_id),
                    )
                    .load::<SqlUuid>(reader)?;

                if exclusive_containers.is_empty() {
                    return Ok(Some(DeploymentResource::default()));
                }

                let containers = deployment_containers::table
                    .filter(deployment_containers::deployment_id.eq(id))
                    .filter(deployment_containers::container_id.eq_any(&exclusive_containers))
                    .select((
                        deployment_containers::idx,
                        deployment_containers::container_id,
                    ))
                    .order_by(deployment_containers::idx)
                    .load::<(i64, SqlUuid)>(reader)?
                    .into_iter()
                    .map(|(idx, id)| (idx, Uuid::from(id)))
                    .collect();

                let images = containers::table
                    .filter(containers::id.eq_any(&exclusive_containers))
                    .filter(containers::image_id.is_not_null())
                    .select(containers::image_id.assume_not_null())
                    .except(
                        containers::table
                            .filter(containers::id.ne_all(&exclusive_containers))
                            .filter(containers::image_id.is_not_null())
                            .select(containers::image_id.assume_not_null()),
                    )
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let volumes = container_volumes::table
                    .filter(container_volumes::container_id.eq_any(&exclusive_containers))
                    .select(container_volumes::volume_id)
                    .except(
                        container_volumes::table
                            .filter(container_volumes::container_id.ne_all(&exclusive_containers))
                            .select(container_volumes::volume_id),
                    )
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let networks = container_networks::table
                    .filter(container_networks::container_id.eq_any(&exclusive_containers))
                    .select(container_networks::network_id)
                    .union(
                        network_options::table
                            .filter(network_options::container_id.eq_any(&exclusive_containers))
                            .select(network_options::network_id),
                    )
                    .except(
                        container_networks::table
                            .filter(container_networks::container_id.ne_all(&exclusive_containers))
                            .select(container_networks::network_id),
                    )
                    .except(
                        network_options::table
                            .filter(network_options::container_id.ne_all(&exclusive_containers))
                            .select(network_options::network_id),
                    )
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let device_mappings = container_device_mappings::table
                    .filter(container_device_mappings::container_id.eq_any(&exclusive_containers))
                    .select(container_device_mappings::device_mapping_id)
                    .except(
                        container_device_mappings::table
                            .filter(
                                container_device_mappings::container_id
                                    .ne_all(&exclusive_containers),
                            )
                            .select(container_device_mappings::device_mapping_id),
                    )
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let device_requests = container_device_requests::table
                    .filter(container_device_requests::container_id.eq_any(&exclusive_containers))
                    .select(container_device_requests::device_request_id)
                    .except(
                        container_device_requests::table
                            .filter(
                                container_device_requests::container_id
                                    .ne_all(&exclusive_containers),
                            )
                            .select(container_device_requests::device_request_id),
                    )
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let file_binds = container_file_binds::table
                    .filter(container_file_binds::container_id.eq_any(&exclusive_containers))
                    .select(container_file_binds::file_bind_id)
                    .except(
                        container_file_binds::table
                            .filter(
                                container_file_binds::container_id.ne_all(&exclusive_containers),
                            )
                            .select(container_file_binds::file_bind_id),
                    )
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let env_files = container_env_files::table
                    .filter(container_env_files::container_id.eq_any(&exclusive_containers))
                    .select(container_env_files::env_file_id)
                    .except(
                        container_env_files::table
                            .filter(container_env_files::container_id.ne_all(&exclusive_containers))
                            .select(container_env_files::env_file_id),
                    )
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let network_options = network_options::table
                    .filter(network_options::container_id.eq_any(&exclusive_containers))
                    .select(network_options::id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let secrets = secret_refs::table
                    .filter(secret_refs::container_id.eq_any(&exclusive_containers))
                    .select(secret_refs::secret_id)
                    .except(
                        secret_refs::table
                            .filter(secret_refs::container_id.ne_all(&exclusive_containers))
                            .select(secret_refs::secret_id),
                    )
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                let secret_refs = secret_refs::table
                    .filter(secret_refs::container_id.eq_any(&exclusive_containers))
                    .select(secret_refs::id)
                    .load::<SqlUuid>(reader)?
                    .into_iter()
                    .map(Uuid::from)
                    .collect();

                Ok(Some(DeploymentResource {
                    containers,
                    images,
                    volumes,
                    networks,
                    device_mappings,
                    device_requests,
                    file_binds,
                    env_files,
                    network_options,
                    secrets,
                    secret_refs,
                }))
            })
            .await?;

        Ok(deployment)
    }

    /// Fetches the containers for a deployment to be stopped for an update
    #[instrument(skip(self))]
    pub(crate) async fn load_deployment_containers_update_from(
        &self,
        DeploymentUpdate { from, to }: DeploymentUpdate,
    ) -> Result<Option<Vec<SqlUuid>>> {
        let containers = self
            .handle
            .for_read(move |reader| {
                let from = SqlUuid::new(from);
                if !Deployment::exists(&from).get_result(reader)? {
                    return Ok(None);
                }

                let to = SqlUuid::new(to);

                let containers = deployment_containers::table
                    .inner_join(containers::table)
                    .select(deployment_containers::container_id)
                    .filter(deployment_containers::deployment_id.eq(from))
                    .filter(containers::status.ne(ContainerStatus::Missing))
                    // Exclude container in the update
                    .except(
                        deployment_containers::table
                            .select(deployment_containers::container_id)
                            .filter(deployment_containers::deployment_id.eq(to)),
                    )
                    .load::<SqlUuid>(reader)?;

                Ok(Some(containers))
            })
            .await?;

        Ok(containers)
    }
}

/// Check that a deployment with the given id exists, and there are no missing rows
/// for the various resources
fn is_deployment_complete(
    reader: &mut SqliteConnection,
    id: &SqlUuid,
) -> std::result::Result<bool, HandleError> {
    let has_containers = select(exists(
        deployment_containers::table.filter(deployment_containers::deployment_id.eq(id)),
    ))
    .first::<bool>(reader)?;
    if !has_containers {
        return Ok(false);
    }

    let has_missing_containers = select(exists(
        deployment_containers::table
            .inner_join(containers::table)
            .filter(deployment_containers::deployment_id.eq(id))
            .filter(
                containers::status
                    .eq(ContainerStatus::Missing)
                    .or(containers::image_id.is_null()),
            ),
    ))
    .first::<bool>(reader)?;
    if has_missing_containers {
        return Ok(false);
    }

    let has_missing_images = select(exists(
        deployment_containers::table
            .inner_join(containers::table.inner_join(images::table))
            .filter(deployment_containers::deployment_id.eq(id))
            .filter(images::status.eq(ImageStatus::Missing)),
    ))
    .first::<bool>(reader)?;
    if has_missing_images {
        return Ok(false);
    }

    let has_missing_networks = select(exists(
        deployment_containers::table
            .inner_join(
                containers::table.inner_join(container_networks::table.inner_join(networks::table)),
            )
            .filter(deployment_containers::deployment_id.eq(id))
            .filter(networks::status.eq(NetworkStatus::Missing)),
    ))
    .first::<bool>(reader)?;
    if has_missing_networks {
        return Ok(false);
    }

    let has_missing_volumes = select(exists(
        deployment_containers::table
            .inner_join(
                containers::table.inner_join(container_volumes::table.inner_join(volumes::table)),
            )
            .filter(deployment_containers::deployment_id.eq(id))
            .filter(volumes::status.eq(VolumeStatus::Missing)),
    ))
    .first::<bool>(reader)?;
    if has_missing_volumes {
        return Ok(false);
    }

    let has_missing_device_mappings =
        select(exists(
            deployment_containers::table
                .inner_join(containers::table.inner_join(
                    container_device_mappings::table.inner_join(device_mappings::table),
                ))
                .filter(deployment_containers::deployment_id.eq(id))
                .filter(device_mappings::status.eq(DeviceMappingStatus::Missing)),
        ))
        .first::<bool>(reader)?;
    if has_missing_device_mappings {
        return Ok(false);
    }

    let has_missing_device_requests =
        select(exists(
            deployment_containers::table
                .inner_join(containers::table.inner_join(
                    container_device_requests::table.inner_join(device_requests::table),
                ))
                .filter(deployment_containers::deployment_id.eq(id))
                .filter(device_requests::status.eq(DeviceRequestStatus::Missing)),
        ))
        .first::<bool>(reader)?;
    if has_missing_device_requests {
        return Ok(false);
    }

    let has_missing_file_binds = select(exists(
        deployment_containers::table
            .inner_join(
                containers::table
                    .inner_join(container_file_binds::table.inner_join(file_binds::table)),
            )
            .filter(deployment_containers::deployment_id.eq(id))
            .filter(file_binds::status.eq(FileBindStatus::Missing)),
    ))
    .first::<bool>(reader)?;
    if has_missing_file_binds {
        return Ok(false);
    }

    let has_missing_env_files = select(exists(
        deployment_containers::table
            .inner_join(
                containers::table
                    .inner_join(container_env_files::table.inner_join(env_files::table)),
            )
            .filter(deployment_containers::deployment_id.eq(id))
            .filter(env_files::status.eq(EnvFileStatus::Missing)),
    ))
    .first::<bool>(reader)?;
    if has_missing_env_files {
        return Ok(false);
    }

    let has_missing_network_options = select(exists(
        deployment_containers::table
            .inner_join(
                containers::table.inner_join(network_options::table.inner_join(networks::table)),
            )
            .filter(deployment_containers::deployment_id.eq(id))
            .filter(
                network_options::status
                    .eq(NetworkOptionsStatus::Missing)
                    .or(networks::status.eq(NetworkStatus::Missing)),
            ),
    ))
    .first::<bool>(reader)?;
    if has_missing_network_options {
        return Ok(false);
    }

    let has_missing_secret_refs = select(exists(
        deployment_containers::table
            .inner_join(containers::table.inner_join(secret_refs::table.inner_join(secrets::table)))
            .filter(deployment_containers::deployment_id.eq(id))
            .filter(
                secret_refs::status
                    .eq(SecretRefStatus::Missing)
                    .or(secrets::status.eq(SecretStatus::Missing)),
            ),
    ))
    .first::<bool>(reader)?;

    Ok(!has_missing_secret_refs)
}

impl From<CreateDeployment> for Deployment {
    fn from(CreateDeployment { id, containers: _ }: CreateDeployment) -> Self {
        Self {
            id: SqlUuid::new(id),
            status: DeploymentStatus::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use diesel::OptionalExtension;
    use edgehog_store::db;
    use pretty_assertions::assert_eq;
    use rustc_hash::FxHashSet;
    use tempfile::TempDir;

    use crate::requests::container::tests::create_container_req;
    use crate::requests::device_mapping::tests::create_device_mapping_req;
    use crate::requests::device_request::tests::create_device_request;
    use crate::requests::env_file::tests::create_env_file_req;
    use crate::requests::file_bind::tests::create_file_bind_req;
    use crate::requests::image::tests::create_image_req;
    use crate::requests::network::tests::create_network_req;
    use crate::requests::network_options::tests::create_network_options_req;
    use crate::requests::secret::tests::create_secret_req;
    use crate::requests::secret_ref::tests::create_secret_ref_req;
    use crate::requests::volume::tests::create_volume_req;

    use crate::requests::{ReqUuid, VecReqUuid};

    use super::*;

    pub(crate) async fn find_deployment(store: &StateStore, id: Uuid) -> Option<Deployment> {
        store
            .handle
            .for_read(move |reader| {
                Deployment::find_id(&SqlUuid::new(id))
                    .first::<Deployment>(reader)
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn should_create() {
        let tmp = TempDir::with_prefix("create_full_deployment").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let network = create_network_req(deployment_id);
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

        store.create_image(image).await.unwrap();
        store.create_volume(volume).await.unwrap();
        store.create_network(network).await.unwrap();
        store.create_device_mapping(device_mapping).await.unwrap();
        store.create_device_request(device_request).await.unwrap();
        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();

        let deployment_id = Uuid::new_v4();
        let deployment = CreateDeployment {
            id: ReqUuid(deployment_id),
            containers: VecReqUuid(vec![container.id]),
        };
        store.create_deployment(deployment).await.unwrap();

        let deployment = find_deployment(&store, deployment_id).await.unwrap();
        let exp = Deployment {
            id: SqlUuid::new(deployment_id),
            status: DeploymentStatus::Received,
        };
        assert_eq!(deployment, exp);

        let containers = store
            .load_deployment_containers(deployment_id)
            .await
            .unwrap()
            .unwrap();
        let exp = vec![SqlUuid::new(container.id.0)];
        assert_eq!(containers, exp);
    }

    #[tokio::test]
    async fn update_status() {
        let tmp = TempDir::with_prefix("create_full_deployment").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let container_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let deployment = CreateDeployment {
            id: ReqUuid(deployment_id),
            containers: VecReqUuid(vec![ReqUuid(container_id)]),
        };
        store.create_deployment(deployment).await.unwrap();

        store
            .update_deployment_status(deployment_id, DeploymentStatus::Stopped)
            .await
            .unwrap();

        let deployment = find_deployment(&store, deployment_id).await.unwrap();
        let exp = Deployment {
            id: SqlUuid::new(deployment_id),
            status: DeploymentStatus::Stopped,
        };
        assert_eq!(deployment, exp);
    }

    #[tokio::test]
    async fn find_complete_deployment() {
        let tmp = TempDir::with_prefix("create_full_deployment").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();

        let image = create_image_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let network = create_network_req(deployment_id);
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
        let network_options = create_network_options_req(
            deployment_id,
            Uuid::from(container.id),
            Uuid::from(network.id),
        );

        store.create_image(image.clone()).await.unwrap();
        store.create_volume(volume.clone()).await.unwrap();
        store.create_network(network.clone()).await.unwrap();
        store
            .create_device_mapping(device_mapping.clone())
            .await
            .unwrap();
        store
            .create_device_request(device_request.clone())
            .await
            .unwrap();
        store.create_file_bind(file_bind.clone()).await.unwrap();
        store.create_env_file(env_file.clone()).await.unwrap();
        let secret = create_secret_req(deployment_id);
        let secret_ref = create_secret_ref_req(container.id.0, deployment_id, secret.id.0);
        store.create_secret(secret.clone()).await.unwrap();
        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        store
            .create_network_options(Box::new(network_options.clone()))
            .await
            .unwrap();
        store.create_secret_ref(secret_ref.clone()).await.unwrap();

        let deployment_id = Uuid::new_v4();
        let deployment = CreateDeployment {
            id: ReqUuid(deployment_id),
            containers: VecReqUuid(vec![container.id]),
        };
        store.create_deployment(deployment).await.unwrap();

        let deployment = store
            .find_complete_deployment(deployment_id)
            .await
            .unwrap()
            .unwrap();
        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container.id.0)]),
            images: FxHashSet::from_iter([image.id.0]),
            volumes: FxHashSet::from_iter([volume.id.0]),
            networks: FxHashSet::from_iter([network.id.0]),
            device_mappings: FxHashSet::from_iter([device_mapping.id.0]),
            device_requests: FxHashSet::from_iter([device_request.id.0]),
            file_binds: FxHashSet::from_iter([file_bind.id.0]),
            env_files: FxHashSet::from_iter([env_file.id.0]),
            network_options: FxHashSet::from_iter([network_options.id.0]),
            secrets: FxHashSet::from_iter([secret.id.0]),
            secret_refs: FxHashSet::from_iter([secret_ref.id.0]),
        };

        assert_eq!(deployment, exp);
    }

    #[tokio::test]
    async fn shared_resources_delete() {
        let tmp = TempDir::with_prefix("create_full_deployment").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id_1 = Uuid::new_v4();

        let image = create_image_req(deployment_id_1);
        let volume = create_volume_req(deployment_id_1);
        let network = create_network_req(deployment_id_1);
        let device_mapping = create_device_mapping_req(deployment_id_1);
        let device_request = create_device_request(deployment_id_1);

        let file_bind = create_file_bind_req(deployment_id_1);
        let env_file = create_env_file_req(deployment_id_1);
        let container_1 = create_container_req(
            deployment_id_1,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        let network_options_1 = create_network_options_req(
            deployment_id_1,
            Uuid::from(container_1.id),
            Uuid::from(network.id),
        );

        let shared_secret = create_secret_req(deployment_id_1);
        let unshared_secret = create_secret_req(deployment_id_1);
        let secret_ref_1 =
            create_secret_ref_req(container_1.id.0, deployment_id_1, shared_secret.id.0);
        let secret_ref_unshared =
            create_secret_ref_req(container_1.id.0, deployment_id_1, unshared_secret.id.0);

        store.create_image(image.clone()).await.unwrap();
        store.create_volume(volume.clone()).await.unwrap();
        store.create_network(network.clone()).await.unwrap();
        store
            .create_device_mapping(device_mapping.clone())
            .await
            .unwrap();
        store
            .create_device_request(device_request.clone())
            .await
            .unwrap();
        store.create_secret(shared_secret.clone()).await.unwrap();
        store.create_secret(unshared_secret.clone()).await.unwrap();
        store
            .create_container(Box::new(container_1.clone()))
            .await
            .unwrap();
        store
            .create_network_options(Box::new(network_options_1.clone()))
            .await
            .unwrap();
        store.create_secret_ref(secret_ref_1.clone()).await.unwrap();
        store
            .create_secret_ref(secret_ref_unshared.clone())
            .await
            .unwrap();

        let deployment_1 = CreateDeployment {
            id: ReqUuid(deployment_id_1),
            containers: VecReqUuid(vec![ReqUuid(container_1.id.0)]),
        };
        store.create_deployment(deployment_1).await.unwrap();

        let deployment_id_2 = Uuid::new_v4();
        let container_2 = create_container_req(
            deployment_id_2,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        let network_options_2 = create_network_options_req(
            deployment_id_2,
            Uuid::from(container_2.id),
            Uuid::from(network.id),
        );
        let secret_ref_2 =
            create_secret_ref_req(container_2.id.0, deployment_id_2, shared_secret.id.0);
        store
            .create_container(Box::new(container_2.clone()))
            .await
            .unwrap();
        store
            .create_network_options(Box::new(network_options_2.clone()))
            .await
            .unwrap();
        store.create_secret_ref(secret_ref_2).await.unwrap();

        let deployment_2 = CreateDeployment {
            id: ReqUuid(deployment_id_2),
            containers: VecReqUuid(vec![container_2.id]),
        };
        store.create_deployment(deployment_2).await.unwrap();

        let res = store
            .find_deployment_for_delete(deployment_id_1)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container_1.id.0)]),
            images: FxHashSet::default(),
            volumes: FxHashSet::default(),
            networks: FxHashSet::default(),
            device_mappings: FxHashSet::default(),
            device_requests: FxHashSet::default(),
            file_binds: FxHashSet::default(),
            env_files: FxHashSet::default(),
            network_options: FxHashSet::from_iter([network_options_1.id.0]),
            secrets: FxHashSet::from_iter([unshared_secret.id.0]),
            secret_refs: FxHashSet::from_iter([secret_ref_1.id.0, secret_ref_unshared.id.0]),
        };

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn sorted_deployment_containers() {
        let tmp = TempDir::with_prefix("sorted_deployment_containers").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();

        let image = create_image_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let network = create_network_req(deployment_id);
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
        let network_options = create_network_options_req(
            deployment_id,
            Uuid::from(container_1.id),
            Uuid::from(network.id),
        );
        let container_2 = create_container_req(
            deployment_id,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );

        store.create_image(image.clone()).await.unwrap();
        store.create_volume(volume.clone()).await.unwrap();
        store.create_network(network.clone()).await.unwrap();
        store
            .create_device_mapping(device_mapping.clone())
            .await
            .unwrap();
        store
            .create_device_request(device_request.clone())
            .await
            .unwrap();
        store.create_file_bind(file_bind.clone()).await.unwrap();
        store.create_env_file(env_file.clone()).await.unwrap();
        store
            .create_container(Box::new(container_1.clone()))
            .await
            .unwrap();
        store
            .create_container(Box::new(container_2.clone()))
            .await
            .unwrap();
        store
            .create_network_options(Box::new(network_options.clone()))
            .await
            .unwrap();

        let deployment = CreateDeployment {
            id: ReqUuid(deployment_id),
            containers: VecReqUuid(vec![container_1.id, container_2.id]),
        };
        store.create_deployment(deployment).await.unwrap();

        let res = store
            .find_complete_deployment(deployment_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container_1.id.0), (1, container_2.id.0)]),
            images: FxHashSet::from_iter([image.id.0]),
            volumes: FxHashSet::from_iter([volume.id.0]),
            networks: FxHashSet::from_iter([network.id.0]),
            device_mappings: FxHashSet::from_iter([device_mapping.id.0]),
            device_requests: FxHashSet::from_iter([device_request.id.0]),
            file_binds: FxHashSet::from_iter([file_bind.id.0]),
            env_files: FxHashSet::from_iter([env_file.id.0]),
            network_options: FxHashSet::from_iter([network_options.id.0]),
            secrets: FxHashSet::default(),
            secret_refs: FxHashSet::default(),
        };

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_complete_deployment_not_found() {
        let tmp = TempDir::with_prefix("find_complete_deployment_not_found").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let res = store
            .find_complete_deployment(Uuid::new_v4())
            .await
            .unwrap();
        assert_eq!(res, None);
    }

    #[tokio::test]
    async fn find_complete_deployment_incomplete() {
        let tmp = TempDir::with_prefix("find_complete_deployment_incomplete").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let network = create_network_req(deployment_id);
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

        let network_options = create_network_options_req(
            deployment_id,
            Uuid::from(container.id),
            Uuid::from(network.id),
        );

        // Missing container
        let deployment = CreateDeployment {
            id: ReqUuid(deployment_id),
            containers: VecReqUuid(vec![container.id]),
        };
        store.create_deployment(deployment).await.unwrap();
        assert_eq!(
            store.find_complete_deployment(deployment_id).await.unwrap(),
            None
        );

        // Container created, but all resources missing
        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        assert_eq!(
            store.find_complete_deployment(deployment_id).await.unwrap(),
            None
        );

        // Create resources one by one; still incomplete until the last one
        store.create_image(image.clone()).await.unwrap();
        store.create_volume(volume.clone()).await.unwrap();
        store.create_network(network.clone()).await.unwrap();
        store
            .create_network_options(Box::new(network_options.clone()))
            .await
            .unwrap();
        store
            .create_device_mapping(device_mapping.clone())
            .await
            .unwrap();
        store
            .create_device_request(device_request.clone())
            .await
            .unwrap();
        store.create_file_bind(file_bind.clone()).await.unwrap();
        assert_eq!(
            store.find_complete_deployment(deployment_id).await.unwrap(),
            None
        );

        // Create the final missing resource (env_file)
        store.create_env_file(env_file.clone()).await.unwrap();
        let res = store
            .find_complete_deployment(deployment_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container.id.0)]),
            images: FxHashSet::from_iter([image.id.0]),
            volumes: FxHashSet::from_iter([volume.id.0]),
            networks: FxHashSet::from_iter([network.id.0]),
            device_mappings: FxHashSet::from_iter([device_mapping.id.0]),
            device_requests: FxHashSet::from_iter([device_request.id.0]),
            file_binds: FxHashSet::from_iter([file_bind.id.0]),
            env_files: FxHashSet::from_iter([env_file.id.0]),
            network_options: FxHashSet::from_iter([network_options.id.0]),
            secrets: FxHashSet::default(),
            secret_refs: FxHashSet::default(),
        };
        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_complete_deployment_without_optional_resources() {
        let tmp = TempDir::with_prefix("find_complete_deployment_no_opt").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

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

        store.create_image(image.clone()).await.unwrap();
        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();

        let deployment = CreateDeployment {
            id: ReqUuid(deployment_id),
            containers: VecReqUuid(vec![container.id]),
        };
        store.create_deployment(deployment).await.unwrap();

        let res = store
            .find_complete_deployment(deployment_id)
            .await
            .unwrap()
            .unwrap();
        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container.id.0)]),
            images: FxHashSet::from_iter([image.id.0]),
            volumes: FxHashSet::default(),
            networks: FxHashSet::default(),
            device_mappings: FxHashSet::default(),
            device_requests: FxHashSet::default(),
            file_binds: FxHashSet::default(),
            env_files: FxHashSet::default(),
            network_options: FxHashSet::default(),
            secrets: FxHashSet::default(),
            secret_refs: FxHashSet::default(),
        };
        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_complete_deployment_multiple_resources_and_isolation() {
        let tmp = TempDir::with_prefix("find_complete_deployment_multi").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        // Deployment 1: 2 containers with multiple distinct & shared resources
        let deployment_1_id = Uuid::new_v4();
        let image_1 = create_image_req(deployment_1_id);
        let image_2 = create_image_req(deployment_1_id);
        let volume_1 = create_volume_req(deployment_1_id);
        let volume_2 = create_volume_req(deployment_1_id);
        let network_1 = create_network_req(deployment_1_id);
        let network_2 = create_network_req(deployment_1_id);
        let device_mapping_1 = create_device_mapping_req(deployment_1_id);
        let device_mapping_2 = create_device_mapping_req(deployment_1_id);
        let device_request_1 = create_device_request(deployment_1_id);
        let device_request_2 = create_device_request(deployment_1_id);
        let file_bind_1 = create_file_bind_req(deployment_1_id);
        let file_bind_2 = create_file_bind_req(deployment_1_id);
        let env_file_1 = create_env_file_req(deployment_1_id);
        let env_file_2 = create_env_file_req(deployment_1_id);
        let secret_1 = create_secret_req(deployment_1_id);
        let secret_2 = create_secret_req(deployment_1_id);

        let mut container_1 = create_container_req(
            deployment_1_id,
            &image_1,
            &volume_1,
            &network_1,
            &device_mapping_1,
            &device_request_1,
            &file_bind_1,
            &env_file_1,
        );
        container_1.volume_ids = Some(VecReqUuid(vec![volume_1.id, volume_2.id]));
        container_1.network_ids = Some(VecReqUuid(vec![network_1.id, network_2.id]));
        container_1.device_mapping_ids =
            Some(VecReqUuid(vec![device_mapping_1.id, device_mapping_2.id]));
        container_1.device_request_ids =
            Some(VecReqUuid(vec![device_request_1.id, device_request_2.id]));
        container_1.file_bind_ids = Some(VecReqUuid(vec![file_bind_1.id, file_bind_2.id]));
        container_1.env_file_ids = Some(VecReqUuid(vec![env_file_1.id, env_file_2.id]));

        let network_options_1 =
            create_network_options_req(deployment_1_id, container_1.id.0, network_1.id.0);
        let network_options_2 =
            create_network_options_req(deployment_1_id, container_1.id.0, network_2.id.0);

        let container_2 = create_container_req(
            deployment_1_id,
            &image_2,
            &volume_2,
            &network_2,
            &device_mapping_2,
            &device_request_2,
            &file_bind_2,
            &env_file_2,
        );

        for image in [&image_1, &image_2] {
            store.create_image(image.clone()).await.unwrap();
        }
        for volume in [&volume_1, &volume_2] {
            store.create_volume(volume.clone()).await.unwrap();
        }
        for network in [&network_1, &network_2] {
            store.create_network(network.clone()).await.unwrap();
        }
        for dm in [&device_mapping_1, &device_mapping_2] {
            store.create_device_mapping(dm.clone()).await.unwrap();
        }
        for dr in [&device_request_1, &device_request_2] {
            store.create_device_request(dr.clone()).await.unwrap();
        }
        for fb in [&file_bind_1, &file_bind_2] {
            store.create_file_bind(fb.clone()).await.unwrap();
        }
        for ef in [&env_file_1, &env_file_2] {
            store.create_env_file(ef.clone()).await.unwrap();
        }
        let secret_ref_1 = create_secret_ref_req(container_1.id.0, deployment_1_id, secret_1.id.0);
        let secret_ref_2 = create_secret_ref_req(container_2.id.0, deployment_1_id, secret_2.id.0);
        store.create_secret(secret_1.clone()).await.unwrap();
        store.create_secret(secret_2.clone()).await.unwrap();
        store
            .create_container(Box::new(container_1.clone()))
            .await
            .unwrap();
        store
            .create_container(Box::new(container_2.clone()))
            .await
            .unwrap();
        for net_opts in [&network_options_1, &network_options_2] {
            store
                .create_network_options(Box::new(net_opts.clone()))
                .await
                .unwrap();
        }
        store.create_secret_ref(secret_ref_1.clone()).await.unwrap();
        store.create_secret_ref(secret_ref_2.clone()).await.unwrap();
        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_1_id),
                containers: VecReqUuid(vec![container_1.id, container_2.id]),
            })
            .await
            .unwrap();

        // Deployment 2: completely separate container & resources
        let deployment_2_id = Uuid::new_v4();
        let other_image = create_image_req(deployment_2_id);
        let other_volume = create_volume_req(deployment_2_id);
        let other_network = create_network_req(deployment_2_id);
        let other_dm = create_device_mapping_req(deployment_2_id);
        let other_dr = create_device_request(deployment_2_id);
        let other_fb = create_file_bind_req(deployment_2_id);
        let other_ef = create_env_file_req(deployment_2_id);
        let other_secret = create_secret_req(deployment_2_id);
        let other_container = create_container_req(
            deployment_2_id,
            &other_image,
            &other_volume,
            &other_network,
            &other_dm,
            &other_dr,
            &other_fb,
            &other_ef,
        );
        let other_secret_ref =
            create_secret_ref_req(other_container.id.0, deployment_2_id, other_secret.id.0);
        store.create_image(other_image).await.unwrap();
        store.create_volume(other_volume).await.unwrap();
        store.create_network(other_network).await.unwrap();
        store.create_device_mapping(other_dm).await.unwrap();
        store.create_device_request(other_dr).await.unwrap();
        store.create_file_bind(other_fb).await.unwrap();
        store.create_env_file(other_ef).await.unwrap();
        store.create_secret(other_secret).await.unwrap();
        store
            .create_container(Box::new(other_container.clone()))
            .await
            .unwrap();
        store.create_secret_ref(other_secret_ref).await.unwrap();
        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_2_id),
                containers: VecReqUuid(vec![other_container.id]),
            })
            .await
            .unwrap();

        let res = store
            .find_complete_deployment(deployment_1_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container_1.id.0), (1, container_2.id.0)]),
            images: FxHashSet::from_iter([image_1.id.0, image_2.id.0]),
            volumes: FxHashSet::from_iter([volume_1.id.0, volume_2.id.0]),
            networks: FxHashSet::from_iter([network_1.id.0, network_2.id.0]),
            device_mappings: FxHashSet::from_iter([device_mapping_1.id.0, device_mapping_2.id.0]),
            device_requests: FxHashSet::from_iter([device_request_1.id.0, device_request_2.id.0]),
            file_binds: FxHashSet::from_iter([file_bind_1.id.0, file_bind_2.id.0]),
            env_files: FxHashSet::from_iter([env_file_1.id.0, env_file_2.id.0]),
            network_options: FxHashSet::from_iter([network_options_1.id.0, network_options_2.id.0]),
            secrets: FxHashSet::from_iter([secret_1.id.0, secret_2.id.0]),
            secret_refs: FxHashSet::from_iter([secret_ref_1.id.0, secret_ref_2.id.0]),
        };
        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_complete_deployment_partial_containers() {
        let tmp = TempDir::with_prefix("find_complete_deployment_partial").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let image_1 = create_image_req(deployment_id);
        let image_2 = create_image_req(deployment_id);
        let volume = create_volume_req(deployment_id);
        let network = create_network_req(deployment_id);
        let device_mapping = create_device_mapping_req(deployment_id);
        let device_request = create_device_request(deployment_id);
        let file_bind = create_file_bind_req(deployment_id);
        let env_file = create_env_file_req(deployment_id);

        let container_1 = create_container_req(
            deployment_id,
            &image_1,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        let container_2 = create_container_req(
            deployment_id,
            &image_2,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );

        let network_options =
            create_network_options_req(deployment_id, container_1.id.0, network.id.0);

        // Create all resources for container_1, but leave image_2 missing for container_2
        store.create_image(image_1.clone()).await.unwrap();
        store.create_volume(volume.clone()).await.unwrap();
        store.create_network(network.clone()).await.unwrap();
        store
            .create_device_mapping(device_mapping.clone())
            .await
            .unwrap();
        store
            .create_device_request(device_request.clone())
            .await
            .unwrap();
        store.create_file_bind(file_bind.clone()).await.unwrap();
        store.create_env_file(env_file.clone()).await.unwrap();
        store
            .create_container(Box::new(container_1.clone()))
            .await
            .unwrap();
        store
            .create_container(Box::new(container_2.clone()))
            .await
            .unwrap();
        store
            .create_network_options(Box::new(network_options.clone()))
            .await
            .unwrap();

        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_id),
                containers: VecReqUuid(vec![container_1.id, container_2.id]),
            })
            .await
            .unwrap();

        // Container 1 is complete, container 2 is missing image_2 -> deployment is incomplete
        assert_eq!(
            store.find_complete_deployment(deployment_id).await.unwrap(),
            None
        );

        // Once image_2 is created, the deployment becomes complete
        store.create_image(image_2.clone()).await.unwrap();
        let res = store
            .find_complete_deployment(deployment_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container_1.id.0), (1, container_2.id.0)]),
            images: FxHashSet::from_iter([image_1.id.0, image_2.id.0]),
            volumes: FxHashSet::from_iter([volume.id.0]),
            networks: FxHashSet::from_iter([network.id.0]),
            device_mappings: FxHashSet::from_iter([device_mapping.id.0]),
            device_requests: FxHashSet::from_iter([device_request.id.0]),
            file_binds: FxHashSet::from_iter([file_bind.id.0]),
            env_files: FxHashSet::from_iter([env_file.id.0]),
            network_options: FxHashSet::from_iter([network_options.id.0]),
            secrets: FxHashSet::default(),
            secret_refs: FxHashSet::default(),
        };
        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_deployment_for_delete_includes_exclusive_missing_resources() {
        let tmp = TempDir::with_prefix("delete_missing_resources").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_1_id = Uuid::new_v4();
        let deployment_2_id = Uuid::new_v4();

        let shared_image = create_image_req(deployment_1_id);
        let exclusive_volume = create_volume_req(deployment_1_id);
        let shared_network = create_network_req(deployment_1_id);
        let exclusive_dm = create_device_mapping_req(deployment_1_id);
        let exclusive_dr = create_device_request(deployment_1_id);
        let exclusive_fb = create_file_bind_req(deployment_1_id);
        let exclusive_ef = create_env_file_req(deployment_1_id);

        let container_1 = create_container_req(
            deployment_1_id,
            &shared_image,
            &exclusive_volume,
            &shared_network,
            &exclusive_dm,
            &exclusive_dr,
            &exclusive_fb,
            &exclusive_ef,
        );
        let missing_container_id = ReqUuid(Uuid::new_v4());

        // Create container_1 with all its referenced resources still Missing
        store
            .create_container(Box::new(container_1.clone()))
            .await
            .unwrap();
        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_1_id),
                containers: VecReqUuid(vec![container_1.id, missing_container_id]),
            })
            .await
            .unwrap();

        // Deployment 2 shares shared_image and shared_network (both still Missing)
        let mut container_2 = create_container_req(
            deployment_2_id,
            &shared_image,
            &exclusive_volume,
            &shared_network,
            &exclusive_dm,
            &exclusive_dr,
            &exclusive_fb,
            &exclusive_ef,
        );
        container_2.volume_ids = None;
        container_2.device_mapping_ids = None;
        container_2.device_request_ids = None;
        container_2.file_bind_ids = None;
        container_2.env_file_ids = None;
        store
            .create_container(Box::new(container_2.clone()))
            .await
            .unwrap();
        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_2_id),
                containers: VecReqUuid(vec![container_2.id]),
            })
            .await
            .unwrap();

        let res = store
            .find_deployment_for_delete(deployment_1_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container_1.id.0), (1, missing_container_id.0)]),
            images: FxHashSet::default(),
            volumes: FxHashSet::from_iter([exclusive_volume.id.0]),
            networks: FxHashSet::default(),
            device_mappings: FxHashSet::from_iter([exclusive_dm.id.0]),
            device_requests: FxHashSet::from_iter([exclusive_dr.id.0]),
            file_binds: FxHashSet::from_iter([exclusive_fb.id.0]),
            env_files: FxHashSet::from_iter([exclusive_ef.id.0]),
            network_options: FxHashSet::default(),
            secrets: FxHashSet::default(),
            secret_refs: FxHashSet::default(),
        };

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_deployment_for_delete_preserves_resources_used_by_unattached_container() {
        let tmp = TempDir::with_prefix("unattached_container_delete").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_1_id = Uuid::new_v4();
        let unattached_deployment_id = Uuid::new_v4();

        let shared_image = create_image_req(deployment_1_id);
        let shared_volume = create_volume_req(deployment_1_id);
        let shared_network = create_network_req(deployment_1_id);
        let shared_dm = create_device_mapping_req(deployment_1_id);
        let shared_dr = create_device_request(deployment_1_id);
        let shared_fb = create_file_bind_req(deployment_1_id);
        let shared_ef = create_env_file_req(deployment_1_id);

        let container_1 = create_container_req(
            deployment_1_id,
            &shared_image,
            &shared_volume,
            &shared_network,
            &shared_dm,
            &shared_dr,
            &shared_fb,
            &shared_ef,
        );
        // Create deployment 1 with container_1 while all shared resources are Missing
        store
            .create_container(Box::new(container_1.clone()))
            .await
            .unwrap();
        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_1_id),
                containers: VecReqUuid(vec![container_1.id]),
            })
            .await
            .unwrap();

        // Create container_2 referencing the same resources, without creating its deployment yet
        let container_2 = create_container_req(
            unattached_deployment_id,
            &shared_image,
            &shared_volume,
            &shared_network,
            &shared_dm,
            &shared_dr,
            &shared_fb,
            &shared_ef,
        );
        store
            .create_container(Box::new(container_2.clone()))
            .await
            .unwrap();

        let res = store
            .find_deployment_for_delete(deployment_1_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container_1.id.0)]),
            images: FxHashSet::default(),
            volumes: FxHashSet::default(),
            networks: FxHashSet::default(),
            device_mappings: FxHashSet::default(),
            device_requests: FxHashSet::default(),
            file_binds: FxHashSet::default(),
            env_files: FxHashSet::default(),
            network_options: FxHashSet::default(),
            secrets: FxHashSet::default(),
            secret_refs: FxHashSet::default(),
        };

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn create_deployment_duplicate_does_not_insert_orphan_missing_containers() {
        let tmp = TempDir::with_prefix("duplicate_deployment").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = ReqUuid(Uuid::new_v4());
        let c1 = ReqUuid(Uuid::new_v4());
        let c2 = ReqUuid(Uuid::new_v4());

        store
            .create_deployment(CreateDeployment {
                id: deployment_id,
                containers: VecReqUuid(vec![c1]),
            })
            .await
            .unwrap();

        store
            .create_deployment(CreateDeployment {
                id: deployment_id,
                containers: VecReqUuid(vec![c1, c2]),
            })
            .await
            .unwrap();

        assert!(!store.is_container_missing(c2.0).await.unwrap());
    }

    #[tokio::test]
    async fn find_complete_deployment_with_network_options_only_network() {
        let tmp = TempDir::with_prefix("complete_dep_net_opts_only").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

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

        let network_options =
            create_network_options_req(deployment_id, container.id.0, network.id.0);

        store.create_image(image.clone()).await.unwrap();
        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        store
            .create_network_options(Box::new(network_options.clone()))
            .await
            .unwrap();
        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_id),
                containers: VecReqUuid(vec![container.id]),
            })
            .await
            .unwrap();

        // Incomplete while the network referenced only by network_options is Missing
        assert_eq!(
            store.find_complete_deployment(deployment_id).await.unwrap(),
            None
        );

        // Once network arrives, deployment is complete and includes the network
        store.create_network(network.clone()).await.unwrap();
        let res = store
            .find_complete_deployment(deployment_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container.id.0)]),
            images: FxHashSet::from_iter([image.id.0]),
            volumes: FxHashSet::default(),
            networks: FxHashSet::from_iter([network.id.0]),
            device_mappings: FxHashSet::default(),
            device_requests: FxHashSet::default(),
            file_binds: FxHashSet::default(),
            env_files: FxHashSet::default(),
            network_options: FxHashSet::from_iter([network_options.id.0]),
            secrets: FxHashSet::default(),
            secret_refs: FxHashSet::default(),
        };
        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_deployment_for_delete_with_network_options_only_network() {
        let tmp = TempDir::with_prefix("delete_net_opts_only").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_1_id = Uuid::new_v4();
        let deployment_2_id = Uuid::new_v4();

        let image = create_image_req(deployment_1_id);
        let volume = create_volume_req(deployment_1_id);
        let exclusive_network = create_network_req(deployment_1_id);
        let shared_network = create_network_req(deployment_1_id);
        let device_mapping = create_device_mapping_req(deployment_1_id);
        let device_request = create_device_request(deployment_1_id);
        let file_bind = create_file_bind_req(deployment_1_id);
        let env_file = create_env_file_req(deployment_1_id);

        let mut container_1 = create_container_req(
            deployment_1_id,
            &image,
            &volume,
            &exclusive_network,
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

        let net_opts_exclusive =
            create_network_options_req(deployment_1_id, container_1.id.0, exclusive_network.id.0);
        let net_opts_shared =
            create_network_options_req(deployment_1_id, container_1.id.0, shared_network.id.0);

        store
            .create_container(Box::new(container_1.clone()))
            .await
            .unwrap();
        store
            .create_network_options(Box::new(net_opts_exclusive.clone()))
            .await
            .unwrap();
        store
            .create_network_options(Box::new(net_opts_shared.clone()))
            .await
            .unwrap();
        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_1_id),
                containers: VecReqUuid(vec![container_1.id]),
            })
            .await
            .unwrap();

        // Unattached container referencing shared_network only via network_options
        let mut container_2 = create_container_req(
            deployment_2_id,
            &image,
            &volume,
            &shared_network,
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

        let net_opts_other =
            create_network_options_req(deployment_2_id, container_2.id.0, shared_network.id.0);
        store
            .create_network_options(Box::new(net_opts_other))
            .await
            .unwrap();

        let res = store
            .find_deployment_for_delete(deployment_1_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container_1.id.0)]),
            images: FxHashSet::from_iter([image.id.0]),
            volumes: FxHashSet::default(),
            networks: FxHashSet::from_iter([exclusive_network.id.0]),
            device_mappings: FxHashSet::default(),
            device_requests: FxHashSet::default(),
            file_binds: FxHashSet::default(),
            env_files: FxHashSet::default(),
            network_options: FxHashSet::from_iter([net_opts_exclusive.id.0, net_opts_shared.id.0]),
            secrets: FxHashSet::default(),
            secret_refs: FxHashSet::default(),
        };
        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_complete_deployment_with_missing_secret() {
        let tmp = TempDir::with_prefix("complete_dep_missing_secret").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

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

        let secret = create_secret_req(deployment_id);
        let secret_ref = create_secret_ref_req(container.id.0, deployment_id, secret.id.0);

        store.create_image(image.clone()).await.unwrap();
        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        store.create_secret_ref(secret_ref.clone()).await.unwrap();
        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_id),
                containers: VecReqUuid(vec![container.id]),
            })
            .await
            .unwrap();

        // Incomplete while the secret referenced by secret_ref is Missing
        assert_eq!(
            store.find_complete_deployment(deployment_id).await.unwrap(),
            None
        );

        // Once secret arrives, deployment is complete and includes secret + secret_ref
        store.create_secret(secret.clone()).await.unwrap();
        let res = store
            .find_complete_deployment(deployment_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, container.id.0)]),
            images: FxHashSet::from_iter([image.id.0]),
            volumes: FxHashSet::default(),
            networks: FxHashSet::default(),
            device_mappings: FxHashSet::default(),
            device_requests: FxHashSet::default(),
            file_binds: FxHashSet::default(),
            env_files: FxHashSet::default(),
            network_options: FxHashSet::default(),
            secrets: FxHashSet::from_iter([secret.id.0]),
            secret_refs: FxHashSet::from_iter([secret_ref.id.0]),
        };
        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_deployment_for_delete_with_missing_and_shared_secrets() {
        let tmp = TempDir::with_prefix("delete_secrets_missing_shared").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_1_id = Uuid::new_v4();
        let deployment_2_id = Uuid::new_v4();

        let exclusive_secret = create_secret_req(deployment_1_id);
        let shared_secret = create_secret_req(deployment_1_id);
        let missing_container_id = ReqUuid(Uuid::new_v4());
        let unattached_container_id = Uuid::new_v4();

        let sref_exclusive = create_secret_ref_req(
            missing_container_id.0,
            deployment_1_id,
            exclusive_secret.id.0,
        );
        let sref_shared =
            create_secret_ref_req(missing_container_id.0, deployment_1_id, shared_secret.id.0);

        // Secret refs created before missing container and secrets
        store
            .create_secret_ref(sref_exclusive.clone())
            .await
            .unwrap();
        store.create_secret_ref(sref_shared.clone()).await.unwrap();
        store
            .create_deployment(CreateDeployment {
                id: ReqUuid(deployment_1_id),
                containers: VecReqUuid(vec![missing_container_id]),
            })
            .await
            .unwrap();

        // Unattached container referencing shared_secret
        let sref_other =
            create_secret_ref_req(unattached_container_id, deployment_2_id, shared_secret.id.0);
        store.create_secret_ref(sref_other).await.unwrap();

        let res = store
            .find_deployment_for_delete(deployment_1_id)
            .await
            .unwrap()
            .unwrap();

        let exp = DeploymentResource {
            containers: BTreeMap::from_iter([(0, missing_container_id.0)]),
            images: FxHashSet::default(),
            volumes: FxHashSet::default(),
            networks: FxHashSet::default(),
            device_mappings: FxHashSet::default(),
            device_requests: FxHashSet::default(),
            file_binds: FxHashSet::default(),
            env_files: FxHashSet::default(),
            network_options: FxHashSet::default(),
            secrets: FxHashSet::from_iter([exclusive_secret.id.0]),
            secret_refs: FxHashSet::from_iter([sref_exclusive.id.0, sref_shared.id.0]),
        };
        assert_eq!(res, exp);
    }
}
