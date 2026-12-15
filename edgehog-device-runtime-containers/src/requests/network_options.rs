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

//! Create network option request

use astarte_device_sdk::FromEvent;

use super::ReqUuid;

/// Request to pull a Docker Network.
#[derive(Debug, Clone, FromEvent, PartialEq, Eq, PartialOrd, Ord)]
#[from_event(
    interface = "io.edgehog.devicemanager.apps.CreateNetworkOptionsRequest",
    path = "/networkOptions",
    rename_all = "camelCase",
    aggregation = "object"
)]
pub struct CreateNetworkOptions {
    #[mapping(required)]
    pub(crate) id: ReqUuid,
    #[mapping(required)]
    pub(crate) deployment_id: ReqUuid,
    #[mapping(required)]
    pub(crate) container_id: ReqUuid,
    #[mapping(required)]
    pub(crate) network_id: ReqUuid,
    pub(crate) ipv4_address: Option<String>,
    pub(crate) ipv6_address: Option<String>,
    pub(crate) link_local_ips: Option<Vec<String>>,
    pub(crate) links: Option<Vec<String>>,
    pub(crate) mac_address: Option<String>,
    pub(crate) aliases: Option<Vec<String>>,
    pub(crate) driver_opt_keys: Option<Vec<String>>,
    pub(crate) driver_opt_values: Option<Vec<String>>,
    pub(crate) gw_priority: Option<i64>,
    pub(crate) gateway: Option<String>,
    pub(crate) ip_address: Option<String>,
    pub(crate) ip_prefix_len: Option<i32>,
    pub(crate) ipv6_gateway: Option<String>,
    pub(crate) global_ipv6_address: Option<String>,
    pub(crate) global_ipv6_prefix_len: Option<i64>,
    pub(crate) dns_names: Option<Vec<String>>,
}

#[cfg(test)]
pub(crate) mod tests {

    use astarte_device_sdk::Timestamp;
    use astarte_device_sdk::{AstarteData, DeviceEvent, Value};
    use pretty_assertions::assert_eq;
    use uuid::Uuid;

    use super::*;

    pub(crate) fn create_network_options_req(
        deployment_id: Uuid,
        container_id: Uuid,
        network_id: Uuid,
    ) -> CreateNetworkOptions {
        let network_options_id = Uuid::new_v4();
        CreateNetworkOptions {
            id: ReqUuid(network_options_id),
            deployment_id: ReqUuid(deployment_id),
            container_id: ReqUuid(container_id),
            network_id: ReqUuid(network_id),
            ipv4_address: Some("172.20.30.33".to_string()),
            ipv6_address: Some("2001:db8::33".to_string()),
            link_local_ips: Some(vec!["172.20.30.34".to_string(), "172.20.30.35".to_string()]),
            links: Some(vec![
                "container_a:alias_a".to_string(),
                "container_b:alias_b".to_string(),
            ]),
            mac_address: Some("02:42:ac:14:1e:21".to_string()),
            aliases: Some(vec!["alias1".to_string(), "alias2".to_string()]),
            driver_opt_keys: Some(vec![
                "driverOptKey1".to_string(),
                "driverOptKey2".to_string(),
            ]),
            driver_opt_values: Some(vec![
                "driverOptValue1".to_string(),
                "driverOptValues2".to_string(),
            ]),
            gw_priority: Some(10),
            gateway: Some("172.20.30.1".to_string()),
            ip_address: Some("172.20.30.36".to_string()),
            ip_prefix_len: Some(24),
            ipv6_gateway: Some("2001:db8::1".to_string()),
            global_ipv6_address: Some("2001:db8:1::33".to_string()),
            global_ipv6_prefix_len: Some(64),
            dns_names: Some(vec![
                "dns1".to_string(),
                "dns2".to_string(),
                "dns3".to_string(),
            ]),
        }
    }

    pub fn create_network_options_request_event(req: &CreateNetworkOptions) -> DeviceEvent {
        let fields = [
            ("id", AstarteData::String(req.id.to_string())),
            (
                "deploymentId",
                AstarteData::String(req.deployment_id.to_string()),
            ),
            (
                "containerId",
                AstarteData::String(req.container_id.to_string()),
            ),
            ("networkId", AstarteData::String(req.network_id.to_string())),
            (
                "ipv4Address",
                AstarteData::String(req.ipv4_address.clone().unwrap()),
            ),
            (
                "ipv6Address",
                AstarteData::String(req.ipv6_address.clone().unwrap()),
            ),
            (
                "linkLocalIps",
                AstarteData::StringArray(req.link_local_ips.clone().unwrap()),
            ),
            (
                "links",
                AstarteData::StringArray(req.links.clone().unwrap()),
            ),
            (
                "macAddress",
                AstarteData::String(req.mac_address.clone().unwrap()),
            ),
            (
                "aliases",
                AstarteData::StringArray(req.aliases.clone().unwrap()),
            ),
            (
                "driverOptKeys",
                AstarteData::StringArray(req.driver_opt_keys.clone().unwrap()),
            ),
            (
                "driverOptValues",
                AstarteData::StringArray(req.driver_opt_values.clone().unwrap()),
            ),
            (
                "gwPriority",
                AstarteData::LongInteger(req.gw_priority.unwrap()),
            ),
            ("gateway", AstarteData::String(req.gateway.clone().unwrap())),
            (
                "ipAddress",
                AstarteData::String(req.ip_address.clone().unwrap()),
            ),
            (
                "ipPrefixLen",
                AstarteData::Integer(req.ip_prefix_len.unwrap()),
            ),
            (
                "ipv6Gateway",
                AstarteData::String(req.ipv6_gateway.clone().unwrap()),
            ),
            (
                "globalIpv6Address",
                AstarteData::String(req.global_ipv6_address.clone().unwrap()),
            ),
            (
                "globalIpv6PrefixLen",
                AstarteData::LongInteger(req.global_ipv6_prefix_len.unwrap()),
            ),
            (
                "dnsNames",
                AstarteData::StringArray(req.dns_names.clone().unwrap()),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

        DeviceEvent {
            interface: "io.edgehog.devicemanager.apps.CreateNetworkOptionsRequest".to_string(),
            path: "/networkOptions".to_string(),
            data: Value::Object {
                data: fields,
                timestamp: Timestamp::now(),
            },
        }
    }

    #[test]
    fn should_create_network_options() {
        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let network_id = Uuid::new_v4();
        let expected = create_network_options_req(deployment_id, container_id, network_id);
        let event = create_network_options_request_event(&expected);

        let request = CreateNetworkOptions::from_event(event).unwrap();

        assert_eq!(request, expected);
    }
}
