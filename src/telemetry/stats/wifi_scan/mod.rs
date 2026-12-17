// This file is part of Edgehog.
//
// Copyright 2022-2026 SECO Mind Srl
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

#[cfg(feature = "wifiscanner")]
mod cli;
#[cfg(all(feature = "zbus", target_os = "linux"))]
mod dbus;

use astarte_device_sdk::chrono::Utc;
use astarte_device_sdk::{Client, IntoAstarteObject};

use crate::data::send_object_with_timestamp;
use crate::telemetry::sender::TelemetryTask;

pub(crate) const INTERFACE: &str = "io.edgehog.devicemanager.WiFiScanResults";

#[derive(Debug, IntoAstarteObject, PartialEq)]
#[astarte_object(rename_all = "camelCase")]
pub struct WifiScanResult {
    channel: i32,
    connected: bool,
    essid: String,
    mac_address: String,
    rssi: i32,
}

impl WifiScanResult {
    async fn send<C>(self, client: &mut C)
    where
        C: Client,
    {
        send_object_with_timestamp(client, INTERFACE, "/ap", self, Utc::now()).await;
    }
}

#[derive(Debug, Default)]
pub(crate) struct WifiScan {
    #[cfg(all(feature = "zbus", target_os = "linux"))]
    connection: Option<zbus::Connection>,
}

impl WifiScan {
    async fn read(&mut self) -> Vec<WifiScanResult> {
        cfg_if::cfg_if! {
            if #[cfg(all(feature = "zbus", target_os = "linux"))] {
                match self.scan_network_manager().await {
                    Ok(results) => results,
                    Err(err) => {
                        #[cfg(feature = "wifiscanner")]
                        {
                            tracing::warn!(
                                error = %err,
                                "couldn't get wifi networks via NetworkManager, falling back to wifiscanner"
                            );

                            WifiScanResult::read_wifiscanner().await.collect()
                        }
                        #[cfg(not(feature = "wifiscanner"))]
                        {
                            tracing::error!(error = %err, "couldn't get wifi networks via NetworkManager");

                            Vec::new()
                        }
                    }
                }
            } else if #[cfg(feature = "wifiscanner")] {
                WifiScanResult::read_wifiscanner().await.collect()
            } else {
                tracing::warn!("no wifi scan available");

                Vec::new()
            }
        }
    }
}

impl TelemetryTask for WifiScan {
    async fn send<C>(&mut self, client: &mut C)
    where
        C: Client + Send,
    {
        for scan in self.read().await {
            scan.send(client).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::AstarteData;
    use astarte_device_sdk::aggregate::AstarteObject;
    use astarte_device_sdk::pairing::api::PairingApi;
    use astarte_device_sdk::store::SqliteStore;
    use astarte_device_sdk::transport::mqtt::Mqtt;
    use astarte_device_sdk_mock::MockDeviceClient;
    use mockall::{Sequence, predicate};

    use super::*;

    #[tokio::test]
    async fn wifi_scan_test() {
        let scans = [
            WifiScanResult {
                channel: 11,
                connected: true,
                essid: "TestNet".to_string(),
                mac_address: "ab:cd:ef:01:23:45".to_string(),
                rssi: -55,
            },
            WifiScanResult {
                channel: 6,
                connected: false,
                essid: String::new(),
                mac_address: "00:11:22:33:44:55".to_string(),
                rssi: -80,
            },
        ];

        let expected_1 = AstarteObject::from_iter([
            ("channel".to_string(), AstarteData::Integer(11)),
            ("connected".to_string(), AstarteData::Boolean(true)),
            (
                "essid".to_string(),
                AstarteData::String("TestNet".to_string()),
            ),
            (
                "macAddress".to_string(),
                AstarteData::String("ab:cd:ef:01:23:45".to_string()),
            ),
            ("rssi".to_string(), AstarteData::Integer(-55)),
        ]);

        let expected_2 = AstarteObject::from_iter([
            ("channel".to_string(), AstarteData::Integer(6)),
            ("connected".to_string(), AstarteData::Boolean(false)),
            ("essid".to_string(), AstarteData::String(String::new())),
            (
                "macAddress".to_string(),
                AstarteData::String("00:11:22:33:44:55".to_string()),
            ),
            ("rssi".to_string(), AstarteData::Integer(-80)),
        ]);

        let mut client = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        client
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.WiFiScanResults"),
                predicate::eq("/ap"),
                predicate::eq(expected_1),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        client
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.WiFiScanResults"),
                predicate::eq("/ap"),
                predicate::eq(expected_2),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        for scan in scans {
            scan.send(&mut client).await;
        }
    }
}
