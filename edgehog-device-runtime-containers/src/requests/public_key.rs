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

//! Container image signing public key property received from Astarte.

use std::str::FromStr;

use astarte_device_sdk::{
    AstarteData, DeviceEvent, FromEvent, Value,
    astarte_device_error::Error,
    error::{AstarteError, InterfaceError},
    event::FromEventError,
    properties::PropAccess,
    store::StoredProp,
    types::TypeError,
};
use tracing::warn;

use crate::util::Sha256Digest;

/// Interface name for `io.edgehog.devicemanager.PublicKey`.
pub const INTERFACE: &str = PublicKey::INTERFACE;

/// Public key property update received from Astarte.
///
/// `data` is `None` when the property is unset, which deletes the stored key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey {
    pub(crate) key_id: Sha256Digest,
    pub(crate) data: Option<Vec<u8>>,
}

impl PublicKey {
    /// Interface name for `io.edgehog.devicemanager.PublicKey`.
    pub const INTERFACE: &str = "io.edgehog.devicemanager.PublicKey";

    /// Converts a stored Astarte property into a [`PublicKey`] event.
    pub(crate) fn from_stored(prop: StoredProp) -> Result<Self, Error<FromEventError>> {
        let event = DeviceEvent {
            interface: prop.interface,
            path: prop.path,
            data: Value::Property(Some(prop.value)),
        };

        Self::from_event(event)
    }

    pub(crate) async fn fetch<D>(device: &mut D) -> Result<Vec<Self>, AstarteError>
    where
        D: astarte_device_sdk::Client + PropAccess + Send + Sync + 'static,
    {
        let vec = device
            .interface_props(Self::INTERFACE)
            .await?
            .into_iter()
            .map(Self::from_stored)
            .filter_map(|p| {
                p.inspect_err(|error| {
                    warn!(
                        %error,
                        "ignoring invalid stored PublicKey property"
                    );
                })
                .ok()
            })
            .collect();

        Ok(vec)
    }
}

impl FromEvent for PublicKey {
    type Err = Error<FromEventError>;

    fn from_event(event: DeviceEvent) -> Result<Self, Self::Err> {
        let key_id = event
            .path
            .strip_prefix("/image/signing/")
            .filter(|rest| !rest.is_empty() && !rest.contains('/'))
            .and_then(|rest| Sha256Digest::from_str(rest).ok())
            .ok_or_else(|| {
                Error::with(
                    FromEventError::Interface(InterfaceError::Path),
                    "not a valid public key path",
                )
                .set_ctx(event.path.clone())
            })?;

        let data = match event.data {
            Value::Property(None) => None,
            Value::Property(Some(AstarteData::BinaryBlob(data))) => Some(data),
            _ => {
                return Err(Error::with(
                    FromEventError::Conversion(TypeError::Conversion),
                    "not a valid public key value",
                )
                .set_ctx(event.path));
            }
        };

        Ok(Self { key_id, data })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;

    pub(crate) fn key_id_for(data: &[u8]) -> Sha256Digest {
        Sha256Digest::hash(data)
    }

    pub(crate) fn public_key_event(path: &str, value: Option<Vec<u8>>) -> DeviceEvent {
        DeviceEvent {
            interface: PublicKey::INTERFACE.to_string(),
            path: path.to_string(),
            data: Value::Property(value.map(AstarteData::BinaryBlob)),
        }
    }

    #[test]
    fn should_parse_public_key_event() {
        let raw = vec![0x30, 0x82, 0x01, 0x0a];
        let key_id = key_id_for(&raw);
        let event = public_key_event(&format!("/image/signing/{key_id}"), Some(raw.clone()));

        let key = PublicKey::from_event(event).unwrap();

        assert_eq!(
            key,
            PublicKey {
                key_id,
                data: Some(raw),
            }
        );
    }

    #[test]
    fn should_parse_public_key_unset_event() {
        let key_id = key_id_for(&[0x30, 0x82]);
        let event = public_key_event(&format!("/image/signing/{key_id}"), None);

        let key = PublicKey::from_event(event).unwrap();

        assert_eq!(key, PublicKey { key_id, data: None });
    }

    #[rstest]
    #[case("/image/signing/", Some(vec![0x30]))]
    #[case("/image/signing/not-a-sha256", Some(vec![0x30]))]
    #[case("/image/signing/0d1a1e0c-1e64-4e35-ba84-6dd4d1c2f37a", Some(vec![0x30]))]
    #[case(
        "/image/signing/0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
        Some(vec![0x30])
    )]
    #[case(
        "/image/signing/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/extra",
        Some(vec![0x30])
    )]
    #[case(
        "/wrong/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        Some(vec![0x30])
    )]
    #[case("/image/signing", Some(vec![0x30]))]
    fn should_reject_invalid_paths(#[case] path: &str, #[case] value: Option<Vec<u8>>) {
        let event = public_key_event(path, value);

        assert!(PublicKey::from_event(event).is_err(), "path: {path}");
    }

    #[test]
    fn should_reject_invalid_value() {
        let key_id = key_id_for(&[0x30]);
        let event = DeviceEvent {
            interface: PublicKey::INTERFACE.to_string(),
            path: format!("/image/signing/{key_id}"),
            data: Value::Property(Some(AstarteData::String("not a blob".to_string()))),
        };

        assert!(PublicKey::from_event(event).is_err());
    }

    #[test]
    fn should_convert_from_stored_prop() {
        use astarte_device_sdk::Timestamp;
        use astarte_device_sdk::astarte_interfaces::schema::Ownership;
        use astarte_device_sdk::store::UpdatedAt;

        let raw = vec![0x30, 0x82];
        let key_id = key_id_for(&raw);
        let stored = StoredProp::from_server(
            PublicKey::INTERFACE.to_string(),
            format!("/image/signing/{key_id}"),
            AstarteData::BinaryBlob(raw.clone()),
            0,
            Ownership::Server,
            UpdatedAt::new(Timestamp::now(), 0),
        );

        let key = PublicKey::from_stored(stored).unwrap();

        assert_eq!(
            key,
            PublicKey {
                key_id,
                data: Some(raw),
            }
        );
    }
}
