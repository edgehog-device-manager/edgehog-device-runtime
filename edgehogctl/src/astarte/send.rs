// This file is part of Edgehog.
//
// Copyright 2024, 2026 SECO Mind Srl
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

use std::fmt::Debug;
use std::path::{Path, PathBuf};

use color_eyre::{
    Section, SectionExt,
    eyre::{WrapErr, eyre},
    owo_colors::OwoColorize,
};
use reqwest::header;
use serde::{Deserialize, Serialize};
use tracing::{info, instrument};
use url::Url;

use crate::client::{ApiData, AstarteArgs, append_interface_path, http_client};
use crate::config::EdgehogConfig;

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct SendData {
    #[command(flatten)]
    astarte: AstarteArgs,
    /// Prints the requests as "curl" commands.
    #[arg(long, default_value_t = false)]
    curl: bool,
    /// Path to a json file containing the data to send.
    data: PathBuf,
}

impl SendData {
    #[instrument(skip_all)]
    pub(crate) async fn run(self, config: &EdgehogConfig) -> eyre::Result<()> {
        let base_url = self.astarte.interfaces_base_url(config)?;
        let client = ApiClient::new(base_url)?;

        if self.curl {
            client.print_curl(&self.data).await?;
        } else {
            let token = self.astarte.token().await?;
            client.read(&self.data, &token).await?;
        }

        Ok(())
    }
}

#[derive(Debug)]
struct ApiClient {
    client: reqwest::Client,
    url: Url,
}

impl ApiClient {
    fn new(url: Url) -> eyre::Result<Self> {
        let client = http_client()?;

        Ok(Self { client, url })
    }

    async fn send<T>(&self, token: &str, interface: &str, path: &str, data: T) -> eyre::Result<()>
    where
        T: Serialize + Debug,
    {
        let url = self.interface_url(interface, path)?;

        let res = self
            .client
            .post(url.clone())
            .bearer_auth(token)
            .header(header::ACCEPT, "application/json")
            .json(&ApiData { data: &data })
            .send()
            .await?;

        let status = res.status();

        let text: serde_json::Value = res.json().await.wrap_err("couldn't get response body")?;

        if !status.is_success() {
            let err = eyre!("HTTP status {status} for ({interface}{path})")
                .with_section(move || format!("{url}").header("Url:"))
                .with_section(move || format!("{:#?}", data.dimmed()).header("Request:"))
                .with_section(move || format!("{:#}", text.red()).header("Response:"));

            return Err(err);
        }

        info!("response: {text}");

        Ok(())
    }

    fn interface_url(&self, interface: &str, path: &str) -> eyre::Result<Url> {
        append_interface_path(self.url.clone(), interface, path)
    }

    async fn read(&self, path: &Path, token: &str) -> eyre::Result<()> {
        let content = tokio::fs::read_to_string(path).await?;

        let values: EventsFile = serde_json::from_str(&content)?;

        for v in values.events {
            self.send(token, &v.interface, &v.path, v.data).await?;
        }

        Ok(())
    }

    async fn print_curl(&self, path: &Path) -> eyre::Result<()> {
        let content = tokio::fs::read_to_string(path).await?;

        let values: EventsFile = serde_json::from_str(&content)?;

        println!("#!/usr/bin/env bash");
        println!();
        println!("set -exEuo pipefail");
        println!();

        for v in values.events {
            self.print_send(v)?;
        }

        Ok(())
    }

    fn print_send(&self, data: InterfaceData) -> eyre::Result<()> {
        println!(
            r#"curl -v -X POST -H "Accept: application/json" -H "Content-Type: application/json" \"#
        );
        println!(r#"    -H "Authorization: Bearer $TOKEN" \"#);
        println!(
            r#"    --data '{}' \"#,
            serde_json::to_string(&ApiData { data: &data.data })?
        );

        println!("    '{}'", self.interface_url(&data.interface, &data.path)?);

        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct InterfaceData {
    interface: String,
    path: String,
    data: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct EventsFile {
    events: Vec<InterfaceData>,
}

#[cfg(test)]
mod tests {
    use edgehog_config::ConfigFile;
    use edgehog_config::sdk::DeviceSdkConfig;

    use super::*;

    fn sample_config(pairing_url: &str) -> EdgehogConfig {
        EdgehogConfig::from_file(ConfigFile {
            astarte_device_sdk: Some(DeviceSdkConfig {
                realm: Some("test".to_string()),
                device_id: Some("device-123".to_string()),
                pairing_url: Some(Url::parse(pairing_url).unwrap()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    #[test]
    fn interface_url_handles_single_and_multi_segment_paths() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let base_url = AstarteArgs::default()
            .interfaces_base_url(&sample_config("http://api.astarte.localhost/pairing"))
            .unwrap();
        let client = ApiClient::new(base_url).unwrap();

        let single = client
            .interface_url("io.edgehog.devicemanager.apps.CreateImageRequest", "/image")
            .unwrap();
        assert_eq!(
            single.as_str(),
            "http://api.astarte.localhost/appengine/v1/test/devices/device-123/interfaces/io.edgehog.devicemanager.apps.CreateImageRequest/image"
        );

        let nested = client
            .interface_url("io.edgehog.devicemanager.Example", "/foo/bar")
            .unwrap();
        assert_eq!(
            nested.as_str(),
            "http://api.astarte.localhost/appengine/v1/test/devices/device-123/interfaces/io.edgehog.devicemanager.Example/foo/bar"
        );
    }

    #[test]
    fn deserialize_events_file() {
        let raw = r#"{
            "events": [
                {
                    "interface": "io.edgehog.devicemanager.apps.CreateImageRequest",
                    "path": "/image",
                    "data": { "id": "abc" }
                }
            ]
        }"#;

        let parsed: EventsFile = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.events.len(), 1);
        assert_eq!(
            parsed.events[0].interface,
            "io.edgehog.devicemanager.apps.CreateImageRequest"
        );
        assert_eq!(parsed.events[0].path, "/image");
    }

    #[test]
    fn all_container_asset_files_are_valid_events_files() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let client = ApiClient::new(sample_config("http://api.astarte.localhost/pairing")).unwrap();
        let assets_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/containers");
        let mut count = 0;

        for entry in std::fs::read_dir(&assets_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }

            let raw = std::fs::read_to_string(&path).unwrap();
            let parsed: EventsFile = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("invalid EventsFile {}: {e}", path.display()));
            assert!(
                !parsed.events.is_empty(),
                "empty events in {}",
                path.display()
            );

            for event in &parsed.events {
                client
                    .interface_url(&event.interface, &event.path)
                    .unwrap_or_else(|e| panic!("invalid interface_url in {}: {e}", path.display()));
            }

            count += 1;
        }

        assert!(
            count > 0,
            "expected container JSON assets in {}",
            assets_dir.display()
        );
    }

    #[tokio::test]
    async fn send_data_posts_signed_image_asset_events() {
        use httpmock::prelude::*;
        use pretty_assertions::assert_eq;

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let asset_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/containers/signed-image.json");
        let raw = std::fs::read_to_string(&asset_path).unwrap();
        let parsed: EventsFile = serde_json::from_str(&raw).unwrap();

        let server = MockServer::start_async().await;
        let mut mocks = Vec::with_capacity(parsed.events.len());

        for event in &parsed.events {
            let expected_path = format!(
                "/appengine/v1/test/devices/device-123/interfaces/{}{}",
                event.interface, event.path
            );
            let expected_body = serde_json::json!({ "data": event.data });

            let mock = server
                .mock_async(|when, then| {
                    when.method(POST)
                        .path(&expected_path)
                        .header("Authorization", "Bearer test-token")
                        .header("Accept", "application/json")
                        .json_body(expected_body);
                    then.status(200)
                        .json_body(serde_json::json!({ "data": "ok" }));
                })
                .await;
            mocks.push(mock);
        }

        let dir = tempfile::TempDir::new().unwrap();
        let config_path = dir.path().join("edgehog-config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[astarte_device_sdk]\nrealm = \"test\"\ndevice_id = \"device-123\"\npairing_url = \"{}/pairing\"\n",
                server.base_url()
            ),
        )
        .unwrap();

        SendData {
            config: config_path,
            curl: false,
            token: Some("test-token".to_string()),
            data: asset_path,
        }
        .run()
        .await
        .unwrap();

        for mock in mocks {
            assert_eq!(mock.calls_async().await, 1);
        }
    }
}
