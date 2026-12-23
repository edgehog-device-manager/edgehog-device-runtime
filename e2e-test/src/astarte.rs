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

//! HTTP client helpers for interacting with the Astarte AppEngine and Pairing APIs.

use std::time::Duration;

use eyre::WrapErr;
use reqwest::Response;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::debug;
use url::Url;

use crate::env::E2eEnv;
use crate::retry;

/// Wrapper for Astarte AppEngine JSON responses.
#[derive(Debug, Serialize, Deserialize)]
pub struct AstartePayload<T> {
    /// Payload data returned by AppEngine.
    pub data: T,
}

/// Client for querying Astarte cluster health and device interface data.
#[derive(Debug, Clone)]
pub struct AstarteClient {
    client: reqwest::Client,
    api_url: Url,
    realm: String,
    token: String,
}

impl AstarteClient {
    /// Builds a new Astarte API client from the e2e environment configuration.
    pub fn new(env: &E2eEnv) -> eyre::Result<Self> {
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(env.ignore_ssl)
            .build()
            .wrap_err("couldn't build reqwest client")?;

        Ok(Self {
            client,
            api_url: env.api_url.clone(),
            realm: env.realm.clone(),
            token: env.token.clone(),
        })
    }

    /// Waits until Astarte AppEngine and Pairing health endpoints report ready.
    pub async fn wait_for_cluster(&self) -> eyre::Result<()> {
        let appengine = self.api_url.join("/appengine/health")?;
        let pairing = self.api_url.join("/pairing/health")?;

        retry(20, Duration::from_secs(1), || async {
            self.client
                .get(appengine.clone())
                .send()
                .await
                .and_then(Response::error_for_status)
                .wrap_err("appengine health check failed")?;

            self.client
                .get(pairing.clone())
                .send()
                .await
                .and_then(Response::error_for_status)
                .wrap_err("pairing health check failed")?;

            Ok(())
        })
        .await
    }

    /// Performs a single fetch of an Astarte interface's data for `device_id`.
    pub async fn get_interface_data<T>(&self, device_id: &str, interface: &str) -> eyre::Result<T>
    where
        T: DeserializeOwned,
    {
        let url = self.api_url.join(&format!(
            "/appengine/v1/{}/devices/{device_id}/interfaces/{interface}",
            self.realm
        ))?;

        let body = self
            .client
            .get(url)
            .bearer_auth(&self.token)
            .send()
            .await
            .wrap_err_with(|| format!("get interface for {interface} failed"))?
            .error_for_status()?
            .text()
            .await
            .wrap_err("couldn't get body text")?;

        debug!(interface, device_id, response = %body, "received interface payload");

        let payload: AstartePayload<T> = serde_json::from_str(&body)
            .wrap_err_with(|| format!("couldn't deserialize interface {interface}"))?;

        Ok(payload.data)
    }
}
