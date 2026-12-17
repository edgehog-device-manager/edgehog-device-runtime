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

use std::collections::HashMap;

use diesel::dsl::exists;
use diesel::{
    ExpressionMethods, HasQuery, OptionalExtension, QueryDsl, RunQueryDsl, delete, insert_into,
    insert_or_ignore_into, select, update,
};
use edgehog_store::conversions::SqlUuid;
use edgehog_store::db::HandleError;
use edgehog_store::models::QueryModel;
use edgehog_store::models::containers::volume::{
    ReclaimPolicy, Volume, VolumeDriverOpts, VolumeStatus,
};
use edgehog_store::schema::containers::{volume_driver_opts, volumes};
use itertools::Itertools;
use tracing::instrument;
use uuid::Uuid;

use crate::docker::volume::Volume as ContainerVolume;
use crate::requests::volume::CreateVolume;
use crate::resource::volume::VolumeResource;

use super::{Result, StateStore, StoreError, split_key_value};

impl StateStore {
    /// Stores the volume received from the CreateRequest
    #[instrument(skip_all, fields(%volume.id))]
    pub(crate) async fn create_volume(&self, volume: CreateVolume) -> Result<()> {
        let opts = Vec::<VolumeDriverOpts>::try_from(&volume)?;
        let volume = Volume::try_from(volume)?;

        self.handle
            .for_write(move |writer| {
                let modified = diesel::query_dsl::methods::FilterDsl::filter(
                    insert_into(volumes::table)
                        .values(&volume)
                        .on_conflict(volumes::id)
                        .do_update()
                        .set(&volume),
                    volumes::status.eq(VolumeStatus::Missing),
                )
                .execute(writer)?;

                if modified > 0 {
                    insert_or_ignore_into(volume_driver_opts::table)
                        .values(opts)
                        .execute(writer)?;
                }

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Returns `true` if the volume exists in the store with [`VolumeStatus::Missing`].
    #[instrument(skip(self))]
    pub(crate) async fn is_volume_missing(&self, id: Uuid) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    Volume::find_id(&SqlUuid::new(id))
                        .filter(volumes::status.eq(VolumeStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }

    /// Updates the status of a volume
    #[instrument(skip(self))]
    pub(crate) async fn update_volume_status(&self, id: Uuid, status: VolumeStatus) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    Volume::find_id(&SqlUuid::new(id))
                        .filter(volumes::status.ne(VolumeStatus::Missing)),
                )
                .set(volumes::status.eq(status))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Delete the [`Volume`] with the given [`id`](Uuid).
    #[instrument(skip(self))]
    pub(crate) async fn delete_volume(&self, id: Uuid) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = delete(Volume::find_id(&SqlUuid::new(id))).execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    pub(crate) async fn load_volumes_to_publish(&mut self) -> Result<Vec<SqlUuid>> {
        self.load_volumes_in_state(VolumeStatus::Received).await
    }

    #[instrument(skip(self))]
    pub(crate) async fn load_volumes_in_state(&self, state: VolumeStatus) -> Result<Vec<SqlUuid>> {
        let volumes = self
            .handle
            .for_read(move |reader| {
                let volumes = volumes::table
                    .select(volumes::id)
                    .filter(volumes::status.eq(state))
                    .load::<SqlUuid>(reader)?;

                Ok(volumes)
            })
            .await?;

        Ok(volumes)
    }

    /// Fetches an volume by id
    #[instrument(skip(self))]
    pub(crate) async fn find_volume(&self, id: Uuid) -> Result<Option<VolumeResource>> {
        let volume = self
            .handle
            .for_read(move |reader| {
                let Some(volume): Option<Volume> = Volume::query()
                    .filter(volumes::id.eq(SqlUuid::new(id)))
                    .filter(volumes::status.ne(VolumeStatus::Missing))
                    .first(reader)
                    .optional()?
                else {
                    return Ok(None);
                };

                let driver = volume.driver.ok_or_else(|| {
                    HandleError::from_app(StoreError::Conversion {
                        ctx: format!("missing driver for volume {}", volume.id),
                    })
                })?;
                let reclaim_policy = volume.reclaim_policy.ok_or_else(|| {
                    HandleError::from_app(StoreError::Conversion {
                        ctx: format!("missing reclaim_policy for volume {}", volume.id),
                    })
                })?;

                let driver_opts: HashMap<String, String> = volume_driver_opts::table
                    .filter(volume_driver_opts::volume_id.eq(&SqlUuid::new(id)))
                    .load::<VolumeDriverOpts>(reader)?
                    .into_iter()
                    .map(|opt| (opt.name, opt.value))
                    .collect();

                Ok(Some(VolumeResource::new(
                    ContainerVolume::new(*volume.id, driver, driver_opts),
                    reclaim_policy,
                )))
            })
            .await?;

        Ok(volume)
    }

    /// Fetches an volume by id
    #[instrument(skip(self))]
    pub(crate) async fn check_volume_exists(&self, id: Uuid) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    Volume::find_id(&SqlUuid::new(id))
                        .filter(volumes::status.ne(VolumeStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }
}

impl TryFrom<CreateVolume> for Volume {
    type Error = StoreError;

    fn try_from(
        CreateVolume {
            id,
            deployment_id: _,
            driver,
            options: _,
            reclaim_policy,
        }: CreateVolume,
    ) -> std::result::Result<Self, Self::Error> {
        let reclaim_policy = reclaim_policy
            .map(ReclaimPolicy::try_from)
            .transpose()
            .map_err(|ctx| StoreError::Conversion { ctx })?
            .unwrap_or_default();

        let volume = Self {
            id: SqlUuid::new(id),
            status: VolumeStatus::default(),
            driver: Some(driver),
            reclaim_policy: Some(reclaim_policy),
        };

        Ok(volume)
    }
}

impl TryFrom<&CreateVolume> for Vec<VolumeDriverOpts> {
    type Error = StoreError;

    fn try_from(value: &CreateVolume) -> std::result::Result<Self, Self::Error> {
        let volume_id = SqlUuid::new(value.id);

        value
            .options
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|s| {
                split_key_value(s)
                    .map(|(name, value)| VolumeDriverOpts {
                        volume_id,
                        name: name.to_string(),
                        // NOTE: Default to empty string, this is a sane approach even if the
                        //       behaviour is not directly specified in the Docker docs.
                        value: value.unwrap_or_default().to_string(),
                    })
                    .ok_or(StoreError::ParseKeyValue {
                        ctx: "volume driver options",
                        value: s.to_string(),
                    })
            })
            .try_collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::requests::ReqUuid;
    use crate::requests::volume::tests::create_volume_req;

    use super::*;

    use edgehog_store::db;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    async fn find_volume(store: &StateStore, id: Uuid) -> Option<Volume> {
        store
            .handle
            .for_read(move |reader| {
                Volume::query()
                    .filter(volumes::id.eq(SqlUuid::new(id)))
                    .first(reader)
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await
            .unwrap()
    }

    impl StateStore {
        pub(crate) async fn volume_opts(&self, volume_id: Uuid) -> Result<Vec<VolumeDriverOpts>> {
            let volume = self
                .handle
                .for_read(move |reader| {
                    let volume: Vec<VolumeDriverOpts> = volume_driver_opts::table
                        .filter(volume_driver_opts::volume_id.eq(SqlUuid::new(volume_id)))
                        .load(reader)?;

                    Ok(volume)
                })
                .await?;

            Ok(volume)
        }
    }

    #[tokio::test]
    async fn should_store() {
        let tmp = TempDir::with_prefix("store_volume").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let volume_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let volume = CreateVolume {
            id: ReqUuid(volume_id),
            deployment_id: ReqUuid(deployment_id),
            driver: "local".to_string(),
            options: Some(
                ["device=tmpfs", "o=size=100m,uid=1000", "type=tmpfs"]
                    .map(str::to_string)
                    .to_vec(),
            ),
            reclaim_policy: None,
        };
        store.create_volume(volume).await.unwrap();

        let res = find_volume(&store, volume_id).await.unwrap();

        let exp = Volume {
            id: SqlUuid::new(volume_id),
            status: VolumeStatus::Received,
            driver: Some("local".to_string()),
            reclaim_policy: Some(ReclaimPolicy::default()),
        };

        assert_eq!(res, exp);

        let volume_opts = store.volume_opts(volume_id).await.unwrap();

        assert_eq!(
            volume_opts,
            vec![
                VolumeDriverOpts {
                    volume_id: SqlUuid::new(volume_id),
                    name: "device".to_string(),
                    value: "tmpfs".to_string()
                },
                VolumeDriverOpts {
                    volume_id: SqlUuid::new(volume_id),
                    name: "o".to_string(),
                    value: "size=100m,uid=1000".to_string()
                },
                VolumeDriverOpts {
                    volume_id: SqlUuid::new(volume_id),
                    name: "type".to_string(),
                    value: "tmpfs".to_string()
                }
            ]
        );
    }

    #[tokio::test]
    async fn should_store_empty_option() {
        let tmp = TempDir::with_prefix("store_volume").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let volume = create_volume_req(deployment_id);
        store.create_volume(volume.clone()).await.unwrap();

        let res = find_volume(&store, volume.id.0).await.unwrap();

        let exp = Volume {
            id: SqlUuid::new(volume.id.0),
            status: VolumeStatus::Received,
            driver: Some("local".to_string()),
            reclaim_policy: Some(ReclaimPolicy::default()),
        };

        assert_eq!(res, exp);

        let volume_id = volume.id.0;

        let volume_opts = store.volume_opts(volume_id).await.unwrap();

        assert_eq!(
            volume_opts,
            vec![
                VolumeDriverOpts {
                    volume_id: SqlUuid::new(volume_id),
                    name: "device".to_string(),
                    value: "tmpfs".to_string()
                },
                VolumeDriverOpts {
                    volume_id: SqlUuid::new(volume_id),
                    name: "empty".to_string(),
                    value: String::new()
                },
                VolumeDriverOpts {
                    volume_id: SqlUuid::new(volume_id),
                    name: "o".to_string(),
                    value: "size=100m,uid=1000".to_string()
                },
                VolumeDriverOpts {
                    volume_id: SqlUuid::new(volume_id),
                    name: "type".to_string(),
                    value: "tmpfs".to_string()
                },
            ]
        );
    }

    #[tokio::test]
    async fn should_update() {
        let tmp = TempDir::with_prefix("update_volume").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let volume_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let volume = CreateVolume {
            id: ReqUuid(volume_id),
            deployment_id: ReqUuid(deployment_id),
            driver: "local".to_string(),
            options: Some(
                ["device=tmpfs", "o=size=100m,uid=1000", "type=tmpfs"]
                    .map(str::to_string)
                    .to_vec(),
            ),
            reclaim_policy: None,
        };
        store.create_volume(volume).await.unwrap();

        store
            .update_volume_status(volume_id, VolumeStatus::Published)
            .await
            .unwrap();

        let res = find_volume(&store, volume_id).await.unwrap();

        let exp = Volume {
            id: SqlUuid::new(volume_id),
            status: VolumeStatus::Published,
            driver: Some("local".to_string()),
            reclaim_policy: Some(ReclaimPolicy::default()),
        };

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn check_volume_exists() {
        let tmp = TempDir::with_prefix("check_volume_exists").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let volume = create_volume_req(deployment_id);
        store.create_volume(volume.clone()).await.unwrap();

        assert!(store.check_volume_exists(volume.id.0).await.unwrap());
    }
}
