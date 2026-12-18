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

use std::path::PathBuf;

use edgehog_config::ConfigFile;
use edgehog_config::ota::{RaucDbus as ConfigRaucDbus, Reboot as ConfigReboot};
use edgehog_config::sdk::AstarteLibrary;
use edgehog_proto::config::v1::config::Connection;
use edgehog_proto::config::v1::config_service_client::ConfigServiceClient;
use edgehog_proto::config::v1::ota_config::{RaucConfig, RaucDbus, Reboot};
use edgehog_proto::config::v1::{
    AstarteDeviceConfig, Config, ContainerConfig, FileTransferConfig, ForwarderConfig,
    MessageHubConfig, OtaConfig, PutRequest, ReloadRequest, TelemetryConfig,
};
use edgehog_proto::tonic::transport::{Channel, Endpoint};
use eyre::{Context, OptionExt};

#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum Service {
    /// Send a new configuration file to the Edgehog service.
    #[clap(
        alias = "send-config",
        alias = "send_config",
        alias = "put",
        alias = "send"
    )]
    Set {
        /// Path to the new configuration file to apply.
        file: PathBuf,
    },
    /// Reload the configuration and restart the Edgehog runtime.
    Reload,
}

impl Service {
    pub(crate) async fn run(&self, config: &ConfigFile) -> eyre::Result<()> {
        match self {
            Service::Set { file } => {
                let new_config = ConfigFile::read(file)
                    .await?
                    .ok_or_eyre(format!("configuration file not found: {}", file.display()))?;

                let file_name = file
                    .file_name()
                    .ok_or_eyre("invalid file path")?
                    .to_str()
                    .ok_or_eyre("file name is not valid UTF-8")?
                    .to_string();

                let proto_config = convert_to_proto(new_config);

                let mut client = connect_client(config).await?;

                let request = PutRequest {
                    file_name,
                    persist: None,
                    config: Some(proto_config),
                };

                client
                    .put(request)
                    .await
                    .wrap_err("failed to send configuration to the Edgehog service")?;

                println!("Configuration successfully sent to the Edgehog service.");
                Ok(())
            }
            Service::Reload => {
                let mut client = connect_client(config).await?;

                client
                    .reload(ReloadRequest {})
                    .await
                    .wrap_err("failed to reload configuration on the Edgehog service")?;

                println!("Configuration reload requested on the Edgehog service.");
                Ok(())
            }
        }
    }
}

async fn connect_client(config: &ConfigFile) -> eyre::Result<ConfigServiceClient<Channel>> {
    let listener = config
        .service
        .as_ref()
        .and_then(|s| s.listener.clone())
        .unwrap_or_default();

    let endpoint_str = match &listener {
        edgehog_config::service::Listener::Unix(path) => {
            format!("unix:{}", path.display())
        }
        edgehog_config::service::Listener::Socket(addr) => {
            format!("http://{addr}")
        }
    };

    let endpoint = Endpoint::from_shared(endpoint_str.clone())
        .wrap_err_with(|| format!("invalid gRPC endpoint: {endpoint_str}"))?;

    let channel = endpoint
        .connect()
        .await
        .wrap_err_with(|| format!("failed to connect to Edgehog service at {endpoint_str}"))?;

    Ok(ConfigServiceClient::new(channel))
}

pub(crate) fn convert_to_proto(config: ConfigFile) -> Config {
    let connection = match config.astarte_library {
        None => Connection::Unspecified,
        Some(AstarteLibrary::AstarteDeviceSdk) => Connection::LibraryDirect,
        Some(AstarteLibrary::AstarteMessageHub) => Connection::LibraryMessageHub,
    } as i32;

    let astarte_device_sdk = config.astarte_device_sdk.map(|sdk| AstarteDeviceConfig {
        pairing_url: sdk.pairing_url.map(|u| u.to_string()).unwrap_or_default(),
        realm: sdk.realm.unwrap_or_default(),
        device_id: sdk.device_id,
        credentials_secret: sdk.credentials_secret,
        pairing_token: sdk.pairing_token,
        ignore_ssl: sdk.ignore_ssl.map(|b| b.to_string()),
    });

    let astarte_message_hub = config.astarte_message_hub.map(|hub| MessageHubConfig {
        endpoint: hub.endpoint.map(|u| u.to_string()).unwrap_or_default(),
    });

    let containers = config.containers.map(|c| ContainerConfig {
        enabled: c.enabled,
        required: c.required,
        max_retries: c.max_retries.and_then(|r| u32::try_from(r).ok()),
    });

    let ota = config.ota.map(|ota| {
        let reboot = match ota.reboot {
            None => Reboot::Unspecified,
            Some(ConfigReboot::Default) => Reboot::Default,
            Some(ConfigReboot::External) => Reboot::External,
        } as i32;

        let rauc = ota.rauc.map(|rauc| {
            let dbus_socket = match rauc.dbus_socket {
                None => RaucDbus::Unspecified,
                Some(ConfigRaucDbus::System) => RaucDbus::System,
                Some(ConfigRaucDbus::Session) => RaucDbus::Session,
            } as i32;

            RaucConfig { dbus_socket }
        });

        OtaConfig {
            enabled: ota.enabled,
            reboot,
            streaming: ota.streaming,
            rauc,
        }
    });

    let file_transfer = config.file_transfer.map(|ft| FileTransferConfig {
        enabled: ft.enabled,
        storage_reserved: ft.storage_reserved.map(|p| u32::from(*p)),
    });

    let forwarder = config
        .forwarder
        .map(|f| ForwarderConfig { enabled: f.enabled });

    let telemetry_config = config
        .telemetry_config
        .map(|telemetries| {
            telemetries
                .into_iter()
                .map(|t| {
                    (
                        t.interface_name,
                        TelemetryConfig {
                            enabled: t.enabled,
                            period_secs: t.period,
                        },
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    Config {
        connection,
        astarte_device_sdk,
        astarte_message_hub,
        containers,
        ota,
        file_transfer,
        forwarder,
        telemetry_config,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use edgehog_config::container::ContainersConfig;
    use edgehog_config::file_transfer::{FileTransferConfig as CfgFt, Percentage};
    use edgehog_config::forwarder::ForwarderConfig as CfgFwd;
    use edgehog_config::ota::{OtaConfig as CfgOta, RaucConfig as CfgRauc};
    use edgehog_config::sdk::{DeviceSdkConfig, MessageHubConfig as CfgMsgHub};
    use edgehog_config::service::{Listener, ServiceConfig};
    use edgehog_config::telemetry::TelemetryInterfaceConfig;
    use edgehog_proto::config::v1::config_service_server::{ConfigService, ConfigServiceServer};
    use edgehog_proto::config::v1::{
        DeleteRequest, DeleteResponse, GetRequest, GetResponse, ListRequest, ListResponse,
        PutResponse, ReloadResponse,
    };
    use edgehog_proto::tonic::transport::Server;
    use edgehog_proto::tonic::transport::server::{Connected, TcpIncoming};
    use edgehog_proto::tonic::{Request, Response, Status};
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio::sync::Mutex;
    use tokio_stream::Stream;
    use url::Url;

    use super::*;

    #[test]
    fn test_convert_to_proto_empty() {
        let config = ConfigFile::default();
        let proto = convert_to_proto(config);

        assert_eq!(proto, Config::default());
    }

    #[test]
    fn test_convert_to_proto_full() {
        let config = ConfigFile {
            astarte_library: Some(AstarteLibrary::AstarteDeviceSdk),
            astarte_device_sdk: Some(DeviceSdkConfig {
                realm: Some("test-realm".to_string()),
                device_id: Some("device-123".to_string()),
                credentials_secret: Some("secret".to_string()),
                pairing_token: Some("token".to_string()),
                pairing_url: Some(Url::parse("https://pairing.astarte.com").unwrap()),
                ignore_ssl: Some(true),
            }),
            astarte_message_hub: Some(CfgMsgHub {
                endpoint: Some(Url::parse("http://localhost:8883").unwrap()),
            }),
            containers: Some(ContainersConfig {
                enabled: Some(true),
                required: Some(false),
                max_retries: Some(5),
                truststore: None,
                housekeeping: None,
                policies: None,
            }),
            service: None,
            ota: Some(CfgOta {
                enabled: Some(true),
                reboot: Some(ConfigReboot::External),
                streaming: Some(true),
                rauc: Some(CfgRauc {
                    dbus_socket: Some(ConfigRaucDbus::System),
                }),
                download_directory: Some(PathBuf::from("/var/lib/edgehog/download")),
            }),
            file_transfer: Some(CfgFt {
                enabled: Some(true),
                storage_dir: None,
                storage_reserved: Percentage::new(25),
            }),
            forwarder: Some(CfgFwd {
                enabled: Some(true),
            }),
            store_directory: None,
            #[expect(deprecated)]
            download_directory: None,
            telemetry_config: Some(vec![
                TelemetryInterfaceConfig {
                    interface_name: "org.example.Tele1".to_string(),
                    enabled: Some(true),
                    period: Some(10),
                },
                TelemetryInterfaceConfig {
                    interface_name: "org.example.Tele2".to_string(),
                    enabled: Some(false),
                    period: None,
                },
            ]),
            #[expect(deprecated)]
            interfaces_directory: None,
        };

        let proto = convert_to_proto(config);

        let expected = Config {
            connection: Connection::LibraryDirect as i32,
            astarte_device_sdk: Some(AstarteDeviceConfig {
                pairing_url: "https://pairing.astarte.com/".to_string(),
                realm: "test-realm".to_string(),
                device_id: Some("device-123".to_string()),
                credentials_secret: Some("secret".to_string()),
                pairing_token: Some("token".to_string()),
                ignore_ssl: Some("true".to_string()),
            }),
            astarte_message_hub: Some(MessageHubConfig {
                endpoint: "http://localhost:8883/".to_string(),
            }),
            containers: Some(ContainerConfig {
                enabled: Some(true),
                required: Some(false),
                max_retries: Some(5),
            }),
            ota: Some(OtaConfig {
                enabled: Some(true),
                reboot: Reboot::External as i32,
                streaming: Some(true),
                rauc: Some(RaucConfig {
                    dbus_socket: RaucDbus::System as i32,
                }),
            }),
            file_transfer: Some(FileTransferConfig {
                enabled: Some(true),
                storage_reserved: Some(25),
            }),
            forwarder: Some(ForwarderConfig {
                enabled: Some(true),
            }),
            telemetry_config: HashMap::from([
                (
                    "org.example.Tele1".to_string(),
                    TelemetryConfig {
                        enabled: Some(true),
                        period_secs: Some(10),
                    },
                ),
                (
                    "org.example.Tele2".to_string(),
                    TelemetryConfig {
                        enabled: Some(false),
                        period_secs: None,
                    },
                ),
            ]),
        };

        assert_eq!(proto, expected);
    }

    struct MockConfigService {
        received: Arc<Mutex<Option<PutRequest>>>,
        reloaded: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ConfigService for MockConfigService {
        async fn list(
            &self,
            _request: Request<ListRequest>,
        ) -> Result<Response<ListResponse>, Status> {
            Err(Status::unimplemented("not implemented in mock"))
        }

        async fn get(
            &self,
            _request: Request<GetRequest>,
        ) -> Result<Response<GetResponse>, Status> {
            Err(Status::unimplemented("not implemented in mock"))
        }

        async fn put(&self, request: Request<PutRequest>) -> Result<Response<PutResponse>, Status> {
            let mut received = self.received.lock().await;
            *received = Some(request.into_inner());
            Ok(Response::new(PutResponse {}))
        }

        async fn delete(
            &self,
            _request: Request<DeleteRequest>,
        ) -> Result<Response<DeleteResponse>, Status> {
            Err(Status::unimplemented("not implemented in mock"))
        }

        async fn reload(
            &self,
            _request: Request<ReloadRequest>,
        ) -> Result<Response<ReloadResponse>, Status> {
            self.reloaded.store(true, Ordering::SeqCst);
            Ok(Response::new(ReloadResponse {}))
        }
    }

    async fn run_service_e2e<S, IO>(incoming: S, listener: Listener)
    where
        S: Stream<Item = std::io::Result<IO>> + Send + 'static,
        IO: AsyncRead + AsyncWrite + Connected + Unpin + Send + 'static,
    {
        let temp_dir = TempDir::new().unwrap();

        let received = Arc::new(Mutex::new(None));
        let mock_service = MockConfigService {
            received: Arc::clone(&received),
            reloaded: Arc::new(AtomicBool::new(false)),
        };

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server_handle = tokio::spawn(async move {
            Server::builder()
                .add_service(ConfigServiceServer::new(mock_service))
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });

        let base_config = ConfigFile {
            service: Some(ServiceConfig {
                enabled: Some(true),
                listener: Some(listener),
                config: None,
            }),
            ..Default::default()
        };

        let new_config_path = temp_dir.path().join("50-config.toml");
        tokio::fs::write(
            &new_config_path,
            r#"
astarte_library = "astarte-device-sdk"

[astarte_device_sdk]
realm = "test-realm"
device_id = "device-uuid-1234"
"#,
        )
        .await
        .unwrap();

        let cmd = Service::Set {
            file: new_config_path,
        };

        cmd.run(&base_config).await.expect("cmd.run should succeed");

        let req = received
            .lock()
            .await
            .take()
            .expect("request must be received");

        let expected = PutRequest {
            file_name: "50-config.toml".to_string(),
            persist: None,
            config: Some(Config {
                connection: Connection::LibraryDirect as i32,
                astarte_device_sdk: Some(AstarteDeviceConfig {
                    pairing_url: String::new(),
                    realm: "test-realm".to_string(),
                    device_id: Some("device-uuid-1234".to_string()),
                    credentials_secret: None,
                    pairing_token: None,
                    ignore_ssl: None,
                }),
                astarte_message_hub: None,
                containers: None,
                ota: None,
                file_transfer: None,
                forwarder: None,
                telemetry_config: HashMap::new(),
            }),
        };

        assert_eq!(req, expected);

        let _ = shutdown_tx.send(());
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_service_run_e2e_socket() {
        let incoming = TcpIncoming::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = incoming.local_addr().unwrap();

        run_service_e2e(incoming, Listener::Socket(addr)).await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_service_run_e2e_unix() {
        let temp_dir = TempDir::new().unwrap();
        let socket_path = temp_dir.path().join("edgehog.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);

        run_service_e2e(incoming, Listener::Unix(socket_path)).await;
    }

    async fn run_service_reload_e2e<S, IO>(incoming: S, listener: Listener)
    where
        S: Stream<Item = std::io::Result<IO>> + Send + 'static,
        IO: AsyncRead + AsyncWrite + Connected + Unpin + Send + 'static,
    {
        let reloaded = Arc::new(AtomicBool::new(false));
        let mock_service = MockConfigService {
            received: Arc::new(Mutex::new(None)),
            reloaded: Arc::clone(&reloaded),
        };

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server_handle = tokio::spawn(async move {
            Server::builder()
                .add_service(ConfigServiceServer::new(mock_service))
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });

        let base_config = ConfigFile {
            service: Some(ServiceConfig {
                enabled: Some(true),
                listener: Some(listener),
                config: None,
            }),
            ..Default::default()
        };

        let cmd = Service::Reload;
        cmd.run(&base_config).await.expect("cmd.run should succeed");

        assert!(reloaded.load(Ordering::SeqCst));

        let _ = shutdown_tx.send(());
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_service_reload_e2e_socket() {
        let incoming = TcpIncoming::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = incoming.local_addr().unwrap();

        run_service_reload_e2e(incoming, Listener::Socket(addr)).await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_service_reload_e2e_unix() {
        let temp_dir = TempDir::new().unwrap();
        let socket_path = temp_dir.path().join("edgehog-reload.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);

        run_service_reload_e2e(incoming, Listener::Unix(socket_path)).await;
    }
}
