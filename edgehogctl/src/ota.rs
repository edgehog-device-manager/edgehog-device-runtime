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

use tracing::{info, instrument};
use url::Url;
use uuid::Uuid;

use crate::client::{ApiData, AstarteArgs, check_response, http_client};
use crate::config::EdgehogConfig;

const OTA_REQUEST_INTERFACE: &str = "io.edgehog.devicemanager.OTARequest";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
enum OtaOperation {
    Update,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct OtaRequest {
    operation: OtaOperation,
    url: String,
    uuid: Uuid,
}

#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum Ota {
    /// Push an OTA update operation to the device
    Update(Update),
    /// Cancel an active OTA update operation on the device
    Cancel(Cancel),
}

impl Ota {
    #[instrument(skip_all)]
    pub(crate) async fn run(self, config: &EdgehogConfig) -> eyre::Result<()> {
        match self {
            Ota::Update(cmd) => cmd.run(config).await,
            Ota::Cancel(cmd) => cmd.run(config).await,
        }
    }
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct Update {
    #[command(flatten)]
    astarte: AstarteArgs,
    /// OTA request UUID (generated as a random UUIDv4 if omitted)
    #[arg(long)]
    request_id: Option<Uuid>,
    /// URL where the device can download the OTA update
    url: Url,
}

impl Update {
    #[instrument(skip_all)]
    async fn run(self, config: &EdgehogConfig) -> eyre::Result<()> {
        let uuid = self.request_id.unwrap_or_else(Uuid::new_v4);
        let data = OtaRequest {
            operation: OtaOperation::Update,
            url: self.url.to_string(),
            uuid,
        };

        send_request(config, &self.astarte, data).await
    }
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct Cancel {
    #[command(flatten)]
    astarte: AstarteArgs,
    /// UUID of the OTA update request to cancel
    request_id: Uuid,
}

impl Cancel {
    #[instrument(skip_all)]
    async fn run(self, config: &EdgehogConfig) -> eyre::Result<()> {
        let data = OtaRequest {
            operation: OtaOperation::Cancel,
            url: String::new(),
            uuid: self.request_id,
        };

        send_request(config, &self.astarte, data).await
    }
}

async fn send_request(
    config: &EdgehogConfig,
    astarte: &AstarteArgs,
    data: OtaRequest,
) -> eyre::Result<()> {
    let client = http_client()?;
    let url = astarte.interface_url(config, OTA_REQUEST_INTERFACE, "request")?;
    let token = astarte.token().await?;

    let resp = client
        .post(url)
        .bearer_auth(&token)
        .json(&ApiData { data: &data })
        .send()
        .await?;

    check_response(resp).await?;

    info!(
        request_id = %data.uuid,
        operation = ?data.operation,
        "OTA request sent to device"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use httpmock::prelude::*;
    use tempfile::NamedTempFile;

    use super::*;

    fn install_crypto_provider() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }

    fn write_temp_config(realm: &str, device_id: &str, pairing_url: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"[astarte_device_sdk]
realm = "{realm}"
device_id = "{device_id}"
pairing_url = "{pairing_url}"
"#
        )
        .unwrap();
        file
    }

    #[test]
    fn serialize_ota_update_request() {
        let uuid = Uuid::parse_str("04bf491c-af94-4e9d-813f-ebeebfb856a6").unwrap();
        let payload = ApiData {
            data: OtaRequest {
                operation: OtaOperation::Update,
                url: "http://example.com/update.raucb".to_string(),
                uuid,
            },
        };

        let json = serde_json::to_value(payload).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "data": {
                    "operation": "Update",
                    "url": "http://example.com/update.raucb",
                    "uuid": "04bf491c-af94-4e9d-813f-ebeebfb856a6",
                }
            })
        );
    }

    #[test]
    fn serialize_ota_cancel_request() {
        let uuid = Uuid::parse_str("04bf491c-af94-4e9d-813f-ebeebfb856a6").unwrap();
        let payload = ApiData {
            data: OtaRequest {
                operation: OtaOperation::Cancel,
                url: String::new(),
                uuid,
            },
        };

        let json = serde_json::to_value(payload).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "data": {
                    "operation": "Cancel",
                    "url": "",
                    "uuid": "04bf491c-af94-4e9d-813f-ebeebfb856a6",
                }
            })
        );
    }

    #[tokio::test]
    async fn request_url_from_direct_overrides_and_config() {
        let empty = EdgehogConfig::default();

        let overrides = AstarteArgs {
            astarte_url: Some(Url::parse("http://localhost:4003/").unwrap()),
            realm: Some("prod".to_string()),
            device_id: Some("dev-456".to_string()),
            token: None,
        };
        assert_eq!(
            overrides
                .interface_url(&empty, OTA_REQUEST_INTERFACE, "request")
                .unwrap()
                .as_str(),
            "http://localhost:4003/appengine/v1/prod/devices/dev-456/interfaces/io.edgehog.devicemanager.OTARequest/request"
        );

        let file = write_temp_config(
            "myrealm",
            "dev-cfg",
            "http://api.astarte.localhost/pairing/",
        );
        let config = EdgehogConfig::load(Some(file.path())).await.unwrap();

        let from_config = AstarteArgs::default();
        assert_eq!(
            from_config
                .interface_url(&config, OTA_REQUEST_INTERFACE, "request")
                .unwrap()
                .as_str(),
            "http://api.astarte.localhost/appengine/v1/myrealm/devices/dev-cfg/interfaces/io.edgehog.devicemanager.OTARequest/request"
        );

        let override_device = AstarteArgs {
            device_id: Some("dev-override".to_string()),
            ..Default::default()
        };
        assert_eq!(
            override_device
                .interface_url(&config, OTA_REQUEST_INTERFACE, "request")
                .unwrap()
                .as_str(),
            "http://api.astarte.localhost/appengine/v1/myrealm/devices/dev-override/interfaces/io.edgehog.devicemanager.OTARequest/request"
        );
    }

    #[tokio::test]
    async fn send_update_request_with_explicit_id() {
        install_crypto_provider();
        let server = MockServer::start_async().await;
        let uuid = Uuid::parse_str("04bf491c-af94-4e9d-813f-ebeebfb856a6").unwrap();

        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/appengine/v1/test/devices/dev-123/interfaces/io.edgehog.devicemanager.OTARequest/request")
                    .header("authorization", "Bearer test-token")
                    .json_body(serde_json::json!({
                        "data": {
                            "operation": "Update",
                            "url": "http://example.com/update.raucb",
                            "uuid": "04bf491c-af94-4e9d-813f-ebeebfb856a6",
                        }
                    }));
                then.status(200).json_body(serde_json::json!({ "data": {} }));
            })
            .await;

        let cmd = Update {
            astarte: AstarteArgs {
                astarte_url: Some(Url::parse(&server.base_url()).unwrap()),
                realm: Some("test".to_string()),
                device_id: Some("dev-123".to_string()),
                token: Some("test-token".to_string()),
            },
            request_id: Some(uuid),
            url: Url::parse("http://example.com/update.raucb").unwrap(),
        };

        cmd.run(&EdgehogConfig::default()).await.unwrap();
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn send_update_request_generates_request_id_when_omitted() {
        install_crypto_provider();
        let server = MockServer::start_async().await;

        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/appengine/v1/test/devices/dev-123/interfaces/io.edgehog.devicemanager.OTARequest/request")
                    .header("authorization", "Bearer test-token")
                    .is_true(|req| {
                        let Ok(body) =
                            serde_json::from_slice::<serde_json::Value>(req.body().as_ref())
                        else {
                            return false;
                        };
                        let Some(data) = body.get("data") else {
                            return false;
                        };
                        let op_ok = data.get("operation") == Some(&serde_json::json!("Update"));
                        let url_ok = data.get("url")
                            == Some(&serde_json::json!("http://example.com/update.raucb"));
                        let uuid_ok = data
                            .get("uuid")
                            .and_then(|v| v.as_str())
                            .and_then(|s| Uuid::parse_str(s).ok())
                            .is_some();

                        op_ok && url_ok && uuid_ok
                    });
                then.status(200).json_body(serde_json::json!({ "data": {} }));
            })
            .await;

        let cmd = Update {
            astarte: AstarteArgs {
                astarte_url: Some(Url::parse(&server.base_url()).unwrap()),
                realm: Some("test".to_string()),
                device_id: Some("dev-123".to_string()),
                token: Some("test-token".to_string()),
            },
            request_id: None,
            url: Url::parse("http://example.com/update.raucb").unwrap(),
        };

        cmd.run(&EdgehogConfig::default()).await.unwrap();
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn send_cancel_request_with_config_file() {
        install_crypto_provider();
        let server = MockServer::start_async().await;
        let uuid = Uuid::parse_str("04bf491c-af94-4e9d-813f-ebeebfb856a6").unwrap();
        let file = write_temp_config(
            "myrealm",
            "dev-cfg",
            &format!("{}/pairing", server.base_url()),
        );
        let config = EdgehogConfig::load(Some(file.path())).await.unwrap();

        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/appengine/v1/myrealm/devices/dev-cfg/interfaces/io.edgehog.devicemanager.OTARequest/request")
                    .header("authorization", "Bearer cfg-token")
                    .json_body(serde_json::json!({
                        "data": {
                            "operation": "Cancel",
                            "url": "",
                            "uuid": "04bf491c-af94-4e9d-813f-ebeebfb856a6",
                        }
                    }));
                then.status(200).json_body(serde_json::json!({ "data": {} }));
            })
            .await;

        let cmd = Cancel {
            astarte: AstarteArgs {
                astarte_url: None,
                realm: None,
                device_id: None,
                token: Some("cfg-token".to_string()),
            },
            request_id: uuid,
        };

        cmd.run(&config).await.unwrap();
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn send_request_returns_error_on_http_failure() {
        install_crypto_provider();
        let server = MockServer::start_async().await;

        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/appengine/v1/test/devices/dev-123/interfaces/io.edgehog.devicemanager.OTARequest/request");
                then.status(400)
                    .json_body(serde_json::json!({ "errors": { "detail": "Bad request" } }));
            })
            .await;

        let cmd = Update {
            astarte: AstarteArgs {
                astarte_url: Some(Url::parse(&server.base_url()).unwrap()),
                realm: Some("test".to_string()),
                device_id: Some("dev-123".to_string()),
                token: Some("test-token".to_string()),
            },
            request_id: None,
            url: Url::parse("http://example.com/update.raucb").unwrap(),
        };

        let err = cmd.run(&EdgehogConfig::default()).await.unwrap_err();
        assert!(err.to_string().contains("400 Bad Request"));
        mock.assert_async().await;
    }
}
