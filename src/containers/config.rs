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

use edgehog_config::Percentage;
use edgehog_config::container::{ContainersConfig, HousekeepingConfig};

use crate::fs::DEFAULT_MAX_FREE_PERCENTAGE;

use super::MAX_INIT_RETRIES;

/// Default interval in seconds between automatic container housekeeping checks (1 hour).
pub const DEFAULT_HOUSEKEEPING_INTERVAL_SECS: NonZeroU64 = NonZeroU64::new(3600).unwrap();

/// Configuration for the container service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainersArgs {
    /// Enables the container service.
    pub(crate) enabled: bool,
    /// Flag to make the container service required.
    pub(crate) required: bool,
    /// Maximum number of retries for the initialization of the service.
    pub(crate) max_retries: usize,
    /// Configuration for periodic container housekeeping.
    pub housekeeping: HousekeepingArgs,
}

impl Default for ContainersArgs {
    fn default() -> Self {
        Self {
            enabled: true,
            required: false,
            max_retries: MAX_INIT_RETRIES,
            housekeeping: HousekeepingArgs::default(),
        }
    }
}

impl From<Option<ContainersConfig>> for ContainersArgs {
    fn from(value: Option<ContainersConfig>) -> Self {
        let Some(ContainersConfig {
            enabled,
            required,
            max_retries,
            housekeeping,
        }) = value
        else {
            return Self::default();
        };

        Self {
            enabled: enabled.unwrap_or(true),
            required: required.unwrap_or(false),
            max_retries: max_retries.unwrap_or(MAX_INIT_RETRIES),
            housekeeping: HousekeepingArgs::from(housekeeping),
        }
    }
}

/// Configuration for periodic container housekeeping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HousekeepingArgs {
    /// Enables periodic automatic image pruning.
    pub enabled: bool,
    /// Interval in seconds between disk usage checks.
    pub interval_secs: NonZeroU64,
    /// Percentage of total disk space to keep free before pruning unused images.
    pub storage_reserved: Percentage,
}

impl Default for HousekeepingArgs {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: DEFAULT_HOUSEKEEPING_INTERVAL_SECS,
            storage_reserved: DEFAULT_MAX_FREE_PERCENTAGE,
        }
    }
}

impl From<Option<HousekeepingConfig>> for HousekeepingArgs {
    fn from(value: Option<HousekeepingConfig>) -> Self {
        let Some(HousekeepingConfig {
            enabled,
            interval_secs,
            storage_reserved,
        }) = value
        else {
            return Self::default();
        };

        Self {
            enabled: enabled.unwrap_or(true),
            interval_secs: interval_secs.unwrap_or(DEFAULT_HOUSEKEEPING_INTERVAL_SECS),
            storage_reserved: storage_reserved.unwrap_or(DEFAULT_MAX_FREE_PERCENTAGE),
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn default_values() {
        let exp = ContainersArgs {
            enabled: true,
            required: false,
            max_retries: MAX_INIT_RETRIES,
            housekeeping: HousekeepingArgs {
                enabled: true,
                interval_secs: DEFAULT_HOUSEKEEPING_INTERVAL_SECS,
                storage_reserved: DEFAULT_MAX_FREE_PERCENTAGE,
            },
        };

        assert_eq!(ContainersArgs::default(), exp);
        assert_eq!(ContainersArgs::from(None), exp);
    }

    #[test]
    fn from_partial_and_full_config() {
        let partial = ContainersConfig {
            enabled: None,
            required: Some(true),
            max_retries: None,
            housekeeping: Some(HousekeepingConfig {
                enabled: None,
                interval_secs: NonZeroU64::new(60),
                storage_reserved: Percentage::new(15),
            }),
        };

        assert_eq!(
            ContainersArgs::from(Some(partial)),
            ContainersArgs {
                enabled: true,
                required: true,
                max_retries: MAX_INIT_RETRIES,
                housekeeping: HousekeepingArgs {
                    enabled: true,
                    interval_secs: NonZeroU64::new(60).unwrap(),
                    storage_reserved: Percentage::new(15).unwrap(),
                },
            }
        );

        let full = ContainersConfig {
            enabled: Some(false),
            required: Some(true),
            max_retries: Some(3),
            housekeeping: Some(HousekeepingConfig {
                enabled: Some(false),
                interval_secs: NonZeroU64::new(1800),
                storage_reserved: Percentage::new(25),
            }),
        };

        assert_eq!(
            ContainersArgs::from(Some(full)),
            ContainersArgs {
                enabled: false,
                required: true,
                max_retries: 3,
                housekeeping: HousekeepingArgs {
                    enabled: false,
                    interval_secs: NonZeroU64::new(1800).unwrap(),
                    storage_reserved: Percentage::new(25).unwrap(),
                },
            }
        );
    }
}
