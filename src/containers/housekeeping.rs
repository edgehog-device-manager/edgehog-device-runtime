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

//! Container housekeeping service and prune job worker.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use edgehog_containers::Docker;
use edgehog_containers::error::DockerError;
use edgehog_store::models::job::{Job, job_type::JobType, status::JobStatus};
use eyre::Context;
use tokio::sync::{Mutex, Notify};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use crate::Client;
use crate::controller::actor::Persisted;
use crate::fs::FsStat;
use crate::jobs::Queue;

use super::config::HousekeepingArgs;
use super::interface::{SystemPruneRequest, SystemPruneResponse};
use super::request::{ContainerJobTag, Request, SystemPrune};

/// Abstraction over container runtime housekeeping operations for testing.
#[cfg_attr(test, mockall::automock)]
pub(crate) trait ContainerRuntime: Send + Sync {
    fn root_dir(&self) -> impl Future<Output = Result<Option<PathBuf>, DockerError>> + Send;
    fn space_used(&self) -> impl Future<Output = Result<u64, DockerError>> + Send;
    fn prune_containers(&self) -> impl Future<Output = Result<u64, DockerError>> + Send;
    fn prune_images(&self) -> impl Future<Output = Result<u64, DockerError>> + Send;
}

impl ContainerRuntime for Docker {
    async fn root_dir(&self) -> Result<Option<PathBuf>, DockerError> {
        Docker::root_dir(self).await
    }

    async fn space_used(&self) -> Result<u64, DockerError> {
        Docker::space_used(self).await
    }

    async fn prune_containers(&self) -> Result<u64, DockerError> {
        Docker::prune_containers(self).await
    }

    async fn prune_images(&self) -> Result<u64, DockerError> {
        Docker::prune_images(self).await
    }
}

/// Abstraction over filesystem free/total space lookup for testing.
#[cfg_attr(test, mockall::automock)]
pub(crate) trait DiskSpace: Send + Sync {
    fn read_stat(&self, path: &Path) -> io::Result<FsStat>;
}

/// Default [`DiskSpace`] implementation backed by the host OS.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct OsDiskSpace;

impl DiskSpace for OsDiskSpace {
    fn read_stat(&self, path: &Path) -> io::Result<FsStat> {
        FsStat::read_existing(path)
    }
}

/// Receives [`SystemPruneRequest`] events from Astarte and queues them as persisted jobs.
#[derive(Debug)]
pub(crate) struct Receiver<C> {
    queue: Queue,
    notify: Arc<Notify>,
    device: C,
}

impl<C> Receiver<C> {
    pub(crate) fn new(queue: Queue, notify: Arc<Notify>, device: C) -> Self {
        Self {
            queue,
            notify,
            device,
        }
    }
}

impl<C> Persisted for Receiver<C>
where
    C: Client + Send + Sync + 'static,
{
    type Msg = SystemPruneRequest;

    fn task() -> &'static str {
        "container_housekeeping_receiver"
    }

    async fn init(&mut self) -> eyre::Result<()> {
        Ok(())
    }

    fn queue(&self) -> &Queue {
        &self.queue
    }

    fn workers(&self) -> &Notify {
        &self.notify
    }

    async fn validate_job(&mut self, msg: &Self::Msg) -> eyre::Result<Job> {
        let prune = SystemPrune::try_from(msg)?;

        Job::try_from(prune)
    }

    async fn fail_job(&mut self, msg: &Self::Msg, report: eyre::Report) {
        let send = SystemPruneResponse::validation_error(&msg.request_id, report)
            .send(&mut self.device)
            .await;

        if let Err(error) = send {
            error!(%error, "system prune validation error response send failed");
        }
    }

    async fn handle_backpressure(&mut self, msg: &Self::Msg) {
        let send = SystemPruneResponse::busy_error(&msg.request_id)
            .send(&mut self.device)
            .await;

        if let Err(error) = send {
            error!(%error, "system prune busy error response send failed");
        }
    }
}

/// Worker executing persisted container prune jobs and periodic automatic image pruning.
#[derive(Debug)]
pub(crate) struct Housekeeping<C, R = Docker, S = OsDiskSpace> {
    config: HousekeepingArgs,
    client: R,
    device: C,
    queue: Queue,
    notify: Arc<Notify>,
    op_lock: Arc<Mutex<()>>,
    store_dir: PathBuf,
    disk: S,
}

impl<C> Housekeeping<C, Docker, OsDiskSpace> {
    pub(crate) fn new(
        config: HousekeepingArgs,
        client: Docker,
        device: C,
        queue: Queue,
        notify: Arc<Notify>,
        op_lock: Arc<Mutex<()>>,
        store_dir: PathBuf,
    ) -> Self {
        Self::with_backends(
            config,
            client,
            device,
            queue,
            notify,
            op_lock,
            store_dir,
            OsDiskSpace,
        )
    }
}

impl<C, R, S> Housekeeping<C, R, S> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn with_backends(
        config: HousekeepingArgs,
        client: R,
        device: C,
        queue: Queue,
        notify: Arc<Notify>,
        op_lock: Arc<Mutex<()>>,
        store_dir: PathBuf,
        disk: S,
    ) -> Self {
        Self {
            config,
            client,
            device,
            queue,
            notify,
            op_lock,
            store_dir,
            disk,
        }
    }

    #[instrument(skip_all)]
    pub(crate) async fn run(mut self, cancel: CancellationToken) -> eyre::Result<()>
    where
        C: Client + Send + Sync + 'static,
        R: ContainerRuntime,
        S: DiskSpace,
    {
        let period = Duration::from_secs(self.config.interval_secs.get());
        let mut interval = tokio::time::interval_at(Instant::now() + period, period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            self.jobs(&cancel).await?;

            if cancel.is_cancelled() {
                break;
            }

            if self.config.enabled {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    () = self.notify.notified() => {}
                    _ = interval.tick() => {
                        self.check_and_prune().await;
                    }
                }
            } else if cancel
                .run_until_cancelled(self.notify.notified())
                .await
                .is_none()
            {
                break;
            }
        }

        Ok(())
    }

    async fn jobs(&mut self, cancel: &CancellationToken) -> eyre::Result<()>
    where
        C: Client + Send + Sync + 'static,
        R: ContainerRuntime,
    {
        while !cancel.is_cancelled()
            && let Some(job) = self.queue.next::<Request>(JobType::Containers).await?
        {
            if let Err(error) = self.handle_job(job).await {
                error!(
                    error = format!("{error:#}"),
                    "couldn't handle container job"
                );
            }
        }

        Ok(())
    }

    async fn handle_job(&mut self, req: Request) -> eyre::Result<()>
    where
        C: Client + Send + Sync + 'static,
        R: ContainerRuntime,
    {
        match req {
            Request::SystemPrune(prune) => self.handle_system_prune(prune).await,
        }
    }

    #[instrument(skip(self), fields(id = %prune.id, image = prune.image, container = prune.container))]
    async fn handle_system_prune(&mut self, prune: SystemPrune) -> eyre::Result<()>
    where
        C: Client + Send + Sync + 'static,
        R: ContainerRuntime,
    {
        let mut container_reclaimed: u64 = 0;
        let mut image_reclaimed: u64 = 0;

        let result: eyre::Result<()> = async {
            let _guard = self.op_lock.lock().await;

            // Prune stopped containers before unused images so images only referenced by stopped
            // containers can also be reclaimed in the same request.
            if prune.container {
                container_reclaimed = self
                    .client
                    .prune_containers()
                    .await
                    .wrap_err("couldn't prune stopped containers")?;
            }

            if prune.image {
                image_reclaimed = self
                    .client
                    .prune_images()
                    .await
                    .wrap_err("couldn't prune unused images")?;
            }

            Ok(())
        }
        .await;

        let image_reclaimed = i64::try_from(image_reclaimed).unwrap_or(i64::MAX);
        let container_reclaimed = i64::try_from(container_reclaimed).unwrap_or(i64::MAX);
        let tag: i32 = ContainerJobTag::SystemPrune.into();

        let send_res = match result {
            Ok(()) => {
                self.queue
                    .update(&prune.id, JobType::Containers, tag, JobStatus::Done)
                    .await
                    .wrap_err("couldn't update job status")?;

                info!(
                    image_reclaimed,
                    container_reclaimed, "system prune job succeeded"
                );

                SystemPruneResponse::success(prune.id, image_reclaimed, container_reclaimed)
                    .send(&mut self.device)
                    .await
                    .wrap_err("couldn't send system prune response to astarte")
            }
            Err(error) => {
                error!(
                    error = format!("{error:#}"),
                    "couldn't perform system prune"
                );

                self.queue
                    .update(&prune.id, JobType::Containers, tag, JobStatus::Error)
                    .await
                    .wrap_err("couldn't update job status")?;

                SystemPruneResponse::runtime_error(
                    prune.id,
                    error,
                    image_reclaimed,
                    container_reclaimed,
                )
                .send(&mut self.device)
                .await
                .wrap_err("couldn't send system prune error response to astarte")
            }
        };

        self.queue
            .delete(&prune.id, JobType::Containers, tag)
            .await
            .wrap_err("couldn't clean up system prune job")?;

        send_res
    }

    #[instrument(skip_all)]
    async fn check_and_prune(&mut self)
    where
        R: ContainerRuntime,
        S: DiskSpace,
    {
        let root_path = match self.client.root_dir().await {
            Ok(Some(path)) => path,
            Ok(None) => default_docker_root_dir(),
            Err(error) => {
                error!(
                    %error,
                    "couldn't determine docker root dir, falling back to default"
                );
                default_docker_root_dir()
            }
        };

        let stat = match self.disk.read_stat(&root_path) {
            Ok(stat) => stat,
            Err(error) => {
                warn!(
                    %error,
                    path = %root_path.display(),
                    fallback = %self.store_dir.display(),
                    "couldn't read filesystem stats for docker root dir, falling back to store_dir"
                );
                match self.disk.read_stat(&self.store_dir) {
                    Ok(stat) => stat,
                    Err(error) => {
                        error!(
                            %error,
                            path = %self.store_dir.display(),
                            "couldn't read filesystem stats"
                        );
                        return;
                    }
                }
            }
        };

        let containers_used = match self.client.space_used().await {
            Ok(used) => used,
            Err(error) => {
                error!(%error, "couldn't retrieve container disk usage");
                return;
            }
        };

        let reserved = self.config.storage_reserved.calculate(stat.fs_total);
        debug!(
            containers_used,
            free_space = stat.user_avail,
            total_space = stat.fs_total,
            reserved,
            "checked container disk usage and device free space"
        );

        if stat.user_avail <= reserved && containers_used > 0 {
            let _guard = self.op_lock.lock().await;

            match self.client.prune_images().await {
                Ok(reclaimed) => {
                    info!(
                        reclaimed,
                        "automatic container housekeeping pruned unused images"
                    );
                }
                Err(error) => {
                    error!(
                        %error,
                        "automatic container housekeeping failed to prune unused images"
                    );
                }
            }
        }
    }
}

fn default_docker_root_dir() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\ProgramData\docker")
    } else {
        PathBuf::from("/var/lib/docker")
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::pairing::api::PairingApi;
    use astarte_device_sdk::store::SqliteStore;
    use astarte_device_sdk::transport::mqtt::Mqtt;
    use astarte_device_sdk::{AstarteData, aggregate::AstarteObject};
    use astarte_device_sdk_mock::MockDeviceClient;
    use edgehog_containers::bollard::errors::Error as BollardError;
    use mockall::{Sequence, predicate};
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use uuid::Uuid;

    use crate::jobs::tests::queue;
    use edgehog_config::Percentage;

    use super::*;

    #[tokio::test]
    async fn receiver_queues_valid_request() {
        let (queue, _dir) = queue("hk_recv_ok").await;
        let notify = Arc::new(Notify::new());
        let device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let mut receiver = Receiver::new(queue.clone(), Arc::clone(&notify), device);

        let id = Uuid::new_v4();
        let msg = SystemPruneRequest {
            request_id: id.to_string(),
            image: Some(true),
            container: Some(false),
        };

        receiver.handle(msg).await;

        let job = queue
            .fetch_job(
                &id,
                JobType::Containers,
                ContainerJobTag::SystemPrune.into(),
            )
            .await
            .unwrap();
        assert_eq!(job.status, JobStatus::Pending);
    }

    #[tokio::test]
    async fn receiver_sends_error_on_invalid_uuid() {
        let (queue, _dir) = queue("hk_recv_err").await;
        let notify = Arc::new(Notify::new());
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        device
            .expect_send_object_with_timestamp()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.SystemPruneResponse"),
                predicate::eq("/response"),
                predicate::function(|obj: &AstarteObject| {
                    obj.get("requestId") == Some(&AstarteData::String("invalid-uuid".to_string()))
                        && obj.get("status") == Some(&AstarteData::String("Error".to_string()))
                        && obj.get("imageReclaimed") == Some(&AstarteData::LongInteger(0))
                        && obj.get("containerReclaimed") == Some(&AstarteData::LongInteger(0))
                }),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        let mut receiver = Receiver::new(queue.clone(), notify, device);

        receiver
            .handle(SystemPruneRequest {
                request_id: "invalid-uuid".to_string(),
                image: Some(true),
                container: Some(true),
            })
            .await;

        assert!(
            queue
                .next::<Request>(JobType::Containers)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn system_prune_job_prunes_containers_then_images_and_cleans_queue() {
        let (queue, dir) = queue("hk_prune_ok").await;
        let notify = Arc::new(Notify::new());
        let op_lock = Arc::new(Mutex::new(()));
        let request_id = Uuid::new_v4();

        queue
            .insert(SystemPrune {
                id: request_id,
                image: true,
                container: true,
            })
            .await
            .unwrap();

        let mut runtime = MockContainerRuntime::new();
        let mut seq = Sequence::new();

        runtime
            .expect_prune_containers()
            .once()
            .in_sequence(&mut seq)
            .returning(|| Box::pin(std::future::ready(Ok(2048))));

        runtime
            .expect_prune_images()
            .once()
            .in_sequence(&mut seq)
            .returning(|| Box::pin(std::future::ready(Ok(4096))));

        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        device
            .expect_send_object_with_timestamp()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.SystemPruneResponse"),
                predicate::eq("/response"),
                predicate::function(move |obj: &AstarteObject| {
                    obj.get("requestId") == Some(&AstarteData::String(request_id.to_string()))
                        && obj.get("status") == Some(&AstarteData::String("Success".to_string()))
                        && obj.get("imageReclaimed") == Some(&AstarteData::LongInteger(4096))
                        && obj.get("containerReclaimed") == Some(&AstarteData::LongInteger(2048))
                }),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        let mut hk = Housekeeping::with_backends(
            HousekeepingArgs::default(),
            runtime,
            device,
            queue.clone(),
            notify,
            op_lock,
            dir.path().to_path_buf(),
            MockDiskSpace::new(),
        );

        hk.jobs(&CancellationToken::new()).await.unwrap();

        assert!(
            queue
                .fetch_job(
                    &request_id,
                    JobType::Containers,
                    ContainerJobTag::SystemPrune.into()
                )
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn system_prune_job_reports_partial_reclaimed_on_error() {
        let (queue, dir) = queue("hk_prune_err").await;
        let notify = Arc::new(Notify::new());
        let op_lock = Arc::new(Mutex::new(()));
        let request_id = Uuid::new_v4();

        queue
            .insert(SystemPrune {
                id: request_id,
                image: true,
                container: true,
            })
            .await
            .unwrap();

        let mut runtime = MockContainerRuntime::new();
        let mut seq = Sequence::new();

        runtime
            .expect_prune_containers()
            .once()
            .in_sequence(&mut seq)
            .returning(|| Box::pin(std::future::ready(Ok(1500))));

        runtime
            .expect_prune_images()
            .once()
            .in_sequence(&mut seq)
            .returning(|| {
                Box::pin(std::future::ready(Err(DockerError::DataUsage(
                    BollardError::DockerResponseServerError {
                        status_code: 500,
                        message: "prune failed".to_string(),
                    },
                ))))
            });

        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        device
            .expect_send_object_with_timestamp()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.SystemPruneResponse"),
                predicate::eq("/response"),
                predicate::function(move |obj: &AstarteObject| {
                    obj.get("requestId") == Some(&AstarteData::String(request_id.to_string()))
                        && obj.get("status") == Some(&AstarteData::String("Error".to_string()))
                        && obj.get("imageReclaimed") == Some(&AstarteData::LongInteger(0))
                        && obj.get("containerReclaimed") == Some(&AstarteData::LongInteger(1500))
                }),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        let mut hk = Housekeeping::with_backends(
            HousekeepingArgs::default(),
            runtime,
            device,
            queue.clone(),
            notify,
            op_lock,
            dir.path().to_path_buf(),
            MockDiskSpace::new(),
        );

        hk.jobs(&CancellationToken::new()).await.unwrap();

        assert!(
            queue
                .fetch_job(
                    &request_id,
                    JobType::Containers,
                    ContainerJobTag::SystemPrune.into()
                )
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn system_prune_job_cleans_queue_when_response_send_fails() {
        let (queue, dir) = queue("hk_prune_send_err").await;
        let notify = Arc::new(Notify::new());
        let op_lock = Arc::new(Mutex::new(()));
        let request_id = Uuid::new_v4();

        queue
            .insert(SystemPrune {
                id: request_id,
                image: true,
                container: false,
            })
            .await
            .unwrap();

        let mut runtime = MockContainerRuntime::new();
        runtime
            .expect_prune_images()
            .once()
            .returning(|| Box::pin(std::future::ready(Ok(1024))));

        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        device
            .expect_send_object_with_timestamp()
            .once()
            .returning(|_, _, _, _| {
                Err(astarte_device_sdk::error::AstarteError::with(
                    astarte_device_sdk::error::ErrorKind::Disconnected,
                    "disconnected",
                ))
            });

        let mut hk = Housekeeping::with_backends(
            HousekeepingArgs::default(),
            runtime,
            device,
            queue.clone(),
            notify,
            op_lock,
            dir.path().to_path_buf(),
            MockDiskSpace::new(),
        );

        hk.jobs(&CancellationToken::new()).await.unwrap();

        assert!(
            queue
                .fetch_job(
                    &request_id,
                    JobType::Containers,
                    ContainerJobTag::SystemPrune.into()
                )
                .await
                .is_none()
        );
    }

    async fn run_check_with(stat: FsStat, containers_used: u64, expect_prune: bool) -> TempDir {
        let (queue, dir) = queue("hk_auto").await;
        let notify = Arc::new(Notify::new());
        let op_lock = Arc::new(Mutex::new(()));

        let mut runtime = MockContainerRuntime::new();
        runtime.expect_root_dir().once().returning(|| {
            Box::pin(std::future::ready(Ok(Some(PathBuf::from(
                "/var/lib/docker",
            )))))
        });
        runtime
            .expect_space_used()
            .once()
            .returning(move || Box::pin(std::future::ready(Ok(containers_used))));

        if expect_prune {
            runtime
                .expect_prune_images()
                .once()
                .returning(|| Box::pin(std::future::ready(Ok(500))));
        } else {
            runtime.expect_prune_images().never();
        }
        runtime.expect_prune_containers().never();

        let mut disk = MockDiskSpace::new();
        disk.expect_read_stat()
            .once()
            .with(predicate::eq(Path::new("/var/lib/docker")))
            .returning(move |_| Ok(stat));

        let device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let config = HousekeepingArgs {
            enabled: true,
            interval_secs: std::num::NonZeroU64::new(60).unwrap(),
            storage_reserved: Percentage::new(20).unwrap(),
        };

        let mut hk = Housekeeping::with_backends(
            config,
            runtime,
            device,
            queue,
            notify,
            op_lock,
            dir.path().to_path_buf(),
            disk,
        );

        hk.check_and_prune().await;

        dir
    }

    #[tokio::test]
    async fn auto_prune_triggers_when_free_below_reserved_and_containers_used() {
        let stat = FsStat {
            fragment_size: 4096,
            user_avail: 200,
            fs_total: 1000,
        };
        let _dir = run_check_with(stat, 100, true).await;
    }

    #[tokio::test]
    async fn auto_prune_skips_when_enough_free_space() {
        let stat = FsStat {
            fragment_size: 4096,
            user_avail: 201,
            fs_total: 1000,
        };
        let _dir = run_check_with(stat, 100, false).await;
    }

    #[tokio::test]
    async fn auto_prune_skips_when_containers_used_is_zero() {
        let stat = FsStat {
            fragment_size: 4096,
            user_avail: 100,
            fs_total: 1000,
        };
        let _dir = run_check_with(stat, 0, false).await;
    }
}
