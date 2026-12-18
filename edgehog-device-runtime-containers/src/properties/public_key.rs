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

//! Container public keys properties sent from the device to Astarte.

use std::collections::HashSet;
use std::fmt::Display;
use std::str::FromStr;

use astarte_device_sdk::AstarteData;
use astarte_device_sdk::error::AstarteError;
use astarte_device_sdk::properties::PropAccess;
use tracing::{error, warn};

use super::Client;
use crate::util::Sha256Digest;

/// Status of a public key reported on `io.edgehog.devicemanager.apps.AvailablePublicKeys`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublicKeyStatus {
    Present,
    Error,
    Missing,
}

impl Display for PublicKeyStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublicKeyStatus::Present => write!(f, "Present"),
            PublicKeyStatus::Error => write!(f, "Error"),
            PublicKeyStatus::Missing => write!(f, "Missing"),
        }
    }
}

impl From<PublicKeyStatus> for AstarteData {
    fn from(value: PublicKeyStatus) -> Self {
        AstarteData::String(value.to_string())
    }
}

/// Available public key property on `io.edgehog.devicemanager.apps.AvailablePublicKeys`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AvailablePublicKey {
    id: Sha256Digest,
}

impl AvailablePublicKey {
    pub(crate) const INTERFACE: &str = "io.edgehog.devicemanager.apps.AvailablePublicKeys";

    pub(crate) const fn new(id: Sha256Digest) -> Self {
        Self { id }
    }

    /// Parses the key thumbprint from the path of an `AvailablePublicKeys` property.
    fn parse_available_id(path: &str) -> Option<Sha256Digest> {
        path.strip_prefix('/')
            .and_then(|rest| rest.strip_suffix("/status"))
            .and_then(|id| Sha256Digest::from_str(id).ok())
    }

    pub(crate) async fn send<D>(self, device: &mut D, data: PublicKeyStatus)
    where
        D: Client + Send + Sync + 'static,
    {
        let endpoint = format!("/{}/status", self.id);

        if let Err(err) = device
            .set_property(Self::INTERFACE, &endpoint, data.into())
            .await
        {
            error!(
                error = format!("{:#}", eyre::Report::new(err)),
                interface = Self::INTERFACE,
                endpoint,
                "couldn't send public key status"
            );
        }
    }

    pub(crate) async fn unset<D>(&self, device: &mut D)
    where
        D: Client + Send + Sync + 'static,
    {
        let endpoint = format!("/{}/status", self.id);

        if let Err(err) = device.unset_property(Self::INTERFACE, &endpoint).await {
            error!(
                error = format!("{:#}", eyre::Report::new(err)),
                interface = Self::INTERFACE,
                endpoint,
                "couldn't unset public key status"
            );
        }
    }

    pub(crate) async fn fetch<D>(device: &mut D) -> Result<HashSet<Sha256Digest>, AstarteError>
    where
        D: astarte_device_sdk::Client + PropAccess + Send + Sync + 'static,
    {
        let set = device
            .interface_props(Self::INTERFACE)
            .await?
            .into_iter()
            .filter_map(|e| {
                let path = &e.path;
                let id = Self::parse_available_id(path);

                if id.is_none() {
                    warn!(%path, "parsed stored property did not map to a valid sha256 digest");
                }

                id
            })
            .collect();

        Ok(set)
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::astarte_interfaces::schema::Ownership;
    use astarte_device_sdk::pairing::api::PairingApi;
    use astarte_device_sdk::store::{SqliteStore, StoredProp};
    use astarte_device_sdk::transport::mqtt::Mqtt;
    use astarte_device_sdk_mock::MockDeviceClient;
    use astarte_device_sdk_mock::mockall::Sequence;
    use mockall::predicate;
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(PublicKeyStatus::Present, "Present")]
    #[case(PublicKeyStatus::Error, "Error")]
    #[case(PublicKeyStatus::Missing, "Missing")]
    fn should_convert_status_to_astarte_data(
        #[case] status: PublicKeyStatus,
        #[case] expected: &str,
    ) {
        assert_eq!(
            AstarteData::from(status),
            AstarteData::String(expected.to_string())
        );
    }

    #[tokio::test]
    async fn should_send_unset_and_fetch_available_public_key() {
        let mut client = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let id = Sha256Digest::hash(b"public-key-bytes");
        let prop = AvailablePublicKey::new(id);

        client
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(AvailablePublicKey::INTERFACE),
                predicate::eq(format!("/{id}/status")),
                predicate::eq(AstarteData::from("Present")),
            )
            .returning(|_, _, _| Ok(()));

        client
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq(AvailablePublicKey::INTERFACE),
                predicate::eq(format!("/{id}/status")),
            )
            .returning(|_, _| Ok(()));

        client
            .expect_interface_props()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(AvailablePublicKey::INTERFACE))
            .returning(move |_| {
                Ok(vec![
                    StoredProp {
                        interface: AvailablePublicKey::INTERFACE.to_string(),
                        path: format!("/{id}/status"),
                        value: AstarteData::String("Present".to_string()),
                        interface_major: 0,
                        ownership: Ownership::Device,
                    },
                    StoredProp {
                        interface: AvailablePublicKey::INTERFACE.to_string(),
                        path: "/invalid-id/status".to_string(),
                        value: AstarteData::String("Error".to_string()),
                        interface_major: 0,
                        ownership: Ownership::Device,
                    },
                ])
            });

        prop.send(&mut client, PublicKeyStatus::Present).await;
        prop.unset(&mut client).await;

        let fetched = AvailablePublicKey::fetch(&mut client).await.unwrap();
        assert_eq!(fetched, HashSet::from([id]));
    }
}
