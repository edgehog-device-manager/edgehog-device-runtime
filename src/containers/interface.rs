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

//! Astarte interfaces for container system prune requests and responses.

use std::fmt::Display;

use astarte_device_sdk::aggregate::AstarteObject;
use astarte_device_sdk::chrono::Utc;
use astarte_device_sdk::{AstarteData, FromEvent, IntoAstarteObject};
use tracing::instrument;
use uuid::Uuid;

/// Request received from Astarte to prune unused container resources.
#[derive(Debug, Clone, PartialEq, Eq, FromEvent)]
#[from_event(
    interface = "io.edgehog.devicemanager.apps.SystemPruneRequest",
    aggregation = "object",
    path = "/prune",
    rename_all = "camelCase"
)]
pub struct SystemPruneRequest {
    #[mapping(required)]
    pub(crate) request_id: String,
    pub(crate) image: Option<bool>,
    pub(crate) container: Option<bool>,
}

/// Status of a [`SystemPruneResponse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SystemPruneStatus {
    Success,
    Error,
}

impl Display for SystemPruneStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Success => f.write_str("Success"),
            Self::Error => f.write_str("Error"),
        }
    }
}

impl From<SystemPruneStatus> for AstarteData {
    fn from(value: SystemPruneStatus) -> Self {
        AstarteData::String(value.to_string())
    }
}

/// Response sent to Astarte for a [`SystemPruneRequest`].
#[derive(Debug, Clone, PartialEq, Eq, IntoAstarteObject)]
#[astarte_object(rename_all = "camelCase")]
pub(crate) struct SystemPruneResponse {
    request_id: String,
    status: SystemPruneStatus,
    message: String,
    add_info: Vec<String>,
    image_reclaimed: i64,
    container_reclaimed: i64,
}

impl SystemPruneResponse {
    const INTERFACE: &str = "io.edgehog.devicemanager.apps.SystemPruneResponse";
    const PATH: &str = "/response";

    pub(crate) fn success(id: Uuid, image_reclaimed: i64, container_reclaimed: i64) -> Self {
        Self {
            request_id: id.to_string(),
            status: SystemPruneStatus::Success,
            message: String::new(),
            add_info: Vec::new(),
            image_reclaimed,
            container_reclaimed,
        }
    }

    pub(crate) fn validation_error(request_id: &str, report: eyre::Report) -> Self {
        Self::error_from_report(request_id.to_string(), report, 0, 0)
    }

    pub(crate) fn busy_error(request_id: &str) -> Self {
        Self {
            request_id: request_id.to_string(),
            status: SystemPruneStatus::Error,
            message: "system prune request can't be handled currently".to_string(),
            add_info: Vec::new(),
            image_reclaimed: 0,
            container_reclaimed: 0,
        }
    }

    pub(crate) fn runtime_error(
        id: Uuid,
        report: eyre::Report,
        image_reclaimed: i64,
        container_reclaimed: i64,
    ) -> Self {
        Self::error_from_report(id.to_string(), report, image_reclaimed, container_reclaimed)
    }

    fn error_from_report(
        request_id: String,
        report: eyre::Report,
        image_reclaimed: i64,
        container_reclaimed: i64,
    ) -> Self {
        let message = report.to_string();
        let add_info = report.chain().skip(1).map(ToString::to_string).collect();

        Self {
            request_id,
            status: SystemPruneStatus::Error,
            message,
            add_info,
            image_reclaimed,
            container_reclaimed,
        }
    }

    #[instrument(skip_all)]
    pub(crate) async fn send<C>(self, device: &mut C) -> eyre::Result<()>
    where
        C: astarte_device_sdk::Client + Send + Sync + 'static,
    {
        device
            .send_object_with_timestamp(
                Self::INTERFACE,
                Self::PATH,
                AstarteObject::try_from(self)?,
                Utc::now(),
            )
            .await
            .map_err(eyre::Error::from)
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::{DeviceEvent, Value, chrono::Utc};
    use pretty_assertions::assert_eq;
    use rstest::{Context, fixture, rstest};

    use crate::tests::with_insta;

    use super::*;

    #[test]
    fn system_prune_request_deserialize() {
        let id = Uuid::from_u128(0u128).to_string();
        let data = AstarteObject::from_iter([
            ("requestId".to_string(), AstarteData::String(id.clone())),
            ("image".to_string(), AstarteData::Boolean(true)),
            ("container".to_string(), AstarteData::Boolean(false)),
        ]);

        let event = DeviceEvent {
            interface: "io.edgehog.devicemanager.apps.SystemPruneRequest".to_string(),
            path: "/prune".to_string(),
            data: Value::Object {
                data,
                timestamp: Utc::now(),
            },
        };

        let req = SystemPruneRequest::from_event(event).unwrap();

        assert_eq!(
            req,
            SystemPruneRequest {
                request_id: id,
                image: Some(true),
                container: Some(false),
            }
        );
    }

    #[fixture]
    fn prune_response_ok() -> SystemPruneResponse {
        SystemPruneResponse::success(Uuid::from_u128(0u128), 4096, 1024)
    }

    #[fixture]
    fn prune_response_validation() -> SystemPruneResponse {
        SystemPruneResponse::validation_error(
            "not-a-uuid",
            eyre::eyre!("invalid uuid").wrap_err("couldn't parse requestId"),
        )
    }

    #[fixture]
    fn prune_response_busy() -> SystemPruneResponse {
        SystemPruneResponse::busy_error(&Uuid::from_u128(0u128).to_string())
    }

    #[fixture]
    fn prune_response_runtime() -> SystemPruneResponse {
        let err = eyre::eyre!("docker error").wrap_err("couldn't prune unused images");
        SystemPruneResponse::runtime_error(Uuid::from_u128(0u128), err, 0, 2048)
    }

    #[rstest]
    #[case(prune_response_ok())]
    #[case(prune_response_validation())]
    #[case(prune_response_busy())]
    #[case(prune_response_runtime())]
    fn system_prune_response_into_object(
        #[case] response: SystemPruneResponse,
        #[context] ctx: Context,
    ) {
        let obj = AstarteObject::try_from(response).unwrap();

        let name = format!("{}_{}", ctx.name, ctx.case.unwrap());

        with_insta!({
            insta::assert_debug_snapshot!(name, obj);
        });
    }
}
