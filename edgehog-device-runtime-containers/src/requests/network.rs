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

//! Create network request

use astarte_device_sdk::FromEvent;

use super::{OptString, ReqUuid};

/// Request to pull a Docker Network.
#[derive(Debug, Clone, FromEvent, PartialEq, Eq, PartialOrd, Ord)]
#[from_event(
    interface = "io.edgehog.devicemanager.apps.CreateNetworkRequest",
    path = "/network",
    rename_all = "camelCase",
    aggregation = "object"
)]
pub struct CreateNetwork {
    #[mapping(required)]
    pub(crate) id: ReqUuid,
    #[mapping(required)]
    pub(crate) deployment_id: ReqUuid,
    pub(crate) driver: Option<OptString>,
    pub(crate) internal: Option<bool>,
    pub(crate) enable_ipv6: Option<bool>,
    pub(crate) enable_ipv4: Option<bool>,
    pub(crate) options: Option<Vec<String>>,
    pub(crate) ipam_driver: Option<OptString>,
    pub(crate) ipam_config_subnets: Option<Vec<String>>,
    pub(crate) ipam_config_ip_ranges: Option<Vec<String>>,
    pub(crate) ipam_config_gateways: Option<Vec<String>>,
    pub(crate) ipam_option_keys: Option<Vec<String>>,
    pub(crate) ipam_option_values: Option<Vec<String>>,
    pub(crate) labels_keys: Option<Vec<String>>,
    pub(crate) labels_values: Option<Vec<String>>,
}

#[cfg(test)]
pub(crate) mod tests {

    use astarte_device_sdk::Timestamp;
    use astarte_device_sdk::aggregate::AstarteObject;
    use astarte_device_sdk::{AstarteData, DeviceEvent, Value};
    use pretty_assertions::assert_eq;
    use uuid::Uuid;

    use super::*;

    pub(crate) fn create_network_req(deployment_id: Uuid) -> CreateNetwork {
        CreateNetwork {
            id: ReqUuid(Uuid::new_v4()),
            deployment_id: ReqUuid(deployment_id),
            driver: Some(OptString::from("bridge")),
            internal: Some(true),
            enable_ipv6: Some(false),
            enable_ipv4: Some(true),
            options: Some(vec!["isolate=true".to_string()]),
            ipam_driver: Some(OptString::from("default")),
            ipam_config_subnets: Some(vec![
                "172.28.0.0/16".to_string(),
                "2001:db8::/64".to_string(),
            ]),
            ipam_config_ip_ranges: Some(vec!["172.28.5.0/24".to_string()]),
            ipam_config_gateways: Some(vec!["".to_string(), "2001:db8::1".to_string()]),
            ipam_option_keys: Some(vec!["opt1".to_string()]),
            ipam_option_values: Some(vec!["val1".to_string()]),
            labels_keys: Some(vec!["com.example.env".to_string()]),
            labels_values: Some(vec!["prod".to_string()]),
        }
    }

    pub fn create_network_request_event(network: &CreateNetwork) -> DeviceEvent {
        let mut fields: AstarteObject = [
            ("id", AstarteData::String(network.id.to_string())),
            (
                "deploymentId",
                AstarteData::String(network.deployment_id.to_string()),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

        if let Some(driver) = network.driver.clone() {
            fields.insert("driver".to_string(), AstarteData::from(driver));
        }

        if let Some(internal) = network.internal {
            fields.insert("internal".to_string(), AstarteData::Boolean(internal));
        }

        if let Some(enable_ipv6) = network.enable_ipv6 {
            fields.insert("enableIpv6".to_string(), AstarteData::Boolean(enable_ipv6));
        }

        if let Some(enable_ipv4) = network.enable_ipv4 {
            fields.insert("enableIpv4".to_string(), AstarteData::Boolean(enable_ipv4));
        }

        if let Some(options) = network.options.clone() {
            fields.insert("options".to_string(), AstarteData::StringArray(options));
        }

        if let Some(ipam_driver) = network.ipam_driver.clone() {
            fields.insert("ipamDriver".to_string(), AstarteData::from(ipam_driver));
        }

        if let Some(ipam_config_subnets) = network.ipam_config_subnets.clone() {
            fields.insert(
                "ipamConfigSubnets".to_string(),
                AstarteData::StringArray(ipam_config_subnets),
            );
        }

        if let Some(ipam_config_ip_ranges) = network.ipam_config_ip_ranges.clone() {
            fields.insert(
                "ipamConfigIpRanges".to_string(),
                AstarteData::StringArray(ipam_config_ip_ranges),
            );
        }

        if let Some(ipam_config_gateways) = network.ipam_config_gateways.clone() {
            fields.insert(
                "ipamConfigGateways".to_string(),
                AstarteData::StringArray(ipam_config_gateways),
            );
        }

        if let Some(ipam_option_keys) = network.ipam_option_keys.clone() {
            fields.insert(
                "ipamOptionKeys".to_string(),
                AstarteData::StringArray(ipam_option_keys),
            );
        }

        if let Some(ipam_option_values) = network.ipam_option_values.clone() {
            fields.insert(
                "ipamOptionValues".to_string(),
                AstarteData::StringArray(ipam_option_values),
            );
        }

        if let Some(labels_keys) = network.labels_keys.clone() {
            fields.insert(
                "labelsKeys".to_string(),
                AstarteData::StringArray(labels_keys),
            );
        }

        if let Some(labels_values) = network.labels_values.clone() {
            fields.insert(
                "labelsValues".to_string(),
                AstarteData::StringArray(labels_values),
            );
        }

        DeviceEvent {
            interface: "io.edgehog.devicemanager.apps.CreateNetworkRequest".to_string(),
            path: "/network".to_string(),
            data: Value::Object {
                data: fields,
                timestamp: Timestamp::now(),
            },
        }
    }

    #[test]
    fn should_create_network_request() {
        let deployment_id = Uuid::new_v4();
        let network = create_network_req(deployment_id);
        let event = create_network_request_event(&network);

        let request = CreateNetwork::from_event(event).unwrap();

        assert_eq!(request, network);
    }

    #[test]
    fn should_create_minimal_network_request() {
        let deployment_id = Uuid::new_v4();
        let network = CreateNetwork {
            id: ReqUuid(Uuid::new_v4()),
            deployment_id: ReqUuid(deployment_id),
            driver: None,
            internal: None,
            enable_ipv6: None,
            enable_ipv4: None,
            options: None,
            ipam_driver: None,
            ipam_config_subnets: None,
            ipam_config_ip_ranges: None,
            ipam_config_gateways: None,
            ipam_option_keys: None,
            ipam_option_values: None,
            labels_keys: None,
            labels_values: None,
        };
        let event = create_network_request_event(&network);

        let request = CreateNetwork::from_event(event).unwrap();

        assert_eq!(request, network);
    }

    #[test]
    fn should_treat_empty_strings_as_empty_opt_string() {
        let deployment_id = Uuid::new_v4();
        let network = CreateNetwork {
            id: ReqUuid(Uuid::new_v4()),
            deployment_id: ReqUuid(deployment_id),
            driver: Some(OptString::from("")),
            internal: None,
            enable_ipv6: None,
            enable_ipv4: None,
            options: None,
            ipam_driver: Some(OptString::from("")),
            ipam_config_subnets: None,
            ipam_config_ip_ranges: None,
            ipam_config_gateways: None,
            ipam_option_keys: None,
            ipam_option_values: None,
            labels_keys: None,
            labels_values: None,
        };
        let event = create_network_request_event(&network);

        let request = CreateNetwork::from_event(event).unwrap();

        assert_eq!(request, network);
        assert_eq!(request.driver.and_then(Option::<String>::from), None);
        assert_eq!(request.ipam_driver.and_then(Option::<String>::from), None);
    }
}
