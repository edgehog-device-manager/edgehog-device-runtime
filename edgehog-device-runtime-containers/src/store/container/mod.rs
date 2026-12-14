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

use std::collections::HashMap;

use diesel::dsl::exists;
use diesel::{
    BoolExpressionMethods, ExpressionMethods, HasQuery, OptionalExtension, QueryDsl, QueryResult,
    RunQueryDsl, SelectableHelper, SqliteConnection, delete, select, update,
};
use edgehog_store::conversions::SqlUuid;
use edgehog_store::db::HandleError;
use edgehog_store::models::QueryModel;
use edgehog_store::models::containers::container::{
    Container, ContainerBlkioDeviceReadBps, ContainerBlkioDeviceReadIops,
    ContainerBlkioDeviceWriteBps, ContainerBlkioDeviceWriteIops, ContainerBlkioWeightDevice,
    ContainerPortBindData,
};
use edgehog_store::models::containers::container::{ContainerStatus, ContainerUlimit};
use edgehog_store::models::containers::device_mapping::{DeviceMapping, DeviceMappingStatus};
use edgehog_store::models::containers::device_request::{DeviceRequest, DeviceRequestStatus};
use edgehog_store::models::containers::network_options::{NetworkOptions, NetworkOptionsStatus};

use edgehog_store::models::containers::file_bind::{
    EnvFile, EnvFileStatus, FileBind, FileBindStatus,
};

use edgehog_store::models::containers::image::ImageStatus;
use edgehog_store::models::containers::network::NetworkStatus;
use edgehog_store::models::containers::secret::{Secret, SecretStatus};
use edgehog_store::models::containers::secret_ref::{SecretRef, SecretRefStatus};
use edgehog_store::models::containers::volume::VolumeStatus;
use edgehog_store::schema::containers::{
    container_add_capabilities, container_binds, container_blkio_device_read_bps,
    container_blkio_device_read_iops, container_blkio_device_write_bps,
    container_blkio_device_write_iops, container_blkio_weight_device, container_cmds,
    container_device_cgroup_rules, container_device_mappings, container_device_requests,
    container_dns, container_dns_options, container_dns_search, container_drop_capabilities,
    container_entrypoints, container_env, container_env_files, container_exposed_ports,
    container_extra_hosts, container_file_binds, container_group_add, container_healthcheck_test,
    container_labels, container_log_config, container_masked_paths, container_networks,
    container_port_bindings, container_readonly_paths, container_securityopts,
    container_storage_options, container_sysctls, container_tmpfs, container_ulimits,
    container_volumes, containers, device_mappings, device_requests, env_files, file_binds, images,
    network_options, networks, secret_refs, secrets, volumes,
};
use tracing::{debug, instrument};
use uuid::Uuid;

use crate::docker::container::Container as RuntimeContainer;
use crate::resource::container::ContainerResource;
use crate::resource::env_file::EnvFileResource;
use crate::resource::file_bind::FileBindResource;
use crate::resource::secret_ref::SecretRefResource;
use crate::store::device_request::load_stored_device_request;
use crate::store::network_options::load_stored_network_options_vec_fields;

use super::{Result, StateStore, StoreError};

pub(crate) mod create;

impl StateStore {
    /// Returns `true` if the container exists in the store with [`ContainerStatus::Missing`].
    #[instrument(skip(self))]
    pub(crate) async fn is_container_missing(&self, id: Uuid) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    Container::find_id(&SqlUuid::new(id))
                        .filter(containers::status.eq(ContainerStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }

    /// Returns `true` if the container exists in the store and is not [`ContainerStatus::Missing`].
    #[instrument(skip(self))]
    pub(crate) async fn check_container_exists(&self, id: Uuid) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    Container::find_id(&SqlUuid::new(id))
                        .filter(containers::status.ne(ContainerStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }

    /// Updates the status of a container
    #[instrument(skip(self))]
    pub(crate) async fn update_container_status(
        &self,
        id: Uuid,
        status: ContainerStatus,
    ) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    Container::find_id(&SqlUuid::new(id))
                        .filter(containers::status.ne(ContainerStatus::Missing)),
                )
                .set(containers::status.eq(status))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Updates the [`Container`] local id.
    #[instrument(skip(self))]
    pub(crate) async fn update_container_local_id(
        &self,
        id: Uuid,
        local_id: Option<String>,
    ) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    Container::find_id(&SqlUuid::new(id))
                        .filter(containers::status.ne(ContainerStatus::Missing)),
                )
                .set(containers::local_id.eq(local_id))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Deletes the [`Container`] with the given id.
    #[instrument(skip(self))]
    pub(crate) async fn delete_container(&self, id: Uuid) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = delete(Container::find_id(&SqlUuid::new(id))).execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    pub(crate) async fn load_containers_to_publish(&self) -> Result<Vec<SqlUuid>> {
        let container = self
            .handle
            .for_read(move |reader| {
                let container = containers::table
                    .select(containers::id)
                    .filter(containers::status.eq(ContainerStatus::Received))
                    .load::<SqlUuid>(reader)?;

                Ok(container)
            })
            .await?;

        Ok(container)
    }

    #[instrument(skip(self))]
    pub(crate) async fn load_containers_in_state(
        &self,
        state: Vec<ContainerStatus>,
    ) -> Result<Vec<(SqlUuid, Option<String>)>> {
        let container = self
            .handle
            .for_read(move |reader| {
                let container = containers::table
                    .select((containers::id, containers::local_id))
                    .filter(containers::status.eq_any(state))
                    .load::<(SqlUuid, Option<String>)>(reader)?;

                Ok(container)
            })
            .await?;

        Ok(container)
    }

    /// Fetches an container by id, returning the local id
    #[instrument(skip(self))]
    pub(crate) async fn load_container_local_id(&self, id: Uuid) -> Result<Option<String>> {
        let local_id = self
            .handle
            .for_read(move |reader| {
                let id = SqlUuid::new(id);
                let local_id = containers::table
                    .select(containers::local_id)
                    .filter(containers::id.eq(id))
                    .first::<Option<String>>(reader)
                    .optional()?
                    .flatten();

                Ok(local_id)
            })
            .await?;

        Ok(local_id)
    }

    /// Fetches an container by id, only if all the resources are present
    #[instrument(skip(self,))]
    pub(crate) async fn find_container(&self, id: Uuid) -> Result<Option<ContainerResource>> {
        let container = self
            .handle
            .for_read(move |reader| {
                let id = SqlUuid::new(id);
                let Some(container): Option<Container> = Container::find_id(&id)
                    .filter(containers::status.ne(ContainerStatus::Missing))
                    .select(Container::as_select())
                    .first::<Container>(reader)
                    .optional()?
                else {
                    debug!("container not found");

                    return Ok(None);
                };

                let Some(image_id) = container.image_id else {
                    debug!("container is missing the image");

                    return Ok(None);
                };
                if has_missing_networks(reader, &id)? {
                    debug!("container is missing networks");

                    return Ok(None);
                }
                if has_missing_volumes(reader, &id)? {
                    debug!("container is missing volumes");

                    return Ok(None);
                }
                if has_missing_device_mappings(reader, &id)? {
                    debug!("container is missing device mappings");

                    return Ok(None);
                }
                if has_missing_device_requests(reader, &id)? {
                    debug!("container is missing device_request");

                    return Ok(None);
                }
                if has_missing_file_binds(reader, &id)? {
                    debug!("container is missing file binds");

                    return Ok(None);
                }
                if has_missing_env_files(reader, &id)? {
                    debug!("container is missing env files");

                    return Ok(None);
                }
                if has_missing_network_options(reader, &id)? {
                    debug!("container is missing network options");

                    return Ok(None);
                }
                if has_missing_secret_refs(reader, &id)? {
                    debug!("container is missing secret refs");

                    return Ok(None);
                }

                let Some(image) = images::table
                    .select(images::reference)
                    .filter(images::id.eq(image_id))
                    .filter(images::status.ne(ImageStatus::Missing))
                    .first::<Option<String>>(reader)
                    .optional()?
                else {
                    debug!("container image is missing");

                    return Ok(None);
                };

                let image = image.ok_or_else(|| {
                    HandleError::from_app(StoreError::Conversion {
                        ctx: format!("missing reference for image {image_id}"),
                    })
                })?;

                let mut resource =
                    RuntimeContainer::try_from(container).map_err(HandleError::from_app)?;
                resource.add_image(image);

                let network_ids: Vec<SqlUuid> = container_networks::table
                    .select(container_networks::network_id)
                    .filter(container_networks::container_id.eq(&id))
                    .load::<SqlUuid>(reader)?;
                resource.add_networks(network_ids);

                let envs = container_env::table
                    .select(container_env::value)
                    .filter(container_env::container_id.eq(&id))
                    .load::<String>(reader)?;
                resource.add_env_vars(envs);

                let binds = container_binds::table
                    .select(container_binds::value)
                    .filter(container_binds::container_id.eq(&id))
                    .load::<String>(reader)?;
                resource.add_binds(binds);

                let port_bindings = ContainerPortBindData::query()
                    .filter(container_port_bindings::container_id.eq(&id))
                    .order_by(container_port_bindings::idx)
                    .load(reader)?;
                resource.add_port_bindings(port_bindings);

                let extra_hosts = container_extra_hosts::table
                    .select(container_extra_hosts::value)
                    .filter(container_extra_hosts::container_id.eq(&id))
                    .load::<String>(reader)?;
                resource.add_extra_hosts(extra_hosts);

                let cap_add = container_add_capabilities::table
                    .select(container_add_capabilities::value)
                    .filter(container_add_capabilities::container_id.eq(&id))
                    .load::<String>(reader)?;
                let cap_drop = container_drop_capabilities::table
                    .select(container_drop_capabilities::value)
                    .filter(container_drop_capabilities::container_id.eq(&id))
                    .load::<String>(reader)?;
                resource.extend_caps(cap_add, cap_drop);

                let storage_opt = container_storage_options::table
                    .select((
                        container_storage_options::name,
                        container_storage_options::value,
                    ))
                    .filter(container_storage_options::container_id.eq(&id))
                    .load_iter(reader)?
                    .collect::<QueryResult<HashMap<String, String>>>()?;
                resource.add_storage_opt(storage_opt);

                let temp_fs = container_tmpfs::table
                    .select((container_tmpfs::path, container_tmpfs::options))
                    .filter(container_tmpfs::container_id.eq(&id))
                    .load_iter(reader)?
                    .collect::<QueryResult<HashMap<String, String>>>()?;
                resource.add_tempfs(temp_fs);

                let device_mappings = DeviceMapping::query()
                    .inner_join(container_device_mappings::table)
                    .filter(container_device_mappings::container_id.eq(&id))
                    .load::<DeviceMapping>(reader)?;
                resource
                    .add_device_mappings(device_mappings)
                    .map_err(HandleError::from_app)?;

                let device_requests = device_requests::table
                    .select(DeviceRequest::as_select())
                    .inner_join(container_device_requests::table)
                    .filter(container_device_requests::container_id.eq(&id))
                    .load::<DeviceRequest>(reader)?;

                for device_request in device_requests {
                    let device_request = load_stored_device_request(reader, device_request)?;

                    resource.add_device_request(device_request);
                }

                let network_options_list = network_options::table
                    .filter(network_options::container_id.eq(&id))
                    .load::<NetworkOptions>(reader)?;
                for network_options in network_options_list {
                    let network_options_all_fields =
                        load_stored_network_options_vec_fields(reader, network_options)?;

                    resource.add_network_options(network_options_all_fields)
                }

                let cmds = container_cmds::table
                    .select(container_cmds::cmd)
                    .filter(container_cmds::container_id.eq(&id))
                    .order_by(container_cmds::idx)
                    .load::<String>(reader)?;
                resource.add_cmd(cmds);

                let health_check_test = container_healthcheck_test::table
                    .select(container_healthcheck_test::cmd)
                    .filter(container_healthcheck_test::container_id.eq(&id))
                    .order_by(container_healthcheck_test::idx)
                    .load::<String>(reader)?;
                resource.add_health_check_test(health_check_test);

                let entrypoint = container_entrypoints::table
                    .select(container_entrypoints::cmd)
                    .filter(container_entrypoints::container_id.eq(&id))
                    .order_by(container_entrypoints::idx)
                    .load::<String>(reader)?;
                resource.add_entrypoint(entrypoint);

                let labels = container_labels::table
                    .select((container_labels::key, container_labels::value))
                    .filter(container_labels::container_id.eq(&id))
                    .load_iter(reader)?
                    .collect::<QueryResult<HashMap<String, String>>>()?;
                resource.add_labels(labels);

                let exposed_ports = container_exposed_ports::table
                    .select(container_exposed_ports::port)
                    .filter(container_exposed_ports::container_id.eq(&id))
                    .load(reader)?;
                resource.add_exposed_ports(exposed_ports);

                let device_cgroup_rules = container_device_cgroup_rules::table
                    .select(container_device_cgroup_rules::rule)
                    .filter(container_device_cgroup_rules::container_id.eq(&id))
                    .load(reader)?;
                resource.add_device_cgroup_rules(device_cgroup_rules);

                let ulimits = ContainerUlimit::query()
                    .filter(container_ulimits::container_id.eq(&id))
                    .load(reader)?;
                resource.add_ulimits(ulimits);

                let dns = container_dns::table
                    .select(container_dns::dns)
                    .filter(container_dns::container_id.eq(&id))
                    .load::<String>(reader)?;
                resource.add_dns(dns);

                let dns_options = container_dns_options::table
                    .select(container_dns_options::dns_option)
                    .filter(container_dns_options::container_id.eq(&id))
                    .load::<String>(reader)?;
                resource.add_dns_options(dns_options);

                let dns_search = container_dns_search::table
                    .select(container_dns_search::dns_search)
                    .filter(container_dns_search::container_id.eq(&id))
                    .load::<String>(reader)?;
                resource.add_dns_search(dns_search);

                let groups = container_group_add::table
                    .select(container_group_add::group_add)
                    .filter(container_group_add::container_id.eq(&id))
                    .load::<String>(reader)?;
                resource.add_group_add(groups);

                let sysctl = container_sysctls::table
                    .select((container_sysctls::key, container_sysctls::value))
                    .filter(container_sysctls::container_id.eq(&id))
                    .load_iter(reader)?
                    .collect::<QueryResult<HashMap<String, String>>>()?;
                resource.add_sysctl(sysctl);

                let log_config = container_log_config::table
                    .select((container_log_config::key, container_log_config::value))
                    .filter(container_log_config::container_id.eq(&id))
                    .load_iter(reader)?
                    .collect::<QueryResult<HashMap<String, String>>>()?;
                resource.add_log_config(log_config);

                let blkio_weight_device = ContainerBlkioWeightDevice::query()
                    .filter(container_blkio_weight_device::container_id.eq(&id))
                    .load(reader)?;
                resource
                    .add_blkio_weight_device(blkio_weight_device)
                    .map_err(HandleError::from_app)?;

                let blkio_device_read_bps = ContainerBlkioDeviceReadBps::query()
                    .filter(container_blkio_device_read_bps::container_id.eq(&id))
                    .load(reader)?;
                resource.add_blkio_device_read_bps(blkio_device_read_bps);

                let blkio_device_write_bps = ContainerBlkioDeviceWriteBps::query()
                    .filter(container_blkio_device_write_bps::container_id.eq(&id))
                    .load(reader)?;
                resource.add_blkio_device_write_bps(blkio_device_write_bps);

                let blkio_device_read_iops = ContainerBlkioDeviceReadIops::query()
                    .filter(container_blkio_device_read_iops::container_id.eq(&id))
                    .load(reader)?;
                resource.add_blkio_device_read_iops(blkio_device_read_iops);

                let blkio_device_write_iops = ContainerBlkioDeviceWriteIops::query()
                    .filter(container_blkio_device_write_iops::container_id.eq(&id))
                    .load(reader)?;
                resource.add_blkio_device_write_iops(blkio_device_write_iops);

                let security_opts = container_securityopts::table
                    .select(container_securityopts::opt)
                    .filter(container_securityopts::container_id.eq(&id))
                    .load(reader)?;
                resource.add_security_opts(security_opts);

                let masked_paths = container_masked_paths::table
                    .select(container_masked_paths::path)
                    .filter(container_masked_paths::container_id.eq(&id))
                    .load(reader)?;
                resource.add_masked_paths(masked_paths);

                let read_only_paths = container_readonly_paths::table
                    .select(container_readonly_paths::path)
                    .filter(container_readonly_paths::container_id.eq(&id))
                    .load(reader)?;
                resource.add_read_only_paths(read_only_paths);

                // Need an async function to have the full information.
                let file_binds_res = FileBind::query()
                    .inner_join(container_file_binds::table)
                    .filter(container_file_binds::container_id.eq(&id))
                    .load_iter::<FileBind, _>(reader)?
                    .map(|r| r.map(FileBindResource::new))
                    .collect::<QueryResult<Vec<FileBindResource>>>()?;
                let env_files_res = EnvFile::query()
                    .inner_join(container_env_files::table)
                    .filter(container_env_files::container_id.eq(&id))
                    .load_iter::<EnvFile, _>(reader)?
                    .map(|r| r.map(EnvFileResource::new))
                    .collect::<QueryResult<Vec<EnvFileResource>>>()?;
                let secret_refs_res = secret_refs::table
                    .inner_join(secrets::table)
                    .filter(secret_refs::container_id.eq(&id))
                    .order_by(secret_refs::id)
                    .select((SecretRef::as_select(), Secret::as_select()))
                    .load_iter::<(SecretRef<'static>, Secret<'static>), _>(reader)?
                    .map(|r| {
                        r.map(|(secret_ref, secret)| SecretRefResource::new(secret_ref, secret))
                    })
                    .collect::<QueryResult<Vec<SecretRefResource>>>()?;

                // Validate and normalize the resource
                resource.normalize();

                let resource = ContainerResource::new(
                    resource,
                    file_binds_res,
                    env_files_res,
                    secret_refs_res,
                );

                Ok(Some(resource))
            })
            .await?;

        Ok(container)
    }

    /// Finds the unique id of the container with the given local id
    #[instrument(skip(self))]
    pub(crate) async fn find_container_by_local_id(
        &self,
        local_id: String,
    ) -> Result<Option<Uuid>> {
        let id = self
            .handle
            .for_read(|reader| {
                containers::table
                    .filter(containers::local_id.eq(local_id))
                    .select(containers::id)
                    .first::<SqlUuid>(reader)
                    .map(|id| *id)
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await?;

        Ok(id)
    }
}

fn has_missing_networks(
    connection: &mut SqliteConnection,
    container_id: &SqlUuid,
) -> std::result::Result<bool, HandleError> {
    select(exists(
        container_networks::table
            .inner_join(networks::table)
            .filter(container_networks::container_id.eq(container_id))
            .filter(networks::status.eq(NetworkStatus::Missing)),
    ))
    .get_result::<bool>(connection)
    .map_err(HandleError::from)
}

fn has_missing_volumes(
    connection: &mut SqliteConnection,
    container_id: &SqlUuid,
) -> std::result::Result<bool, HandleError> {
    select(exists(
        container_volumes::table
            .inner_join(volumes::table)
            .filter(container_volumes::container_id.eq(container_id))
            .filter(volumes::status.eq(VolumeStatus::Missing)),
    ))
    .get_result::<bool>(connection)
    .map_err(HandleError::from)
}

fn has_missing_device_mappings(
    connection: &mut SqliteConnection,
    container_id: &SqlUuid,
) -> std::result::Result<bool, HandleError> {
    select(exists(
        container_device_mappings::table
            .inner_join(device_mappings::table)
            .filter(container_device_mappings::container_id.eq(container_id))
            .filter(device_mappings::status.eq(DeviceMappingStatus::Missing)),
    ))
    .get_result::<bool>(connection)
    .map_err(HandleError::from)
}

fn has_missing_device_requests(
    connection: &mut SqliteConnection,
    container_id: &SqlUuid,
) -> std::result::Result<bool, HandleError> {
    select(exists(
        container_device_requests::table
            .inner_join(device_requests::table)
            .filter(container_device_requests::container_id.eq(container_id))
            .filter(device_requests::status.eq(DeviceRequestStatus::Missing)),
    ))
    .get_result::<bool>(connection)
    .map_err(HandleError::from)
}

fn has_missing_file_binds(
    connection: &mut SqliteConnection,
    container_id: &SqlUuid,
) -> std::result::Result<bool, HandleError> {
    select(exists(
        container_file_binds::table
            .inner_join(file_binds::table)
            .filter(container_file_binds::container_id.eq(container_id))
            .filter(file_binds::status.eq(FileBindStatus::Missing)),
    ))
    .get_result::<bool>(connection)
    .map_err(HandleError::from)
}

fn has_missing_env_files(
    connection: &mut SqliteConnection,
    container_id: &SqlUuid,
) -> std::result::Result<bool, HandleError> {
    select(exists(
        container_env_files::table
            .inner_join(env_files::table)
            .filter(container_env_files::container_id.eq(container_id))
            .filter(env_files::status.eq(EnvFileStatus::Missing)),
    ))
    .get_result::<bool>(connection)
    .map_err(HandleError::from)
}

fn has_missing_network_options(
    connection: &mut SqliteConnection,
    container_id: &SqlUuid,
) -> std::result::Result<bool, HandleError> {
    select(exists(
        network_options::table
            .inner_join(networks::table)
            .filter(network_options::container_id.eq(container_id))
            .filter(
                network_options::status
                    .eq(NetworkOptionsStatus::Missing)
                    .or(networks::status.eq(NetworkStatus::Missing)),
            ),
    ))
    .get_result::<bool>(connection)
    .map_err(HandleError::from)
}

fn has_missing_secret_refs(
    connection: &mut SqliteConnection,
    container_id: &SqlUuid,
) -> std::result::Result<bool, HandleError> {
    select(exists(
        secret_refs::table
            .inner_join(secrets::table)
            .filter(secret_refs::container_id.eq(container_id))
            .filter(
                secret_refs::status
                    .eq(SecretRefStatus::Missing)
                    .or(secrets::status.eq(SecretStatus::Missing)),
            ),
    ))
    .get_result::<bool>(connection)
    .map_err(HandleError::from)
}

#[cfg(test)]
pub(crate) mod tests {
    use edgehog_store::db;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use crate::requests::container::tests::create_container_req;
    use crate::requests::device_mapping::tests::create_device_mapping_req;
    use crate::requests::device_request::tests::create_device_request;
    use crate::requests::env_file::tests::create_env_file_req;
    use crate::requests::file_bind::tests::create_file_bind_req;
    use crate::requests::image::tests::create_image_req;
    use crate::requests::network::tests::create_network_req;
    use crate::requests::volume::tests::create_volume_req;
    use crate::store::container::create::tests::stored_container_full;

    use super::*;

    pub(crate) async fn find_container(store: &StateStore, id: Uuid) -> Option<Container<'_>> {
        store
            .handle
            .for_read(move |reader| {
                Container::find_id(&SqlUuid::new(id))
                    .select(Container::as_select())
                    .first::<Container>(reader)
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn update_status() {
        let tmp = TempDir::with_prefix("update_status").unwrap();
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
        let mut exp = stored_container_full(container.id.0, &image);
        exp.status = ContainerStatus::Published;

        // Otherwise the image id in the container would be missing
        store.create_image(image.clone()).await.unwrap();

        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();

        store
            .update_container_status(exp.id.0, ContainerStatus::Published)
            .await
            .unwrap();

        let container = find_container(&store, container.id.0).await.unwrap();
        assert_eq!(container, exp);
    }

    #[tokio::test]
    async fn fetch_by_local_id() {
        let tmp = TempDir::with_prefix("fetch_by_local_id").unwrap();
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

        let exp = stored_container_full(container.id.0, &image);

        store.create_container(Box::new(container)).await.unwrap();

        let local_id = Uuid::new_v4();
        store
            .update_container_local_id(exp.id.0, Some(local_id.to_string()))
            .await
            .unwrap();

        let res = store
            .find_container_by_local_id(local_id.to_string())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(res, exp.id.0);
    }

    #[tokio::test]
    async fn should_load_container_in_state() {
        let tmp = TempDir::with_prefix("load_containers_in_state").unwrap();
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
        let exp = stored_container_full(container.id.0, &image);

        store.create_container(Box::new(container)).await.unwrap();

        let containers = store
            .load_containers_in_state(vec![ContainerStatus::Received])
            .await
            .unwrap();

        assert_eq!(containers, vec![(SqlUuid::new(exp.id.0), None)]);
    }

    #[tokio::test]
    async fn find_container_waits_for_missing_network_in_network_options() {
        use crate::requests::network_options::tests::create_network_options_req;

        let tmp = TempDir::with_prefix("find_container_net_opts").unwrap();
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

        store.create_image(image).await.unwrap();
        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        store
            .create_network_options(Box::new(network_options))
            .await
            .unwrap();

        // Network referenced by network_options is still Missing
        assert!(store.is_network_missing(network.id.0).await.unwrap());
        assert!(
            store
                .find_container(container.id.0)
                .await
                .unwrap()
                .is_none()
        );

        // Once the network arrives, find_container returns Some
        store.create_network(network).await.unwrap();
        assert!(
            store
                .find_container(container.id.0)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn find_container_waits_for_missing_secret_in_secret_ref() {
        use crate::requests::secret::tests::create_secret_req;
        use crate::requests::secret_ref::tests::create_secret_ref_req;

        let tmp = TempDir::with_prefix("find_container_secret_ref").unwrap();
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

        store.create_image(image).await.unwrap();
        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        store.create_secret_ref(secret_ref).await.unwrap();

        // Secret referenced by secret_ref is still Missing
        assert!(store.is_secret_missing(secret.id.0).await.unwrap());
        assert!(
            store
                .find_container(container.id.0)
                .await
                .unwrap()
                .is_none()
        );

        // Once the secret arrives, find_container returns Some
        store.create_secret(secret).await.unwrap();
        assert!(
            store
                .find_container(container.id.0)
                .await
                .unwrap()
                .is_some()
        );
    }
}
