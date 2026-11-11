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

//! Configure the Edgehog Container service.

use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use std::path::PathBuf;

use crate::{Mergiable, Percentage};

/// Configuration for the container service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainersConfig {
    /// Flag to enable the container service
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Flag to make the container service is required
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// Maximum number of retries for the initialization of the service
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<usize>,
    /// Optional path to a PEM certificate bundle whose X.509 certificates (trusted CAs and
    /// `codeSigning` leaf certificates) are loaded into the truststore and reported to Edgehog
    /// for `SignedBy` image policies
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truststore: Option<PathBuf>,
    /// Configuration for periodic container housekeeping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housekeeping: Option<HousekeepingConfig>,
    /// Pulling policy for various containers
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policies: Option<DefaultPolicies>,
}

impl Mergiable for ContainersConfig {
    fn merge(&mut self, value: Self) {
        let Self {
            enabled,
            required,
            max_retries,
            truststore,
            housekeeping,
            policies,
        } = value;

        self.enabled = enabled.or(self.enabled);
        self.required = required.or(self.required);
        self.max_retries = max_retries.or(self.max_retries);
        self.truststore = truststore.or(self.truststore.take());
        self.housekeeping.merge(housekeeping);
        self.policies.merge(policies);
    }
}

/// Configuration for periodic container housekeeping.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HousekeepingConfig {
    /// Enables periodic automatic image pruning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Interval in seconds between disk usage checks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<NonZeroU64>,
    /// Percentage of total disk space to keep free before pruning unused images.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_reserved: Option<Percentage>,
}

impl Mergiable for HousekeepingConfig {
    fn merge(&mut self, value: Self) {
        let Self {
            enabled,
            interval_secs,
            storage_reserved,
        } = value;

        self.enabled = enabled.or(self.enabled);
        self.interval_secs = interval_secs.or(self.interval_secs);
        self.storage_reserved = storage_reserved.or(self.storage_reserved);
    }
}

/// Pulling policies for container registries, allowing a default fallback policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultPolicies {
    /// Pulling policy applied when no repository-specific rule matches
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<PolicyType>,
}

impl Mergiable for DefaultPolicies {
    fn merge(&mut self, value: Self) {
        let Self { default } = value;

        self.default = default.or(self.default);
    }
}

/// Policy action applied when pulling container images.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyType {
    /// Accept and pull images without signature verification.
    #[default]
    InsecureAcceptAnything,
    /// Reject pulling images.
    Reject,
}

#[cfg(test)]
pub(crate) mod tests {
    use astarte_test_utils::with_insta;
    use pretty_assertions::assert_eq;

    use super::*;

    pub(crate) fn mock_housekeeping_config() -> Option<HousekeepingConfig> {
        Some(HousekeepingConfig {
            enabled: Some(true),
            interval_secs: NonZeroU64::new(1800),
            storage_reserved: Percentage::new(25),
        })
    }
    pub(crate) fn mock_default_policies() -> Option<DefaultPolicies> {
        Some(DefaultPolicies {
            default: Some(PolicyType::Reject),
        })
    }

    pub(crate) fn mock_containers_config() -> Option<ContainersConfig> {
        Some(ContainersConfig {
            enabled: Some(true),
            required: Some(true),
            max_retries: Some(3),
            truststore: Some(PathBuf::from("/etc/edgehog/containers-ca.pem")),
            housekeeping: mock_housekeeping_config(),
            policies: mock_default_policies(),
        })
    }

    #[test]
    fn containers_config_roundtrip() {
        let exp = mock_containers_config().unwrap();

        let toml_str = toml::to_string_pretty(&exp).unwrap();
        let res: ContainersConfig = toml::from_str(&toml_str).unwrap();

        assert_eq!(res, exp);

        with_insta!({
            insta::assert_snapshot!(toml_str);
        });
    }

    #[test]
    fn containers_config_empty_roundtrip() {
        let exp = ContainersConfig::default();

        let toml_str = toml::to_string_pretty(&exp).unwrap();
        let res: ContainersConfig = toml::from_str(&toml_str).unwrap();

        assert_eq!(res, exp);

        with_insta!({
            insta::assert_snapshot!(toml_str);
        });
    }

    #[test]
    fn containers_config_disabled_roundtrip() {
        let exp = ContainersConfig {
            enabled: Some(false),
            required: None,
            max_retries: None,
            truststore: None,
            housekeeping: None,
            policies: None,
        };

        let toml_str = toml::to_string_pretty(&exp).unwrap();
        let res: ContainersConfig = toml::from_str(&toml_str).unwrap();

        assert_eq!(res, exp);

        with_insta!({
            insta::assert_snapshot!(toml_str);
        });
    }

    #[test]
    fn containers_config_merge() {
        let mut base = ContainersConfig {
            enabled: Some(true),
            required: None,
            max_retries: Some(3),
            truststore: Some(PathBuf::from("/etc/edgehog/base-ca.pem")),
            housekeeping: Some(HousekeepingConfig {
                enabled: Some(true),
                interval_secs: NonZeroU64::new(3600),
                storage_reserved: None,
            }),
            policies: Some(DefaultPolicies {
                default: Some(PolicyType::InsecureAcceptAnything),
            }),
        };

        let preserve_truststore = ContainersConfig {
            enabled: None,
            required: Some(false),
            max_retries: Some(5),
            truststore: None,
            housekeeping: Some(HousekeepingConfig {
                enabled: None,
                interval_secs: NonZeroU64::new(900),
                storage_reserved: Percentage::new(15),
            }),
            policies: Some(DefaultPolicies {
                default: Some(PolicyType::Reject),
            }),
        };

        let exp = ContainersConfig {
            enabled: Some(true),
            required: Some(false),
            max_retries: Some(5),
            truststore: Some(PathBuf::from("/etc/edgehog/base-ca.pem")),
            housekeeping: Some(HousekeepingConfig {
                enabled: Some(true),
                interval_secs: NonZeroU64::new(900),
                storage_reserved: Percentage::new(15),
            }),
            policies: Some(DefaultPolicies {
                default: Some(PolicyType::Reject),
            }),
        };

        base.merge(preserve_truststore);

        assert_eq!(base, exp);

        base.merge(ContainersConfig {
            truststore: Some(PathBuf::from("/etc/edgehog/containers-ca.pem")),
            ..Default::default()
        });

        let exp = ContainersConfig {
            enabled: Some(true),
            required: Some(false),
            max_retries: Some(5),
            truststore: Some(PathBuf::from("/etc/edgehog/containers-ca.pem")),
            housekeeping: Some(HousekeepingConfig {
                enabled: Some(true),
                interval_secs: NonZeroU64::new(900),
                storage_reserved: Percentage::new(15),
            }),
            policies: Some(DefaultPolicies {
                default: Some(PolicyType::Reject),
            }),
        };

        assert_eq!(base, exp);
    }

    #[test]
    fn housekeeping_config_roundtrip() {
        let exp = mock_housekeeping_config().unwrap();

        let toml_str = toml::to_string_pretty(&exp).unwrap();
        let res: HousekeepingConfig = toml::from_str(&toml_str).unwrap();

        assert_eq!(res, exp);

        with_insta!({
            insta::assert_snapshot!(toml_str);
        });
    }

    #[test]
    fn housekeeping_config_empty_roundtrip() {
        let exp = HousekeepingConfig::default();

        let toml_str = toml::to_string_pretty(&exp).unwrap();
        let res: HousekeepingConfig = toml::from_str(&toml_str).unwrap();

        assert_eq!(res, exp);

        with_insta!({
            insta::assert_snapshot!(toml_str);
        });
    }

    #[test]
    fn housekeeping_config_merge() {
        let mut base = HousekeepingConfig {
            enabled: Some(true),
            interval_secs: None,
            storage_reserved: Percentage::new(20),
        };

        let override_cfg = HousekeepingConfig {
            enabled: None,
            interval_secs: NonZeroU64::new(1200),
            storage_reserved: Percentage::new(30),
        };

        let exp = HousekeepingConfig {
            enabled: Some(true),
            interval_secs: NonZeroU64::new(1200),
            storage_reserved: Percentage::new(30),
        };

        base.merge(override_cfg);

        assert_eq!(base, exp);
    }

    #[test]
    fn default_policies_roundtrip() {
        let exp = mock_default_policies().unwrap();

        let toml_str = toml::to_string_pretty(&exp).unwrap();
        let res: DefaultPolicies = toml::from_str(&toml_str).unwrap();

        assert_eq!(res, exp);

        with_insta!({
            insta::assert_snapshot!(toml_str);
        });
    }

    #[test]
    fn default_policies_empty_roundtrip() {
        let exp = DefaultPolicies::default();

        let toml_str = toml::to_string_pretty(&exp).unwrap();
        let res: DefaultPolicies = toml::from_str(&toml_str).unwrap();

        assert_eq!(res, exp);

        with_insta!({
            insta::assert_snapshot!(toml_str);
        });
    }

    #[test]
    fn default_policies_insecure_roundtrip() {
        let exp = DefaultPolicies {
            default: Some(PolicyType::InsecureAcceptAnything),
        };

        let toml_str = toml::to_string_pretty(&exp).unwrap();
        let res: DefaultPolicies = toml::from_str(&toml_str).unwrap();

        assert_eq!(res, exp);

        with_insta!({
            insta::assert_snapshot!(toml_str);
        });
    }

    #[test]
    fn default_policies_merge() {
        let mut base = DefaultPolicies {
            default: Some(PolicyType::InsecureAcceptAnything),
        };

        base.merge(DefaultPolicies { default: None });
        let exp = DefaultPolicies {
            default: Some(PolicyType::InsecureAcceptAnything),
        };
        assert_eq!(base, exp);

        base.merge(DefaultPolicies {
            default: Some(PolicyType::Reject),
        });
        let exp = DefaultPolicies {
            default: Some(PolicyType::Reject),
        };
        assert_eq!(base, exp);
    }
}
