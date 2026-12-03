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

//! Public key events sent from the device to Astarte.

use std::fmt::Display;

use astarte_device_sdk::{AstarteData, IntoAstarteObject};

use super::DatastreamEvent;

/// Public key event
#[derive(Debug, Clone, IntoAstarteObject)]
#[astarte_object(rename_all = "camelCase")]
pub(crate) struct PublicKeyEvent {
    pub(crate) status: PublicKeyEventStatus,
    pub(crate) message: String,
    pub(crate) add_info: Vec<String>,
}

impl DatastreamEvent for PublicKeyEvent {
    const INTERFACE: &str = "io.edgehog.devicemanager.apps.PublicKeyEvent";

    type Status = PublicKeyEventStatus;

    fn new(status: Self::Status, message: impl Into<String>, add_info: Vec<String>) -> Self {
        Self {
            status,
            message: message.into(),
            add_info,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublicKeyEventStatus {
    Created,
    Removed,
    Error,
}

impl Display for PublicKeyEventStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublicKeyEventStatus::Created => write!(f, "Created"),
            PublicKeyEventStatus::Removed => write!(f, "Removed"),
            PublicKeyEventStatus::Error => write!(f, "Error"),
        }
    }
}

impl From<PublicKeyEventStatus> for AstarteData {
    fn from(value: PublicKeyEventStatus) -> Self {
        AstarteData::String(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::aggregate::AstarteObject;
    use astarte_device_sdk::pairing::api::PairingApi;
    use astarte_device_sdk::store::SqliteStore;
    use astarte_device_sdk::transport::mqtt::Mqtt;
    use astarte_device_sdk_mock::MockDeviceClient;
    use astarte_device_sdk_mock::mockall::Sequence;
    use mockall::predicate;
    use rstest::rstest;

    use crate::util::Sha256Digest;

    use super::*;

    #[tokio::test]
    async fn should_send_event() {
        let mut client = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let id = Sha256Digest::hash(b"key-bytes");

        let exp_p = format!("/{id}");
        client
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.PublicKeyEvent"),
                predicate::eq(exp_p),
                predicate::eq(AstarteObject::from_iter([
                    ("status".to_string(), AstarteData::from("Created")),
                    ("message".to_string(), AstarteData::from("")),
                    (
                        "addInfo".to_string(),
                        AstarteData::from(Vec::<String>::new()),
                    ),
                ])),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        let event = PublicKeyEvent::with_status(PublicKeyEventStatus::Created);

        event.send(&id, &mut client).await;
    }

    #[tokio::test]
    async fn should_send_error_event() {
        let mut client = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let id = Sha256Digest::hash(b"key-bytes");

        let exp_p = format!("/{id}");
        client
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.PublicKeyEvent"),
                predicate::eq(exp_p),
                predicate::eq(AstarteObject::from_iter([
                    ("status".to_string(), AstarteData::from("Error")),
                    ("message".to_string(), AstarteData::from("some failure")),
                    (
                        "addInfo".to_string(),
                        AstarteData::from(vec!["cause".to_string()]),
                    ),
                ])),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        let event = PublicKeyEvent::new(
            PublicKeyEventStatus::Error,
            "some failure",
            vec!["cause".to_string()],
        );

        event.send(&id, &mut client).await;
    }

    #[rstest]
    #[case(PublicKeyEventStatus::Created, "Created")]
    #[case(PublicKeyEventStatus::Removed, "Removed")]
    #[case(PublicKeyEventStatus::Error, "Error")]
    fn should_convert_status_to_string(
        #[case] status: PublicKeyEventStatus,
        #[case] expected: &str,
    ) {
        assert_eq!(status.to_string(), expected);
    }
}
