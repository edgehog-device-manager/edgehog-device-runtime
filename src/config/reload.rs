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

use edgehog_service::service::config::ConfigEvent;
use tokio::sync::watch;
use tracing::{error, info};

use crate::DeviceRuntimeOptions;
use crate::controller::actor::Actor;

use super::load_additional_info;
use super::loader::ConfigRepository;

/// Reloads the Configuration
pub(crate) struct ConfigReload {
    config: ConfigRepository,
    wait_for_first: bool,
    tx: watch::Sender<Option<DeviceRuntimeOptions>>,
}

impl ConfigReload {
    pub(crate) fn new(
        config: ConfigRepository,
        wait_for_first: bool,
        tx: watch::Sender<Option<DeviceRuntimeOptions>>,
    ) -> Self {
        Self {
            config,
            wait_for_first,
            tx,
        }
    }

    async fn update_config(&mut self, force: bool) -> Result<(), eyre::Error> {
        let mut config = self.config.resolve_configs();

        load_additional_info(&mut config).await?;

        match DeviceRuntimeOptions::try_from(config) {
            Ok(config) => match config.setup_dirs().await {
                Ok(config) => {
                    self.tx.send_if_modified(|current| match current {
                        Some(current) => {
                            let modified = force || *current != config;

                            *current = config;

                            if modified {
                                info!("reload the configuration");
                            }

                            modified
                        }
                        None => {
                            *current = Some(config);

                            true
                        }
                    });
                }
                Err(error) => {
                    error!(%error, "couldn't setup store directories");
                }
            },
            Err(error) => {
                error!(%error, "invalid device configuration");
            }
        }

        Ok(())
    }
}

impl Actor for ConfigReload {
    type Msg = ConfigEvent;

    fn task() -> &'static str {
        "config-reload"
    }

    async fn init(&mut self) -> eyre::Result<()> {
        if !self.wait_for_first || self.config.has_dynamic() {
            info!("loading initial configuration");

            self.update_config(false).await?;
        }

        Ok(())
    }

    async fn handle(
        &mut self,
        _cancel: &tokio_util::sync::CancellationToken,
        msg: Self::Msg,
    ) -> eyre::Result<()> {
        let force = match msg {
            ConfigEvent::Put { path, config } => {
                self.config.add_dynamic(path, *config);
                false
            }
            ConfigEvent::Delete { path } => {
                self.config.rm_dynamic(path);
                false
            }
            ConfigEvent::Reload => {
                if let Err(error) = self.config.reload().await {
                    error!(%error, "couldn't reload configuration files");
                    return Ok(());
                }
                true
            }
        };

        self.update_config(force).await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use edgehog_config::ConfigFile;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use crate::AstarteOptions;
    use crate::config::loader::CustomConfig;

    use super::*;

    fn valid_config_toml(realm: &str, store_dir: &Path) -> String {
        format!(
            r#"
astarte_library = "astarte-device-sdk"
store_directory = {:?}

[astarte_device_sdk]
realm = {:?}
device_id = "device-uuid-1234"
credentials_secret = "secret-token-xyz"
pairing_url = "https://astarte.example.com/pairing"
"#,
            store_dir, realm
        )
    }

    async fn setup_repo(
        dir: &Path,
        realm: &str,
    ) -> eyre::Result<(ConfigRepository, std::path::PathBuf)> {
        let store_dir = dir.join("store");
        let dynamic_dir = store_dir.join("config");
        tokio::fs::create_dir_all(&dynamic_dir).await?;

        tokio::fs::write(
            dir.join("config.toml"),
            valid_config_toml(realm, &store_dir),
        )
        .await?;

        let mut repo = ConfigRepository::with_overrides(ConfigFile::default());
        repo.read_configs(&Some(CustomConfig::Dir(dir.to_path_buf())))
            .await?;
        repo.read_dynamic(&dynamic_dir).await?;

        Ok((repo, dynamic_dir))
    }

    #[tokio::test]
    async fn reload_same_configuration() -> eyre::Result<()> {
        let dir = TempDir::with_prefix("reload_same_cfg")?;
        let (repo, dynamic_dir) = setup_repo(dir.path(), "test-realm").await?;

        let (tx, mut rx) = watch::channel(None);
        let mut actor = ConfigReload::new(repo, false, tx);
        actor.init().await?;

        assert!(rx.has_changed()?);
        let initial = rx.borrow_and_update().clone().unwrap();

        let cancel = CancellationToken::new();

        // Put with an empty dynamic config produces identical options -> should not notify
        actor
            .handle(
                &cancel,
                ConfigEvent::Put {
                    path: dynamic_dir.join("50-empty.toml"),
                    config: Box::new(ConfigFile::default()),
                },
            )
            .await?;
        assert!(!rx.has_changed()?);

        // Reload with identical configuration -> must force notification with same options
        actor.handle(&cancel, ConfigEvent::Reload).await?;
        assert!(rx.has_changed()?);
        assert_eq!(rx.borrow_and_update().as_ref(), Some(&initial));

        Ok(())
    }

    #[tokio::test]
    async fn reload_picks_up_disk_changes() -> eyre::Result<()> {
        let dir = TempDir::with_prefix("reload_disk_changes")?;
        let (repo, dynamic_dir) = setup_repo(dir.path(), "initial-realm").await?;
        let store_dir = dir.path().join("store");

        let (tx, mut rx) = watch::channel(None);
        let mut actor = ConfigReload::new(repo, false, tx);
        actor.init().await?;
        let _ = rx.borrow_and_update();

        // Update static config.toml and add a dynamic config file on disk
        tokio::fs::write(
            dir.path().join("config.toml"),
            valid_config_toml("updated-realm", &store_dir),
        )
        .await?;
        tokio::fs::write(
            dynamic_dir.join("50-telemetry.toml"),
            r#"
[[telemetry_config]]
interface_name = "io.edgehog.devicemanager.SystemStatus"
enabled = true
period = 30
"#,
        )
        .await?;

        let cancel = CancellationToken::new();
        actor.handle(&cancel, ConfigEvent::Reload).await?;

        assert!(rx.has_changed()?);
        let updated = rx.borrow_and_update().clone().unwrap();

        match &updated.astarte_library {
            AstarteOptions::Sdk(sdk) => assert_eq!(sdk.realm, "updated-realm"),
            #[allow(unreachable_patterns)]
            _ => panic!("expected AstarteOptions::Sdk"),
        }
        assert_eq!(updated.telemetry_config.len(), 1);
        assert_eq!(
            updated.telemetry_config[0].interface_name,
            "io.edgehog.devicemanager.SystemStatus"
        );

        Ok(())
    }

    #[tokio::test]
    async fn reload_starts_when_waiting_for_first() -> eyre::Result<()> {
        let dir = TempDir::with_prefix("reload_wait_for_first")?;
        let (repo, _dynamic_dir) = setup_repo(dir.path(), "test-realm").await?;

        let (tx, mut rx) = watch::channel(None);
        let mut actor = ConfigReload::new(repo, true, tx);
        actor.init().await?;

        assert!(rx.borrow().is_none());

        let cancel = CancellationToken::new();
        actor.handle(&cancel, ConfigEvent::Reload).await?;

        assert!(rx.has_changed()?);
        assert!(rx.borrow_and_update().is_some());

        Ok(())
    }

    #[tokio::test]
    async fn reload_invalid_toml_does_not_crash_or_notify() -> eyre::Result<()> {
        let dir = TempDir::with_prefix("reload_invalid_toml")?;
        let (repo, _dynamic_dir) = setup_repo(dir.path(), "test-realm").await?;

        let (tx, mut rx) = watch::channel(None);
        let mut actor = ConfigReload::new(repo, false, tx);
        actor.init().await?;
        let _ = rx.borrow_and_update();

        tokio::fs::write(dir.path().join("config.toml"), "invalid = = toml").await?;

        let cancel = CancellationToken::new();
        actor.handle(&cancel, ConfigEvent::Reload).await?;

        assert!(!rx.has_changed()?);

        Ok(())
    }
}
