// This file is part of Edgehog.
//
// Copyright 2023, 2026 SECO Mind Srl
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

//! Contains the implementation for the Astarte message hub node.

use astarte_device_sdk::DeviceClient;
use astarte_device_sdk::builder::DeviceBuilder;
use astarte_device_sdk::prelude::*;
use astarte_device_sdk::store::SqliteStore;
use astarte_device_sdk::transport::grpc::{Grpc, store::GrpcStore};
use edgehog_config::sdk::MessageHubConfig;
use eyre::Context;
use rustls::ClientConfig;
use serde::Deserialize;
use tokio::task::JoinSet;
use tracing::warn;
use url::Url;
use uuid::{Uuid, uuid};

use crate::DeviceRuntimeOptions;

use super::interfaces::add_interfaces;

/// Device runtime node identifier.
const DEVICE_RUNTIME_NODE_UUID: Uuid = uuid!("d72a6187-7cf1-44cc-87e8-e991936166db");
const DEFAULT_MESSAGE_HUB_ENDPOINT: &str = "http://[::1]:50051";

/// Struct containing the configuration options for the Astarte message hub.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MessageHubOptions {
    /// The Endpoint of the Astarte Message Hub
    pub endpoint: Url,
}

impl MessageHubOptions {
    pub async fn connect(
        &self,
        tasks: &mut JoinSet<eyre::Result<()>>,
        store: SqliteStore,
        options: &DeviceRuntimeOptions,
        tls: ClientConfig,
    ) -> eyre::Result<DeviceClient<Grpc, GrpcStore<SqliteStore>>> {
        let grpc_cfg = Grpc::from_url(DEVICE_RUNTIME_NODE_UUID, self.endpoint.to_string())
            .wrap_err("invalid message-hub endpoint")?;

        let (device, connection) = add_interfaces(DeviceBuilder::new(), options)
            .wrap_err("couldn't add interfaces")?
            .writable_dir(options.store_directory.store_dir())
            .store(store)
            .connection(grpc_cfg)
            .client_tls(tls)
            .build()
            .await
            .wrap_err("couldn't connect to Astarte")?;

        tasks.spawn(async move { connection.handle_events().await.map_err(Into::into) });

        Ok(device)
    }
}

impl TryFrom<MessageHubConfig> for MessageHubOptions {
    type Error = eyre::Report;

    fn try_from(value: MessageHubConfig) -> Result<Self, Self::Error> {
        let MessageHubConfig { endpoint } = value;

        let endpoint = match endpoint {
            Some(endpoint) => endpoint,
            None => {
                warn!("no message-hub  endpoint configured, using the default");

                Url::parse(DEFAULT_MESSAGE_HUB_ENDPOINT)?
            }
        };

        Ok(Self { endpoint })
    }
}
