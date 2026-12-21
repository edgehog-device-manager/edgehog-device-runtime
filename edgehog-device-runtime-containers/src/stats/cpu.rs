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

//! Container cpu statistics

use astarte_device_sdk::IntoAstarteObject;
use astarte_device_sdk::types::Double;
use bollard::models::{ContainerCpuStats, ContainerCpuUsage};
use tracing::{debug, error, instrument, warn};

use super::{IntoAstarteExt, Metric};

#[derive(Debug, Clone, PartialEq, IntoAstarteObject)]
#[astarte_object(rename_all = "camelCase")]
pub(crate) struct ContainerCpu {
    #[astarte_object(required = false)]
    usage_percentage: Option<Double>,
    cpu_usage_total_usage: i64,
    cpu_usage_percpu_usage: Vec<i64>,
    cpu_usage_usage_in_kernelmode: i64,
    cpu_usage_usage_in_usermode: i64,
    system_cpu_usage: i64,
    online_cpus: i32,
    throttling_data_periods: i64,
    throttling_data_throttled_periods: i64,
    throttling_data_throttled_time: i64,
    pre_cpu_usage_total_usage: i64,
    pre_cpu_usage_percpu_usage: Vec<i64>,
    pre_cpu_usage_usage_in_kernelmode: i64,
    pre_cpu_usage_usage_in_usermode: i64,
    pre_system_cpu_usage: i64,
    pre_online_cpus: i32,
    pre_throttling_data_periods: i64,
    pre_throttling_data_throttled_periods: i64,
    pre_throttling_data_throttled_time: i64,
}

impl ContainerCpu {
    pub(crate) fn from_stats(cpu: ContainerCpuStats, pre: ContainerCpuStats) -> Self {
        let usage_percentage = Self::calculate_usage_percentage(&cpu, &pre);

        let usage = cpu.cpu_usage.unwrap_or_default();
        let throttling = cpu.throttling_data.unwrap_or_default();

        let pre_usage = pre.cpu_usage.unwrap_or_default();
        let pre_throttling = pre.throttling_data.unwrap_or_default();

        Self {
            usage_percentage,
            cpu_usage_total_usage: usage.total_usage.into_astarte(),
            cpu_usage_percpu_usage: usage.percpu_usage.into_astarte(),
            cpu_usage_usage_in_kernelmode: usage.usage_in_kernelmode.into_astarte(),
            cpu_usage_usage_in_usermode: usage.usage_in_usermode.into_astarte(),
            system_cpu_usage: cpu.system_cpu_usage.into_astarte(),
            online_cpus: cpu.online_cpus.into_astarte(),
            throttling_data_periods: throttling.periods.into_astarte(),
            throttling_data_throttled_periods: throttling.throttled_periods.into_astarte(),
            throttling_data_throttled_time: throttling.throttled_time.into_astarte(),
            pre_cpu_usage_total_usage: pre_usage.total_usage.into_astarte(),
            pre_cpu_usage_percpu_usage: pre_usage.percpu_usage.into_astarte(),
            pre_cpu_usage_usage_in_kernelmode: pre_usage.usage_in_kernelmode.into_astarte(),
            pre_cpu_usage_usage_in_usermode: pre_usage.usage_in_usermode.into_astarte(),
            pre_system_cpu_usage: pre.system_cpu_usage.into_astarte(),
            pre_online_cpus: pre.online_cpus.into_astarte(),
            pre_throttling_data_periods: pre_throttling.periods.into_astarte(),
            pre_throttling_data_throttled_periods: pre_throttling.throttled_periods.into_astarte(),
            pre_throttling_data_throttled_time: pre_throttling.throttled_time.into_astarte(),
        }
    }

    #[instrument(skip_all)]
    fn calculate_usage_percentage(
        cpu: &ContainerCpuStats,
        pre: &ContainerCpuStats,
    ) -> Option<Double> {
        let total_usage = cpu
            .cpu_usage
            .as_ref()
            .and_then(|u| u.total_usage)
            .unwrap_or_default();
        let pre_total_usage = pre
            .cpu_usage
            .as_ref()
            .and_then(|u| u.total_usage)
            .unwrap_or_default();

        let system_cpu_usage = cpu.system_cpu_usage.unwrap_or_default();
        let pre_system_cpu_usage = pre.system_cpu_usage.unwrap_or_default();

        let cpu_delta = total_usage.saturating_sub(pre_total_usage);
        let system_cpu_delta = system_cpu_usage.saturating_sub(pre_system_cpu_usage);

        if system_cpu_delta == 0 || cpu_delta == 0 {
            debug!(
                system_cpu_delta,
                cpu_delta, "one of cpu delta values is zero"
            );
            return Double::try_from(0.0).ok();
        }

        let number_cpus = cpu
            .online_cpus
            .filter(|&n| n > 0)
            .or_else(|| Self::fallback_number_cpus(cpu.cpu_usage.as_ref()))
            .map(f64::from)?;

        let percentage = (cpu_delta as f64 / system_cpu_delta as f64) * number_cpus * 100.0;

        Double::try_from(percentage)
            .inspect_err(|error| {
                error!(
                    %error,
                    percentage, "couldn't convert cpu usage percentage to double"
                )
            })
            .ok()
    }

    fn fallback_number_cpus(usage: Option<&ContainerCpuUsage>) -> Option<u32> {
        usage
            .and_then(|u| u.percpu_usage.as_ref())
            .map(Vec::len)
            .filter(|&n| n > 0)
            .and_then(|n| {
                u32::try_from(n)
                    .inspect_err(|_| warn!(n, "number of cores out of range"))
                    .ok()
            })
    }
}

impl Metric for ContainerCpu {
    const INTERFACE: &'static str = "io.edgehog.devicemanager.apps.stats.ContainerCpu";
    const METRIC_NAME: &'static str = "container cpu";
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::AstarteData;
    use astarte_device_sdk::Timestamp;
    use astarte_device_sdk::aggregate::AstarteObject;
    use astarte_device_sdk_mock::MockDeviceClient;
    use bollard::models::{ContainerCpuUsage, ContainerThrottlingData};
    use mockall::{Sequence, predicate};
    use pretty_assertions::assert_eq;
    use uuid::Uuid;

    use super::*;

    // Helper function to create mock bollard::models::CpuStats to reduce boilerplate
    #[allow(clippy::too_many_arguments)]
    fn create_mock_cpu_stats(
        total: u64,
        percpu: Vec<u64>,
        kernel: u64,
        user: u64,
        system: u64,
        online: u32,
        periods: u64,
        throttled_periods: u64,
        throttled_time: u64,
    ) -> ContainerCpuStats {
        ContainerCpuStats {
            cpu_usage: Some(ContainerCpuUsage {
                total_usage: Some(total),
                percpu_usage: Some(percpu),
                usage_in_kernelmode: Some(kernel),
                usage_in_usermode: Some(user),
            }),
            system_cpu_usage: Some(system),
            online_cpus: Some(online),
            throttling_data: Some(ContainerThrottlingData {
                periods: Some(periods),
                throttled_periods: Some(throttled_periods),
                throttled_time: Some(throttled_time),
            }),
        }
    }

    #[test]
    fn from_container_stats_should_correctly_convert() {
        let cpu_stats = create_mock_cpu_stats(1000, vec![200, 800], 400, 600, 5000, 4, 10, 1, 100);
        let precpu_stats = create_mock_cpu_stats(500, vec![100, 400], 200, 300, 2500, 2, 5, 0, 0);

        let result = ContainerCpu::from_stats(cpu_stats, precpu_stats);

        let expected = ContainerCpu {
            usage_percentage: Some(Double::try_from(80.0).unwrap()),
            cpu_usage_total_usage: 1000,
            cpu_usage_percpu_usage: vec![200, 800],
            cpu_usage_usage_in_kernelmode: 400,
            cpu_usage_usage_in_usermode: 600,
            system_cpu_usage: 5000,
            online_cpus: 4,
            throttling_data_periods: 10,
            throttling_data_throttled_periods: 1,
            throttling_data_throttled_time: 100,
            pre_cpu_usage_total_usage: 500,
            pre_cpu_usage_percpu_usage: vec![100, 400],
            pre_cpu_usage_usage_in_kernelmode: 200,
            pre_cpu_usage_usage_in_usermode: 300,
            pre_system_cpu_usage: 2500,
            pre_online_cpus: 2,
            pre_throttling_data_periods: 5,
            pre_throttling_data_throttled_periods: 0,
            pre_throttling_data_throttled_time: 0,
        };

        assert_eq!(result, expected);
    }

    #[tokio::test]
    async fn should_send_stats() {
        let mut client = MockDeviceClient::new();
        let mut seq = Sequence::new();

        let id = Uuid::new_v4();
        let timestamp = Timestamp::now();

        let stats = ContainerCpu {
            usage_percentage: Some(Double::try_from(40.0).unwrap()),
            cpu_usage_total_usage: 1000,
            cpu_usage_percpu_usage: vec![200, 800],
            cpu_usage_usage_in_kernelmode: 400,
            cpu_usage_usage_in_usermode: 600,
            system_cpu_usage: 5000,
            online_cpus: 4,
            throttling_data_periods: 10,
            throttling_data_throttled_periods: 1,
            throttling_data_throttled_time: 100,
            pre_cpu_usage_total_usage: 500,
            pre_cpu_usage_percpu_usage: vec![100, 400],
            pre_cpu_usage_usage_in_kernelmode: 200,
            pre_cpu_usage_usage_in_usermode: 300,
            pre_system_cpu_usage: 2500,
            pre_online_cpus: 2,
            pre_throttling_data_periods: 5,
            pre_throttling_data_throttled_periods: 0,
            pre_throttling_data_throttled_time: 0,
        };

        let expected_object = AstarteObject::from_iter(
            [
                ("usagePercentage", AstarteData::try_from(40.0).unwrap()),
                ("cpuUsageTotalUsage", AstarteData::LongInteger(1000)),
                (
                    "cpuUsagePercpuUsage",
                    AstarteData::LongIntegerArray(vec![200, 800]),
                ),
                ("cpuUsageUsageInKernelmode", AstarteData::LongInteger(400)),
                ("cpuUsageUsageInUsermode", AstarteData::LongInteger(600)),
                ("systemCpuUsage", AstarteData::LongInteger(5000)),
                ("onlineCpus", AstarteData::Integer(4)),
                ("throttlingDataPeriods", AstarteData::LongInteger(10)),
                (
                    "throttlingDataThrottledPeriods",
                    AstarteData::LongInteger(1),
                ),
                ("throttlingDataThrottledTime", AstarteData::LongInteger(100)),
                ("preCpuUsageTotalUsage", AstarteData::LongInteger(500)),
                (
                    "preCpuUsagePercpuUsage",
                    AstarteData::LongIntegerArray(vec![100, 400]),
                ),
                (
                    "preCpuUsageUsageInKernelmode",
                    AstarteData::LongInteger(200),
                ),
                ("preCpuUsageUsageInUsermode", AstarteData::LongInteger(300)),
                ("preSystemCpuUsage", AstarteData::LongInteger(2500)),
                ("preOnlineCpus", AstarteData::Integer(2)),
                ("preThrottlingDataPeriods", AstarteData::LongInteger(5)),
                (
                    "preThrottlingDataThrottledPeriods",
                    AstarteData::LongInteger(0),
                ),
                (
                    "preThrottlingDataThrottledTime",
                    AstarteData::LongInteger(0),
                ),
            ]
            .map(|(k, v)| (k.to_string(), v)),
        );

        client
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.stats.ContainerCpu"),
                predicate::eq(format!("/{id}")),
                predicate::eq(expected_object),
                predicate::eq(timestamp),
            )
            .returning(|_, _, _, _| Ok(()));

        stats.send(&id, &mut client, &timestamp).await;
    }

    #[test]
    fn from_container_stats_should_fallback_to_online_cpus_when_percpu_is_none() {
        let cpu_stats = ContainerCpuStats {
            cpu_usage: Some(ContainerCpuUsage {
                total_usage: Some(1000),
                percpu_usage: None,
                usage_in_kernelmode: Some(400),
                usage_in_usermode: Some(600),
            }),
            system_cpu_usage: Some(5000),
            online_cpus: Some(4),
            throttling_data: None,
        };
        let precpu_stats = create_mock_cpu_stats(500, vec![], 200, 300, 2500, 4, 0, 0, 0);

        let result = ContainerCpu::from_stats(cpu_stats, precpu_stats);

        assert_eq!(result.usage_percentage.unwrap(), 80.0);
    }

    #[test]
    fn from_container_stats_should_fallback_to_online_cpus_when_percpu_is_empty() {
        let cpu_stats = create_mock_cpu_stats(1000, vec![], 400, 600, 5000, 4, 0, 0, 0);
        let precpu_stats = create_mock_cpu_stats(500, vec![], 200, 300, 2500, 4, 0, 0, 0);

        let result = ContainerCpu::from_stats(cpu_stats, precpu_stats);

        assert_eq!(result.usage_percentage.unwrap(), 80.0);
    }

    #[test]
    fn from_container_stats_should_allow_usage_percentage_over_100() {
        let cpu_stats = create_mock_cpu_stats(3500, vec![], 0, 0, 7500, 4, 0, 0, 0);
        let precpu_stats = create_mock_cpu_stats(500, vec![], 0, 0, 2500, 4, 0, 0, 0);

        let result = ContainerCpu::from_stats(cpu_stats, precpu_stats);

        assert_eq!(result.usage_percentage.unwrap(), 240.0);
    }

    #[test]
    fn from_container_stats_should_return_zero_when_system_cpu_delta_is_zero() {
        let cpu_stats = create_mock_cpu_stats(1000, vec![200, 800], 0, 0, 5000, 4, 0, 0, 0);
        let precpu_stats = create_mock_cpu_stats(500, vec![100, 400], 0, 0, 5000, 4, 0, 0, 0);

        let result = ContainerCpu::from_stats(cpu_stats, precpu_stats);

        assert_eq!(result.usage_percentage.unwrap(), 0.0);
    }

    #[test]
    fn from_container_stats_should_return_zero_on_counter_underflow() {
        let cpu_stats = create_mock_cpu_stats(400, vec![200, 200], 0, 0, 5000, 4, 0, 0, 0);
        let precpu_stats = create_mock_cpu_stats(500, vec![100, 400], 0, 0, 2500, 4, 0, 0, 0);
        assert_eq!(
            ContainerCpu::from_stats(cpu_stats, precpu_stats)
                .usage_percentage
                .unwrap(),
            0.0
        );

        let cpu_stats = create_mock_cpu_stats(1000, vec![200, 800], 0, 0, 2000, 4, 0, 0, 0);
        let precpu_stats = create_mock_cpu_stats(500, vec![100, 400], 0, 0, 2500, 4, 0, 0, 0);
        assert_eq!(
            ContainerCpu::from_stats(cpu_stats, precpu_stats)
                .usage_percentage
                .unwrap(),
            0.0
        );
    }

    #[test]
    fn from_container_stats_should_return_none_when_cpus_missing() {
        let cpu_stats = ContainerCpuStats {
            cpu_usage: Some(ContainerCpuUsage {
                total_usage: Some(1000),
                percpu_usage: None,
                ..Default::default()
            }),
            system_cpu_usage: Some(5000),
            online_cpus: None,
            throttling_data: None,
        };
        let precpu_stats = create_mock_cpu_stats(500, vec![], 0, 0, 2500, 0, 0, 0, 0);

        let result = ContainerCpu::from_stats(cpu_stats, precpu_stats.clone());

        assert_eq!(result.usage_percentage, None);

        let cpu_stats_zero = create_mock_cpu_stats(1000, vec![], 0, 0, 5000, 0, 0, 0, 0);
        let result_zero = ContainerCpu::from_stats(cpu_stats_zero, precpu_stats);

        assert_eq!(result_zero.usage_percentage, None);
    }

    #[test]
    fn from_container_stats_should_fallback_to_percpu_when_online_cpus_missing_or_zero() {
        let cpu_stats_none = ContainerCpuStats {
            cpu_usage: Some(ContainerCpuUsage {
                total_usage: Some(1000),
                percpu_usage: Some(vec![200, 800]),
                usage_in_kernelmode: Some(400),
                usage_in_usermode: Some(600),
            }),
            system_cpu_usage: Some(5000),
            online_cpus: None,
            throttling_data: None,
        };
        let precpu_stats = create_mock_cpu_stats(500, vec![100, 400], 200, 300, 2500, 2, 0, 0, 0);

        let result_none = ContainerCpu::from_stats(cpu_stats_none, precpu_stats.clone());
        assert_eq!(result_none.usage_percentage.unwrap(), 40.0);

        let cpu_stats_zero =
            create_mock_cpu_stats(1000, vec![200, 800], 400, 600, 5000, 0, 0, 0, 0);
        let result_zero = ContainerCpu::from_stats(cpu_stats_zero, precpu_stats);
        assert_eq!(result_zero.usage_percentage.unwrap(), 40.0);
    }

    #[test]
    fn from_container_stats_should_handle_large_deltas() {
        let cpu_stats =
            create_mock_cpu_stats(10_000_000_000, vec![], 0, 0, 50_000_000_000, 4, 0, 0, 0);
        let precpu_stats =
            create_mock_cpu_stats(5_000_000_000, vec![], 0, 0, 25_000_000_000, 4, 0, 0, 0);

        let result = ContainerCpu::from_stats(cpu_stats, precpu_stats);

        assert_eq!(result.usage_percentage.unwrap(), 80.0);
    }

    #[tokio::test]
    async fn should_send_stats_without_usage_percentage() {
        let mut client = MockDeviceClient::new();
        let mut seq = Sequence::new();

        let id = Uuid::new_v4();
        let timestamp = Timestamp::now();

        let stats = ContainerCpu {
            usage_percentage: None,
            cpu_usage_total_usage: 1000,
            cpu_usage_percpu_usage: vec![200, 800],
            cpu_usage_usage_in_kernelmode: 400,
            cpu_usage_usage_in_usermode: 600,
            system_cpu_usage: 5000,
            online_cpus: 4,
            throttling_data_periods: 10,
            throttling_data_throttled_periods: 1,
            throttling_data_throttled_time: 100,
            pre_cpu_usage_total_usage: 500,
            pre_cpu_usage_percpu_usage: vec![100, 400],
            pre_cpu_usage_usage_in_kernelmode: 200,
            pre_cpu_usage_usage_in_usermode: 300,
            pre_system_cpu_usage: 2500,
            pre_online_cpus: 2,
            pre_throttling_data_periods: 5,
            pre_throttling_data_throttled_periods: 0,
            pre_throttling_data_throttled_time: 0,
        };

        let expected_object = AstarteObject::from_iter(
            [
                ("cpuUsageTotalUsage", AstarteData::LongInteger(1000)),
                (
                    "cpuUsagePercpuUsage",
                    AstarteData::LongIntegerArray(vec![200, 800]),
                ),
                ("cpuUsageUsageInKernelmode", AstarteData::LongInteger(400)),
                ("cpuUsageUsageInUsermode", AstarteData::LongInteger(600)),
                ("systemCpuUsage", AstarteData::LongInteger(5000)),
                ("onlineCpus", AstarteData::Integer(4)),
                ("throttlingDataPeriods", AstarteData::LongInteger(10)),
                (
                    "throttlingDataThrottledPeriods",
                    AstarteData::LongInteger(1),
                ),
                ("throttlingDataThrottledTime", AstarteData::LongInteger(100)),
                ("preCpuUsageTotalUsage", AstarteData::LongInteger(500)),
                (
                    "preCpuUsagePercpuUsage",
                    AstarteData::LongIntegerArray(vec![100, 400]),
                ),
                (
                    "preCpuUsageUsageInKernelmode",
                    AstarteData::LongInteger(200),
                ),
                ("preCpuUsageUsageInUsermode", AstarteData::LongInteger(300)),
                ("preSystemCpuUsage", AstarteData::LongInteger(2500)),
                ("preOnlineCpus", AstarteData::Integer(2)),
                ("preThrottlingDataPeriods", AstarteData::LongInteger(5)),
                (
                    "preThrottlingDataThrottledPeriods",
                    AstarteData::LongInteger(0),
                ),
                (
                    "preThrottlingDataThrottledTime",
                    AstarteData::LongInteger(0),
                ),
            ]
            .map(|(k, v)| (k.to_string(), v)),
        );

        client
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.stats.ContainerCpu"),
                predicate::eq(format!("/{id}")),
                predicate::eq(expected_object),
                predicate::eq(timestamp),
            )
            .returning(|_, _, _, _| Ok(()));

        stats.send(&id, &mut client, &timestamp).await;
    }
}
