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
use diesel::query_dsl::methods::{FilterDsl, SelectDsl};
use diesel::{
    ExpressionMethods, HasQuery, OptionalExtension, QueryResult, RunQueryDsl, delete, insert_into,
    insert_or_ignore_into, select, update,
};
use edgehog_store::conversions::SqlUuid;
use edgehog_store::db::HandleError;
use edgehog_store::models::QueryModel;
use edgehog_store::models::containers::network::{
    Network, NetworkDriverOpts, NetworkIpamConfig, NetworkIpamOption, NetworkLabel, NetworkStatus,
};
use edgehog_store::schema::containers::{
    network_driver_opts, network_ipam_configs, network_ipam_options, network_labels, networks,
};
use itertools::Itertools;
use tracing::instrument;
use uuid::Uuid;

use crate::docker::network::Network as ContainerNetwork;
use crate::requests::{OptString, network::CreateNetwork};
use crate::resource::network::NetworkResource;

use super::{Result, StateStore, StoreError, split_key_value};

impl StateStore {
    /// Stores the network received from the CreateRequest
    #[instrument(skip_all, fields(%create_network.id))]
    pub(crate) async fn create_network(&self, create_network: CreateNetwork) -> Result<()> {
        let opts = Vec::<NetworkDriverOpts>::try_from(&create_network)?;
        let ipam_configs = Vec::<NetworkIpamConfig>::try_from(&create_network)?;
        let ipam_options = Vec::<NetworkIpamOption>::try_from(&create_network)?;
        let labels = Vec::<NetworkLabel>::try_from(&create_network)?;
        let network = Network::from(create_network);

        self.handle
            .for_write(move |writer| {
                let modified = insert_into(networks::table)
                    .values(&network)
                    .on_conflict(networks::id)
                    .do_update()
                    .set(&network)
                    .filter(networks::status.eq(NetworkStatus::Missing))
                    .execute(writer)?;

                if modified > 0 {
                    insert_or_ignore_into(network_driver_opts::table)
                        .values(opts)
                        .execute(writer)?;

                    insert_or_ignore_into(network_ipam_configs::table)
                        .values(ipam_configs)
                        .execute(writer)?;

                    insert_or_ignore_into(network_ipam_options::table)
                        .values(ipam_options)
                        .execute(writer)?;

                    insert_or_ignore_into(network_labels::table)
                        .values(labels)
                        .execute(writer)?;
                }

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Returns `true` if the network exists in the store with [`NetworkStatus::Missing`].
    #[instrument(skip(self))]
    pub(crate) async fn is_network_missing(&self, network_id: Uuid) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    Network::find_id(&SqlUuid::new(network_id))
                        .filter(networks::status.eq(NetworkStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }

    /// Updates the state of a network
    #[instrument(skip(self))]
    pub(crate) async fn update_network_status(
        &self,
        network_id: Uuid,
        status: NetworkStatus,
    ) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    Network::find_id(&SqlUuid::new(network_id))
                        .filter(networks::status.ne(NetworkStatus::Missing)),
                )
                .set(networks::status.eq(status))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Updates the local id of a [`Network`]
    #[instrument(skip(self))]
    pub(crate) async fn update_network_local_id(
        &self,
        network_id: Uuid,
        local_id: Option<String>,
    ) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    Network::find_id(&SqlUuid::new(network_id))
                        .filter(networks::status.ne(NetworkStatus::Missing)),
                )
                .set(networks::local_id.eq(local_id))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Deletes a [`Network`]
    #[instrument(skip(self))]
    pub(crate) async fn delete_network(&self, network_id: Uuid) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated =
                    delete(Network::find_id(&SqlUuid::new(network_id))).execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    pub(crate) async fn load_networks_to_publish(&self) -> Result<Vec<SqlUuid>> {
        let networks = self
            .handle
            .for_read(move |reader| {
                let networks = networks::table
                    .select(networks::id)
                    .filter(networks::status.eq(NetworkStatus::Received))
                    .load::<SqlUuid>(reader)?;

                Ok(networks)
            })
            .await?;

        Ok(networks)
    }

    #[instrument(skip(self))]
    pub(crate) async fn find_network(&self, network_id: Uuid) -> Result<Option<NetworkResource>> {
        let network = self
            .handle
            .for_read(move |reader| {
                let id = SqlUuid::new(network_id);
                let Some(network) = Network::query()
                    .filter(networks::id.eq(id))
                    .filter(networks::status.ne(NetworkStatus::Missing))
                    .first::<Network>(reader)
                    .optional()?
                else {
                    return Ok(None);
                };

                let mut resource = ContainerNetwork::from(network);

                let driver_opts = network_driver_opts::table
                    .select((network_driver_opts::name, network_driver_opts::value))
                    .filter(network_driver_opts::network_id.eq(id))
                    .load_iter(reader)?
                    .collect::<QueryResult<HashMap<String, String>>>()?;
                resource.add_driver_opts(driver_opts);

                let ipam_configs = diesel::QueryDsl::order_by(
                    network_ipam_configs::table.filter(network_ipam_configs::network_id.eq(id)),
                    network_ipam_configs::idx.asc(),
                )
                .load::<NetworkIpamConfig>(reader)?;
                resource.add_ipam_configs(ipam_configs);

                let ipam_options = network_ipam_options::table
                    .select((network_ipam_options::name, network_ipam_options::value))
                    .filter(network_ipam_options::network_id.eq(id))
                    .load_iter(reader)?
                    .collect::<QueryResult<HashMap<String, String>>>()?;
                resource.add_ipam_options(ipam_options);

                let labels = network_labels::table
                    .select((network_labels::key, network_labels::value))
                    .filter(network_labels::network_id.eq(id))
                    .load_iter(reader)?
                    .collect::<QueryResult<HashMap<String, String>>>()?;
                resource.add_labels(labels);

                Ok(Some(NetworkResource::new(resource)))
            })
            .await?;

        Ok(network)
    }

    /// Finds the unique id of the network with the given local id
    ///
    /// Returns the id of the network and the reference.
    #[instrument(skip(self))]
    pub(crate) async fn find_network_by_local_id(&self, local_id: String) -> Result<Option<Uuid>> {
        let id = self
            .handle
            .for_read(|reader| {
                networks::table
                    .filter(networks::local_id.eq(local_id))
                    .select(networks::id)
                    .first::<SqlUuid>(reader)
                    .map(|id| *id)
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await?;

        Ok(id)
    }
}

impl From<CreateNetwork> for Network {
    fn from(
        CreateNetwork {
            id,
            deployment_id: _,
            driver,
            internal,
            enable_ipv6,
            enable_ipv4,
            options: _,
            ipam_driver,
            ipam_config_subnets: _,
            ipam_config_ip_ranges: _,
            ipam_config_gateways: _,
            ipam_option_keys: _,
            ipam_option_values: _,
            labels_keys: _,
            labels_values: _,
        }: CreateNetwork,
    ) -> Self {
        Self {
            id: SqlUuid::new(id),
            local_id: None,
            status: NetworkStatus::default(),
            driver: driver.and_then(Option::<String>::from),
            internal,
            enable_ipv6,
            enable_ipv4,
            ipam_driver: ipam_driver.and_then(Option::<String>::from),
        }
    }
}

// Takes the options
impl TryFrom<&CreateNetwork> for Vec<NetworkDriverOpts> {
    type Error = StoreError;

    fn try_from(value: &CreateNetwork) -> std::result::Result<Self, Self::Error> {
        let network_id = SqlUuid::new(value.id);

        value
            .options
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|s| {
                split_key_value(s)
                    .map(|(name, value)| NetworkDriverOpts {
                        network_id,
                        name: name.to_string(),
                        value: value.unwrap_or_default().to_string(),
                    })
                    .ok_or(StoreError::ParseKeyValue {
                        ctx: "network driver options",
                        value: s.to_string(),
                    })
            })
            .try_collect()
    }
}

fn non_empty_at(slice: &[String], idx: usize) -> Option<String> {
    slice
        .get(idx)
        .and_then(|s| Option::<String>::from(OptString::from(s.as_str())))
}

impl TryFrom<&CreateNetwork> for Vec<NetworkIpamConfig> {
    type Error = StoreError;

    fn try_from(value: &CreateNetwork) -> std::result::Result<Self, Self::Error> {
        let network_id = SqlUuid::new(value.id);
        let subnets = value.ipam_config_subnets.as_deref().unwrap_or_default();
        let ip_ranges = value.ipam_config_ip_ranges.as_deref().unwrap_or_default();
        let gateways = value.ipam_config_gateways.as_deref().unwrap_or_default();

        let len = subnets.len().max(ip_ranges.len()).max(gateways.len());
        let mut configs = Vec::with_capacity(len);

        for idx in 0..len {
            let subnet = non_empty_at(subnets, idx);
            let ip_range = non_empty_at(ip_ranges, idx);
            let gateway = non_empty_at(gateways, idx);

            if subnet.is_none() && ip_range.is_none() && gateway.is_none() {
                continue;
            }

            let idx = i64::try_from(idx).map_err(|_| StoreError::Conversion {
                ctx: format!("network ipam config index {idx} out of range"),
            })?;

            configs.push(NetworkIpamConfig {
                network_id,
                idx,
                subnet,
                ip_range,
                gateway,
            });
        }

        Ok(configs)
    }
}

fn zip_key_values<'a>(
    keys: &'a Option<Vec<String>>,
    values: &'a Option<Vec<String>>,
    ctx: &'static str,
) -> Result<impl Iterator<Item = (&'a str, &'a str)>> {
    let keys = keys.as_deref().unwrap_or_default();
    let values = values.as_deref().unwrap_or_default();

    if keys.len() != values.len() {
        return Err(StoreError::Conversion {
            ctx: format!(
                "couldn't zip {ctx} keys ({}) and values ({})",
                keys.len(),
                values.len()
            ),
        });
    }

    Ok(keys
        .iter()
        .zip(values.iter())
        .map(|(k, v)| (k.as_str(), v.as_str())))
}

impl TryFrom<&CreateNetwork> for Vec<NetworkIpamOption> {
    type Error = StoreError;

    fn try_from(value: &CreateNetwork) -> std::result::Result<Self, Self::Error> {
        let network_id = SqlUuid::new(value.id);

        Ok(zip_key_values(
            &value.ipam_option_keys,
            &value.ipam_option_values,
            "network ipam options",
        )?
        .map(|(name, value)| NetworkIpamOption {
            network_id,
            name: name.to_string(),
            value: value.to_string(),
        })
        .collect())
    }
}

impl TryFrom<&CreateNetwork> for Vec<NetworkLabel> {
    type Error = StoreError;

    fn try_from(value: &CreateNetwork) -> std::result::Result<Self, Self::Error> {
        let network_id = SqlUuid::new(value.id);

        Ok(
            zip_key_values(&value.labels_keys, &value.labels_values, "network labels")?
                .map(|(key, value)| NetworkLabel {
                    network_id,
                    key: key.to_string(),
                    value: value.to_string(),
                })
                .collect(),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::docker::network::tests::create_network_resource;
    use crate::requests::ReqUuid;
    use crate::requests::network::tests::create_network_req;

    use super::*;

    use edgehog_store::db;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    async fn find_network(store: &StateStore, id: Uuid) -> Option<Network> {
        store
            .handle
            .for_read(move |reader| {
                Network::query()
                    .filter(networks::id.eq(SqlUuid::new(id)))
                    .first::<Network>(reader)
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await
            .unwrap()
    }

    impl StateStore {
        pub(crate) async fn network_opts(
            &self,
            network_id: Uuid,
        ) -> Result<Vec<NetworkDriverOpts>> {
            let network = self
                .handle
                .for_read(move |reader| {
                    let network: Vec<NetworkDriverOpts> = network_driver_opts::table
                        .filter(network_driver_opts::network_id.eq(SqlUuid::new(network_id)))
                        .load(reader)?;

                    Ok(network)
                })
                .await?;

            Ok(network)
        }

        pub(crate) async fn network_ipam_configs(
            &self,
            network_id: Uuid,
        ) -> Result<Vec<NetworkIpamConfig>> {
            let configs = self
                .handle
                .for_read(move |reader| {
                    diesel::QueryDsl::order_by(
                        network_ipam_configs::table
                            .filter(network_ipam_configs::network_id.eq(SqlUuid::new(network_id))),
                        network_ipam_configs::idx.asc(),
                    )
                    .load(reader)
                    .map_err(HandleError::Query)
                })
                .await?;

            Ok(configs)
        }

        pub(crate) async fn network_ipam_options(
            &self,
            network_id: Uuid,
        ) -> Result<Vec<NetworkIpamOption>> {
            let opts = self
                .handle
                .for_read(move |reader| {
                    network_ipam_options::table
                        .filter(network_ipam_options::network_id.eq(SqlUuid::new(network_id)))
                        .load(reader)
                        .map_err(HandleError::Query)
                })
                .await?;

            Ok(opts)
        }

        pub(crate) async fn network_labels(&self, network_id: Uuid) -> Result<Vec<NetworkLabel>> {
            let labels = self
                .handle
                .for_read(move |reader| {
                    network_labels::table
                        .filter(network_labels::network_id.eq(SqlUuid::new(network_id)))
                        .load(reader)
                        .map_err(HandleError::Query)
                })
                .await?;

            Ok(labels)
        }
    }

    #[tokio::test]
    async fn should_store() {
        let tmp = TempDir::with_prefix("store_network").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let network = create_network_req(deployment_id);
        let network_id = network.id.0;
        store.create_network(network).await.unwrap();

        let res = find_network(&store, network_id).await.unwrap();

        let exp = Network {
            id: SqlUuid::new(network_id),
            local_id: None,
            status: NetworkStatus::Received,
            driver: Some("bridge".to_string()),
            internal: Some(true),
            enable_ipv6: Some(false),
            enable_ipv4: Some(true),
            ipam_driver: Some("default".to_string()),
        };

        assert_eq!(res, exp);

        let network_opts = store.network_opts(network_id).await.unwrap();
        assert_eq!(
            network_opts,
            vec![NetworkDriverOpts {
                network_id: SqlUuid::new(network_id),
                name: "isolate".to_string(),
                value: "true".to_string()
            }]
        );

        let ipam_configs = store.network_ipam_configs(network_id).await.unwrap();
        assert_eq!(
            ipam_configs,
            vec![
                NetworkIpamConfig {
                    network_id: SqlUuid::new(network_id),
                    idx: 0,
                    subnet: Some("172.28.0.0/16".to_string()),
                    ip_range: Some("172.28.5.0/24".to_string()),
                    gateway: None,
                },
                NetworkIpamConfig {
                    network_id: SqlUuid::new(network_id),
                    idx: 1,
                    subnet: Some("2001:db8::/64".to_string()),
                    ip_range: None,
                    gateway: Some("2001:db8::1".to_string()),
                },
            ]
        );

        let ipam_options = store.network_ipam_options(network_id).await.unwrap();
        assert_eq!(
            ipam_options,
            vec![NetworkIpamOption {
                network_id: SqlUuid::new(network_id),
                name: "opt1".to_string(),
                value: "val1".to_string(),
            }]
        );

        let labels = store.network_labels(network_id).await.unwrap();
        assert_eq!(
            labels,
            vec![NetworkLabel {
                network_id: SqlUuid::new(network_id),
                key: "com.example.env".to_string(),
                value: "prod".to_string(),
            }]
        );

        let found = store.find_network(network_id).await.unwrap().unwrap();
        assert_eq!(found.network, create_network_resource(network_id));
    }

    #[tokio::test]
    async fn should_store_minimal_and_empty_opt_strings() {
        let tmp = TempDir::with_prefix("store_minimal_network").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let network_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let network = CreateNetwork {
            id: ReqUuid(network_id),
            deployment_id: ReqUuid(deployment_id),
            driver: Some(OptString::from("")),
            internal: None,
            enable_ipv6: None,
            enable_ipv4: None,
            options: None,
            ipam_driver: Some(OptString::from("")),
            ipam_config_subnets: Some(vec!["".to_string()]),
            ipam_config_ip_ranges: Some(vec!["".to_string()]),
            ipam_config_gateways: None,
            ipam_option_keys: None,
            ipam_option_values: None,
            labels_keys: None,
            labels_values: None,
        };
        store.create_network(network).await.unwrap();

        let res = find_network(&store, network_id).await.unwrap();
        assert_eq!(
            res,
            Network {
                id: SqlUuid::new(network_id),
                local_id: None,
                status: NetworkStatus::Received,
                driver: None,
                internal: None,
                enable_ipv6: None,
                enable_ipv4: None,
                ipam_driver: None,
            }
        );

        let found = store.find_network(network_id).await.unwrap().unwrap();
        assert_eq!(found.network, ContainerNetwork::new(None, network_id));
    }

    #[tokio::test]
    async fn should_hydrate_missing_network_and_cascade_delete() {
        let tmp = TempDir::with_prefix("hydrate_missing_network").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let req = create_network_req(deployment_id);
        let network_id = req.id.0;

        // Insert missing placeholder
        store
            .handle
            .for_write(move |writer| {
                insert_into(networks::table)
                    .values(Network::missing(SqlUuid::new(network_id)))
                    .execute(writer)?;
                Ok(())
            })
            .await
            .unwrap();

        assert!(store.is_network_missing(network_id).await.unwrap());
        assert!(store.find_network(network_id).await.unwrap().is_none());

        store.create_network(req).await.unwrap();

        assert!(!store.is_network_missing(network_id).await.unwrap());
        let found = store.find_network(network_id).await.unwrap().unwrap();
        assert_eq!(found.network.req.enable_ipv4, Some(true));
        assert!(found.network.req.ipam.is_some());
        assert!(found.network.req.labels.is_some());

        // Duplicate create must not overwrite non-missing status or child tables
        let mut dup = create_network_req(deployment_id);
        dup.id = ReqUuid(network_id);
        dup.driver = Some(OptString::from("overlay"));
        dup.labels_keys = Some(vec!["new_key".to_string()]);
        dup.labels_values = Some(vec!["new_val".to_string()]);
        store.create_network(dup).await.unwrap();

        let after_dup = store.find_network(network_id).await.unwrap().unwrap();
        assert_eq!(after_dup.network.req.driver.as_deref(), Some("bridge"));
        assert_eq!(
            after_dup.network.req.labels,
            Some(HashMap::from([(
                "com.example.env".to_string(),
                "prod".to_string()
            )]))
        );

        // Deleting network cascades to all child tables
        store.delete_network(network_id).await.unwrap();
        assert!(store.network_opts(network_id).await.unwrap().is_empty());
        assert!(
            store
                .network_ipam_configs(network_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .network_ipam_options(network_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(store.network_labels(network_id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn should_reject_mismatched_key_value_lengths() {
        let tmp = TempDir::with_prefix("mismatched_network_kv").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();

        let mut bad_ipam_opts = create_network_req(deployment_id);
        bad_ipam_opts.ipam_option_values = Some(vec![]);
        let err = store.create_network(bad_ipam_opts).await.unwrap_err();
        assert!(matches!(err, StoreError::Conversion { .. }));

        let mut bad_labels = create_network_req(deployment_id);
        bad_labels.labels_values = Some(vec!["a".to_string(), "b".to_string()]);
        let err = store.create_network(bad_labels).await.unwrap_err();
        assert!(matches!(err, StoreError::Conversion { .. }));
    }

    #[tokio::test]
    async fn should_update() {
        let tmp = TempDir::with_prefix("update_network").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let network = create_network_req(deployment_id);
        let network_id = network.id.0;
        store.create_network(network).await.unwrap();

        store
            .update_network_status(network_id, NetworkStatus::Published)
            .await
            .unwrap();

        let res = find_network(&store, network_id).await.unwrap();

        let exp = Network {
            id: SqlUuid::new(network_id),
            local_id: None,
            status: NetworkStatus::Published,
            driver: Some("bridge".to_string()),
            internal: Some(true),
            enable_ipv6: Some(false),
            enable_ipv4: Some(true),
            ipam_driver: Some("default".to_string()),
        };

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn find_network_by_local_id() {
        let tmp = TempDir::with_prefix("find_network_by_local_id").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let local_id = Uuid::new_v4();
        let network = create_network_req(deployment_id);
        let network_id = network.id.0;
        store.create_network(network).await.unwrap();

        store
            .update_network_local_id(network_id, Some(local_id.to_string()))
            .await
            .unwrap();

        let res = store
            .find_network_by_local_id(local_id.to_string())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(res, network_id);
    }
}
