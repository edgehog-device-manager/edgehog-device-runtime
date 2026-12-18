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

use std::fmt::Display;
use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};

use astarte_device_sdk::astarte_device_error::{Error, WrapError};
use edgehog_store::models::containers::secret::Secret;
use edgehog_store::models::containers::secret_ref::{SecretRef, SecretRefStatus};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tracing::{debug, error, instrument};
use uuid::Uuid;

use crate::properties::secret_ref::SecretRefStatus as PropertyStatus;
use crate::properties::{AvailableProp, Client, secret_ref::AvailableSecretRef};

use super::{Context, Create, Resource, ResourceError, Result, State};

const RESOURCE_NAME: &str = "secret_ref";

#[derive(Debug, Clone, Copy, PartialEq)]
enum SecretRefError {
    Io,
    #[cfg(unix)]
    Join,
}

impl Display for SecretRefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretRefError::Io => write!(f, "I/O operation failed"),
            #[cfg(unix)]
            SecretRefError::Join => write!(f, "couldn't join task"),
        }
    }
}

/// Resource representing a secret mounted into a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SecretRefResource {
    pub(crate) secret_ref: SecretRef<'static>,
    pub(crate) secret: Secret<'static>,
    recreate: bool,
}

impl SecretRefResource {
    pub(crate) fn new(secret_ref: SecretRef<'static>, secret: Secret<'static>) -> Self {
        Self {
            secret_ref,
            secret,
            recreate: false,
        }
    }

    // TODO: use the StoreDir here
    pub(crate) fn secret_ref_dir(store_dir: &Path) -> PathBuf {
        let mut dir = store_dir.join("containers");
        dir.push("secrets");
        dir
    }

    pub(crate) fn file_path(store_dir: &Path, id: Uuid) -> PathBuf {
        Self::secret_ref_dir(store_dir).join(id.to_string())
    }

    pub(crate) fn target_path(&self) -> String {
        format!("/run/secrets/{}", self.secret_ref.target)
    }

    pub(crate) async fn to_container_bind<D>(&self, ctx: &Context<'_, D>) -> Result<String> {
        let id = self.secret_ref.id.0;
        let file_path = Self::file_path(ctx.store_dir, id);

        // The container runtime requires absolute paths.
        let path_on_device = tokio::fs::canonicalize(&file_path)
            .await
            .map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    error!(%id, path = %file_path.display(), "secret ref file doesn't exist");

                    ResourceError::Missing {
                        id,
                        resource: RESOURCE_NAME,
                    }
                } else {
                    error!(%error, %id, path = %file_path.display(), "couldn't canonicalize secret ref path");

                    ResourceError::Invalid {
                        id,
                        resource: RESOURCE_NAME,
                        ctx: "couldn't canonicalize secret ref path",
                    }
                }
            })?;

        let path_on_device = path_on_device
            .to_str()
            .ok_or_else(|| ResourceError::Invalid {
                id,
                resource: RESOURCE_NAME,
                ctx: "path is not UTF-8",
            })?;

        Ok(format!(
            "{path_on_device}:{}:ro,rprivate,Z",
            self.target_path()
        ))
    }

    fn secret_content(&self) -> Result<&[u8]> {
        self.secret
            .content
            .as_deref()
            .ok_or(ResourceError::Invalid {
                id: self.secret_ref.id.0,
                resource: RESOURCE_NAME,
                ctx: "missing secret content",
            })
    }

    #[cfg(unix)]
    fn mode(&self) -> u32 {
        match self.secret_ref.mode {
            Some(mode) => mode.0 & 0o555,
            None => 0o444,
        }
    }

    async fn ensure_secret_ref_dir(dir: &Path) -> io::Result<()> {
        cfg_if::cfg_if! {
            if #[cfg(unix)] {
                use std::fs::Permissions;
                use std::os::unix::fs::PermissionsExt;

                tokio::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .await?;

                tokio::fs::set_permissions(dir, Permissions::from_mode(0o700)).await?;
            } else {
                tokio::fs::create_dir_all(dir).await?;
            }
        }

        Ok(())
    }

    async fn is_file_up_to_date(&self, path: &Path, metadata: &Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            if (metadata.mode() & 0o7777) != self.mode()
                || self
                    .secret_ref
                    .uid
                    .is_some_and(|uid| metadata.uid() != uid.0)
                || self
                    .secret_ref
                    .gid
                    .is_some_and(|gid| metadata.gid() != gid.0)
            {
                return false;
            }
        }

        #[cfg(not(unix))]
        let _ = metadata;

        let Some(content) = self.secret.content.as_deref() else {
            return false;
        };

        tokio::fs::read(path)
            .await
            .is_ok_and(|bytes| bytes.as_slice() == content)
    }

    async fn configure_ref_file(
        &self,
        file: File,
    ) -> std::result::Result<(), Error<SecretRefError>> {
        cfg_if::cfg_if! {
            if #[cfg(unix)] {
                use std::fs::Permissions;
                use std::os::unix::fs::PermissionsExt;

                let file = file.into_std().await;

                let uid = self.secret_ref.uid.map(|uid| uid.0);
                let gid = self.secret_ref.gid.map(|gid| gid.0);
                let perms = Permissions::from_mode(self.mode());

                tokio::task::spawn_blocking(move || {
                    if uid.is_some() || gid.is_some() {
                        std::os::unix::fs::fchown(&file, uid, gid)
                            .wrap_err_msg(SecretRefError::Io, "change ownership")?;
                    }

                    file.set_permissions(perms)
                        .wrap_err_msg(SecretRefError::Io, "set permissions")?;

                    file.sync_all()
                        .wrap_err_msg(SecretRefError::Io, "fsync the file")
                })
                .await
                .wrap_err(SecretRefError::Join)??;
            } else {
                let metadata = file
                    .metadata()
                    .await
                    .wrap_err_msg(SecretRefError::Io, "file metadata")?;

                let mut perms = metadata.permissions();
                perms.set_readonly(true);

                file.set_permissions(perms)
                    .await
                    .wrap_err_msg(SecretRefError::Io, "set permissions")?;

                file.sync_all()
                    .await
                    .wrap_err_msg(SecretRefError::Io, "fsync the file")?;
            }
        }

        Ok(())
    }

    async fn populate_and_configure_file(
        &self,
        mut file: File,
        content: &[u8],
    ) -> std::result::Result<(), Error<SecretRefError>> {
        file.write_all(content)
            .await
            .wrap_err_msg(SecretRefError::Io, "to write")?;

        file.flush()
            .await
            .wrap_err_msg(SecretRefError::Io, "to flush")?;

        file.sync_all()
            .await
            .wrap_err_msg(SecretRefError::Io, "sync all")?;

        self.configure_ref_file(file).await?;

        Ok(())
    }

    async fn write_and_configure_file(
        &self,
        path: &Path,
        content: &[u8],
    ) -> std::result::Result<(), Error<SecretRefError>> {
        let mut opt = tokio::fs::OpenOptions::new();

        #[cfg(unix)]
        opt.mode(0o600);

        let file = opt
            .write(true)
            .create_new(true)
            .open(path)
            .await
            .wrap_err_msg(SecretRefError::Io, "open file")?;

        if let Err(err) = self.populate_and_configure_file(file, content).await {
            if let Err(rm_err) = tokio::fs::remove_file(path).await
                && rm_err.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(
                    %rm_err,
                    path = %path.display(),
                    "couldn't remove partially created secret ref file"
                );
            }

            return Err(err);
        }

        Ok(())
    }
}

impl<D> Resource<D> for SecretRefResource
where
    D: Client + Send + Sync + 'static,
{
    async fn publish(ctx: &mut Context<'_, D>) -> Result<()> {
        AvailableSecretRef::new(&ctx.id)
            .send_status(ctx.device, PropertyStatus::Received)
            .await?;

        ctx.store
            .update_secret_ref_status(ctx.id, SecretRefStatus::Published)
            .await?;

        if let Err(error) = Self::fetch(ctx).await {
            Self::on_error(ctx, &error).await;
            return Err(error);
        }

        Ok(())
    }

    async fn is_missing(ctx: &Context<'_, D>) -> Result<bool> {
        ctx.store
            .is_secret_ref_missing(ctx.id)
            .await
            .map_err(Into::into)
    }

    async fn delete_store(ctx: &mut Context<'_, D>) -> Result<()> {
        ctx.store
            .delete_secret_ref(ctx.id)
            .await
            .map_err(Into::into)
    }

    async fn unset(ctx: &mut Context<'_, D>) -> Result<()> {
        AvailableSecretRef::new(&ctx.id).unset(ctx.device).await?;

        let path = Self::file_path(ctx.store_dir, ctx.id);
        if let Err(err) = tokio::fs::remove_file(&path).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%err, ?path, "failed to delete secret ref file");
        }

        Self::delete_store(ctx).await
    }
}

impl<D> Create<D> for SecretRefResource
where
    D: Client + Send + Sync + 'static,
{
    const RESOURCE_NAME: &str = "secret_ref";

    #[instrument(skip_all, fields(id = %ctx.id))]
    async fn fetch(ctx: &mut Context<'_, D>) -> Result<Option<(State, Self)>> {
        let Some(secret_ref) = ctx.store.find_secret_ref(ctx.id).await? else {
            return Ok(None);
        };

        let Some(secret) = ctx.store.find_secret(secret_ref.secret_id.0).await? else {
            debug!(secret_id = %secret_ref.secret_id.0, "associated secret is missing");

            return Ok(None);
        };

        if secret.content.is_none() {
            error!(secret_id = %secret_ref.secret_id.0, "associated secret content is missing");

            return Err(ResourceError::Invalid {
                id: ctx.id,
                resource: RESOURCE_NAME,
                ctx: "missing secret content",
            });
        }

        let path = Self::file_path(ctx.store_dir, ctx.id);

        let mut this = SecretRefResource::new(secret_ref, secret);

        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                debug!("secret ref file doesn't exists");

                AvailableSecretRef::new(&ctx.id)
                    .send_status(ctx.device, PropertyStatus::Missing)
                    .await?;

                return Ok(Some((State::Missing, this)));
            }
            Err(error) => {
                error!(%error, "couldn't inspect secret ref file");

                return Err(ResourceError::Invalid {
                    id: ctx.id,
                    resource: RESOURCE_NAME,
                    ctx: "couldn't inspect secret ref file",
                });
            }
        };

        if !metadata.file_type().is_file() {
            error!(path = %path.display(), "secret ref path is not a regular file");

            return Err(ResourceError::Invalid {
                id: ctx.id,
                resource: RESOURCE_NAME,
                ctx: "secret ref path is not a regular file",
            });
        }

        if !this.is_file_up_to_date(&path, &metadata).await {
            debug!("secret ref file content or metadata differs, marking recreatable");

            this.recreate = true;

            AvailableSecretRef::new(&ctx.id)
                .send_status(ctx.device, PropertyStatus::Missing)
                .await?;

            return Ok(Some((State::Recreatable, this)));
        }

        AvailableSecretRef::new(&ctx.id)
            .send_status(ctx.device, PropertyStatus::Available)
            .await?;

        Ok(Some((State::Existing, this)))
    }

    #[instrument(skip_all)]
    async fn on_error(ctx: &mut Context<'_, D>, error: &(dyn std::error::Error + Send + Sync)) {
        error!(%error, "secret ref error");

        if let Err(error) = AvailableSecretRef::new(&ctx.id)
            .send_status(ctx.device, PropertyStatus::Error)
            .await
        {
            error!(%error,"couldn't set secret ref status");
        }
    }

    #[instrument(skip_all, fields(id = %ctx.id))]
    async fn create(&mut self, ctx: &mut Context<'_, D>) -> Result<()> {
        let dir = Self::secret_ref_dir(ctx.store_dir);

        Self::ensure_secret_ref_dir(&dir).await.map_err(|error| {
            error!(%error, path = %dir.display(), "couldn't create secret_ref directory");

            ResourceError::Invalid {
                id: ctx.id,
                resource: RESOURCE_NAME,
                ctx: "couldn't create secret_ref directory",
            }
        })?;

        let path = Self::file_path(ctx.store_dir, self.secret_ref.id.0);

        if self.recreate {
            self.recreate = false;

            if let Err(err) = tokio::fs::remove_file(&path).await
                && err.kind() != io::ErrorKind::NotFound
            {
                error!(%err, path = %path.display(), "couldn't remove stale secret ref file");

                return Err(ResourceError::Invalid {
                    id: ctx.id,
                    resource: RESOURCE_NAME,
                    ctx: "couldn't remove stale secret ref file",
                });
            }
        }

        let content = self.secret_content()?;

        self.write_and_configure_file(&path, content)
            .await
            .map_err(|error| {
                error!(%error, "couldn't write the secret_ref");

                ResourceError::Invalid {
                    id: ctx.id,
                    resource: RESOURCE_NAME,
                    ctx: "couldn't write secret ref file",
                }
            })?;

        AvailableSecretRef::new(&ctx.id)
            .send_status(ctx.device, PropertyStatus::Available)
            .await?;

        Ok(())
    }

    #[instrument(skip_all, fields(id = %ctx.id))]
    async fn delete(&mut self, ctx: &mut Context<'_, D>) -> Result<()> {
        let path = Self::file_path(ctx.store_dir, ctx.id);
        if let Err(err) = tokio::fs::remove_file(&path).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%err, ?path, "failed to delete secret ref file");
            return Err(ResourceError::Invalid {
                id: ctx.id,
                resource: RESOURCE_NAME,
                ctx: "couldn't delete secret ref file",
            });
        }

        Ok(())
    }

    async fn remove(mut ctx: Context<'_, D>) -> Result<()> {
        match Self::fetch(&mut ctx).await {
            Ok(Some((state, mut resource))) => match state {
                State::Missing => {
                    debug!(%state, "resource already missing");
                }
                State::Existing | State::Recreatable => {
                    debug!(%state, "resource found, deleting it");

                    let res = resource.delete(&mut ctx).await;
                    Self::handle_error(&mut ctx, res).await?;
                }
            },
            Ok(None) => {
                if ctx.store.check_secret_ref_exists(ctx.id).await? {
                    debug!("secret ref has missing secret, skipping file removal");

                    return Ok(());
                }

                let id = ctx.id;
                return Self::handle_error(
                    &mut ctx,
                    Err(ResourceError::Missing {
                        id,
                        resource: <Self as Create<D>>::RESOURCE_NAME,
                    }),
                )
                .await;
            }
            Err(error) => return Self::handle_error(&mut ctx, Err(error)).await,
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::pairing::api::PairingApi;
    use astarte_device_sdk::store::SqliteStore;
    use astarte_device_sdk::transport::mqtt::Mqtt;
    use astarte_device_sdk_mock::MockDeviceClient;
    use edgehog_store::db;
    use mockall::Sequence;
    use tempfile::TempDir;
    use uuid::Uuid;

    use crate::Docker;
    use crate::properties::secret_ref::tests::{
        expect_available_secret_ref_send_status, expect_available_secret_ref_unset,
    };
    use crate::requests::secret::tests::create_secret_req;
    use crate::requests::secret_ref::tests::create_secret_ref_req;
    use crate::service::image_policy::ImagePolicyService;
    use crate::store::StateStore;
    use crate::store::secret::tests::secret_to_store;
    use crate::store::secret_ref::tests::{insert_test_container, secret_ref_to_store};

    use super::*;

    struct TestFixture {
        tempdir: TempDir,
        client: Docker,
        device: MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        store: StateStore,
        policies: ImagePolicyService,
        secret_ref_id: Uuid,
        secret_content: Vec<u8>,
    }

    async fn setup_test_fixture() -> TestFixture {
        let tempdir = TempDir::new().unwrap();

        let client = Docker::connect().await.unwrap();
        let device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let store = StateStore::new(handle.clone());

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        insert_test_container(&handle, container_id).await;

        let secret = create_secret_req(deployment_id);
        let secret_id = secret.id.0;
        let secret_content = secret.content.clone();
        store.create_secret(secret).await.unwrap();

        let mut secret_ref = create_secret_ref_req(container_id, deployment_id, secret_id);
        secret_ref.uid = None;
        secret_ref.gid = None;
        let secret_ref_id = secret_ref.id.0;
        store.create_secret_ref(secret_ref).await.unwrap();

        TestFixture {
            tempdir,
            client,
            device,
            store,
            policies: ImagePolicyService::default(),
            secret_ref_id,
            secret_content,
        }
    }

    #[tokio::test]
    async fn should_publish_missing_when_file_not_found() {
        let mut fixture = setup_test_fixture().await;
        let mut seq = Sequence::new();

        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Received,
        );
        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Missing,
        );

        let mut ctx = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        SecretRefResource::publish(&mut ctx).await.unwrap();
    }

    #[tokio::test]
    async fn should_publish_available_when_file_matches() {
        let mut fixture = setup_test_fixture().await;
        let mut seq = Sequence::new();

        // Pre-create the secret-ref file with matching content and permissions
        let file_dir = SecretRefResource::secret_ref_dir(fixture.tempdir.path());
        tokio::fs::create_dir_all(&file_dir).await.unwrap();
        let file_path = SecretRefResource::file_path(fixture.tempdir.path(), fixture.secret_ref_id);
        tokio::fs::write(&file_path, &fixture.secret_content)
            .await
            .unwrap();
        #[cfg(unix)]
        {
            use std::fs::Permissions;
            use std::os::unix::fs::PermissionsExt;

            tokio::fs::set_permissions(&file_path, Permissions::from_mode(0o444))
                .await
                .unwrap();
        }

        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Received,
        );
        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Available,
        );

        let mut ctx = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        SecretRefResource::publish(&mut ctx).await.unwrap();
    }

    #[tokio::test]
    async fn should_create_file_exclusive_and_verify_no_write() {
        let mut fixture = setup_test_fixture().await;
        let mut seq = Sequence::new();

        // up calls fetch (which finds it missing), then creates it
        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Missing,
        );
        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Available,
        );

        let ctx = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        let mut resource = SecretRefResource::up(ctx).await.unwrap();

        // Verify the created file
        let file_path = SecretRefResource::file_path(fixture.tempdir.path(), fixture.secret_ref_id);
        let metadata = tokio::fs::metadata(&file_path).await.unwrap();
        assert!(metadata.is_file());

        let read_content = tokio::fs::read(&file_path).await.unwrap();
        assert_eq!(read_content, fixture.secret_content);

        // Attempting to create again with exclusive open should fail
        let mut ctx2 = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };
        let err = resource.create(&mut ctx2).await.unwrap_err();
        match err {
            ResourceError::Invalid { ctx, .. } => {
                assert_eq!(ctx, "couldn't write secret ref file");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn should_delete_file_on_down() {
        let mut fixture = setup_test_fixture().await;
        let mut seq = Sequence::new();

        // Pre-create the file
        let file_dir = SecretRefResource::secret_ref_dir(fixture.tempdir.path());
        tokio::fs::create_dir_all(&file_dir).await.unwrap();
        let file_path = SecretRefResource::file_path(fixture.tempdir.path(), fixture.secret_ref_id);
        tokio::fs::write(&file_path, &fixture.secret_content)
            .await
            .unwrap();
        #[cfg(unix)]
        {
            use std::fs::Permissions;
            use std::os::unix::fs::PermissionsExt;

            tokio::fs::set_permissions(&file_path, Permissions::from_mode(0o444))
                .await
                .unwrap();
        }

        // down calls fetch (existing), then delete, then unset
        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Available,
        );
        expect_available_secret_ref_unset(&mut fixture.device, &mut seq, &fixture.secret_ref_id);

        let ctx = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        SecretRefResource::down(ctx).await.unwrap();

        assert!(!tokio::fs::try_exists(&file_path).await.unwrap());
        assert!(
            fixture
                .store
                .find_secret_ref(fixture.secret_ref_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_unset() {
        let mut fixture = setup_test_fixture().await;
        let mut seq = Sequence::new();

        let file_dir = SecretRefResource::secret_ref_dir(fixture.tempdir.path());
        tokio::fs::create_dir_all(&file_dir).await.unwrap();
        let file_path = SecretRefResource::file_path(fixture.tempdir.path(), fixture.secret_ref_id);
        tokio::fs::write(&file_path, &fixture.secret_content)
            .await
            .unwrap();

        expect_available_secret_ref_unset(&mut fixture.device, &mut seq, &fixture.secret_ref_id);

        let mut ctx = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        SecretRefResource::unset(&mut ctx).await.unwrap();

        assert!(!tokio::fs::try_exists(&file_path).await.unwrap());
        assert!(
            fixture
                .store
                .find_secret_ref(fixture.secret_ref_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn should_resolve_target_path() {
        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let secret = create_secret_req(deployment_id);
        let secret_store = secret_to_store(secret);
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret_store.id.0);
        let secret_ref_store = secret_ref_to_store(secret_ref);

        let resource = SecretRefResource::new(secret_ref_store.clone(), secret_store.clone());
        assert_eq!(
            resource.target_path(),
            format!("/run/secrets/{}", secret_ref_store.target)
        );

        let mut default_secret_ref =
            create_secret_ref_req(container_id, deployment_id, secret_store.id.0);
        default_secret_ref.target = None;
        let default_secret_ref_store = secret_ref_to_store(default_secret_ref);
        let default_resource = SecretRefResource::new(default_secret_ref_store, secret_store);
        assert_eq!(
            default_resource.target_path(),
            format!("/run/secrets/{}", default_resource.secret.id.0)
        );
    }

    #[tokio::test]
    async fn should_format_container_bind() {
        let mut fixture = setup_test_fixture().await;
        let mut seq = Sequence::new();

        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Missing,
        );
        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Available,
        );

        let ctx = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        let resource = SecretRefResource::up(ctx).await.unwrap();

        let file_path = SecretRefResource::file_path(fixture.tempdir.path(), fixture.secret_ref_id);
        let canonical_path = tokio::fs::canonicalize(&file_path).await.unwrap();

        let ctx2 = Context {
            id: Uuid::new_v4(),
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        let bind = resource.to_container_bind(&ctx2).await.unwrap();
        assert_eq!(
            bind,
            format!(
                "{}:/run/secrets/my_secret:ro,rprivate,Z",
                canonical_path.to_str().unwrap()
            )
        );
    }

    #[tokio::test]
    async fn should_err_container_bind_when_file_missing() {
        let mut fixture = setup_test_fixture().await;

        let secret_ref = fixture
            .store
            .find_secret_ref(fixture.secret_ref_id)
            .await
            .unwrap()
            .unwrap();
        let secret = fixture
            .store
            .find_secret(secret_ref.secret_id.0)
            .await
            .unwrap()
            .unwrap();
        let resource = SecretRefResource::new(secret_ref, secret);

        let ctx = Context {
            id: Uuid::new_v4(),
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        let err = resource.to_container_bind(&ctx).await.unwrap_err();
        assert!(matches!(
            err,
            ResourceError::Missing {
                id,
                resource: "secret_ref"
            } if id == fixture.secret_ref_id
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn should_set_dir_0700_and_default_file_0444() {
        use std::os::unix::fs::PermissionsExt;

        let tempdir = TempDir::new().unwrap();
        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle.clone());

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        insert_test_container(&handle, container_id).await;

        let secret = create_secret_req(deployment_id);
        let secret_id = secret.id.0;
        store.create_secret(secret).await.unwrap();

        let mut secret_ref = create_secret_ref_req(container_id, deployment_id, secret_id);
        secret_ref.uid = None;
        secret_ref.gid = None;
        secret_ref.mode = None;
        let secret_ref_id = secret_ref.id.0;
        store.create_secret_ref(secret_ref).await.unwrap();

        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref_id,
            PropertyStatus::Missing,
        );
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref_id,
            PropertyStatus::Available,
        );

        let policies = ImagePolicyService::default();
        let ctx = Context {
            id: secret_ref_id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        SecretRefResource::up(ctx).await.unwrap();

        let dir_meta = tokio::fs::metadata(SecretRefResource::secret_ref_dir(tempdir.path()))
            .await
            .unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);

        let file_meta =
            tokio::fs::metadata(SecretRefResource::file_path(tempdir.path(), secret_ref_id))
                .await
                .unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o444);
    }

    #[tokio::test]
    async fn should_recreate_file_when_content_or_mode_drifts() {
        let mut fixture = setup_test_fixture().await;
        let mut seq = Sequence::new();

        let file_dir = SecretRefResource::secret_ref_dir(fixture.tempdir.path());
        tokio::fs::create_dir_all(&file_dir).await.unwrap();
        let file_path = SecretRefResource::file_path(fixture.tempdir.path(), fixture.secret_ref_id);
        // Write stale content (and default writable 0o644/0o666 mode)
        tokio::fs::write(&file_path, b"stale-secret").await.unwrap();

        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Missing,
        );
        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Available,
        );

        let ctx = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        SecretRefResource::up(ctx).await.unwrap();

        assert_eq!(
            tokio::fs::read(&file_path).await.unwrap(),
            fixture.secret_content
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let meta = tokio::fs::metadata(&file_path).await.unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o444);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn should_reject_directory_or_symlink_on_fetch() {
        let mut fixture = setup_test_fixture().await;
        let file_dir = SecretRefResource::secret_ref_dir(fixture.tempdir.path());
        tokio::fs::create_dir_all(&file_dir).await.unwrap();
        let file_path = SecretRefResource::file_path(fixture.tempdir.path(), fixture.secret_ref_id);

        // Directory at secret_ref file_path
        tokio::fs::create_dir(&file_path).await.unwrap();
        let mut ctx = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };
        let err = SecretRefResource::fetch(&mut ctx).await.unwrap_err();
        assert!(matches!(
            err,
            ResourceError::Invalid {
                ctx: "secret ref path is not a regular file",
                ..
            }
        ));
        tokio::fs::remove_dir(&file_path).await.unwrap();

        // Symlink at secret_ref file_path
        let real_file = fixture.tempdir.path().join("real");
        tokio::fs::write(&real_file, &fixture.secret_content)
            .await
            .unwrap();
        tokio::fs::symlink(&real_file, &file_path).await.unwrap();
        let mut ctx2 = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };
        let err = SecretRefResource::fetch(&mut ctx2).await.unwrap_err();
        assert!(matches!(
            err,
            ResourceError::Invalid {
                ctx: "secret ref path is not a regular file",
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn should_cleanup_partial_file_when_configure_fails() {
        use std::os::unix::fs::MetadataExt;

        let tempdir = TempDir::new().unwrap();
        if std::fs::metadata(tempdir.path()).unwrap().uid() == 0 {
            // Running as root: fchown to uid 0 will succeed, so skip non-root fchown failure test.
            return;
        }

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle.clone());

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        insert_test_container(&handle, container_id).await;

        let secret = create_secret_req(deployment_id);
        let secret_id = secret.id.0;
        store.create_secret(secret).await.unwrap();

        let mut secret_ref = create_secret_ref_req(container_id, deployment_id, secret_id);
        secret_ref.uid = Some(0);
        secret_ref.gid = None;
        let secret_ref_id = secret_ref.id.0;
        store.create_secret_ref(secret_ref).await.unwrap();

        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref_id,
            PropertyStatus::Missing,
        );
        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref_id,
            PropertyStatus::Error,
        );

        let policies = ImagePolicyService::default();
        let ctx = Context {
            id: secret_ref_id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        SecretRefResource::up(ctx).await.unwrap_err();

        let file_path = SecretRefResource::file_path(tempdir.path(), secret_ref_id);
        assert!(!tokio::fs::try_exists(&file_path).await.unwrap());
    }

    #[tokio::test]
    async fn should_report_error_when_down_unset_fails() {
        use astarte_device_sdk::error::{AstarteError, ErrorKind};

        let mut fixture = setup_test_fixture().await;
        let mut seq = Sequence::new();

        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Missing,
        );

        fixture
            .device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .returning(|_, _| Err(AstarteError::new(ErrorKind::Disconnected)));

        expect_available_secret_ref_send_status(
            &mut fixture.device,
            &mut seq,
            &fixture.secret_ref_id,
            PropertyStatus::Error,
        );

        let ctx = Context {
            id: fixture.secret_ref_id,
            store: &mut fixture.store,
            device: &mut fixture.device,
            client: &fixture.client,
            store_dir: fixture.tempdir.path(),
            policies: &fixture.policies,
        };

        SecretRefResource::down(ctx).await.unwrap_err();
    }

    #[tokio::test]
    async fn should_publish_when_secret_missing() {
        let tempdir = TempDir::new().unwrap();
        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let secret_id = Uuid::new_v4();
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret_id);
        let secret_ref_id = secret_ref.id.0;
        store.create_secret_ref(secret_ref).await.unwrap();

        expect_available_secret_ref_send_status(
            &mut device,
            &mut seq,
            &secret_ref_id,
            PropertyStatus::Received,
        );

        let policies = ImagePolicyService::default();
        let mut ctx = Context {
            id: secret_ref_id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        SecretRefResource::publish(&mut ctx).await.unwrap();

        assert_eq!(
            store
                .find_secret_ref(secret_ref_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SecretRefStatus::Published
        );
    }

    #[tokio::test]
    async fn should_teardown_when_secret_missing() {
        let tempdir = TempDir::new().unwrap();
        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let secret_id = Uuid::new_v4();
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret_id);
        let secret_ref_id = secret_ref.id.0;
        store.create_secret_ref(secret_ref).await.unwrap();

        expect_available_secret_ref_unset(&mut device, &mut seq, &secret_ref_id);

        let policies = ImagePolicyService::default();
        let ctx = Context {
            id: secret_ref_id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        SecretRefResource::teardown(ctx).await.unwrap();

        assert!(
            store
                .find_secret_ref(secret_ref_id)
                .await
                .unwrap()
                .is_none()
        );
    }
}
