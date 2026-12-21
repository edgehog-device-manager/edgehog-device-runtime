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
use std::path::PathBuf;

use edgehog_config::Percentage;
use edgehog_config::container::{
    ContainersConfig, DefaultPolicies, HousekeepingConfig, PolicyType,
};
use edgehog_containers::service::image_policy::DefaultContainerPolicy;

use crate::fs::DEFAULT_MAX_FREE_PERCENTAGE;

use super::MAX_INIT_RETRIES;

/// Default interval in seconds between automatic container housekeeping checks (1 hour).
pub const DEFAULT_HOUSEKEEPING_INTERVAL_SECS: NonZeroU64 = NonZeroU64::new(3600).unwrap();

/// Configuration for the container service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainersArgs {
    /// Enables the container service.
    pub(crate) enabled: bool,
    /// Flag to make the container service required.
    pub(crate) required: bool,
    /// Maximum number of retries for the initialization of the service.
    pub(crate) max_retries: usize,
    /// Optional path to a PEM certificate bundle whose X.509 certificates (trusted CAs and
    /// `codeSigning` leaf certificates) are loaded into the truststore and reported to Edgehog for
    /// `SignedBy` image policies.
    pub truststore: Option<PathBuf>,
    /// Configuration for periodic container housekeeping.
    pub housekeeping: HousekeepingArgs,
    /// Pulling policy config for containers.
    pub(crate) policies: DefaultPoliciesArgs,
}

impl Default for ContainersArgs {
    fn default() -> Self {
        Self {
            enabled: true,
            required: false,
            max_retries: MAX_INIT_RETRIES,
            truststore: None,
            housekeeping: HousekeepingArgs::default(),
            policies: DefaultPoliciesArgs::default(),
        }
    }
}

impl From<Option<ContainersConfig>> for ContainersArgs {
    fn from(value: Option<ContainersConfig>) -> Self {
        let Some(ContainersConfig {
            enabled,
            required,
            max_retries,
            truststore,
            housekeeping,
            policies,
        }) = value
        else {
            return Self::default();
        };

        Self {
            enabled: enabled.unwrap_or(true),
            required: required.unwrap_or(false),
            max_retries: max_retries.unwrap_or(MAX_INIT_RETRIES),
            truststore,
            housekeeping: HousekeepingArgs::from(housekeeping),
            policies: DefaultPoliciesArgs::from(policies),
        }
    }
}

/// Pulling policies for container registries, allowing a default fallback policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DefaultPoliciesArgs {
    /// Pulling policy applied when no repository-specific rule matches
    pub default: DefaultContainerPolicy,
}

impl From<Option<DefaultPolicies>> for DefaultPoliciesArgs {
    fn from(value: Option<DefaultPolicies>) -> Self {
        let Some(DefaultPolicies { default }) = value else {
            return Self::default();
        };

        let default = match default.unwrap_or_default() {
            PolicyType::InsecureAcceptAnything => DefaultContainerPolicy::InsecureAcceptAnything,
            PolicyType::Reject => DefaultContainerPolicy::Reject,
        };

        Self { default }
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
    use edgehog_containers::service::image_policy::ImagePolicyService;
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn default_values() {
        let exp = ContainersArgs {
            enabled: true,
            required: false,
            max_retries: MAX_INIT_RETRIES,
            truststore: None,
            housekeeping: HousekeepingArgs {
                enabled: true,
                interval_secs: DEFAULT_HOUSEKEEPING_INTERVAL_SECS,
                storage_reserved: DEFAULT_MAX_FREE_PERCENTAGE,
            },
            policies: DefaultPoliciesArgs::default(),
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
            truststore: None,
            housekeeping: Some(HousekeepingConfig {
                enabled: None,
                interval_secs: NonZeroU64::new(60),
                storage_reserved: Percentage::new(15),
            }),
            policies: None,
        };

        assert_eq!(
            ContainersArgs::from(Some(partial)),
            ContainersArgs {
                enabled: true,
                required: true,
                max_retries: MAX_INIT_RETRIES,
                truststore: None,
                housekeeping: HousekeepingArgs {
                    enabled: true,
                    interval_secs: NonZeroU64::new(60).unwrap(),
                    storage_reserved: Percentage::new(15).unwrap(),
                },
                policies: DefaultPoliciesArgs::default(),
            }
        );

        let full = ContainersConfig {
            enabled: Some(false),
            required: Some(true),
            max_retries: Some(3),
            truststore: Some(PathBuf::from("/etc/edgehog/containers-ca.pem")),
            housekeeping: Some(HousekeepingConfig {
                enabled: Some(false),
                interval_secs: NonZeroU64::new(1800),
                storage_reserved: Percentage::new(25),
            }),
            policies: Some(DefaultPolicies {
                default: Some(PolicyType::Reject),
            }),
        };

        assert_eq!(
            ContainersArgs::from(Some(full)),
            ContainersArgs {
                enabled: false,
                required: true,
                max_retries: 3,
                truststore: Some(PathBuf::from("/etc/edgehog/containers-ca.pem")),
                housekeeping: HousekeepingArgs {
                    enabled: false,
                    interval_secs: NonZeroU64::new(1800).unwrap(),
                    storage_reserved: Percentage::new(25).unwrap(),
                },
                policies: DefaultPoliciesArgs {
                    default: DefaultContainerPolicy::Reject,
                },
            }
        );
    }

    #[test]
    fn should_deserialize_empty_containers_config() {
        let cfg: ContainersConfig = toml::from_str("").unwrap();
        let args = ContainersArgs::from(Some(cfg));

        assert!(args.enabled);
        assert!(!args.required);
        assert_eq!(args.max_retries, MAX_INIT_RETRIES);
        assert_eq!(args.truststore, None);
        assert_eq!(args.policies, DefaultPoliciesArgs::default());
        assert_eq!(
            args.policies.default,
            DefaultContainerPolicy::InsecureAcceptAnything
        );
        assert_eq!(ContainersArgs::from(None), ContainersArgs::default());
    }

    #[test]
    fn should_deserialize_containers_policy_and_truststore_config() {
        let raw = r#"
enabled = true
truststore = "/etc/edgehog/containers-ca.pem"

[policies]
default = "Reject"
"#;

        let cfg: ContainersConfig = toml::from_str(raw).unwrap();
        let args = ContainersArgs::from(Some(cfg));

        assert_eq!(
            args.truststore,
            Some(PathBuf::from("/etc/edgehog/containers-ca.pem"))
        );
        assert_eq!(
            args.policies,
            DefaultPoliciesArgs {
                default: DefaultContainerPolicy::Reject,
            }
        );

        let _service = ImagePolicyService::with_truststore(args.policies.default, None);
    }
}
