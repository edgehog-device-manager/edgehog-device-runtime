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

//! Available [`Network`](crate::docker::network::Network) property.

use std::fmt::Display;

use astarte_device_sdk::{AstarteData, Client};
use bollard::models::NetworkInspect;
use uuid::Uuid;

use super::{AvailableProp, PropertyError};

const INTERFACE: &str = "io.edgehog.devicemanager.apps.AvailableNetworks";
const STATUS_IPAM_SUBNETS_KEY: &str = "statusIpam/subnets/key";
const STATUS_IPAM_SUBNETS_IPS_IN_USE: &str = "statusIpam/subnets/ipsInUse";
const STATUS_IPAM_SUBNETS_DYNAMIC_IPS_AVAILABLE: &str = "statusIpam/subnets/dynamicIpsAvailable";
const IPAM_CONFIG_SUBNETS: &str = "ipam/config/subnets";
const IPAM_CONFIG_IP_RANGES: &str = "ipam/config/ipRanges";
const IPAM_CONFIG_GATEWAYS: &str = "ipam/config/gateways";

const INSPECT_FIELDS: [&str; 6] = [
    STATUS_IPAM_SUBNETS_KEY,
    STATUS_IPAM_SUBNETS_IPS_IN_USE,
    STATUS_IPAM_SUBNETS_DYNAMIC_IPS_AVAILABLE,
    IPAM_CONFIG_SUBNETS,
    IPAM_CONFIG_IP_RANGES,
    IPAM_CONFIG_GATEWAYS,
];

/// Available network property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AvailableNetwork<'a> {
    id: &'a Uuid,
    inspect_data: Option<AvailableNetworkInspectData>,
}

impl<'a> AvailableNetwork<'a> {
    pub(crate) fn new(id: &'a Uuid) -> Self {
        Self {
            id,
            inspect_data: None,
        }
    }

    pub(crate) fn with_inspect(id: &'a Uuid, net_inspect: NetworkInspect) -> Self {
        Self {
            id,
            inspect_data: Some(AvailableNetworkInspectData::from(net_inspect)),
        }
    }

    async fn send_status_fields<D>(
        id: &Uuid,
        device: &mut D,
        data: AvailableNetworkStatus,
    ) -> Result<(), PropertyError>
    where
        D: Client + Send + Sync + 'static,
    {
        Self::send_field(id, device, "created", data.is_created()).await?;
        Self::send_field(id, device, "status", data).await
    }
}

impl AvailableProp for AvailableNetwork<'_> {
    type Data = AvailableNetworkStatus;

    fn interface() -> &'static str {
        INTERFACE
    }

    fn id(&self) -> &Uuid {
        self.id
    }

    async fn send_status<D>(self, device: &mut D, data: Self::Data) -> Result<(), PropertyError>
    where
        D: Client + Send + Sync + 'static,
    {
        Self::send_status_fields(self.id, device, data).await
    }

    async fn send<D>(self, device: &mut D, data: Self::Data) -> Result<(), PropertyError>
    where
        D: Client + Send + Sync + 'static,
    {
        Self::send_status_fields(self.id, device, data).await?;

        match self.inspect_data {
            Some(inspect) => {
                Self::send_field(self.id, device, STATUS_IPAM_SUBNETS_KEY, inspect.subnets).await?;
                Self::send_field(
                    self.id,
                    device,
                    STATUS_IPAM_SUBNETS_IPS_IN_USE,
                    inspect.ips_in_use,
                )
                .await?;
                Self::send_field(
                    self.id,
                    device,
                    STATUS_IPAM_SUBNETS_DYNAMIC_IPS_AVAILABLE,
                    inspect.dynamic_ips_available,
                )
                .await?;
                Self::send_field(
                    self.id,
                    device,
                    IPAM_CONFIG_SUBNETS,
                    inspect.ipam_config_subnet,
                )
                .await?;
                Self::send_field(
                    self.id,
                    device,
                    IPAM_CONFIG_IP_RANGES,
                    inspect.ipam_config_ip_range,
                )
                .await?;
                Self::send_field(
                    self.id,
                    device,
                    IPAM_CONFIG_GATEWAYS,
                    inspect.ipam_config_gateway,
                )
                .await?;
            }
            None => {
                for field in INSPECT_FIELDS {
                    Self::unset_field(self.id, device, field).await?;
                }
            }
        }

        Ok(())
    }

    async fn unset<D>(&self, device: &mut D) -> Result<(), PropertyError>
    where
        D: Client + Send + Sync + 'static,
    {
        Self::unset_field(self.id, device, "created").await?;
        Self::unset_field(self.id, device, "status").await?;

        for field in INSPECT_FIELDS {
            Self::unset_field(self.id, device, field).await?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AvailableNetworkInspectData {
    subnets: Vec<String>,
    ips_in_use: Vec<i64>,
    dynamic_ips_available: Vec<i64>,
    ipam_config_subnet: Vec<String>,
    ipam_config_ip_range: Vec<String>,
    ipam_config_gateway: Vec<String>,
}

fn convert_ipam_count<T>(value: Option<T>, field: &str) -> i64
where
    i64: TryFrom<T>,
    <i64 as TryFrom<T>>::Error: Display,
{
    value
        .and_then(|v| {
            i64::try_from(v)
                .inspect_err(|error| tracing::error!(%error, "couldn't convert {field}"))
                .ok()
        })
        .unwrap_or(-1)
}

impl From<NetworkInspect> for AvailableNetworkInspectData {
    fn from(net_inspect: NetworkInspect) -> Self {
        let (subnets, ips_in_use, dynamic_ips_available) = net_inspect
            .status
            .and_then(|status| status.ipam?.subnets)
            .unwrap_or_default()
            .into_iter()
            .map(|(subnet, subnet_status)| {
                let ip_in_use = convert_ipam_count(subnet_status.ips_in_use, "ips in use");
                let dynamic_ip_available = convert_ipam_count(
                    subnet_status.dynamic_ips_available,
                    "dynamic ips available",
                );

                (subnet, ip_in_use, dynamic_ip_available)
            })
            .collect::<(Vec<_>, Vec<_>, Vec<_>)>();

        let (ipam_config_subnet, ipam_config_ip_range, ipam_config_gateway) = net_inspect
            .ipam
            .and_then(|ipam| ipam.config)
            .unwrap_or_default()
            .into_iter()
            .map(|config| {
                (
                    config.subnet.unwrap_or_default(),
                    config.ip_range.unwrap_or_default(),
                    config.gateway.unwrap_or_default(),
                )
            })
            .collect::<(Vec<_>, Vec<_>, Vec<_>)>();

        Self {
            subnets,
            ips_in_use,
            dynamic_ips_available,
            ipam_config_subnet,
            ipam_config_ip_range,
            ipam_config_gateway,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AvailableNetworkStatus {
    Missing,
    Received,
    Present,
    Error,
}

impl AvailableNetworkStatus {
    pub(crate) fn is_created(&self) -> bool {
        matches!(self, Self::Present)
    }
}

impl Display for AvailableNetworkStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Missing => "Missing",
            Self::Received => "Received",
            Self::Present => "Present",
            Self::Error => "Error",
        })
    }
}

impl From<AvailableNetworkStatus> for AstarteData {
    fn from(status: AvailableNetworkStatus) -> Self {
        AstarteData::String(status.to_string())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use astarte_device_sdk_mock::{MockDeviceClient, mockall::Sequence};
    use bollard::models::{Ipam, IpamConfig, IpamStatus, NetworkStatus, SubnetStatus};
    use uuid::Uuid;

    use crate::properties::tests::{expect_send_field, expect_unset_field};

    use super::*;

    pub(crate) fn expect_available_network_send_status(
        client: &mut MockDeviceClient,
        seq: &mut Sequence,
        id: &Uuid,
        status: AvailableNetworkStatus,
    ) {
        expect_send_field(client, seq, INTERFACE, id, "created", status.is_created());
        expect_send_field(client, seq, INTERFACE, id, "status", status);
    }

    pub(crate) fn expect_available_network_send(
        client: &mut MockDeviceClient,
        seq: &mut Sequence,
        network: &AvailableNetwork<'_>,
        status: AvailableNetworkStatus,
    ) {
        expect_available_network_send_status(client, seq, network.id, status);

        match &network.inspect_data {
            Some(inspect) => {
                expect_send_field(
                    client,
                    seq,
                    INTERFACE,
                    network.id,
                    STATUS_IPAM_SUBNETS_KEY,
                    inspect.subnets.clone(),
                );
                expect_send_field(
                    client,
                    seq,
                    INTERFACE,
                    network.id,
                    STATUS_IPAM_SUBNETS_IPS_IN_USE,
                    inspect.ips_in_use.clone(),
                );
                expect_send_field(
                    client,
                    seq,
                    INTERFACE,
                    network.id,
                    STATUS_IPAM_SUBNETS_DYNAMIC_IPS_AVAILABLE,
                    inspect.dynamic_ips_available.clone(),
                );
                expect_send_field(
                    client,
                    seq,
                    INTERFACE,
                    network.id,
                    IPAM_CONFIG_SUBNETS,
                    inspect.ipam_config_subnet.clone(),
                );
                expect_send_field(
                    client,
                    seq,
                    INTERFACE,
                    network.id,
                    IPAM_CONFIG_IP_RANGES,
                    inspect.ipam_config_ip_range.clone(),
                );
                expect_send_field(
                    client,
                    seq,
                    INTERFACE,
                    network.id,
                    IPAM_CONFIG_GATEWAYS,
                    inspect.ipam_config_gateway.clone(),
                );
            }
            None => {
                for field in INSPECT_FIELDS {
                    expect_unset_field(client, seq, INTERFACE, network.id, field);
                }
            }
        }
    }

    pub(crate) fn expect_available_network_unset(
        client: &mut MockDeviceClient,
        seq: &mut Sequence,
        id: &Uuid,
    ) {
        expect_unset_field(client, seq, INTERFACE, id, "created");
        expect_unset_field(client, seq, INTERFACE, id, "status");

        for field in INSPECT_FIELDS {
            expect_unset_field(client, seq, INTERFACE, id, field);
        }
    }

    #[tokio::test]
    async fn should_store_network() {
        let id = Uuid::new_v4();
        let network_inspect = NetworkInspect {
            status: Some(NetworkStatus {
                ipam: Some(IpamStatus {
                    subnets: Some(HashMap::from([
                        (
                            "192.168.1.0/24".to_string(),
                            SubnetStatus {
                                ips_in_use: Some(10),
                                dynamic_ips_available: Some(200),
                            },
                        ),
                        (
                            "10.0.0.0/24".to_string(),
                            SubnetStatus {
                                ips_in_use: Some(5),
                                dynamic_ips_available: Some(150),
                            },
                        ),
                    ])),
                }),
            }),
            ipam: Some(Ipam {
                config: Some(vec![
                    IpamConfig {
                        subnet: Some("192.168.1.0/24".to_string()),
                        ip_range: Some("192.168.1.128/25".to_string()),
                        gateway: Some("192.168.1.1".to_string()),
                        ..Default::default()
                    },
                    IpamConfig {
                        subnet: Some("10.0.0.0/24".to_string()),
                        ip_range: Some("10.0.0.128/25".to_string()),
                        gateway: Some("10.0.0.1".to_string()),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let network = AvailableNetwork::with_inspect(&id, network_inspect);

        let mut client = MockDeviceClient::new();
        let mut seq = Sequence::new();

        expect_available_network_send(
            &mut client,
            &mut seq,
            &network,
            AvailableNetworkStatus::Present,
        );

        network
            .send(&mut client, AvailableNetworkStatus::Present)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn should_store_network_without_inspect() {
        let id = Uuid::new_v4();
        let network = AvailableNetwork::new(&id);

        let mut client = MockDeviceClient::new();
        let mut seq = Sequence::new();

        expect_available_network_send(
            &mut client,
            &mut seq,
            &network,
            AvailableNetworkStatus::Present,
        );

        network
            .send(&mut client, AvailableNetworkStatus::Present)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn should_send_network_status() {
        let id = Uuid::new_v4();
        let network = AvailableNetwork::new(&id);

        let mut client = MockDeviceClient::new();
        let mut seq = Sequence::new();

        expect_available_network_send_status(
            &mut client,
            &mut seq,
            &id,
            AvailableNetworkStatus::Received,
        );

        network
            .send_status(&mut client, AvailableNetworkStatus::Received)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn should_unset_network() {
        let id = Uuid::new_v4();

        let network = AvailableNetwork::new(&id);

        let mut client = MockDeviceClient::new();
        let mut seq = Sequence::new();

        expect_available_network_unset(&mut client, &mut seq, &id);

        network.unset(&mut client).await.unwrap();
    }

    #[test]
    fn test_network_inspect_into_available_network_inspect_data() {
        let network_inspect = NetworkInspect {
            status: Some(NetworkStatus {
                ipam: Some(IpamStatus {
                    subnets: Some(HashMap::from([(
                        "192.168.1.0/24".to_string(),
                        SubnetStatus {
                            ips_in_use: Some(10),
                            dynamic_ips_available: Some(200),
                        },
                    )])),
                }),
            }),
            ipam: Some(Ipam {
                config: Some(vec![IpamConfig {
                    subnet: Some("192.168.1.0/24".to_string()),
                    ip_range: Some("192.168.1.128/25".to_string()),
                    gateway: Some("192.168.1.1".to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = AvailableNetworkInspectData::from(network_inspect);

        let expected = AvailableNetworkInspectData {
            subnets: vec!["192.168.1.0/24".to_string()],
            ips_in_use: vec![10],
            dynamic_ips_available: vec![200],
            ipam_config_subnet: vec!["192.168.1.0/24".to_string()],
            ipam_config_ip_range: vec!["192.168.1.128/25".to_string()],
            ipam_config_gateway: vec!["192.168.1.1".to_string()],
        };

        assert_eq!(result, expected);
    }
}
