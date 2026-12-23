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

//! Structure to handle the SQLite store.
//!
//! ## Concurrency
//!
//! It handles concurrency by having a shared Mutex for the writer part and a per instance reader.
//! To have a new reader you need to open a new connection to the database.
//!
//! We pass a mutable reference to the connection to a [`FnOnce`]. If the closure panics the
//! connection will be lost and needs to be recreated.

use std::{
    error::Error,
    fmt::Debug,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use deadpool::managed::{BuildError, Pool, PoolError};
use diesel::{Connection, ConnectionError, SqliteConnection, connection::SimpleConnection};
use diesel_migrations::MigrationHarness;
use tokio::{sync::Mutex, task::JoinError};
use tracing::instrument;

type DynError = Box<dyn Error + Send + Sync>;
/// Result for the [`HandleError`] returned by the [`Handle`].
pub type Result<T> = std::result::Result<T, HandleError>;

/// Handler error
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum HandleError {
    /// couldn't open database with non UTF-8 path: {0}
    NonUtf8Path(PathBuf),
    /// couldn't join database task
    Join(#[from] JoinError),
    /// error returned while building the reader pool
    PoolBuilder(#[from] BuildError),
    /// error returned while creating the writer connection
    Writer(#[from] ManagerError),
    /// error returned while getting a reader connection
    Reader(#[from] PoolError<ManagerError>),
    /// couldn't execute the query
    Query(#[from] diesel::result::Error),
    /// couldn't run pending migrations
    Migrations(#[source] DynError),
    /// wrong number of rows updated, expected {exp} but modified {modified}
    UpdateRows {
        /// Number of rows modified.
        modified: usize,
        /// Expected number or rows.
        exp: usize,
    },
    /// error returned by the application: {0:#}
    #[error(transparent)]
    Application(DynError),
}

impl HandleError {
    /// Creates an [`HandleError::Application`] error.
    pub fn from_app(error: impl Into<DynError>) -> Self {
        Self::Application(error.into())
    }
}

impl HandleError {
    /// Check the result of the number of rows a query modified
    pub fn check_modified(modified: usize, exp: usize) -> Result<()> {
        if modified != exp {
            Err(HandleError::UpdateRows { exp, modified })
        } else {
            Ok(())
        }
    }
}

/// Read and write connection to the database
#[derive(Clone)]
pub struct Handle {
    /// Write handle to the database
    writer: Arc<Mutex<SqliteConnection>>,
    /// Per task/thread reader
    readers: Pool<Manager>,
}

impl Handle {
    /// Create a new instance by connecting to the file with default options
    #[instrument(skip_all)]
    pub async fn open(db_file: impl AsRef<Path>) -> Result<Self> {
        Self::with_options(db_file, SqliteOpts::default()).await
    }

    /// Create a new instance by connecting to the file
    #[instrument(skip_all)]
    pub async fn with_options(db_file: impl AsRef<Path>, options: SqliteOpts) -> Result<Self> {
        let db_path = db_file.as_ref();
        let db_str: String = db_path
            .to_str()
            .ok_or_else(|| HandleError::NonUtf8Path(db_path.to_path_buf()))
            .map(str::to_string)?;

        let manager = Manager {
            db_file: db_str,
            options,
        };

        let mut writer = manager.establish(false).await?;

        let writer = tokio::task::spawn_blocking(move || -> Result<SqliteConnection> {
            writer
                .run_pending_migrations(crate::schema::RUNTIME_MIGRATIONS)
                .map_err(HandleError::Migrations)?;

            #[cfg(feature = "containers")]
            {
                writer
                    .run_pending_migrations(crate::schema::CONTAINER_MIGRATIONS)
                    .map_err(HandleError::Migrations)?;
            }

            Ok(writer)
        })
        .await??;

        let readers = Pool::builder(manager)
            .max_size(options.max_pool_size.get())
            .build()?;

        Ok(Self {
            writer: Arc::new(Mutex::new(writer)),
            readers,
        })
    }

    /// Passes the reader to a callback to execute a query.
    #[instrument(skip_all)]
    pub async fn for_read<F, O>(&self, f: F) -> Result<O>
    where
        F: FnOnce(&mut SqliteConnection) -> Result<O> + Send + 'static,
        O: Send + 'static,
    {
        let mut reader = self.readers.get().await?;

        // If this task panics (the error is returned) the connection would still be null
        tokio::task::spawn_blocking(move || (f)(&mut reader)).await?
    }

    /// Passes the writer to a callback with a transaction already started.
    #[instrument(skip_all)]
    pub async fn for_write<F, O>(&self, f: F) -> Result<O>
    where
        F: FnOnce(&mut SqliteConnection) -> Result<O> + Send + 'static,
        O: Send + 'static,
    {
        let mut writer = Arc::clone(&self.writer).lock_owned().await;

        tokio::task::spawn_blocking(move || writer.transaction(|writer| (f)(writer))).await?
    }
}

impl Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle")
            .field("db_path", &self.readers.manager().db_file)
            .finish_non_exhaustive()
    }
}

/// Options for the SQLite connection
#[derive(Debug, Clone, Copy)]
pub struct SqliteOpts {
    max_pool_size: NonZeroUsize,
    busy_timeout: Duration,
    cache_size: i16,
    max_page_count: u32,
    journal_size_limit: u64,
    wal_autocheckpoint: u32,
}

impl SqliteOpts {
    /// Setter for the max pool size
    pub fn set_max_pool_size(&mut self, max_pool_size: NonZeroUsize) {
        self.max_pool_size = max_pool_size;
    }

    /// Setter for the busy timeout
    pub fn set_busy_timeout(&mut self, busy_timeout: Duration) {
        self.busy_timeout = busy_timeout;
    }

    /// Setter for the max page count
    pub fn set_max_page_count(&mut self, max_page_count: u32) {
        self.max_page_count = max_page_count;
    }

    /// Setter for the journal size limit
    pub fn set_journal_size_limit(&mut self, journal_size_limit: u64) {
        self.journal_size_limit = journal_size_limit;
    }

    /// Setter for the WAL auto-checkpoint
    pub fn set_wal_autocheckpoint(&mut self, wal_autocheckpoint: u32) {
        self.wal_autocheckpoint = wal_autocheckpoint;
    }
}

impl Default for SqliteOpts {
    fn default() -> Self {
        const DEFAULT_POOL_SIZE: NonZeroUsize = match NonZeroUsize::new(4) {
            Some(size) => size,
            None => unreachable!(),
        };
        // 2 gib (assumes 4096 page size)
        const DEFAULT_MAX_PAGE_COUNT: u32 = 2 * (1024 * 1024 * 1024) / 4096;

        Self {
            max_pool_size: std::thread::available_parallelism().unwrap_or(DEFAULT_POOL_SIZE),
            busy_timeout: Duration::from_secs(5),
            // 2 kib
            cache_size: -2 * 1024,
            // 2 gib (assumes 4096 page size)
            max_page_count: DEFAULT_MAX_PAGE_COUNT,
            // 64 mib
            journal_size_limit: 64 * 1024 * 1024,
            // 1000 pages
            wal_autocheckpoint: 1000,
        }
    }
}

struct Manager {
    db_file: String,
    options: SqliteOpts,
}

impl Manager {
    async fn establish(&self, reader: bool) -> std::result::Result<SqliteConnection, ManagerError> {
        let options = self.options;
        let db_file = self.db_file.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn =
                SqliteConnection::establish(&db_file).map_err(|err| ManagerError::Connection {
                    db_file: db_file.to_string(),
                    backtrace: err,
                })?;

            conn.batch_execute("PRAGMA journal_mode = wal;")?;
            conn.batch_execute("PRAGMA foreign_keys = true;")?;
            conn.batch_execute("PRAGMA synchronous = NORMAL;")?;
            conn.batch_execute("PRAGMA auto_vacuum = INCREMENTAL;")?;
            conn.batch_execute("PRAGMA temp_store = MEMORY;")?;
            // NOTE: Safe to format since we handle the options, do not pass strings.
            conn.batch_execute(&format!(
                "PRAGMA busy_timeout = {};",
                options.busy_timeout.as_millis()
            ))?;
            conn.batch_execute(&format!("PRAGMA cache_size = {};", options.cache_size))?;
            conn.batch_execute(&format!(
                "PRAGMA max_page_count = {};",
                options.max_page_count
            ))?;
            conn.batch_execute(&format!(
                "PRAGMA journal_size_limit = {};",
                options.journal_size_limit
            ))?;
            conn.batch_execute(&format!(
                "PRAGMA wal_autocheckpoint = {};",
                options.wal_autocheckpoint
            ))?;

            if reader {
                conn.batch_execute("PRAGMA query_only = ON;")?;
            } else {
                // See: https://sqlite.org/pragma.html#pragma_optimize
                conn.batch_execute("PRAGMA optimize=0x10002;")?;
            }

            Ok(conn)
        })
        .await?
    }
}

impl deadpool::managed::Manager for Manager {
    type Type = diesel::sqlite::SqliteConnection;

    type Error = ManagerError;

    async fn create(&self) -> std::result::Result<Self::Type, Self::Error> {
        self.establish(true).await
    }

    async fn recycle(
        &self,
        _obj: &mut Self::Type,
        _metrics: &deadpool::managed::Metrics,
    ) -> deadpool::managed::RecycleResult<Self::Error> {
        Ok(())
    }
}

/// Error returned while creating a connection
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ManagerError {
    /// Couldn't connect to the database {db_file}
    #[error("couldn't connect to the database {db_file}")]
    Connection {
        /// Connection to the database file
        db_file: String,
        /// Underling connection error
        #[source]
        backtrace: ConnectionError,
    },
    /// Couldn't join database task
    #[error("couldn't join database task")]
    Join(#[from] JoinError),
    /// Couldn't execute the query
    #[error("couldn't execute the query")]
    Query(#[from] diesel::result::Error),
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn should_open_db() {
        let tmp = TempDir::with_prefix("should_open").unwrap();

        Handle::open(&tmp.path().join("database.db")).await.unwrap();
    }

    #[cfg(feature = "containers")]
    #[test]
    fn should_migrate_missing_resources_and_roundtrip() {
        use std::borrow::Cow;

        use diesel::{
            ExpressionMethods, HasQuery, QueryDsl, RunQueryDsl, SelectableHelper, sql_query,
            sql_types::Text,
        };
        use diesel_migrations::MigrationHarness;
        use uuid::Uuid;

        use crate::conversions::SqlUuid;
        use crate::models::containers::{
            container::{Container, ContainerStatus},
            device_mapping::{DeviceMapping, DeviceMappingStatus},
            device_request::{DeviceRequest, DeviceRequestStatus},
            file_bind::{EnvFile, EnvFileStatus, FileBind, FileBindStatus, TargetType},
            image::{Image, ImageStatus, PullPolicy},
            network::{Network, NetworkStatus},
            network_options::{NetworkOptions, NetworkOptionsStatus},
            secret::{Secret, SecretStatus},
            secret_ref::{SecretRef, SecretRefStatus},
            volume::{ReclaimPolicy, Volume, VolumeStatus},
        };
        use crate::schema::containers::{
            container_device_mappings, container_device_requests, container_env_files,
            container_file_binds, container_networks, container_volumes, containers,
            deployment_containers, device_mappings, device_requests, env_files, file_binds, images,
            network_options, networks, secret_refs, secrets, volumes,
        };

        let tmp = TempDir::with_prefix("missing_resources_migration").unwrap();
        let db_file = tmp.path().join("database.db");
        let mut conn = SqliteConnection::establish(db_file.to_str().unwrap()).unwrap();
        conn.batch_execute("PRAGMA foreign_keys = true;").unwrap();

        let migrations = conn
            .pending_migrations(crate::schema::CONTAINER_MIGRATIONS)
            .unwrap();
        let last_idx = migrations
            .iter()
            .position(|m| m.name().to_string().contains("missing_resources"))
            .unwrap();
        for migration in &migrations[..last_idx] {
            conn.run_migration(migration).unwrap();
        }

        // Existing non-missing resources
        let existing_img_id = SqlUuid::new(Uuid::from_u128(1));
        let existing_net_id = SqlUuid::new(Uuid::from_u128(2));
        let existing_vol_id = SqlUuid::new(Uuid::from_u128(3));
        let existing_dm_id = SqlUuid::new(Uuid::from_u128(4));
        let existing_dr_id = SqlUuid::new(Uuid::from_u128(5));
        let existing_fb_id = SqlUuid::new(Uuid::from_u128(6));
        let existing_ef_id = SqlUuid::new(Uuid::from_u128(7));
        let existing_net_opt_id = SqlUuid::new(Uuid::from_u128(19));
        let existing_secret_id = SqlUuid::new(Uuid::from_u128(21));
        let existing_secret_ref_id = SqlUuid::new(Uuid::from_u128(22));
        let container_with_missing_deps_id = SqlUuid::new(Uuid::from_u128(8));
        let container_with_missing_img_id = SqlUuid::new(Uuid::from_u128(9));
        let deployment_id = SqlUuid::new(Uuid::from_u128(10));

        // Missing resources
        let missing_img_id = SqlUuid::new(Uuid::from_u128(11));
        let missing_net_id = SqlUuid::new(Uuid::from_u128(12));
        let missing_vol_id = SqlUuid::new(Uuid::from_u128(13));
        let missing_dm_id = SqlUuid::new(Uuid::from_u128(14));
        let missing_dr_id = SqlUuid::new(Uuid::from_u128(15));
        let missing_fb_id = SqlUuid::new(Uuid::from_u128(16));
        let missing_ef_id = SqlUuid::new(Uuid::from_u128(17));
        let missing_container_id = SqlUuid::new(Uuid::from_u128(18));

        diesel::insert_into(images::table)
            .values((
                images::id.eq(existing_img_id),
                images::local_id.eq(Some("local-img")),
                images::status.eq(ImageStatus::Pulled),
                images::reference.eq("docker.io/library/alpine:latest"),
                images::registry_auth.eq(Some("auth-token")),
                images::pull_policy.eq(PullPolicy::Always),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(networks::table)
            .values((
                networks::id.eq(existing_net_id),
                networks::local_id.eq(Some("local-net")),
                networks::status.eq(NetworkStatus::Created),
                networks::driver.eq("bridge"),
                networks::internal.eq(true),
                networks::enable_ipv6.eq(false),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(volumes::table)
            .values((
                volumes::id.eq(existing_vol_id),
                volumes::status.eq(VolumeStatus::Created),
                volumes::driver.eq("local"),
                volumes::reclaim_policy.eq(ReclaimPolicy::Retain),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(device_mappings::table)
            .values((
                device_mappings::id.eq(existing_dm_id),
                device_mappings::status.eq(DeviceMappingStatus::Published),
                device_mappings::path_on_host.eq("/dev/host0"),
                device_mappings::path_in_container.eq("/dev/ctr0"),
                device_mappings::cgroup_permissions.eq(Some("rwm")),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(device_requests::table)
            .values((
                device_requests::id.eq(existing_dr_id),
                device_requests::status.eq(DeviceRequestStatus::Published),
                device_requests::driver.eq(Some("nvidia")),
                device_requests::count.eq(Some(2i64)),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(file_binds::table)
            .values((
                file_binds::id.eq(existing_fb_id),
                file_binds::status.eq(FileBindStatus::Published),
                file_binds::target_id.eq("fb-target"),
                file_binds::target_type.eq(TargetType::Storage),
                file_binds::mountpoint.eq("/etc/config"),
                file_binds::options.eq(Some("ro")),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(env_files::table)
            .values((
                env_files::id.eq(existing_ef_id),
                env_files::status.eq(EnvFileStatus::Published),
                env_files::target_id.eq("ef-target"),
                env_files::target_type.eq(TargetType::Storage),
            ))
            .execute(&mut conn)
            .unwrap();

        diesel::insert_into(containers::table)
            .values((
                containers::id.eq(container_with_missing_deps_id),
                containers::image_id.eq(Some(existing_img_id)),
                containers::status.eq(ContainerStatus::Published),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(containers::table)
            .values((
                containers::id.eq(container_with_missing_img_id),
                containers::image_id.eq(None::<SqlUuid>),
                containers::status.eq(ContainerStatus::Received),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(crate::schema::containers::deployments::table)
            .values((
                crate::schema::containers::deployments::id.eq(deployment_id),
                crate::schema::containers::deployments::status
                    .eq(crate::models::containers::deployment::DeploymentStatus::Received),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(network_options::table)
            .values((
                network_options::id.eq(existing_net_opt_id),
                network_options::container_id.eq(container_with_missing_deps_id),
                network_options::network_id.eq(existing_net_id),
                network_options::status.eq(NetworkOptionsStatus::Published),
                network_options::ipv4_address.eq(Some("172.20.30.33")),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(secrets::table)
            .values((
                secrets::id.eq(existing_secret_id),
                secrets::status.eq(SecretStatus::Published),
                secrets::content.eq(b"existing-secret".as_slice()),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(secret_refs::table)
            .values((
                secret_refs::id.eq(existing_secret_ref_id),
                secret_refs::status.eq(SecretRefStatus::Published),
                secret_refs::secret_id.eq(existing_secret_id),
                secret_refs::container_id.eq(container_with_missing_deps_id),
                secret_refs::target.eq("my_secret"),
            ))
            .execute(&mut conn)
            .unwrap();

        // Populate old *_missing_* tables via raw SQL
        sql_query("INSERT INTO container_missing_images (container_id, image_id) VALUES (?, ?)")
            .bind::<diesel::sql_types::Binary, _>(container_with_missing_img_id)
            .bind::<diesel::sql_types::Binary, _>(missing_img_id)
            .execute(&mut conn)
            .unwrap();
        sql_query(
            "INSERT INTO container_missing_networks (container_id, network_id) VALUES (?, ?)",
        )
        .bind::<diesel::sql_types::Binary, _>(container_with_missing_deps_id)
        .bind::<diesel::sql_types::Binary, _>(missing_net_id)
        .execute(&mut conn)
        .unwrap();
        sql_query("INSERT INTO container_missing_volumes (container_id, volume_id) VALUES (?, ?)")
            .bind::<diesel::sql_types::Binary, _>(container_with_missing_deps_id)
            .bind::<diesel::sql_types::Binary, _>(missing_vol_id)
            .execute(&mut conn)
            .unwrap();
        sql_query("INSERT INTO container_missing_device_mappings (container_id, device_mapping_id) VALUES (?, ?)")
            .bind::<diesel::sql_types::Binary, _>(container_with_missing_deps_id)
            .bind::<diesel::sql_types::Binary, _>(missing_dm_id)
            .execute(&mut conn)
            .unwrap();
        sql_query("INSERT INTO container_missing_device_requests (container_id, device_request_id) VALUES (?, ?)")
            .bind::<diesel::sql_types::Binary, _>(container_with_missing_deps_id)
            .bind::<diesel::sql_types::Binary, _>(missing_dr_id)
            .execute(&mut conn)
            .unwrap();
        sql_query(
            "INSERT INTO container_missing_file_binds (container_id, file_bind_id) VALUES (?, ?)",
        )
        .bind::<diesel::sql_types::Binary, _>(container_with_missing_deps_id)
        .bind::<diesel::sql_types::Binary, _>(missing_fb_id)
        .execute(&mut conn)
        .unwrap();
        sql_query(
            "INSERT INTO container_missing_env_files (container_id, env_file_id) VALUES (?, ?)",
        )
        .bind::<diesel::sql_types::Binary, _>(container_with_missing_deps_id)
        .bind::<diesel::sql_types::Binary, _>(missing_ef_id)
        .execute(&mut conn)
        .unwrap();
        sql_query("INSERT INTO deployment_missing_containers (deployment_id, container_id, idx) VALUES (?, ?, ?)")
            .bind::<diesel::sql_types::Binary, _>(deployment_id)
            .bind::<diesel::sql_types::Binary, _>(missing_container_id)
            .bind::<diesel::sql_types::BigInt, _>(0)
            .execute(&mut conn)
            .unwrap();

        // Run the missing_resources migration
        conn.run_pending_migrations(crate::schema::CONTAINER_MIGRATIONS)
            .unwrap();

        #[derive(diesel::QueryableByName)]
        struct TableName {
            #[diesel(sql_type = Text)]
            name: String,
        }

        let missing_tables: Vec<TableName> = sql_query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE '%missing%'",
        )
        .load(&mut conn)
        .unwrap();
        assert_eq!(
            missing_tables
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            Vec::<&str>::new()
        );

        // Verify pre-existing rows retained exact column values (no column swaps)
        let img: Image = Image::query()
            .filter(images::id.eq(existing_img_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            img,
            Image {
                id: existing_img_id,
                local_id: Some("local-img".to_string()),
                status: ImageStatus::Pulled,
                registry_auth: Some("auth-token".to_string()),
                reference: Some("docker.io/library/alpine:latest".to_string()),
                pull_policy: Some(PullPolicy::Always),
            }
        );

        let net: Network = Network::query()
            .filter(networks::id.eq(existing_net_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            net,
            Network {
                id: existing_net_id,
                local_id: Some("local-net".to_string()),
                status: NetworkStatus::Created,
                driver: Some("bridge".to_string()),
                internal: Some(true),
                enable_ipv6: Some(false),
                enable_ipv4: None,
                ipam_driver: None,
            }
        );

        let vol: Volume = Volume::query()
            .filter(volumes::id.eq(existing_vol_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            vol,
            Volume {
                id: existing_vol_id,
                status: VolumeStatus::Created,
                driver: Some("local".to_string()),
                reclaim_policy: Some(ReclaimPolicy::Retain),
            }
        );

        let dm: DeviceMapping = DeviceMapping::query()
            .filter(device_mappings::id.eq(existing_dm_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            dm,
            DeviceMapping {
                id: existing_dm_id,
                status: DeviceMappingStatus::Published,
                cgroup_permissions: Some("rwm".to_string()),
                path_on_host: Some("/dev/host0".to_string()),
                path_in_container: Some("/dev/ctr0".to_string()),
            }
        );

        let dr: DeviceRequest = DeviceRequest::query()
            .filter(device_requests::id.eq(existing_dr_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            dr,
            DeviceRequest {
                id: existing_dr_id,
                status: DeviceRequestStatus::Published,
                driver: Some("nvidia".to_string()),
                count: Some(2),
            }
        );

        let fb: FileBind = FileBind::query()
            .filter(file_binds::id.eq(existing_fb_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            fb,
            FileBind {
                id: existing_fb_id,
                status: FileBindStatus::Published,
                options: Some("ro".into()),
                target_id: Some("fb-target".into()),
                target_type: Some(TargetType::Storage),
                mountpoint: Some("/etc/config".into()),
            }
        );

        let ef: EnvFile = EnvFile::query()
            .filter(env_files::id.eq(existing_ef_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            ef,
            EnvFile {
                id: existing_ef_id,
                status: EnvFileStatus::Published,
                target_id: Some("ef-target".into()),
                target_type: Some(TargetType::Storage),
            }
        );

        let net_opt: NetworkOptions = network_options::table
            .filter(network_options::id.eq(existing_net_opt_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(net_opt.id, existing_net_opt_id);
        assert_eq!(net_opt.container_id, container_with_missing_deps_id);
        assert_eq!(net_opt.network_id, existing_net_id);
        assert_eq!(net_opt.status, NetworkOptionsStatus::Published);
        assert_eq!(net_opt.ipv4_address.as_deref(), Some("172.20.30.33"));

        let sec: Secret = Secret::query()
            .filter(secrets::id.eq(existing_secret_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            sec,
            Secret {
                id: existing_secret_id,
                status: SecretStatus::Published,
                content: Some(Cow::Borrowed(b"existing-secret")),
            }
        );

        let sref: SecretRef = SecretRef::query()
            .filter(secret_refs::id.eq(existing_secret_ref_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            sref,
            SecretRef {
                id: existing_secret_ref_id,
                status: SecretRefStatus::Published,
                secret_id: existing_secret_id,
                container_id: container_with_missing_deps_id,
                target: Cow::Borrowed("my_secret"),
                uid: None,
                gid: None,
                mode: None,
            }
        );

        // Verify migrated Missing placeholders and links
        let m_img: Image = Image::query()
            .filter(images::id.eq(missing_img_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_img, Image::missing(missing_img_id));
        let linked_img: Option<SqlUuid> = containers::table
            .filter(containers::id.eq(container_with_missing_img_id))
            .select(containers::image_id)
            .first(&mut conn)
            .unwrap();
        assert_eq!(linked_img, Some(missing_img_id));

        let m_net: Network = Network::query()
            .filter(networks::id.eq(missing_net_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_net, Network::missing(missing_net_id));
        let linked_net: SqlUuid = container_networks::table
            .filter(container_networks::container_id.eq(container_with_missing_deps_id))
            .select(container_networks::network_id)
            .first(&mut conn)
            .unwrap();
        assert_eq!(linked_net, missing_net_id);

        let m_vol: Volume = Volume::query()
            .filter(volumes::id.eq(missing_vol_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_vol, Volume::missing(missing_vol_id));
        let linked_vol: SqlUuid = container_volumes::table
            .filter(container_volumes::container_id.eq(container_with_missing_deps_id))
            .select(container_volumes::volume_id)
            .first(&mut conn)
            .unwrap();
        assert_eq!(linked_vol, missing_vol_id);

        let m_dm: DeviceMapping = DeviceMapping::query()
            .filter(device_mappings::id.eq(missing_dm_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_dm, DeviceMapping::missing(missing_dm_id));
        let linked_dm: SqlUuid = container_device_mappings::table
            .filter(container_device_mappings::container_id.eq(container_with_missing_deps_id))
            .select(container_device_mappings::device_mapping_id)
            .first(&mut conn)
            .unwrap();
        assert_eq!(linked_dm, missing_dm_id);

        let m_dr: DeviceRequest = DeviceRequest::query()
            .filter(device_requests::id.eq(missing_dr_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_dr, DeviceRequest::missing(missing_dr_id));
        let linked_dr: SqlUuid = container_device_requests::table
            .filter(container_device_requests::container_id.eq(container_with_missing_deps_id))
            .select(container_device_requests::device_request_id)
            .first(&mut conn)
            .unwrap();
        assert_eq!(linked_dr, missing_dr_id);

        let m_fb: FileBind = FileBind::query()
            .filter(file_binds::id.eq(missing_fb_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_fb, FileBind::missing(missing_fb_id));
        let linked_fb: SqlUuid = container_file_binds::table
            .filter(container_file_binds::container_id.eq(container_with_missing_deps_id))
            .select(container_file_binds::file_bind_id)
            .first(&mut conn)
            .unwrap();
        assert_eq!(linked_fb, missing_fb_id);

        let m_ef: EnvFile = EnvFile::query()
            .filter(env_files::id.eq(missing_ef_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_ef, EnvFile::missing(missing_ef_id));
        let linked_ef: SqlUuid = container_env_files::table
            .filter(container_env_files::container_id.eq(container_with_missing_deps_id))
            .select(container_env_files::env_file_id)
            .first(&mut conn)
            .unwrap();
        assert_eq!(linked_ef, missing_ef_id);

        let m_ctr: Container = containers::table
            .filter(containers::id.eq(missing_container_id))
            .select(Container::as_select())
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_ctr, Container::missing(missing_container_id));
        let linked_ctr: (SqlUuid, i64) = deployment_containers::table
            .filter(deployment_containers::deployment_id.eq(deployment_id))
            .select((
                deployment_containers::container_id,
                deployment_containers::idx,
            ))
            .first(&mut conn)
            .unwrap();
        assert_eq!(linked_ctr, (missing_container_id, 0));

        // Verify ON DELETE RESTRICT prevents deleting referenced resources
        assert!(
            diesel::delete(images::table.filter(images::id.eq(missing_img_id)))
                .execute(&mut conn)
                .is_err()
        );
        assert!(
            diesel::delete(networks::table.filter(networks::id.eq(missing_net_id)))
                .execute(&mut conn)
                .is_err()
        );
        assert!(
            diesel::delete(volumes::table.filter(volumes::id.eq(missing_vol_id)))
                .execute(&mut conn)
                .is_err()
        );
        assert!(
            diesel::delete(device_mappings::table.filter(device_mappings::id.eq(missing_dm_id)))
                .execute(&mut conn)
                .is_err()
        );
        assert!(
            diesel::delete(device_requests::table.filter(device_requests::id.eq(missing_dr_id)))
                .execute(&mut conn)
                .is_err()
        );
        assert!(
            diesel::delete(file_binds::table.filter(file_binds::id.eq(missing_fb_id)))
                .execute(&mut conn)
                .is_err()
        );
        assert!(
            diesel::delete(env_files::table.filter(env_files::id.eq(missing_ef_id)))
                .execute(&mut conn)
                .is_err()
        );

        // Insert network_options referencing missing container & missing network to verify down.sql
        let missing_net_opt_id = SqlUuid::new(Uuid::from_u128(20));
        diesel::insert_into(network_options::table)
            .values((
                network_options::id.eq(missing_net_opt_id),
                network_options::container_id.eq(missing_container_id),
                network_options::network_id.eq(missing_net_id),
                network_options::status.eq(NetworkOptionsStatus::Published),
            ))
            .execute(&mut conn)
            .unwrap();

        // Insert missing secret & secret_ref referencing missing container & missing secret
        let missing_secret_id = SqlUuid::new(Uuid::from_u128(23));
        let missing_secret_ref_id = SqlUuid::new(Uuid::from_u128(24));
        diesel::insert_into(secrets::table)
            .values(Secret::missing(missing_secret_id))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(secret_refs::table)
            .values((
                secret_refs::id.eq(missing_secret_ref_id),
                secret_refs::status.eq(SecretRefStatus::Published),
                secret_refs::secret_id.eq(missing_secret_id),
                secret_refs::container_id.eq(missing_container_id),
                secret_refs::target.eq("missing_secret"),
            ))
            .execute(&mut conn)
            .unwrap();

        // Verify ON DELETE RESTRICT prevents deleting referenced missing secret
        assert!(
            diesel::delete(secrets::table.filter(secrets::id.eq(missing_secret_id)))
                .execute(&mut conn)
                .is_err()
        );

        // Verify reversible down + up roundtrip with PRAGMA foreign_keys = true
        conn.revert_last_migration(crate::schema::CONTAINER_MIGRATIONS)
            .unwrap();
        conn.revert_last_migration(crate::schema::CONTAINER_MIGRATIONS)
            .unwrap();
        conn.run_pending_migrations(crate::schema::CONTAINER_MIGRATIONS)
            .unwrap();

        let m_img_after: Image = Image::query()
            .filter(images::id.eq(missing_img_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_img_after, Image::missing(missing_img_id));

        let ctr_after: Container = containers::table
            .filter(containers::id.eq(container_with_missing_img_id))
            .select(Container::as_select())
            .first(&mut conn)
            .unwrap();
        assert_eq!(ctr_after.id, container_with_missing_img_id);
        assert_eq!(ctr_after.image_id, Some(missing_img_id));
        assert_eq!(ctr_after.status, ContainerStatus::Received);

        let m_net_after: Network = Network::query()
            .filter(networks::id.eq(missing_net_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_net_after, Network::missing(missing_net_id));

        let m_vol_after: Volume = Volume::query()
            .filter(volumes::id.eq(missing_vol_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(m_vol_after, Volume::missing(missing_vol_id));

        let dr_after: DeviceRequest = DeviceRequest::query()
            .filter(device_requests::id.eq(existing_dr_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(dr_after, dr);

        let ef_after: EnvFile = EnvFile::query()
            .filter(env_files::id.eq(existing_ef_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(ef_after, ef);

        let net_opt_after: NetworkOptions = network_options::table
            .filter(network_options::id.eq(existing_net_opt_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(net_opt_after, net_opt);

        let sec_after: Secret = Secret::query()
            .filter(secrets::id.eq(existing_secret_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(sec_after, sec);

        let sref_after: SecretRef = SecretRef::query()
            .filter(secret_refs::id.eq(existing_secret_ref_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(sref_after, sref);
    }

    #[cfg(feature = "containers")]
    #[test]
    fn should_migrate_network_additional_fields_and_roundtrip() {
        use diesel::{ExpressionMethods, HasQuery, QueryDsl, RunQueryDsl};
        use diesel_migrations::MigrationHarness;
        use uuid::Uuid;

        use crate::conversions::SqlUuid;
        use crate::models::containers::network::{
            Network, NetworkIpamConfig, NetworkIpamOption, NetworkLabel, NetworkStatus,
        };
        use crate::schema::containers::{
            network_ipam_configs, network_ipam_options, network_labels, networks,
        };

        let tmp = TempDir::with_prefix("network_additional_fields_migration").unwrap();
        let db_file = tmp.path().join("database.db");
        let mut conn = SqliteConnection::establish(db_file.to_str().unwrap()).unwrap();
        conn.batch_execute("PRAGMA foreign_keys = true;").unwrap();

        let migrations = conn
            .pending_migrations(crate::schema::CONTAINER_MIGRATIONS)
            .unwrap();
        let last_idx = migrations
            .iter()
            .position(|m| m.name().to_string().contains("network_additional_fields"))
            .unwrap();
        for migration in &migrations[..last_idx] {
            conn.run_migration(migration).unwrap();
        }

        let pre_existing_id = SqlUuid::new(Uuid::from_u128(1));
        diesel::insert_into(networks::table)
            .values((
                networks::id.eq(pre_existing_id),
                networks::local_id.eq(Some("local-net")),
                networks::status.eq(NetworkStatus::Created),
                networks::driver.eq(Some("bridge")),
                networks::internal.eq(Some(true)),
                networks::enable_ipv6.eq(Some(false)),
            ))
            .execute(&mut conn)
            .unwrap();

        conn.run_pending_migrations(crate::schema::CONTAINER_MIGRATIONS)
            .unwrap();

        let pre_existing: Network = Network::query()
            .filter(networks::id.eq(pre_existing_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(
            pre_existing,
            Network {
                id: pre_existing_id,
                local_id: Some("local-net".to_string()),
                status: NetworkStatus::Created,
                driver: Some("bridge".to_string()),
                internal: Some(true),
                enable_ipv6: Some(false),
                enable_ipv4: None,
                ipam_driver: None,
            }
        );

        let new_net_id = SqlUuid::new(Uuid::from_u128(2));
        let new_net = Network {
            id: new_net_id,
            local_id: None,
            status: NetworkStatus::Received,
            driver: Some("bridge".to_string()),
            internal: Some(false),
            enable_ipv6: Some(true),
            enable_ipv4: Some(false),
            ipam_driver: Some("default".to_string()),
        };
        diesel::insert_into(networks::table)
            .values(&new_net)
            .execute(&mut conn)
            .unwrap();

        let ipam_cfg = NetworkIpamConfig {
            network_id: new_net_id,
            idx: 0,
            subnet: Some("172.28.0.0/16".to_string()),
            ip_range: Some("172.28.5.0/24".to_string()),
            gateway: Some("172.28.5.254".to_string()),
        };
        diesel::insert_into(network_ipam_configs::table)
            .values(&ipam_cfg)
            .execute(&mut conn)
            .unwrap();

        let ipam_opt = NetworkIpamOption {
            network_id: new_net_id,
            name: "opt".to_string(),
            value: "val".to_string(),
        };
        diesel::insert_into(network_ipam_options::table)
            .values(&ipam_opt)
            .execute(&mut conn)
            .unwrap();

        let label = NetworkLabel {
            network_id: new_net_id,
            key: "env".to_string(),
            value: "prod".to_string(),
        };
        diesel::insert_into(network_labels::table)
            .values(&label)
            .execute(&mut conn)
            .unwrap();

        // Deleting parent network cascades to child tables
        diesel::delete(networks::table.filter(networks::id.eq(new_net_id)))
            .execute(&mut conn)
            .unwrap();
        assert_eq!(
            network_ipam_configs::table
                .filter(network_ipam_configs::network_id.eq(new_net_id))
                .load::<NetworkIpamConfig>(&mut conn)
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            network_ipam_options::table
                .filter(network_ipam_options::network_id.eq(new_net_id))
                .load::<NetworkIpamOption>(&mut conn)
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            network_labels::table
                .filter(network_labels::network_id.eq(new_net_id))
                .load::<NetworkLabel>(&mut conn)
                .unwrap()
                .len(),
            0
        );

        // Insert again to verify reversible down + up roundtrip with PRAGMA foreign_keys = true
        diesel::insert_into(networks::table)
            .values(&new_net)
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(network_ipam_configs::table)
            .values(&ipam_cfg)
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(network_ipam_options::table)
            .values(&ipam_opt)
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(network_labels::table)
            .values(&label)
            .execute(&mut conn)
            .unwrap();

        conn.revert_last_migration(crate::schema::CONTAINER_MIGRATIONS)
            .unwrap();
        conn.run_pending_migrations(crate::schema::CONTAINER_MIGRATIONS)
            .unwrap();

        let after: Network = Network::query()
            .filter(networks::id.eq(pre_existing_id))
            .first(&mut conn)
            .unwrap();
        assert_eq!(after, pre_existing);
    }
}
