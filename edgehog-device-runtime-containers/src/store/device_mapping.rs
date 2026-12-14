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

use diesel::dsl::exists;
use diesel::{ExpressionMethods, QueryDsl, RunQueryDsl, delete, insert_into, select, update};
use edgehog_store::conversions::SqlUuid;
use edgehog_store::db::HandleError;
use edgehog_store::models::QueryModel;
use edgehog_store::models::containers::device_mapping::{DeviceMapping, DeviceMappingStatus};
use edgehog_store::schema::containers::device_mappings;
use tracing::instrument;
use uuid::Uuid;

use crate::requests::device_mapping::CreateDeviceMapping;

use super::{Result, StateStore, StoreError};

impl StateStore {
    /// Stores the device mapping received from the CreateRequest
    #[instrument(skip_all, fields(%create_device_mapping.id))]
    pub(crate) async fn create_device_mapping(
        &self,
        create_device_mapping: CreateDeviceMapping,
    ) -> Result<()> {
        let dm_value = DeviceMapping::from(create_device_mapping);

        self.handle
            .for_write(move |writer| {
                diesel::query_dsl::methods::FilterDsl::filter(
                    insert_into(device_mappings::table)
                        .values(&dm_value)
                        .on_conflict(device_mappings::id)
                        .do_update()
                        .set(&dm_value),
                    device_mappings::status.eq(DeviceMappingStatus::Missing),
                )
                .execute(writer)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Returns `true` if the device mapping exists in the store with [`DeviceMappingStatus::Missing`].
    #[instrument(skip(self))]
    pub(crate) async fn is_device_mapping_missing(&self, device_mapping_id: Uuid) -> Result<bool> {
        self.handle
            .for_read(move |reader| {
                select(exists(
                    DeviceMapping::find_id(&SqlUuid::new(device_mapping_id))
                        .filter(device_mappings::status.eq(DeviceMappingStatus::Missing)),
                ))
                .get_result::<bool>(reader)
                .map_err(HandleError::Query)
            })
            .await
            .map_err(StoreError::Handle)
    }

    /// Updates the state of a device_mapping
    #[instrument(skip(self))]
    pub(crate) async fn update_device_mapping_status(
        &self,
        device_mapping_id: Uuid,
        status: DeviceMappingStatus,
    ) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = update(
                    DeviceMapping::find_id(&SqlUuid::new(device_mapping_id))
                        .filter(device_mappings::status.ne(DeviceMappingStatus::Missing)),
                )
                .set(device_mappings::status.eq(status))
                .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Deletes a [`DeviceMapping`]
    #[instrument(skip(self))]
    pub(crate) async fn delete_device_mapping(&self, device_mapping_id: Uuid) -> Result<()> {
        self.handle
            .for_write(move |writer| {
                let updated = delete(DeviceMapping::find_id(&SqlUuid::new(device_mapping_id)))
                    .execute(writer)?;

                HandleError::check_modified(updated, 1)?;

                Ok(())
            })
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    pub(crate) async fn load_device_mappings_to_publish(&self) -> Result<Vec<SqlUuid>> {
        let device_mappings = self
            .handle
            .for_read(move |reader| {
                let device_mappings = device_mappings::table
                    .select(device_mappings::id)
                    .filter(device_mappings::status.eq(DeviceMappingStatus::Received))
                    .load::<SqlUuid>(reader)?;

                Ok(device_mappings)
            })
            .await?;

        Ok(device_mappings)
    }
}

impl From<CreateDeviceMapping> for DeviceMapping {
    fn from(
        CreateDeviceMapping {
            id,
            deployment_id: _,
            path_on_host,
            path_in_container,
            c_group_permissions,
        }: CreateDeviceMapping,
    ) -> Self {
        Self {
            id: SqlUuid::new(id),
            status: DeviceMappingStatus::default(),
            cgroup_permissions: c_group_permissions.and_then(|s| s.into()),
            path_on_host: Some(path_on_host),
            path_in_container: Some(path_in_container),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::requests::{OptString, ReqUuid};

    use super::*;

    use diesel::OptionalExtension;
    use edgehog_store::db;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    async fn find_device_mapping(store: &StateStore, id: Uuid) -> Option<DeviceMapping> {
        use diesel::HasQuery;

        store
            .handle
            .for_read(move |reader| {
                DeviceMapping::query()
                    .filter(device_mappings::id.eq(SqlUuid::new(id)))
                    .first::<DeviceMapping>(reader)
                    .optional()
                    .map_err(HandleError::Query)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn should_store() {
        let tmp = TempDir::with_prefix("store_device_mapping").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let device_mapping_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let device_mapping = CreateDeviceMapping {
            id: ReqUuid(device_mapping_id),
            deployment_id: ReqUuid(deployment_id),
            path_on_host: "/dev/tty12".to_string(),
            path_in_container: "/dev/tty12".to_string(),
            c_group_permissions: Some(OptString::from("mvr".to_string())),
        };
        store.create_device_mapping(device_mapping).await.unwrap();

        let res = find_device_mapping(&store, device_mapping_id)
            .await
            .unwrap();

        let exp = DeviceMapping {
            id: SqlUuid::new(device_mapping_id),
            status: DeviceMappingStatus::Received,
            cgroup_permissions: Some("mvr".to_string()),
            path_on_host: Some("/dev/tty12".to_string()),
            path_in_container: Some("/dev/tty12".to_string()),
        };

        assert_eq!(res, exp);
    }

    #[tokio::test]
    async fn should_update() {
        let tmp = TempDir::with_prefix("update_device_mapping").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let device_mapping_id = Uuid::new_v4();
        let deployment_id = Uuid::new_v4();
        let device_mapping = CreateDeviceMapping {
            id: ReqUuid(device_mapping_id),
            deployment_id: ReqUuid(deployment_id),
            path_on_host: "/dev/tty12".to_string(),
            path_in_container: "/dev/tty12".to_string(),
            c_group_permissions: Some(OptString::from("mvr".to_string())),
        };
        store.create_device_mapping(device_mapping).await.unwrap();

        store
            .update_device_mapping_status(device_mapping_id, DeviceMappingStatus::Published)
            .await
            .unwrap();

        let res = find_device_mapping(&store, device_mapping_id)
            .await
            .unwrap();

        let exp = DeviceMapping {
            id: SqlUuid::new(device_mapping_id),
            status: DeviceMappingStatus::Published,
            cgroup_permissions: Some("mvr".to_string()),
            path_on_host: Some("/dev/tty12".to_string()),
            path_in_container: Some("/dev/tty12".to_string()),
        };

        assert_eq!(res, exp);
    }
}
