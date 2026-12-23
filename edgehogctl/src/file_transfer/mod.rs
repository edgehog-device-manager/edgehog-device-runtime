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

use std::fmt::Display;
use std::io::{Write, stdout};
use std::path::{Path, PathBuf};

use bytes::BytesMut;
use color_eyre::eyre::WrapErr;
use edgehog::file_transfer::request::FileDigest;
use edgehog::file_transfer::stream::PipeStreamWriter;
use edgehog::io::digest::Digest;
use eyre::OptionExt;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{info, instrument};
use url::Url;
use uuid::Uuid;

use crate::client::{ApiData, AstarteArgs, check_response, http_client};
use crate::config::EdgehogConfig;

const SERVER_TO_DEVICE_INTERFACE: &str = "io.edgehog.devicemanager.fileTransfer.ServerToDevice";
const DEVICE_TO_SERVER_INTERFACE: &str = "io.edgehog.devicemanager.fileTransfer.DeviceToServer";

#[derive(Debug, Clone, clap::ValueEnum)]
enum Encoding {
    TarGz,
    Tar,
    Gz,
}

impl Encoding {
    fn to_endpoint_value(&self) -> &'static str {
        match self {
            Encoding::TarGz => "tar.gz",
            Encoding::Tar => "tar",
            Encoding::Gz => "gz",
        }
    }
}

#[derive(Debug, Default, Clone, clap::ValueEnum)]
enum Target {
    #[default]
    Storage,
    Stream,
    Filesystem,
}

impl Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::Storage => write!(f, "storage"),
            Target::Stream => write!(f, "streaming"),
            Target::Filesystem => write!(f, "filesystem"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerToDevice {
    id: Uuid,
    url: Url,
    http_header_keys: Vec<String>,
    http_header_values: Vec<String>,
    encoding: String,
    ttl_seconds: i64,
    file_mode: i64,
    user_id: i64,
    group_id: i64,
    progress: bool,
    digest: String,
    file_size_bytes: u64,
    destination_type: String,
    destination: String,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceToServer {
    id: Uuid,
    url: Url,
    http_header_keys: Vec<String>,
    http_header_values: Vec<String>,
    encoding: String,
    progress: bool,
    source_type: String,
    source: String,
}

#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum FileTransfer {
    Download(Download),
    Upload(Upload),
    /// List files in the configured file transfer storage directory
    Storage,
    /// Write to stdout the content of the passed file formatted as a valid
    /// stream. A valid file transfer stream
    /// contains a footer and a header as described in [`edgehog_device_runtime::file_transfer::stream`].
    FormatStream {
        /// Path of the file that will be converted to valid
        /// file transfer stream.
        file: PathBuf,
    },
}

impl FileTransfer {
    #[instrument(skip_all)]
    pub(crate) async fn transfer(self, config: &EdgehogConfig) -> eyre::Result<()> {
        match self {
            FileTransfer::Download(download) => download.transfer(config).await,
            FileTransfer::Upload(upload) => upload.transfer(config).await,
            FileTransfer::Storage => {
                let storage = config.file_transfer_storage_dir()?;
                let storage = storage.canonicalize().wrap_err_with(|| {
                    format!(
                        "couldn't access file transfer storage directory {}",
                        storage.display()
                    )
                })?;

                let stdout = stdout().lock();
                write_storage_tree(&storage, stdout)
            }
            FileTransfer::FormatStream { file } => {
                let mut buf = BytesMut::with_capacity(8 * 1024);

                let file_digest = FileDigest::Sha256;
                // NOTE we keep an external digest to ensure that the it matches with the internal one
                let mut context = aws_lc_rs::digest::Context::from(file_digest);
                let mut reader = File::open(file).await?;
                let file_size = reader.metadata().await?.len();
                let writer = PipeStreamWriter::new(tokio::io::stdout(), file_size)
                    .write_header()
                    .await?;
                let mut writer = Digest::new(writer, file_digest);

                loop {
                    if reader.read_buf(&mut buf).await? == 0 {
                        break;
                    }

                    context.update(&buf);
                    writer.write_all_buf(&mut buf).await?;
                    buf.clear();
                }

                let (writer, status) = match writer.check_digest(context.finish().as_ref()) {
                    Ok(w) => (w, 0),
                    Err(w) => (w, 22),
                };

                writer.write_footer(status).await?;

                Ok(())
            }
        }
    }
}

fn write_storage_tree(storage: &Path, mut writer: impl Write) -> eyre::Result<()> {
    let iter = walkdir::WalkDir::new(storage).sort_by_file_name();

    for entry in iter {
        let entry = entry?;
        let name = entry
            .file_name()
            .to_str()
            .ok_or_eyre("couldn't get file name")?;

        for _ in 0..entry.depth() {
            write!(writer, "\t")?;
        }

        if entry.file_type().is_dir() {
            writeln!(writer, "{name}/")?;
        } else {
            writeln!(writer, "{name}")?;
        }
    }

    Ok(())
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct Download {
    #[command(flatten)]
    astarte: AstarteArgs,
    #[arg(long)]
    encoding: Option<Encoding>,
    #[arg(long)]
    progress: bool,
    #[arg(long)]
    file_size: Option<u64>,
    #[arg(long, default_value_t = Target::Storage)]
    destination_type: Target,
    #[arg(long)]
    destination: Option<String>,
    /// Url to download the file from
    url: Url,
    /// Path of the file on the file system to download
    path: PathBuf,
}

impl Download {
    #[instrument(skip_all)]
    pub(crate) async fn transfer(self, config: &EdgehogConfig) -> eyre::Result<()> {
        let content = tokio::fs::read(&self.path).await?;

        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &content);

        let encoding = self
            .encoding
            .map(|e| e.to_endpoint_value())
            .unwrap_or("")
            .to_string();

        let file_size_bytes = self.file_size.unwrap_or(u64::try_from(content.len())?);

        let data = ServerToDevice {
            id: Uuid::new_v4(),
            url: self.url,
            http_header_keys: Vec::new(),
            http_header_values: Vec::new(),
            encoding,
            ttl_seconds: 0,
            file_mode: 0,
            user_id: -1,
            group_id: -1,
            progress: self.progress,
            digest: format!("sha256:{}", hex::encode(digest.as_ref())),
            file_size_bytes,
            destination_type: self.destination_type.to_string(),
            destination: self.destination.unwrap_or_default(),
        };

        let client = http_client()?;
        let url = self
            .astarte
            .interface_url(config, SERVER_TO_DEVICE_INTERFACE, "request")?;
        let token = self.astarte.token().await?;

        let resp = client
            .post(url)
            .bearer_auth(&token)
            .json(&ApiData { data })
            .send()
            .await?;

        check_response(resp).await?;

        info!("request sent to device");

        Ok(())
    }
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct Upload {
    #[command(flatten)]
    astarte: AstarteArgs,
    #[arg(long)]
    encoding: Option<Encoding>,
    #[arg(long)]
    progress: bool,
    #[arg(long, default_value_t)]
    source_type: Target,
    #[arg(long)]
    source: Option<String>,
    /// Url to upload the file to
    url: Url,
}

impl Upload {
    #[instrument(skip_all)]
    pub(crate) async fn transfer(self, config: &EdgehogConfig) -> eyre::Result<()> {
        let encoding = self
            .encoding
            .map(|e| e.to_endpoint_value())
            .unwrap_or("")
            .to_string();

        let id = Uuid::new_v4();

        let data = DeviceToServer {
            id,
            url: self.url,
            http_header_keys: Vec::new(),
            http_header_values: Vec::new(),
            encoding,
            progress: self.progress,
            source_type: self.source_type.to_string(),
            source: self.source.unwrap_or_default(),
        };

        let client = http_client()?;
        let url = self
            .astarte
            .interface_url(config, DEVICE_TO_SERVER_INTERFACE, "request")?;
        let token = self.astarte.token().await?;

        let resp = client
            .post(url)
            .bearer_auth(&token)
            .json(&ApiData { data })
            .send()
            .await?;

        check_response(resp).await?;

        info!(%id, "request sent to device");

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use edgehog_config::ConfigFile;
    use edgehog_config::file_transfer::FileTransferConfig;
    use edgehog_config::sdk::DeviceSdkConfig;
    use httpmock::prelude::*;
    use tempfile::{NamedTempFile, TempDir};

    use super::*;

    fn install_crypto_provider() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }

    fn config_for_server(server: &MockServer, realm: &str, device_id: &str) -> EdgehogConfig {
        EdgehogConfig::from_file(ConfigFile {
            astarte_device_sdk: Some(DeviceSdkConfig {
                realm: Some(realm.to_string()),
                device_id: Some(device_id.to_string()),
                pairing_url: Some(Url::parse(&format!("{}/pairing", server.base_url())).unwrap()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn download_uses_config_and_allows_overrides() {
        install_crypto_provider();
        let server = MockServer::start_async().await;
        let config = config_for_server(&server, "cfg-realm", "cfg-dev");

        let mut file = NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, b"hello").unwrap();

        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/appengine/v1/override-realm/devices/cfg-dev/interfaces/io.edgehog.devicemanager.fileTransfer.ServerToDevice/request")
                    .header("authorization", "Bearer ft-token")
                    .is_true(|req| {
                        let Ok(body) = serde_json::from_slice::<serde_json::Value>(req.body().as_ref()) else {
                            return false;
                        };
                        let Some(data) = body.get("data") else {
                            return false;
                        };
                        data.get("url") == Some(&serde_json::json!("http://example.com/file.bin"))
                            && data.get("fileSizeBytes") == Some(&serde_json::json!(5))
                            && data.get("destinationType") == Some(&serde_json::json!("storage"))
                    });
                then.status(200).json_body(serde_json::json!({ "data": {} }));
            })
            .await;

        let cmd = Download {
            astarte: AstarteArgs {
                astarte_url: None,
                realm: Some("override-realm".to_string()),
                device_id: None,
                token: Some("ft-token".to_string()),
            },
            encoding: None,
            progress: false,
            file_size: None,
            destination_type: Target::Storage,
            destination: None,
            url: Url::parse("http://example.com/file.bin").unwrap(),
            path: file.path().to_path_buf(),
        };

        cmd.transfer(&config).await.unwrap();
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn upload_uses_config_realm_and_device_id() {
        install_crypto_provider();
        let server = MockServer::start_async().await;
        let config = config_for_server(&server, "prod", "dev-99");

        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/appengine/v1/prod/devices/dev-99/interfaces/io.edgehog.devicemanager.fileTransfer.DeviceToServer/request")
                    .header("authorization", "Bearer ft-token")
                    .is_true(|req| {
                        let Ok(body) = serde_json::from_slice::<serde_json::Value>(req.body().as_ref()) else {
                            return false;
                        };
                        let Some(data) = body.get("data") else {
                            return false;
                        };
                        data.get("url") == Some(&serde_json::json!("http://example.com/upload"))
                            && data.get("sourceType") == Some(&serde_json::json!("filesystem"))
                            && data.get("source") == Some(&serde_json::json!("/tmp/in.txt"))
                    });
                then.status(200).json_body(serde_json::json!({ "data": {} }));
            })
            .await;

        let cmd = Upload {
            astarte: AstarteArgs {
                astarte_url: None,
                realm: None,
                device_id: None,
                token: Some("ft-token".to_string()),
            },
            encoding: None,
            progress: false,
            source_type: Target::Filesystem,
            source: Some("/tmp/in.txt".to_string()),
            url: Url::parse("http://example.com/upload").unwrap(),
        };

        cmd.transfer(&config).await.unwrap();
        mock.assert_async().await;
    }

    #[test]
    fn storage_tree_resolves_store_directory_and_custom_dir() {
        let dir = TempDir::new().unwrap();
        let store = dir.path().join("store");
        let file_store = store.join("file-store");
        std::fs::create_dir_all(file_store.join("sub")).unwrap();
        std::fs::write(file_store.join("a.txt"), b"a").unwrap();
        std::fs::write(file_store.join("sub").join("b.txt"), b"b").unwrap();

        let default_cfg = EdgehogConfig::from_file(ConfigFile {
            store_directory: Some(store),
            ..Default::default()
        });
        let storage_dir = default_cfg.file_transfer_storage_dir().unwrap();
        let mut out = Vec::new();
        write_storage_tree(&storage_dir, &mut out).unwrap();
        let out_str = String::from_utf8(out).unwrap();
        assert_eq!(out_str, "file-store/\n\ta.txt\n\tsub/\n\t\tb.txt\n");

        let custom = dir.path().join("custom-ft");
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::write(custom.join("c.txt"), b"c").unwrap();
        let custom_cfg = EdgehogConfig::from_file(ConfigFile {
            file_transfer: Some(FileTransferConfig {
                storage_dir: Some(custom),
                ..Default::default()
            }),
            ..Default::default()
        });
        let custom_dir = custom_cfg.file_transfer_storage_dir().unwrap();
        let mut out = Vec::new();
        write_storage_tree(&custom_dir, &mut out).unwrap();
        let out_str = String::from_utf8(out).unwrap();
        assert_eq!(out_str, "custom-ft/\n\tc.txt\n");
    }
}
