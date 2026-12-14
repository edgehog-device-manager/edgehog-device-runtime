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

use std::path::{Component, Path};

use diesel::dsl::exists;
use diesel::{
    ExpressionMethods, OptionalExtension, QueryDsl, RunQueryDsl, delete, insert_or_ignore_into,
    select, update,
};
use edgehog_store::conversions::{SqlU32, SqlUuid};
use edgehog_store::db::HandleError;
use edgehog_store::models::QueryModel;
use edgehog_store::models::containers::container::Container;
use edgehog_store::models::containers::secret::Secret;
use edgehog_store::models::containers::secret_ref::{SecretRef, SecretRefStatus};
use edgehog_store::schema::containers::{containers, secret_refs, secrets};
use tracing::{debug, error, instrument};
use uuid::Uuid;

use crate::requests::secret_ref::CreateSecretRef;

use super::{Result, StateStore, StoreError};

impl StateStore {
    /// Stores the secret reference received from the CreateRequest
    #[instrument(skip_all, fields(%create_secret_ref.id))]
    pub(crate) async fn create_secret_ref(&self, create_secret_ref: CreateSecretRef) -> Result<()> {
        let value = SecretRef::try_from(create_secret_ref)?;

        self.handle
            .for_write(move |writer| {
                let already_exists =
                    select(exists(SecretRef::find_id(&value.id))).get_result::<bool>(writer)?;

                if already_exists {
                    debug!("secret ref already exists");

                    return Ok(());
                }

                insert_or_ignore_into(containers::table)
                    .values(Container::missing(value.container_id))
                    .execute(writer)?;

                insert_or_ignore_into(secrets::table)
                    .values(Secret::missing(value.secret_id))
                    .execute(writer)?;

                insert_or_ignore_into(secret_refs::table)
                    .values(&value)
                    .execute(writer)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Returns `true` if the secret ref exists in the store with [`SecretRefStatus::Missing`].
    #[instrument(skip(self))]
    pub(crate) async fn is_secret_ref_missing(&self, secret_ref_id: Uuid) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    SecretRef::find_id(&SqlUuid::new(secret_ref_id))
                        .filter(secret_refs::status.eq(SecretRefStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }

    /// Returns `true` if the secret ref exists in the store and is not [`SecretRefStatus::Missing`].
    #[instrument(skip(self))]
    pub(crate) async fn check_secret_ref_exists(&self, secret_ref_id: Uuid) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    SecretRef::find_id(&SqlUuid::new(secret_ref_id))
                        .filter(secret_refs::status.ne(SecretRefStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }

    #[instrument(skip_all, fields(%id))]
    pub(crate) async fn find_secret_ref(&self, id: Uuid) -> Result<Option<SecretRef<'static>>> {
        let secret_ref = self
            .handle
            .for_read(move |reader| {
                SecretRef::find_id(&SqlUuid::new(id))
                    .filter(secret_refs::status.ne(SecretRefStatus::Missing))
                    .first::<SecretRef>(reader)
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await?;

        Ok(secret_ref)
    }

    /// Updates the state of a secret_ref
    #[instrument(skip(self))]
    pub(crate) async fn update_secret_ref_status(
        &self,
        secret_ref_id: Uuid,
        status: SecretRefStatus,
    ) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    SecretRef::find_id(&SqlUuid::new(secret_ref_id))
                        .filter(secret_refs::status.ne(SecretRefStatus::Missing)),
                )
                .set(secret_refs::status.eq(status))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Deletes a [`SecretRef`]
    #[instrument(skip(self))]
    pub(crate) async fn delete_secret_ref(&self, secret_ref_id: Uuid) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated =
                    delete(SecretRef::find_id(&SqlUuid::new(secret_ref_id))).execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    pub(crate) async fn load_secret_refs_to_publish(&self) -> Result<Vec<SqlUuid>> {
        let secret_refs = self
            .handle
            .for_read(move |reader| {
                let secret_refs = secret_refs::table
                    .select(secret_refs::id)
                    .filter(secret_refs::status.eq(SecretRefStatus::Received))
                    .load::<SqlUuid>(reader)?;

                Ok(secret_refs)
            })
            .await?;

        Ok(secret_refs)
    }
}

impl TryFrom<CreateSecretRef> for SecretRef<'static> {
    type Error = StoreError;

    fn try_from(value: CreateSecretRef) -> Result<Self> {
        let CreateSecretRef {
            id,
            deployment_id: _,
            container_id,
            secret_id,
            target,
            uid,
            gid,
            mode,
        } = value;

        let target = target
            .and_then(Option::<String>::from)
            .unwrap_or_else(|| secret_id.to_string());

        if !is_valid_target(&target) {
            error!(%target, "invalid secret ref target");

            return Err(StoreError::Conversion {
                ctx: "invalid secret ref target".to_string(),
            });
        }

        let uid = uid
            .map(|uid| {
                u32::try_from(uid).map(SqlU32).map_err(|err| {
                    error!(%err, uid, "invalid secret ref uid");

                    StoreError::Conversion {
                        ctx: format!("invalid secret ref uid {uid}"),
                    }
                })
            })
            .transpose()?;

        let gid = gid
            .map(|gid| {
                u32::try_from(gid).map(SqlU32).map_err(|err| {
                    error!(%err, gid, "invalid secret ref gid");

                    StoreError::Conversion {
                        ctx: format!("invalid secret ref gid {gid}"),
                    }
                })
            })
            .transpose()?;

        let mode = mode
            .map(|mode| {
                if !(0..=0o777).contains(&mode) {
                    error!(
                        mode,
                        "secret ref mode out of octal permission range 0..=0o777"
                    );

                    return Err(StoreError::Conversion {
                        ctx: format!("invalid secret ref mode {mode}"),
                    });
                }

                // Ignore writable bits (0o222) per CreateSecretRefRequest specification
                let masked = (mode as u32) & 0o555;
                Ok(SqlU32(masked))
            })
            .transpose()?;

        Ok(Self {
            id: SqlUuid::new(id),
            status: SecretRefStatus::default(),
            secret_id: SqlUuid::new(secret_id),
            container_id: SqlUuid::new(container_id),
            target: target.into(),
            uid,
            gid,
            mode,
        })
    }
}

fn is_valid_target(target: &str) -> bool {
    if target.is_empty() || target.contains([':', '/', '\\', '\0']) {
        return false;
    }

    let mut components = Path::new(target).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(name)), None) if name == target
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::requests::secret::tests::create_secret_req;
    use crate::requests::secret_ref::tests::create_secret_ref_req;

    use super::*;

    use edgehog_store::db;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    pub(crate) fn secret_ref_to_store(secret_ref: CreateSecretRef) -> SecretRef<'static> {
        SecretRef::try_from(secret_ref).unwrap()
    }

    pub(crate) async fn insert_test_container(handle: &db::Handle, container_id: Uuid) {
        use edgehog_store::models::containers::container::ContainerStatus;
        use edgehog_store::schema::containers::containers;

        handle
            .for_write(move |writer| {
                diesel::insert_into(containers::table)
                    .values((
                        containers::id.eq(SqlUuid::new(container_id)),
                        containers::status.eq(ContainerStatus::default()),
                    ))
                    .execute(writer)?;

                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn should_store() {
        let tmp = TempDir::with_prefix("store_secret_ref").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle.clone());

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        insert_test_container(&handle, container_id).await;

        let secret = create_secret_req(deployment_id);
        store.create_secret(secret.clone()).await.unwrap();

        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret.id.0);
        store.create_secret_ref(secret_ref.clone()).await.unwrap();

        let res = store
            .find_secret_ref(secret_ref.id.0)
            .await
            .unwrap()
            .unwrap();

        let exp = secret_ref_to_store(secret_ref);

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn should_store_before_container_and_secret() {
        let tmp = TempDir::with_prefix("store_secret_ref_out_of_order").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let secret = create_secret_req(deployment_id);
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret.id.0);

        // Create secret_ref BEFORE container and secret exist
        store.create_secret_ref(secret_ref.clone()).await.unwrap();

        assert!(store.is_container_missing(container_id).await.unwrap());
        assert!(store.is_secret_missing(secret.id.0).await.unwrap());
        assert!(!store.is_secret_ref_missing(secret_ref.id.0).await.unwrap());
        assert!(store.find_secret(secret.id.0).await.unwrap().is_none());
        assert!(store.load_secrets_to_publish().await.unwrap().is_empty());
        assert_eq!(
            store.load_secret_refs_to_publish().await.unwrap(),
            vec![SqlUuid::new(secret_ref.id.0)]
        );
        assert_eq!(
            store
                .find_secret_ref(secret_ref.id.0)
                .await
                .unwrap()
                .unwrap(),
            secret_ref_to_store(secret_ref)
        );

        // Hydrate secret afterward
        store.create_secret(secret.clone()).await.unwrap();
        assert!(!store.is_secret_missing(secret.id.0).await.unwrap());
        assert!(store.find_secret(secret.id.0).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn should_preserve_published_and_avoid_orphans_on_duplicate() {
        let tmp = TempDir::with_prefix("secret_ref_duplicate").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let secret_id = Uuid::new_v4();
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret_id);

        store.create_secret_ref(secret_ref.clone()).await.unwrap();
        store
            .update_secret_ref_status(secret_ref.id.0, SecretRefStatus::Published)
            .await
            .unwrap();

        assert!(
            store
                .load_secret_refs_to_publish()
                .await
                .unwrap()
                .is_empty()
        );

        // Duplicate with same id but different container/secret must not insert orphan missing rows
        let other_container = Uuid::new_v4();
        let other_secret = Uuid::new_v4();
        let mut dup_by_id = create_secret_ref_req(other_container, deployment_id, other_secret);
        dup_by_id.id = secret_ref.id;
        store.create_secret_ref(dup_by_id).await.unwrap();

        assert!(!store.is_container_missing(other_container).await.unwrap());
        assert!(!store.is_secret_missing(other_secret).await.unwrap());
        assert!(
            store
                .load_secret_refs_to_publish()
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .find_secret_ref(secret_ref.id.0)
                .await
                .unwrap()
                .unwrap()
                .status,
            SecretRefStatus::Published
        );
    }

    #[tokio::test]
    async fn should_update() {
        let tmp = TempDir::with_prefix("update_secret_ref").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle.clone());

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        insert_test_container(&handle, container_id).await;

        let secret = create_secret_req(deployment_id);
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret.id.0);
        store.create_secret(secret).await.unwrap();
        store.create_secret_ref(secret_ref.clone()).await.unwrap();

        store
            .update_secret_ref_status(secret_ref.id.0, SecretRefStatus::Published)
            .await
            .unwrap();

        let res = store
            .find_secret_ref(secret_ref.id.0)
            .await
            .unwrap()
            .unwrap();

        let mut exp = secret_ref_to_store(secret_ref);
        exp.status = SecretRefStatus::Published;

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn should_load_for_publish() {
        let tmp = TempDir::with_prefix("load_secret_ref").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle.clone());

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        insert_test_container(&handle, container_id).await;

        let secret = create_secret_req(deployment_id);
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret.id.0);
        store.create_secret(secret).await.unwrap();
        store.create_secret_ref(secret_ref.clone()).await.unwrap();

        let res = store.load_secret_refs_to_publish().await.unwrap();

        let exp = [SqlUuid::new(secret_ref.id.0)];

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn should_not_load_published() {
        let tmp = TempDir::with_prefix("load_secret_ref_published").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle.clone());

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        insert_test_container(&handle, container_id).await;

        let secret = create_secret_req(deployment_id);
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret.id.0);
        store.create_secret(secret).await.unwrap();
        store.create_secret_ref(secret_ref.clone()).await.unwrap();
        store
            .update_secret_ref_status(secret_ref.id.0, SecretRefStatus::Published)
            .await
            .unwrap();

        let res = store.load_secret_refs_to_publish().await.unwrap();

        assert!(res.is_empty());
    }

    #[tokio::test]
    async fn should_delete() {
        let tmp = TempDir::with_prefix("delete_secret_ref").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle.clone());

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        insert_test_container(&handle, container_id).await;

        let secret = create_secret_req(deployment_id);
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret.id.0);
        store.create_secret(secret).await.unwrap();
        store.create_secret_ref(secret_ref.clone()).await.unwrap();

        store.delete_secret_ref(secret_ref.id.0).await.unwrap();

        let res = store.load_secret_refs_to_publish().await.unwrap();

        assert!(res.is_empty());
    }

    #[tokio::test]
    async fn should_restrict_deleting_referenced_secret_and_container() {
        let tmp = TempDir::with_prefix("restrict_secret_ref").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle.clone());

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        insert_test_container(&handle, container_id).await;

        let secret = create_secret_req(deployment_id);
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret.id.0);
        store.create_secret(secret.clone()).await.unwrap();
        store.create_secret_ref(secret_ref.clone()).await.unwrap();

        store.delete_secret(secret.id.0).await.unwrap_err();
        store.delete_container(container_id).await.unwrap_err();

        store.delete_secret_ref(secret_ref.id.0).await.unwrap();

        store.delete_container(container_id).await.unwrap();
        store.delete_secret(secret.id.0).await.unwrap();
    }

    #[test]
    fn should_reject_invalid_mode_and_target() {
        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let secret_id = Uuid::new_v4();

        for invalid_mode in [-1, 0o1000, 0o4755, i64::from(u32::MAX) + 1] {
            let mut req = create_secret_ref_req(container_id, deployment_id, secret_id);
            req.mode = Some(invalid_mode);
            assert!(
                SecretRef::try_from(req).is_err(),
                "mode {invalid_mode:#o} should be rejected"
            );
        }

        for invalid_target in [
            "../etc/shadow",
            "/etc/shadow",
            "sub/file",
            "foo/.",
            ".",
            "..",
            "my_secret:rw",
        ] {
            let mut req = create_secret_ref_req(container_id, deployment_id, secret_id);
            req.target = Some(crate::requests::OptString::from(invalid_target));
            assert!(
                SecretRef::try_from(req).is_err(),
                "target {invalid_target:?} should be rejected"
            );
        }

        for valid_target in [".htpasswd", "my_secret"] {
            let mut req = create_secret_ref_req(container_id, deployment_id, secret_id);
            req.target = Some(crate::requests::OptString::from(valid_target));
            let res = SecretRef::try_from(req).unwrap();
            assert_eq!(res.target, valid_target);
        }

        let mut rw_mode = create_secret_ref_req(container_id, deployment_id, secret_id);
        rw_mode.mode = Some(0o644);
        assert_eq!(
            SecretRef::try_from(rw_mode).unwrap().mode,
            Some(SqlU32(0o444))
        );

        let mut rwx_mode = create_secret_ref_req(container_id, deployment_id, secret_id);
        rwx_mode.mode = Some(0o755);
        assert_eq!(
            SecretRef::try_from(rwx_mode).unwrap().mode,
            Some(SqlU32(0o555))
        );
    }
}
