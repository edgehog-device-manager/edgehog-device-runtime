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

use color_eyre::Section;
use color_eyre::eyre::eyre;
use eyre::ensure;
use url::Url;

use crate::config::{DEFAULT_CONFIG_PATHS, EdgehogConfig};

/// Shared Astarte API connection overrides layered on top of the Edgehog configuration.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct AstarteArgs {
    /// Override the base URL of the Astarte API (defaults to `astarte_device_sdk.pairing_url` from config without the `/pairing` suffix)
    #[arg(long)]
    pub(crate) astarte_url: Option<Url>,
    /// Override the Astarte realm (defaults to `astarte_device_sdk.realm` from config)
    #[arg(long)]
    pub(crate) realm: Option<String>,
    /// Override the target device ID (defaults to `astarte_device_sdk.device_id` from config)
    #[arg(long)]
    pub(crate) device_id: Option<String>,
    /// Astarte JWT token (if omitted, generated via `astartectl utils gen-jwt all-realm-apis`)
    #[arg(long)]
    pub(crate) token: Option<String>,
}

impl AstarteArgs {
    pub(crate) fn interfaces_base_url(&self, config: &EdgehogConfig) -> eyre::Result<Url> {
        let sdk = config.astarte_device_sdk();

        let astarte_url = match &self.astarte_url {
            Some(url) => url.clone(),
            None => {
                let mut url = sdk.and_then(|c| c.pairing_url.clone()).ok_or_else(|| {
                    missing_astarte_field(config, "astarte_device_sdk.pairing_url", "--astarte-url")
                })?;

                url.path_segments_mut()
                    .map_err(|()| eyre!("invalid pairing_url"))?
                    // Remove trailing empty segment (if any) and `pairing`
                    .pop_if_empty()
                    .pop();

                url
            }
        };

        let realm = self
            .realm
            .as_deref()
            .or_else(|| sdk.and_then(|c| c.realm.as_deref()))
            .ok_or_else(|| missing_astarte_field(config, "astarte_device_sdk.realm", "--realm"))?;

        let device_id = self
            .device_id
            .as_deref()
            .or_else(|| sdk.and_then(|c| c.device_id.as_deref()))
            .ok_or_else(|| {
                missing_astarte_field(config, "astarte_device_sdk.device_id", "--device-id")
            })?;

        build_interfaces_base_url(astarte_url, realm, device_id)
    }

    pub(crate) fn interface_url(
        &self,
        config: &EdgehogConfig,
        interface: &str,
        path: &str,
    ) -> eyre::Result<Url> {
        let base_url = self.interfaces_base_url(config)?;
        append_interface_path(base_url, interface, path)
    }

    pub(crate) async fn token(&self) -> eyre::Result<String> {
        match &self.token {
            Some(token) => Ok(token.clone()),
            None => gen_jwt_token().await,
        }
    }
}

fn missing_astarte_field(config: &EdgehogConfig, config_key: &str, flag: &str) -> eyre::Report {
    match config.source() {
        Some(path) => eyre!(
            "missing `{config_key}` in configuration file {}; pass `{flag}` to override",
            path.display()
        ),
        None => eyre!(
            "missing `{config_key}` (no configuration file found at {}); pass `--config <PATH>` or `{flag}`",
            DEFAULT_CONFIG_PATHS.join(" or ")
        ),
    }
}

pub(crate) fn build_interfaces_base_url(
    mut astarte_url: Url,
    realm: &str,
    device_id: &str,
) -> eyre::Result<Url> {
    astarte_url
        .path_segments_mut()
        .map_err(|()| eyre!("invalid url"))?
        .pop_if_empty()
        .extend(["appengine", "v1", realm, "devices", device_id, "interfaces"]);

    Ok(astarte_url)
}

pub(crate) fn append_interface_path(
    mut base_url: Url,
    interface: &str,
    path: &str,
) -> eyre::Result<Url> {
    base_url
        .path_segments_mut()
        .map_err(|()| eyre!("couldn't get the url path {base_url}"))?
        .push(interface)
        .extend(
            path.trim_start_matches('/')
                .split('/')
                .filter(|segment| !segment.is_empty()),
        );

    Ok(base_url)
}

pub(crate) async fn check_response(resp: reqwest::Response) -> eyre::Result<()> {
    if let Err(err) = resp.error_for_status_ref() {
        let raw_body = resp.text().await.unwrap_or_default();
        let body = serde_json::from_str::<serde_json::Value>(&raw_body)
            .and_then(|json| serde_json::to_string_pretty(&json))
            .unwrap_or(raw_body);

        return Err(err).with_note(|| body);
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ApiData<T> {
    pub(crate) data: T,
}

pub(crate) fn http_client() -> eyre::Result<reqwest::Client> {
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(astarte_device_tls::config()?)
        .build()?;

    Ok(client)
}

pub(crate) async fn gen_jwt_token() -> eyre::Result<String> {
    let token = tokio::process::Command::new("astartectl")
        .args(["utils", "gen-jwt", "all-realm-apis"])
        .output()
        .await?;

    ensure!(token.status.success(), "error in astartectl command");

    let token = std::str::from_utf8(&token.stdout)?.trim().to_string();

    Ok(token)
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
    fn interfaces_base_url_strips_pairing_segment_and_trailing_slash() {
        let args = AstarteArgs::default();

        let url = args
            .interfaces_base_url(&sample_config("http://api.astarte.localhost/pairing"))
            .unwrap();
        assert_eq!(
            url.as_str(),
            "http://api.astarte.localhost/appengine/v1/test/devices/device-123/interfaces"
        );

        let url_trailing = args
            .interfaces_base_url(&sample_config("http://api.astarte.localhost/pairing/"))
            .unwrap();
        assert_eq!(
            url_trailing.as_str(),
            "http://api.astarte.localhost/appengine/v1/test/devices/device-123/interfaces"
        );
    }

    #[test]
    fn interfaces_base_url_applies_partial_overrides_on_config() {
        let cfg = sample_config("http://api.astarte.localhost/pairing");

        let override_url = AstarteArgs {
            astarte_url: Some(Url::parse("http://localhost:4003/").unwrap()),
            ..Default::default()
        };
        assert_eq!(
            override_url.interfaces_base_url(&cfg).unwrap().as_str(),
            "http://localhost:4003/appengine/v1/test/devices/device-123/interfaces"
        );

        let override_realm = AstarteArgs {
            realm: Some("prod".to_string()),
            ..Default::default()
        };
        assert_eq!(
            override_realm.interfaces_base_url(&cfg).unwrap().as_str(),
            "http://api.astarte.localhost/appengine/v1/prod/devices/device-123/interfaces"
        );

        let override_device = AstarteArgs {
            device_id: Some("dev-override".to_string()),
            ..Default::default()
        };
        assert_eq!(
            override_device.interfaces_base_url(&cfg).unwrap().as_str(),
            "http://api.astarte.localhost/appengine/v1/test/devices/dev-override/interfaces"
        );
    }

    #[test]
    fn interfaces_base_url_from_overrides_without_config() {
        let empty = EdgehogConfig::default();
        let args = AstarteArgs {
            astarte_url: Some(Url::parse("http://localhost:4003").unwrap()),
            realm: Some("prod".to_string()),
            device_id: Some("dev-1".to_string()),
            token: None,
        };

        assert_eq!(
            args.interfaces_base_url(&empty).unwrap().as_str(),
            "http://localhost:4003/appengine/v1/prod/devices/dev-1/interfaces"
        );
    }

    #[test]
    fn interfaces_base_url_missing_fields_returns_err() {
        let empty = EdgehogConfig::default();
        assert!(
            AstarteArgs {
                astarte_url: None,
                realm: Some("test".to_string()),
                device_id: Some("dev-1".to_string()),
                token: None,
            }
            .interfaces_base_url(&empty)
            .is_err()
        );
        assert!(
            AstarteArgs {
                astarte_url: Some(Url::parse("http://localhost:4003").unwrap()),
                realm: None,
                device_id: Some("dev-1".to_string()),
                token: None,
            }
            .interfaces_base_url(&empty)
            .is_err()
        );
        assert!(
            AstarteArgs {
                astarte_url: Some(Url::parse("http://localhost:4003").unwrap()),
                realm: Some("test".to_string()),
                device_id: None,
                token: None,
            }
            .interfaces_base_url(&empty)
            .is_err()
        );
    }

    #[test]
    fn interface_url_handles_single_and_multi_segment_paths() {
        let cfg = sample_config("http://api.astarte.localhost/pairing");
        let args = AstarteArgs::default();

        let single = args
            .interface_url(
                &cfg,
                "io.edgehog.devicemanager.apps.CreateImageRequest",
                "/image",
            )
            .unwrap();
        assert_eq!(
            single.as_str(),
            "http://api.astarte.localhost/appengine/v1/test/devices/device-123/interfaces/io.edgehog.devicemanager.apps.CreateImageRequest/image"
        );

        let nested = args
            .interface_url(&cfg, "io.edgehog.devicemanager.Example", "foo/bar")
            .unwrap();
        assert_eq!(
            nested.as_str(),
            "http://api.astarte.localhost/appengine/v1/test/devices/device-123/interfaces/io.edgehog.devicemanager.Example/foo/bar"
        );
    }
}
