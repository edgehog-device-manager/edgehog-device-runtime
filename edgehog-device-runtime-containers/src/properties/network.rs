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

//! Available [`Image`](crate::docker::image::Image) property.

use super::{AvailableProp, PropertyError};
use astarte_device_sdk::AstarteData;
pub use astarte_device_sdk::Client;
use bollard::plugin::NetworkInspect;
use std::fmt::Display;
use uuid::Uuid;

const INTERFACE: &str = "io.edgehog.devicemanager.apps.AvailableNetworks";

/// Available network property.
#[derive(Debug, Clone)]
pub(crate) struct AvailableNetwork<'a> {
    id: &'a Uuid,
    network_inspect_data: AvailableNetworkInspectData,
}

impl<'a> AvailableNetwork<'a> {
    pub(crate) fn new(id: &'a Uuid) -> Self {
        Self {
            id,
            network_inspect_data: AvailableNetworkInspectData::default(),
        }
    }

    pub(crate) fn with_inspect(id: &'a Uuid, net_inspect: NetworkInspect) -> Self {
        Self {
            id,
            network_inspect_data: AvailableNetworkInspectData::from(net_inspect),
        }
    }

    async fn send_inspect_data<D>(&self, device: &mut D) -> Result<(), PropertyError>
    where
        D: Client + Send + Sync + 'static,
    {
        Self::send_opt_field(
            self.id(),
            device,
            "statusIpam/subnets/key",
            self.network_inspect_data.subnets.clone(),
        )
        .await?;

        Self::send_opt_field(
            self.id(),
            device,
            "statusIpam/subnets/ipsInUse",
            self.network_inspect_data.ips_in_use.clone(),
        )
        .await?;
        Self::send_opt_field(
            self.id(),
            device,
            "statusIpam/subnets/dynamicIpsAvailable",
            self.network_inspect_data.dynamic_ips_available.clone(),
        )
        .await?;

        Self::send_opt_field(
            self.id(),
            device,
            "ipam/config/subnets",
            self.network_inspect_data.ipam_config_subnet.clone(),
        )
        .await?;
        Self::send_opt_field(
            self.id(),
            device,
            "ipam/config/ipRanges",
            self.network_inspect_data.ipam_config_ip_range.clone(),
        )
        .await?;
        Self::send_opt_field(
            self.id(),
            device,
            "ipam/config/gateways",
            self.network_inspect_data.ipam_config_gateway.clone(),
        )
        .await?;

        Ok(())
    }
}

impl<'a> AvailableProp for AvailableNetwork<'a> {
    type Data = AvailableNetworkStatus;

    fn interface() -> &'static str {
        INTERFACE
    }

    fn id(&self) -> &Uuid {
        self.id
    }

    async fn send_status<D>(
        self,
        device: &mut D,
        data: Self::Data,
    ) -> Result<(), super::PropertyError>
    where
        D: Client + Send + Sync + 'static,
    {
        Self::send_field(self.id(), device, "created", data.is_created()).await?;
        Self::send_field(self.id(), device, "status", data).await?;

        Ok(())
    }

    async fn send<D>(self, device: &mut D, data: Self::Data) -> Result<(), PropertyError>
    where
        D: Client + Send + Sync + 'static,
    {
        Self::send_field(self.id(), device, "created", data.is_created()).await?;
        Self::send_field(self.id(), device, "status", data).await?;
        Self::send_inspect_data(&self, device).await?;

        Ok(())
    }

    async fn unset<D>(&self, device: &mut D) -> Result<(), super::PropertyError>
    where
        D: Client + Send + Sync + 'static,
    {
        Self::unset_field(self.id(), device, "created").await?;
        Self::unset_field(self.id(), device, "status").await?;

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AvailableNetworkInspectData {
    subnets: Option<Vec<String>>,
    ips_in_use: Option<Vec<i64>>,
    dynamic_ips_available: Option<Vec<i64>>,
    ipam_config_subnet: Option<Vec<String>>,
    ipam_config_ip_range: Option<Vec<String>>,
    ipam_config_gateway: Option<Vec<String>>,
}

impl From<NetworkInspect> for AvailableNetworkInspectData {
    fn from(net_inspect: NetworkInspect) -> Self {
        let (subnets, ips_in_use, dynamic_ips_available) = net_inspect
            .status
            .and_then(|status| status.ipam?.subnets)
            .unwrap_or_default()
            .into_iter()
            .map(|(subnet, subnet_status)| {
                let ip_in_use = subnet_status
                    .ips_in_use
                    .and_then(|value| {
                        i64::try_from(value)
                            .inspect_err(
                                |error| tracing::error!(%error, "couldn't convert ips in use"),
                            )
                            .ok()
                    })
                    .unwrap_or(-1);

                let dynamic_ip_available = subnet_status
                    .dynamic_ips_available
                    .and_then(|value| {
                        i64::try_from(value)
                    .inspect_err(|error| {
                        tracing::error!(%error, "couldn't convert dynamic ips available")
                    })
                    .ok()
                    })
                    .unwrap_or(-1);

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
                    config.subnet.unwrap_or(String::new()),
                    config.ip_range.unwrap_or(String::new()),
                    config.gateway.unwrap_or(String::new()),
                )
            })
            .collect::<(Vec<_>, Vec<_>, Vec<_>)>();
        Self {
            subnets: Some(subnets),
            ips_in_use: Some(ips_in_use),
            dynamic_ips_available: Some(dynamic_ips_available),
            ipam_config_subnet: Some(ipam_config_subnet),
            ipam_config_ip_range: Some(ipam_config_ip_range),
            ipam_config_gateway: Some(ipam_config_gateway),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvailableNetworkStatus {
    Missing,
    Received,
    Present,
    Error,
}

impl AvailableNetworkStatus {
    pub fn is_created(&self) -> bool {
        match self {
            AvailableNetworkStatus::Missing
            | AvailableNetworkStatus::Received
            | AvailableNetworkStatus::Error => false,
            AvailableNetworkStatus::Present => true,
        }
    }
}

impl Display for AvailableNetworkStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AvailableNetworkStatus::Missing => write!(f, "Missing"),
            AvailableNetworkStatus::Received => write!(f, "Received"),
            AvailableNetworkStatus::Present => write!(f, "Present"),
            AvailableNetworkStatus::Error => write!(f, "Error"),
        }
    }
}

impl From<AvailableNetworkStatus> for AstarteData {
    fn from(status: AvailableNetworkStatus) -> Self {
        AstarteData::String(status.to_string())
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::AstarteData;
    use astarte_device_sdk_mock::{MockDeviceClient, mockall::Sequence};
    use bollard::plugin::{Ipam, IpamConfig, IpamStatus, NetworkStatus, SubnetStatus};
    use mockall::predicate;
    use std::collections::HashMap;
    use uuid::Uuid;

    use super::*;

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

        client
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/created")),
                predicate::eq(AstarteData::Boolean(true)),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/status")),
                predicate::eq(AstarteData::from(AvailableNetworkStatus::Present)),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/statusIpam/subnets/key")),
                predicate::eq(AstarteData::from(
                    network
                        .network_inspect_data
                        .clone()
                        .subnets
                        .unwrap()
                        .to_vec(),
                )),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/statusIpam/subnets/ipsInUse")),
                predicate::eq(AstarteData::from(
                    network
                        .network_inspect_data
                        .clone()
                        .ips_in_use
                        .unwrap()
                        .to_vec(),
                )),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/statusIpam/subnets/dynamicIpsAvailable")),
                predicate::eq(AstarteData::from(
                    network
                        .network_inspect_data
                        .clone()
                        .dynamic_ips_available
                        .unwrap()
                        .to_vec(),
                )),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/ipam/config/subnets")),
                predicate::eq(AstarteData::from(
                    network
                        .network_inspect_data
                        .clone()
                        .ipam_config_subnet
                        .unwrap()
                        .to_vec(),
                )),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/ipam/config/ipRanges")),
                predicate::eq(AstarteData::from(
                    network
                        .network_inspect_data
                        .clone()
                        .ipam_config_ip_range
                        .unwrap()
                        .to_vec(),
                )),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/ipam/config/gateways")),
                predicate::eq(AstarteData::from(
                    network
                        .network_inspect_data
                        .clone()
                        .ipam_config_gateway
                        .unwrap()
                        .to_vec(),
                )),
            )
            .returning(|_, _, _| Ok(()));

        network
            .send(&mut client, AvailableNetworkStatus::Present)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn should_unset_network() {
        let id = Uuid::new_v4();

        let network = AvailableNetwork::new(&id);

        let mut client = MockDeviceClient::new();
        let mut seq = Sequence::new();

        client
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/created")),
            )
            .returning(|_, _| Ok(()));

        client
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableNetworks"),
                predicate::eq(format!("/{id}/status")),
            )
            .returning(|_, _| Ok(()));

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
            subnets: Some(vec!["192.168.1.0/24".to_string()]),
            ips_in_use: Some(vec![10]),
            dynamic_ips_available: Some(vec![200]),
            ipam_config_subnet: Some(vec!["192.168.1.0/24".to_string()]),
            ipam_config_ip_range: Some(vec!["192.168.1.128/25".to_string()]),
            ipam_config_gateway: Some(vec!["192.168.1.1".to_string()]),
        };

        assert_eq!(result, expected);
    }
}
