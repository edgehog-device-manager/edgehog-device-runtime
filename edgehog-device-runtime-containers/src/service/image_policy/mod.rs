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
};

use aho_corasick::{
    AhoCorasick, Anchored, BuildError, Input, StartKind, automaton::OverlappingState,
};
use astarte_device_sdk::properties::PropAccess;
use bollard::models::ImageInspect;
use sigstore::registry::OciReference;
use tracing::{debug, error, instrument, warn};

pub use crate::util::{Sha256Digest, Sha256DigestError};
use crate::{
    docker::image::Image,
    events::{
        DatastreamEvent,
        image_policy::{ImagePolicyEvent, ImagePolicyEventStatus},
    },
    properties::{
        Client,
        image_policy::{AvailableImagePolicy, ImagePolicyStatus},
    },
    requests::image_policy::{ImagePolicy, ImagePolicyMapping, PolicyRequirement},
    service::{
        ServiceError,
        sigstore::{CosignVerifier, SignatureError, TrustStore},
    },
};

pub mod public_key;
mod reference;

pub use self::public_key::PublicKeyError;
use self::public_key::PublicKeyTable;
pub(crate) use self::public_key::PublicKeyUpdate;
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
    /// signing key `{0}` required by active policy is not available
    MissingSigningKey(Sha256Digest),
    /// image signature verification failed
    SignatureFailed(#[from] SignatureError),
}

/// Policy action applied to matching container image repositories.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ContainerPolicy {
    /// Accept and pull images without signature verification.
    #[default]
    InsecureAcceptAnything,
    /// Reject pulling images matching this scope.
    Reject,
    /// Require a valid signature matching the public key with this thumbprint.
    SignedBy(Sha256Digest),
}

impl ContainerPolicy {
    /// Returns `Some(bool)` when the `/verified` outcome is known statically without inspecting
    /// manifest signatures (`InsecureAcceptAnything -> true`, `Reject -> false`), or `None` for
    /// `SignedBy`.
    pub(crate) const fn static_verified(&self) -> Option<bool> {
        match self {
            Self::InsecureAcceptAnything => Some(true),
            Self::Reject => Some(false),
            Self::SignedBy(_) => None,
        }
    }

    /// Returns the signing key thumbprint when this policy is [`ContainerPolicy::SignedBy`].
    pub(crate) const fn signing_key(&self) -> Option<Sha256Digest> {
        match self {
            Self::SignedBy(key_id) => Some(*key_id),
            Self::InsecureAcceptAnything | Self::Reject => None,
        }
    }
}

/// Snapshot of the previous policy matcher returned when [`ImagePolicyService`] rebuilds the
/// active matcher, allowing callers to detect which pulled images changed governing policy.
#[derive(Debug)]
pub(crate) struct PolicySnapshot {
    default: DefaultContainerPolicy,
    matcher: PolicyMatcher,
}

impl PolicySnapshot {
    pub(crate) fn policy_for(&self, image_reference: &str) -> ContainerPolicy {
        let Some(canonical) = normalize_image_reference(image_reference) else {
            return ContainerPolicy::Reject;
        };

        self.matcher
            .match_canonical(&canonical)
            .unwrap_or_else(|| ContainerPolicy::from(self.default))
    }
}

/// Default fallback policy action applied when no repository-specific rule matches (`SignedBy` is
/// not supported as a default policy).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DefaultContainerPolicy {
    /// Accept and pull images without signature verification.
    #[default]
    InsecureAcceptAnything,
    /// Reject pulling images matching this scope.
    Reject,
}

impl From<DefaultContainerPolicy> for ContainerPolicy {
    fn from(value: DefaultContainerPolicy) -> Self {
        match value {
            DefaultContainerPolicy::InsecureAcceptAnything => Self::InsecureAcceptAnything,
            DefaultContainerPolicy::Reject => Self::Reject,
        }
    }
}

/// Manages dynamic container image pull policies, public keys, and signature verification.
#[derive(Debug, Default)]
pub struct ImagePolicyService {
    default: DefaultContainerPolicy,
    truststore: Option<TrustStore>,
    keys: PublicKeyTable,
    table: PolicyTable,
    matcher: PolicyMatcher,
    verifier: CosignVerifier,
}

impl ImagePolicyService {
    /// Creates a new [`ImagePolicyService`] with the given fallback `default` policy and no
    /// [`TrustStore`].
    #[must_use]
    pub fn new(default: DefaultContainerPolicy) -> Self {
        Self::with_truststore(default, None)
    }

    /// Creates a new [`ImagePolicyService`] with the given fallback `default` policy and optional
    /// X.509 certificate [`TrustStore`].
    #[must_use]
    pub fn with_truststore(
        default: DefaultContainerPolicy,
        truststore: Option<TrustStore>,
    ) -> Self {
        let (truststore, keys) = match truststore {
            Some(mut ts) => {
                let keys =
                    PublicKeyTable::from_initial_certificates(ts.take_initial_certificates());
                (Some(ts), keys)
            }
            None => (None, PublicKeyTable::default()),
        };

        Self {
            default,
            truststore,
            keys,
            table: PolicyTable::default(),
            matcher: PolicyMatcher::default(),
            verifier: CosignVerifier::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_cosign_provider(
        default: DefaultContainerPolicy,
        truststore: Option<TrustStore>,
        provider: crate::service::sigstore::tests::MockCosignProvider,
    ) -> Self {
        let (truststore, keys) = match truststore {
            Some(mut ts) => {
                let keys =
                    PublicKeyTable::from_initial_certificates(ts.take_initial_certificates());
                (Some(ts), keys)
            }
            None => (None, PublicKeyTable::default()),
        };

        Self {
            default,
            truststore,
            keys,
            table: PolicyTable::default(),
            matcher: PolicyMatcher::default(),
            verifier: CosignVerifier::with_mock_provider(provider),
        }
    }

    /// Loads stored `PublicKey` and `ImagePolicy` properties from Astarte and reconciles
    /// `AvailablePublicKeys` (including `Missing` status for referenced non-existent keys) and
    /// `AvailableImagePolicies`.
    #[instrument(skip_all)]
    pub(crate) async fn sync_policies_and_keys<D>(
        &mut self,
        device: &mut D,
    ) -> Result<(), ServiceError>
    where
        D: Client + PropAccess + Send + Sync + 'static,
    {
        let available_keys = self.sync_stored_public_keys(device).await?;

        let policy_events = ImagePolicy::fetch(device).await?;
        let mut available_policies = AvailableImagePolicy::fetch(device).await?;

        let mut rebuild = false;
        let mut error_ids = HashSet::new();

        for event in policy_events {
            let registry_id = event.registry_id;
            available_policies.remove(&registry_id);

            match self.table.apply_event(event) {
                Ok(outcome) => rebuild |= outcome.is_changed(),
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

        if rebuild {
            match self.table.build_matcher() {
                Ok(matcher) => {
                    self.matcher = matcher;
                }
                Err(error) => {
                    error!(
                        %error,
                        "couldn't rebuild the image policy matcher, keeping the stale one"
                    );
                }
            }
        }

        self.reconcile_available_public_keys(device, available_keys)
            .await;

        // Unset stale AvailableImagePolicies properties that are no longer active
        for policy_id in available_policies {
            if self.table.status(&policy_id).is_none() && !error_ids.contains(&policy_id) {
                AvailableImagePolicy::new(policy_id).unset(device).await;
            }
        }

        // Update status of AvailableImagePolicies
        for (id, status) in self.table.statuses() {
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

        Ok(())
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
        let prev_key = self.table.complete_signing_key(&registry_id);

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

        if let Some(prev) = &prev_snapshot {
            if let Some(new_key) = self.table.complete_signing_key(&registry_id)
                && !prev.matcher.is_key_referenced(&new_key)
            {
                self.referenced_key(&new_key, device).await;
            }

            if let Some(old_key) = prev_key
                && !self.matcher.is_key_referenced(&old_key)
            {
                self.not_referenced_key(&old_key, device).await;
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

    /// Applies a single [`ImagePolicy`] event and rebuilds the [`PolicyMatcher`] if any enforced
    /// rule changed, returning the [`PolicyOutcome`] and previous [`PolicySnapshot`] (when rebuilt).
    pub(crate) fn apply_event(
        &mut self,
        event: ImagePolicy,
    ) -> Result<(PolicyOutcome, Option<PolicySnapshot>), PolicyError> {
        let outcome = self.table.apply_event(event)?;

        if !outcome.is_changed() {
            return Ok((outcome, None));
        }

        let matcher = self.table.build_matcher().inspect_err(|error| {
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
        self.table.status(id)
    }

    /// Returns `Some(bool)` when the `/verified` outcome for `policy` is known without inspecting
    /// local image digests (`InsecureAcceptAnything -> true`, `Reject -> false`, or
    /// `SignedBy(key_id)` when `key_id` has no valid `Present` verifier -> `false`).
    pub(crate) fn known_verified(&self, policy: ContainerPolicy) -> Option<bool> {
        match policy {
            ContainerPolicy::InsecureAcceptAnything => Some(true),
            ContainerPolicy::Reject => Some(false),
            ContainerPolicy::SignedBy(key_id) => {
                self.keys.get_verifier(&key_id).is_none().then_some(false)
            }
        }
    }

    /// Resolves the [`ContainerPolicy`] for `image_reference`.
    pub(crate) fn policy_for(&self, image_reference: &str) -> ContainerPolicy {
        let Some(canonical) = normalize_image_reference(image_reference) else {
            debug!(
                image_reference,
                "invalid OCI image reference, rejecting by policy"
            );
            return ContainerPolicy::Reject;
        };
        let policy = self
            .matcher
            .match_canonical(&canonical)
            .unwrap_or_else(|| ContainerPolicy::from(self.default));

        debug!(
            image_reference,
            canonical_repository = %canonical,
            ?policy,
            "evaluated container image policy"
        );

        policy
    }

    /// Evaluates whether `image` may be pulled under the active policy, performing remote Sigstore
    /// verification before any layers are downloaded when governed by `SignedBy`.
    pub(crate) async fn evaluate_pull(
        &self,
        image: &Image,
    ) -> Result<PullDecision, PullPolicyError> {
        match self.policy_for(&image.reference) {
            ContainerPolicy::InsecureAcceptAnything => Ok(PullDecision::Allow),
            ContainerPolicy::Reject => Err(PullPolicyError::Rejected),
            ContainerPolicy::SignedBy(key_id) => {
                let Some(verifier) = self.keys.get_verifier(&key_id) else {
                    warn!(
                        %key_id,
                        reference = %image.reference,
                        "signing key required by policy is not available, rejecting image pull"
                    );
                    return Err(PullPolicyError::MissingSigningKey(key_id));
                };

                let credentials = image
                    .docker_credentials()
                    .map_err(SignatureError::RegistryAuth)?;

                let manifest_digest = self
                    .verifier
                    .verify_for_pull(
                        &image.reference,
                        credentials,
                        verifier,
                        self.truststore.as_ref(),
                    )
                    .await?;

                Ok(PullDecision::Verified { manifest_digest })
            }
        }
    }

    /// Evaluates `/verified` (`AvailableImages`) for an already-pulled local image.
    pub(crate) async fn verify_pulled_image(&self, image: &Image, inspect: &ImageInspect) -> bool {
        match self.policy_for(&image.reference) {
            ContainerPolicy::InsecureAcceptAnything => true,
            ContainerPolicy::Reject => false,
            ContainerPolicy::SignedBy(key_id) => {
                let Some(verifier) = self.keys.get_verifier(&key_id) else {
                    debug!(
                        %key_id,
                        reference = %image.reference,
                        "signing key required by policy is not available for pulled image verification"
                    );
                    return false;
                };

                let Some(manifest_digest_str) =
                    extract_local_manifest_digest(&image.reference, inspect)
                else {
                    debug!(
                        reference = %image.reference,
                        "pulled image has no registry manifest digest for SignedBy verification"
                    );
                    return false;
                };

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
                        verifier,
                        self.truststore.as_ref(),
                    )
                    .await
                {
                    Ok(verified) => verified,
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

fn is_valid_sha256_manifest_digest(digest: &str) -> bool {
    digest
        .strip_prefix("sha256:")
        .is_some_and(|hex| Sha256Digest::from_str(hex).is_ok())
}

fn extract_local_manifest_digest(reference: &str, inspect: &ImageInspect) -> Option<String> {
    let target = OciReference::from_str(reference.trim()).ok()?;

    if let Some(digest_part) = target.digest()
        && is_valid_sha256_manifest_digest(digest_part)
    {
        return Some(digest_part.to_string());
    }

    let repo_digests = inspect.repo_digests.as_ref()?;

    for entry in repo_digests {
        if let Ok(entry_ref) = OciReference::from_str(entry.trim())
            && entry_ref.registry() == target.registry()
            && entry_ref.repository() == target.repository()
            && let Some(digest_part) = entry_ref.digest()
            && is_valid_sha256_manifest_digest(digest_part)
        {
            return Some(digest_part.to_string());
        }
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

impl PolicyOutcome {
    pub(crate) fn is_changed(&self) -> bool {
        match self {
            PolicyOutcome::Applied | PolicyOutcome::Incomplete => true,
            PolicyOutcome::Unchanged | PolicyOutcome::Unset => false,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct CompletePolicy<'a> {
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

    pub(super) fn into_static(self) -> CompletePolicy<'static> {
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
    fn is_unset(&self) -> bool {
        self.repository.is_none() && self.key_id.is_none() && self.ty.is_none()
    }

    fn complete_policy(&self) -> Option<CompletePolicy<'_>> {
        let repository = self.repository.as_deref()?;
        let policy = match self.ty? {
            PolicyRequirement::Reject => ContainerPolicy::Reject,
            PolicyRequirement::SignedBy => ContainerPolicy::SignedBy(self.key_id?),
        };

        Some(CompletePolicy::new(repository, policy))
    }

    fn status(&self) -> ImagePolicyStatus {
        if self.complete_policy().is_some() {
            ImagePolicyStatus::Present
        } else {
            ImagePolicyStatus::Missing
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct PolicyMatcher {
    ac: Option<AhoCorasick>,
    policies: Vec<ContainerPolicy>,
}

impl PolicyMatcher {
    pub(super) fn is_key_referenced(&self, key_id: &Sha256Digest) -> bool {
        for policy in &self.policies {
            if matches!(policy, ContainerPolicy::SignedBy(id) if id == key_id) {
                return true;
            }
        }

        false
    }

    pub(super) fn referenced_keys(&self) -> impl Iterator<Item = Sha256Digest> + '_ {
        self.policies.iter().filter_map(|policy| match policy {
            ContainerPolicy::SignedBy(key_id) => Some(*key_id),
            _ => None,
        })
    }

    fn build<'a, I>(entries: I) -> Result<Self, PolicyError>
    where
        I: IntoIterator<Item = CompletePolicy<'a>>,
    {
        let (patterns, policies): (Vec<Cow<'a, str>>, Vec<ContainerPolicy>) = entries
            .into_iter()
            .map(|entry| (entry.repository, entry.policy))
            .unzip();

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

    fn match_canonical(&self, canonical_repo: &str) -> Option<ContainerPolicy> {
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
    pub(crate) fn apply_event(&mut self, event: ImagePolicy) -> Result<PolicyOutcome, PolicyError> {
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
        let prev_complete = entry.complete_policy().map(CompletePolicy::into_static);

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

        let entry = &*entry;
        let new_complete = entry.complete_policy();

        if entry.is_unset() {
            self.map.remove(&id);

            // NOTE since fields are applied one at a time when we unset we already rebuilt the matcher without the `Incomplete` property
            return Ok(PolicyOutcome::Unset);
        }

        let outcome = match (new_complete, prev_complete) {
            (Some(new), Some(prev)) if new == prev => PolicyOutcome::Unchanged,
            (None, Some(_)) => PolicyOutcome::Incomplete,
            (Some(_), _) => PolicyOutcome::Applied,
            (None, None) => PolicyOutcome::Unchanged,
        };

        Ok(outcome)
    }

    fn complete_signing_key(&self, id: &Sha256Digest) -> Option<Sha256Digest> {
        self.map
            .get(id)
            .and_then(TempPolicy::complete_policy)
            .and_then(|complete| complete.policy.signing_key())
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

    fn build_matcher(&self) -> Result<PolicyMatcher, PolicyError> {
        PolicyMatcher::build(self.map.values().filter_map(TempPolicy::complete_policy))
    }

    fn status(&self, id: &Sha256Digest) -> Option<ImagePolicyStatus> {
        self.map.get(id).map(TempPolicy::status)
    }

    fn statuses(&self) -> impl Iterator<Item = (Sha256Digest, ImagePolicyStatus)> + '_ {
        self.map.iter().map(|(&id, entry)| (id, entry.status()))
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
    use crate::requests::public_key::{PublicKey, tests::public_key_event};
    use crate::resource::image::ImageResource;
    use crate::resource::{Create, ResourceError};
    use crate::service::Service;
    use crate::service::events::{ContainerEvent, ServiceHandle};
    use crate::service::sigstore::tests::generate_ca_and_leaf_cert;
    use crate::service::tests::{
        expect_fetch_image, expect_image, mock_service, mock_service_with_policies,
    };

    use super::*;

    pub(super) fn repository_event(id: Sha256Digest, repo: Option<&str>) -> ImagePolicy {
        ImagePolicy::from_event(image_policy_event(
            &format!("/policy/{id}/repository"),
            repo,
        ))
        .unwrap()
    }

    pub(super) fn type_event(id: Sha256Digest, ty: Option<&str>) -> ImagePolicy {
        ImagePolicy::from_event(image_policy_event(&format!("/policy/{id}/type"), ty)).unwrap()
    }

    pub(super) fn key_id_event(id: Sha256Digest, key_id: Option<&str>) -> ImagePolicy {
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

        let reject_service = ImagePolicyService::new(DefaultContainerPolicy::Reject);
        assert_eq!(
            reject_service.policy_for("postgres:15"),
            ContainerPolicy::Reject
        );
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
        let mut service = ImagePolicyService::new(DefaultContainerPolicy::InsecureAcceptAnything);

        let quay_root = Sha256Digest::hash(b"quay.io");
        service
            .apply_event(repository_event(quay_root, Some("quay.io")))
            .unwrap();
        service
            .apply_event(type_event(quay_root, Some("Reject")))
            .unwrap();

        assert_eq!(
            service.policy_for("quay.io/other-org/app:1.0"),
            ContainerPolicy::Reject
        );
        assert_eq!(
            service.policy_for("quay.io.evil.com/app:1.0"),
            ContainerPolicy::InsecureAcceptAnything
        );

        let my_org = Sha256Digest::hash(b"quay.io/my-org");
        service
            .apply_event(repository_event(my_org, Some("quay.io/my-org")))
            .unwrap();
        service
            .apply_event(type_event(my_org, Some("Reject")))
            .unwrap();

        assert_eq!(
            service.policy_for("quay.io/my-org/service:v2"),
            ContainerPolicy::Reject
        );
        assert_eq!(
            service.policy_for("quay.io/my-org-extra/service:v2"),
            ContainerPolicy::Reject
        );

        service.apply_event(type_event(quay_root, None)).unwrap();
        service
            .apply_event(repository_event(quay_root, None))
            .unwrap();

        assert_eq!(
            service.policy_for("quay.io/my-org/service:v2"),
            ContainerPolicy::Reject
        );
        assert_eq!(
            service.policy_for("quay.io/my-org-extra/service:v2"),
            ContainerPolicy::InsecureAcceptAnything
        );
    }

    #[tokio::test]
    async fn should_apply_signed_by_policy_when_complete_and_reject_pull_when_key_missing() {
        let (ca_pem, _leaf_cert_pem, leaf_cert_der, _) = generate_ca_and_leaf_cert(true, true);
        let ca_der = pem::parse(&ca_pem).unwrap().into_contents();
        let ca_key_id = Sha256Digest::hash(&ca_der);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let mut service = ImagePolicyService::with_truststore(
            DefaultContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
        );
        let id = Sha256Digest::hash(b"quay.io/my-org");
        let key_id = Sha256Digest::hash(&leaf_cert_der);

        // 1. Only repository set -> Missing, no matcher rule yet
        let (outcome, snap) = service
            .apply_event(repository_event(id, Some("quay.io/my-org")))
            .unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert!(snap.is_none());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Missing));
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::InsecureAcceptAnything
        );

        // 2. type = SignedBy (no keyId yet) -> still incomplete, stays out of matcher
        let (outcome, snap) = service
            .apply_event(type_event(id, Some("SignedBy")))
            .unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert!(snap.is_none());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Missing));
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::InsecureAcceptAnything
        );

        // 3. keyId set while key is not in PublicKeyTable -> policy is Present & enters matcher,
        //    but check-time evaluate_pull rejects with MissingSigningKey!
        let key_id_str = key_id.to_string();
        let (outcome, snap) = service
            .apply_event(key_id_event(id, Some(&key_id_str)))
            .unwrap();
        assert_eq!(outcome, PolicyOutcome::Applied);
        assert!(snap.is_some());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Present));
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

        // 4. Add valid DER certificate to PublicKeyTable -> check-time verifier is now available
        //    without needing to rebuild service.matcher
        service
            .keys
            .apply_event(
                PublicKey {
                    key_id,
                    data: Some(leaf_cert_der),
                },
                service.truststore.as_ref(),
            )
            .unwrap();
        assert!(service.keys.get_verifier(&key_id).is_some());
        assert_eq!(
            service.policy_for("quay.io/my-org/app:1.0"),
            ContainerPolicy::SignedBy(key_id)
        );

        // 5. Pointing SignedBy at a CA certificate in TrustStore has no CertificateVerifier and
        //    rejects pulls with MissingSigningKey
        let ca_key_id_str = ca_key_id.to_string();
        service
            .apply_event(key_id_event(id, Some(&ca_key_id_str)))
            .unwrap();
        assert!(matches!(
            service
                .evaluate_pull(&Image::new(None, "quay.io/my-org/app:1.0", None))
                .await,
            Err(PullPolicyError::MissingSigningKey(k)) if k == ca_key_id
        ));
    }

    #[test]
    fn should_assemble_incremental_events_and_handle_unsets() {
        let mut service = ImagePolicyService::new(DefaultContainerPolicy::InsecureAcceptAnything);
        let id = Sha256Digest::hash(b"docker.io");

        let (outcome, snap) = service.apply_event(type_event(id, Some("Reject"))).unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert_eq!(outcome.is_changed(), false);
        assert!(snap.is_none());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Missing));
        assert_eq!(
            service.policy_for("postgres:15"),
            ContainerPolicy::InsecureAcceptAnything
        );

        let (outcome, snap) = service
            .apply_event(repository_event(id, Some("docker.io")))
            .unwrap();
        assert_eq!(outcome, PolicyOutcome::Applied);
        assert_eq!(outcome.is_changed(), true);
        assert!(snap.is_some());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Present));
        assert_eq!(service.policy_for("postgres:15"), ContainerPolicy::Reject);

        let (outcome, snap) = service.apply_event(type_event(id, Some("Reject"))).unwrap();
        assert_eq!(outcome, PolicyOutcome::Unchanged);
        assert_eq!(outcome.is_changed(), false);
        assert!(snap.is_none());

        let err = service
            .apply_event(type_event(id, Some("NotARealType")))
            .unwrap_err();
        assert!(matches!(err, PolicyError::InvalidPolicyType(_)));
        assert_eq!(service.policy_for("postgres:15"), ContainerPolicy::Reject);

        let err = service
            .apply_event(key_id_event(id, Some("not-a-sha256")))
            .unwrap_err();
        assert!(matches!(err, PolicyError::InvalidKeyId(_)));
        assert_eq!(service.policy_for("postgres:15"), ContainerPolicy::Reject);

        let (outcome, snap) = service.apply_event(type_event(id, None)).unwrap();
        assert_eq!(outcome, PolicyOutcome::Incomplete);
        assert_eq!(outcome.is_changed(), true);
        assert!(snap.is_some());
        assert_eq!(service.status(&id), Some(ImagePolicyStatus::Missing));
        assert_eq!(
            service.policy_for("postgres:15"),
            ContainerPolicy::InsecureAcceptAnything
        );

        let (outcome, snap) = service.apply_event(repository_event(id, None)).unwrap();
        assert_eq!(outcome, PolicyOutcome::Unset);
        assert_eq!(outcome.is_changed(), false);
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
        let mut service = ImagePolicyService::new(DefaultContainerPolicy::InsecureAcceptAnything);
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

        // SignedBy rule with all fields reports Present on AvailableImagePolicies
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &signed_id,
            ImagePolicyStatus::Present,
        );

        // Invalid rule reports Error once for bad_id
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &bad_id,
            ImagePolicyStatus::Error,
        );

        service.sync_policies_and_keys(&mut device).await.unwrap();
        // Complete SignedBy rule entered matcher; pull rejects at check time because key is missing
        assert_eq!(
            service.policy_for("quay.io/signed-org/app:1.0"),
            ContainerPolicy::SignedBy(missing_key_id)
        );
        assert!(matches!(
            service
                .evaluate_pull(&Image::new(None, "quay.io/signed-org/app:1.0", None))
                .await,
            Err(PullPolicyError::MissingSigningKey(k)) if k == missing_key_id
        ));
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

        let policies = ImagePolicyService::new(DefaultContainerPolicy::Reject);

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

        let policies = ImagePolicyService::new(DefaultContainerPolicy::Reject);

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

        assert_eq!(
            service.policies.policy_for("postgres:15"),
            ContainerPolicy::InsecureAcceptAnything
        );

        service.initialize().await.unwrap();

        assert_eq!(
            service.policies.policy_for("postgres:15"),
            ContainerPolicy::Reject
        );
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

        // 3. SignedBy -> rule becomes Missing (incomplete without keyId)
        send_policy_event(
            &mut handle,
            &mut service,
            &mut events,
            &registry_id,
            "type",
            Some("SignedBy"),
        )
        .await;
        assert_eq!(
            service.policies.policy_for("postgres:15"),
            ContainerPolicy::InsecureAcceptAnything
        );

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

        let (ca_pem, _pub_pem, pub_der, leaf_key_pem) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let signed_layer = make_layer_signed_by_pem_key(&leaf_key_pem, signed_ref, verified_digest);
        let key_id = crate::requests::public_key::tests::key_id_for(&pub_der);
        let reg_id = registry_id_for("quay.io/my-org");

        let cosign_provider = MockCosignProvider::default();
        cosign_provider.insert(signed_ref, verified_digest, vec![signed_layer]);
        cosign_provider.insert(unsigned_ref, unsigned_digest, Vec::new());

        let policies = ImagePolicyService::with_cosign_provider(
            DefaultContainerPolicy::InsecureAcceptAnything,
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
            public_key_event(&format!("/image/signing/{key_id}"), Some(pub_der)),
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
    async fn should_reevaluate_pulled_images_for_signed_by_policy_and_key_updates() {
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

        let (ca_pem, _pub_pem, pub_der, leaf_key_pem) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let signed_layer = make_layer_signed_by_pem_key(&leaf_key_pem, img_ref, manifest_digest);
        let key_id = crate::requests::public_key::tests::key_id_for(&pub_der);
        let reg_id = registry_id_for("quay.io/my-org");

        let cosign_provider = MockCosignProvider::default();
        cosign_provider.insert(img_ref, manifest_digest, vec![signed_layer]);

        let policies = ImagePolicyService::with_cosign_provider(
            DefaultContainerPolicy::InsecureAcceptAnything,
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
        // Inspected once on PublicKey arrival reevaluation
        client
            .expect_inspect_image()
            .once()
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

        // 2. type = SignedBy (without keyId) -> AvailableImagePolicies = Missing
        expect_available_image_policy_send(
            &mut device,
            &mut seq,
            &reg_id,
            ImagePolicyStatus::Missing,
        );

        // 3. keyId = key_id (key not present yet) -> AvailablePublicKeys = Missing,
        //    AvailableImagePolicies = Present, ImagePolicyEvent = Created,
        //    AND pulled image verified flips -> false!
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
        expect_policy_created(&mut device, &mut seq, &reg_id);
        expect_verified_send(&mut device, &mut seq, &image_id, false);

        // 4. PublicKey arrives -> AvailablePublicKeys = Present, PublicKeyEvent = Created,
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
        expect_verified_send(&mut device, &mut seq, &image_id, true);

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
            public_key_event(&format!("/image/signing/{key_id}"), Some(pub_der)),
        ] {
            let req = ContainerRequest::from_event(dev_event).unwrap();
            handle.on_event(&cancel, req).await.unwrap();
            service.on_event(events.recv().await.unwrap()).await;
        }

        assert_eq!(cosign_provider.call_count(), 1);
    }

    #[tokio::test]
    async fn should_verify_pulled_image_against_registry_without_caching() {
        use crate::service::sigstore::tests::{MockCosignProvider, make_layer_signed_by_pem_key};
        use bollard::models::ImageInspect;

        let img_ref = "quay.io/my-org/app:1.0";
        let manifest_digest =
            "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

        let (ca_pem, _pub_pem, pub_der, leaf_key_pem) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();
        let key_id = crate::requests::public_key::tests::key_id_for(&pub_der);
        let reg_id = registry_id_for("quay.io/my-org");

        let cosign_provider = MockCosignProvider::default();
        cosign_provider.insert(img_ref, manifest_digest, Vec::new());

        let mut policies = ImagePolicyService::with_cosign_provider(
            DefaultContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
            cosign_provider.clone(),
        );

        policies
            .keys
            .apply_event(
                PublicKey {
                    key_id,
                    data: Some(pub_der),
                },
                policies.truststore.as_ref(),
            )
            .unwrap();
        policies
            .apply_event(repository_event(reg_id, Some("quay.io/my-org")))
            .unwrap();
        policies
            .apply_event(type_event(reg_id, Some("SignedBy")))
            .unwrap();
        policies
            .apply_event(key_id_event(reg_id, Some(&key_id.to_string())))
            .unwrap();

        let image = Image::new(None, img_ref, None);
        let inspect = ImageInspect {
            id: Some("sha256:local-id".to_string()),
            repo_tags: Some(vec![img_ref.to_string()]),
            repo_digests: Some(vec![format!("quay.io/my-org/app@{manifest_digest}")]),
            ..Default::default()
        };

        // 1. Unsigned initially -> false, and NOT cached
        assert!(!policies.verify_pulled_image(&image, &inspect).await);
        assert_eq!(cosign_provider.call_count(), 1);
        assert!(!policies.verify_pulled_image(&image, &inspect).await);
        assert_eq!(cosign_provider.call_count(), 2);

        // 2. Signature is later pushed -> true, and subsequent calls keep checking the registry
        let signed_layer = make_layer_signed_by_pem_key(&leaf_key_pem, img_ref, manifest_digest);
        cosign_provider.insert(img_ref, manifest_digest, vec![signed_layer]);

        assert!(policies.verify_pulled_image(&image, &inspect).await);
        assert_eq!(cosign_provider.call_count(), 3);
        assert!(policies.verify_pulled_image(&image, &inspect).await);
        assert_eq!(cosign_provider.call_count(), 4);
    }

    #[tokio::test]
    async fn should_reconcile_pulled_images_on_initialize_with_default_reject_and_no_policies() {
        use crate::requests::{ReqUuid, image::CreateImage};
        use edgehog_store::models::containers::image::ImageStatus;

        let tempdir = TempDir::new().unwrap();
        let deployment_id = Uuid::new_v4();
        let image_id = Uuid::new_v4();

        let policies = ImagePolicyService::new(DefaultContainerPolicy::Reject);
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

        expect_stored_image_policies(&mut device, &mut seq, &[]);
        expect_available_image_policy_fetch(&mut device, &mut seq, Vec::new());
        expect_verified_send(&mut device, &mut seq, &image_id, false);

        let (mut service, _handle, _events) =
            mock_service_with_policies(&tempdir, client, device, policies).await;

        service
            .store
            .create_image(CreateImage {
                id: ReqUuid(image_id),
                deployment_id: ReqUuid(deployment_id),
                reference: "postgres:15".to_string(),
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

        service.initialize().await.unwrap();
    }

    #[tokio::test]
    async fn should_apply_signed_image_asset_events_and_enforce_signed_by_policy() {
        use astarte_device_sdk::aggregate::AstarteObject;
        use astarte_device_sdk::chrono::Utc;
        use astarte_device_sdk::{DeviceEvent, FromEvent, Value};
        use base64::Engine as _;

        use crate::requests::image::CreateImage;

        const TEST_SIGNED_IMAGE_ASSET_CA_DER: &[u8] = &[
            0x30, 0x82, 0x01, 0x86, 0x30, 0x82, 0x01, 0x2b, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02,
            0x14, 0x1c, 0xc6, 0x48, 0x93, 0x0a, 0xf2, 0x47, 0xa1, 0xf5, 0xdc, 0x74, 0x0c, 0xe4,
            0x62, 0xb7, 0xff, 0x6c, 0xce, 0x9a, 0x35, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48,
            0xce, 0x3d, 0x04, 0x03, 0x02, 0x30, 0x1f, 0x31, 0x1d, 0x30, 0x1b, 0x06, 0x03, 0x55,
            0x04, 0x03, 0x0c, 0x14, 0x45, 0x64, 0x67, 0x65, 0x68, 0x6f, 0x67, 0x20, 0x54, 0x65,
            0x73, 0x74, 0x20, 0x52, 0x6f, 0x6f, 0x74, 0x20, 0x43, 0x41, 0x30, 0x1e, 0x17, 0x0d,
            0x32, 0x36, 0x31, 0x32, 0x30, 0x34, 0x31, 0x30, 0x31, 0x34, 0x30, 0x30, 0x5a, 0x17,
            0x0d, 0x33, 0x36, 0x31, 0x32, 0x30, 0x31, 0x31, 0x30, 0x31, 0x34, 0x30, 0x30, 0x5a,
            0x30, 0x1f, 0x31, 0x1d, 0x30, 0x1b, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x14, 0x45,
            0x64, 0x67, 0x65, 0x68, 0x6f, 0x67, 0x20, 0x54, 0x65, 0x73, 0x74, 0x20, 0x52, 0x6f,
            0x6f, 0x74, 0x20, 0x43, 0x41, 0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48,
            0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
            0x03, 0x42, 0x00, 0x04, 0x8e, 0x66, 0x7d, 0xfc, 0xee, 0xde, 0x92, 0xf3, 0x6c, 0x61,
            0x64, 0x2c, 0xdd, 0x98, 0x7c, 0xbf, 0xd4, 0xfb, 0xa2, 0x57, 0x2a, 0x49, 0xa9, 0x6a,
            0x3d, 0x20, 0xf1, 0x1d, 0x56, 0x3e, 0xbb, 0x75, 0xbf, 0x31, 0x4b, 0x21, 0x7c, 0x29,
            0x36, 0x12, 0x39, 0xd9, 0x42, 0x7d, 0x6b, 0x11, 0xd2, 0x4f, 0x9b, 0xc6, 0x69, 0xa8,
            0xb9, 0xca, 0x65, 0xbb, 0xf4, 0x05, 0xe5, 0xbf, 0x65, 0x4e, 0xbc, 0x6f, 0xa3, 0x45,
            0x30, 0x43, 0x30, 0x12, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x08,
            0x30, 0x06, 0x01, 0x01, 0xff, 0x02, 0x01, 0x01, 0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d,
            0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03, 0x02, 0x01, 0x06, 0x30, 0x1d, 0x06, 0x03,
            0x55, 0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0x12, 0x5a, 0x42, 0x79, 0xfa, 0x8a, 0x03,
            0x50, 0x06, 0x1d, 0x63, 0x94, 0x19, 0x26, 0x14, 0x2f, 0xf9, 0x55, 0x1d, 0x58, 0x30,
            0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x49, 0x00,
            0x30, 0x46, 0x02, 0x21, 0x00, 0xeb, 0x96, 0x97, 0x48, 0x0f, 0x54, 0x62, 0x28, 0xa0,
            0x58, 0x81, 0xaf, 0x7f, 0xc2, 0xe7, 0x99, 0x2f, 0x93, 0x09, 0xfb, 0x64, 0x40, 0x06,
            0xeb, 0xee, 0x78, 0x65, 0x5a, 0xe2, 0xf8, 0x0e, 0x7a, 0x02, 0x21, 0x00, 0xa1, 0xa1,
            0x9e, 0xd0, 0xc7, 0x86, 0xc2, 0x18, 0x34, 0xb9, 0xd8, 0x27, 0x66, 0xe7, 0x1e, 0xdc,
            0x4a, 0x80, 0xf3, 0x65, 0x24, 0x70, 0xcc, 0x8c, 0xe0, 0x27, 0x84, 0x80, 0x1c, 0x6a,
            0x6e, 0x55,
        ];

        let raw = include_str!("../../../../assets/containers/signed-image.json");
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        let events = parsed["events"].as_array().unwrap();

        let ca_pem = pem::encode(&pem::Pem::new(
            "CERTIFICATE",
            TEST_SIGNED_IMAGE_ASSET_CA_DER,
        ));
        let truststore = TrustStore::from_bundle_bytes(ca_pem.as_bytes()).unwrap();
        let mut service = ImagePolicyService::with_truststore(
            DefaultContainerPolicy::InsecureAcceptAnything,
            Some(truststore),
        );
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        let mut public_keys = Vec::new();
        let mut image_policies = Vec::new();
        let mut create_images = Vec::new();

        for ev in events {
            let interface = ev["interface"].as_str().unwrap();
            let path = ev["path"].as_str().unwrap();
            let data = &ev["data"];

            match interface {
                PublicKey::INTERFACE => {
                    let blob = base64::engine::general_purpose::STANDARD
                        .decode(data.as_str().unwrap())
                        .unwrap();
                    let dev_ev = DeviceEvent {
                        interface: interface.to_string(),
                        path: path.to_string(),
                        data: Value::Property(Some(AstarteData::BinaryBlob(blob))),
                    };
                    public_keys.push(PublicKey::from_event(dev_ev).unwrap());
                }
                ImagePolicy::INTERFACE => {
                    let dev_ev = DeviceEvent {
                        interface: interface.to_string(),
                        path: path.to_string(),
                        data: Value::Property(Some(AstarteData::String(
                            data.as_str().unwrap().to_string(),
                        ))),
                    };
                    image_policies.push(ImagePolicy::from_event(dev_ev).unwrap());
                }
                "io.edgehog.devicemanager.apps.CreateImageRequest" => {
                    let obj: AstarteObject = data
                        .as_object()
                        .unwrap()
                        .iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), AstarteData::from(s))))
                        .collect();
                    let dev_ev = DeviceEvent {
                        interface: interface.to_string(),
                        path: path.to_string(),
                        data: Value::Object {
                            data: obj,
                            timestamp: Utc::now(),
                        },
                    };
                    create_images.push(CreateImage::from_event(dev_ev).unwrap());
                }
                _ => {}
            }
        }

        assert_eq!(public_keys.len(), 1);
        assert_eq!(image_policies.len(), 3);
        assert_eq!(create_images.len(), 1);

        let key_id = public_keys[0].key_id;
        let reg_id = image_policies[0].registry_id;

        // 1. PublicKey arrives first -> AvailablePublicKeys = Present, PublicKeyEvent = Created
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

        // 2. repository + type arrive -> AvailableImagePolicies = Missing twice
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

        // 3. keyId arrives -> AvailableImagePolicies = Present, ImagePolicyEvent = Created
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

        for pk in public_keys {
            service.handle_public_key(&mut device, pk).await;
        }
        for policy in image_policies {
            service.handle_image_policy(&mut device, policy).await;
        }

        assert_eq!(
            service.policy_for(&create_images[0].reference),
            ContainerPolicy::SignedBy(key_id)
        );
        assert_eq!(
            service.policy_for("docker.io/library/nginx:latest"),
            ContainerPolicy::InsecureAcceptAnything
        );
    }

    #[tokio::test]
    async fn should_pull_signed_image_using_initial_cert_from_truststore() {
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

        // Standalone leaf cert in TrustStore (without its issuing CA!) is trusted directly
        let (_ca_pem, leaf_cert_pem, leaf_cert_der, leaf_key_pem) =
            generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&leaf_cert_pem).unwrap();

        let signed_layer = make_layer_signed_by_pem_key(&leaf_key_pem, signed_ref, verified_digest);
        let key_id = Sha256Digest::hash(&leaf_cert_der);
        let reg_id = registry_id_for("quay.io/my-org");

        let cosign_provider = MockCosignProvider::default();
        cosign_provider.insert(signed_ref, verified_digest, vec![signed_layer]);
        cosign_provider.insert(unsigned_ref, unsigned_digest, Vec::new());

        let policies = ImagePolicyService::with_cosign_provider(
            DefaultContainerPolicy::InsecureAcceptAnything,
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

        client
            .expect_inspect_image()
            .times(2)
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

        // 1. Service initialization reports the initial cert as Present on AvailablePublicKeys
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
        expect_stored_image_policies(&mut device, &mut seq, &[]);
        expect_available_image_policy_fetch(&mut device, &mut seq, Vec::new());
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

        // 2. Configure SignedBy policy referencing initial cert key_id (no PublicKey event!)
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

        // 3. Signed image publish + pull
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

        // 4. Unsigned image publish + rejected pull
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

        service.initialize().await.unwrap();

        for dev_event in [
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

        // Pull signed image -> succeeds using initial cert from truststore!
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
    async fn should_reject_image_pull_and_send_public_key_error_event_when_signing_key_missing() {
        use crate::requests::{ReqUuid, image::CreateImage};

        let tempdir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();
        let deployment_id = Uuid::new_v4();

        let img_ref = "quay.io/my-org/app:1.0";
        let reg_id = registry_id_for("quay.io/my-org");
        let missing_key_id = Sha256Digest::hash(b"missing-signing-key");

        let img_req = CreateImage {
            id: ReqUuid(Uuid::new_v4()),
            deployment_id: ReqUuid(deployment_id),
            reference: img_ref.to_string(),
            registry_auth: None,
            pull_policy: Some("IfNotPresent".to_string()),
        };

        let mut client = crate::mock::MockDocker::new();
        let mut docker_seq = Sequence::new();

        client
            .expect_inspect_image()
            .times(2)
            .in_sequence(&mut docker_seq)
            .with(predicate::eq(img_ref.to_string()), predicate::always())
            .returning(|_, _| Err(crate::tests::not_found_response()));
        client.expect_create_image().never();

        let client = Docker::from(client);
        let mut device = MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new();
        let mut seq = Sequence::new();

        device
            .expect_clone()
            .once()
            .in_sequence(&mut seq)
            .returning(MockDeviceClient::<Mqtt<SqliteStore, PairingApi>>::new);

        // 1. Configure SignedBy policy referencing missing_key_id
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
        expect_policy_created(&mut device, &mut seq, &reg_id);

        // 2. Publish image request
        expect_status_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&img_req.id.0),
            AvailableImageStatus::Received,
        );
        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&img_req.id.0),
            AvailableImageStatus::Missing,
        );

        // 3. Up rejects pull at check time -> PublicKeyEvent Error + ImageEvent Error
        expect_available_image_send(
            &mut device,
            &mut seq,
            AvailableImage::new(&img_req.id.0),
            AvailableImageStatus::Missing,
        );
        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .withf(move |interface, path, data, _| {
                interface == "io.edgehog.devicemanager.apps.PublicKeyEvent"
                    && path == format!("/{missing_key_id}")
                    && data.get("status") == Some(&AstarteData::from("Error"))
            })
            .returning(|_, _, _, _| Ok(()));
        expect_image_event(
            &mut device,
            &mut seq,
            &img_req.id.0,
            ImageEventStatus::Error,
        );

        let (mut service, mut handle, mut events) = mock_service(&tempdir, client, device).await;

        for dev_event in [
            image_policy_event(
                &format!("/policy/{reg_id}/repository"),
                Some("quay.io/my-org"),
            ),
            image_policy_event(&format!("/policy/{reg_id}/type"), Some("SignedBy")),
            image_policy_event(
                &format!("/policy/{reg_id}/keyId"),
                Some(&missing_key_id.to_string()),
            ),
        ] {
            let req = ContainerRequest::from_event(dev_event).unwrap();
            handle.on_event(&cancel, req).await.unwrap();
            service.on_event(events.recv().await.unwrap()).await;
        }

        let req = ContainerRequest::from_event(create_image_request_event(&img_req)).unwrap();
        handle.on_event(&cancel, req).await.unwrap();
        service.on_event(events.recv().await.unwrap()).await;

        let err = ImageResource::up(service.context(img_req.id.0))
            .await
            .unwrap_err();
        assert!(matches!(err, ResourceError::ImageRejected { .. }));
    }
}
