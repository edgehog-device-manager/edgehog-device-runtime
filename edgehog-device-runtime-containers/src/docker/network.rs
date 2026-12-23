// This file is part of Edgehog.
//
// Copyright 2023, 2024, 2026 SECO Mind Srl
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

//! Handles the container networks.

use std::{
    collections::HashMap,
    fmt::{Debug, Display},
    ops::{Deref, DerefMut},
    sync::OnceLock,
};

use bollard::errors::Error as BollardError;
use bollard::models::{Ipam, IpamConfig, NetworkCreateRequest, NetworkInspect};
use bollard::query_parameters::InspectNetworkOptions;
use edgehog_store::models::containers::network::{
    Network as StoreNetwork, NetworkIpamConfig as StoreNetworkIpamConfig,
};
use tracing::{debug, instrument, trace, warn};
use uuid::Uuid;

use crate::client::*;

/// Error for the network operations.
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum NetworkError {
    /// couldn't create the network
    Create(#[source] BollardError),
    /// couldn't inspect the network
    Inspect(#[source] BollardError),
    /// couldn't remove the network
    Remove(#[source] BollardError),
    /// couldn't convert [`DockerNetwork`] into [`Network`]
    Conversion(#[from] ConversionError),
}

/// Error converting [`DockerNetwork`] into [`Network`]
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum ConversionError {
    /// missing network name or id
    MissingName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetworkId {
    /// Id of the container network.
    pub(crate) id: Option<String>,
    /// The network's name.
    pub(crate) name: Uuid,
    /// Cache the name with a single allocation.
    ///
    /// Usually multiple functions are called in sequence.
    name_cache: OnceLock<String>,
}

impl NetworkId {
    pub(crate) fn new(id: Option<String>, name: Uuid) -> Self {
        Self {
            id,
            name,
            name_cache: OnceLock::new(),
        }
    }

    /// Get the network id or name if it's missing.
    #[instrument(skip_all)]
    pub(crate) fn network(&self) -> &str {
        match &self.id {
            Some(id) => {
                trace!("returning id");

                id.as_str()
            }
            None => {
                trace!("id missing, returning name");

                self.name_as_str()
            }
        }
    }

    pub(crate) fn name_as_str(&self) -> &str {
        self.name_cache
            .get_or_init(|| self.name.to_string())
            .as_str()
    }

    /// Set the id from docker.
    fn update(&mut self, id: String) {
        debug!("using id {id} for network {}", self.name);

        let old_id = self.id.replace(id);

        trace!(?old_id);
    }

    pub(crate) async fn inspect(
        &mut self,
        client: &Client,
    ) -> Result<Option<NetworkInspect>, NetworkError> {
        // We need to account to the case that we have an incorrect id, but it exists another
        // network with the correct name
        if let Some(id) = self.id.clone() {
            debug!("checking the id");

            let response = self.inspect_with(client, &id).await?;

            if response.is_some() {
                return Ok(response);
            }
        }
        // Use a variable to circumvent a bug in clippy
        let name = self.name_as_str().to_string();
        self.inspect_with(client, &name).await
    }

    /// Inspect a docker network.
    ///
    /// See the [Docker API reference](https://docs.docker.com/engine/api/v1.43/#tag/Network/operation/NetworkInspect)
    #[instrument(skip_all, fields(name = %self.name))]
    pub(crate) async fn inspect_with(
        &mut self,
        client: &Client,
        name: &str,
    ) -> Result<Option<NetworkInspect>, NetworkError> {
        debug!("inspecting the {}", self);

        let res = client
            .inspect_network(name, None::<InspectNetworkOptions>)
            .await;

        let network = match res {
            Ok(network) => network,
            Err(BollardError::DockerResponseServerError {
                status_code: 404,
                message,
            }) => {
                warn!("network not found: {message}");

                return Ok(None);
            }
            Err(err) => return Err(NetworkError::Inspect(err)),
        };

        trace!("network info: {network:?}");

        if let Some(id) = &network.id {
            self.update(id.clone());
        }

        Ok(Some(network))
    }

    /// Remove a docker network.
    ///
    /// See the [Docker API reference](https://docs.docker.com/engine/api/v1.43/#tag/Network/operation/NetworkDelete)
    #[instrument(skip_all)]
    pub(crate) async fn remove(&self, client: &Client) -> Result<Option<()>, NetworkError> {
        debug!("deleting {}", self);

        let res = client.remove_network(self.network()).await;

        match res {
            Ok(()) => Ok(Some(())),
            Err(BollardError::DockerResponseServerError {
                status_code: 404,
                message,
            }) => {
                warn!("network not found: {message}");

                Ok(None)
            }
            Err(err) => return Err(NetworkError::Remove(err)),
        }
    }
}

impl Display for NetworkId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(id) = &self.id {
            write!(f, "id: {id}, ")?;
        }

        write!(f, "name: {}", self.name)
    }
}

/// Container network struct.
///
/// Networks are user-defined networks that containers can be attached to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Network {
    pub(crate) id: NetworkId,
    pub(crate) req: Box<NetworkCreateRequest>,
}

impl Network {
    pub(crate) fn add_driver_opts(&mut self, opts: HashMap<String, String>) {
        if opts.is_empty() {
            return;
        }

        self.req.options.get_or_insert_default().extend(opts);
    }

    pub(crate) fn add_ipam_configs(&mut self, configs: Vec<StoreNetworkIpamConfig>) {
        if configs.is_empty() {
            return;
        }

        let iter = configs.into_iter().map(
            |StoreNetworkIpamConfig {
                 network_id: _,
                 idx: _,
                 subnet,
                 ip_range,
                 gateway,
             }| IpamConfig {
                subnet,
                ip_range,
                gateway,
                auxiliary_addresses: None,
            },
        );

        self.req
            .ipam
            .get_or_insert_default()
            .config
            .get_or_insert_default()
            .extend(iter);
    }

    pub(crate) fn add_ipam_options(&mut self, opts: HashMap<String, String>) {
        if opts.is_empty() {
            return;
        }

        self.req
            .ipam
            .get_or_insert_default()
            .options
            .get_or_insert_default()
            .extend(opts);
    }

    pub(crate) fn add_labels(&mut self, labels: HashMap<String, String>) {
        if labels.is_empty() {
            return;
        }

        self.req.labels.get_or_insert_default().extend(labels);
    }

    /// Create a new docker network.
    ///
    /// See the [Docker API reference](https://docs.docker.com/engine/api/v1.43/#tag/Network/operation/NetworkCreate)
    #[instrument(skip_all, fields(name = %self.name))]
    pub(crate) async fn create(&mut self, client: &Client) -> Result<(), NetworkError> {
        debug!("Create the {}", self);

        let options = *self.req.clone();

        let res = client
            .create_network(options)
            .await
            .map_err(NetworkError::Create)?;

        self.update(res.id);

        if !res.warning.is_empty() {
            warn!("network created with warning: {}", res.warning);
        }

        Ok(())
    }
}

impl Deref for Network {
    type Target = NetworkId;

    fn deref(&self) -> &Self::Target {
        &self.id
    }
}

impl DerefMut for Network {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.id
    }
}

impl Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Network{{{}}}", self.id)
    }
}

impl From<StoreNetwork> for Network {
    fn from(value: StoreNetwork) -> Self {
        let StoreNetwork {
            id,
            local_id,
            status: _,
            driver,
            internal,
            enable_ipv6,
            enable_ipv4,
            ipam_driver,
        } = value;

        let id = NetworkId::new(local_id, id.0);
        let name = id.name_as_str().to_string();

        let ipam = ipam_driver.map(|driver| Ipam {
            driver: Some(driver),
            ..Default::default()
        });

        Self {
            id,
            req: Box::new(NetworkCreateRequest {
                name,
                driver,
                internal,
                enable_ipv6,
                enable_ipv4,
                ipam,
                ..Default::default()
            }),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use edgehog_store::conversions::SqlUuid;
    use edgehog_store::models::containers::network::NetworkStatus;
    use mockall::predicate;

    use crate::docker_mock;

    use super::*;

    impl Network {
        pub(crate) fn new(id: Option<String>, name: Uuid) -> Self {
            let id = NetworkId::new(id, name);
            let name = id.name_as_str().to_string();

            Self {
                id,
                req: Box::new(NetworkCreateRequest {
                    name,
                    ..Default::default()
                }),
            }
        }
    }

    pub(crate) fn create_network_resource(id: Uuid) -> Network {
        let network_id = NetworkId::new(None, id);
        let name = network_id.name_as_str().to_string();

        Network {
            id: network_id,
            req: Box::new(NetworkCreateRequest {
                name,
                driver: Some("bridge".to_string()),
                internal: Some(true),
                enable_ipv6: Some(false),
                enable_ipv4: Some(true),
                options: Some(HashMap::from([("isolate".to_string(), "true".to_string())])),
                ipam: Some(Ipam {
                    driver: Some("default".to_string()),
                    config: Some(vec![
                        IpamConfig {
                            subnet: Some("172.28.0.0/16".to_string()),
                            ip_range: Some("172.28.5.0/24".to_string()),
                            gateway: None,
                            auxiliary_addresses: None,
                        },
                        IpamConfig {
                            subnet: Some("2001:db8::/64".to_string()),
                            ip_range: None,
                            gateway: Some("2001:db8::1".to_string()),
                            auxiliary_addresses: None,
                        },
                    ]),
                    options: Some(HashMap::from([("opt1".to_string(), "val1".to_string())])),
                }),
                labels: Some(HashMap::from([(
                    "com.example.env".to_string(),
                    "prod".to_string(),
                )])),
                ..Default::default()
            }),
        }
    }

    fn new_network(name: Uuid) -> Network {
        let mut network = Network::new(None, name);
        network.req.driver = Some("bridge".to_string());
        network.req.internal = Some(false);
        network.req.enable_ipv6 = Some(false);
        network
    }

    #[test]
    fn should_build_minimal_network() {
        let name = Uuid::now_v7();
        let network = Network::new(None, name);

        assert_eq!(
            *network.req,
            NetworkCreateRequest {
                name: name.to_string(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn should_omit_empty_collections_and_ipam() {
        let name = Uuid::now_v7();
        let mut network = Network::new(None, name);
        network.add_driver_opts(HashMap::new());
        network.add_ipam_configs(Vec::new());
        network.add_ipam_options(HashMap::new());
        network.add_labels(HashMap::new());

        assert_eq!(network.req.options, None);
        assert_eq!(network.req.ipam, None);
        assert_eq!(network.req.labels, None);
    }

    #[test]
    fn should_build_full_network_from_store() {
        let id = Uuid::now_v7();
        let store_net = StoreNetwork {
            id: SqlUuid::new(id),
            local_id: None,
            status: NetworkStatus::Received,
            driver: Some("bridge".to_string()),
            internal: Some(true),
            enable_ipv6: Some(false),
            enable_ipv4: Some(true),
            ipam_driver: Some("default".to_string()),
        };

        let mut network = Network::from(store_net);
        network.add_driver_opts(HashMap::from([("isolate".to_string(), "true".to_string())]));
        network.add_ipam_configs(vec![
            StoreNetworkIpamConfig {
                network_id: SqlUuid::new(id),
                idx: 0,
                subnet: Some("172.28.0.0/16".to_string()),
                ip_range: Some("172.28.5.0/24".to_string()),
                gateway: None,
            },
            StoreNetworkIpamConfig {
                network_id: SqlUuid::new(id),
                idx: 1,
                subnet: Some("2001:db8::/64".to_string()),
                ip_range: None,
                gateway: Some("2001:db8::1".to_string()),
            },
        ]);
        network.add_ipam_options(HashMap::from([("opt1".to_string(), "val1".to_string())]));
        network.add_labels(HashMap::from([(
            "com.example.env".to_string(),
            "prod".to_string(),
        )]));

        assert_eq!(network, create_network_resource(id));
    }

    #[tokio::test]
    async fn should_create_full_network() {
        let name = Uuid::now_v7();
        let labels = HashMap::from([("env".to_string(), "prod".to_string())]);
        let network_ipam = Ipam {
            driver: Some("default".to_string()),
            config: Some(vec![IpamConfig {
                subnet: Some("172.28.0.0/16".to_string()),
                ip_range: None,
                gateway: Some("172.28.0.1".to_string()),
                auxiliary_addresses: None,
            }]),
            options: None,
        };

        let expected_ipam = network_ipam.clone();
        let expected_labels = labels.clone();

        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            let mut mock = Client::new();

            let resp = bollard::models::NetworkCreateResponse {
                id: "id".to_string(),
                warning: String::new(),
            };

            let name_exp = name.to_string();
            mock.expect_create_network()
                .withf(move |option| {
                    option.name == name_exp
                        && option.enable_ipv4 == Some(false)
                        && option.ipam.as_ref() == Some(&expected_ipam)
                        && option.labels.as_ref() == Some(&expected_labels)
                })
                .once()
                .returning(move |_| Ok(resp.clone()));

            mock
        });

        let mut network = Network::new(None, name);
        network.req.enable_ipv4 = Some(false);
        network.req.ipam = Some(network_ipam);
        network.add_labels(labels);
        network.create(&docker).await.unwrap();
    }

    #[tokio::test]
    async fn should_create_network() {
        let name = Uuid::now_v7();

        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            let mut mock = Client::new();

            let resp = bollard::models::NetworkCreateResponse {
                id: "id".to_string(),
                warning: String::new(),
            };

            let name_exp = name.to_string();
            mock.expect_create_network()
                .withf(move |option| {
                    option.name == name_exp
                        && option
                            .driver
                            .as_ref()
                            .is_some_and(|driver| driver == "bridge")
                })
                .once()
                .returning(move |_| Ok(resp.clone()));

            mock
        });

        let mut network = new_network(name);
        network.create(&docker).await.unwrap();
    }

    #[tokio::test]
    async fn should_inspect_network() {
        let name = Uuid::now_v7();

        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            let mut mock = Client::new();
            let mut seq = mockall::Sequence::new();

            let network = bollard::models::NetworkInspect {
                name: Some(name.to_string()),
                id: Some("id".to_string()),
                driver: Some("bridge".to_string()),
                ..Default::default()
            };

            let resp = bollard::models::NetworkCreateResponse {
                id: "id".to_string(),
                warning: String::new(),
            };

            let name_exp = name.to_string();
            mock.expect_create_network()
                .withf(move |option| {
                    option.name == name_exp
                        && option
                            .driver
                            .as_ref()
                            .is_some_and(|driver| driver == "bridge")
                })
                .once()
                .in_sequence(&mut seq)
                .returning(move |_| Ok(resp.clone()));

            mock.expect_inspect_network()
                .withf(|name, _| name == "id")
                .once()
                .in_sequence(&mut seq)
                .returning(move |_, _| Ok(network.clone()));

            mock
        });

        let mut network = new_network(name);

        network.create(&docker).await.unwrap();
        let net = network.inspect(&docker).await.unwrap().unwrap();

        assert_eq!(net.name, Some(name.to_string()));
        assert_eq!(net.driver, Some("bridge".to_string()));
    }

    #[tokio::test]
    async fn should_inspect_not_found() {
        // Random image name
        let name = Uuid::now_v7();

        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            let mut mock = Client::new();

            let name_str = name.to_string();
            mock.expect_inspect_network()
                .with(predicate::eq(name_str), predicate::eq(None))
                .once()
                .returning(|_, _| Err(crate::tests::not_found_response()));

            mock
        });

        let mut network = new_network(name);

        let inspect = network
            .inspect(&docker)
            .await
            .expect("failed to inspect image");

        assert_eq!(inspect, None);
    }

    #[tokio::test]
    async fn remove_network() {
        let name = Uuid::now_v7();

        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            let mut mock = Client::new();

            let resp = bollard::models::NetworkCreateResponse {
                id: "id".to_string(),
                warning: String::new(),
            };

            let name_str = name.to_string();
            mock.expect_create_network()
                .withf(move |option| {
                    option.name == name_str
                        && option
                            .driver
                            .as_ref()
                            .is_some_and(|driver| driver == "bridge")
                })
                .once()
                .returning(move |_| Ok(resp.clone()));

            mock.expect_remove_network()
                .withf(move |name| name == "id")
                .once()
                .returning(|_| Ok(()));

            mock
        });

        let mut network = new_network(name);

        network.create(&docker).await.expect("failed to create");

        network
            .remove(&docker)
            .await
            .expect("error removing")
            .expect("none response");
    }
}
