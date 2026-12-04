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

use std::path::{Path, PathBuf};

use eyre::Context;
use tracing::{info, instrument};

/// Storage directories
#[derive(Debug)]
pub(crate) struct StoreDirs {
    pub(crate) store_dir: PathBuf,
}

impl StoreDirs {
    /// Initialize the store directory.
    #[instrument]
    pub(crate) async fn create(store_dir: PathBuf) -> eyre::Result<Self> {
        let store_dir = Self::resolve_dir(&store_dir).await?;

        Ok(Self { store_dir })
    }

    /// Creates and resolves the directory.
    #[instrument]
    async fn resolve_dir(dir: &Path) -> eyre::Result<PathBuf> {
        tokio::fs::create_dir_all(&dir)
            .await
            .wrap_err_with(|| format!("couldn't create directory"))?;

        let dir = tokio::fs::canonicalize(&dir)
            .await
            .wrap_err_with(|| format!("couldn't canonicalize directory"))?;

        info!(dir = %dir.display(), "using directory");

        Ok(dir)
    }

    /// Directory for the dynamic configuration
    #[instrument(skip_all)]
    pub(crate) async fn create_dynamic_config(store_dir: &Path) -> eyre::Result<PathBuf> {
        let dir = store_dir.join("config");

        Self::resolve_dir(&dir).await
    }

    /// Directory for the dynamic configuration
    pub(crate) async fn dynamic_config(self) -> eyre::Result<PathBuf> {
        Self::create_dynamic_config(&self.store_dir).await
    }

    /// OTA download directory.
    #[instrument(skip_all)]
    pub(crate) async fn download_directory(
        &self,
        download_dir: Option<PathBuf>,
    ) -> eyre::Result<PathBuf> {
        let download_dir = download_dir.unwrap_or_else(|| self.store_dir.join("download"));

        Self::resolve_dir(&download_dir).await
    }

    /// File transfer storage directory.
    #[instrument(skip_all)]
    pub(crate) async fn file_store(self, file_store: Option<PathBuf>) -> eyre::Result<PathBuf> {
        let file_store = file_store.unwrap_or_else(|| self.store_dir.join("file-store"));

        Self::resolve_dir(&file_store).await
    }
}
