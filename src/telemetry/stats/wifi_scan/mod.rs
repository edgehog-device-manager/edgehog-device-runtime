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

#[cfg(all(feature = "zbus", target_os = "linux"))]
pub(crate) mod network_manager;

#[cfg(all(feature = "zbus", target_os = "linux"))]
use std::collections::HashMap;
#[cfg(all(feature = "zbus", target_os = "linux"))]
use std::time::Duration;

use astarte_device_sdk::chrono::Utc;
use astarte_device_sdk::{Client, IntoAstarteObject};
#[cfg(feature = "wifiscanner")]
use eyre::{Context, Report};
#[cfg(all(feature = "zbus", target_os = "linux"))]
use futures::StreamExt;
#[cfg(any(feature = "wifiscanner", all(feature = "zbus", target_os = "linux")))]
use tracing::error;
#[cfg(all(feature = "zbus", target_os = "linux"))]
use tracing::{debug, warn};
#[cfg(feature = "wifiscanner")]
use wifiscanner::Wifi;
#[cfg(all(feature = "zbus", target_os = "linux"))]
use zbus::zvariant::OwnedObjectPath;

#[cfg(all(feature = "zbus", target_os = "linux"))]
use self::network_manager::{
    AccessPointProxy, DeviceProxy, NM_DEVICE_TYPE_WIFI, NetworkManagerProxy, WirelessProxy,
};
use crate::data::send_object_with_timestamp;
use crate::telemetry::sender::TelemetryTask;

pub(crate) const INTERFACE: &str = "io.edgehog.devicemanager.WiFiScanResults";

#[cfg(all(feature = "zbus", target_os = "linux"))]
const SCAN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, IntoAstarteObject, PartialEq)]
#[astarte_object(rename_all = "camelCase")]
pub struct WifiScanResult {
    channel: i32,
    connected: bool,
    essid: String,
    mac_address: String,
    rssi: i32,
}

#[cfg(feature = "wifiscanner")]
impl WifiScanResult {
    async fn read_wifiscanner() -> impl Iterator<Item = WifiScanResult> {
        tokio::task::spawn_blocking(|| {
            wifiscanner::scan().unwrap_or_else(|err| {
                // wifiscanner::Error doesn't impl Display
                error!(error = ?err, "couldn't get wifi networks");

                Vec::new()
            })
        })
        .await
        .unwrap_or_else(|err| {
            error!("couldn't get wifi networks: {}", Report::new(err));

            Vec::new()
        })
        .into_iter()
        .filter_map(|wifi| match WifiScanResult::try_from(wifi) {
            Ok(value) => Some(value),
            Err(err) => {
                error!("couldn't get wifi scan information: {err}");

                None
            }
        })
    }
}

#[cfg(feature = "wifiscanner")]
impl TryFrom<Wifi> for WifiScanResult {
    type Error = eyre::Report;

    fn try_from(wifi: Wifi) -> Result<Self, Self::Error> {
        let channel = wifi
            .channel
            .parse()
            .wrap_err_with(|| format!("channel value is not a valid i32: {}", wifi.channel))?;

        let rssi = wifi
            .signal_level
            .parse()
            .wrap_err_with(|| format!("rssi value is not a valid i32: {}", wifi.channel))?;

        Ok(WifiScanResult {
            channel,
            connected: false,
            essid: wifi.ssid,
            mac_address: wifi.mac,
            rssi,
        })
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
                            warn!(
                                error = %err,
                                "couldn't get wifi networks via NetworkManager, falling back to wifiscanner"
                            );

                            WifiScanResult::read_wifiscanner().await.collect()
                        }
                        #[cfg(not(feature = "wifiscanner"))]
                        {
                            error!(error = %err, "couldn't get wifi networks via NetworkManager");

                            Vec::new()
                        }
                    }
                }
            } else if #[cfg(feature = "wifiscanner")] {
                WifiScanResult::read_wifiscanner().await.collect()
            } else {
                Vec::new()
            }
        }
    }
}

#[cfg(all(feature = "zbus", target_os = "linux"))]
impl WifiScan {
    async fn connect(&mut self) -> eyre::Result<&zbus::Connection> {
        if self.connection.is_none() {
            let connection = zbus::Connection::system().await?;

            self.connection = Some(connection);
        }

        self.connection
            .as_ref()
            .ok_or_else(|| eyre::eyre!("dbus connection not initialized"))
    }

    async fn scan_network_manager(&mut self) -> eyre::Result<Vec<WifiScanResult>> {
        let connection = self.connect().await?.clone();

        match scan_with_connection(&connection, SCAN_TIMEOUT).await {
            Ok(results) => Ok(results),
            Err(err) => {
                // Reset cached connection so subsequent ticks reconnect cleanly.
                self.connection = None;

                Err(err)
            }
        }
    }
}

#[cfg(all(feature = "zbus", target_os = "linux"))]
async fn scan_with_connection(
    connection: &zbus::Connection,
    scan_timeout: Duration,
) -> eyre::Result<Vec<WifiScanResult>> {
    let nm = NetworkManagerProxy::new(connection).await?;
    let device_paths = nm.get_devices().await?;
    let mut results = Vec::new();

    for device_path in device_paths {
        let device = match DeviceProxy::builder(connection).path(&device_path) {
            Ok(builder) => match builder.build().await {
                Ok(dev) => dev,
                Err(err) => {
                    debug!(
                        error = %eyre::Report::new(err),
                        "couldn't build NetworkManager device proxy for {device_path}"
                    );
                    continue;
                }
            },
            Err(err) => {
                debug!(
                    error = %eyre::Report::new(err),
                    "invalid NetworkManager device path {device_path}"
                );
                continue;
            }
        };

        let device_type = match device.device_type().await {
            Ok(dev_type) => dev_type,
            Err(err) => {
                debug!(
                    error = %eyre::Report::new(err),
                    "couldn't get NetworkManager device type for {device_path}"
                );
                continue;
            }
        };

        if device_type != NM_DEVICE_TYPE_WIFI {
            continue;
        }

        let wireless = match WirelessProxy::builder(connection).path(&device_path) {
            Ok(builder) => match builder.build().await {
                Ok(w) => w,
                Err(err) => {
                    debug!(
                        error = %eyre::Report::new(err),
                        "couldn't build NetworkManager wireless proxy for {device_path}"
                    );
                    continue;
                }
            },
            Err(err) => {
                debug!(
                    error = %eyre::Report::new(err),
                    "invalid NetworkManager wireless path {device_path}"
                );
                continue;
            }
        };

        request_wireless_scan(&wireless, &device_path, scan_timeout).await;

        let active_ap = wireless.active_access_point().await.ok();
        let ap_paths = match wireless.get_all_access_points().await {
            Ok(paths) => paths,
            Err(err) => {
                error!(
                    error = %eyre::Report::new(err),
                    "couldn't get access points for {device_path}"
                );
                continue;
            }
        };

        for ap_path in ap_paths {
            match read_access_point(connection, &ap_path, active_ap.as_ref()).await {
                Ok(scan_result) => results.push(scan_result),
                Err(err) => {
                    debug!(error = %err, "couldn't read access point {ap_path}");
                }
            }
        }
    }

    Ok(results)
}

#[cfg(all(feature = "zbus", target_os = "linux"))]
async fn request_wireless_scan(
    wireless: &WirelessProxy<'_>,
    device_path: &OwnedObjectPath,
    scan_timeout: Duration,
) {
    let prev_last_scan = wireless.last_scan().await.ok();
    let mut scan_stream = wireless.receive_last_scan_changed().await;

    if let Err(err) = wireless.request_scan(HashMap::new()).await {
        debug!(
            error = %eyre::Report::new(err),
            "couldn't trigger NetworkManager wifi scan on {device_path}, reading cached access points"
        );
        return;
    }

    let wait_for_scan = async {
        while let Some(changed) = scan_stream.next().await {
            if let Ok(ts) = changed.get().await
                && Some(ts) != prev_last_scan
            {
                break;
            }
        }
    };

    if tokio::time::timeout(scan_timeout, wait_for_scan)
        .await
        .is_err()
    {
        debug!(
            "timed out waiting for NetworkManager wifi scan on {device_path}, reading cached access points"
        );
    }
}

#[cfg(all(feature = "zbus", target_os = "linux"))]
async fn read_access_point(
    connection: &zbus::Connection,
    ap_path: &OwnedObjectPath,
    active_ap: Option<&OwnedObjectPath>,
) -> eyre::Result<WifiScanResult> {
    let ap = AccessPointProxy::builder(connection)
        .path(ap_path)?
        .build()
        .await?;

    let frequency = ap.frequency().await?;
    let channel = freq_to_channel(frequency)
        .ok_or_else(|| eyre::eyre!("unsupported wifi frequency: {frequency} MHz"))?;

    let strength = ap.strength().await?;
    let rssi = strength_to_rssi(strength)
        .ok_or_else(|| eyre::eyre!("couldn't convert wifi strength {strength} to rssi"))?;

    let ssid_bytes = ap.ssid().await?;
    let essid = String::from_utf8_lossy(&ssid_bytes).into_owned();
    let mac_address = ap.hw_address().await?.to_lowercase();
    let connected = active_ap.is_some_and(|active| active.as_str() != "/" && active == ap_path);

    Ok(WifiScanResult {
        channel,
        connected,
        essid,
        mac_address,
        rssi,
    })
}

#[cfg(all(feature = "zbus", target_os = "linux"))]
fn calc_channel(freq: u32, base: u32) -> Option<i32> {
    let offset = freq.checked_sub(base)?;
    if offset.checked_rem(5)? != 0 {
        return None;
    }

    let channel = offset.checked_div(5)?;

    i32::try_from(channel).ok()
}

#[cfg(all(feature = "zbus", target_os = "linux"))]
fn freq_to_channel(freq: u32) -> Option<i32> {
    match freq {
        2484 => Some(14),
        2412..=2472 => calc_channel(freq, 2407),
        4915..=4980 => calc_channel(freq, 4000),
        5035..=5885 => calc_channel(freq, 5000),
        5935 => Some(2),
        5955..=7115 => calc_channel(freq, 5950),
        _ => None,
    }
}

#[cfg(all(feature = "zbus", target_os = "linux"))]
fn strength_to_rssi(strength: u8) -> Option<i32> {
    let clamped = i32::from(strength.min(100));
    let scaled = clamped.checked_mul(60)?.checked_div(100)?;

    (-100_i32).checked_add(scaled)
}

impl TelemetryTask for WifiScan {
    async fn send<C>(&mut self, client: &mut C)
    where
        C: Client + Send,
    {
        for scan in self.read().await {
            send_object_with_timestamp(client, INTERFACE, "/ap", scan, Utc::now()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::pairing::api::PairingApi;
    use astarte_device_sdk::store::SqliteStore;
    use astarte_device_sdk::transport::mqtt::Mqtt;
    use astarte_device_sdk_mock::MockDeviceClient;
    use mockall::predicate;

    use super::*;

    #[tokio::test]
    async fn wifi_scan_test() {
        let mut client = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        client
            .expect_send_object_with_timestamp()
            .times(..)
            .with(
                predicate::eq("io.edgehog.devicemanager.WiFiScanResults"),
                predicate::eq("/ap"),
                predicate::always(),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        WifiScan::default().send(&mut client).await;
    }

    #[cfg(feature = "wifiscanner")]
    #[test]
    fn get_hashmap_from_wifi_test() {
        let wifi = Wifi {
            mac: "ab:cd:ef:01:23:45".to_string(),
            ssid: "Vodafone Hotspot".to_string(),
            channel: "6".to_string(),
            signal_level: "-92".to_string(),
            security: "Open".to_string(),
        };
        let inter = WifiScanResult::try_from(wifi).unwrap();
        assert_eq!(
            inter,
            WifiScanResult {
                channel: 6,
                connected: false,
                essid: "Vodafone Hotspot".to_string(),
                mac_address: "ab:cd:ef:01:23:45".to_string(),
                rssi: -92
            }
        );
    }

    #[cfg(all(feature = "zbus", target_os = "linux"))]
    mod network_manager_tests {
        use std::sync::atomic::{AtomicI64, Ordering};

        use super::*;
        use astarte_device_sdk::aggregate::AstarteObject;
        use astarte_device_sdk::types::AstarteData;
        use zbus::Guid;
        use zbus::connection::Builder;
        use zbus::connection::socket::Channel;
        use zbus::interface;
        use zbus::object_server::SignalEmitter;
        use zbus::zvariant::OwnedObjectPath;

        struct MockNetworkManager {
            devices: Vec<OwnedObjectPath>,
        }

        #[interface(name = "org.freedesktop.NetworkManager")]
        impl MockNetworkManager {
            fn get_devices(&self) -> Vec<OwnedObjectPath> {
                self.devices.clone()
            }
        }

        struct MockDevice {
            device_type: u32,
        }

        #[interface(name = "org.freedesktop.NetworkManager.Device")]
        impl MockDevice {
            #[zbus(property)]
            fn device_type(&self) -> u32 {
                self.device_type
            }
        }

        struct MockWireless {
            allow_scan: bool,
            last_scan: AtomicI64,
            active_ap: OwnedObjectPath,
            aps: Vec<OwnedObjectPath>,
        }

        #[interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
        impl MockWireless {
            async fn request_scan(
                &self,
                _options: HashMap<String, zbus::zvariant::OwnedValue>,
                #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
            ) -> zbus::fdo::Result<()> {
                if !self.allow_scan {
                    return Err(zbus::fdo::Error::AccessDenied("scan denied".to_string()));
                }

                let next = self
                    .last_scan
                    .load(Ordering::SeqCst)
                    .checked_add(1000)
                    .unwrap_or(2000);
                self.last_scan.store(next, Ordering::SeqCst);
                self.last_scan_changed(&emitter)
                    .await
                    .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;

                Ok(())
            }

            fn get_all_access_points(&self) -> Vec<OwnedObjectPath> {
                self.aps.clone()
            }

            #[zbus(property)]
            fn active_access_point(&self) -> OwnedObjectPath {
                self.active_ap.clone()
            }

            #[zbus(property)]
            fn last_scan(&self) -> i64 {
                self.last_scan.load(Ordering::SeqCst)
            }
        }

        struct MockAccessPoint {
            ssid: Vec<u8>,
            hw_address: String,
            frequency: u32,
            strength: u8,
        }

        #[interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
        impl MockAccessPoint {
            #[zbus(property)]
            fn ssid(&self) -> Vec<u8> {
                self.ssid.clone()
            }

            #[zbus(property)]
            fn hw_address(&self) -> String {
                self.hw_address.clone()
            }

            #[zbus(property)]
            fn frequency(&self) -> u32 {
                self.frequency
            }

            #[zbus(property)]
            fn strength(&self) -> u8 {
                self.strength
            }
        }

        async fn setup_mock_nm(allow_scan: bool) -> (zbus::Connection, zbus::Connection) {
            let guid = Guid::generate();
            let (server_sock, client_sock) = Channel::pair();

            let eth_path =
                OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Devices/1").unwrap();
            let wifi_path =
                OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Devices/2").unwrap();
            let ap1_path =
                OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/AccessPoint/1").unwrap();
            let ap2_path =
                OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/AccessPoint/2").unwrap();
            let ap3_path =
                OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/AccessPoint/3").unwrap();

            let server_builder = Builder::authenticated_socket(server_sock, guid.clone())
                .unwrap()
                .p2p()
                .serve_at(
                    "/org/freedesktop/NetworkManager",
                    MockNetworkManager {
                        devices: vec![eth_path.clone(), wifi_path.clone()],
                    },
                )
                .unwrap()
                .serve_at(eth_path, MockDevice { device_type: 1 })
                .unwrap()
                .serve_at(wifi_path.clone(), MockDevice { device_type: 2 })
                .unwrap()
                .serve_at(
                    wifi_path,
                    MockWireless {
                        allow_scan,
                        last_scan: AtomicI64::new(1000),
                        active_ap: ap1_path.clone(),
                        aps: vec![ap1_path.clone(), ap2_path.clone(), ap3_path.clone()],
                    },
                )
                .unwrap()
                .serve_at(
                    ap1_path,
                    MockAccessPoint {
                        ssid: b"OfficeWiFi".to_vec(),
                        hw_address: "DE:AD:BE:EF:01:23".to_string(),
                        frequency: 5180,
                        strength: 80,
                    },
                )
                .unwrap()
                .serve_at(
                    ap2_path,
                    MockAccessPoint {
                        ssid: Vec::new(),
                        hw_address: "AA:BB:CC:DD:EE:FF".to_string(),
                        frequency: 2437,
                        strength: 50,
                    },
                )
                .unwrap()
                .serve_at(
                    ap3_path,
                    MockAccessPoint {
                        ssid: b"InvalidFreq".to_vec(),
                        hw_address: "11:22:33:44:55:66".to_string(),
                        frequency: 0,
                        strength: 40,
                    },
                )
                .unwrap();

            let client_builder = Builder::authenticated_socket(client_sock, guid)
                .unwrap()
                .p2p();

            tokio::try_join!(server_builder.build(), client_builder.build()).unwrap()
        }

        #[test]
        fn freq_to_channel_test() {
            // 2.4 GHz
            assert_eq!(freq_to_channel(2412), Some(1));
            assert_eq!(freq_to_channel(2437), Some(6));
            assert_eq!(freq_to_channel(2472), Some(13));
            assert_eq!(freq_to_channel(2484), Some(14));

            // 4.9 GHz
            assert_eq!(freq_to_channel(4915), Some(183));

            // 5 GHz
            assert_eq!(freq_to_channel(5180), Some(36));
            assert_eq!(freq_to_channel(5825), Some(165));

            // 6 GHz
            assert_eq!(freq_to_channel(5935), Some(2));
            assert_eq!(freq_to_channel(5955), Some(1));
            assert_eq!(freq_to_channel(5975), Some(5));

            // Invalid / out-of-band
            assert_eq!(freq_to_channel(0), None);
            assert_eq!(freq_to_channel(2413), None);
            assert_eq!(freq_to_channel(9999), None);
            assert_eq!(freq_to_channel(u32::MAX), None);
        }

        #[test]
        fn strength_to_rssi_test() {
            assert_eq!(strength_to_rssi(0), Some(-100));
            assert_eq!(strength_to_rssi(50), Some(-70));
            assert_eq!(strength_to_rssi(75), Some(-55));
            assert_eq!(strength_to_rssi(100), Some(-40));
            assert_eq!(strength_to_rssi(255), Some(-40));
        }

        #[tokio::test]
        async fn network_manager_scan_sends_telemetry() {
            let (_server_conn, client_conn) = setup_mock_nm(true).await;

            let mut client = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
            let expected_ap1: AstarteObject = WifiScanResult {
                channel: 36,
                connected: true,
                essid: "OfficeWiFi".to_string(),
                mac_address: "de:ad:be:ef:01:23".to_string(),
                rssi: -52,
            }
            .try_into()
            .unwrap();
            let expected_ap2: AstarteObject = WifiScanResult {
                channel: 6,
                connected: false,
                essid: String::new(),
                mac_address: "aa:bb:cc:dd:ee:ff".to_string(),
                rssi: -70,
            }
            .try_into()
            .unwrap();

            client
                .expect_send_object_with_timestamp()
                .once()
                .with(
                    predicate::eq(INTERFACE),
                    predicate::eq("/ap"),
                    predicate::eq(expected_ap1),
                    predicate::always(),
                )
                .returning(|_, _, _, _| Ok(()));

            client
                .expect_send_object_with_timestamp()
                .once()
                .with(
                    predicate::eq(INTERFACE),
                    predicate::eq("/ap"),
                    predicate::eq(expected_ap2),
                    predicate::always(),
                )
                .returning(|_, _, _, _| Ok(()));

            let mut wifi_scan = WifiScan {
                connection: Some(client_conn),
            };
            wifi_scan.send(&mut client).await;
            assert!(wifi_scan.connection.is_some());
        }

        #[tokio::test]
        async fn network_manager_scan_denied_uses_cached_aps() {
            let (_server_conn, client_conn) = setup_mock_nm(false).await;

            let mut client = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
            client
                .expect_send_object_with_timestamp()
                .times(2)
                .with(
                    predicate::eq(INTERFACE),
                    predicate::eq("/ap"),
                    predicate::always(),
                    predicate::always(),
                )
                .returning(|_, _, _, _| Ok(()));

            let mut wifi_scan = WifiScan {
                connection: Some(client_conn),
            };
            wifi_scan.send(&mut client).await;
            assert!(wifi_scan.connection.is_some());
        }

        #[tokio::test]
        async fn network_manager_missing_resets_connection_and_falls_back() {
            let guid = Guid::generate();
            let (server_sock, client_sock) = Channel::pair();
            let server_builder = Builder::authenticated_socket(server_sock, guid.clone())
                .unwrap()
                .p2p();
            let client_builder = Builder::authenticated_socket(client_sock, guid)
                .unwrap()
                .p2p();

            let (_server_conn, client_conn) =
                tokio::try_join!(server_builder.build(), client_builder.build()).unwrap();

            let mut wifi_scan = WifiScan {
                connection: Some(client_conn),
            };

            let err = wifi_scan.scan_network_manager().await.unwrap_err();
            assert!(
                !err.to_string().is_empty(),
                "expected D-Bus error when NetworkManager object is absent"
            );
            assert!(wifi_scan.connection.is_none());

            // Also verify `send` falls back cleanly without panicking.
            let mut client = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
            client
                .expect_send_object_with_timestamp()
                .times(..)
                .with(
                    predicate::eq(INTERFACE),
                    predicate::eq("/ap"),
                    predicate::function(|obj: &AstarteObject| {
                        matches!(obj.get("essid"), Some(AstarteData::String(_)))
                    }),
                    predicate::always(),
                )
                .returning(|_, _, _, _| Ok(()));

            // Re-seed with the missing-NM connection so `send()` exercises the fallback path.
            let guid2 = Guid::generate();
            let (server_sock2, client_sock2) = Channel::pair();
            let (_server_conn2, client_conn2) = tokio::try_join!(
                Builder::authenticated_socket(server_sock2, guid2.clone())
                    .unwrap()
                    .p2p()
                    .build(),
                Builder::authenticated_socket(client_sock2, guid2)
                    .unwrap()
                    .p2p()
                    .build(),
            )
            .unwrap();
            wifi_scan.connection = Some(client_conn2);
            wifi_scan.send(&mut client).await;
        }
    }
}
