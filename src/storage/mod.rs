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

use crate::controller::actor::Persisted;
use crate::file_transfer::file_system::store::FileStorage;
use crate::file_transfer::interface::file::StoredFile;
use crate::jobs::Queue;
use crate::storage::interface::FileStorageResponse;
use crate::storage::request::{CleanUp, FileStorageId};
use astarte_device_sdk::{Client, prelude::PropAccess};
use edgehog_store::models::job::{Job, job_type::JobType, status::JobStatus};
use eyre::{Context, eyre};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::{io::AsyncWriteExt, sync::Notify};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument};

pub(crate) mod interface;
pub(crate) mod request;

pub struct Receiver<C> {
    queue: Queue,
    notify: Arc<Notify>,
    device: C,
}

impl<C> Receiver<C> {
    pub fn new(queue: Queue, notify: Arc<Notify>, device: C) -> Self {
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
    type Msg = interface::StorageRequest;

    fn task() -> &'static str {
        "storage"
    }

    async fn init(&mut self) -> eyre::Result<()> {
        Ok(())
    }

    fn queue(&self) -> &crate::jobs::Queue {
        &self.queue
    }

    fn workers(&self) -> &tokio::sync::Notify {
        &self.notify
    }

    async fn validate_job(&mut self, msg: &Self::Msg) -> eyre::Result<Job> {
        match msg {
            interface::StorageRequest::Delete(delete_file) => {
                let delete = request::Delete::try_from(delete_file)?;

                info!("file delete received");

                Job::try_from(delete)
            }
            interface::StorageRequest::Move(move_file) => {
                let mv = request::Move::try_from(move_file)?;

                info!("file move received");

                Job::try_from(mv)
            }
        }
    }

    async fn fail_job(&mut self, msg: &Self::Msg, report: eyre::Report) {
        let (id, ty) = msg.resp_id();

        let send = FileStorageResponse::validation_error(id, ty, report)
            .send(&mut self.device)
            .await;

        if let Err(error) = send {
            error!(%error, "response send error");
        }
    }

    async fn handle_backpressure(&mut self, msg: &Self::Msg) {
        let (id, ty) = msg.resp_id();

        let send = FileStorageResponse::busy_error(id, ty)
            .send(&mut self.device)
            .await;

        if let Err(error) = send {
            error!(%error, "response send error");
        }
    }
}

/// Task that handles scheduled task and requested task for the storage
pub struct StorageTask<C> {
    storage: FileStorage<()>,
    queue: Queue,
    notify: Arc<Notify>,
    device: C,
}

impl<C> StorageTask<C> {
    pub(crate) fn new(storage_dir: PathBuf, queue: Queue, notify: Arc<Notify>, device: C) -> Self {
        Self {
            storage: FileStorage::new(storage_dir),
            queue,
            notify,
            device,
        }
    }

    #[instrument(skip_all)]
    pub(crate) async fn run(
        mut self,
        ready: tokio::sync::oneshot::Sender<()>,
        cancel: CancellationToken,
    ) -> eyre::Result<()>
    where
        C: Client + PropAccess + Send + Sync + 'static,
    {
        self.jobs(&cancel).await?;

        let _ = ready.send(());

        while self.wait_next(&cancel).await? {
            self.jobs(&cancel).await?;
        }

        Ok(())
    }

    #[instrument(skip_all)]
    async fn wait_next(&self, cancel: &CancellationToken) -> eyre::Result<bool> {
        debug!("waiting for next job");

        if cancel.is_cancelled() {
            return Ok(false);
        }

        if self
            .queue
            .contains_unscheduled(JobType::FileStorage)
            .await?
        {
            return Ok(true);
        }

        if let Some(timestamp) = self.queue.next_schedule(JobType::FileStorage).await? {
            let Some(instant) = timestamp.wait_until()? else {
                return Ok(true);
            };

            let sleep = tokio::time::sleep_until(instant.into());

            tokio::select! {
                () = sleep => {
                    Ok(true)
                }
                () = self.notify.notified() => {
                    Ok(true)
                }
                () = cancel.cancelled() => {
                    Ok(false)
                }
            }
        } else {
            debug!("no queued job");

            Ok(cancel
                .run_until_cancelled(self.notify.notified())
                .await
                .is_some())
        }
    }

    #[instrument(skip_all)]
    async fn jobs(&mut self, cancel: &CancellationToken) -> eyre::Result<()>
    where
        C: Client + PropAccess + Send + Sync + 'static,
    {
        while !cancel.is_cancelled()
            && let Some(job) = self
                .queue
                .next_unscheduled_job(JobType::FileStorage)
                .await?
        {
            if let Err(error) = self.handle(job).await {
                error!(error = format!("{error:#}"), "couldn't handle storage job");
            }
        }

        while !cancel.is_cancelled()
            && let Some(job) = self.queue.next_scheduled_job(JobType::FileStorage).await?
        {
            if let Err(error) = self.cleanup(CleanUp::try_from(&job)?).await {
                error!(%error,"couldn't handle storage job");
            }
        }

        Ok(())
    }

    async fn handle(&mut self, job: Job) -> eyre::Result<()>
    where
        C: Client + PropAccess + Send + Sync + 'static,
    {
        let job = request::StorageJob::try_from(&job)?;
        let store = job.id();

        let result = match job {
            request::StorageJob::Delete(delete) => self.delete(delete).await,
            request::StorageJob::Move(mv) => self.move_file(mv).await,
        };

        match result {
            Ok(()) => self.job_done(store).await,
            Err(error) => {
                error!(
                    error = format!("{error:#}"),
                    "couldn't perform requested storage operation"
                );

                self.job_error(store, error).await
            }
        }
    }

    #[instrument(skip_all, fields(id = %job.id, source = %job.source, destination = %job.destination, stage = ?job.stage))]
    async fn move_file(&mut self, mut job: request::Move) -> eyre::Result<()>
    where
        C: Client + PropAccess + Send + Sync + 'static,
    {
        let src_dir = self.storage.dir_path(&job.source);

        if job.stage == request::MoveStage::Copy {
            let src_stored = StoredFile::fetch(&self.device, &job.source.to_string())
                .await
                .wrap_err("couldn't fetch source file properties")?;

            let dst_path = StoredFile::fetch_path(&self.device, &job.destination.to_string())
                .await
                .wrap_err("couldn't fetch destination file path")?;

            let raw_src_path = src_stored.path();

            let canonical_src_dir = tokio::fs::canonicalize(&src_dir)
                .await
                .wrap_err("couldn't canonicalize source storage directory")?;
            let canonical_src_path = tokio::fs::canonicalize(raw_src_path)
                .await
                .wrap_err("couldn't canonicalize source path")?;
            let canonical_dst_path = tokio::fs::canonicalize(&dst_path)
                .await
                .wrap_err("couldn't canonicalize destination path")?;

            eyre::ensure!(
                canonical_src_path.starts_with(&canonical_src_dir),
                "source path {} is outside storage directory {}",
                raw_src_path.display(),
                src_dir.display()
            );

            eyre::ensure!(
                canonical_src_path != canonical_dst_path
                    && !canonical_src_path.starts_with(&canonical_dst_path)
                    && !canonical_dst_path.starts_with(&canonical_src_path),
                "source path {} and destination path {} must not be equal or nested",
                raw_src_path.display(),
                dst_path.display()
            );

            let src_type = Self::classify_entry(raw_src_path)
                .await
                .wrap_err("invalid source path")?;
            let dst_type = Self::classify_entry(&dst_path)
                .await
                .wrap_err("invalid destination path")?;

            eyre::ensure!(
                src_type == dst_type,
                "cannot move {src_type} ({}) to {dst_type} ({})",
                raw_src_path.display(),
                dst_path.display()
            );

            match src_type {
                MovedEntryType::File => {
                    Self::cp_file_contents(&canonical_src_path, &canonical_dst_path).await?;
                }
                MovedEntryType::Directory => {
                    Self::clear_dir_contents(&canonical_dst_path).await?;

                    Self::copy_dir_contents(&canonical_src_path, &canonical_dst_path).await?;
                }
            }

            info!("files copied");

            StoredFile::from_parts(job.destination.to_string(), dst_path, src_stored.size())
                .send(&mut self.device)
                .await
                .wrap_err("couldn't send destination file properties to astarte")?;

            job.stage = request::MoveStage::CleanupSource;
            self.queue
                .update_data(
                    &job.id,
                    JobType::FileStorage,
                    StorageJobTag::Move.into(),
                    job.encode_data()?,
                )
                .await
                .wrap_err("couldn't persist move cleanup checkpoint")?;
        }

        match tokio::fs::remove_dir_all(&src_dir).await {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                debug!(path = %src_dir.display(), "source directory already removed");
            }
            Err(err) => {
                return Err(err).wrap_err("couldn't cleanup source dir");
            }
        }

        info!("cleaned up the content");

        StoredFile::try_unset(&job.source, &mut self.device)
            .await
            .wrap_err("couldn't unset source file properties on astarte")?;

        Ok(())
    }

    /// Classifies an on-disk path as a regular file or directory without following symlinks.
    async fn classify_entry(path: &Path) -> eyre::Result<MovedEntryType> {
        let meta = tokio::fs::symlink_metadata(path)
            .await
            .wrap_err_with(|| format!("couldn't inspect path {}", path.display()))?;
        let file_type = meta.file_type();

        if file_type.is_file() {
            Ok(MovedEntryType::File)
        } else if file_type.is_dir() {
            Ok(MovedEntryType::Directory)
        } else {
            Err(eyre!("unsupported file type at {}", path.display()))
        }
    }

    /// Copies `src_path` into `dst_path`, truncating `dst_path` in place while preserving its inode.
    #[instrument(skip_all)]
    async fn cp_file_contents(src_path: &Path, dst_path: &Path) -> eyre::Result<()> {
        let mut src_file = tokio::fs::File::open(src_path)
            .await
            .wrap_err_with(|| format!("couldn't open source file {}", src_path.display()))?;

        let mut dst_file = tokio::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(dst_path)
            .await
            .wrap_err_with(|| format!("couldn't open destination file {}", dst_path.display()))?;

        tokio::io::copy(&mut src_file, &mut dst_file)
            .await
            .wrap_err("couldn't copy source file contents to destination")?;

        dst_file
            .flush()
            .await
            .wrap_err("couldn't flush destination file")?;
        dst_file
            .sync_all()
            .await
            .wrap_err("couldn't sync destination file")?;

        Ok(())
    }

    /// Removes all entries inside `dir` while keeping `dir` itself intact.
    async fn clear_dir_contents(dir: &Path) -> eyre::Result<()> {
        let mut entries = tokio::fs::read_dir(dir)
            .await
            .wrap_err_with(|| format!("couldn't read destination directory {}", dir.display()))?;

        while let Some(entry) = entries
            .next_entry()
            .await
            .wrap_err("couldn't read destination directory entry")?
        {
            let path = entry.path();
            let file_type = entry
                .file_type()
                .await
                .wrap_err_with(|| format!("couldn't read file type for {}", path.display()))?;

            if file_type.is_dir() {
                tokio::fs::remove_dir_all(&path)
                    .await
                    .wrap_err_with(|| format!("couldn't remove directory {}", path.display()))?;
            } else {
                tokio::fs::remove_file(&path)
                    .await
                    .wrap_err_with(|| format!("couldn't remove file {}", path.display()))?;
            }
        }

        Ok(())
    }

    /// Recursively copies all entries inside `src_dir` into `dst_dir`.
    async fn copy_dir_contents(src_dir: &Path, dst_dir: &Path) -> eyre::Result<()> {
        let mut stack = vec![(src_dir.to_path_buf(), dst_dir.to_path_buf())];

        while let Some((cur_src, cur_dst)) = stack.pop() {
            let mut entries = tokio::fs::read_dir(&cur_src).await.wrap_err_with(|| {
                format!("couldn't read source directory {}", cur_src.display())
            })?;

            while let Some(entry) = entries
                .next_entry()
                .await
                .wrap_err("couldn't read source directory entry")?
            {
                let src_entry = entry.path();
                let dst_entry = cur_dst.join(entry.file_name());
                let file_type = entry.file_type().await.wrap_err_with(|| {
                    format!("couldn't read file type for {}", src_entry.display())
                })?;

                if file_type.is_dir() {
                    tokio::fs::create_dir(&dst_entry).await.wrap_err_with(|| {
                        format!("couldn't create directory {}", dst_entry.display())
                    })?;
                    stack.push((src_entry, dst_entry));
                } else if file_type.is_file() {
                    tokio::fs::copy(&src_entry, &dst_entry)
                        .await
                        .wrap_err_with(|| {
                            format!(
                                "couldn't copy {} to {}",
                                src_entry.display(),
                                dst_entry.display()
                            )
                        })?;
                } else if file_type.is_symlink() {
                    Self::copy_symlink(&src_entry, &dst_entry).await?;
                } else {
                    eyre::bail!("unsupported file type at {}", src_entry.display());
                }
            }
        }

        Ok(())
    }

    async fn copy_symlink(src: &Path, dst: &Path) -> eyre::Result<()> {
        let target = tokio::fs::read_link(src)
            .await
            .wrap_err_with(|| format!("couldn't read symlink {}", src.display()))?;

        #[cfg(unix)]
        tokio::fs::symlink(&target, dst).await.wrap_err_with(|| {
            format!(
                "couldn't create symlink {} -> {}",
                dst.display(),
                target.display()
            )
        })?;

        #[cfg(windows)]
        {
            let is_dir = tokio::fs::metadata(src)
                .await
                .map(|meta| meta.is_dir())
                .unwrap_or(false);
            if is_dir {
                tokio::fs::symlink_dir(&target, dst).await
            } else {
                tokio::fs::symlink_file(&target, dst).await
            }
            .wrap_err_with(|| {
                format!(
                    "couldn't create symlink {} -> {}",
                    dst.display(),
                    target.display()
                )
            })?;
        }

        #[cfg(not(any(unix, windows)))]
        eyre::bail!(
            "symlinks are not supported on this platform (at {})",
            src.display()
        );

        Ok(())
    }

    async fn cleanup(&mut self, job: CleanUp<'_>) -> eyre::Result<()>
    where
        C: Client + Send + Sync + 'static,
    {
        Self::inner_delete(job.file_path, false).await?;

        StoredFile::unset(job.id, &mut self.device).await;

        // Just delete the job since we don't need to do anything for completion
        self.queue
            .delete(&job.id, JobType::FileStorage, StorageJobTag::CleanUp.into())
            .await?;

        Ok(())
    }

    async fn delete(&mut self, job: request::Delete) -> eyre::Result<()>
    where
        C: Client + Send + Sync + 'static,
    {
        let dir_path = self.storage.dir_path(&job.file_id);

        Self::inner_delete(dir_path, job.force).await?;

        StoredFile::unset(job.file_id, &mut self.device).await;

        Ok(())
    }

    async fn inner_delete(file_path: impl AsRef<Path>, _force: bool) -> eyre::Result<()> {
        let file_path = file_path.as_ref();

        if file_path.is_dir() {
            tokio::fs::remove_dir_all(&file_path)
                .await
                .wrap_err("couldn't remove directory")?;
        } else {
            tokio::fs::remove_file(&file_path)
                .await
                .wrap_err("couldn't remove file")?;
        }

        Ok(())
    }

    #[instrument(skip(self))]
    async fn job_done(&mut self, store: FileStorageId) -> eyre::Result<()>
    where
        C: Client + Send + Sync + 'static,
    {
        let tag = StorageJobTag::from(store.ty);

        info!("job success");

        FileStorageResponse::success(store.clone())
            .send(&mut self.device)
            .await
            .wrap_err("couldn't send response to astarte")?;

        self.queue
            .update(&store.id, JobType::FileStorage, tag.into(), JobStatus::Done)
            .await
            .wrap_err("couldn't update job status")?;

        self.queue
            .delete(&store.id, JobType::FileStorage, tag.into())
            .await
            .wrap_err("couldn't clean up job")?;

        Ok(())
    }

    async fn job_error(&mut self, store: FileStorageId, error: eyre::Report) -> eyre::Result<()>
    where
        C: Client + Send + Sync + 'static,
    {
        let tag = StorageJobTag::from(store.ty);
        self.queue
            .update(
                &store.id,
                JobType::FileStorage,
                tag.into(),
                JobStatus::Error,
            )
            .await
            .wrap_err("couldn't update job status")?;

        error!("job error");

        FileStorageResponse::runtime_error(store.clone(), error)
            .send(&mut self.device)
            .await
            .wrap_err("couldn't send response to astarte")?;

        self.queue
            .delete(&store.id, JobType::FileStorage, tag.into())
            .await
            .wrap_err("couldn't clean up job")?;

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StorageJobTag {
    CleanUp = 0,
    Delete = 1,
    Move = 2,
}

impl From<StorageJobTag> for i32 {
    fn from(value: StorageJobTag) -> Self {
        value as i32
    }
}

impl TryFrom<i32> for StorageJobTag {
    type Error = eyre::Report;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(StorageJobTag::CleanUp),
            1 => Ok(StorageJobTag::Delete),
            2 => Ok(StorageJobTag::Move),
            _ => Err(eyre!("unrecognize file transfer job tag {value}")),
        }
    }
}

/// Entry type of a moved storage target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MovedEntryType {
    File,
    Directory,
}

impl Display for MovedEntryType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MovedEntryType::File => write!(f, "File"),
            MovedEntryType::Directory => write!(f, "Directory"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        config::storage::StoreDirs,
        file_transfer::file_system::WriteHandle,
        storage::{interface::ActionType, request::Delete},
        tests::with_insta,
    };
    use astarte_device_sdk::{
        AstarteData, aggregate::AstarteObject, pairing::api::PairingApi, store::SqliteStore,
        transport::mqtt::Mqtt,
    };
    use astarte_device_sdk_mock::MockDeviceClient;
    use edgehog_store::db::Handle;
    use mockall::predicate;
    use rstest::{Context, rstest};
    use tempfile::TempDir;
    use tokio::{fs::OpenOptions, io::AsyncWriteExt};
    use uuid::Uuid;

    use super::*;

    #[rstest]
    #[case(StorageJobTag::CleanUp)]
    #[case(StorageJobTag::Delete)]
    #[case(StorageJobTag::Move)]
    fn job_tag_roundtrip(#[context] ctx: Context, #[case] value: StorageJobTag) {
        let buf = i32::from(value);

        let res = StorageJobTag::try_from(buf).unwrap();

        assert_eq!(res, value);

        with_insta!({
            let name = format!("{}_{}", ctx.name, ctx.case.unwrap());

            insta::assert_snapshot!(name, format!("{value:?} = {}", buf));
        });
    }

    async fn mk_storage<C>(dir: impl AsRef<Path>, device: C) -> StorageTask<C> {
        let store_dir = StoreDirs::new(dir.as_ref().to_path_buf())
            .create()
            .await
            .expect("couln't create storage dirs");

        let db_file = store_dir
            .state_db()
            .await
            .expect("couldn't create state db");
        let storage_dir = store_dir
            .file_store(None)
            .await
            .expect("couldn't create storage dir");

        let queue = Queue::new(Handle::open(db_file).await.unwrap());
        let notify = Arc::new(Notify::new());

        StorageTask::new(storage_dir, queue, notify, device)
    }

    #[tokio::test]
    async fn test_delete_job() {
        let dir = TempDir::with_prefix("delete_job").unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let request_id = Uuid::new_v4();
        let file_id = Uuid::new_v4();

        device
            .expect_unset_property()
            .times(2)
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.File"),
                predicate::function(move |path: &str| path.starts_with(&format!("/{}", file_id))),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_send_object()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.Response"),
                predicate::eq("/request"),
                predicate::function(move |obj: &AstarteObject| {
                    let id_ok = obj.get("id") == Some(&AstarteData::String(request_id.to_string()));
                    let code_ok = obj.get("code") == Some(&AstarteData::Integer(0));
                    let type_ok = obj.get("type")
                        == Some(&AstarteData::String(ActionType::Delete.to_string()));

                    id_ok && code_ok && type_ok
                }),
            )
            .returning(|_, _, _| Ok(()));

        let mut storage = mk_storage(dir.path(), device).await;

        let store_dir = dir.path().join("file-store");
        let file_dir = store_dir.join(file_id.to_string());
        let file_path = file_dir.join(WriteHandle::DEFAULT_FILE_NAME);
        tokio::fs::create_dir_all(file_dir).await.unwrap();
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&file_path)
            .await
            .unwrap();

        file.write_all(b"ciaociaociao").await.unwrap();
        file.flush().await.unwrap();
        drop(file);

        let mut delete = Job::try_from(Delete {
            id: request_id,
            file_id,
            force: false,
        })
        .unwrap();
        // NOTE status needs to be in progress for the job to be handled
        delete.status = JobStatus::InProgress;

        storage.handle(delete).await.unwrap();

        assert!(!tokio::fs::try_exists(file_path).await.unwrap());
    }

    #[tokio::test]
    async fn test_move_job() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let dir = TempDir::with_prefix("move_job").unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = mockall::Sequence::new();

        let request_id = Uuid::new_v4();
        let src_id = Uuid::new_v4();
        let dst_id = Uuid::new_v4();

        let store_dir = dir.path().join("file-store");
        let src_dir = store_dir.join(src_id.to_string());
        let src_file = src_dir.join("new.txt");
        let dst_dir = store_dir.join(dst_id.to_string());
        let dst_file = dst_dir.join("existing.txt");

        let src_file_str = src_file.to_string_lossy().to_string();
        let dst_file_str = dst_file.to_string_lossy().to_string();
        let dst_file_prop_str = dst_file_str.clone();
        let size = 12i64;

        device
            .expect_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/pathOnDevice")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::String(src_file_str.clone()))));

        device
            .expect_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/sizeBytes")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::LongInteger(size))));

        device
            .expect_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/pathOnDevice")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::String(dst_file_prop_str.clone()))));

        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/pathOnDevice")),
                predicate::eq(AstarteData::String(dst_file_str)),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/sizeBytes")),
                predicate::eq(AstarteData::LongInteger(size)),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/pathOnDevice")),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/sizeBytes")),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_send_object()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.Response"),
                predicate::eq("/request"),
                predicate::function(move |obj: &AstarteObject| {
                    obj.get("id") == Some(&AstarteData::String(request_id.to_string()))
                        && obj.get("code") == Some(&AstarteData::Integer(0))
                        && obj.get("type")
                            == Some(&AstarteData::String(ActionType::Move.to_string()))
                }),
            )
            .returning(|_, _, _| Ok(()));

        let mut storage = mk_storage(dir.path(), device).await;

        tokio::fs::create_dir_all(&src_dir).await.unwrap();
        tokio::fs::write(&src_file, b"ciaociaociao").await.unwrap();
        tokio::fs::create_dir_all(&dst_dir).await.unwrap();
        tokio::fs::write(&dst_file, b"much longer previous file content to truncate")
            .await
            .unwrap();

        #[cfg(unix)]
        let dst_ino_before = tokio::fs::metadata(&dst_file).await.unwrap().ino();

        let mv = request::Move {
            id: request_id,
            source: src_id,
            destination: dst_id,
            force: false,
            stage: request::MoveStage::Copy,
        };
        storage.queue.insert(mv).await.unwrap();

        storage.jobs(&CancellationToken::new()).await.unwrap();

        assert!(!tokio::fs::try_exists(&src_dir).await.unwrap());
        assert_eq!(
            tokio::fs::read_to_string(&dst_file).await.unwrap(),
            "ciaociaociao"
        );
        #[cfg(unix)]
        assert_eq!(
            tokio::fs::metadata(&dst_file).await.unwrap().ino(),
            dst_ino_before
        );
        assert!(
            storage
                .queue
                .fetch_job(
                    &request_id,
                    JobType::FileStorage,
                    StorageJobTag::Move.into()
                )
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_move_job_tar_directory() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let dir = TempDir::with_prefix("move_tar_job").unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let request_id = Uuid::new_v4();
        let src_id = Uuid::new_v4();
        let dst_id = Uuid::new_v4();

        let store_dir = dir.path().join("file-store");
        let src_dir = store_dir.join(src_id.to_string());
        let dst_dir = store_dir.join(dst_id.to_string());

        let src_dir_str = src_dir.to_string_lossy().to_string();
        let dst_dir_str = dst_dir.to_string_lossy().to_string();
        let dst_dir_prop_str = dst_dir_str.clone();
        let size = 64i64;

        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/pathOnDevice")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::String(src_dir_str.clone()))));

        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/sizeBytes")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::LongInteger(size))));

        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/pathOnDevice")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::String(dst_dir_prop_str.clone()))));

        device
            .expect_set_property()
            .once()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/pathOnDevice")),
                predicate::eq(AstarteData::String(dst_dir_str)),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/sizeBytes")),
                predicate::eq(AstarteData::LongInteger(size)),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_unset_property()
            .times(2)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::function(move |path: &str| path.starts_with(&format!("/{src_id}"))),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_send_object()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.Response"),
                predicate::eq("/request"),
                predicate::function(move |obj: &AstarteObject| {
                    obj.get("id") == Some(&AstarteData::String(request_id.to_string()))
                        && obj.get("code") == Some(&AstarteData::Integer(0))
                        && obj.get("type")
                            == Some(&AstarteData::String(ActionType::Move.to_string()))
                }),
            )
            .returning(|_, _, _| Ok(()));

        let mut storage = mk_storage(dir.path(), device).await;

        tokio::fs::create_dir_all(src_dir.join("nested"))
            .await
            .unwrap();
        tokio::fs::write(src_dir.join("nested/file.txt"), b"tar content")
            .await
            .unwrap();

        tokio::fs::create_dir_all(dst_dir.join("old_dir"))
            .await
            .unwrap();
        tokio::fs::write(dst_dir.join("stale.txt"), b"old content")
            .await
            .unwrap();
        tokio::fs::write(dst_dir.join("old_dir/old.txt"), b"old nested")
            .await
            .unwrap();

        #[cfg(unix)]
        let dst_ino_before = tokio::fs::metadata(&dst_dir).await.unwrap().ino();

        let mv = request::Move {
            id: request_id,
            source: src_id,
            destination: dst_id,
            force: false,
            stage: request::MoveStage::Copy,
        };
        storage.queue.insert(mv).await.unwrap();

        storage.jobs(&CancellationToken::new()).await.unwrap();

        assert!(!tokio::fs::try_exists(&src_dir).await.unwrap());
        assert!(
            !tokio::fs::try_exists(dst_dir.join("stale.txt"))
                .await
                .unwrap()
        );
        assert!(
            !tokio::fs::try_exists(dst_dir.join("old_dir"))
                .await
                .unwrap()
        );
        assert_eq!(
            tokio::fs::read_to_string(dst_dir.join("nested/file.txt"))
                .await
                .unwrap(),
            "tar content"
        );
        #[cfg(unix)]
        assert_eq!(
            tokio::fs::metadata(&dst_dir).await.unwrap().ino(),
            dst_ino_before
        );
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    #[tokio::test]
    async fn test_move_job_mismatched_types(#[case] file_to_dir: bool) {
        let dir = TempDir::with_prefix("move_mismatch").unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let request_id = Uuid::new_v4();
        let src_id = Uuid::new_v4();
        let dst_id = Uuid::new_v4();

        let store_dir = dir.path().join("file-store");
        let src_dir = store_dir.join(src_id.to_string());
        let dst_dir = store_dir.join(dst_id.to_string());

        let (src_path, dst_path) = if file_to_dir {
            (src_dir.join("file.txt"), dst_dir.clone())
        } else {
            (src_dir.clone(), dst_dir.join("file.txt"))
        };

        let src_path_str = src_path.to_string_lossy().to_string();
        let dst_path_str = dst_path.to_string_lossy().to_string();

        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/pathOnDevice")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::String(src_path_str.clone()))));
        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/sizeBytes")),
            )
            .returning(|_, _| Ok(Some(AstarteData::LongInteger(11))));
        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/pathOnDevice")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::String(dst_path_str.clone()))));
        device.expect_set_property().never();
        device.expect_unset_property().never();
        device
            .expect_send_object()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.Response"),
                predicate::eq("/request"),
                predicate::function(move |obj: &AstarteObject| {
                    let id_ok = obj.get("id") == Some(&AstarteData::String(request_id.to_string()));
                    let code_err =
                        matches!(obj.get("code"), Some(AstarteData::Integer(c)) if *c != 0);
                    let type_ok =
                        obj.get("type") == Some(&AstarteData::String(ActionType::Move.to_string()));
                    let msg_ok = matches!(
                        obj.get("messages"),
                        Some(AstarteData::StringArray(msgs))
                            if msgs.iter().any(|m| m.contains("cannot move"))
                    );

                    id_ok && code_err && type_ok && msg_ok
                }),
            )
            .returning(|_, _, _| Ok(()));

        let mut storage = mk_storage(dir.path(), device).await;

        if file_to_dir {
            tokio::fs::create_dir_all(&src_dir).await.unwrap();
            tokio::fs::write(&src_path, b"new payload").await.unwrap();
            tokio::fs::create_dir_all(&dst_path).await.unwrap();
            tokio::fs::write(dst_path.join("keep.txt"), b"keep")
                .await
                .unwrap();
        } else {
            tokio::fs::create_dir_all(&src_path).await.unwrap();
            tokio::fs::write(src_path.join("src.txt"), b"src")
                .await
                .unwrap();
            tokio::fs::create_dir_all(&dst_dir).await.unwrap();
            tokio::fs::write(&dst_path, b"keep").await.unwrap();
        }

        let mv = request::Move {
            id: request_id,
            source: src_id,
            destination: dst_id,
            force: false,
            stage: request::MoveStage::Copy,
        };
        storage.queue.insert(mv).await.unwrap();

        storage.jobs(&CancellationToken::new()).await.unwrap();

        if file_to_dir {
            assert_eq!(
                tokio::fs::read_to_string(&src_path).await.unwrap(),
                "new payload"
            );
            assert_eq!(
                tokio::fs::read_to_string(dst_path.join("keep.txt"))
                    .await
                    .unwrap(),
                "keep"
            );
        } else {
            assert_eq!(
                tokio::fs::read_to_string(src_path.join("src.txt"))
                    .await
                    .unwrap(),
                "src"
            );
            assert_eq!(tokio::fs::read_to_string(&dst_path).await.unwrap(), "keep");
        }
    }

    #[tokio::test]
    async fn test_move_job_missing_destination() {
        let dir = TempDir::with_prefix("move_missing_dst").unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let request_id = Uuid::new_v4();
        let src_id = Uuid::new_v4();
        let dst_id = Uuid::new_v4();

        let store_dir = dir.path().join("file-store");
        let src_dir = store_dir.join(src_id.to_string());
        let src_file = src_dir.join("file.txt");
        let src_file_str = src_file.to_string_lossy().to_string();

        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/pathOnDevice")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::String(src_file_str.clone()))));
        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/sizeBytes")),
            )
            .returning(|_, _| Ok(Some(AstarteData::LongInteger(7))));
        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/pathOnDevice")),
            )
            .returning(|_, _| Ok(None));
        device.expect_set_property().never();
        device.expect_unset_property().never();
        device
            .expect_send_object()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.Response"),
                predicate::eq("/request"),
                predicate::function(move |obj: &AstarteObject| {
                    let id_ok = obj.get("id") == Some(&AstarteData::String(request_id.to_string()));
                    let code_err =
                        matches!(obj.get("code"), Some(AstarteData::Integer(c)) if *c != 0);
                    let type_ok =
                        obj.get("type") == Some(&AstarteData::String(ActionType::Move.to_string()));

                    id_ok && code_err && type_ok
                }),
            )
            .returning(|_, _, _| Ok(()));

        let mut storage = mk_storage(dir.path(), device).await;

        tokio::fs::create_dir_all(&src_dir).await.unwrap();
        tokio::fs::write(&src_file, b"payload").await.unwrap();

        let mv = request::Move {
            id: request_id,
            source: src_id,
            destination: dst_id,
            force: false,
            stage: request::MoveStage::Copy,
        };
        storage.queue.insert(mv).await.unwrap();

        storage.jobs(&CancellationToken::new()).await.unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&src_file).await.unwrap(),
            "payload"
        );
        assert!(
            storage
                .queue
                .fetch_job(
                    &request_id,
                    JobType::FileStorage,
                    StorageJobTag::Move.into()
                )
                .await
                .is_none()
        );
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    #[tokio::test]
    async fn test_move_job_restart_recovery(#[case] src_dir_exists: bool) {
        let dir = TempDir::with_prefix("move_recovery").unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let request_id = Uuid::new_v4();
        let src_id = Uuid::new_v4();
        let dst_id = Uuid::new_v4();

        let store_dir = dir.path().join("file-store");
        let src_dir = store_dir.join(src_id.to_string());
        let dst_dir = store_dir.join(dst_id.to_string());
        let dst_file = dst_dir.join("test.txt");

        // Destination was already copied and published before crash, so neither property()
        // nor set_property() must be called on restart.
        device.expect_property().never();
        device.expect_set_property().never();
        device
            .expect_unset_property()
            .times(2)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::function(move |path: &str| path.starts_with(&format!("/{src_id}"))),
            )
            .returning(|_, _| Ok(()));
        device
            .expect_send_object()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.Response"),
                predicate::eq("/request"),
                predicate::function(move |obj: &AstarteObject| {
                    obj.get("id") == Some(&AstarteData::String(request_id.to_string()))
                        && obj.get("code") == Some(&AstarteData::Integer(0))
                        && obj.get("type")
                            == Some(&AstarteData::String(ActionType::Move.to_string()))
                }),
            )
            .returning(|_, _, _| Ok(()));

        let mut storage = mk_storage(dir.path(), device).await;

        if src_dir_exists {
            tokio::fs::create_dir_all(&src_dir).await.unwrap();
            tokio::fs::write(src_dir.join("leftover.txt"), b"leftover")
                .await
                .unwrap();
        }
        tokio::fs::create_dir_all(&dst_dir).await.unwrap();
        tokio::fs::write(&dst_file, b"recovered").await.unwrap();

        let mut job = Job::try_from(request::Move {
            id: request_id,
            source: src_id,
            destination: dst_id,
            force: false,
            stage: request::MoveStage::CleanupSource,
        })
        .unwrap();
        job.status = JobStatus::InProgress;
        storage.queue.insert_job(job).await.unwrap();

        storage.queue.init().await.unwrap();
        storage.jobs(&CancellationToken::new()).await.unwrap();

        assert!(!tokio::fs::try_exists(&src_dir).await.unwrap());
        assert_eq!(
            tokio::fs::read_to_string(&dst_file).await.unwrap(),
            "recovered"
        );
        assert!(
            storage
                .queue
                .fetch_job(
                    &request_id,
                    JobType::FileStorage,
                    StorageJobTag::Move.into()
                )
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_move_job_directory_partial_restart_recovery() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let dir = TempDir::with_prefix("move_dir_partial_recovery").unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let request_id = Uuid::new_v4();
        let src_id = Uuid::new_v4();
        let dst_id = Uuid::new_v4();

        let store_dir = dir.path().join("file-store");
        let src_dir = store_dir.join(src_id.to_string());
        let dst_dir = store_dir.join(dst_id.to_string());
        let src_dir_str = src_dir.to_string_lossy().to_string();
        let dst_dir_str = dst_dir.to_string_lossy().to_string();
        let dst_dir_prop_str = dst_dir_str.clone();
        let size = 20i64;

        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/pathOnDevice")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::String(src_dir_str.clone()))));
        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/sizeBytes")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::LongInteger(size))));
        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/pathOnDevice")),
            )
            .returning(move |_, _| Ok(Some(AstarteData::String(dst_dir_prop_str.clone()))));

        device
            .expect_set_property()
            .once()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/pathOnDevice")),
                predicate::eq(AstarteData::String(dst_dir_str)),
            )
            .returning(|_, _, _| Ok(()));
        device
            .expect_set_property()
            .once()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{dst_id}/sizeBytes")),
                predicate::eq(AstarteData::LongInteger(size)),
            )
            .returning(|_, _, _| Ok(()));
        device
            .expect_unset_property()
            .times(2)
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::function(move |path: &str| path.starts_with(&format!("/{src_id}"))),
            )
            .returning(|_, _| Ok(()));
        device
            .expect_send_object()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.Response"),
                predicate::eq("/request"),
                predicate::function(move |obj: &AstarteObject| {
                    obj.get("id") == Some(&AstarteData::String(request_id.to_string()))
                        && obj.get("code") == Some(&AstarteData::Integer(0))
                        && obj.get("type")
                            == Some(&AstarteData::String(ActionType::Move.to_string()))
                }),
            )
            .returning(|_, _, _| Ok(()));

        let mut storage = mk_storage(dir.path(), device).await;

        tokio::fs::create_dir_all(src_dir.join("nested"))
            .await
            .unwrap();
        tokio::fs::write(src_dir.join("root.txt"), b"from src")
            .await
            .unwrap();
        tokio::fs::write(src_dir.join("nested/file.txt"), b"nested src")
            .await
            .unwrap();

        tokio::fs::create_dir_all(&dst_dir).await.unwrap();
        tokio::fs::write(dst_dir.join("partial_stale.txt"), b"stale partial")
            .await
            .unwrap();

        #[cfg(unix)]
        let dst_ino_before = tokio::fs::metadata(&dst_dir).await.unwrap().ino();

        let mut job = Job::try_from(request::Move {
            id: request_id,
            source: src_id,
            destination: dst_id,
            force: false,
            stage: request::MoveStage::Copy,
        })
        .unwrap();
        job.status = JobStatus::InProgress;
        storage.queue.insert_job(job).await.unwrap();

        storage.queue.init().await.unwrap();
        storage.jobs(&CancellationToken::new()).await.unwrap();

        assert!(!tokio::fs::try_exists(&src_dir).await.unwrap());
        assert!(
            !tokio::fs::try_exists(dst_dir.join("partial_stale.txt"))
                .await
                .unwrap()
        );
        assert_eq!(
            tokio::fs::read_to_string(dst_dir.join("root.txt"))
                .await
                .unwrap(),
            "from src"
        );
        assert_eq!(
            tokio::fs::read_to_string(dst_dir.join("nested/file.txt"))
                .await
                .unwrap(),
            "nested src"
        );
        #[cfg(unix)]
        assert_eq!(
            tokio::fs::metadata(&dst_dir).await.unwrap().ino(),
            dst_ino_before
        );
        assert!(
            storage
                .queue
                .fetch_job(
                    &request_id,
                    JobType::FileStorage,
                    StorageJobTag::Move.into()
                )
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_move_job_missing_source() {
        let dir = TempDir::with_prefix("move_missing_source").unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let request_id = Uuid::new_v4();
        let src_id = Uuid::new_v4();
        let dst_id = Uuid::new_v4();

        device
            .expect_property()
            .with(
                predicate::eq(StoredFile::INTERFACE),
                predicate::eq(format!("/{src_id}/pathOnDevice")),
            )
            .returning(|_, _| Ok(None));

        device
            .expect_send_object()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.storage.Response"),
                predicate::eq("/request"),
                predicate::function(move |obj: &AstarteObject| {
                    let id_ok = obj.get("id") == Some(&AstarteData::String(request_id.to_string()));
                    let code_err =
                        matches!(obj.get("code"), Some(AstarteData::Integer(c)) if *c != 0);
                    let type_ok =
                        obj.get("type") == Some(&AstarteData::String(ActionType::Move.to_string()));

                    id_ok && code_err && type_ok
                }),
            )
            .returning(|_, _, _| Ok(()));

        let mut storage = mk_storage(dir.path(), device).await;

        let mv = request::Move {
            id: request_id,
            source: src_id,
            destination: dst_id,
            force: false,
            stage: request::MoveStage::Copy,
        };
        storage.queue.insert(mv).await.unwrap();

        storage.jobs(&CancellationToken::new()).await.unwrap();

        assert!(
            storage
                .queue
                .fetch_job(
                    &request_id,
                    JobType::FileStorage,
                    StorageJobTag::Move.into()
                )
                .await
                .is_none()
        );
    }
}
