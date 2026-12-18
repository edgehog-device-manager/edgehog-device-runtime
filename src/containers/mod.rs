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

use std::path::Path;
use std::sync::Arc;

use astarte_device_sdk::prelude::PropAccess;
use edgehog_containers::requests::ContainerRequest;
use edgehog_containers::service::Service;
use edgehog_containers::service::events::{ContainerEvent, EventError, ServiceHandle};
use edgehog_containers::service::image_policy::ImagePolicyService;
use edgehog_containers::service::sigstore::TrustStore;
use edgehog_containers::store::StateStore;
use edgehog_containers::{Docker, events::RuntimeListener};
use edgehog_store::db;
use eyre::WrapErr;
use eyre::eyre;
use tokio::sync::{Mutex, Notify, mpsc};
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
use crate::controller::actor::{Actor, Persisted};
use crate::jobs::Queue;

pub use self::config::{ContainersArgs, DefaultPoliciesArgs, HousekeepingArgs};
use self::housekeeping::{Housekeeping, Receiver as HousekeepingReceiver};
use self::interface::SystemPruneRequest;

pub mod config;
pub(crate) mod housekeeping;
pub(crate) mod interface;
pub(crate) mod request;

/// Maximum number of retries for the initialization of the service
pub const MAX_INIT_RETRIES: usize = 10;
/// Max number of events
pub const CHANNEL_SIZE: usize = 64;

/// Channels and handle returned by container service initialization.
pub(crate) type ContainerSetup = (
    mpsc::Sender<Box<ContainerRequest>>,
    mpsc::Sender<SystemPruneRequest>,
    Arc<ContainerHandle>,
);

// Setups the containers
pub(crate) async fn setup<D>(
    tasks: &mut JoinSet<eyre::Result<()>>,
    config: ContainersArgs,
    device: &D,
    store: &db::Handle,
    jobs: Queue,
    store_dir: &Path,
    cancel: CancellationToken,
) -> eyre::Result<Option<ContainerSetup>>
where
    D: Client + PropAccess + Clone + Send + Sync + 'static,
{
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

    let policies = ImagePolicyService::with_truststore(config.policies.default, truststore);
    let housekeeping = config.housekeeping;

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
    let (prune_tx, prune_rx) = tokio::sync::mpsc::channel(EVENT_BUFFER);

    let state_store = StateStore::new(store.clone());
    let op_lock = Arc::new(Mutex::new(()));

    // fixes an issue with features normalization when testing with `--all-features --workspace`
    spawn_listener(
        tasks,
        device,
        &config,
        &state_store,
        &client,
        container_tx.clone(),
        &cancel,
    );

    let service = ContainerService {
        config,
        service: Service::new(
            client.clone(),
            device.clone(),
            state_store.clone(),
            store_dir,
            policies,
        ),
        op_lock: Arc::clone(&op_lock),
    };
    let receiver = ContainerReceiver {
        handle: ServiceHandle::new(device.clone(), state_store.clone(), container_tx),
    };

    let hk_notify = Arc::new(Notify::new());
    let hk_worker = Housekeeping::new(
        housekeeping,
        client.clone(),
        device.clone(),
        jobs.clone(),
        Arc::clone(&hk_notify),
        op_lock,
        store_dir.to_path_buf(),
    );
    let hk_receiver = HousekeepingReceiver::new(jobs, hk_notify, device.clone());

    tasks.spawn(service.run(container_rx, cancel.clone()));
    tasks.spawn(receiver.run(rx, cancel.clone()));
    tasks.spawn(hk_worker.run(cancel.clone()));
    tasks.spawn(hk_receiver.run(prune_rx, cancel));

    let container_handle = Arc::new(ContainerHandle::new(client, state_store));

    Ok(Some((tx, prune_tx, container_handle)))
}

fn spawn_listener<D>(
    tasks: &mut JoinSet<Result<(), eyre::Error>>,
    device: &D,
    config: &ContainersArgs,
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
    config: ContainersArgs,
    service: Service<D>,
    op_lock: Arc<Mutex<()>>,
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
        let _guard = self.op_lock.lock().await;
        self.service.initialize().await?;

        Ok(())
    }

    async fn handle(&mut self, _cancel: &CancellationToken, msg: Self::Msg) -> eyre::Result<()> {
        let _guard = self.op_lock.lock().await;
        self.service.on_event(msg).await;

        Ok(())
    }
}
