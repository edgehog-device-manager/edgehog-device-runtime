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

use std::path::PathBuf;
use std::sync::Arc;

use astarte_device_sdk::prelude::PropAccess;
use edgehog_containers::properties::image_policy::ContainerPolicy as RuntimeContainerPolicy;
use edgehog_containers::requests::ContainerRequest;
use edgehog_containers::service::Service;
use edgehog_containers::service::events::{ContainerEvent, EventError, ServiceHandle};
use edgehog_containers::service::image_policy::ImagePolicyService;
use edgehog_containers::service::sigstore::TrustStore;
use edgehog_containers::store::StateStore;
use edgehog_containers::{Docker, events::RuntimeListener};
use edgehog_store::db;
use eyre::{WrapErr, eyre};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

cfg_if::cfg_if! {
    if #[cfg(test)] {
        pub(crate) use edgehog_containers::local::MockContainerHandle as ContainerHandle;
    } else {
        pub(crate) use edgehog_containers::local::ContainerHandle;
    }
}

use crate::Client;
use crate::controller::EVENT_BUFFER;
use crate::controller::actor::Actor;

/// Maximum number of retries for the initialization of the service
pub const MAX_INIT_RETRIES: usize = 10;
/// Max number of events
pub const CHANNEL_SIZE: usize = 64;

/// Configuration for the container service.
#[derive(Debug, Clone, Deserialize)]
pub struct ContainersConfig {
    #[serde(default = "ContainersConfig::default_enabled")]
    pub(crate) enabled: bool,
    /// Flag to make the container service is required
    #[serde(default)]
    required: bool,
    /// Maximum number of retries for the initialization of the service
    #[serde(default = "ContainersConfig::default_max_retries")]
    max_retries: usize,
    /// Optional path to a PEM/DER CA certificate bundle used to verify X.509 signing certificates
    /// for `SignedBy` image policies
    #[serde(default)]
    pub truststore: Option<PathBuf>,
    /// Pulling policy for various containers
    #[serde(default)]
    pub(crate) policies: DefaultPolicies,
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
            enabled: true,
            required: false,
            max_retries: Self::default_max_retries(),
            truststore: None,
            policies: DefaultPolicies::default(),
        }
    }
}

/// Pulling policies for container registries, allowing a default fallback policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultPolicies {
    /// Pulling policy applied when no repository-specific rule matches
    #[serde(default)]
    pub default: PolicyType,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyType {
    #[default]
    InsecureAcceptAnything,
    Reject,
}

impl From<PolicyType> for RuntimeContainerPolicy {
    fn from(value: PolicyType) -> Self {
        match value {
            PolicyType::InsecureAcceptAnything => Self::InsecureAcceptAnything,
            PolicyType::Reject => Self::Reject,
        }
    }
}

// Setups the containers
pub(crate) async fn setup<D>(
    tasks: &mut JoinSet<eyre::Result<()>>,
    config: ContainersConfig,
    device: &D,
    store: &db::Handle,
    cancel: CancellationToken,
) -> eyre::Result<Option<(mpsc::Sender<Box<ContainerRequest>>, Arc<ContainerHandle>)>>
where
    D: Client + PropAccess + Clone + Send + Sync + 'static,
{
    let default_policy = RuntimeContainerPolicy::from(config.policies.default);
    let truststore = match &config.truststore {
        Some(path) => match TrustStore::from_file(path).await {
            Ok(ts) => Some(ts),
            Err(error) => {
                error!(
                    error = format!("{:#}", eyre::Report::new(error)),
                    truststore = %path.display(),
                    "couldn't load container truststore bundle"
                );

                if config.required {
                    return Err(eyre!(
                        "container runtime is required, but couldn't load truststore {}",
                        path.display()
                    ));
                } else {
                    debug!("container runtime not required in config");

                    return Ok(None);
                }
            }
        },
        None => None,
    };
    let policies = ImagePolicyService::with_truststore(default_policy, truststore);

    // Try to connect to docker or fail.
    let client = match Docker::connect().await {
        Ok(client) => client,
        Err(error) => {
            error!(%error, "couldn't connect to container runtime");

            if config.required {
                return Err(eyre!("container runtime is required, but couldn't connect"));
            } else {
                debug!("container runtime not required in config");

                return Ok(None);
            }
        }
    };

    let (tx, rx) = mpsc::channel(EVENT_BUFFER);
    let (container_tx, container_rx) = tokio::sync::mpsc::channel(CHANNEL_SIZE);

    let store = StateStore::new(store.clone());

    // fixes an issue with features normalization when testing with `--all-features --workspace`
    spawn_listener(
        tasks,
        device,
        &config,
        &store,
        &client,
        container_tx.clone(),
        &cancel,
    );

    let service = ContainerService {
        config,
        service: Service::new(client.clone(), device.clone(), store.clone(), policies),
    };
    let receiver = ContainerReceiver {
        handle: ServiceHandle::new(device.clone(), store.clone(), container_tx),
    };

    tasks.spawn(service.run(container_rx, cancel.clone()));
    tasks.spawn(receiver.run(rx, cancel.clone()));

    let container_handle = Arc::new(ContainerHandle::new(client, store));

    Ok(Some((tx, container_handle)))
}

fn spawn_listener<D>(
    tasks: &mut JoinSet<Result<(), eyre::Error>>,
    device: &D,
    config: &ContainersConfig,
    store: &StateStore,
    client: &Docker,
    tx: tokio::sync::mpsc::Sender<ContainerEvent>,
    cancel: &CancellationToken,
) where
    D: Client + Send + Sync + 'static,
{
    if cfg!(test) {
        return;
    }

    let mut listener = RuntimeListener::new(device.clone(), client.clone(), store.clone(), tx);

    let cancel = cancel.clone();
    let max_retries = config.max_retries;
    let required = config.required;

    tasks.spawn(async move {
        let mut retries = 0;

        while let Some(res) = cancel.run_until_cancelled(listener.handle_events()).await {
            if let Err(error) = res {
                error!(%error, "couldn't handle container listener events");

                retries += 1;
            }

            if retries >= max_retries {
                if required {
                    return Err(eyre!("container listener max retries reached"));
                } else {
                    break;
                }
            }
        }

        Ok(())
    });
}

#[derive(Debug)]
pub(crate) struct ContainerReceiver<D> {
    handle: ServiceHandle<D>,
}

impl<D> Actor for ContainerReceiver<D>
where
    D: Client + Send + Sync + 'static,
{
    type Msg = Box<ContainerRequest>;

    fn task() -> &'static str {
        "container_receiver"
    }

    async fn init(&mut self) -> eyre::Result<()> {
        Ok(())
    }

    async fn handle(&mut self, cancel: &CancellationToken, msg: Self::Msg) -> eyre::Result<()> {
        let res = self.handle.on_event(cancel, *msg).await;

        match res {
            Ok(()) => {}
            Err(EventError::Disconnected) => {
                return res.wrap_err("couldn't handle container event");
            }
        }

        Ok(())
    }
}

#[derive(Debug)]
struct ContainerService<D> {
    config: ContainersConfig,
    service: Service<D>,
}

impl<D> Actor for ContainerService<D>
where
    D: Client + PropAccess + Send + Sync + 'static,
{
    type Msg = ContainerEvent;

    fn task() -> &'static str {
        "container_service"
    }

    fn required(&self) -> bool {
        self.config.required
    }

    async fn init(&mut self) -> eyre::Result<()> {
        self.service.initialize().await?;

        Ok(())
    }

    async fn handle(&mut self, _cancel: &CancellationToken, msg: Self::Msg) -> eyre::Result<()> {
        self.service.on_event(msg).await;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn should_deserialize_empty_containers_config() {
        let cfg: ContainersConfig = toml::from_str("").unwrap();

        assert!(cfg.enabled);
        assert!(!cfg.required);
        assert_eq!(cfg.max_retries, MAX_INIT_RETRIES);
        assert_eq!(cfg.truststore, None);
        assert_eq!(cfg.policies, DefaultPolicies::default());
        assert_eq!(cfg.policies.default, PolicyType::InsecureAcceptAnything);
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

        assert_eq!(
            cfg.truststore,
            Some(PathBuf::from("/etc/edgehog/containers-ca.pem"))
        );
        assert_eq!(
            cfg.policies,
            DefaultPolicies {
                default: PolicyType::Reject,
            }
        );

        let _service = ImagePolicyService::with_truststore(
            RuntimeContainerPolicy::from(cfg.policies.default),
            None,
        );
    }
}
