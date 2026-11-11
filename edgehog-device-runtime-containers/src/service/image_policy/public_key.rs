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

//! Container signing public key validation, storage, and Astarte synchronization.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use astarte_device_sdk::properties::PropAccess;
use sigstore::cosign::verification_constraint::CertificateVerifier;
use tracing::{instrument, warn};

use crate::{
    events::{
        DatastreamEvent,
        public_key::{PublicKeyEvent, PublicKeyEventStatus},
    },
    properties::{
        Client,
        public_key::{AvailablePublicKey, PublicKeyStatus},
    },
    requests::public_key::PublicKey,
    service::{
        ServiceError,
        sigstore::{InitialCertificate, KeyParseError, TrustStore, parse_der_certificate_verifier},
    },
    util::Sha256Digest,
};

use super::ImagePolicyService;

/// Error returned when validating or parsing a container signing public key.
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum PublicKeyError {
    /// public key data cannot be empty
    EmptyKey,
    /// public key hash `{actual}` does not match key id `{expected}`
    ThumbprintMismatch {
        /// Expected SHA-256 thumbprint from the Astarte endpoint path.
        expected: Sha256Digest,
        /// Actual SHA-256 hash of the raw key bytes.
        actual: Sha256Digest,
    },
    /// couldn't parse X.509 signing certificate
    Parse(#[from] KeyParseError),
}

/// Stored state of a public key in [`PublicKeyTable`].
#[derive(Debug, Clone)]
enum PublicKeyEntry {
    Leaf(Arc<CertificateVerifier>),
    Ca,
    Error,
}

impl PublicKeyEntry {
    const fn status(&self) -> PublicKeyStatus {
        match self {
            Self::Leaf(_) | Self::Ca => PublicKeyStatus::Present,
            Self::Error => PublicKeyStatus::Error,
        }
    }
}

impl From<InitialCertificate> for PublicKeyEntry {
    fn from(value: InitialCertificate) -> Self {
        match value {
            InitialCertificate::Ca => Self::Ca,
            InitialCertificate::Leaf(verifier) => Self::Leaf(verifier),
            InitialCertificate::Error => Self::Error,
        }
    }
}

/// Outcome of applying an Astarte [`PublicKey`] event to [`PublicKeyTable`].
#[derive(Debug)]
pub(super) enum KeyApplyOutcome {
    Present(Arc<CertificateVerifier>),
    Removed,
    RetainedInitial(PublicKeyStatus),
}

/// Indicates whether a [`PublicKey`] update changed verification availability for active policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublicKeyUpdate {
    /// The key's `Present` availability changed while referenced in [`PolicyMatcher`].
    Updated,
    /// No active policy's verification availability changed.
    Unchanged,
}

/// Accumulator table of container image signing public keys indexed by [`Sha256Digest`].
#[derive(Debug, Default)]
pub(super) struct PublicKeyTable {
    initial: HashMap<Sha256Digest, PublicKeyEntry>,
    map: HashMap<Sha256Digest, PublicKeyEntry>,
}

impl PublicKeyTable {
    /// Seeds [`PublicKeyTable`] with built-in certificates loaded from the container truststore
    /// bundle, indexed by `SHA-256(DER)`.
    pub(super) fn from_initial_certificates(
        initial_certs: HashMap<Sha256Digest, InitialCertificate>,
    ) -> Self {
        let initial = initial_certs
            .into_iter()
            .map(|(id, cert)| (id, PublicKeyEntry::from(cert)))
            .collect();

        Self {
            initial,
            map: HashMap::new(),
        }
    }

    pub(super) fn apply_event(
        &mut self,
        event: PublicKey,
        truststore: Option<&TrustStore>,
    ) -> Result<KeyApplyOutcome, PublicKeyError> {
        let PublicKey { key_id, data } = event;

        let Some(bytes) = data else {
            self.map.remove(&key_id);
            if let Some(initial_entry) = self.initial.get(&key_id) {
                return Ok(KeyApplyOutcome::RetainedInitial(initial_entry.status()));
            }
            return Ok(KeyApplyOutcome::Removed);
        };

        if bytes.is_empty() {
            if !self.initial.contains_key(&key_id) {
                self.map.insert(key_id, PublicKeyEntry::Error);
            }
            return Err(PublicKeyError::EmptyKey);
        }

        let actual = Sha256Digest::hash(&bytes);
        if actual != key_id {
            if !self.initial.contains_key(&key_id) {
                self.map.insert(key_id, PublicKeyEntry::Error);
            }
            return Err(PublicKeyError::ThumbprintMismatch {
                expected: key_id,
                actual,
            });
        }

        if let Some(PublicKeyEntry::Leaf(initial_verifier)) = self.initial.get(&key_id) {
            return Ok(KeyApplyOutcome::Present(Arc::clone(initial_verifier)));
        }

        match parse_der_certificate_verifier(&bytes, truststore) {
            Ok(verifier) => {
                let verifier = Arc::new(verifier);
                if !self.initial.contains_key(&key_id) {
                    self.map
                        .insert(key_id, PublicKeyEntry::Leaf(Arc::clone(&verifier)));
                }
                Ok(KeyApplyOutcome::Present(verifier))
            }
            Err(err) => {
                if !self.initial.contains_key(&key_id) {
                    self.map.insert(key_id, PublicKeyEntry::Error);
                }
                Err(PublicKeyError::Parse(err))
            }
        }
    }

    fn get_entry(&self, id: &Sha256Digest) -> Option<&PublicKeyEntry> {
        self.initial.get(id).or_else(|| self.map.get(id))
    }

    pub(super) fn get_verifier(&self, id: &Sha256Digest) -> Option<&Arc<CertificateVerifier>> {
        match self.get_entry(id) {
            Some(PublicKeyEntry::Leaf(verifier)) => Some(verifier),
            _ => None,
        }
    }

    pub(super) fn status(&self, id: &Sha256Digest) -> Option<PublicKeyStatus> {
        self.get_entry(id).map(PublicKeyEntry::status)
    }

    #[cfg(test)]
    pub(super) fn is_present(&self, id: &Sha256Digest) -> bool {
        self.get_verifier(id).is_some()
    }

    pub(super) fn contains(&self, id: &Sha256Digest) -> bool {
        self.initial.contains_key(id) || self.map.contains_key(id)
    }

    pub(super) fn statuses(&self) -> impl Iterator<Item = (Sha256Digest, PublicKeyStatus)> + '_ {
        self.initial
            .iter()
            .map(|(&id, entry)| (id, entry.status()))
            .chain(
                self.map
                    .iter()
                    .filter(|(id, _)| !self.initial.contains_key(id))
                    .map(|(&id, entry)| (id, entry.status())),
            )
    }
}

impl ImagePolicyService {
    /// Fetches stored `PublicKey` and `AvailablePublicKeys` properties, applies stored keys into
    /// [`PublicKeyTable`], and returns the remaining `available_keys` set.
    pub(super) async fn sync_stored_public_keys<D>(
        &mut self,
        device: &mut D,
    ) -> Result<HashSet<Sha256Digest>, ServiceError>
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        let key_events = PublicKey::fetch(device).await?;
        let mut available_keys = AvailablePublicKey::fetch(device).await?;

        for event in key_events {
            let key_id = event.key_id;
            available_keys.remove(&key_id);

            if let Err(error) = self.keys.apply_event(event, self.truststore.as_ref()) {
                warn!(
                    error = format!("{:#}", eyre::Report::new(error)),
                    %key_id,
                    "ignoring invalid stored PublicKey"
                );
            }
        }

        Ok(available_keys)
    }

    /// Reconciles `AvailablePublicKeys` properties against [`PublicKeyTable`] and policy
    /// references (`Missing` for referenced non-existent keys).
    pub(super) async fn reconcile_available_public_keys<D>(
        &self,
        device: &mut D,
        mut available_keys: HashSet<Sha256Digest>,
    ) where
        D: Client + Send + Sync + 'static,
    {
        // Compute referenced keys missing from PublicKeyTable
        let missing_referenced_keys: HashSet<Sha256Digest> = self
            .matcher
            .referenced_keys()
            .filter(|k| !self.keys.contains(k))
            .collect();

        for missing_key in &missing_referenced_keys {
            available_keys.remove(missing_key);
        }

        // Unset stale AvailablePublicKeys properties
        for stale_key_id in available_keys {
            if !self.keys.contains(&stale_key_id) {
                AvailablePublicKey::new(stale_key_id).unset(device).await;
            }
        }

        // Publish Present / Error statuses for stored keys
        for (id, status) in self.keys.statuses() {
            AvailablePublicKey::new(id).send(device, status).await;
        }

        // Publish Missing status for keys referenced by policies that do not exist yet
        for missing_key_id in missing_referenced_keys {
            AvailablePublicKey::new(missing_key_id)
                .send(device, PublicKeyStatus::Missing)
                .await;
        }
    }

    /// Applies a live [`PublicKey`] update, publishes `AvailablePublicKeys` and `PublicKeyEvent`,
    /// and returns [`PublicKeyUpdate::Updated`] if an active policy's signing key availability changed.
    #[instrument(skip_all, fields(key_id = %key.key_id))]
    pub(crate) async fn handle_public_key<D>(
        &mut self,
        device: &mut D,
        key: PublicKey,
    ) -> PublicKeyUpdate
    where
        D: Client + Send + Sync + 'static,
    {
        let key_id = key.key_id;
        let was_present = self.keys.get_verifier(&key_id).is_some();
        let is_referenced = self.matcher.is_key_referenced(&key_id);

        match self.keys.apply_event(key, self.truststore.as_ref()) {
            Ok(KeyApplyOutcome::Present(_verifier)) => {
                AvailablePublicKey::new(key_id)
                    .send(device, PublicKeyStatus::Present)
                    .await;

                PublicKeyEvent::with_status(PublicKeyEventStatus::Created)
                    .send(&key_id, device)
                    .await;
            }
            Ok(KeyApplyOutcome::Removed) => {
                if is_referenced {
                    AvailablePublicKey::new(key_id)
                        .send(device, PublicKeyStatus::Missing)
                        .await;
                } else {
                    AvailablePublicKey::new(key_id).unset(device).await;
                }

                PublicKeyEvent::with_status(PublicKeyEventStatus::Removed)
                    .send(&key_id, device)
                    .await;
            }
            Ok(KeyApplyOutcome::RetainedInitial(status)) => {
                warn!(
                    %key_id,
                    "cannot unset built-in public key from container truststore, retaining initial certificate"
                );

                AvailablePublicKey::new(key_id).send(device, status).await;
            }
            Err(error) => {
                let error = eyre::Error::new(error);

                warn!(
                    error = format!("{error:#}"),
                    %key_id,
                    "couldn't apply public key"
                );

                let status = self.keys.status(&key_id).unwrap_or(PublicKeyStatus::Error);
                AvailablePublicKey::new(key_id).send(device, status).await;

                let error: Box<dyn std::error::Error + Send + Sync + 'static> = error.into();

                PublicKeyEvent::with_error(PublicKeyEventStatus::Error, error.as_ref())
                    .send(&key_id, device)
                    .await;
            }
        }

        let now_present = self.keys.get_verifier(&key_id).is_some();
        if is_referenced && was_present != now_present {
            PublicKeyUpdate::Updated
        } else {
            PublicKeyUpdate::Unchanged
        }
    }

    pub(crate) async fn referenced_key<D>(&self, new_key: &Sha256Digest, device: &mut D)
    where
        D: Client + Send + Sync + 'static,
    {
        if !self.keys.contains(new_key) {
            AvailablePublicKey::new(*new_key)
                .send(device, PublicKeyStatus::Missing)
                .await;
        }
    }

    pub(crate) async fn not_referenced_key<D>(&self, old_key: &Sha256Digest, device: &mut D)
    where
        D: Client + Send + Sync + 'static,
    {
        if !self.keys.contains(old_key) {
            AvailablePublicKey::new(*old_key).unset(device).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::pairing::api::PairingApi;
    use astarte_device_sdk::store::SqliteStore;
    use astarte_device_sdk::transport::mqtt::Mqtt;
    use astarte_device_sdk::{AstarteData, FromEvent};
    use astarte_device_sdk_mock::MockDeviceClient;
    use astarte_device_sdk_mock::mockall::Sequence;
    use mockall::predicate;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use crate::Docker;
    use crate::docker::image::Image;
    use crate::properties::image_policy::{
        ImagePolicyStatus, tests::expect_available_image_policy_send,
    };
    use crate::requests::ContainerRequest;
    use crate::requests::public_key::tests::public_key_event;
    use crate::service::image_policy::{ContainerPolicy, DefaultContainerPolicy, PullPolicyError};
    use crate::service::sigstore::tests::generate_ca_and_leaf_cert;
    use crate::service::tests::mock_service_with_policies;

    use super::super::tests::{key_id_event, repository_event, type_event};
    use super::*;

    #[test]
    fn should_apply_and_unset_public_key_in_table() {
        let (ca_pem, _leaf_cert_pem, leaf_cert_der, _) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let key_id = Sha256Digest::hash(&leaf_cert_der);

        let mut table = PublicKeyTable::default();
        assert!(!table.contains(&key_id));
        assert!(!table.is_present(&key_id));
        assert!(table.get_verifier(&key_id).is_none());

        let outcome = table
            .apply_event(
                PublicKey {
                    key_id,
                    data: Some(leaf_cert_der),
                },
                Some(&truststore),
            )
            .unwrap();
        assert!(matches!(outcome, KeyApplyOutcome::Present(_)));
        assert!(table.contains(&key_id));
        assert!(table.is_present(&key_id));
        assert!(table.get_verifier(&key_id).is_some());
        assert_eq!(
            table.statuses().collect::<Vec<_>>(),
            vec![(key_id, PublicKeyStatus::Present)]
        );

        let removed = table
            .apply_event(PublicKey { key_id, data: None }, Some(&truststore))
            .unwrap();
        assert!(matches!(removed, KeyApplyOutcome::Removed));
        assert!(!table.contains(&key_id));
        assert!(!table.is_present(&key_id));
        assert!(table.statuses().collect::<Vec<_>>().is_empty());
    }

    #[test]
    fn should_record_error_for_invalid_public_keys() {
        let (ca_pem, leaf_cert_pem, leaf_cert_der, _) = generate_ca_and_leaf_cert(true, true);
        let ca_der = pem::parse(&ca_pem).unwrap().into_contents();
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let mut table = PublicKeyTable::default();

        // 1. Empty key bytes -> EmptyKey
        let empty_id = Sha256Digest::hash(b"empty-key");
        let err = table
            .apply_event(
                PublicKey {
                    key_id: empty_id,
                    data: Some(Vec::new()),
                },
                Some(&truststore),
            )
            .unwrap_err();
        assert!(matches!(err, PublicKeyError::EmptyKey));
        assert!(table.contains(&empty_id));
        assert!(!table.is_present(&empty_id));

        // 2. Thumbprint mismatch -> ThumbprintMismatch
        let raw = b"not-matching-key-id".to_vec();
        let expected_id = Sha256Digest::hash(b"other-id");
        let actual_id = Sha256Digest::hash(&raw);
        let err = table
            .apply_event(
                PublicKey {
                    key_id: expected_id,
                    data: Some(raw),
                },
                Some(&truststore),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            PublicKeyError::ThumbprintMismatch { expected, actual }
                if expected == expected_id && actual == actual_id
        ));
        assert!(table.contains(&expected_id));
        assert!(!table.is_present(&expected_id));

        // 3. Invalid certificate bytes -> Parse
        let invalid_cert = b"not a valid pem or der certificate".to_vec();
        let invalid_id = Sha256Digest::hash(&invalid_cert);
        let err = table
            .apply_event(
                PublicKey {
                    key_id: invalid_id,
                    data: Some(invalid_cert),
                },
                Some(&truststore),
            )
            .unwrap_err();
        assert!(matches!(err, PublicKeyError::Parse(_)));
        assert!(table.contains(&invalid_id));
        assert!(!table.is_present(&invalid_id));

        // 4. PEM certificate bytes are rejected (Edgehog PublicKey accepts DER only) -> Parse
        let pem_id = Sha256Digest::hash(&leaf_cert_pem);
        let err = table
            .apply_event(
                PublicKey {
                    key_id: pem_id,
                    data: Some(leaf_cert_pem),
                },
                Some(&truststore),
            )
            .unwrap_err();
        assert!(matches!(err, PublicKeyError::Parse(_)));
        assert!(table.contains(&pem_id));
        assert!(!table.is_present(&pem_id));

        // 5. CA DER certificate bytes are rejected -> Parse
        let ca_id = Sha256Digest::hash(&ca_der);
        let err = table
            .apply_event(
                PublicKey {
                    key_id: ca_id,
                    data: Some(ca_der),
                },
                Some(&truststore),
            )
            .unwrap_err();
        assert!(matches!(err, PublicKeyError::Parse(_)));
        assert!(table.contains(&ca_id));
        assert!(!table.is_present(&ca_id));

        // 6. Leaf cert without matching truststore -> Parse
        let leaf_id = Sha256Digest::hash(&leaf_cert_der);
        let err = table
            .apply_event(
                PublicKey {
                    key_id: leaf_id,
                    data: Some(leaf_cert_der),
                },
                None,
            )
            .unwrap_err();
        assert!(matches!(err, PublicKeyError::Parse(_)));
        assert!(table.contains(&leaf_id));
        assert!(!table.is_present(&leaf_id));

        let statuses: HashMap<_, _> = table.statuses().collect();
        assert_eq!(
            statuses,
            HashMap::from([
                (empty_id, PublicKeyStatus::Error),
                (expected_id, PublicKeyStatus::Error),
                (invalid_id, PublicKeyStatus::Error),
                (pem_id, PublicKeyStatus::Error),
                (ca_id, PublicKeyStatus::Error),
                (leaf_id, PublicKeyStatus::Error),
            ])
        );
    }

    #[tokio::test]
    async fn should_reconcile_missing_available_public_key_with_matcher_without_updating_policies()
    {
        let (ca_pem, _pub_pem, pub_der, _) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let mut service = ImagePolicyService::with_truststore(
            DefaultContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
        );
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let scope = "quay.io/my-org";
        let reg_id = Sha256Digest::hash(scope.as_bytes());
        let key_id = Sha256Digest::hash(&pub_der);

        // 1. Set repository -> AvailableImagePolicies = Missing
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );

        // 2. Set type = SignedBy -> AvailableImagePolicies = Missing (not in matcher until keyId arrives)
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );

        // 3. Set keyId = key_id (key not present yet) -> policy enters matcher,
        //    AvailablePublicKeys = Missing, AvailableImagePolicies = Present, ImagePolicyEvent = Created
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
                predicate::eq(AstarteData::from("Missing")),
            )
            .returning(|_, _, _| Ok(()));

        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Present,
        );

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf({
                let path_exp = format!("/{reg_id}");
                move |interface, path, data, _| {
                    interface == "io.edgehog.devicemanager.apps.ImagePolicyEvent"
                        && path == path_exp
                        && data.get("status") == Some(&AstarteData::from("Created"))
                }
            })
            .returning(|_, _, _, _| Ok(()));

        // 4. PublicKey arrives -> AvailablePublicKeys = Present, PublicKeyEvent = Created ONLY
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
                predicate::eq(AstarteData::from("Present")),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf({
                let path_exp = format!("/{key_id}");
                move |interface, path, data, _| {
                    interface == "io.edgehog.devicemanager.apps.PublicKeyEvent"
                        && path == path_exp
                        && data.get("status") == Some(&AstarteData::from("Created"))
                }
            })
            .returning(|_, _, _, _| Ok(()));

        // 5. PublicKey is unset while policy STILL references it in matcher ->
        //    AvailablePublicKeys = Missing, PublicKeyEvent = Removed ONLY
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
                predicate::eq(AstarteData::from("Missing")),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf({
                let path_exp = format!("/{key_id}");
                move |interface, path, data, _| {
                    interface == "io.edgehog.devicemanager.apps.PublicKeyEvent"
                        && path == path_exp
                        && data.get("status") == Some(&AstarteData::from("Removed"))
                }
            })
            .returning(|_, _, _, _| Ok(()));

        // 6. Unset keyId on the policy -> leaves matcher -> AvailablePublicKeys is unset!
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImagePolicies"),
                predicate::eq(format!("/{reg_id}/status")),
                predicate::eq(AstarteData::from("Missing")),
            )
            .returning(|_, _, _| Ok(()));

        service
            .handle_image_policy(&mut device, repository_event(reg_id, Some(scope)))
            .await;
        assert!(
            service
                .handle_image_policy(&mut device, type_event(reg_id, Some("SignedBy")))
                .await
                .is_none()
        );
        assert!(
            service
                .handle_image_policy(&mut device, key_id_event(reg_id, Some(&key_id.to_string())))
                .await
                .is_some()
        );
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::SignedBy(key_id)
        );
        assert!(matches!(
            service
                .evaluate_pull(&Image::new(None, "quay.io/my-org/app:1.0", None))
                .await,
            Err(PullPolicyError::MissingSigningKey(k)) if k == key_id
        ));

        // Arrival of PublicKey updates availability for reevaluation without changing PolicyMatcher
        assert_eq!(
            service
                .handle_public_key(
                    &mut device,
                    PublicKey::from_event(public_key_event(
                        &format!("/image/signing/{key_id}"),
                        Some(pub_der),
                    ))
                    .unwrap(),
                )
                .await,
            PublicKeyUpdate::Updated
        );
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::SignedBy(key_id)
        );

        // Unsetting PublicKey marks availability Updated while keeping SignedBy(key_id) in matcher
        assert_eq!(
            service
                .handle_public_key(
                    &mut device,
                    PublicKey::from_event(public_key_event(
                        &format!("/image/signing/{key_id}"),
                        None,
                    ))
                    .unwrap(),
                )
                .await,
            PublicKeyUpdate::Updated
        );
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::SignedBy(key_id)
        );
        assert!(matches!(
            service
                .evaluate_pull(&Image::new(None, "quay.io/my-org/app:1.0", None))
                .await,
            Err(PullPolicyError::MissingSigningKey(k)) if k == key_id
        ));

        // Unsetting keyId removes policy from matcher and unsets AvailablePublicKeys
        service
            .handle_image_policy(&mut device, key_id_event(reg_id, None))
            .await;
    }

    #[tokio::test]
    async fn should_report_public_key_status_and_events() {
        let tempdir = TempDir::new().unwrap();

        let (ca_pem, _raw_key, raw_key_der, _) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let policies = ImagePolicyService::with_truststore(
            DefaultContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
        );
        let key_id = crate::requests::public_key::tests::key_id_for(&raw_key_der);

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        // Valid key -> Present status and Created event
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
                predicate::eq(AstarteData::from("Present")),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf({
                let event_endpoint = format!("/{key_id}");
                move |interface, path, data, _| {
                    interface == "io.edgehog.devicemanager.apps.PublicKeyEvent"
                        && path == event_endpoint
                        && data.get("status") == Some(&AstarteData::from("Created"))
                }
            })
            .returning(|_, _, _, _| Ok(()));

        // Empty blob -> Error status and Error event
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
                predicate::eq(AstarteData::from("Error")),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf({
                let event_endpoint = format!("/{key_id}");
                move |interface, path, data, _| {
                    interface == "io.edgehog.devicemanager.apps.PublicKeyEvent"
                        && path == event_endpoint
                        && data.get("status") == Some(&AstarteData::from("Error"))
                }
            })
            .returning(|_, _, _, _| Ok(()));

        // Unset -> the status property is unset and Removed event is sent
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
            )
            .returning(|_, _| Ok(()));

        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf({
                let event_endpoint = format!("/{key_id}");
                move |interface, path, data, _| {
                    interface == "io.edgehog.devicemanager.apps.PublicKeyEvent"
                        && path == event_endpoint
                        && data.get("status") == Some(&AstarteData::from("Removed"))
                }
            })
            .returning(|_, _, _, _| Ok(()));

        let (mut service, mut handle, mut events) =
            mock_service_with_policies(&tempdir, client, device, policies).await;

        // Valid key
        let req = ContainerRequest::from_event(public_key_event(
            &format!("/image/signing/{key_id}"),
            Some(raw_key_der),
        ))
        .unwrap();
        handle
            .on_event(&CancellationToken::new(), req)
            .await
            .unwrap();
        service.on_event(events.recv().await.unwrap()).await;

        // Empty blob
        let req = ContainerRequest::from_event(public_key_event(
            &format!("/image/signing/{key_id}"),
            Some(Vec::new()),
        ))
        .unwrap();
        handle
            .on_event(&CancellationToken::new(), req)
            .await
            .unwrap();
        service.on_event(events.recv().await.unwrap()).await;

        // Unset
        let req = ContainerRequest::from_event(public_key_event(
            &format!("/image/signing/{key_id}"),
            None,
        ))
        .unwrap();
        handle
            .on_event(&CancellationToken::new(), req)
            .await
            .unwrap();
        service.on_event(events.recv().await.unwrap()).await;
    }

    #[tokio::test]
    async fn should_seed_initial_certs_report_available_public_keys_and_verify_policies() {
        use crate::properties::image_policy::tests::expect_available_image_policy_fetch;
        use crate::requests::image_policy::tests::{expect_stored_image_policies, registry_id_for};

        let (ca_pem, _, _, _) = generate_ca_and_leaf_cert(true, true);
        let ca_der = pem::parse(&ca_pem).unwrap().into_contents();
        // Standalone leaf cert signed by another CA not present in bundle
        let (_, standalone_leaf_pem, standalone_leaf_der, _) =
            generate_ca_and_leaf_cert(true, true);
        let (_, invalid_leaf_pem, invalid_leaf_der, _) = generate_ca_and_leaf_cert(false, true);

        let mut bundle = ca_pem;
        bundle.push(b'\n');
        bundle.extend_from_slice(&standalone_leaf_pem);
        bundle.push(b'\n');
        bundle.extend_from_slice(&invalid_leaf_pem);

        let truststore = TrustStore::from_bundle_bytes(&bundle).unwrap();
        assert_eq!(truststore.ca_certificates().len(), 1);
        assert_eq!(truststore.initial_certificates().len(), 3);

        let ca_key_id = Sha256Digest::hash(&ca_der);
        let valid_key_id = Sha256Digest::hash(&standalone_leaf_der);
        let invalid_key_id = Sha256Digest::hash(&invalid_leaf_der);
        let reg_id = registry_id_for("quay.io/my-org");

        let mut service = ImagePolicyService::with_truststore(
            DefaultContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
        );
        assert!(service.keys.contains(&ca_key_id));
        assert!(!service.keys.is_present(&ca_key_id));
        assert_eq!(
            service.keys.status(&ca_key_id),
            Some(PublicKeyStatus::Present)
        );
        assert!(service.keys.is_present(&valid_key_id));
        assert_eq!(
            service.keys.status(&valid_key_id),
            Some(PublicKeyStatus::Present)
        );
        assert!(service.keys.contains(&invalid_key_id));
        assert!(!service.keys.is_present(&invalid_key_id));
        assert_eq!(
            service.keys.status(&invalid_key_id),
            Some(PublicKeyStatus::Error)
        );

        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_interface_props()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq("io.edgehog.devicemanager.PublicKey"))
            .returning(|_| Ok(Vec::new()));

        device
            .expect_interface_props()
            .once()
            .in_sequence(&mut seq)
            .with(predicate::eq(
                "io.edgehog.devicemanager.apps.AvailablePublicKeys",
            ))
            .returning(|_| Ok(Vec::new()));

        let valid_key_id_str = valid_key_id.to_string();
        expect_stored_image_policies(
            &mut device,
            &mut seq,
            &[
                (reg_id, "repository", "quay.io/my-org"),
                (reg_id, "type", "SignedBy"),
                (reg_id, "keyId", &valid_key_id_str),
            ],
        );
        expect_available_image_policy_fetch(&mut device, &mut seq, Vec::new());

        // HashMap iteration order across initial certs is unspecified
        device
            .expect_set_property()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{ca_key_id}/status")),
                predicate::eq(AstarteData::from("Present")),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{valid_key_id}/status")),
                predicate::eq(AstarteData::from("Present")),
            )
            .returning(|_, _, _| Ok(()));

        device
            .expect_set_property()
            .once()
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{invalid_key_id}/status")),
                predicate::eq(AstarteData::from("Error")),
            )
            .returning(|_, _, _| Ok(()));

        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Present,
        );

        service.sync_policies_and_keys(&mut device).await.unwrap();

        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::SignedBy(valid_key_id)
        );
    }

    #[tokio::test]
    async fn should_retain_initial_cert_on_astarte_public_key_unset_or_invalid_update() {
        let (ca_pem, leaf_cert_pem, leaf_cert_der, _) = generate_ca_and_leaf_cert(true, true);
        let ca_der = pem::parse(&ca_pem).unwrap().into_contents();
        let mut bundle = ca_pem;
        bundle.push(b'\n');
        bundle.extend_from_slice(&leaf_cert_pem);

        let truststore = TrustStore::from_bundle_bytes(&bundle).unwrap();
        let ca_key_id = Sha256Digest::hash(&ca_der);
        let key_id = Sha256Digest::hash(&leaf_cert_der);
        let scope = "quay.io/my-org";
        let reg_id = Sha256Digest::hash(scope.as_bytes());

        let mut service = ImagePolicyService::with_truststore(
            DefaultContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
        );
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        // 1. Configure SignedBy policy referencing the initial cert key_id
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Present,
        );
        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, data, _| {
                interface == "io.edgehog.devicemanager.apps.ImagePolicyEvent"
                    && path == format!("/{reg_id}")
                    && data.get("status") == Some(&AstarteData::from("Created"))
            })
            .returning(|_, _, _, _| Ok(()));

        // 2. Astarte PublicKey unset for initial key_id -> stays Present, no Removed event
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
                predicate::eq(AstarteData::from("Present")),
            )
            .returning(|_, _, _| Ok(()));

        // 3. Invalid Astarte PublicKey update for initial key_id -> keeps Present status while emitting Error event
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
                predicate::eq(AstarteData::from("Present")),
            )
            .returning(|_, _, _| Ok(()));
        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, data, _| {
                interface == "io.edgehog.devicemanager.apps.PublicKeyEvent"
                    && path == format!("/{key_id}")
                    && data.get("status") == Some(&AstarteData::from("Error"))
            })
            .returning(|_, _, _, _| Ok(()));

        // 4. Matching DER PublicKey event for initial key_id -> Present + Created (same SHA-256(DER))
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{key_id}/status")),
                predicate::eq(AstarteData::from("Present")),
            )
            .returning(|_, _, _| Ok(()));
        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, data, _| {
                interface == "io.edgehog.devicemanager.apps.PublicKeyEvent"
                    && path == format!("/{key_id}")
                    && data.get("status") == Some(&AstarteData::from("Created"))
            })
            .returning(|_, _, _, _| Ok(()));

        // 5. Astarte PublicKey unset for initial CA key_id -> stays Present, no Removed event
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{ca_key_id}/status")),
                predicate::eq(AstarteData::from("Present")),
            )
            .returning(|_, _, _| Ok(()));

        service
            .handle_image_policy(&mut device, repository_event(reg_id, Some(scope)))
            .await;
        service
            .handle_image_policy(&mut device, type_event(reg_id, Some("SignedBy")))
            .await;
        service
            .handle_image_policy(&mut device, key_id_event(reg_id, Some(&key_id.to_string())))
            .await;

        let update = service
            .handle_public_key(
                &mut device,
                PublicKey::from_event(public_key_event(&format!("/image/signing/{key_id}"), None))
                    .unwrap(),
            )
            .await;
        assert_eq!(update, PublicKeyUpdate::Unchanged);

        let update = service
            .handle_public_key(
                &mut device,
                PublicKey::from_event(public_key_event(
                    &format!("/image/signing/{key_id}"),
                    Some(Vec::new()),
                ))
                .unwrap(),
            )
            .await;
        assert_eq!(update, PublicKeyUpdate::Unchanged);

        let update = service
            .handle_public_key(
                &mut device,
                PublicKey::from_event(public_key_event(
                    &format!("/image/signing/{key_id}"),
                    Some(leaf_cert_der),
                ))
                .unwrap(),
            )
            .await;
        assert_eq!(update, PublicKeyUpdate::Unchanged);

        let update = service
            .handle_public_key(
                &mut device,
                PublicKey::from_event(public_key_event(
                    &format!("/image/signing/{ca_key_id}"),
                    None,
                ))
                .unwrap(),
            )
            .await;
        assert_eq!(update, PublicKeyUpdate::Unchanged);

        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::SignedBy(key_id)
        );
    }

    #[tokio::test]
    async fn should_keep_missing_available_public_key_while_another_policy_references_it() {
        let mut service = ImagePolicyService::new(DefaultContainerPolicy::InsecureAcceptAnything);
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let scope1 = "quay.io/org-one";
        let reg1 = Sha256Digest::hash(scope1.as_bytes());
        let scope2 = "quay.io/org-two";
        let reg2 = Sha256Digest::hash(scope2.as_bytes());
        let missing_key_id = Sha256Digest::hash(b"shared-missing-key");

        // 1. Policy 1 becomes complete -> sends AvailablePublicKeys = Missing once, then Present + Created
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg1,
            ImagePolicyStatus::Missing,
        );
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg1,
            ImagePolicyStatus::Missing,
        );
        device
            .expect_set_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{missing_key_id}/status")),
                predicate::eq(AstarteData::from("Missing")),
            )
            .returning(|_, _, _| Ok(()));
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg1,
            ImagePolicyStatus::Present,
        );
        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, data, _| {
                interface == "io.edgehog.devicemanager.apps.ImagePolicyEvent"
                    && path == format!("/{reg1}")
                    && data.get("status") == Some(&AstarteData::from("Created"))
            })
            .returning(|_, _, _, _| Ok(()));

        // 2. Policy 2 becomes complete with same missing key -> NO duplicate AvailablePublicKeys Missing
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg2,
            ImagePolicyStatus::Missing,
        );
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg2,
            ImagePolicyStatus::Missing,
        );
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg2,
            ImagePolicyStatus::Present,
        );
        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, data, _| {
                interface == "io.edgehog.devicemanager.apps.ImagePolicyEvent"
                    && path == format!("/{reg2}")
                    && data.get("status") == Some(&AstarteData::from("Created"))
            })
            .returning(|_, _, _, _| Ok(()));

        // 3. Unset Policy 1 keyId -> Policy 2 still references missing_key_id, so NO AvailablePublicKeys unset
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg1,
            ImagePolicyStatus::Missing,
        );

        // 4. Unset Policy 2 keyId -> no policy references missing_key_id anymore -> AvailablePublicKeys IS unset
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{missing_key_id}/status")),
            )
            .returning(|_, _| Ok(()));
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg2,
            ImagePolicyStatus::Missing,
        );

        let key_str = missing_key_id.to_string();
        for ev in [
            repository_event(reg1, Some(scope1)),
            type_event(reg1, Some("SignedBy")),
            key_id_event(reg1, Some(&key_str)),
            repository_event(reg2, Some(scope2)),
            type_event(reg2, Some("SignedBy")),
            key_id_event(reg2, Some(&key_str)),
            key_id_event(reg1, None),
            key_id_event(reg2, None),
        ] {
            service.handle_image_policy(&mut device, ev).await;
        }
    }
}
