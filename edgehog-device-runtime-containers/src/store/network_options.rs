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

use bollard::models::{EndpointIpamConfig, EndpointSettings};
use diesel::dsl::exists;
use diesel::{
    BoolExpressionMethods, ExpressionMethods, QueryDsl, RunQueryDsl, delete, insert_or_ignore_into,
    prelude::*, select, update,
};
use edgehog_store::conversions::SqlUuid;
use edgehog_store::db::HandleError;
use edgehog_store::models::QueryModel;
use edgehog_store::models::containers::container::Container;
use edgehog_store::models::containers::network::Network;
use edgehog_store::models::containers::network_options::NetworkOptionsStatus;
use edgehog_store::models::containers::network_options::{
    NetworkOptions, NetworkOptionsAlias, NetworkOptionsDnsName, NetworkOptionsDriverOpt,
    NetworkOptionsLink, NetworkOptionsLinkLocalIp, StoredNetworkOptions,
};
use edgehog_store::schema::containers::{
    containers, network_options, network_options_aliases, network_options_dns_names,
    network_options_driver_opts, network_options_link_local_ips, network_options_links, networks,
};
use tracing::{debug, instrument};
use uuid::Uuid;

use crate::requests::network_options::CreateNetworkOptions;

use super::{Result, StateStore, StoreError};

impl StateStore {
    /// Stores the network options received from the CreateRequest
    #[instrument(skip_all, fields(%create_network_options.id))]
    pub(crate) async fn create_network_options(
        &self,
        create_network_options: Box<CreateNetworkOptions>,
    ) -> Result<()> {
        let stored_network_options = StoredNetworkOptions::from(*create_network_options);

        self.handle
            .for_write(move |writer| {
                let already_exists = select(exists(
                    network_options::table.filter(
                        network_options::id
                            .eq(stored_network_options.basic_types.id)
                            .or(network_options::network_id
                                .eq(stored_network_options.basic_types.network_id)
                                .and(
                                    network_options::container_id
                                        .eq(stored_network_options.basic_types.container_id),
                                )),
                    ),
                ))
                .get_result::<bool>(writer)?;

                if already_exists {
                    debug!("network options already exist");

                    return Ok(());
                }

                insert_or_ignore_into(containers::table)
                    .values(Container::missing(
                        stored_network_options.basic_types.container_id,
                    ))
                    .execute(writer)?;

                insert_or_ignore_into(networks::table)
                    .values(Network::missing(
                        stored_network_options.basic_types.network_id,
                    ))
                    .execute(writer)?;

                let modified = insert_or_ignore_into(network_options::table)
                    .values(&stored_network_options.basic_types)
                    .execute(writer)?;

                if modified > 0 {
                    insert_or_ignore_into(network_options_link_local_ips::table)
                        .values(stored_network_options.link_local_ips)
                        .execute(writer)?;

                    insert_or_ignore_into(network_options_links::table)
                        .values(&stored_network_options.links)
                        .execute(writer)?;

                    insert_or_ignore_into(network_options_driver_opts::table)
                        .values(&stored_network_options.driver_opts)
                        .execute(writer)?;

                    insert_or_ignore_into(network_options_dns_names::table)
                        .values(&stored_network_options.dns_names)
                        .execute(writer)?;

                    insert_or_ignore_into(network_options_aliases::table)
                        .values(&stored_network_options.aliases)
                        .execute(writer)?;
                }

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Returns `true` if the network options exist in the store with [`NetworkOptionsStatus::Missing`].
    #[instrument(skip(self))]
    pub(crate) async fn is_network_options_missing(
        &self,
        network_options_id: Uuid,
    ) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    NetworkOptions::find_id(&SqlUuid::new(network_options_id))
                        .filter(network_options::status.eq(NetworkOptionsStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }

    /// Updates the state of a network_options
    #[instrument(skip(self))]
    pub(crate) async fn update_network_options_status(
        &self,
        network_options_id: Uuid,
        status: NetworkOptionsStatus,
    ) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    NetworkOptions::find_id(&SqlUuid::new(network_options_id))
                        .filter(network_options::status.ne(NetworkOptionsStatus::Missing)),
                )
                .set(network_options::status.eq(status))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Deletes a [`NetworkOptions`]
    #[instrument(skip(self))]
    pub(crate) async fn delete_network_options(&self, network_options_id: Uuid) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = delete(NetworkOptions::find_id(&SqlUuid::new(network_options_id)))
                    .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    pub(crate) async fn load_network_options_to_publish(&self) -> Result<Vec<SqlUuid>> {
        let network_options = self
            .handle
            .for_read(move |reader| {
                let network_options = network_options::table
                    .select(network_options::id)
                    .filter(network_options::status.eq(NetworkOptionsStatus::Received))
                    .load::<SqlUuid>(reader)?;

                Ok(network_options)
            })
            .await?;

        Ok(network_options)
    }
}

pub(crate) fn load_stored_network_options_vec_fields(
    reader: &mut SqliteConnection,
    network_options: NetworkOptions,
) -> QueryResult<StoredNetworkOptions> {
    let network_options_id = network_options.id;
    let network_options_link_local_ips = network_options_link_local_ips::table
        .filter(network_options_link_local_ips::network_options_id.eq(&network_options_id))
        .load::<NetworkOptionsLinkLocalIp>(reader)?;
    let network_options_links = network_options_links::table
        .filter(network_options_links::network_options_id.eq(&network_options_id))
        .load::<NetworkOptionsLink>(reader)?;
    let network_options_driver_opts = network_options_driver_opts::table
        .filter(network_options_driver_opts::network_options_id.eq(&network_options_id))
        .load::<NetworkOptionsDriverOpt>(reader)?;
    let network_options_dns_names = network_options_dns_names::table
        .filter(network_options_dns_names::network_options_id.eq(&network_options_id))
        .load::<NetworkOptionsDnsName>(reader)?;
    let network_options_aliases = network_options_aliases::table
        .filter(network_options_aliases::network_options_id.eq(&network_options_id))
        .load::<NetworkOptionsAlias>(reader)?;

    Ok(StoredNetworkOptions {
        basic_types: network_options,
        link_local_ips: network_options_link_local_ips,
        links: network_options_links,
        driver_opts: network_options_driver_opts,
        dns_names: network_options_dns_names,
        aliases: network_options_aliases,
    })
}

impl From<CreateNetworkOptions> for StoredNetworkOptions {
    fn from(value: CreateNetworkOptions) -> Self {
        let CreateNetworkOptions {
            id,
            deployment_id: _,
            container_id,
            network_id,
            ipv4_address,
            ipv6_address,
            link_local_ips,
            links,
            mac_address,
            aliases,
            driver_opt_keys,
            driver_opt_values,
            gw_priority,
            gateway,
            ip_address,
            ip_prefix_len,
            ipv6_gateway,
            global_ipv6_address,
            global_ipv6_prefix_len,
            dns_names,
        } = value;
        let basic_types = NetworkOptions {
            id: SqlUuid::new(id),
            container_id: SqlUuid::new(container_id),
            network_id: SqlUuid::new(network_id),
            status: NetworkOptionsStatus::default(),
            mac_address,
            ipv4_address,
            ipv6_address,
            gw_priority,
            gateway,
            ip_address,
            ip_prefix_len,
            ipv6_gateway,
            global_ipv6_address,
            global_ipv6_prefix_len,
        };
        let link_local_ips = link_local_ips
            .unwrap_or_default()
            .into_iter()
            .map(|ip| NetworkOptionsLinkLocalIp {
                network_options_id: SqlUuid::from(Uuid::from(value.id)),
                ip,
            })
            .collect();

        let links = links
            .unwrap_or_default()
            .into_iter()
            .map(|link| NetworkOptionsLink {
                network_options_id: SqlUuid::from(Uuid::from(value.id)),
                link,
            })
            .collect();
        let driver_opts = driver_opt_keys
            .unwrap_or_default()
            .into_iter()
            .zip(driver_opt_values.unwrap_or_default())
            .map(|(key, val)| NetworkOptionsDriverOpt {
                network_options_id: SqlUuid::from(Uuid::from(value.id)),
                option_key: key,
                option_value: val,
            })
            .collect();

        let dns_names = dns_names
            .unwrap_or_default()
            .into_iter()
            .map(|dns_name| NetworkOptionsDnsName {
                network_options_id: SqlUuid::from(Uuid::from(value.id)),
                dns_name,
            })
            .collect();

        let aliases = aliases
            .unwrap_or_default()
            .into_iter()
            .map(|alias| NetworkOptionsAlias {
                network_options_id: SqlUuid::from(Uuid::from(value.id)),
                alias,
            })
            .collect();

        Self {
            basic_types,
            link_local_ips,

            links,

            driver_opts,
            dns_names,

            aliases,
        }
    }
}

/// creates an EndpointSettings instance out of a NetworkOptions
pub(crate) fn create_endpoint_settings(
    StoredNetworkOptions {
        basic_types,
        link_local_ips,
        links,
        driver_opts,
        dns_names,
        aliases,
    }: StoredNetworkOptions,
) -> EndpointSettings {
    let link_local_ips = (!link_local_ips.is_empty())
        .then_some(link_local_ips.into_iter().map(|value| value.ip).collect());
    let links = (!links.is_empty()).then_some(links.into_iter().map(|value| value.link).collect());
    let aliases =
        (!aliases.is_empty()).then_some(aliases.into_iter().map(|value| value.alias).collect());
    let driver_opts = (!driver_opts.is_empty()).then_some(
        driver_opts
            .into_iter()
            .map(|value| (value.option_key, value.option_value))
            .collect(),
    );
    let dns_names = (!dns_names.is_empty())
        .then_some(dns_names.into_iter().map(|value| value.dns_name).collect());
    EndpointSettings {
        ipam_config: Some(EndpointIpamConfig {
            ipv4_address: basic_types.ipv4_address,
            ipv6_address: basic_types.ipv6_address,
            link_local_ips,
        }),
        links,
        aliases,
        driver_opts,
        dns_names,
        mac_address: basic_types.mac_address,
        gw_priority: basic_types.gw_priority,
        network_id: Some(basic_types.network_id.to_string()),
        endpoint_id: None,
        gateway: basic_types.gateway,
        ip_address: basic_types.ip_address,
        ip_prefix_len: basic_types.ip_prefix_len.map(|v| v as i64),
        ipv6_gateway: basic_types.ipv6_gateway,
        global_ipv6_address: basic_types.global_ipv6_address,
        global_ipv6_prefix_len: basic_types.global_ipv6_prefix_len,
    }
}

#[cfg(test)]
pub(crate) mod tests {

    use std::collections::HashMap;

    use crate::requests::container::tests::create_container_req;
    use crate::requests::deployment::CreateDeployment;
    use crate::requests::{ReqUuid, VecReqUuid};

    use super::*;

    use diesel::OptionalExtension;
    use edgehog_store::db;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use crate::requests::device_mapping::tests::create_device_mapping_req;
    use crate::requests::device_request::tests::create_device_request;
    use crate::requests::env_file::tests::create_env_file_req;
    use crate::requests::file_bind::tests::create_file_bind_req;
    use crate::requests::image::tests::create_image_req;
    use crate::requests::network::tests::create_network_req;
    use crate::requests::network_options::tests::create_network_options_req;
    use crate::requests::volume::tests::create_volume_req;

    async fn find_stored_network_options(
        store: &StateStore,
        id: Uuid,
    ) -> Option<StoredNetworkOptions> {
        store
            .handle
            .for_read(move |reader| {
                let Some(network_options) = NetworkOptions::find_id(&SqlUuid::new(id))
                    .first::<NetworkOptions>(reader)
                    .optional()?
                else {
                    return Ok(None);
                };

                Ok(Some(load_stored_network_options_vec_fields(
                    reader,
                    network_options,
                )?))
            })
            .await
            .unwrap()
    }

    fn expected_network_options(
        id: Uuid,
        container_id: Uuid,
        network_id: Uuid,
        status: NetworkOptionsStatus,
    ) -> NetworkOptions {
        NetworkOptions {
            id: SqlUuid::new(id),
            container_id: SqlUuid::new(container_id),
            network_id: SqlUuid::new(network_id),
            status,
            ipv4_address: Some("172.20.30.33".to_string()),
            ipv6_address: Some("2001:db8::33".to_string()),
            mac_address: Some("02:42:ac:14:1e:21".to_string()),
            gw_priority: Some(10),
            gateway: Some("172.20.30.1".to_string()),
            ip_address: Some("172.20.30.36".to_string()),
            ip_prefix_len: Some(24),
            ipv6_gateway: Some("2001:db8::1".to_string()),
            global_ipv6_address: Some("2001:db8:1::33".to_string()),
            global_ipv6_prefix_len: Some(64),
        }
    }

    #[tokio::test]
    async fn should_store() {
        let tmp = TempDir::with_prefix("store_network_options").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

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
        let network_options = create_network_options_req(
            deployment_id,
            Uuid::from(container.id),
            Uuid::from(network.id),
        );
        let deployment = CreateDeployment {
            id: ReqUuid(deployment_id),
            containers: VecReqUuid(vec![container.id]),
        };

        let network_id = network.id;
        let container_id = container.id;
        let network_options_id = network_options.id;
        store.create_image(image).await.unwrap();
        store.create_volume(volume).await.unwrap();
        store.create_network(network).await.unwrap();
        store.create_device_mapping(device_mapping).await.unwrap();
        store.create_device_request(device_request).await.unwrap();
        store.create_file_bind(file_bind).await.unwrap();
        store.create_env_file(env_file).await.unwrap();
        store.create_deployment(deployment).await.unwrap();
        store.create_container(Box::new(container)).await.unwrap();
        store
            .create_network_options(Box::new(network_options))
            .await
            .unwrap();

        let res = find_stored_network_options(&store, Uuid::from(network_options_id))
            .await
            .unwrap();

        let exp = expected_network_options(
            Uuid::from(network_options_id),
            Uuid::from(container_id),
            Uuid::from(network_id),
            NetworkOptionsStatus::default(),
        );

        assert_eq!(res.basic_types, exp);

        let link_local_ips: Vec<String> = res.link_local_ips.iter().map(|v| v.ip.clone()).collect();
        assert_eq!(
            link_local_ips,
            vec!["172.20.30.34".to_string(), "172.20.30.35".to_string()]
        );

        let links: Vec<String> = res.links.iter().map(|v| v.link.clone()).collect();
        assert_eq!(
            links,
            vec![
                "container_a:alias_a".to_string(),
                "container_b:alias_b".to_string()
            ]
        );

        let aliases: Vec<String> = res.aliases.iter().map(|v| v.alias.clone()).collect();
        assert_eq!(aliases, vec!["alias1".to_string(), "alias2".to_string()]);

        let driver_opts: HashMap<String, String> = res
            .driver_opts
            .iter()
            .map(|v| (v.option_key.clone(), v.option_value.clone()))
            .collect();
        assert_eq!(
            driver_opts,
            HashMap::from([
                ("driverOptKey1".to_string(), "driverOptValue1".to_string()),
                ("driverOptKey2".to_string(), "driverOptValues2".to_string()),
            ])
        );

        let dns_names: Vec<String> = res.dns_names.iter().map(|v| v.dns_name.clone()).collect();
        assert_eq!(
            dns_names,
            vec!["dns1".to_string(), "dns2".to_string(), "dns3".to_string()]
        );
    }

    #[tokio::test]
    async fn should_update() {
        let tmp = TempDir::with_prefix("update_network_options").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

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
        let deployment = CreateDeployment {
            id: ReqUuid(deployment_id),
            containers: VecReqUuid(vec![container.id]),
        };
        let network_options = create_network_options_req(
            deployment_id,
            Uuid::from(container.id),
            Uuid::from(network.id),
        );

        let network_id = network.id;
        let container_id = container.id;
        let network_options_id = network_options.id.0;
        store.create_image(image).await.unwrap();
        store.create_volume(volume).await.unwrap();
        store.create_network(network).await.unwrap();
        store.create_device_mapping(device_mapping).await.unwrap();
        store.create_device_request(device_request).await.unwrap();
        store.create_file_bind(file_bind).await.unwrap();
        store.create_env_file(env_file).await.unwrap();
        store.create_deployment(deployment).await.unwrap();
        store.create_container(Box::new(container)).await.unwrap();
        store
            .create_network_options(Box::new(network_options))
            .await
            .unwrap();

        store
            .update_network_options_status(network_options_id, NetworkOptionsStatus::Published)
            .await
            .unwrap();

        let res = find_stored_network_options(&store, network_options_id)
            .await
            .unwrap();

        let exp = expected_network_options(
            network_options_id,
            Uuid::from(container_id),
            Uuid::from(network_id),
            NetworkOptionsStatus::Published,
        );

        assert_eq!(res.basic_types, exp);
    }

    #[test]
    fn should_create_endpoint_settings() {
        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let network_id = Uuid::new_v4();

        let req = create_network_options_req(deployment_id, container_id, network_id);
        let stored = StoredNetworkOptions::from(req);
        let endpoint = create_endpoint_settings(stored);

        let exp = EndpointSettings {
            ipam_config: Some(EndpointIpamConfig {
                ipv4_address: Some("172.20.30.33".to_string()),
                ipv6_address: Some("2001:db8::33".to_string()),
                link_local_ips: Some(vec!["172.20.30.34".to_string(), "172.20.30.35".to_string()]),
            }),
            links: Some(vec![
                "container_a:alias_a".to_string(),
                "container_b:alias_b".to_string(),
            ]),
            aliases: Some(vec!["alias1".to_string(), "alias2".to_string()]),
            driver_opts: Some(HashMap::from([
                ("driverOptKey1".to_string(), "driverOptValue1".to_string()),
                ("driverOptKey2".to_string(), "driverOptValues2".to_string()),
            ])),
            dns_names: Some(vec![
                "dns1".to_string(),
                "dns2".to_string(),
                "dns3".to_string(),
            ]),
            mac_address: Some("02:42:ac:14:1e:21".to_string()),
            gw_priority: Some(10),
            network_id: Some(network_id.to_string()),
            endpoint_id: None,
            gateway: Some("172.20.30.1".to_string()),
            ip_address: Some("172.20.30.36".to_string()),
            ip_prefix_len: Some(24),
            ipv6_gateway: Some("2001:db8::1".to_string()),
            global_ipv6_address: Some("2001:db8:1::33".to_string()),
            global_ipv6_prefix_len: Some(64),
        };

        assert_eq!(endpoint, exp);
    }

    #[tokio::test]
    async fn should_store_before_container_and_network() {
        let tmp = TempDir::with_prefix("network_options_out_of_order").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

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
        let network_options = create_network_options_req(
            deployment_id,
            Uuid::from(container.id),
            Uuid::from(network.id),
        );

        // Create network_options BEFORE container and network
        store
            .create_network_options(Box::new(network_options.clone()))
            .await
            .unwrap();

        assert!(store.is_container_missing(container.id.0).await.unwrap());
        assert!(store.is_network_missing(network.id.0).await.unwrap());
        assert!(
            !store
                .is_network_options_missing(network_options.id.0)
                .await
                .unwrap()
        );
        assert_eq!(
            store.load_network_options_to_publish().await.unwrap(),
            vec![SqlUuid::new(network_options.id.0)]
        );

        let stored = find_stored_network_options(&store, network_options.id.0)
            .await
            .unwrap();
        assert_eq!(
            stored.basic_types,
            expected_network_options(
                network_options.id.0,
                container.id.0,
                network.id.0,
                NetworkOptionsStatus::Received,
            )
        );
        assert_eq!(stored.link_local_ips.len(), 2);
        assert_eq!(stored.links.len(), 2);
        assert_eq!(stored.aliases.len(), 2);
        assert_eq!(stored.driver_opts.len(), 2);
        assert_eq!(stored.dns_names.len(), 3);

        // Hydrate the missing network and container afterward
        store.create_network(network.clone()).await.unwrap();
        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();
        assert!(!store.is_container_missing(container.id.0).await.unwrap());
        assert!(!store.is_network_missing(network.id.0).await.unwrap());
    }

    #[tokio::test]
    async fn should_preserve_published_and_avoid_orphans_on_duplicate() {
        let tmp = TempDir::with_prefix("network_options_duplicate").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let network_id = Uuid::new_v4();
        let network_options = create_network_options_req(deployment_id, container_id, network_id);

        store
            .create_network_options(Box::new(network_options.clone()))
            .await
            .unwrap();
        store
            .update_network_options_status(network_options.id.0, NetworkOptionsStatus::Published)
            .await
            .unwrap();

        // Only Received rows should be returned by load_network_options_to_publish
        assert!(
            store
                .load_network_options_to_publish()
                .await
                .unwrap()
                .is_empty()
        );

        // Duplicate with same id but different container/network must not insert orphan missing rows
        let other_container = Uuid::new_v4();
        let other_network = Uuid::new_v4();
        let mut dup_by_id =
            create_network_options_req(deployment_id, other_container, other_network);
        dup_by_id.id = network_options.id;
        store
            .create_network_options(Box::new(dup_by_id))
            .await
            .unwrap();

        assert!(!store.is_container_missing(other_container).await.unwrap());
        assert!(!store.is_network_missing(other_network).await.unwrap());

        // Duplicate with same (network_id, container_id) and different id must not insert
        let mut dup_by_pair = create_network_options_req(deployment_id, container_id, network_id);
        dup_by_pair.id = ReqUuid(Uuid::new_v4());
        store
            .create_network_options(Box::new(dup_by_pair.clone()))
            .await
            .unwrap();

        assert!(
            find_stored_network_options(&store, dup_by_pair.id.0)
                .await
                .is_none()
        );
        let kept = find_stored_network_options(&store, network_options.id.0)
            .await
            .unwrap();
        assert_eq!(kept.basic_types.status, NetworkOptionsStatus::Published);
    }
}
