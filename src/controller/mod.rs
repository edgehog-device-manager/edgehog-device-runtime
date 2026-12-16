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

use actor::Actor;
use astarte_device_sdk::FromEvent;
use astarte_device_sdk::prelude::PropAccess;
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, instrument, trace};

use crate::commands::execute_command;
use crate::telemetry::Telemetry;
use crate::telemetry::event::TelemetryEvent;
use crate::{Client, DeviceManagerOptions};

#[cfg(all(feature = "zbus", target_os = "linux"))]
use crate::led_behavior::{LedBlink, LedEvent};
#[cfg(all(feature = "zbus", target_os = "linux"))]
use crate::ota::ota_handler::OtaHandler;

use self::event::RuntimeEvent;

#[cfg(any(
    feature = "default",
    feature = "containers",
    feature = "file-transfer",
    all(feature = "zbus", target_os = "linux")
))]
use eyre::Context;

pub mod actor;
pub mod event;

/// Buffered Astarte events
pub(crate) const EVENT_BUFFER: usize = 8;

#[derive(Debug)]
pub struct Runtime<T> {
    client: T,
    cancel: CancellationToken,
    telemetry_tx: mpsc::Sender<TelemetryEvent>,
    #[cfg(feature = "file-transfer")]
    file_transfer:
        Option<mpsc::Sender<crate::file_transfer::interface::request::FileTransferRequest>>,
    #[cfg(feature = "file-transfer")]
    storage_manager: Option<mpsc::Sender<crate::storage::interface::StorageRequest>>,
    #[cfg(feature = "containers")]
    containers_tx: Option<mpsc::Sender<Box<edgehog_containers::requests::ContainerRequest>>>,
    #[cfg(feature = "containers")]
    system_prune_tx: Option<mpsc::Sender<crate::containers::interface::SystemPruneRequest>>,
    #[cfg(feature = "forwarder")]
    forwarder: Option<mpsc::Sender<edgehog_forwarder::astarte::SessionInfo>>,
    #[cfg(all(feature = "zbus", target_os = "linux"))]
    led_tx: mpsc::Sender<LedEvent>,
    #[cfg(all(feature = "zbus", target_os = "linux"))]
    ota_handler: Option<OtaHandler>,
}

impl<C> Runtime<C> {
    pub async fn new(
        tasks: &mut JoinSet<eyre::Result<()>>,
        opts: DeviceManagerOptions,
        client: C,
        cancel: CancellationToken,
    ) -> eyre::Result<Self>
    where
        C: Client + PropAccess + Send + Sync + 'static,
    {
        #[cfg(all(feature = "systemd", target_os = "linux"))]
        crate::systemd_wrapper::systemd_notify_status("Initializing");

        info!("Initializing");

        #[cfg(any(feature = "file-transfer", feature = "containers"))]
        let store = Self::store(&opts.store_directory)
            .await
            .wrap_err("couldn't connect to container store")?;

        #[cfg(any(feature = "file-transfer", feature = "containers"))]
        let jobs = {
            use crate::jobs::Queue;

            let jobs = Queue::new(store.clone());

            jobs.init().await?;

            jobs
        };

        #[cfg(all(feature = "zbus", target_os = "linux"))]
        let ota_handler = if opts.ota.enabled {
            let handle = OtaHandler::start(tasks, cancel.child_token(), client.clone(), &opts)
                .await
                .wrap_err("couldn't initialize ota handler")?;

            Some(handle)
        } else {
            None
        };

        #[cfg(feature = "containers")]
        let (containers_tx, system_prune_tx, container_handle) = Self::setup_containers(
            &client,
            opts.containers,
            &store,
            jobs.clone(),
            &opts.store_directory,
            tasks,
            cancel.child_token(),
        )
        .await
        .wrap_err("couldn't setup the container task")?;

        #[cfg(all(feature = "zbus", target_os = "linux"))]
        let led_tx = {
            let (led_tx, led_rx) = mpsc::channel(EVENT_BUFFER);
            tasks.spawn(LedBlink.run(led_rx, cancel.child_token()));
            led_tx
        };

        let (telemetry_tx, telemetry_rx) = mpsc::channel(EVENT_BUFFER);

        let telemetry = Telemetry::from_config(
            client.clone(),
            &opts.telemetry_config,
            opts.store_directory.clone(),
        )
        .await;

        #[cfg(feature = "containers")]
        let telemetry = {
            let mut telemetry = telemetry;

            telemetry.set_container_stats(container_handle.clone());

            telemetry
        };

        tasks.spawn(telemetry.run(telemetry_rx, cancel.child_token()));

        #[cfg(feature = "file-transfer")]
        let (storage_manager, file_transfer) = {
            let notify_cleanup = std::sync::Arc::new(tokio::sync::Notify::new());
            let (storage_ready_tx, storage_ready_rx) = tokio::sync::oneshot::channel();

            let storage_manager = Self::storage_manager(
                client.clone(),
                opts.file_transfer.clone(),
                tasks,
                jobs.clone(),
                std::sync::Arc::clone(&notify_cleanup),
                storage_ready_tx,
                cancel.child_token(),
            )
            .wrap_err("couldn't initialize storage manager")?;
            let file_transfer = Self::file_transfer(
                client.clone(),
                opts.file_transfer,
                tasks,
                jobs,
                notify_cleanup,
                storage_ready_rx,
                cancel.child_token(),
            )
            .wrap_err("could't initialize file transfer")?;

            (storage_manager, file_transfer)
        };

        #[cfg(feature = "service")]
        Self::setup_service(
            opts.service,
            tasks,
            cancel.child_token(),
            #[cfg(feature = "containers")]
            container_handle,
        );

        #[cfg(feature = "forwarder")]
        // Initialize the forwarder instance
        let forwarder = Self::setup_forwarder(&client, opts.forwarder, tasks, cancel.child_token());

        Ok(Self {
            client,
            cancel,
            telemetry_tx,
            #[cfg(feature = "file-transfer")]
            file_transfer,
            #[cfg(feature = "file-transfer")]
            storage_manager,
            #[cfg(feature = "containers")]
            containers_tx,
            #[cfg(feature = "containers")]
            system_prune_tx,
            #[cfg(feature = "forwarder")]
            forwarder,
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            led_tx,
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            ota_handler,
        })
    }

    #[cfg(feature = "file-transfer")]
    fn storage_manager(
        device: C,
        config: crate::file_transfer::config::FileTransferArgs,
        tasks: &mut JoinSet<eyre::Result<()>>,
        jobs: crate::jobs::Queue,
        notify_cleanup: std::sync::Arc<tokio::sync::Notify>,
        storage_ready: tokio::sync::oneshot::Sender<()>,
        cancel: CancellationToken,
    ) -> eyre::Result<Option<mpsc::Sender<crate::storage::interface::StorageRequest>>>
    where
        C: Client + PropAccess + Send + Sync + 'static,
    {
        use self::actor::Persisted;

        if !config.enabled {
            tracing::info!("file transfer service not enabled, storage management not available");

            return Ok(None);
        }

        let (storage_tx, storage_rx) = tokio::sync::mpsc::channel(EVENT_BUFFER);

        tasks.spawn(
            crate::storage::StorageTask::new(
                config,
                jobs.clone(),
                std::sync::Arc::clone(&notify_cleanup),
                device.clone(),
            )
            .run(storage_ready, cancel.clone()),
        );
        tasks.spawn(
            crate::storage::Receiver::new(jobs, notify_cleanup, device).run(storage_rx, cancel),
        );

        Ok(Some(storage_tx))
    }

    #[cfg(feature = "file-transfer")]
    fn file_transfer(
        device: C,
        config: crate::file_transfer::config::FileTransferArgs,
        tasks: &mut JoinSet<eyre::Result<()>>,
        jobs: crate::jobs::Queue,
        notify_cleanup: std::sync::Arc<tokio::sync::Notify>,
        storage_ready: tokio::sync::oneshot::Receiver<()>,
        cancel: CancellationToken,
    ) -> eyre::Result<
        Option<mpsc::Sender<crate::file_transfer::interface::request::FileTransferRequest>>,
    >
    where
        C: Client + PropAccess + Send + Sync + 'static,
    {
        use std::sync::Arc;

        use tokio::sync::Notify;

        use crate::file_transfer::{self, FileTransfer, ProgressTracker};

        use self::actor::Persisted;

        if !config.enabled {
            tracing::info!("file transfer service not enabled");

            return Ok(None);
        }

        let (transfer_tx, transfer_rx) = tokio::sync::mpsc::channel(EVENT_BUFFER);
        let job_notify = Arc::new(Notify::new());

        let (progress_tx, progress_rx) = tokio::sync::watch::channel(None);

        tasks.spawn(ProgressTracker::create(device.clone()).run(progress_rx, cancel.clone()));
        tasks.spawn(
            FileTransfer::create(
                jobs.clone(),
                config,
                device.clone(),
                progress_tx,
                notify_cleanup,
            )?
            .run(Arc::clone(&job_notify), storage_ready, cancel.clone()),
        );
        tasks
            .spawn(file_transfer::Receiver::new(jobs, job_notify, device).run(transfer_rx, cancel));

        Ok(Some(transfer_tx))
    }

    #[cfg(feature = "containers")]
    async fn setup_containers(
        device: &C,
        config: crate::containers::ContainersArgs,
        store: &edgehog_store::db::Handle,
        jobs: crate::jobs::Queue,
        store_dir: &std::path::Path,
        tasks: &mut JoinSet<eyre::Result<()>>,
        cancel: CancellationToken,
    ) -> eyre::Result<(
        Option<mpsc::Sender<Box<edgehog_containers::requests::ContainerRequest>>>,
        Option<mpsc::Sender<crate::containers::interface::SystemPruneRequest>>,
        Option<std::sync::Arc<crate::containers::ContainerHandle>>,
    )>
    where
        C: Client + PropAccess + Send + Sync + 'static,
    {
        if !config.enabled {
            tracing::info!("container service not enabled");

            return Ok((None, None, None));
        }

        let containers =
            crate::containers::setup(tasks, config, device, store, jobs, store_dir, cancel)
                .await
                .wrap_err("couldn't create container service")?;

        match containers {
            Some((tx, prune_tx, handle)) => Ok((Some(tx), Some(prune_tx), Some(handle))),
            None => Ok((None, None, None)),
        }
    }

    #[cfg(feature = "forwarder")]
    fn setup_forwarder(
        client: &C,
        config: crate::forwarder::ForwarderArgs,
        tasks: &mut JoinSet<eyre::Result<()>>,
        cancel: CancellationToken,
    ) -> Option<mpsc::Sender<edgehog_forwarder::astarte::SessionInfo>>
    where
        C: Client + PropAccess + Send + Sync + 'static,
    {
        if !config.enabled {
            tracing::info!("forwarder service not enabled");

            return None;
        }

        let (forwarder_tx, forwarder_rx) = mpsc::channel(EVENT_BUFFER);

        let forwarder = crate::forwarder::Forwarder::new(client.clone());

        tasks.spawn(forwarder.run(forwarder_rx, cancel));

        Some(forwarder_tx)
    }

    #[cfg(feature = "service")]
    fn setup_service(
        config: edgehog_service::config::ServiceArgs,
        tasks: &mut JoinSet<eyre::Result<()>>,
        cancel: CancellationToken,
        #[cfg(feature = "containers")] container_handle: Option<
            std::sync::Arc<crate::containers::ContainerHandle>,
        >,
    ) where
        C: Client + Clone + Send + Sync + 'static,
    {
        if !config.enabled {
            tracing::debug!("local service not enabled");

            return;
        }

        let options = match edgehog_service::service::ServiceOptions::try_from(config) {
            Ok(opt) => opt,
            Err(err) => {
                error!(error = format!("{err:#}"), "invalid service options");

                return;
            }
        };

        let service = edgehog_service::service::EdgehogService::new(options);

        #[cfg(feature = "containers")]
        let service = {
            // The mock doesn't work properly in tests
            cfg_if::cfg_if! {
                if #[cfg(test)] {
                    drop(container_handle);
                } else {
                    let mut service = service;

                    service.set_container_handle(container_handle);
                }
            }

            service
        };

        tasks.spawn(async {
            info!("starting local service");

            service.run(cancel).await?;

            Ok(())
        });
    }

    #[instrument(skip(self))]
    pub async fn run(&mut self) -> eyre::Result<()>
    where
        C: Client + Send + Sync + 'static,
    {
        trace!("started running");

        #[cfg(all(feature = "systemd", target_os = "linux"))]
        crate::systemd_wrapper::systemd_notify_status("Running");

        info!("Running");

        while let Some(event) = self
            .cancel
            .run_until_cancelled(self.client.recv())
            .await
            .flatten()
        {
            match RuntimeEvent::from_event(event) {
                Ok(event) => {
                    self.handle_event(event).await;
                }
                Err(error) => {
                    error!(%error, "couldn't handle runtime event")
                }
            }
        }

        Ok(())
    }

    #[instrument(skip_all, fields(event = %event))]
    async fn handle_event(&mut self, event: RuntimeEvent)
    where
        C: Client + Send + Sync + 'static,
    {
        trace!("received file transfer event");

        match event {
            RuntimeEvent::Command(cmd) => {
                #[cfg(all(feature = "zbus", target_os = "linux"))]
                if cmd.is_reboot()
                    && self
                        .ota_handler
                        .as_ref()
                        .is_some_and(|handle| handle.in_progress())
                {
                    error!("cannot reboot during OTA update");

                    return;
                }

                if let Err(error) = execute_command(cmd).await {
                    error!(%error, "command failed to execute");
                }
            }
            RuntimeEvent::Telemetry(event) => {
                if self.telemetry_tx.send(event).await.is_err() {
                    error!("couldn't send the telemetry event");
                }
            }
            #[cfg(feature = "file-transfer")]
            RuntimeEvent::FileTransfer(event) => {
                if let Some(file_transfer) = &self.file_transfer {
                    if file_transfer.send(*event).await.is_err() {
                        error!("couldn't send file transfer event");
                    }
                } else {
                    error!(
                        "received event on file-transfer interface, but the service is disabled"
                    );
                }
            }
            #[cfg(feature = "file-transfer")]
            RuntimeEvent::Storage(delete_file) => {
                if let Some(storage) = &self.storage_manager {
                    if storage.send(delete_file).await.is_err() {
                        error!("couldn't send storage event");
                    }
                } else {
                    error!("received event on storage interface, but the service is disabled");
                }
            }
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            RuntimeEvent::Led(event) => {
                if self.led_tx.send(event).await.is_err() {
                    error!("couldn't send the led event");
                }
            }
            #[cfg(all(feature = "zbus", target_os = "linux"))]
            RuntimeEvent::Ota(ota) => {
                let Some(ota_handler) = &mut self.ota_handler else {
                    error!("the ota feature is disabled");

                    return;
                };

                if let Err(error) = ota_handler.handle_event(ota).await {
                    error!(
                        %error,
                        "error while processing ota event",
                    );
                }
            }
            #[cfg(feature = "containers")]
            RuntimeEvent::Container(event) => {
                if let Some(containers_tx) = &self.containers_tx {
                    if containers_tx.send(event).await.is_err() {
                        error!("couldn't handle the container event")
                    }
                } else {
                    error!("received event on container interface, but the service is disabled");
                }
            }
            #[cfg(feature = "containers")]
            RuntimeEvent::SystemPrune(event) => {
                if let Some(system_prune_tx) = &self.system_prune_tx {
                    if system_prune_tx.send(event).await.is_err() {
                        error!("couldn't handle the system prune event")
                    }
                } else {
                    error!("received event on system prune interface, but the service is disabled");
                }
            }
            #[cfg(feature = "forwarder")]
            RuntimeEvent::Forwarder(event) => {
                if let Some(forwarder) = &self.forwarder {
                    if forwarder.send(event).await.is_err() {
                        error!("couldn't handle the forwarder event")
                    }
                } else {
                    error!("received event on forwarder interface, but the service is disabled");
                }
            }
        }
    }

    #[cfg(any(feature = "file-transfer", feature = "containers"))]
    async fn store(
        store_dir: &std::path::Path,
    ) -> Result<edgehog_store::db::Handle, edgehog_store::db::HandleError> {
        let db_file = store_dir.join("state.db");

        let store = edgehog_store::db::Handle::open(&db_file).await?;

        Ok(store)
    }
}
