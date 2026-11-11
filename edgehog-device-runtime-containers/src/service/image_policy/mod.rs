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

//! Container image pull policy engine and service.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt::Debug,
    str::FromStr,
    sync::{Arc, Mutex},
};

use aho_corasick::{
    AhoCorasick, Anchored, BuildError, Input, StartKind, automaton::OverlappingState,
};
use astarte_device_sdk::properties::PropAccess;
use bollard::models::ImageInspect;
use sigstore::{cosign::verification_constraint::CertificateVerifier, registry::OciReference};
use tracing::{debug, error, instrument, warn};

pub use crate::util::{Sha256Digest, Sha256DigestError};
use crate::{
    docker::image::Image,
    events::{
        DatastreamEvent,
        image_policy::{ImagePolicyEvent, ImagePolicyEventStatus},
        public_key::{PublicKeyEvent, PublicKeyEventStatus},
    },
    properties::{
        Client,
        image_policy::{AvailableImagePolicy, ContainerPolicy, ImagePolicyStatus},
        public_key::{AvailablePublicKey, PublicKeyStatus},
    },
    requests::{
        image_policy::{ImagePolicy, ImagePolicyMapping, PolicyRequirement},
        public_key::PublicKey,
    },
    service::{
        ServiceError,
        sigstore::{
            CosignVerifier, KeyParseError, SignatureError, TrustStore, parse_certificate_verifier,
        },
    },
};

mod reference;

use self::reference::{normalize_image_reference, normalize_policy_scope};

/// Error returned when validating or building container image policies.
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum PolicyError {
    /// repository policy scope cannot be empty
    EmptyRepository,
    /// invalid repository policy scope `{0}`
    InvalidRepository(String),
    /// repository scope hash `{expected}` does not match policy id `{actual}`
    RegistryIdMismatch {
        /// Expected SHA-256 hash of the raw repository string.
        expected: Sha256Digest,
        /// Actual registry id from the Astarte endpoint path.
        actual: Sha256Digest,
    },
    /// duplicate policy for normalized repository scope `{0}`
    DuplicateRepository(String),
    /// unrecognized image policy requirement `{0}`
    InvalidPolicyType(String),
    /// invalid image policy keyId `{0}`
    InvalidKeyId(String),
    /// couldn't build policy prefix matcher
    BuildMatcher(#[from] BuildError),
}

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
    /// couldn't parse public key or X.509 signing certificate
    Parse(#[from] KeyParseError),
}

/// Result of evaluating an image pull against the active [`ImagePolicyService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PullDecision {
    /// Pull without cryptographic signature verification (`InsecureAcceptAnything`).
    Allow,
    /// Signature verified against the remote registry; pull pinned to `manifest_digest`.
    Verified { manifest_digest: String },
}

/// Reason why pulling an image was blocked by [`ImagePolicyService`].
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub(crate) enum PullPolicyError {
    /// image pull rejected by active policy
    Rejected,
    /// image signature verification failed
    SignatureFailed(#[from] SignatureError),
}

/// Effective runtime policy resolved for a normalized image repository.
#[derive(Debug, Clone)]
pub(crate) enum EffectivePolicy {
    Allow,
    Reject,
    /// Fail-closed state for a `SignedBy` rule whose signing key is unset, missing, or invalid.
    MissingSigningKey,
    SignedBy {
        key_id: Sha256Digest,
        verifier: Arc<CertificateVerifier>,
    },
}

impl PartialEq for EffectivePolicy {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Allow, Self::Allow)
            | (Self::Reject, Self::Reject)
            | (Self::MissingSigningKey, Self::MissingSigningKey) => true,
            (
                Self::SignedBy {
                    key_id: k1,
                    verifier: v1,
                },
                Self::SignedBy {
                    key_id: k2,
                    verifier: v2,
                },
            ) => k1 == k2 && Arc::ptr_eq(v1, v2),
            _ => false,
        }
    }
}

impl Eq for EffectivePolicy {}

impl EffectivePolicy {
    fn from_default(default: ContainerPolicy) -> Self {
        match default {
            ContainerPolicy::InsecureAcceptAnything => Self::Allow,
            ContainerPolicy::Reject => Self::Reject,
            ContainerPolicy::SignedBy(_) => Self::MissingSigningKey,
        }
    }

    fn to_container_policy(&self) -> ContainerPolicy {
        match self {
            Self::Allow => ContainerPolicy::InsecureAcceptAnything,
            Self::Reject | Self::MissingSigningKey => ContainerPolicy::Reject,
            Self::SignedBy { key_id, .. } => ContainerPolicy::SignedBy(*key_id),
        }
    }

    /// Returns `Some(bool)` when the `/verified` outcome is known statically without inspecting
    /// manifest signatures (`Allow -> true`, `Reject | MissingSigningKey -> false`), or `None` for
    /// `SignedBy`.
    pub(crate) const fn static_verified(&self) -> Option<bool> {
        match self {
            Self::Allow => Some(true),
            Self::Reject | Self::MissingSigningKey => Some(false),
            Self::SignedBy { .. } => None,
        }
    }
}

/// Snapshot of the previous policy matcher returned when [`ImagePolicyService`] rebuilds the
/// active matcher, allowing callers to detect which pulled images changed governing policy.
#[derive(Debug)]
pub(crate) struct PolicySnapshot {
    default: ContainerPolicy,
    matcher: PolicyMatcher,
}

impl PolicySnapshot {
    pub(crate) fn effective_policy_for(&self, image_reference: &str) -> EffectivePolicy {
        let Some(canonical) = normalize_image_reference(image_reference) else {
            return EffectivePolicy::Reject;
        };

        self.matcher
            .match_canonical(&canonical)
            .unwrap_or_else(|| EffectivePolicy::from_default(self.default))
    }

    /// Returns `true` if `image_reference` resolves to the exact same [`EffectivePolicy`] under
    /// both this snapshot and `current`.
    pub(crate) fn has_same_policy(
        &self,
        current: &ImagePolicyService,
        image_reference: &str,
    ) -> bool {
        let Some(canonical) = normalize_image_reference(image_reference) else {
            return true;
        };
        let prev_policy = self
            .matcher
            .match_canonical(&canonical)
            .unwrap_or_else(|| EffectivePolicy::from_default(self.default));
        let cur_policy = current
            .matcher
            .match_canonical(&canonical)
            .unwrap_or_else(|| EffectivePolicy::from_default(current.default));

        prev_policy == cur_policy
    }
}

/// Stored state of a public key in [`PublicKeyTable`].
#[derive(Debug, Clone)]
enum PublicKeyEntry {
    Present(Arc<CertificateVerifier>),
    Error,
}

impl PublicKeyEntry {
    const fn status(&self) -> PublicKeyStatus {
        match self {
            Self::Present(_) => PublicKeyStatus::Present,
            Self::Error => PublicKeyStatus::Error,
        }
    }
}

/// Accumulator table of container image signing public keys indexed by [`Sha256Digest`].
#[derive(Debug, Default)]
struct PublicKeyTable {
    map: HashMap<Sha256Digest, PublicKeyEntry>,
}

impl PublicKeyTable {
    fn apply_event(
        &mut self,
        event: PublicKey,
        truststore: Option<&TrustStore>,
    ) -> Result<Option<Arc<CertificateVerifier>>, PublicKeyError> {
        let PublicKey { key_id, data } = event;

        let Some(bytes) = data else {
            self.map.remove(&key_id);
            return Ok(None);
        };

        if bytes.is_empty() {
            self.map.insert(key_id, PublicKeyEntry::Error);
            return Err(PublicKeyError::EmptyKey);
        }

        let actual = Sha256Digest::hash(&bytes);
        if actual != key_id {
            self.map.insert(key_id, PublicKeyEntry::Error);
            return Err(PublicKeyError::ThumbprintMismatch {
                expected: key_id,
                actual,
            });
        }

        match parse_certificate_verifier(&bytes, truststore) {
            Ok(verifier) => {
                let verifier = Arc::new(verifier);
                self.map
                    .insert(key_id, PublicKeyEntry::Present(Arc::clone(&verifier)));
                Ok(Some(verifier))
            }
            Err(err) => {
                self.map.insert(key_id, PublicKeyEntry::Error);
                Err(PublicKeyError::Parse(err))
            }
        }
    }

    fn get_verifier(&self, id: &Sha256Digest) -> Option<&Arc<CertificateVerifier>> {
        match self.map.get(id) {
            Some(PublicKeyEntry::Present(verifier)) => Some(verifier),
            _ => None,
        }
    }

    fn is_present(&self, id: &Sha256Digest) -> bool {
        self.get_verifier(id).is_some()
    }

    fn contains(&self, id: &Sha256Digest) -> bool {
        self.map.contains_key(id)
    }

    fn statuses(&self) -> impl Iterator<Item = (Sha256Digest, PublicKeyStatus)> + '_ {
        self.map.iter().map(|(&id, entry)| (id, entry.status()))
    }
}

/// Manages dynamic container image pull policies, public keys, and signature verification.
#[derive(Debug, Default)]
pub struct ImagePolicyService {
    default: ContainerPolicy,
    truststore: Option<TrustStore>,
    keys: PublicKeyTable,
    table: PolicyTable,
    matcher: PolicyMatcher,
    verifier: CosignVerifier,
    verification_cache: Mutex<HashMap<(Sha256Digest, Sha256Digest), bool>>,
}

impl ImagePolicyService {
    /// Creates a new [`ImagePolicyService`] with the given fallback `default` policy and no
    /// certificate truststore.
    #[must_use]
    pub fn new(default: ContainerPolicy) -> Self {
        Self::with_truststore(default, None)
    }

    /// Creates a new [`ImagePolicyService`] with the given fallback `default` policy and optional
    /// X.509 certificate [`TrustStore`].
    #[must_use]
    pub fn with_truststore(default: ContainerPolicy, truststore: Option<TrustStore>) -> Self {
        Self {
            default,
            truststore,
            keys: PublicKeyTable::default(),
            table: PolicyTable::default(),
            matcher: PolicyMatcher::default(),
            verifier: CosignVerifier::default(),
            verification_cache: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_cosign_provider(
        default: ContainerPolicy,
        truststore: Option<TrustStore>,
        provider: crate::service::sigstore::tests::MockCosignProvider,
    ) -> Self {
        Self {
            default,
            truststore,
            keys: PublicKeyTable::default(),
            table: PolicyTable::default(),
            matcher: PolicyMatcher::default(),
            verifier: CosignVerifier::with_mock_provider(provider),
            verification_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Loads stored `PublicKey` and `ImagePolicy` properties from Astarte, reconciles
    /// `AvailablePublicKeys` (including `Missing` status for referenced non-existent keys) and
    /// `AvailableImagePolicies`, and returns `Ok(true)` if any enforced policy rule was applied.
    #[instrument(skip_all)]
    pub(crate) async fn sync_policies_and_keys<D>(
        &mut self,
        device: &mut D,
    ) -> Result<bool, ServiceError>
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

        let policy_events = ImagePolicy::fetch(device).await?;
        let mut available_policies = AvailableImagePolicy::fetch(device).await?;

        let mut rebuild = false;
        let mut error_ids = HashSet::new();

        for event in policy_events {
            let registry_id = event.registry_id;
            available_policies.remove(&registry_id);

            match self.table.apply_event(event, &self.keys) {
                Ok((_outcome, matcher_changed)) => rebuild |= matcher_changed,
                Err(error) => {
                    warn!(
                        error = format!("{:#}", eyre::Report::new(error)),
                        %registry_id,
                        "ignoring invalid stored ImagePolicy rule"
                    );

                    error_ids.insert(registry_id);
                }
            }
        }

        let mut applied = false;
        if rebuild {
            match self.table.build_matcher(&self.keys) {
                Ok(matcher) => {
                    self.matcher = matcher;
                    applied = true;
                }
                Err(error) => {
                    error!(
                        %error,
                        "couldn't rebuild the image policy matcher, keeping the stale one"
                    );
                }
            }
        }

        // Compute referenced keys missing from PublicKeyTable
        let missing_referenced_keys: HashSet<Sha256Digest> = self
            .table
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

        // Unset stale AvailableImagePolicies properties that are no longer active
        for policy_id in available_policies {
            if self.table.status(&policy_id, &self.keys).is_none()
                && !error_ids.contains(&policy_id)
            {
                AvailableImagePolicy::new(policy_id).unset(device).await;
            }
        }

        // Update status of AvailableImagePolicies
        for (id, status) in self.table.statuses(&self.keys) {
            if !error_ids.contains(&id) {
                AvailableImagePolicy::new(id).send(device, status).await;
            }
        }

        // Set error status for invalid stored rules
        for id in error_ids {
            AvailableImagePolicy::new(id)
                .send(device, ImagePolicyStatus::Error)
                .await;
        }

        Ok(applied)
    }

    /// Applies a live [`ImagePolicy`] update, reconciles `AvailableImagePolicies`,
    /// `ImagePolicyEvent`, and `AvailablePublicKeys` (`Missing` for non-existent referenced keys),
    /// and returns the previous [`PolicySnapshot`] if the enforced matcher changed.
    #[instrument(skip_all, fields(registry_id = %policy.registry_id))]
    pub(crate) async fn handle_image_policy<D>(
        &mut self,
        device: &mut D,
        policy: ImagePolicy,
    ) -> Option<PolicySnapshot>
    where
        D: Client + Send + Sync + 'static,
    {
        let registry_id = policy.registry_id;
        let prev_referenced_key = self.table.referenced_key_for(&registry_id);

        let (outcome, prev_snapshot) = match self.apply_event(policy) {
            Ok(res) => res,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    %registry_id,
                    "couldn't apply image policy"
                );

                AvailableImagePolicy::new(registry_id)
                    .send(device, ImagePolicyStatus::Error)
                    .await;

                ImagePolicyEvent::with_error(ImagePolicyEventStatus::Error, &error)
                    .send(&registry_id, device)
                    .await;

                return None;
            }
        };

        let new_referenced_key = self.table.referenced_key_for(&registry_id);
        if new_referenced_key != prev_referenced_key {
            if let Some(new_key) = new_referenced_key
                && !self.keys.contains(&new_key)
            {
                AvailablePublicKey::new(new_key)
                    .send(device, PublicKeyStatus::Missing)
                    .await;
            }

            if let Some(old_key) = prev_referenced_key
                && !self.keys.contains(&old_key)
                && !self.table.is_key_referenced(&old_key)
            {
                AvailablePublicKey::new(old_key).unset(device).await;
            }
        }

        match outcome {
            PolicyOutcome::Applied => {
                AvailableImagePolicy::new(registry_id)
                    .send(device, ImagePolicyStatus::Present)
                    .await;

                ImagePolicyEvent::with_status(ImagePolicyEventStatus::Created)
                    .send(&registry_id, device)
                    .await;
            }
            PolicyOutcome::Incomplete => {
                AvailableImagePolicy::new(registry_id)
                    .send(device, ImagePolicyStatus::Missing)
                    .await;
            }
            PolicyOutcome::Unset => {
                AvailableImagePolicy::new(registry_id).unset(device).await;

                ImagePolicyEvent::with_status(ImagePolicyEventStatus::Removed)
                    .send(&registry_id, device)
                    .await;
            }
            PolicyOutcome::Unchanged => {
                if let Some(status) = self.status(&registry_id) {
                    AvailableImagePolicy::new(registry_id)
                        .send(device, status)
                        .await;
                }
            }
        }

        prev_snapshot
    }

    /// Applies a live [`PublicKey`] update, publishes `AvailablePublicKeys` and `PublicKeyEvent`,
    /// cross-triggers any `SignedBy` policies referencing `key.key_id`, and returns the previous
    /// [`PolicySnapshot`] if the enforced matcher changed.
    #[instrument(skip_all, fields(key_id = %key.key_id))]
    pub(crate) async fn handle_public_key<D>(
        &mut self,
        device: &mut D,
        key: PublicKey,
    ) -> Option<PolicySnapshot>
    where
        D: Client + Send + Sync + 'static,
    {
        let key_id = key.key_id;

        // Evict cached verification outcomes for this key whenever its state changes
        self.verification_cache
            .lock()
            .expect("verification cache lock poisoned")
            .retain(|&(_, cached_key_id), _| cached_key_id != key_id);

        // Snapshot status and enforced state of policies referencing `key_id` before updating key
        let affected_before: Vec<(Sha256Digest, ImagePolicyStatus, Option<EffectivePolicy>)> = self
            .table
            .policies_referencing_key(&key_id)
            .map(|(reg_id, entry)| {
                (
                    reg_id,
                    entry.status(&self.keys),
                    entry.enforced_rule(&self.keys).map(|(_, p)| p),
                )
            })
            .collect();

        match self.keys.apply_event(key, self.truststore.as_ref()) {
            Ok(Some(_verifier)) => {
                AvailablePublicKey::new(key_id)
                    .send(device, PublicKeyStatus::Present)
                    .await;

                PublicKeyEvent::with_status(PublicKeyEventStatus::Created)
                    .send(&key_id, device)
                    .await;
            }
            Ok(None) => {
                if self.table.is_key_referenced(&key_id) {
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
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    %key_id,
                    "couldn't apply public key"
                );

                AvailablePublicKey::new(key_id)
                    .send(device, PublicKeyStatus::Error)
                    .await;

                PublicKeyEvent::with_error(PublicKeyEventStatus::Error, &error)
                    .send(&key_id, device)
                    .await;
            }
        }

        let mut matcher_changed = false;
        let mut status_transitions = Vec::new();

        for (reg_id, old_status, old_enforced) in affected_before {
            if let Some(entry) = self.table.map.get(&reg_id) {
                let new_status = entry.status(&self.keys);
                let new_enforced = entry.enforced_rule(&self.keys).map(|(_, p)| p);

                if new_enforced != old_enforced {
                    matcher_changed = true;
                }

                if new_status != old_status {
                    status_transitions.push((reg_id, new_status));
                }
            }
        }

        let mut prev_snapshot = None;
        if matcher_changed {
            match self.table.build_matcher(&self.keys) {
                Ok(matcher) => {
                    let prev = std::mem::replace(&mut self.matcher, matcher);
                    prev_snapshot = Some(PolicySnapshot {
                        default: self.default,
                        matcher: prev,
                    });
                }
                Err(error) => {
                    error!(
                        %error,
                        "couldn't rebuild the image policy matcher after public key update, keeping the stale one"
                    );
                }
            }
        }

        for (reg_id, new_status) in status_transitions {
            AvailableImagePolicy::new(reg_id)
                .send(device, new_status)
                .await;

            if new_status == ImagePolicyStatus::Present {
                ImagePolicyEvent::with_status(ImagePolicyEventStatus::Created)
                    .send(&reg_id, device)
                    .await;
            }
        }

        prev_snapshot
    }

    /// Applies a single [`ImagePolicy`] event and rebuilds the [`PolicyMatcher`] if any enforced
    /// rule changed, returning the [`PolicyOutcome`] and previous [`PolicySnapshot`] (when rebuilt).
    pub(crate) fn apply_event(
        &mut self,
        event: ImagePolicy,
    ) -> Result<(PolicyOutcome, Option<PolicySnapshot>), PolicyError> {
        let (outcome, matcher_changed) = self.table.apply_event(event, &self.keys)?;

        if !matcher_changed {
            return Ok((outcome, None));
        }

        let matcher = self.table.build_matcher(&self.keys).inspect_err(|error| {
            error!(
                %error,
                "couldn't rebuild the image policy matcher, keeping the stale one"
            );
        })?;

        let prev = std::mem::replace(&mut self.matcher, matcher);

        Ok((
            outcome,
            Some(PolicySnapshot {
                default: self.default,
                matcher: prev,
            }),
        ))
    }

    /// Returns the current [`ImagePolicyStatus`] for `id`, or `None` if all fields are unset.
    pub(crate) fn status(&self, id: &Sha256Digest) -> Option<ImagePolicyStatus> {
        self.table.status(id, &self.keys)
    }

    /// Resolves the [`EffectivePolicy`] for `image_reference`.
    pub(crate) fn effective_policy_for(&self, image_reference: &str) -> EffectivePolicy {
        let Some(canonical) = normalize_image_reference(image_reference) else {
            debug!(
                image_reference,
                "invalid OCI image reference, rejecting by policy"
            );
            return EffectivePolicy::Reject;
        };
        let policy = self
            .matcher
            .match_canonical(&canonical)
            .unwrap_or_else(|| EffectivePolicy::from_default(self.default));

        debug!(
            image_reference,
            canonical_repository = %canonical,
            ?policy,
            "evaluated container image policy"
        );

        policy
    }

    /// Evaluates the effective [`ContainerPolicy`] for the given image reference.
    #[must_use]
    pub fn policy_for(&self, image_reference: &str) -> ContainerPolicy {
        self.effective_policy_for(image_reference)
            .to_container_policy()
    }

    /// Returns `true` if pulling `image_reference` is permitted without signature verification.
    #[cfg(test)]
    pub(crate) fn is_allowed(&self, image_reference: &str) -> bool {
        self.policy_for(image_reference).is_allowed()
    }

    /// Evaluates whether `image` may be pulled under the active policy, performing remote Sigstore
    /// verification before any layers are downloaded when governed by `SignedBy`.
    pub(crate) async fn evaluate_pull(
        &self,
        image: &Image,
    ) -> Result<PullDecision, PullPolicyError> {
        match self.effective_policy_for(&image.reference) {
            EffectivePolicy::Allow => Ok(PullDecision::Allow),
            EffectivePolicy::Reject | EffectivePolicy::MissingSigningKey => {
                Err(PullPolicyError::Rejected)
            }
            EffectivePolicy::SignedBy { key_id, verifier } => {
                let credentials = image
                    .docker_credentials()
                    .map_err(SignatureError::RegistryAuth)?;

                let manifest_digest = self
                    .verifier
                    .verify_for_pull(&image.reference, credentials, &verifier)
                    .await?;

                if let Some(digest_sha256) = parse_sha256_manifest_digest(&manifest_digest) {
                    self.verification_cache
                        .lock()
                        .expect("verification cache lock poisoned")
                        .insert((digest_sha256, key_id), true);
                }

                Ok(PullDecision::Verified { manifest_digest })
            }
        }
    }

    /// Evaluates `/verified` (`AvailableImages`) for an already-pulled local image.
    pub(crate) async fn verify_pulled_image(&self, image: &Image, inspect: &ImageInspect) -> bool {
        match self.effective_policy_for(&image.reference) {
            EffectivePolicy::Allow => true,
            EffectivePolicy::Reject | EffectivePolicy::MissingSigningKey => false,
            EffectivePolicy::SignedBy { key_id, verifier } => {
                let Some((manifest_digest_str, digest_sha256)) =
                    extract_local_manifest_digest(&image.reference, inspect)
                else {
                    debug!(
                        reference = %image.reference,
                        "pulled image has no registry manifest digest for SignedBy verification"
                    );
                    return false;
                };

                if let Some(cached) = self
                    .verification_cache
                    .lock()
                    .expect("verification cache lock poisoned")
                    .get(&(digest_sha256, key_id))
                    .copied()
                {
                    return cached;
                }

                let Ok(credentials) = image.docker_credentials() else {
                    warn!(
                        reference = %image.reference,
                        "couldn't decode registry credentials while verifying pulled image"
                    );
                    return false;
                };

                match self
                    .verifier
                    .verify_manifest_digest(
                        &image.reference,
                        &manifest_digest_str,
                        credentials,
                        &verifier,
                    )
                    .await
                {
                    Ok(verified) => {
                        self.verification_cache
                            .lock()
                            .expect("verification cache lock poisoned")
                            .insert((digest_sha256, key_id), verified);
                        verified
                    }
                    Err(SignatureError::VerificationFailed { .. }) => {
                        self.verification_cache
                            .lock()
                            .expect("verification cache lock poisoned")
                            .insert((digest_sha256, key_id), false);
                        false
                    }
                    Err(error) => {
                        warn!(
                            error = format!("{error:#}"),
                            reference = %image.reference,
                            "couldn't verify pulled image signature against registry"
                        );
                        false
                    }
                }
            }
        }
    }
}

fn parse_sha256_manifest_digest(digest: &str) -> Option<Sha256Digest> {
    digest
        .strip_prefix("sha256:")
        .and_then(|hex| Sha256Digest::from_str(hex).ok())
}

fn extract_local_manifest_digest(
    reference: &str,
    inspect: &ImageInspect,
) -> Option<(String, Sha256Digest)> {
    let target = OciReference::from_str(reference.trim()).ok()?;

    if let Some(digest_part) = target.digest()
        && let Some(parsed) = parse_sha256_manifest_digest(digest_part)
    {
        return Some((digest_part.to_string(), parsed));
    }

    let repo_digests = inspect.repo_digests.as_ref()?;

    for entry in repo_digests {
        if let Ok(entry_ref) = OciReference::from_str(entry.trim())
            && entry_ref.registry() == target.registry()
            && entry_ref.repository() == target.repository()
            && let Some(digest_part) = entry_ref.digest()
            && let Some(parsed) = parse_sha256_manifest_digest(digest_part)
        {
            return Some((digest_part.to_string(), parsed));
        }
    }

    if repo_digests.len() == 1
        && let Ok(entry_ref) = OciReference::from_str(repo_digests[0].trim())
        && let Some(digest_part) = entry_ref.digest()
        && let Some(parsed) = parse_sha256_manifest_digest(digest_part)
    {
        return Some((digest_part.to_string(), parsed));
    }

    None
}

/// Outcome of applying an [`ImagePolicy`] event to a [`PolicyTable`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyOutcome {
    /// The policy rule is complete (`Present`) and has been applied.
    Applied,
    /// The previously complete (`Present`) rule became incomplete (`Missing`).
    Incomplete,
    /// All the fields of the policy rule have been unset.
    Unset,
    /// The policy rule didn't transition into or out of a new complete `(repository, policy)`
    /// configuration.
    Unchanged,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CompletePolicy<'a> {
    repository: Cow<'a, str>,
    policy: ContainerPolicy,
}

impl<'a> CompletePolicy<'a> {
    fn new(repository: &'a str, policy: ContainerPolicy) -> Self {
        Self {
            repository: Cow::Borrowed(repository),
            policy,
        }
    }

    fn into_static(self) -> CompletePolicy<'static> {
        CompletePolicy {
            repository: Cow::Owned(self.repository.into_owned()),
            policy: self.policy,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TempPolicy {
    repository: Option<String>,
    key_id: Option<Sha256Digest>,
    ty: Option<PolicyRequirement>,
}

impl TempPolicy {
    const fn is_empty(&self) -> bool {
        self.repository.is_none() && self.key_id.is_none() && self.ty.is_none()
    }

    const fn referenced_key(&self) -> Option<Sha256Digest> {
        match self.ty {
            Some(PolicyRequirement::Reject) => None,
            Some(PolicyRequirement::SignedBy) | None => self.key_id,
        }
    }

    fn complete_policy(&self, keys: &PublicKeyTable) -> Option<CompletePolicy<'_>> {
        let repository = self.repository.as_deref()?;
        let policy = match self.ty? {
            PolicyRequirement::Reject => ContainerPolicy::Reject,
            PolicyRequirement::SignedBy => {
                let key_id = self.key_id?;
                if !keys.is_present(&key_id) {
                    return None;
                }
                ContainerPolicy::SignedBy(key_id)
            }
        };

        Some(CompletePolicy::new(repository, policy))
    }

    /// Returns the enforced matcher rule for this policy, including fail-closed
    /// [`EffectivePolicy::MissingSigningKey`] whenever `repository` and `type == SignedBy` are set
    /// without a valid `Present` key.
    fn enforced_rule(&self, keys: &PublicKeyTable) -> Option<(Cow<'_, str>, EffectivePolicy)> {
        let repository = self.repository.as_deref()?;
        let effective = match self.ty? {
            PolicyRequirement::Reject => EffectivePolicy::Reject,
            PolicyRequirement::SignedBy => match self.key_id.and_then(|k| {
                keys.get_verifier(&k)
                    .map(|verifier| (k, Arc::clone(verifier)))
            }) {
                Some((key_id, verifier)) => EffectivePolicy::SignedBy { key_id, verifier },
                None => EffectivePolicy::MissingSigningKey,
            },
        };

        Some((Cow::Borrowed(repository), effective))
    }

    fn status(&self, keys: &PublicKeyTable) -> ImagePolicyStatus {
        if self.complete_policy(keys).is_some() {
            ImagePolicyStatus::Present
        } else {
            ImagePolicyStatus::Missing
        }
    }
}

#[derive(Debug, Default)]
struct PolicyMatcher {
    ac: Option<AhoCorasick>,
    policies: Vec<EffectivePolicy>,
}

impl PolicyMatcher {
    fn build<'a, I>(entries: I) -> Result<Self, PolicyError>
    where
        I: IntoIterator<Item = (Cow<'a, str>, EffectivePolicy)>,
    {
        let (patterns, policies): (Vec<Cow<'a, str>>, Vec<EffectivePolicy>) =
            entries.into_iter().unzip();

        if patterns.is_empty() {
            return Ok(Self::default());
        }

        let ac = AhoCorasick::builder()
            .start_kind(StartKind::Anchored)
            .build(patterns.iter().map(|s| s.as_bytes()))?;

        Ok(Self {
            ac: Some(ac),
            policies,
        })
    }

    fn match_canonical(&self, canonical_repo: &str) -> Option<EffectivePolicy> {
        let ac = self.ac.as_ref()?;

        let input = Input::new(canonical_repo).anchored(Anchored::Yes);
        let mut state = OverlappingState::start();
        let mut best_match: Option<(usize, usize)> = None;

        loop {
            if let Err(error) = ac.try_find_overlapping(input.clone(), &mut state) {
                error!(%error, "unexpected error searching image policy matcher");
                return None;
            }

            let Some(mat) = state.get_match() else {
                break;
            };

            debug_assert_eq!(mat.start(), 0);

            let end = mat.end();
            if end == canonical_repo.len() || canonical_repo.as_bytes().get(end) == Some(&b'/') {
                match best_match {
                    Some((best_end, _)) if best_end >= end => {}
                    _ => {
                        best_match = Some((end, mat.pattern().as_usize()));
                    }
                }
            }
        }

        best_match.and_then(|(_, pattern_idx)| self.policies.get(pattern_idx).cloned())
    }
}

/// Accumulator table of dynamic container image policies indexed by [`Sha256Digest`].
#[derive(Debug, Default)]
struct PolicyTable {
    map: HashMap<Sha256Digest, TempPolicy>,
}

enum ValidatedMapping {
    Repository(Option<String>),
    Type(Option<PolicyRequirement>),
    KeyId(Option<Sha256Digest>),
}

impl PolicyTable {
    /// Applies a single [`ImagePolicy`] event to `self.map` without rebuilding the matcher,
    /// returning `(outcome, matcher_changed)`.
    pub(crate) fn apply_event(
        &mut self,
        event: ImagePolicy,
        keys: &PublicKeyTable,
    ) -> Result<(PolicyOutcome, bool), PolicyError> {
        let ImagePolicy {
            registry_id: id,
            mapping,
        } = event;

        let validated = match mapping {
            ImagePolicyMapping::Repository(Some(raw_scope)) => {
                let repository = self.validate_repository_scope(id, &raw_scope)?;
                ValidatedMapping::Repository(Some(repository))
            }
            ImagePolicyMapping::Repository(None) => ValidatedMapping::Repository(None),
            ImagePolicyMapping::Type(Some(raw_ty)) => {
                let req = PolicyRequirement::from_str(&raw_ty)
                    .map_err(|()| PolicyError::InvalidPolicyType(raw_ty))?;

                ValidatedMapping::Type(Some(req))
            }
            ImagePolicyMapping::Type(None) => ValidatedMapping::Type(None),
            ImagePolicyMapping::KeyId(Some(raw_key_id)) => {
                let key_id = Sha256Digest::from_str(&raw_key_id)
                    .map_err(|_| PolicyError::InvalidKeyId(raw_key_id))?;
                ValidatedMapping::KeyId(Some(key_id))
            }
            ImagePolicyMapping::KeyId(None) => ValidatedMapping::KeyId(None),
        };

        let entry = self.map.entry(id).or_default();
        let prev_complete = entry.complete_policy(keys).map(CompletePolicy::into_static);
        let prev_enforced = entry
            .enforced_rule(keys)
            .map(|(repo, pol)| (repo.into_owned(), pol));

        match validated {
            ValidatedMapping::Repository(repository) => {
                entry.repository = repository;
            }
            ValidatedMapping::Type(req) => {
                entry.ty = req;
            }
            ValidatedMapping::KeyId(key_id) => {
                entry.key_id = key_id;
            }
        }

        if entry.is_empty() {
            self.map.remove(&id);

            return Ok((PolicyOutcome::Unset, prev_enforced.is_some()));
        }

        let new_complete = entry.complete_policy(keys);
        let new_enforced = entry.enforced_rule(keys);

        let matcher_changed = match (&new_enforced, &prev_enforced) {
            (Some((new_repo, new_pol)), Some((prev_repo, prev_pol))) => {
                new_repo.as_ref() != prev_repo.as_str() || new_pol != prev_pol
            }
            (None, None) => false,
            _ => true,
        };

        let outcome = match (new_complete, prev_complete) {
            (Some(new), Some(prev)) if new == prev => PolicyOutcome::Unchanged,
            (Some(_), _) => PolicyOutcome::Applied,
            (None, Some(_)) => PolicyOutcome::Incomplete,
            (None, None) => PolicyOutcome::Unchanged,
        };

        Ok((outcome, matcher_changed))
    }

    fn validate_repository_scope(
        &self,
        id: Sha256Digest,
        raw_scope: &str,
    ) -> Result<String, PolicyError> {
        let normalized = normalize_policy_scope(raw_scope).inspect_err(|error| {
            debug!(%id, %error, "invalid repository scope in ImagePolicy");
        })?;

        let expected = Sha256Digest::hash(raw_scope.as_bytes());
        if expected != id {
            debug!(%expected, actual = %id, "registry_id does not match sha256 of repository scope");
            return Err(PolicyError::RegistryIdMismatch {
                expected,
                actual: id,
            });
        }

        if self.map.iter().any(|(&other_id, entry)| {
            other_id != id && entry.repository.as_deref() == Some(&normalized)
        }) {
            return Err(PolicyError::DuplicateRepository(normalized));
        }

        Ok(normalized)
    }

    fn build_matcher(&self, keys: &PublicKeyTable) -> Result<PolicyMatcher, PolicyError> {
        PolicyMatcher::build(self.map.values().filter_map(|p| p.enforced_rule(keys)))
    }

    fn status(&self, id: &Sha256Digest, keys: &PublicKeyTable) -> Option<ImagePolicyStatus> {
        self.map.get(id).map(|entry| entry.status(keys))
    }

    fn statuses<'a>(
        &'a self,
        keys: &'a PublicKeyTable,
    ) -> impl Iterator<Item = (Sha256Digest, ImagePolicyStatus)> + 'a {
        self.map
            .iter()
            .map(move |(&id, entry)| (id, entry.status(keys)))
    }

    fn referenced_key_for(&self, id: &Sha256Digest) -> Option<Sha256Digest> {
        self.map.get(id).and_then(TempPolicy::referenced_key)
    }

    fn is_key_referenced(&self, key_id: &Sha256Digest) -> bool {
        self.map
            .values()
            .any(|entry| entry.referenced_key().as_ref() == Some(key_id))
    }

    fn referenced_keys(&self) -> impl Iterator<Item = Sha256Digest> + '_ {
        self.map.values().filter_map(TempPolicy::referenced_key)
    }

    fn policies_referencing_key<'a>(
        &'a self,
        key_id: &'a Sha256Digest,
    ) -> impl Iterator<Item = (Sha256Digest, &'a TempPolicy)> + 'a {
        self.map.iter().filter_map(move |(&reg_id, entry)| {
            (entry.ty == Some(PolicyRequirement::SignedBy) && entry.key_id.as_ref() == Some(key_id))
                .then_some((reg_id, entry))
        })
    }
}

#[cfg(test)]
mod tests {
    use astarte_device_sdk::astarte_interfaces::schema::Ownership;
    use astarte_device_sdk::pairing::api::PairingApi;
    use astarte_device_sdk::store::{SqliteStore, StoredProp};
    use astarte_device_sdk::transport::mqtt::Mqtt;
    use astarte_device_sdk::{AstarteData, FromEvent};
    use astarte_device_sdk_mock::MockDeviceClient;
    use astarte_device_sdk_mock::mockall::Sequence;
    use mockall::predicate;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use crate::Docker;
    use crate::events::image::ImageEventStatus;
    use crate::events::image::tests::expect_image_event;
    use crate::events::image_policy::tests::expect_image_policy_event;
    use crate::properties::image::tests::{
        expect_available_image_send, expect_status_send, expect_verified_send,
    };
    use crate::properties::image::{AvailableImage, AvailableImageStatus};
    use crate::properties::image_policy::tests::{
        expect_available_image_policy_fetch, expect_available_image_policy_send,
        expect_available_image_policy_unset, stored_available_image_policy_prop,
    };
    use crate::requests::ContainerRequest;
    use crate::requests::image::tests::{create_image_req, create_image_request_event};
    use crate::requests::image_policy::tests::{
        expect_stored_image_policies, image_policy_event, registry_id_for,
    };
    use crate::requests::public_key::tests::public_key_event;
    use crate::resource::image::ImageResource;
    use crate::resource::{Create, ResourceError};
    use crate::service::Service;
    use crate::service::events::{ContainerEvent, ServiceHandle};
    use crate::service::sigstore::tests::generate_ca_and_leaf_cert;
    use crate::service::tests::{
        expect_fetch_image, expect_image, mock_service, mock_service_with_policies,
    };

    use super::*;

    fn repository_event(id: Sha256Digest, repo: Option<&str>) -> ImagePolicy {
        ImagePolicy::from_event(image_policy_event(
            &format!("/policy/{id}/repository"),
            repo,
        ))
        .unwrap()
    }

    fn type_event(id: Sha256Digest, ty: Option<&str>) -> ImagePolicy {
        ImagePolicy::from_event(image_policy_event(&format!("/policy/{id}/type"), ty)).unwrap()
    }

    fn key_id_event(id: Sha256Digest, key_id: Option<&str>) -> ImagePolicy {
        ImagePolicy::from_event(image_policy_event(&format!("/policy/{id}/keyId"), key_id)).unwrap()
    }

    fn expect_fetch_cached_image(
        id: Uuid,
        inspect_target: &str,
        inspect: bollard::models::ImageInspect,
        verified: bool,
        seq: &mut Sequence,
        device: &mut MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        client: &mut Docker,
    ) {
        client
            .expect_inspect_image()
            .once()
            .in_sequence(seq)
            .with(
                predicate::eq(inspect_target.to_string()),
                predicate::always(),
            )
            .returning({
                let inspect = inspect.clone();
                move |_, _| Ok(inspect.clone())
            });

        expect_available_image_send(
            device,
            seq,
            AvailableImage::with_inspect(&id, inspect, verified),
            AvailableImageStatus::Pulled,
        );
    }

    fn expect_image_pull_rejected(
        id: Uuid,
        reference: &str,
        seq: &mut Sequence,
        device: &mut MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        client: &mut Docker,
    ) {
        expect_fetch_image(id, reference, seq, device, client);
        client.expect_create_image().never();
        expect_image_event(device, seq, &id, ImageEventStatus::Error);
    }

    fn expect_policy_created(
        device: &mut MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        seq: &mut Sequence,
        id: &Sha256Digest,
    ) {
        expect_available_image_policy_send(device, seq, id, ImagePolicyStatus::Present);
        expect_image_policy_event(device, seq, id, ImagePolicyEventStatus::Created);
    }

    fn expect_policy_error(
        device: &mut MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        seq: &mut Sequence,
        id: &Sha256Digest,
    ) {
        expect_available_image_policy_send(device, seq, id, ImagePolicyStatus::Error);
        expect_image_policy_event(device, seq, id, ImagePolicyEventStatus::Error);
    }

    fn expect_policy_removed(
        device: &mut MockDeviceClient<Mqtt<SqliteStore, PairingApi>>,
        seq: &mut Sequence,
        id: &Sha256Digest,
    ) {
        expect_available_image_policy_unset(device, seq, id);
        expect_image_policy_event(device, seq, id, ImagePolicyEventStatus::Removed);
    }

    async fn send_policy_event(
        handle: &mut ServiceHandle<MockDeviceClient<Mqtt<SqliteStore, PairingApi>>>,
        service: &mut Service<MockDeviceClient<Mqtt<SqliteStore, PairingApi>>>,
        events: &mut mpsc::Receiver<ContainerEvent>,
        registry_id: &Sha256Digest,
        field: &str,
        value: Option<&str>,
    ) {
        let req = ContainerRequest::from_event(image_policy_event(
            &format!("/policy/{registry_id}/{field}"),
            value,
        ))
        .unwrap();
        handle
            .on_event(&CancellationToken::new(), req)
            .await
            .unwrap();
        service.on_event(events.recv().await.unwrap()).await;
    }

    #[test]
    fn should_fallback_to_default_policy() {
        let allow_service = ImagePolicyService::default();
        assert_eq!(
            allow_service.policy_for("postgres:15"),
            ContainerPolicy::InsecureAcceptAnything
        );
        assert!(allow_service.is_allowed("postgres:15"));

        let reject_service = ImagePolicyService::new(ContainerPolicy::Reject);
        assert_eq!(
            reject_service.policy_for("postgres:15"),
            ContainerPolicy::Reject
        );
        assert!(!reject_service.is_allowed("postgres:15"));
    }

    #[test]
    fn should_validate_registry_id_hash_against_raw_scope() {
        let mut service = ImagePolicyService::default();
        let wrong_id = Sha256Digest::hash(b"other.io/scope");
        let expected_id = Sha256Digest::hash(b"quay.io/my-org/");

        let err = service
            .apply_event(repository_event(wrong_id, Some("quay.io/my-org/")))
            .unwrap_err();
        assert!(matches!(
            err,
            PolicyError::RegistryIdMismatch { expected, actual }
                if expected == expected_id && actual == wrong_id
        ));

        let (outcome, _) = service
            .apply_event(repository_event(expected_id, Some("quay.io/my-org/")))
            .unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert_eq!(
            service.status(&expected_id),
            Some(ImagePolicyStatus::Missing)
        );
    }

    #[test]
    fn should_match_longest_segment_boundary_prefix() {
        let mut service = ImagePolicyService::new(ContainerPolicy::InsecureAcceptAnything);

        let quay_root = Sha256Digest::hash(b"quay.io");
        service
            .apply_event(repository_event(quay_root, Some("quay.io")))
            .unwrap();
        service
            .apply_event(type_event(quay_root, Some("Reject")))
            .unwrap();

        assert!(!service.is_allowed("quay.io/other-org/app:1.0"));
        assert!(service.is_allowed("quay.io.evil.com/app:1.0"));

        let my_org = Sha256Digest::hash(b"quay.io/my-org");
        service
            .apply_event(repository_event(my_org, Some("quay.io/my-org")))
            .unwrap();
        service
            .apply_event(type_event(my_org, Some("Reject")))
            .unwrap();

        assert!(!service.is_allowed("quay.io/my-org/service:v2"));
        assert!(!service.is_allowed("quay.io/my-org-extra/service:v2"));

        service.apply_event(type_event(quay_root, None)).unwrap();
        service
            .apply_event(repository_event(quay_root, None))
            .unwrap();

        assert!(!service.is_allowed("quay.io/my-org/service:v2"));
        assert!(service.is_allowed("quay.io/my-org-extra/service:v2"));
    }

    #[test]
    fn should_enforce_fail_closed_for_incomplete_signed_by_rule() {
        let (ca_pem, leaf_cert_pem, _, _) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let mut service = ImagePolicyService::with_truststore(
            ContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
        );
        let id = Sha256Digest::hash(b"quay.io/my-org");
        let key_id = Sha256Digest::hash(&leaf_cert_pem);

        // 1. Only repository set -> Missing, no matcher rule yet
        let (outcome, snap) = service
            .apply_event(repository_event(id, Some("quay.io/my-org")))
            .unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert!(snap.is_none());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Missing));
        assert!(service.is_allowed("quay.io/my-org/app:1.0"));

        // 2. type = SignedBy (no keyId yet) -> status stays Missing, but matcher fails closed!
        let (outcome, snap) = service
            .apply_event(type_event(id, Some("SignedBy")))
            .unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert!(snap.is_some());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Missing));
        assert_eq!(
            service.effective_policy_for("quay.io/my-org/app:1.0"),
            EffectivePolicy::MissingSigningKey
        );
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::Reject
        );

        // 3. keyId set while key is not in PublicKeyTable -> still Missing & fail-closed
        let key_id_str = key_id.to_string();
        let (outcome, snap) = service
            .apply_event(key_id_event(id, Some(&key_id_str)))
            .unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert!(snap.is_none());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Missing));
        assert_eq!(
            service.effective_policy_for("quay.io/my-org/app:1.0"),
            EffectivePolicy::MissingSigningKey
        );

        // 4. Add valid certificate to PublicKeyTable and re-build -> status Present & SignedBy(key_id)
        service
            .keys
            .apply_event(
                PublicKey {
                    key_id,
                    data: Some(leaf_cert_pem),
                },
                service.truststore.as_ref(),
            )
            .unwrap();
        service.matcher = service.table.build_matcher(&service.keys).unwrap();
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Present));
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::SignedBy(key_id)
        );
    }

    #[test]
    fn should_assemble_incremental_events_and_handle_unsets() {
        let mut service = ImagePolicyService::new(ContainerPolicy::InsecureAcceptAnything);
        let id = Sha256Digest::hash(b"docker.io");

        let (outcome, snap) = service.apply_event(type_event(id, Some("Reject"))).unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert!(snap.is_none());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Missing));
        assert!(service.is_allowed("postgres:15"));

        let (outcome, snap) = service
            .apply_event(repository_event(id, Some("docker.io")))
            .unwrap();
        assert_eq!(outcome, PolicyOutcome::Applied);
        assert!(snap.is_some());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Present));
        assert!(!service.is_allowed("postgres:15"));

        let (outcome, snap) = service.apply_event(type_event(id, Some("Reject"))).unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert!(snap.is_none());

        let err = service
            .apply_event(type_event(id, Some("NotARealType")))
            .unwrap_err();
        assert!(matches!(err, PolicyError::InvalidPolicyType(_)));
        assert!(!service.is_allowed("postgres:15"));

        let err = service
            .apply_event(key_id_event(id, Some("not-a-sha256")))
            .unwrap_err();
        assert!(matches!(err, PolicyError::InvalidKeyId(_)));
        assert!(!service.is_allowed("postgres:15"));

        let (outcome, snap) = service.apply_event(type_event(id, None)).unwrap();
        assert_eq!(outcome, PolicyOutcome::Incomplete);
        assert!(snap.is_some());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Missing));
        assert!(service.is_allowed("postgres:15"));

        let (outcome, snap) = service.apply_event(repository_event(id, None)).unwrap();
        assert_eq!(outcome, PolicyOutcome::Unset);
        assert!(snap.is_none());
        assert_eq!(service.status(&id), None);
    }

    #[test]
    fn should_reject_duplicate_normalized_repository_scopes() {
        let mut service = ImagePolicyService::default();

        let docker_id = Sha256Digest::hash(b"docker.io");
        let docker_slash_id = Sha256Digest::hash(b"docker.io/");

        service
            .apply_event(repository_event(docker_id, Some("docker.io")))
            .unwrap();

        let err = service
            .apply_event(repository_event(docker_slash_id, Some("docker.io/")))
            .unwrap_err();
        assert!(matches!(err, PolicyError::DuplicateRepository(s) if s == "docker.io"));

        let legacy_docker_id = Sha256Digest::hash(b"index.docker.io");
        let err = service
            .apply_event(repository_event(legacy_docker_id, Some("index.docker.io")))
            .unwrap_err();
        assert!(matches!(err, PolicyError::DuplicateRepository(s) if s == "docker.io"));
    }

    #[tokio::test]
    async fn should_keep_error_status_on_partial_invalid_rule_and_missing_key_during_sync() {
        let mut service = ImagePolicyService::new(ContainerPolicy::InsecureAcceptAnything);
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let bad_scope = "quay.io/my-org/app:latest";
        let bad_id = Sha256Digest::hash(bad_scope.as_bytes());
        let signed_scope = "quay.io/signed-org";
        let signed_id = Sha256Digest::hash(signed_scope.as_bytes());
        let missing_key_id = Sha256Digest::hash(b"missing-public-key");
        let stale_policy_id = Sha256Digest::hash(b"gcr.io/old-project");
        let stale_key_id = Sha256Digest::hash(b"old-public-key");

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
            .returning(move |_| {
                Ok(vec![StoredProp {
                    interface: "io.edgehog.devicemanager.apps.AvailablePublicKeys".to_string(),
                    path: format!("/{stale_key_id}/status"),
                    value: AstarteData::String("Present".to_string()),
                    interface_major: 0,
                    ownership: Ownership::Device,
                }])
            });

        let missing_key_id_str = missing_key_id.to_string();
        expect_stored_image_policies(
            &mut device,
            &mut seq,
            &[
                (bad_id, "repository", bad_scope),
                (bad_id, "type", "Reject"),
                (signed_id, "repository", signed_scope),
                (signed_id, "type", "SignedBy"),
                (signed_id, "keyId", &missing_key_id_str),
            ],
        );

        expect_available_image_policy_fetch(
            &mut device,
            &mut seq,
            vec![stored_available_image_policy_prop(
                stale_policy_id,
                ImagePolicyStatus::Present,
            )],
        );

        // Stale public key must be unset
        device
            .expect_unset_property()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailablePublicKeys"),
                predicate::eq(format!("/{stale_key_id}/status")),
            )
            .returning(|_, _| Ok(()));

        // Referenced missing key must be published as Missing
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

        // Stale policy must be unset
        expect_available_image_policy_unset(&mut device, &mut seq, &stale_policy_id);

        // SignedBy rule with missing key reports Missing on AvailableImagePolicies
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &signed_id,
            ImagePolicyStatus::Missing,
        );

        // Invalid rule reports Error once for bad_id
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &bad_id,
            ImagePolicyStatus::Error,
        );

        let applied = service.sync_policies_and_keys(&mut device).await.unwrap();
        // Fail-closed SignedBy rule built the matcher
        assert!(applied);
        assert_eq!(
            service.policy_for("quay.io/signed-org/app:1.0"),
            ContainerPolicy::Reject
        );
    }

    #[tokio::test]
    async fn should_publish_missing_available_public_key_and_cross_trigger_on_key_arrival_and_unset()
     {
        let (ca_pem, pub_pem, _, _) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let mut service = ImagePolicyService::with_truststore(
            ContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
        );
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let scope = "quay.io/my-org";
        let reg_id = Sha256Digest::hash(scope.as_bytes());
        let key_id = Sha256Digest::hash(&pub_pem);

        // 1. Set repository -> AvailableImagePolicies = Missing
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );

        // 2. Set type = SignedBy -> AvailableImagePolicies = Missing
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );

        // 3. Set keyId = key_id (does not exist yet) -> AvailablePublicKeys = Missing, then AvailableImagePolicies = Missing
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
            ImagePolicyStatus::Missing,
        );

        // 4. PublicKey arrives -> AvailablePublicKeys = Present, PublicKeyEvent = Created,
        //    AND cross-triggers AvailableImagePolicies = Present + ImagePolicyEvent = Created!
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

        // 5. PublicKey is unset while policy STILL references it -> AvailablePublicKeys = Missing,
        //    PublicKeyEvent = Removed, AND AvailableImagePolicies transitions back to Missing!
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

        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );

        // 6. Unset keyId on the policy -> no policy references key_id anymore -> AvailablePublicKeys is unset!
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
                .is_some()
        );
        service
            .handle_image_policy(&mut device, key_id_event(reg_id, Some(&key_id.to_string())))
            .await;

        // Arrival of PublicKey transitions rule to SignedBy(key_id)
        let snap = service
            .handle_public_key(
                &mut device,
                PublicKey::from_event(public_key_event(
                    &format!("/image/signing/{key_id}"),
                    Some(pub_pem),
                ))
                .unwrap(),
            )
            .await;
        assert!(snap.is_some());
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::SignedBy(key_id)
        );

        // Unsetting PublicKey reverts rule to fail-closed Reject
        let snap = service
            .handle_public_key(
                &mut device,
                PublicKey::from_event(public_key_event(&format!("/image/signing/{key_id}"), None))
                    .unwrap(),
            )
            .await;
        assert!(snap.is_some());
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::Reject
        );

        // Unsetting keyId unsets AvailablePublicKeys
        service
            .handle_image_policy(&mut device, key_id_event(reg_id, None))
            .await;
    }

    #[tokio::test]
    async fn should_reject_image_pull_when_dynamic_policy_rejects() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        expect_image(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );

        // Send dynamic ImagePolicy pieces for `docker.io` -> `Reject`
        let registry_id = registry_id_for("docker.io");

        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &registry_id,
            ImagePolicyStatus::Missing,
        );
        expect_policy_created(&mut device, &mut seq, &registry_id);

        // ImageResource::up inspects the image again, sees 404, sets /pulled = false,
        // and then rejects the pull before create_image is ever called.
        expect_image_pull_rejected(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        // Publish image request
        let req = ContainerRequest::from_event(create_image_request_event(&image)).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        service.on_event(events.recv().await.unwrap()).await;

        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "repository",
            Some("docker.io"),
        )
        .await;
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "type",
            Some("Reject"),
        )
        .await;

        // Attempting to pull the missing image must fail with ResourceError::ImageRejected
        let res = ImageResource::up(service.context(image.id.0)).await;
        assert!(matches!(res, Err(ResourceError::ImageRejected { .. })));
    }

    #[tokio::test]
    async fn should_reject_image_pull_when_default_policy_is_reject() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let image = create_image_req(deployment_id);

        let policies = ImagePolicyService::new(ContainerPolicy::Reject);

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        expect_image(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );
        expect_image_pull_rejected(
            image.id.0,
            &image.reference,
            &mut seq,
            &mut device,
            &mut client,
        );

        let (mut service, mut handle, mut events) =
            mock_service_with_policies(&tempdir, client, device, policies).await;

        let req = ContainerRequest::from_event(create_image_request_event(&image)).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        service.on_event(events.recv().await.unwrap()).await;

        let res = ImageResource::up(service.context(image.id.0)).await;
        assert!(matches!(res, Err(ResourceError::ImageRejected { .. })));
    }

    #[tokio::test]
    async fn should_not_reject_cached_image_when_policy_is_reject_and_mark_unverified() {
        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();

        let deployment_id = Uuid::new_v4();
        let mut image = create_image_req(deployment_id);
        image.pull_policy = Some("IfNotPresent".to_string());

        let policies = ImagePolicyService::new(ContainerPolicy::Reject);

        let mut client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        // During ImageResource::publish -> sets pulled=false and status=Received, then fetch finds
        // cached image, sets pulled=true, status=Pulled, imageId, and verified=false.
        expect_status_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&Uuid::from(image.id)),
            AvailableImageStatus::Received,
        );

        let cached_inspect = bollard::models::ImageInspect {
            id: Some("sha256:cached-local-id".to_string()),
            ..Default::default()
        };

        expect_fetch_cached_image(
            image.id.0,
            &image.reference,
            cached_inspect.clone(),
            false,
            &mut seq,
            &mut device,
            &mut client,
        );

        // During ImageResource::up -> fetch sees cached image (`State::Existing`),
        // sets pulled=true, status=Pulled, imageId, and verified=false, and does NOT call
        // create_image or fail.
        expect_fetch_cached_image(
            image.id.0,
            "sha256:cached-local-id",
            cached_inspect,
            false,
            &mut seq,
            &mut device,
            &mut client,
        );

        client.expect_create_image().never();

        let (mut service, mut handle, mut events) =
            mock_service_with_policies(&tempdir, client, device, policies).await;

        let req = ContainerRequest::from_event(create_image_request_event(&image)).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        service.on_event(events.recv().await.unwrap()).await;

        ImageResource::up(service.context(image.id.0))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn should_load_stored_image_policies_on_initialize() {
        let tempdir = TempDir::new().unwrap();

        let registry_id = registry_id_for("docker.io");

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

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

        expect_stored_image_policies(
            &mut device,
            &mut seq,
            &[
                (registry_id, "repository", "docker.io"),
                (registry_id, "type", "Reject"),
            ],
        );
        expect_available_image_policy_fetch(&mut device, &mut seq, Vec::new());
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &registry_id,
            ImagePolicyStatus::Present,
        );

        let (mut service, _handle, _events) = mock_service(&tempdir, client, device).await;

        assert!(service.policies.is_allowed("postgres:15"));

        service.initialize().await.unwrap();

        assert!(!service.policies.is_allowed("postgres:15"));
    }

    #[tokio::test]
    async fn should_report_image_policy_status_and_events() {
        let tempdir = TempDir::new().unwrap();

        let registry_id = registry_id_for("docker.io");

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        // 1. Incomplete rule -> Missing status, no event
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &registry_id,
            ImagePolicyStatus::Missing,
        );
        // 2. Complete rule -> Present status and Created event
        expect_policy_created(&mut device, &mut seq, &registry_id);
        // 3. SignedBy without keyId -> rule becomes incomplete (Missing), while still failing closed
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &registry_id,
            ImagePolicyStatus::Missing,
        );
        // 4. Invalid scope -> Error status and Error event
        expect_policy_error(&mut device, &mut seq, &registry_id);
        // 5. Unset repository -> incomplete again -> Missing status
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &registry_id,
            ImagePolicyStatus::Missing,
        );
        // 6. Unset all fields -> status property is unset and Removed event is sent
        expect_policy_removed(&mut device, &mut seq, &registry_id);

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        // 1. Incomplete rule
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "repository",
            Some("docker.io"),
        )
        .await;

        // 2. Complete rule
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "type",
            Some("Reject"),
        )
        .await;

        // 3. SignedBy -> rejected with Error, Reject stays active
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "type",
            Some("SignedBy"),
        )
        .await;
        assert!(!service.policies.is_allowed("postgres:15"));

        // 4. Invalid scope
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "repository",
            Some("   /"),
        )
        .await;

        // 5 & 6. Unset all the fields
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "repository",
            None,
        )
        .await;
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "type",
            None,
        )
        .await;
    }

    #[tokio::test]
    async fn should_reevaluate_pulled_images_on_policy_change() {
        use crate::requests::{ReqUuid, image::CreateImage};
        use edgehog_store::models::containers::image::ImageStatus;

        let tempdir = TempDir::new().unwrap();
        let registry_id = registry_id_for("docker.io");
        let deployment_id = Uuid::new_v4();

        let postgres_id = Uuid::new_v4();
        let quay_id = Uuid::new_v4();
        let nginx_id = Uuid::new_v4();

        let client = Docker::connect().await.unwrap();
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        // 1. Incomplete rule -> Missing status, no image re-evaluation
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &registry_id,
            ImagePolicyStatus::Missing,
        );

        // 2. Complete Reject rule for docker.io -> Present status, Created event,
        //    and only the pulled postgres:15 image gets verified = false
        expect_policy_created(&mut device, &mut seq, &registry_id);
        expect_verified_send(&mut device, &mut seq, &postgres_id, false);

        // 3. Unset /type -> Missing status, and postgres:15 flips back to verified = true
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &registry_id,
            ImagePolicyStatus::Missing,
        );
        expect_verified_send(&mut device, &mut seq, &postgres_id, true);

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        // Seed StateStore:
        // - postgres:15 (Pulled, non-canonical docker.io reference)
        service
            .store
            .create_image(CreateImage {
                id: ReqUuid(postgres_id),
                deployment_id: ReqUuid(deployment_id),
                reference: "postgres:15".to_string(),
                registry_auth: None,
                pull_policy: None,
            })
            .await
            .unwrap();
        service
            .store
            .update_image_status(postgres_id, ImageStatus::Pulled)
            .await
            .unwrap();

        // - quay.io/my-org/app:1.0 (Pulled, unaffected registry)
        service
            .store
            .create_image(CreateImage {
                id: ReqUuid(quay_id),
                deployment_id: ReqUuid(deployment_id),
                reference: "quay.io/my-org/app:1.0".to_string(),
                registry_auth: None,
                pull_policy: None,
            })
            .await
            .unwrap();
        service
            .store
            .update_image_status(quay_id, ImageStatus::Pulled)
            .await
            .unwrap();

        // - nginx:latest (Published only, not pulled)
        service
            .store
            .create_image(CreateImage {
                id: ReqUuid(nginx_id),
                deployment_id: ReqUuid(deployment_id),
                reference: "nginx:latest".to_string(),
                registry_auth: None,
                pull_policy: None,
            })
            .await
            .unwrap();
        service
            .store
            .update_image_status(nginx_id, ImageStatus::Published)
            .await
            .unwrap();

        // 1. Set repository scope
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "repository",
            Some("docker.io"),
        )
        .await;

        // 2. Set type = Reject
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "type",
            Some("Reject"),
        )
        .await;

        // 3. Unset type
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "type",
            None,
        )
        .await;
    }

    #[tokio::test]
    async fn should_report_public_key_status_and_events() {
        let tempdir = TempDir::new().unwrap();

        let (ca_pem, raw_key, _, _) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let policies = ImagePolicyService::with_truststore(
            ContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
        );
        let key_id = crate::requests::public_key::tests::key_id_for(&raw_key);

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
            Some(raw_key),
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
    async fn should_pull_signed_image_pinned_by_digest_and_reject_unsigned_image() {
        use crate::requests::{ReqUuid, image::CreateImage};
        use crate::service::sigstore::tests::{MockCosignProvider, make_layer_signed_by_pem_key};
        use bollard::models::ImageInspect;
        use futures::{StreamExt, stream};

        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();
        let deployment_id = Uuid::new_v4();

        let signed_ref = "quay.io/my-org/signed-app:1.0";
        let unsigned_ref = "quay.io/my-org/unsigned-app:1.0";
        let verified_digest =
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let unsigned_digest =
            "sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

        let (ca_pem, pub_pem, _, leaf_key_pem) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let signed_layer = make_layer_signed_by_pem_key(&leaf_key_pem, signed_ref, verified_digest);
        let key_id = crate::requests::public_key::tests::key_id_for(&pub_pem);
        let reg_id = registry_id_for("quay.io/my-org");

        let cosign_provider = MockCosignProvider::default();
        cosign_provider.insert(signed_ref, verified_digest, vec![signed_layer]);
        cosign_provider.insert(unsigned_ref, unsigned_digest, Vec::new());

        let policies = ImagePolicyService::with_cosign_provider(
            ContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
            cosign_provider,
        );

        let signed_img_req = CreateImage {
            id: ReqUuid(Uuid::new_v4()),
            deployment_id: ReqUuid(deployment_id),
            reference: signed_ref.to_string(),
            registry_auth: None,
            pull_policy: Some("IfNotPresent".to_string()),
        };
        let unsigned_img_req = CreateImage {
            id: ReqUuid(Uuid::new_v4()),
            deployment_id: ReqUuid(deployment_id),
            reference: unsigned_ref.to_string(),
            registry_auth: None,
            pull_policy: Some("IfNotPresent".to_string()),
        };

        let pulled_inspect = ImageInspect {
            id: Some("sha256:local-image-id".to_string()),
            repo_tags: Some(vec![signed_ref.to_string()]),
            repo_digests: Some(vec![format!("quay.io/my-org/signed-app@{verified_digest}")]),
            size: Some(42),
            ..Default::default()
        };

        let mut client = crate::mock::MockDocker::new();
        let mut docker_seq = Sequence::new();

        // 1. Publish signed_img_req -> inspect returns 404 (Missing)
        client
            .expect_inspect_image()
            .once()
            .in_sequence(&mut docker_seq)
            .with(predicate::eq(signed_ref.to_string()), predicate::always())
            .returning(|_, _| Err(crate::tests::not_found_response()));

        // 2. ImageResource::up(signed_img_req):
        //    - fetch -> inspect 404
        //    - create -> pull_pinned pulls quay.io/my-org/signed-app@<verified_digest>,
        //      tags quay.io/my-org/signed-app:1.0, and inspects!
        client
            .expect_inspect_image()
            .once()
            .in_sequence(&mut docker_seq)
            .with(predicate::eq(signed_ref.to_string()), predicate::always())
            .returning(|_, _| Err(crate::tests::not_found_response()));

        let expected_pinned = format!("quay.io/my-org/signed-app@{verified_digest}");
        client
            .expect_create_image()
            .once()
            .in_sequence(&mut docker_seq)
            .withf(move |opts, _, _| {
                opts.as_ref().and_then(|o| o.from_image.as_deref())
                    == Some(expected_pinned.as_str())
            })
            .returning(|_, _, _| stream::empty().boxed());

        let expected_pinned_for_tag = format!("quay.io/my-org/signed-app@{verified_digest}");
        client
            .expect_tag_image()
            .once()
            .in_sequence(&mut docker_seq)
            .withf(move |img, opts| {
                img == expected_pinned_for_tag
                    && opts.as_ref().and_then(|o| o.repo.as_deref())
                        == Some("quay.io/my-org/signed-app")
                    && opts.as_ref().and_then(|o| o.tag.as_deref()) == Some("1.0")
            })
            .returning(|_, _| Ok(()));

        client
            .expect_inspect_image()
            .once()
            .in_sequence(&mut docker_seq)
            .with(predicate::eq(signed_ref.to_string()), predicate::always())
            .returning({
                let pulled_inspect = pulled_inspect.clone();
                move |_, _| Ok(pulled_inspect.clone())
            });

        // 3. Publish unsigned_img_req -> inspect 404; up(unsigned_img_req) -> inspect 404,
        //    then signature verification fails BEFORE create_image is ever called!
        client
            .expect_inspect_image()
            .times(2)
            .in_sequence(&mut docker_seq)
            .with(predicate::eq(unsigned_ref.to_string()), predicate::always())
            .returning(|_, _| Err(crate::tests::not_found_response()));

        let client = Docker::from(client);
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        // Configure PublicKey + SignedBy policy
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
            .returning(|_, _, _, _| Ok(()));

        device
            .expect_set_property()
            .times(2)
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.AvailableImagePolicies"),
                predicate::eq(format!("/{reg_id}/status")),
                predicate::eq(AstarteData::from("Missing")),
            )
            .returning(|_, _, _| Ok(()));

        expect_policy_created(&mut device, &mut seq, &reg_id);

        // Signed image publish + pull
        expect_status_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&signed_img_req.id.0),
            AvailableImageStatus::Received,
        );
        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&signed_img_req.id.0),
            AvailableImageStatus::Missing,
        );
        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&signed_img_req.id.0),
            AvailableImageStatus::Missing,
        );
        expect_status_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&signed_img_req.id.0),
            AvailableImageStatus::Pulling,
        );
        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::with_inspect(&signed_img_req.id.0, pulled_inspect, true),
            AvailableImageStatus::Pulled,
        );

        // Unsigned image publish + rejected pull (ImageEvent Error)
        expect_status_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&unsigned_img_req.id.0),
            AvailableImageStatus::Received,
        );
        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&unsigned_img_req.id.0),
            AvailableImageStatus::Missing,
        );
        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&unsigned_img_req.id.0),
            AvailableImageStatus::Missing,
        );
        expect_image_event(
            &mut device,
            &mut seq,
            &unsigned_img_req.id.0,
            ImageEventStatus::Error,
        );

        let (mut service, mut handle, mut events) =
            mock_service_with_policies(&tempdir, client, device, policies).await;

        // Send PublicKey + ImagePolicy(SignedBy)
        for dev_event in [
            public_key_event(&format!("/image/signing/{key_id}"), Some(pub_pem)),
            image_policy_event(
                &format!("/policy/{reg_id}/repository"),
                Some("quay.io/my-org"),
            ),
            image_policy_event(
                &format!("/policy/{reg_id}/keyId"),
                Some(&key_id.to_string()),
            ),
            image_policy_event(&format!("/policy/{reg_id}/type"), Some("SignedBy")),
        ] {
            let req = ContainerRequest::from_event(dev_event).unwrap();
            handle.on_event(&cancel, req).await.unwrap();
            service.on_event(events.recv().await.unwrap()).await;
        }

        // Pull signed image -> succeeds!
        let req =
            ContainerRequest::from_event(create_image_request_event(&signed_img_req)).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        service.on_event(events.recv().await.unwrap()).await;

        ImageResource::up(service.context(signed_img_req.id.0))
            .await
            .unwrap();

        // Pull unsigned image -> fails with SignatureVerificationFailed!
        let req =
            ContainerRequest::from_event(create_image_request_event(&unsigned_img_req)).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        service.on_event(events.recv().await.unwrap()).await;

        let err = ImageResource::up(service.context(unsigned_img_req.id.0))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ResourceError::SignatureVerificationFailed { .. }
        ));
    }

    #[tokio::test]
    async fn should_reevaluate_pulled_images_and_cache_signed_by_outcomes() {
        use crate::requests::{ReqUuid, image::CreateImage};
        use crate::service::sigstore::tests::{MockCosignProvider, make_layer_signed_by_pem_key};
        use bollard::models::ImageInspect;
        use edgehog_store::models::containers::image::ImageStatus;

        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();
        let deployment_id = Uuid::new_v4();
        let image_id = Uuid::new_v4();

        let img_ref = "quay.io/my-org/app:1.0";
        let manifest_digest =
            "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

        let (ca_pem, pub_pem, _, leaf_key_pem) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let signed_layer = make_layer_signed_by_pem_key(&leaf_key_pem, img_ref, manifest_digest);
        let key_id = crate::requests::public_key::tests::key_id_for(&pub_pem);
        let reg_id = registry_id_for("quay.io/my-org");

        let cosign_provider = MockCosignProvider::default();
        cosign_provider.insert(img_ref, manifest_digest, vec![signed_layer]);

        let policies = ImagePolicyService::with_cosign_provider(
            ContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
            cosign_provider.clone(),
        );

        let inspect = ImageInspect {
            id: Some("sha256:cached-id".to_string()),
            repo_tags: Some(vec![img_ref.to_string()]),
            repo_digests: Some(vec![format!("quay.io/my-org/app@{manifest_digest}")]),
            size: Some(123),
            ..Default::default()
        };

        let mut client = crate::mock::MockDocker::new();
        // Inspected once on PublicKey arrival reevaluation, and once on subsequent fetch (hitting verification_cache!)
        client
            .expect_inspect_image()
            .times(2)
            .returning(move |_, _| Ok(inspect.clone()));

        let client = Docker::from(client);
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        // 1. repository -> AvailableImagePolicies = Missing
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );

        // 2. type = SignedBy (before key arrives) -> AvailableImagePolicies = Missing,
        //    AND fail-closed re-evaluation flips pulled image verified -> false!
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );
        expect_verified_send(&mut device, &mut seq, &image_id, false);

        // 3. keyId = key_id (key not present yet) -> AvailablePublicKeys = Missing, AvailableImagePolicies = Missing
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
            ImagePolicyStatus::Missing,
        );

        // 4. PublicKey arrives -> AvailablePublicKeys = Present, PublicKeyEvent = Created,
        //    AvailableImagePolicies = Present, ImagePolicyEvent = Created,
        //    AND pulled image verified flips -> true!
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
            .returning(|_, _, _, _| Ok(()));
        expect_policy_created(&mut device, &mut seq, &reg_id);
        expect_verified_send(&mut device, &mut seq, &image_id, true);

        // 5. Subsequent ImageResource::fetch uses cached verification without hitting MockCosignProvider again
        device
            .expect_set_property()
            .times(7)
            .in_sequence(&mut seq)
            .returning(|_, _, _| Ok(()));

        let (mut service, mut handle, mut events) =
            mock_service_with_policies(&tempdir, client, device, policies).await;

        service
            .store
            .create_image(CreateImage {
                id: ReqUuid(image_id),
                deployment_id: ReqUuid(deployment_id),
                reference: img_ref.to_string(),
                registry_auth: None,
                pull_policy: None,
            })
            .await
            .unwrap();
        service
            .store
            .update_image_status(image_id, ImageStatus::Pulled)
            .await
            .unwrap();

        for dev_event in [
            image_policy_event(
                &format!("/policy/{reg_id}/repository"),
                Some("quay.io/my-org"),
            ),
            image_policy_event(&format!("/policy/{reg_id}/type"), Some("SignedBy")),
            image_policy_event(
                &format!("/policy/{reg_id}/keyId"),
                Some(&key_id.to_string()),
            ),
            public_key_event(&format!("/image/signing/{key_id}"), Some(pub_pem)),
        ] {
            let req = ContainerRequest::from_event(dev_event).unwrap();
            handle.on_event(&cancel, req).await.unwrap();
            service.on_event(events.recv().await.unwrap()).await;
        }

        assert_eq!(cosign_provider.call_count(), 1);

        // Fetch again -> must use verification_cache without calling cosign_provider a second time
        let mut ctx = service.context(image_id);
        ImageResource::fetch(&mut ctx).await.unwrap();
        assert_eq!(cosign_provider.call_count(), 1);
    }
}
