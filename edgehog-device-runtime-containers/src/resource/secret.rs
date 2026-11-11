// This file is part of Edgehog.
//
// Copyright 2025, 2026 SECO Mind Srl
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

use edgehog_store::models::containers::secret::SecretStatus;
use tracing::{error, instrument};

use crate::properties::secret::SecretStatus as PropertyStatus;
use crate::properties::{AvailableProp, Client, secret::AvailableSecret};

use super::{Context, Resource, ResourceError, Result};

#[derive(Debug, Default)]
pub(crate) struct SecretResource;

impl SecretResource {
    #[instrument(skip_all, fields(id = %ctx.id))]
    pub(crate) async fn check<D>(ctx: &mut Context<'_, D>) -> Result<()>
    where
        D: Client + Send + Sync + 'static,
    {
        let Some(secret) = ctx.store.find_secret(ctx.id).await? else {
            error!("secret not found in database");

            if let Err(err) = AvailableSecret::new(&ctx.id)
                .send_status(ctx.device, PropertyStatus::Error)
                .await
            {
                error!(%err, "couldn't set secret status to error");
            }

            return Err(ResourceError::Missing {
                id: ctx.id,
                resource: "secret",
            });
        };

        if secret.content.is_none() {
            error!("secret content is missing");

            if let Err(err) = AvailableSecret::new(&ctx.id)
                .send_status(ctx.device, PropertyStatus::Error)
                .await
            {
                error!(%err, "couldn't set secret status to error");
            }

            return Err(ResourceError::Invalid {
                id: ctx.id,
                resource: "secret",
                ctx: "missing secret content",
            });
        }

        Ok(())
    }
}

impl<D> Resource<D> for SecretResource
where
    D: Client + Send + Sync + 'static,
{
    async fn publish(ctx: &mut Context<'_, D>) -> Result<()> {
        AvailableSecret::new(&ctx.id)
            .send_status(ctx.device, PropertyStatus::Received)
            .await?;

        ctx.store
            .update_secret_status(ctx.id, SecretStatus::Published)
            .await?;

        Ok(())
    }

    async fn is_missing(ctx: &Context<'_, D>) -> Result<bool> {
        ctx.store
            .is_secret_missing(ctx.id)
            .await
            .map_err(Into::into)
    }

    async fn delete_store(ctx: &mut Context<'_, D>) -> Result<()> {
        ctx.store.delete_secret(ctx.id).await.map_err(Into::into)
    }

    async fn unset(ctx: &mut Context<'_, D>) -> Result<()> {
        AvailableSecret::new(&ctx.id).unset(ctx.device).await?;

        Self::delete_store(ctx).await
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
    use crate::properties::secret::tests::{
        expect_available_secret_send_status, expect_available_secret_unset,
    };
    use crate::requests::secret::tests::create_secret_req;
    use crate::service::image_policy::ImagePolicyService;
    use crate::store::StateStore;

    use super::*;

    #[tokio::test]
    async fn should_publish() {
        let tempdir = TempDir::new().unwrap();
        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let secret = create_secret_req(deployment_id);
        let id = secret.id.0;
        store.create_secret(secret).await.unwrap();

        expect_available_secret_send_status(&mut device, &mut seq, &id, PropertyStatus::Received);

        let policies = ImagePolicyService::default();
        let mut ctx = Context {
            id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        SecretResource::publish(&mut ctx).await.unwrap();
    }

    #[tokio::test]
    async fn should_unset() {
        let tempdir = TempDir::new().unwrap();
        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let secret = create_secret_req(deployment_id);
        let id = secret.id.0;
        store.create_secret(secret).await.unwrap();

        expect_available_secret_unset(&mut device, &mut seq, &id);

        let policies = ImagePolicyService::default();
        let mut ctx = Context {
            id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        SecretResource::unset(&mut ctx).await.unwrap();
    }

    #[tokio::test]
    async fn should_check_present() {
        let tempdir = TempDir::new().unwrap();
        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let secret = create_secret_req(deployment_id);
        let id = secret.id.0;
        store.create_secret(secret).await.unwrap();

        let policies = ImagePolicyService::default();
        let mut ctx = Context {
            id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        SecretResource::check(&mut ctx).await.unwrap();
    }

    #[tokio::test]
    async fn should_err_check_missing() {
        let tempdir = TempDir::new().unwrap();
        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle);

        let id = Uuid::new_v4();
        expect_available_secret_send_status(&mut device, &mut seq, &id, PropertyStatus::Error);

        let policies = ImagePolicyService::default();
        let mut ctx = Context {
            id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        let err = SecretResource::check(&mut ctx).await.unwrap_err();
        assert!(matches!(
            err,
            ResourceError::Missing {
                id: err_id,
                resource: "secret"
            } if err_id == id
        ));
    }

    #[tokio::test]
    async fn should_err_check_db_missing_secret() {
        use crate::requests::secret_ref::tests::create_secret_ref_req;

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
        store.create_secret_ref(secret_ref).await.unwrap();

        assert!(store.is_secret_missing(secret_id).await.unwrap());

        expect_available_secret_send_status(
            &mut device,
            &mut seq,
            &secret_id,
            PropertyStatus::Error,
        );

        let policies = ImagePolicyService::default();
        let mut ctx = Context {
            id: secret_id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        let err = SecretResource::check(&mut ctx).await.unwrap_err();
        assert!(matches!(
            err,
            ResourceError::Missing {
                id: err_id,
                resource: "secret"
            } if err_id == secret_id
        ));
    }

    #[tokio::test]
    async fn should_clean_up_missing_secret_without_unset() {
        use crate::requests::secret_ref::tests::create_secret_ref_req;

        let tempdir = TempDir::new().unwrap();
        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();

        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let container_id = Uuid::new_v4();
        let secret_id = Uuid::new_v4();
        let secret_ref = create_secret_ref_req(container_id, deployment_id, secret_id);
        store.create_secret_ref(secret_ref.clone()).await.unwrap();
        // Remove the referencing secret_ref first (ON DELETE RESTRICT)
        store.delete_secret_ref(secret_ref.id.0).await.unwrap();

        // No device expectations: clean_up on Missing secret must not unset Astarte property
        let policies = ImagePolicyService::default();
        let mut ctx = Context {
            id: secret_id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        SecretResource::clean_up(&mut ctx).await.unwrap();

        assert!(!store.is_secret_missing(secret_id).await.unwrap());
    }
}
