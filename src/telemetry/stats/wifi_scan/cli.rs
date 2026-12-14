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

use eyre::{Context, Report, ensure};
use tracing::{debug, error};
use wifiscanner::Wifi;

use super::WifiScanResult;

impl WifiScanResult {
    pub(super) async fn read_wifiscanner() -> impl Iterator<Item = WifiScanResult> {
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

impl TryFrom<Wifi> for WifiScanResult {
    type Error = eyre::Report;

    fn try_from(wifi: Wifi) -> Result<Self, Self::Error> {
        let channel = wifi
            .channel
            .parse()
            .wrap_err_with(|| format!("channel value is not a valid i32: {}", wifi.channel))?;

        let rssi = wifi
            .signal_level
            .parse::<i32>()
            .wrap_err_with(|| format!("rssi value is not a valid i32: {}", wifi.signal_level))
            .or_else(|error| {
                debug!(%error, "couldn't parse signal_level as i32, trying f64");

                wifi.signal_level
                    .parse::<f64>()
                    .wrap_err_with(|| {
                        format!("rssi value is not a valid f64: {}", wifi.signal_level)
                    })
                    .and_then(|value| {
                        ensure!(value.is_finite(), "rssi value is not finite: {value}");
                        // should be negative, so we round up and truncate
                        i32::try_from(value.round() as i64).wrap_err("rssi value too big")
                    })
            })?;

        Ok(WifiScanResult {
            channel,
            connected: false,
            essid: wifi.ssid,
            mac_address: wifi.mac.to_lowercase(),
            rssi,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn parses_float_signal_level_and_lowercases_mac() {
        let wifi = Wifi {
            mac: "AB:CD:EF:01:23:45".to_string(),
            ssid: "TestNet".to_string(),
            channel: "11".to_string(),
            signal_level: "-55.6".to_string(),
            security: "WPA2".to_string(),
        };
        let res = WifiScanResult::try_from(wifi).unwrap();
        assert_eq!(
            res,
            WifiScanResult {
                channel: 11,
                connected: false,
                essid: "TestNet".to_string(),
                mac_address: "ab:cd:ef:01:23:45".to_string(),
                rssi: -56,
            }
        );

        let wifi_round_down = Wifi {
            mac: "00:11:22:33:44:55".to_string(),
            ssid: "TestNet2".to_string(),
            channel: "1".to_string(),
            signal_level: "-92.4".to_string(),
            security: "Open".to_string(),
        };
        assert_eq!(WifiScanResult::try_from(wifi_round_down).unwrap().rssi, -92);
    }

    #[test]
    fn rejects_non_finite_and_invalid_signal_level() {
        for invalid in ["NaN", "inf", "-inf", "invalid"] {
            let wifi = Wifi {
                mac: "00:11:22:33:44:55".to_string(),
                ssid: "TestNet".to_string(),
                channel: "1".to_string(),
                signal_level: invalid.to_string(),
                security: "Open".to_string(),
            };
            assert!(
                WifiScanResult::try_from(wifi).is_err(),
                "expected error for signal_level={invalid}"
            );
        }
    }
}
