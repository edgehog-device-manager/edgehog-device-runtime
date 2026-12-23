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

//! Reusable test fixture for configuring and spawning `edgehog-device-runtime`.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use edgehog_config::sdk::{AstarteLibrary, DeviceSdkConfig};
use edgehog_config::{ConfigFile, Mergiable};
use eyre::{WrapErr, bail};
use serde::de::DeserializeOwned;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::astarte::AstarteClient;
use crate::env::{E2eEnv, generate_device_id};

const CONFLICTING_ENV_VARS: &[&str] = &[
    "EDGEHOG_REALM",
    "EDGEHOG_DEVICE_ID",
    "EDGEHOG_CREDENTIALS_SECRET",
    "EDGEHOG_PAIRING_TOKEN",
    "EDGEHOG_PAIRING_URL",
    "EDGEHOG_IGNORE_SSL",
    "EDGEHOG_STORE_DIR",
    "EDGEHOG_INTERFACES_DIR",
    "EDGEHOG_MSGHUB_ENDPOINT",
];

const DEFAULT_POLL_ATTEMPTS: usize = 30;
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Builder for configuring and launching a [`RuntimeFixture`].
#[derive(Debug, Clone)]
pub struct RuntimeFixtureBuilder {
    env: E2eEnv,
    device_id: Option<String>,
    config_overrides: ConfigFile,
    extra_env: Vec<(String, String)>,
    extra_args: Vec<String>,
}

impl RuntimeFixtureBuilder {
    /// Creates a builder from an explicit [`E2eEnv`].
    pub fn with_env(env: E2eEnv) -> Self {
        Self {
            env,
            device_id: None,
            config_overrides: ConfigFile::default(),
            extra_env: Vec::new(),
            extra_args: Vec::new(),
        }
    }

    /// Overrides the path to the pre-built `edgehog-device-runtime` binary.
    pub fn with_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.env.runtime_bin = path.into();
        self
    }

    /// Overrides the Astarte device ID used for this fixture.
    pub fn with_device_id(mut self, device_id: impl Into<String>) -> Self {
        self.device_id = Some(device_id.into());
        self
    }

    /// Merges additional [`ConfigFile`] overrides into the generated configuration.
    pub fn with_config(mut self, overrides: ConfigFile) -> Self {
        self.config_overrides.merge(overrides);
        self
    }

    /// Adds an environment variable passed to the spawned runtime process.
    pub fn with_env_var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_env.push((key.into(), value.into()));
        self
    }

    /// Appends an extra CLI argument passed to the spawned runtime process.
    pub fn with_arg(mut self, arg: impl Into<String>) -> Self {
        self.extra_args.push(arg.into());
        self
    }

    /// Builds the [`ConfigFile`] that will be serialized to disk for the runtime process.
    pub fn build_config(&self, device_id: &str, store_dir: PathBuf) -> eyre::Result<ConfigFile> {
        let pairing_url = self.env.pairing_url()?;

        let mut config = ConfigFile {
            astarte_library: Some(AstarteLibrary::AstarteDeviceSdk),
            astarte_device_sdk: Some(DeviceSdkConfig {
                realm: Some(self.env.realm.clone()),
                device_id: Some(device_id.to_string()),
                credentials_secret: self.env.credentials_secret.clone(),
                pairing_token: self.env.pairing_token.clone(),
                pairing_url: Some(pairing_url),
                ignore_ssl: Some(self.env.ignore_ssl),
            }),
            store_directory: Some(store_dir),
            ..Default::default()
        };

        config.merge(self.config_overrides.clone());

        Ok(config)
    }

    /// Waits for Astarte, writes the generated configuration file, and spawns `edgehog-device-runtime`.
    pub async fn start(self) -> eyre::Result<RuntimeFixture> {
        crate::init();

        let astarte = AstarteClient::new(&self.env)?;
        astarte.wait_for_cluster().await?;

        let device_id = self
            .device_id
            .clone()
            .or_else(|| self.env.device_id.clone())
            .unwrap_or_else(generate_device_id);

        let temp_dir =
            TempDir::with_prefix("e2e-test-").wrap_err("couldn't create temp directory")?;
        let store_dir = temp_dir.path().join("store");
        let config_path = temp_dir.path().join("config.toml");

        let config = self.build_config(&device_id, store_dir.clone())?;
        let toml_str =
            toml::to_string_pretty(&config).wrap_err("couldn't serialize config file")?;
        tokio::fs::write(&config_path, &toml_str)
            .await
            .wrap_err_with(|| format!("couldn't write config file to {}", config_path.display()))?;

        info!(
            binary = %self.env.runtime_bin.display(),
            config = %config_path.display(),
            %device_id,
            "spawning edgehog-device-runtime"
        );

        let mut cmd = Command::new(&self.env.runtime_bin);
        cmd.arg("--config").arg(&config_path);
        cmd.args(&self.extra_args);

        for key in CONFLICTING_ENV_VARS {
            cmd.env_remove(key);
        }
        cmd.envs(self.extra_env);

        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().wrap_err_with(|| {
            format!(
                "couldn't spawn edgehog-device-runtime at {}",
                self.env.runtime_bin.display()
            )
        })?;

        let stdout_task = spawn_log_reader(
            child.stdout.take(),
            device_id.clone(),
            "edgehog_runtime::stdout",
        );
        let stderr_task = spawn_log_reader(
            child.stderr.take(),
            device_id.clone(),
            "edgehog_runtime::stderr",
        );

        Ok(RuntimeFixture {
            child,
            stdout_task,
            stderr_task,
            device_id,
            astarte,
            config_path,
            store_dir,
            config,
            _temp_dir: temp_dir,
        })
    }
}

/// Manages a running `edgehog-device-runtime` subprocess and its isolated configuration/store.
#[derive(Debug)]
pub struct RuntimeFixture {
    // Keep `child` before `_temp_dir` so the process is killed before deleting temp files.
    child: Child,
    stdout_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
    device_id: String,
    astarte: AstarteClient,
    config_path: PathBuf,
    store_dir: PathBuf,
    config: ConfigFile,
    _temp_dir: TempDir,
}

impl RuntimeFixture {
    /// Creates a [`RuntimeFixtureBuilder`] initialized from the environment.
    pub fn builder() -> eyre::Result<RuntimeFixtureBuilder> {
        crate::init();

        let env = E2eEnv::from_env()?;
        Ok(RuntimeFixtureBuilder::with_env(env))
    }

    /// Convenience shortcut to start a [`RuntimeFixture`] with default settings from the environment.
    pub async fn start() -> eyre::Result<Self> {
        Self::builder()?.start().await
    }

    /// Returns the Astarte device ID used by this runtime instance.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Returns the Astarte HTTP client associated with this fixture.
    pub fn astarte(&self) -> &AstarteClient {
        &self.astarte
    }

    /// Returns the path to the generated TOML configuration file.
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Returns the path to the runtime's isolated store directory.
    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    /// Returns the resolved configuration written to disk.
    pub fn config(&self) -> &ConfigFile {
        &self.config
    }

    /// Checks that the runtime subprocess is still running, returning an error if it has exited.
    pub fn check_running(&mut self) -> eyre::Result<()> {
        if let Some(status) = self
            .child
            .try_wait()
            .wrap_err("couldn't poll runtime child process status")?
        {
            bail!(
                "edgehog-device-runtime (device_id={}) exited unexpectedly with {status}",
                self.device_id
            );
        }

        Ok(())
    }

    /// Polls Astarte for `interface` data until it deserializes and satisfies `predicate`.
    pub async fn wait_for_interface_data<T, F>(
        &mut self,
        interface: &str,
        mut predicate: F,
    ) -> eyre::Result<T>
    where
        T: DeserializeOwned,
        F: FnMut(&T) -> bool,
    {
        let mut interval = tokio::time::interval(DEFAULT_POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;

        let mut last_err = None;

        for attempt in 1..=DEFAULT_POLL_ATTEMPTS {
            self.check_running()?;

            match self
                .astarte
                .get_interface_data::<T>(&self.device_id, interface)
                .await
            {
                Ok(data) if predicate(&data) => return Ok(data),
                Ok(_) => {
                    debug!(
                        attempt,
                        max_attempts = DEFAULT_POLL_ATTEMPTS,
                        interface,
                        device_id = %self.device_id,
                        "interface data not complete yet"
                    );
                }
                Err(err) => {
                    debug!(
                        attempt,
                        max_attempts = DEFAULT_POLL_ATTEMPTS,
                        interface,
                        device_id = %self.device_id,
                        error = %err,
                        "interface poll attempt failed"
                    );
                    last_err = Some(err);
                }
            }

            if attempt < DEFAULT_POLL_ATTEMPTS {
                interval.tick().await;
            }
        }

        match last_err {
            Some(err) => Err(err.wrap_err(format!(
                "timed out waiting for interface {interface} after {DEFAULT_POLL_ATTEMPTS} attempts"
            ))),
            None => bail!(
                "interface {interface} did not satisfy predicate within {DEFAULT_POLL_ATTEMPTS} attempts"
            ),
        }
    }

    /// Polls Astarte for `interface` data until it is available and deserializes as `T`.
    pub async fn get_interface_data<T>(&mut self, interface: &str) -> eyre::Result<T>
    where
        T: DeserializeOwned,
    {
        self.wait_for_interface_data(interface, |_| true).await
    }

    /// Gracefully stops the runtime subprocess (sending `SIGTERM` on Unix) and waits for exit.
    pub async fn stop(mut self) -> eyre::Result<ExitStatus> {
        #[cfg(unix)]
        if let Some(pid) = self.child.id().and_then(|id| i32::try_from(id).ok())
            && let Some(pid) = rustix::process::Pid::from_raw(pid)
        {
            match rustix::process::kill_process(pid, rustix::process::Signal::TERM) {
                Ok(()) => {}
                Err(rustix::io::Errno::SRCH) => {}
                Err(err) => {
                    warn!(error = %err, "failed to send SIGTERM to edgehog-device-runtime");
                }
            }
        }

        #[cfg(not(unix))]
        let _ = self.child.kill().await;

        let status = match tokio::time::timeout(STOP_TIMEOUT, self.child.wait()).await {
            Ok(res) => res.wrap_err("couldn't wait for edgehog-device-runtime")?,
            Err(_) => {
                warn!("edgehog-device-runtime did not exit after SIGTERM, killing");
                self.child
                    .kill()
                    .await
                    .wrap_err("couldn't kill edgehog-device-runtime")?;
                self.child
                    .wait()
                    .await
                    .wrap_err("couldn't wait for killed edgehog-device-runtime")?
            }
        };

        Ok(status)
    }
}

impl Drop for RuntimeFixture {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        self.stdout_task.abort();
        self.stderr_task.abort();
    }
}

fn spawn_log_reader<R>(
    stream: Option<R>,
    device_id: String,
    stream_name: &'static str,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let Some(stream) = stream else {
            return;
        };

        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            debug!(stream = stream_name, %device_id, "{line}");
        }
    })
}

#[cfg(test)]
mod tests {
    use edgehog_config::forwarder::ForwarderConfig;
    use pretty_assertions::assert_eq;
    use tempfile::NamedTempFile;
    use url::Url;

    use super::*;

    fn test_env(bin: &Path) -> E2eEnv {
        E2eEnv {
            api_url: Url::parse("https://api.astarte.example.com").unwrap(),
            realm: "test".to_string(),
            token: "api-token".to_string(),
            pairing_token: Some("pairing-token".to_string()),
            credentials_secret: None,
            device_id: None,
            ignore_ssl: true,
            runtime_bin: bin.to_path_buf(),
        }
    }

    #[test]
    fn builds_and_merges_config_toml_roundtrip() {
        let bin = NamedTempFile::new().unwrap();
        let store_dir = PathBuf::from("/tmp/e2e-store");

        let builder =
            RuntimeFixtureBuilder::with_env(test_env(bin.path())).with_config(ConfigFile {
                forwarder: Some(ForwarderConfig {
                    enabled: Some(false),
                }),
                ..Default::default()
            });

        let cfg = builder.build_config("dev-123", store_dir.clone()).unwrap();
        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: ConfigFile = toml::from_str(&toml_str).unwrap();

        assert_eq!(parsed, cfg);
        assert_eq!(
            parsed.astarte_library,
            Some(AstarteLibrary::AstarteDeviceSdk)
        );
        assert_eq!(parsed.store_directory, Some(store_dir));
        assert_eq!(
            parsed.forwarder.as_ref().and_then(|f| f.enabled),
            Some(false)
        );
        let sdk = parsed.astarte_device_sdk.unwrap();
        assert_eq!(sdk.realm.as_deref(), Some("test"));
        assert_eq!(sdk.device_id.as_deref(), Some("dev-123"));
        assert_eq!(sdk.pairing_token.as_deref(), Some("pairing-token"));
        assert_eq!(
            sdk.pairing_url.as_ref().map(Url::as_str),
            Some("https://api.astarte.example.com/pairing")
        );
        assert_eq!(sdk.ignore_ssl, Some(true));
    }
}
