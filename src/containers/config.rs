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

//! Configuration for the container service.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::fs::{DEFAULT_MAX_FREE_PERCENTAGE, Percentage};

use super::MAX_INIT_RETRIES;

/// Default interval in seconds between automatic container housekeeping checks (1 hour).
pub const DEFAULT_HOUSEKEEPING_INTERVAL_SECS: NonZeroU64 = NonZeroU64::new(3600).unwrap();

/// Configuration for the container service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainersConfig {
    /// Enables the container service.
    #[serde(default = "ContainersConfig::default_enabled")]
    pub(crate) enabled: bool,
    /// Flag to make the container service required.
    #[serde(default)]
    pub(crate) required: bool,
    /// Maximum number of retries for the initialization of the service.
    #[serde(default = "ContainersConfig::default_max_retries")]
    pub(crate) max_retries: usize,
    /// Configuration for periodic container housekeeping.
    #[serde(default)]
    pub housekeeping: HousekeepingConfig,
}

impl ContainersConfig {
    const fn default_enabled() -> bool {
        true
    }

    const fn default_max_retries() -> usize {
        MAX_INIT_RETRIES
    }
}

impl Default for ContainersConfig {
    fn default() -> Self {
        Self {
            enabled: Self::default_enabled(),
            required: false,
            max_retries: Self::default_max_retries(),
            housekeeping: HousekeepingConfig::default(),
        }
    }
}

/// Configuration for periodic container housekeeping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HousekeepingConfig {
    /// Enables periodic automatic image pruning.
    #[serde(default = "HousekeepingConfig::default_enabled")]
    pub enabled: bool,
    /// Interval in seconds between disk usage checks.
    #[serde(default = "HousekeepingConfig::default_interval_secs")]
    pub interval_secs: NonZeroU64,
    /// Percentage of total disk space to keep free before pruning unused images.
    #[serde(default = "HousekeepingConfig::default_storage_reserved")]
    pub storage_reserved: Percentage,
}

impl HousekeepingConfig {
    const fn default_enabled() -> bool {
        true
    }

    const fn default_interval_secs() -> NonZeroU64 {
        DEFAULT_HOUSEKEEPING_INTERVAL_SECS
    }

    const fn default_storage_reserved() -> Percentage {
        DEFAULT_MAX_FREE_PERCENTAGE
    }
}

impl Default for HousekeepingConfig {
    fn default() -> Self {
        Self {
            enabled: Self::default_enabled(),
            interval_secs: Self::default_interval_secs(),
            storage_reserved: Self::default_storage_reserved(),
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use crate::tests::with_insta;

    use super::*;

    #[test]
    fn config_roundtrip() {
        let exp = ContainersConfig {
            enabled: true,
            required: false,
            max_retries: 10,
            housekeeping: HousekeepingConfig {
                enabled: true,
                interval_secs: NonZeroU64::new(1800).unwrap(),
                storage_reserved: Percentage::new(25).unwrap(),
            },
        };

        let toml_str = toml::to_string_pretty(&exp).unwrap();

        let res: ContainersConfig = toml::from_str(&toml_str).unwrap();

        assert_eq!(res, exp);

        with_insta!({
            insta::assert_snapshot!(toml_str);
        });
    }

    #[test]
    fn default_deserialization() {
        let res: ContainersConfig = toml::from_str("").unwrap();
        assert_eq!(res, ContainersConfig::default());

        let partial: ContainersConfig = toml::from_str(
            r#"
            [housekeeping]
            interval_secs = 60
            storage_reserved = 15
            "#,
        )
        .unwrap();

        assert_eq!(
            partial,
            ContainersConfig {
                housekeeping: HousekeepingConfig {
                    enabled: true,
                    interval_secs: NonZeroU64::new(60).unwrap(),
                    storage_reserved: Percentage::new(15).unwrap(),
                },
                ..Default::default()
            }
        );
    }
}
