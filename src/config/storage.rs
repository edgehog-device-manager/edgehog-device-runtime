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

//! Configuration for the storage directories used by Edgehog.

use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use eyre::Context;
use tracing::{info, instrument};

/// You need to still create the storage directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeedCreate;

/// Storage directory already created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Created;

/// Storage directories
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDirs<S = Created> {
    store_dir: PathBuf,
    _marker: PhantomData<S>,
}

impl<S> StoreDirs<S> {
    pub(crate) fn store_dir(&self) -> &PathBuf {
        &self.store_dir
    }

    // Creates and resolves the directory.
    #[instrument(skip_all, fields(dir = %dir.display()))]
    async fn resolve_dir(dir: &Path) -> eyre::Result<PathBuf> {
        tokio::fs::create_dir_all(&dir)
            .await
            .wrap_err("couldn't create directory")?;

        let dir = tokio::fs::canonicalize(&dir)
            .await
            .wrap_err("couldn't canonicalize directory")?;

        info!(dir = %dir.display(), "using directory");

        Ok(dir)
    }

    // Creates and resolves the file.
    //
    // On unix it will set the appropriate permissions.
    #[instrument(skip_all, fields(file = %file.display()))]
    async fn private_file(file: &Path) -> eyre::Result<PathBuf> {
        let mut opt = tokio::fs::File::options();

        #[cfg(unix)]
        {
            opt.mode(0o600);
        }

        let f = opt
            .read(true)
            .write(true)
            .create(true)
            .open(file)
            .await
            .wrap_err("couldn't open or create")?;

        #[cfg(unix)]
        {
            use std::fs::Permissions;
            use std::os::unix::fs::PermissionsExt;

            let perm = Permissions::from_mode(0o600);

            f.set_permissions(perm)
                .await
                .wrap_err("couldn't change permissions")?;
        }

        drop(f);

        let file = tokio::fs::canonicalize(file)
            .await
            .wrap_err("couldn't canonicalize the path")?;

        info!(file = %file.display(), "using file");

        Ok(file)
    }
}

impl StoreDirs<NeedCreate> {
    /// Configure a new instance.
    ///
    /// Make sure to call the create method.
    pub fn new(store_dir: PathBuf) -> Self {
        Self {
            store_dir,
            _marker: PhantomData,
        }
    }
    /// Assumes the store dir has already been created
    pub(crate) fn assume_created(self) -> StoreDirs<Created> {
        debug_assert_eq!(
            Some(self.store_dir().clone()),
            std::fs::canonicalize(&self.store_dir).ok(),
            "store directory not resolved"
        );

        StoreDirs {
            store_dir: self.store_dir,
            _marker: PhantomData,
        }
    }

    /// Initialize the store directory.
    #[instrument(skip_all)]
    pub async fn create(&self) -> eyre::Result<StoreDirs<Created>> {
        Self::resolve_dir(&self.store_dir)
            .await
            .map(|store_dir| StoreDirs {
                store_dir,
                _marker: PhantomData,
            })
    }
}

impl StoreDirs<Created> {
    /// Directory for the dynamic configuration
    #[instrument(skip_all)]
    pub(crate) async fn create_dynamic_config(store_dir: &Path) -> eyre::Result<PathBuf> {
        let dir = store_dir.join("config");

        Self::resolve_dir(&dir).await
    }

    /// Directory for the dynamic configuration
    #[cfg(feature = "service")]
    pub(crate) async fn dynamic_config(self) -> eyre::Result<PathBuf> {
        Self::create_dynamic_config(&self.store_dir).await
    }

    /// OTA download directory.
    #[instrument(skip_all)]
    #[cfg(all(feature = "zbus", target_os = "linux"))]
    pub(crate) async fn download_directory(
        &self,
        download_dir: Option<PathBuf>,
    ) -> eyre::Result<PathBuf> {
        let download_dir = download_dir.unwrap_or_else(|| self.store_dir.join("download"));

        Self::resolve_dir(&download_dir).await
    }

    /// File transfer storage directory.
    #[instrument(skip_all)]
    #[cfg(feature = "file-transfer")]
    pub(crate) async fn file_store(&self, file_store: Option<PathBuf>) -> eyre::Result<PathBuf> {
        let file_store = file_store.unwrap_or_else(|| self.store_dir.join("file-store"));

        Self::resolve_dir(&file_store).await
    }

    /// Edgehog state database.
    #[instrument(skip_all)]
    #[cfg(any(feature = "file-transfer", feature = "containers"))]
    pub(crate) async fn state_db(&self) -> eyre::Result<PathBuf> {
        let file = self.store_dir.join("state.db");

        Self::private_file(&file).await
    }

    /// Edgehog device database.
    #[instrument(skip_all)]
    pub(crate) async fn device_db(&self) -> eyre::Result<PathBuf> {
        let file = self.store_dir.join("database.db");

        Self::private_file(&file).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use tempfile::TempDir;

    use super::StoreDirs;

    pub(crate) async fn mock_store_dirs() -> (StoreDirs, TempDir) {
        let tmp_dir = TempDir::new().expect("failed to create tmp dir");

        let store = StoreDirs::new(tmp_dir.path().to_path_buf())
            .create()
            .await
            .expect("couln't create a store directory");

        (store, tmp_dir)
    }
}
