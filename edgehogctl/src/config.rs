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

use std::io;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{WrapErr, eyre};
use edgehog_config::ConfigFile;
use edgehog_config::sdk::DeviceSdkConfig;
use tracing::{debug, info, trace};

pub(crate) const DEFAULT_CONFIG_PATHS: [&str; 2] =
    ["edgehog-config.toml", "/etc/edgehog/config.toml"];

#[derive(Debug, Clone, Default)]
pub(crate) struct EdgehogConfig {
    file: ConfigFile,
    source: Option<PathBuf>,
}

impl EdgehogConfig {
    #[cfg(test)]
    pub(crate) fn from_file(file: ConfigFile) -> Self {
        Self { file, source: None }
    }

    pub(crate) async fn load(path: Option<&Path>) -> eyre::Result<Self> {
        match path {
            Some(path) => {
                let file = read_config_file(path).await?;
                debug!(path = %path.display(), "loaded configuration file");

                Ok(Self {
                    file,
                    source: Some(path.to_path_buf()),
                })
            }
            None => Self::load_from_paths(&DEFAULT_CONFIG_PATHS).await,
        }
    }

    async fn load_from_paths(paths: &[impl AsRef<Path>]) -> eyre::Result<Self> {
        for path in paths {
            let path = path.as_ref();
            match tokio::fs::read_to_string(path).await {
                Ok(content) => {
                    let file: ConfigFile = toml::from_str(&content).wrap_err_with(|| {
                        format!("couldn't parse config file {}", path.display())
                    })?;

                    info!(path = %path.display(), "using configuration file");

                    return Ok(Self {
                        file,
                        source: Some(path.to_path_buf()),
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    trace!(path = %path.display(), "configuration file not found");
                }
                Err(err) => {
                    return Err(err)
                        .wrap_err_with(|| format!("couldn't read config file {}", path.display()));
                }
            }
        }

        debug!("no configuration file found");

        Ok(Self::default())
    }

    pub(crate) fn source(&self) -> Option<&Path> {
        self.source.as_deref()
    }

    pub(crate) fn astarte_device_sdk(&self) -> Option<&DeviceSdkConfig> {
        self.file.astarte_device_sdk.as_ref()
    }

    pub(crate) fn store_directory(&self) -> eyre::Result<&Path> {
        self.file.store_directory.as_deref().ok_or_else(|| match &self.source {
            Some(path) => eyre!(
                "missing `store_directory` in configuration file {}",
                path.display()
            ),
            None => eyre!(
                "missing `store_directory` (no configuration file found at {}; pass `--config <PATH>`)",
                DEFAULT_CONFIG_PATHS.join(" or ")
            ),
        })
    }

    pub(crate) fn file_transfer_storage_dir(&self) -> eyre::Result<PathBuf> {
        if let Some(dir) = self
            .file
            .file_transfer
            .as_ref()
            .and_then(|ft| ft.storage_dir.as_ref())
        {
            return Ok(dir.clone());
        }

        self.store_directory().map(|dir| dir.join("file-store"))
    }
}

async fn read_config_file(path: &Path) -> eyre::Result<ConfigFile> {
    let content = tokio::fs::read_to_string(path)
        .await
        .wrap_err_with(|| format!("couldn't read config file {}", path.display()))?;

    toml::from_str(&content)
        .wrap_err_with(|| format!("couldn't parse config file {}", path.display()))
}

#[cfg(test)]
mod tests {
    use edgehog_config::file_transfer::FileTransferConfig;
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn load_explicit_config_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("edgehog.toml");
        tokio::fs::write(
            &path,
            r#"
store_directory = "/var/lib/edgehog"

[astarte_device_sdk]
realm = "test"
device_id = "dev-1"
pairing_url = "http://api.astarte.localhost/pairing"
"#,
        )
        .await
        .unwrap();

        let config = EdgehogConfig::load(Some(&path)).await.unwrap();
        assert_eq!(config.source(), Some(path.as_path()));
        assert_eq!(
            config.store_directory().unwrap(),
            Path::new("/var/lib/edgehog")
        );
        let sdk = config.astarte_device_sdk().unwrap();
        assert_eq!(sdk.realm.as_deref(), Some("test"));
        assert_eq!(sdk.device_id.as_deref(), Some("dev-1"));
    }

    #[tokio::test]
    async fn load_explicit_missing_and_invalid_config_errors() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.toml");
        let err = EdgehogConfig::load(Some(&missing)).await.unwrap_err();
        assert!(err.to_string().contains("couldn't read config file"));

        let invalid = dir.path().join("invalid.toml");
        tokio::fs::write(&invalid, "not = [valid").await.unwrap();
        let err = EdgehogConfig::load(Some(&invalid)).await.unwrap_err();
        assert!(err.to_string().contains("couldn't parse config file"));
    }

    #[tokio::test]
    async fn load_from_paths_priority_and_fallback() {
        let dir = TempDir::new().unwrap();
        let first = dir.path().join("first.toml");
        let second = dir.path().join("second.toml");

        tokio::fs::write(&second, r#"store_directory = "/from/second""#)
            .await
            .unwrap();

        // Fallback to second when first is missing
        let cfg = EdgehogConfig::load_from_paths(&[&first, &second])
            .await
            .unwrap();
        assert_eq!(cfg.source(), Some(second.as_path()));
        assert_eq!(cfg.store_directory().unwrap(), Path::new("/from/second"));

        // First wins when both exist
        tokio::fs::write(&first, r#"store_directory = "/from/first""#)
            .await
            .unwrap();
        let cfg = EdgehogConfig::load_from_paths(&[&first, &second])
            .await
            .unwrap();
        assert_eq!(cfg.source(), Some(first.as_path()));
        assert_eq!(cfg.store_directory().unwrap(), Path::new("/from/first"));

        // Empty default when none exist
        let third = dir.path().join("third.toml");
        let fourth = dir.path().join("fourth.toml");
        let cfg = EdgehogConfig::load_from_paths(&[&third, &fourth])
            .await
            .unwrap();
        assert_eq!(cfg.source(), None);
        assert!(cfg.store_directory().is_err());
    }

    #[tokio::test]
    async fn store_directory_error_messages() {
        let empty = EdgehogConfig::default();
        let err = empty.store_directory().unwrap_err();
        assert!(err.to_string().contains("--config <PATH>"));

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("empty.toml");
        tokio::fs::write(&path, "").await.unwrap();
        let loaded = EdgehogConfig::load(Some(&path)).await.unwrap();
        let err = loaded.store_directory().unwrap_err();
        assert!(err.to_string().contains(&path.display().to_string()));
    }

    #[test]
    fn file_transfer_storage_dir_resolution() {
        let custom = EdgehogConfig::from_file(ConfigFile {
            store_directory: Some(PathBuf::from("/var/lib/edgehog")),
            file_transfer: Some(FileTransferConfig {
                storage_dir: Some(PathBuf::from("/custom/ft")),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(
            custom.file_transfer_storage_dir().unwrap(),
            PathBuf::from("/custom/ft")
        );

        let fallback = EdgehogConfig::from_file(ConfigFile {
            store_directory: Some(PathBuf::from("/var/lib/edgehog")),
            ..Default::default()
        });
        assert_eq!(
            fallback.file_transfer_storage_dir().unwrap(),
            PathBuf::from("/var/lib/edgehog/file-store")
        );

        let missing = EdgehogConfig::default();
        assert!(missing.file_transfer_storage_dir().is_err());
    }
}
