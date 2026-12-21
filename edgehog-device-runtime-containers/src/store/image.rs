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

use std::str::FromStr;

use diesel::dsl::exists;
use diesel::{
    BoolExpressionMethods, ExpressionMethods, HasQuery, NullableExpressionMethods,
    OptionalExtension, QueryDsl, RunQueryDsl, delete, insert_into, select, update,
};
use edgehog_store::conversions::SqlUuid;
use edgehog_store::db::HandleError;
use edgehog_store::models::QueryModel;
use edgehog_store::models::containers::image::{Image, ImageStatus, PullPolicy};
use edgehog_store::schema::containers::images;
use tracing::{instrument, trace};
use uuid::Uuid;

use crate::docker::image::Image as ContainerImage;
use crate::requests::image::CreateImage;
use crate::resource::image::ImageResource;

use super::{Result, StateStore, StoreError};

impl StateStore {
    /// Stores the image received from the CreateRequest
    #[instrument(skip_all, fields(%image.id))]
    pub(crate) async fn create_image(&self, image: CreateImage) -> Result<()> {
        let image = Image::try_from(image)?;

        trace!("storing the image");

        self.handle
            .for_write(move |writer| {
                diesel::query_dsl::methods::FilterDsl::filter(
                    insert_into(images::table)
                        .values(&image)
                        .on_conflict(images::id)
                        .do_update()
                        .set(&image),
                    images::status.eq(ImageStatus::Missing),
                )
                .execute(writer)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Returns `true` if the image exists in the store with [`ImageStatus::Missing`].
    #[instrument(skip(self))]
    pub(crate) async fn is_image_missing(&self, id: Uuid) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    Image::find_id(&SqlUuid::new(id))
                        .filter(images::status.eq(ImageStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }

    /// Updates the status of a image
    #[instrument(skip(self))]
    pub(crate) async fn update_image_status(&self, id: Uuid, status: ImageStatus) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    Image::find_id(&SqlUuid::new(id))
                        .filter(images::status.ne(ImageStatus::Missing)),
                )
                .set(images::status.eq(status))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Updates the local_id of a image
    #[instrument(skip(self))]
    pub(crate) async fn update_image_local_id(
        &self,
        id: Uuid,
        local_id: Option<String>,
    ) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    Image::find_id(&SqlUuid::new(id))
                        .filter(images::status.ne(ImageStatus::Missing)),
                )
                .set(images::local_id.eq(local_id))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Delete the [`Image`] with the give [id](Uuid).
    #[instrument(skip(self))]
    pub(crate) async fn delete_image(&self, id: Uuid) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = delete(Image::find_id(&SqlUuid::new(id))).execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Fetches an image by id
    #[instrument(skip(self))]
    pub(crate) async fn find_image(&self, id: Uuid) -> Result<Option<ImageResource>> {
        let image = self
            .handle
            .for_read(move |reader| {
                let image: Option<Image> = Image::query()
                    .filter(images::id.eq(SqlUuid::new(id)))
                    .filter(images::status.ne(ImageStatus::Missing))
                    .first(reader)
                    .optional()?;

                Ok(image)
            })
            .await?;

        image
            .map(|img| {
                let pull_policy = img.pull_policy.ok_or_else(|| StoreError::Conversion {
                    ctx: format!("missing pull_policy for image {}", img.id),
                })?;
                let img = ContainerImage::try_from(img)?;

                Ok(ImageResource::new(img, pull_policy))
            })
            .transpose()
    }

    /// Fetches the images that need to be published
    #[instrument(skip(self))]
    pub(crate) async fn load_images_to_publish(&self) -> Result<Vec<SqlUuid>> {
        let image = self
            .handle
            .for_read(move |reader| {
                let images = images::table
                    .select(images::id)
                    .filter(images::status.eq(ImageStatus::Received))
                    .load::<SqlUuid>(reader)?;

                Ok(images)
            })
            .await?;
        Ok(image)
    }

    /// Finds the unique id of the image with the given local id
    ///
    /// Returns the id of the image and the reference.
    #[instrument(skip(self))]
    pub(crate) async fn find_image_by_local_id(
        &self,
        local_id: String,
    ) -> Result<Option<(Uuid, String)>> {
        let id = self
            .handle
            .for_read(|reader| {
                images::table
                    .filter(images::local_id.eq(local_id))
                    .filter(images::status.ne(ImageStatus::Missing))
                    .filter(images::reference.is_not_null())
                    .select((images::id, images::reference.assume_not_null()))
                    .first::<(SqlUuid, String)>(reader)
                    .map(|(id, reference)| (*id, reference))
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await?;

        Ok(id)
    }

    /// Fetches the id and reference of all images currently pulled on the runtime.
    #[instrument(skip(self))]
    pub(crate) async fn load_pulled_images(&self) -> Result<Vec<(Uuid, String)>> {
        let images = self
            .handle
            .for_read(move |reader| {
                let rows = images::table
                    .filter(images::status.ne(ImageStatus::Missing))
                    .filter(images::reference.is_not_null())
                    .filter(
                        images::status
                            .eq(ImageStatus::Pulled)
                            .or(images::local_id.is_not_null()),
                    )
                    .select((images::id, images::reference.assume_not_null()))
                    .load::<(SqlUuid, String)>(reader)?;

                Ok(rows
                    .into_iter()
                    .map(|(id, reference)| (*id, reference))
                    .collect())
            })
            .await?;

        Ok(images)
    }
}

impl TryFrom<CreateImage> for Image {
    type Error = StoreError;
    fn try_from(value: CreateImage) -> std::result::Result<Self, Self::Error> {
        let CreateImage {
            id,
            deployment_id: _,
            reference,
            registry_auth,
            pull_policy,
        } = value;
        let registry_auth = registry_auth.filter(|s| !s.is_empty());
        let pull_policy = pull_policy
            .filter(|s| !s.is_empty())
            .map(|pull_policy| {
                PullPolicy::from_str(&pull_policy).map_err(|ctx| StoreError::Conversion { ctx })
            })
            .transpose()?
            .unwrap_or_default();

        Ok(Self {
            id: SqlUuid::new(id),
            local_id: None,
            status: ImageStatus::default(),
            registry_auth,
            reference: Some(reference),
            pull_policy: Some(pull_policy),
        })
    }
}

impl TryFrom<Image> for ContainerImage {
    type Error = StoreError;

    fn try_from(value: Image) -> std::result::Result<Self, Self::Error> {
        let reference = value.reference.ok_or_else(|| StoreError::Conversion {
            ctx: format!("missing reference for image {}", value.id),
        })?;

        Ok(Self::new(value.local_id, reference, value.registry_auth))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::requests::ReqUuid;

    use super::*;

    use edgehog_store::db;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    async fn find_image(store: &StateStore, id: Uuid) -> Option<Image> {
        store
            .handle
            .for_read(move |reader| {
                Image::query()
                    .filter(images::id.eq(SqlUuid::new(id)))
                    .first::<Image>(reader)
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn should_store() {
        let tmp = TempDir::with_prefix("store_image").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let image_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let image = CreateImage {
            id: ReqUuid(image_id),
            deployment_id: ReqUuid(deployment_id),
            reference: "postgres:15".to_string(),
            registry_auth: None,
            pull_policy: Some("Always".to_string()),
        };
        store.create_image(image).await.unwrap();

        let res = find_image(&store, image_id).await.unwrap();

        let exp = Image {
            id: SqlUuid::new(image_id),
            local_id: None,
            status: ImageStatus::Received,
            registry_auth: None,
            reference: Some("postgres:15".to_string()),
            pull_policy: Some(PullPolicy::Always),
        };

        assert_eq!(res, exp)
    }

    #[tokio::test]
    async fn should_update() {
        let tmp = TempDir::with_prefix("update_image").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let image_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let image = CreateImage {
            id: ReqUuid(image_id),
            deployment_id: ReqUuid(deployment_id),
            reference: "postgres:15".to_string(),
            registry_auth: None,
            pull_policy: Some("Always".to_string()),
        };
        store.create_image(image).await.unwrap();
        store
            .update_image_status(image_id, ImageStatus::Published)
            .await
            .unwrap();
        let local_id = Uuid::new_v4().to_string();
        store
            .update_image_local_id(image_id, Some(local_id.clone()))
            .await
            .unwrap();

        let res = find_image(&store, image_id).await.unwrap();

        let exp = Image {
            id: SqlUuid::new(image_id),
            local_id: Some(local_id),
            status: ImageStatus::Published,
            registry_auth: None,
            reference: Some("postgres:15".to_string()),
            pull_policy: Some(PullPolicy::Always),
        };

        assert_eq!(res, exp)
    }

    #[tokio::test]
    async fn find_by_local_id() {
        let tmp = TempDir::with_prefix("find_by_local_id").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let image_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let reference = "postgres:15".to_string();
        let image = CreateImage {
            id: ReqUuid(image_id),
            deployment_id: ReqUuid(deployment_id),
            reference: reference.clone(),
            registry_auth: None,
            pull_policy: Some("Always".to_string()),
        };
        store.create_image(image).await.unwrap();
        let local_id = Uuid::new_v4().to_string();
        store
            .update_image_local_id(image_id, Some(local_id.clone()))
            .await
            .unwrap();

        let res = store
            .find_image_by_local_id(local_id)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(res, (image_id, reference))
    }

    #[tokio::test]
    async fn should_load_pulled_images() {
        let tmp = TempDir::with_prefix("load_pulled_images").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);
        let deployment_id = Uuid::new_v4();

        // 1. Received image (not pulled)
        let received_id = Uuid::new_v4();
        store
            .create_image(CreateImage {
                id: ReqUuid(received_id),
                deployment_id: ReqUuid(deployment_id),
                reference: "redis:7".to_string(),
                registry_auth: None,
                pull_policy: None,
            })
            .await
            .unwrap();

        // 2. Published image with no local_id (not pulled)
        let published_id = Uuid::new_v4();
        store
            .create_image(CreateImage {
                id: ReqUuid(published_id),
                deployment_id: ReqUuid(deployment_id),
                reference: "nginx:latest".to_string(),
                registry_auth: None,
                pull_policy: None,
            })
            .await
            .unwrap();
        store
            .update_image_status(published_id, ImageStatus::Published)
            .await
            .unwrap();

        // 3. Cached image (Published status with local_id set)
        let cached_id = Uuid::new_v4();
        store
            .create_image(CreateImage {
                id: ReqUuid(cached_id),
                deployment_id: ReqUuid(deployment_id),
                reference: "postgres:15".to_string(),
                registry_auth: None,
                pull_policy: None,
            })
            .await
            .unwrap();
        store
            .update_image_status(cached_id, ImageStatus::Published)
            .await
            .unwrap();
        store
            .update_image_local_id(cached_id, Some("sha256:cached".to_string()))
            .await
            .unwrap();

        // 4. Pulled image
        let pulled_id = Uuid::new_v4();
        store
            .create_image(CreateImage {
                id: ReqUuid(pulled_id),
                deployment_id: ReqUuid(deployment_id),
                reference: "quay.io/my-org/app:1.0".to_string(),
                registry_auth: None,
                pull_policy: None,
            })
            .await
            .unwrap();
        store
            .update_image_status(pulled_id, ImageStatus::Pulled)
            .await
            .unwrap();

        let mut loaded = store.load_pulled_images().await.unwrap();
        loaded.sort_by_key(|(id, _)| *id);

        let mut expected = vec![
            (cached_id, "postgres:15".to_string()),
            (pulled_id, "quay.io/my-org/app:1.0".to_string()),
        ];
        expected.sort_by_key(|(id, _)| *id);

        assert_eq!(loaded, expected);
    }

    #[rstest::rstest]
    #[case(Some("IfNotPresent".to_string()), PullPolicy::IfNotPresent)]
    #[case(Some("Always".to_string()), PullPolicy::Always)]
    #[case(Some("".to_string()), PullPolicy::IfNotPresent)]
    #[case(None, PullPolicy::IfNotPresent)]
    fn convert_pull_policy(#[case] pull_policy: Option<String>, #[case] exp: PullPolicy) {
        let image_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let create_image = CreateImage {
            id: ReqUuid(image_id),
            deployment_id: ReqUuid(deployment_id),
            reference: "postgres:15".to_string(),
            registry_auth: None,
            pull_policy,
        };

        let image = Image::try_from(create_image).unwrap();
        assert_eq!(image.pull_policy, Some(exp));
    }
}
