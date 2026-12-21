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

//! Sigstore (`cosign`) key/certificate parsing, truststore loading, and OCI image verification.

use std::collections::HashMap;
use std::fmt::Debug;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use bollard::auth::DockerCredentials;
use rustls_pki_types::CertificateDer;
use sigstore::{
    cosign::{
        ClientBuilder, CosignCapabilities, SignatureLayer,
        verification_constraint::{CertificateVerifier, VerificationConstraint},
    },
    errors::SigstoreError,
    registry::{
        Auth, Certificate as RegistryCertificate, CertificateEncoding, ClientConfig,
        ClientProtocol, OciReference,
    },
};
use tracing::{debug, warn};
use x509_cert::ext::pkix::{BasicConstraints, KeyUsage};
use x509_cert::{Certificate as X509Certificate, Version, der::Decode as _};

use crate::docker::image::RegistryAuthError;
use crate::util::Sha256Digest;

/// Error returned when loading a container [`TrustStore`] certificate bundle.
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum TrustStoreError {
    /// couldn't read container truststore file `{path}`
    ReadFile {
        /// Path to the configured truststore file.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// container truststore bundle is empty or contains invalid data
    EmptyBundle,
    /// invalid PEM encoding in container truststore bundle
    InvalidPem(#[from] pem::PemError),
    /// unexpected PEM block `{0}` in container truststore bundle, expected `CERTIFICATE`
    UnsupportedPemTag(String),
    /// invalid DER X.509 certificate in container truststore bundle: {0}
    InvalidCertificate(String),
}

/// Classified certificate loaded from `[containers] truststore`.
#[derive(Debug, Clone)]
pub(crate) enum InitialCertificate {
    /// Valid CA certificate (`BasicConstraints.ca == true`), reported as `Present` on
    /// `AvailablePublicKeys` and used to validate DER leaf certificates from Edgehog.
    Ca,
    /// Valid leaf `codeSigning` certificate trusted directly from the local truststore.
    Leaf(Arc<CertificateVerifier>),
    /// Certificate in the truststore that is expired or fails CA / `codeSigning` validation.
    Error,
}

/// Collection of trusted X.509 certificates loaded from `[containers] truststore`.
#[derive(Debug, Clone, Default)]
pub struct TrustStore {
    ca_certs: Vec<RegistryCertificate>,
    initial_certs: HashMap<Sha256Digest, InitialCertificate>,
}

impl TrustStore {
    /// Parses a PEM multi-certificate bundle into a [`TrustStore`].
    ///
    /// CA certificates (`BasicConstraints.ca == true`) are validated and kept as trust anchors for
    /// DER leaf certificates received via `io.edgehog.devicemanager.PublicKey`, while leaf
    /// `codeSigning` certificates are trusted directly without requiring an issuing CA. All
    /// certificates (CAs, leaf `codeSigning` certificates, and invalid entries) are recorded by
    /// `SHA-256(DER)` so they can be reported on `io.edgehog.devicemanager.apps.AvailablePublicKeys`.
    pub fn from_bundle_bytes(bytes: &[u8]) -> Result<Self, TrustStoreError> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Err(TrustStoreError::EmptyBundle);
        }

        let pems = match pem::parse_many(bytes) {
            Ok(pems) if !pems.is_empty() => pems,
            Ok(_) => return Err(TrustStoreError::EmptyBundle),
            Err(err) => return Err(TrustStoreError::InvalidPem(err)),
        };

        let mut ca_certs = Vec::with_capacity(pems.len());
        let mut initial_certs = HashMap::with_capacity(pems.len());
        let now = SystemTime::now();

        for block in pems {
            if block.tag() != "CERTIFICATE" {
                return Err(TrustStoreError::UnsupportedPemTag(block.tag().to_string()));
            }

            let der = block.into_contents();
            let cert = X509Certificate::from_der(&der)
                .map_err(|err| TrustStoreError::InvalidCertificate(err.to_string()))?;
            let key_id = Sha256Digest::hash(&der);

            let (classified, is_valid_ca) = Self::classify_cert(&cert, &der, key_id, now)?;
            if is_valid_ca && !initial_certs.contains_key(&key_id) {
                ca_certs.push(RegistryCertificate {
                    encoding: CertificateEncoding::Der,
                    data: der,
                });
            }
            initial_certs.insert(key_id, classified);
        }

        Ok(Self {
            ca_certs,
            initial_certs,
        })
    }

    fn classify_cert(
        cert: &X509Certificate,
        der: &[u8],
        key_id: Sha256Digest,
        now: SystemTime,
    ) -> Result<(InitialCertificate, bool), TrustStoreError> {
        let tbs = cert.tbs_certificate();
        let validity = tbs.validity();
        if now < validity.not_before.to_system_time() || now > validity.not_after.to_system_time() {
            warn!(
                %key_id,
                "ignoring expired or not-yet-valid certificate in container truststore"
            );
            return Ok((InitialCertificate::Error, false));
        }

        let is_ca = tbs
            .get_extension::<BasicConstraints>()
            .map_err(|err| TrustStoreError::InvalidCertificate(err.to_string()))?
            .is_some_and(|(_, bc)| bc.ca);

        if is_ca {
            let valid_ca_ku = tbs
                .get_extension::<KeyUsage>()
                .map_err(|err| TrustStoreError::InvalidCertificate(err.to_string()))?
                .is_none_or(|(_, ku)| ku.key_cert_sign());

            if tbs.version() == Version::V3 && valid_ca_ku {
                Ok((InitialCertificate::Ca, true))
            } else {
                warn!(
                    %key_id,
                    "ignoring invalid CA certificate in container truststore"
                );
                Ok((InitialCertificate::Error, false))
            }
        } else {
            match CertificateVerifier::from_der(der, false, None) {
                Ok(verifier) => Ok((InitialCertificate::Leaf(Arc::new(verifier)), false)),
                Err(error) => {
                    warn!(
                        error = format!("{:#}", eyre::Report::new(error)),
                        %key_id,
                        "ignoring invalid signing certificate in container truststore"
                    );
                    Ok((InitialCertificate::Error, false))
                }
            }
        }
    }

    /// Reads and parses a PEM certificate bundle from `path` into a [`TrustStore`].
    pub async fn from_file(path: &Path) -> Result<Self, TrustStoreError> {
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|source| TrustStoreError::ReadFile {
                path: path.to_path_buf(),
                source,
            })?;

        Self::from_bundle_bytes(&bytes)
    }

    /// Returns the parsed valid CA certificates in DER form for [`CertificateVerifier`].
    #[must_use]
    pub(crate) fn ca_certificates(&self) -> &[RegistryCertificate] {
        &self.ca_certs
    }

    /// Takes ownership of the parsed initial certificate entries to seed [`PublicKeyTable`].
    pub(crate) fn take_initial_certificates(
        &mut self,
    ) -> HashMap<Sha256Digest, InitialCertificate> {
        std::mem::take(&mut self.initial_certs)
    }

    /// Returns the parsed initial certificate entries mapped by `SHA-256(DER)`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn initial_certificates(&self) -> &HashMap<Sha256Digest, InitialCertificate> {
        &self.initial_certs
    }
}

/// Error returned when parsing an X.509 signing certificate.
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum KeyParseError {
    /// cannot verify X.509 certificate without a configured container truststore
    MissingTrustStore,
    /// invalid X.509 signing certificate material
    InvalidKeyMaterial(#[source] Box<SigstoreError>),
}

impl From<SigstoreError> for KeyParseError {
    fn from(value: SigstoreError) -> Self {
        Self::InvalidKeyMaterial(Box::new(value))
    }
}

/// Parses DER-encoded X.509 leaf `codeSigning` certificate `der_bytes` received from Edgehog into
/// a Sigstore [`CertificateVerifier`] (`require_rekor_bundle = false`), verifying the certificate
/// chain against the CA certificates in `truststore`.
///
/// Returns [`KeyParseError::MissingTrustStore`] if `truststore` is `None` or contains no valid CA
/// certificates.
pub(crate) fn parse_der_certificate_verifier(
    der_bytes: &[u8],
    truststore: Option<&TrustStore>,
) -> Result<CertificateVerifier, KeyParseError> {
    let ts = truststore
        .filter(|ts| !ts.ca_certificates().is_empty())
        .ok_or(KeyParseError::MissingTrustStore)?;

    Ok(CertificateVerifier::from_der(
        der_bytes,
        false,
        Some(ts.ca_certificates()),
    )?)
}

/// Returns `true` if at least one [`SignatureLayer`] satisfies `verifier`.
pub(crate) fn verify_layers(
    verifier: &CertificateVerifier,
    signature_layers: &[SignatureLayer],
) -> bool {
    signature_layers
        .iter()
        .any(|layer| match verifier.verify(layer) {
            Ok(verified) => verified,
            Err(error) => {
                warn!(
                    ?error,
                    "skipping signature layer due to verification constraint error"
                );
                false
            }
        })
}

/// Error returned when verifying an image signature against an OCI registry.
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum SignatureError {
    /// invalid OCI image reference `{reference}`
    InvalidReference {
        /// Original image reference string.
        reference: String,
        /// Underlying parse error.
        #[source]
        source: Box<SigstoreError>,
    },
    /// couldn't decode container registry credentials
    RegistryAuth(#[from] RegistryAuthError),
    /// couldn't build Sigstore Cosign client
    BuildClient(#[source] Box<SigstoreError>),
    /// couldn't resolve manifest digest for `{reference}`
    ResolveDigest {
        /// Original image reference string.
        reference: String,
        /// Underlying registry error.
        #[source]
        source: Box<SigstoreError>,
    },
    /// couldn't fetch trusted signature layers for `{reference}`
    FetchSignatures {
        /// Digest-pinned OCI reference string.
        reference: String,
        /// Underlying registry/sigstore error.
        #[source]
        source: Box<SigstoreError>,
    },
    /// no valid signature matching policy key found for `{reference}` ({digest})
    VerificationFailed {
        /// Original image reference string.
        reference: String,
        /// Resolved image manifest digest.
        digest: String,
    },
}

#[derive(Debug, Default)]
enum CosignBackend {
    #[default]
    Real,
    #[cfg(test)]
    Mock(tests::MockCosignProvider),
}

/// Executes Cosign signature discovery and verification against OCI registries.
#[derive(Debug, Default)]
pub(crate) struct CosignVerifier {
    backend: CosignBackend,
}

impl CosignVerifier {
    #[cfg(test)]
    pub(crate) fn with_mock_provider(provider: tests::MockCosignProvider) -> Self {
        Self {
            backend: CosignBackend::Mock(provider),
        }
    }

    /// Resolves the remote manifest digest of `reference`, fetches its Cosign signature layers for
    /// that exact digest, verifies at least one signature matches `verifier`, and returns the
    /// verified `sha256:...` manifest digest so the caller can pull by immutable digest.
    pub(crate) async fn verify_for_pull(
        &self,
        reference: &str,
        credentials: Option<DockerCredentials>,
        verifier: &CertificateVerifier,
        truststore: Option<&TrustStore>,
    ) -> Result<String, SignatureError> {
        let oci_ref: OciReference =
            reference
                .parse()
                .map_err(|source| SignatureError::InvalidReference {
                    reference: reference.to_string(),
                    source: Box::new(source),
                })?;

        let auth = docker_credentials_to_sigstore_auth(credentials);

        match &self.backend {
            CosignBackend::Real => {
                let https_client = build_real_client(ClientProtocol::Https, truststore)?;
                match triangulate_and_verify(https_client, &oci_ref, &auth, reference, verifier)
                    .await
                {
                    Err(
                        SignatureError::ResolveDigest { .. }
                        | SignatureError::FetchSignatures { .. },
                    ) if is_loopback_registry(oci_ref.registry()) => {
                        debug!(
                            registry = oci_ref.registry(),
                            "HTTPS registry verification failed on loopback registry, retrying over HTTP"
                        );
                        let http_client = build_real_client(ClientProtocol::Http, truststore)?;
                        triangulate_and_verify(http_client, &oci_ref, &auth, reference, verifier)
                            .await
                    }
                    other => other,
                }
            }
            #[cfg(test)]
            CosignBackend::Mock(provider) => {
                let client = provider.make_client();
                triangulate_and_verify(client, &oci_ref, &auth, reference, verifier).await
            }
        }
    }

    /// Verifies an already-pulled image's local `manifest_digest` (`sha256:...`) against
    /// `verifier`.
    pub(crate) async fn verify_manifest_digest(
        &self,
        reference: &str,
        manifest_digest: &str,
        credentials: Option<DockerCredentials>,
        verifier: &CertificateVerifier,
        truststore: Option<&TrustStore>,
    ) -> Result<bool, SignatureError> {
        let oci_ref: OciReference =
            reference
                .parse()
                .map_err(|source| SignatureError::InvalidReference {
                    reference: reference.to_string(),
                    source: Box::new(source),
                })?;

        let pinned_ref = OciReference::with_digest(
            oci_ref.registry().to_string(),
            oci_ref.repository().to_string(),
            manifest_digest.to_string(),
        );

        let auth = docker_credentials_to_sigstore_auth(credentials);

        match &self.backend {
            CosignBackend::Real => {
                let https_client = build_real_client(ClientProtocol::Https, truststore)?;
                match verify_pinned_layers(https_client, &pinned_ref, &auth, verifier).await {
                    Err(SignatureError::FetchSignatures { .. })
                        if is_loopback_registry(oci_ref.registry()) =>
                    {
                        debug!(
                            registry = oci_ref.registry(),
                            "HTTPS registry verification failed on loopback registry, retrying over HTTP"
                        );
                        let http_client = build_real_client(ClientProtocol::Http, truststore)?;
                        verify_pinned_layers(http_client, &pinned_ref, &auth, verifier).await
                    }
                    other => other,
                }
            }
            #[cfg(test)]
            CosignBackend::Mock(provider) => {
                let client = provider.make_client();
                verify_pinned_layers(client, &pinned_ref, &auth, verifier).await
            }
        }
    }
}

fn build_real_client(
    protocol: ClientProtocol,
    truststore: Option<&TrustStore>,
) -> Result<sigstore::cosign::Client, SignatureError> {
    let builder = ClientBuilder::default()
        .allow_missing_tlog()
        // TODO we can probably do this only once in the constructor
        .with_oci_client_config(ClientConfig {
            protocol,
            ..Default::default()
        })
        .allow_missing_tlog();

    let client = if let Some(truststore) = truststore {
        let repo = sigstore::trust::ManualTrustRoot {
            fulcio_certs: truststore
                .ca_certificates()
                .iter()
                .map(|c| CertificateDer::from_slice(&c.data))
                .collect::<Vec<_>>(),
            ..Default::default()
        };

        builder
            .with_trust_repository(&repo)
            .map_err(|err| SignatureError::BuildClient(Box::new(err)))?
            .build()
    } else {
        builder.build()
    };

    client.map_err(|err| SignatureError::BuildClient(Box::new(err)))
}

/// Returns `true` when `registry` points to a loopback address (`localhost`, `127.0.0.0/8`, or
/// `::1`), where Docker/Podman allow plain HTTP local registries (e.g. `localhost:5000`).
fn is_loopback_registry(registry: &str) -> bool {
    let host = if let Some(rest) = registry.strip_prefix('[') {
        rest.split_once(']').map_or(registry, |(ipv6, _)| ipv6)
    } else if registry.parse::<IpAddr>().is_ok() {
        registry
    } else {
        registry
            .rsplit_once(':')
            .map_or(registry, |(host, _port)| host)
    };

    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

async fn triangulate_and_verify<C: CosignCapabilities + Send>(
    mut client: C,
    oci_ref: &OciReference,
    auth: &Auth,
    reference: &str,
    verifier: &CertificateVerifier,
) -> Result<String, SignatureError> {
    let (_, source_digest) = client.triangulate(oci_ref, auth).await.map_err(|source| {
        SignatureError::ResolveDigest {
            reference: reference.to_string(),
            source: Box::new(source),
        }
    })?;

    let pinned_ref = OciReference::with_digest(
        oci_ref.registry().to_string(),
        oci_ref.repository().to_string(),
        source_digest.clone(),
    );

    debug!(
        ?pinned_ref,
        %source_digest,
        "triangulated image"
    );

    let layers = client
        .trusted_signature_layers(auth, &pinned_ref)
        .await
        .map_err(|source| SignatureError::FetchSignatures {
            reference: pinned_ref.to_string(),
            source: Box::new(source),
        })?;

    debug!(
        reference,
        %source_digest,
        layers = layers.len(),
        "fetched cosign signature layers for pull verification"
    );

    if verify_layers(verifier, &layers) {
        Ok(source_digest)
    } else {
        Err(SignatureError::VerificationFailed {
            reference: reference.to_string(),
            digest: source_digest,
        })
    }
}

async fn verify_pinned_layers<C: CosignCapabilities + Send>(
    mut client: C,
    pinned_ref: &OciReference,
    auth: &Auth,
    verifier: &CertificateVerifier,
) -> Result<bool, SignatureError> {
    let layers = client
        .trusted_signature_layers(auth, pinned_ref)
        .await
        .map_err(|source| SignatureError::FetchSignatures {
            reference: pinned_ref.to_string(),
            source: Box::new(source),
        })?;

    Ok(verify_layers(verifier, &layers))
}

fn docker_credentials_to_sigstore_auth(credentials: Option<DockerCredentials>) -> Auth {
    let Some(creds) = credentials else {
        return Auth::Anonymous;
    };

    if let (Some(username), Some(password)) = (creds.username, creds.password)
        && (!username.is_empty() || !password.is_empty())
    {
        return Auth::Basic(username, password);
    }

    if let Some(token) = creds
        .identitytoken
        .or(creds.registrytoken)
        .filter(|t| !t.is_empty())
    {
        return Auth::Bearer(token);
    }

    Auth::Anonymous
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
    };
    use sigstore::{
        cosign::constraint::{Constraint, PrivateKeySigner},
        crypto::SigningScheme,
        registry::PushResponse,
    };

    use super::*;

    /// Generates a test CA certificate and a leaf code-signing certificate signed by that CA,
    /// returning `(ca_pem, leaf_cert_pem, leaf_cert_der, leaf_key_pem)`.
    pub(crate) fn generate_ca_and_leaf_cert(
        include_code_signing_eku: bool,
        include_san: bool,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>, String) {
        let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Edgehog Test Root CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_cert = ca_params.clone().self_signed(&ca_key).unwrap();
        let ca_issuer = Issuer::from_params(&ca_params, ca_key);

        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut leaf_params = CertificateParams::new(Vec::new()).unwrap();
        leaf_params
            .distinguished_name
            .push(DnType::CommonName, "Edgehog Image Signer");
        leaf_params.is_ca = IsCa::NoCa;
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        if include_code_signing_eku {
            leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::CodeSigning];
        }
        if include_san {
            leaf_params.subject_alt_names =
                vec![SanType::Rfc822Name("signer@edgehog.io".try_into().unwrap())];
        }

        let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_issuer).unwrap();

        (
            ca_cert.pem().into_bytes(),
            leaf_cert.pem().into_bytes(),
            leaf_cert.der().to_vec(),
            leaf_key.serialize_pem(),
        )
    }

    /// Builds a signed [`SignatureLayer`] for `(image_ref, manifest_digest)` using a freshly
    /// generated keypair of `scheme`, returning `(public_key_pem, public_key_der, layer)`.
    pub(crate) fn make_signed_layer(
        scheme: SigningScheme,
        image_ref: &str,
        manifest_digest: &str,
    ) -> (Vec<u8>, Vec<u8>, SignatureLayer) {
        let signer = scheme.create_signer().unwrap();
        let keypair = signer.to_sigstore_keypair().unwrap();
        let pub_pem = keypair.public_key_to_pem().unwrap().into_bytes();
        let pub_der = keypair.public_key_to_der().unwrap();

        let oci_ref: OciReference = image_ref.parse().unwrap();
        let mut layer = SignatureLayer::new_unsigned(&oci_ref, manifest_digest).unwrap();
        let pk_signer = PrivateKeySigner::new_with_signer(signer);
        assert!(pk_signer.add_constraint(&mut layer).unwrap());

        (pub_pem, pub_der, layer)
    }

    /// Builds a signed [`SignatureLayer`] signed by a PKCS#8 PEM private key (e.g. from `rcgen`).
    pub(crate) fn make_layer_signed_by_pem_key(
        private_key_pem: &str,
        image_ref: &str,
        manifest_digest: &str,
    ) -> SignatureLayer {
        let keypair =
            sigstore::crypto::signing_key::SigStoreKeyPair::from_pem(private_key_pem.as_bytes())
                .unwrap();
        let signer = keypair
            .to_sigstore_signer(&SigningScheme::ECDSA_P256_SHA256_ASN1)
            .unwrap();

        let oci_ref: OciReference = image_ref.parse().unwrap();
        let mut layer = SignatureLayer::new_unsigned(&oci_ref, manifest_digest).unwrap();
        let pk_signer = PrivateKeySigner::new_with_signer(signer);
        assert!(pk_signer.add_constraint(&mut layer).unwrap());

        layer
    }

    #[derive(Debug, Clone)]
    pub(crate) struct MockCosignEntry {
        pub(crate) digest: String,
        pub(crate) layers: Vec<SignatureLayer>,
    }

    /// Deterministic offline [`CosignClientProvider`] for unit tests.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct MockCosignProvider {
        entries: Arc<Mutex<BTreeMap<String, MockCosignEntry>>>,
        pub(crate) calls: Arc<Mutex<Vec<String>>>,
    }

    impl MockCosignProvider {
        pub(crate) fn insert(
            &self,
            key: impl Into<String>,
            digest: impl Into<String>,
            layers: Vec<SignatureLayer>,
        ) {
            self.entries.lock().unwrap().insert(
                key.into(),
                MockCosignEntry {
                    digest: digest.into(),
                    layers,
                },
            );
        }

        pub(crate) fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        pub(crate) fn make_client(&self) -> MockCosignClient {
            MockCosignClient {
                entries: Arc::clone(&self.entries),
                calls: Arc::clone(&self.calls),
            }
        }
    }

    pub(crate) struct MockCosignClient {
        entries: Arc<Mutex<BTreeMap<String, MockCosignEntry>>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl CosignCapabilities for MockCosignClient {
        async fn triangulate(
            &mut self,
            image: &OciReference,
            _auth: &Auth,
        ) -> sigstore::errors::Result<(OciReference, String)> {
            let key = image.whole();
            let guard = self.entries.lock().unwrap();
            let entry = guard
                .get(&key)
                .or_else(|| guard.get(image.repository()))
                .ok_or_else(|| SigstoreError::RegistryPullManifestError {
                    image: key.clone(),
                    error: "not found in mock registry".to_string(),
                })?;

            let sig_tag = format!("{}.sig", entry.digest.replace(':', "-"));
            let sig_ref = OciReference::with_tag(
                image.registry().to_string(),
                image.repository().to_string(),
                sig_tag,
            );

            Ok((sig_ref, entry.digest.clone()))
        }

        async fn trusted_signature_layers(
            &mut self,
            _auth: &Auth,
            source_image: &OciReference,
        ) -> sigstore::errors::Result<Vec<SignatureLayer>> {
            let whole = source_image.whole();
            self.calls.lock().unwrap().push(whole.clone());

            let guard = self.entries.lock().unwrap();
            if let Some(entry) = guard.get(&whole) {
                return Ok(entry.layers.clone());
            }

            if let Some(digest) = source_image.digest()
                && let Some(entry) = guard.values().find(|e| e.digest == digest)
            {
                return Ok(entry.layers.clone());
            }

            Ok(Vec::new())
        }

        async fn push_signature(
            &mut self,
            _annotations: Option<BTreeMap<String, String>>,
            _auth: &Auth,
            _target_reference: &OciReference,
            _signature_layers: Vec<SignatureLayer>,
        ) -> sigstore::errors::Result<PushResponse> {
            unreachable!("push_signature is unused in runtime verification")
        }
    }

    #[test]
    fn should_load_multi_cert_pem_truststore_and_initial_certs() {
        let (ca1_pem, leaf1_pem, leaf1_der, leaf1_key_pem) = generate_ca_and_leaf_cert(true, true);
        let (ca2_pem, _, _, _) = generate_ca_and_leaf_cert(true, true);
        let (_, leaf_no_eku_pem, leaf_no_eku_der, _) = generate_ca_and_leaf_cert(false, true);

        let ca1_der = pem::parse(&ca1_pem).unwrap().into_contents();
        let ca2_der = pem::parse(&ca2_pem).unwrap().into_contents();
        let ca1_id = Sha256Digest::hash(&ca1_der);
        let ca2_id = Sha256Digest::hash(&ca2_der);
        let leaf1_id = Sha256Digest::hash(&leaf1_der);
        let leaf_no_eku_id = Sha256Digest::hash(&leaf_no_eku_der);

        let mut bundle = ca1_pem.clone();
        bundle.push(b'\n');
        bundle.extend_from_slice(&ca2_pem);
        bundle.push(b'\n');
        bundle.extend_from_slice(&leaf1_pem);
        bundle.push(b'\n');
        bundle.extend_from_slice(&leaf_no_eku_pem);

        let ts = TrustStore::from_bundle_bytes(&bundle).unwrap();
        assert_eq!(ts.ca_certificates().len(), 2);
        assert_eq!(ts.initial_certificates().len(), 4);
        assert!(matches!(
            ts.initial_certificates().get(&ca1_id),
            Some(InitialCertificate::Ca)
        ));
        assert!(matches!(
            ts.initial_certificates().get(&ca2_id),
            Some(InitialCertificate::Ca)
        ));
        assert!(matches!(
            ts.initial_certificates().get(&leaf1_id),
            Some(InitialCertificate::Leaf(_))
        ));
        assert!(matches!(
            ts.initial_certificates().get(&leaf_no_eku_id),
            Some(InitialCertificate::Error)
        ));

        // Standalone leaf codeSigning certificate (without its CA) is trusted directly
        let standalone_ts = TrustStore::from_bundle_bytes(&leaf1_pem).unwrap();
        assert!(standalone_ts.ca_certificates().is_empty());
        let Some(InitialCertificate::Leaf(verifier)) =
            standalone_ts.initial_certificates().get(&leaf1_id)
        else {
            panic!("expected standalone leaf verifier");
        };
        let digest = "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let valid_layer =
            make_layer_signed_by_pem_key(&leaf1_key_pem, "quay.io/my-org/app:1.0", digest);
        assert!(verify_layers(verifier, std::slice::from_ref(&valid_layer)));

        // Raw DER certificate bytes are not accepted as a PEM bundle
        assert!(matches!(
            TrustStore::from_bundle_bytes(&ca1_der),
            Err(TrustStoreError::EmptyBundle)
        ));

        // Empty, malformed PEM, or non-certificate PEM blocks must fail
        assert!(matches!(
            TrustStore::from_bundle_bytes(b"   \n"),
            Err(TrustStoreError::EmptyBundle)
        ));
        assert!(matches!(
            TrustStore::from_bundle_bytes(
                b"-----BEGIN CERTIFICATE-----\n!!!not-base64!!!\n-----END CERTIFICATE-----"
            ),
            Err(TrustStoreError::InvalidPem(_))
        ));

        let (pub_pem, _, _) = make_signed_layer(
            SigningScheme::ECDSA_P256_SHA256_ASN1,
            "quay.io/my-org/app:1.0",
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        );
        assert!(matches!(
            TrustStore::from_bundle_bytes(&pub_pem),
            Err(TrustStoreError::UnsupportedPemTag(tag)) if tag == "PUBLIC KEY"
        ));
    }

    #[tokio::test]
    async fn should_load_truststore_from_file_and_fail_on_missing_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let bundle_path = dir.path().join("ca-bundle.pem");
        let missing_path = dir.path().join("does-not-exist.pem");

        let (ca_pem, leaf_pem, _, _) = generate_ca_and_leaf_cert(true, true);
        let mut bundle = ca_pem;
        bundle.push(b'\n');
        bundle.extend_from_slice(&leaf_pem);
        tokio::fs::write(&bundle_path, &bundle).await.unwrap();

        let ts = TrustStore::from_file(&bundle_path).await.unwrap();
        assert_eq!(ts.ca_certificates().len(), 1);
        assert_eq!(ts.initial_certificates().len(), 2);

        assert!(matches!(
            TrustStore::from_file(&missing_path).await,
            Err(TrustStoreError::ReadFile { .. })
        ));
    }

    #[test]
    fn should_reject_spki_public_keys_and_pem_certs_in_der_parser() {
        let (ca_pem, leaf_pem, _, _) = generate_ca_and_leaf_cert(true, true);
        let ca_der = pem::parse(&ca_pem).unwrap().into_contents();
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();

        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let (pub_pem, pub_der, _) = make_signed_layer(
            SigningScheme::ECDSA_P256_SHA256_ASN1,
            "quay.io/my-org/app:1.0",
            digest,
        );

        assert!(matches!(
            parse_der_certificate_verifier(&pub_pem, Some(&truststore)),
            Err(KeyParseError::InvalidKeyMaterial(_))
        ));
        assert!(matches!(
            parse_der_certificate_verifier(&pub_der, Some(&truststore)),
            Err(KeyParseError::InvalidKeyMaterial(_))
        ));
        assert!(matches!(
            parse_der_certificate_verifier(&leaf_pem, Some(&truststore)),
            Err(KeyParseError::InvalidKeyMaterial(_))
        ));
        assert!(matches!(
            parse_der_certificate_verifier(&ca_der, Some(&truststore)),
            Err(KeyParseError::InvalidKeyMaterial(_))
        ));
    }

    #[test]
    fn should_reject_certificates_when_truststore_is_missing_or_has_no_cas() {
        let (_ca_pem, leaf_pem, leaf_der, _leaf_key) = generate_ca_and_leaf_cert(true, true);
        let leaf_only_ts = TrustStore::from_bundle_bytes(&leaf_pem).unwrap();

        assert!(matches!(
            parse_der_certificate_verifier(&leaf_der, None),
            Err(KeyParseError::MissingTrustStore)
        ));
        assert!(matches!(
            parse_der_certificate_verifier(&leaf_der, Some(&leaf_only_ts)),
            Err(KeyParseError::MissingTrustStore)
        ));
    }

    #[test]
    fn should_verify_leaf_certificate_against_truststore_and_reject_invalid_certs() {
        let digest = "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let (ca1_pem, _leaf_pem, leaf_der, leaf_key_pem) = generate_ca_and_leaf_cert(true, true);
        let (ca2_pem, _, untrusted_leaf_der, _) = generate_ca_and_leaf_cert(true, true);
        let (ca_no_eku, _, leaf_no_eku_der, _) = generate_ca_and_leaf_cert(false, true);
        let (ca_no_san, _, leaf_no_san_der, _) = generate_ca_and_leaf_cert(true, false);

        // Multi-CA truststore containing ca1 (plus another root CA)
        let mut bundle = ca1_pem.clone();
        bundle.push(b'\n');
        let (extra_ca_pem, _, _, _) = generate_ca_and_leaf_cert(true, true);
        bundle.extend_from_slice(&extra_ca_pem);
        let truststore = TrustStore::from_bundle_bytes(&bundle).unwrap();

        let der_cert_verifier =
            parse_der_certificate_verifier(&leaf_der, Some(&truststore)).unwrap();

        let valid_layer =
            make_layer_signed_by_pem_key(&leaf_key_pem, "quay.io/my-org/app:1.0", digest);
        assert!(verify_layers(
            &der_cert_verifier,
            std::slice::from_ref(&valid_layer)
        ));

        // Cert signed by untrusted CA2 must fail against truststore
        assert!(matches!(
            parse_der_certificate_verifier(&untrusted_leaf_der, Some(&truststore)),
            Err(KeyParseError::InvalidKeyMaterial(_))
        ));
        // Confirm untrusted_leaf_der IS valid against its own CA2 truststore
        let ts2 = TrustStore::from_bundle_bytes(&ca2_pem).unwrap();
        assert!(parse_der_certificate_verifier(&untrusted_leaf_der, Some(&ts2)).is_ok());

        // Cert missing CodeSigning EKU or SAN must fail even against its own CA
        let ts_no_eku = TrustStore::from_bundle_bytes(&ca_no_eku).unwrap();
        assert!(parse_der_certificate_verifier(&leaf_no_eku_der, Some(&ts_no_eku)).is_err());

        let ts_no_san = TrustStore::from_bundle_bytes(&ca_no_san).unwrap();
        assert!(parse_der_certificate_verifier(&leaf_no_san_der, Some(&ts_no_san)).is_err());
    }

    #[test]
    fn should_identify_loopback_registries() {
        for loopback in [
            "localhost",
            "localhost:5000",
            "LOCALHOST:5000",
            "127.0.0.1",
            "127.0.0.1:5000",
            "127.0.0.2:5000",
            "[::1]:5000",
            "[::1]",
            "::1",
        ] {
            assert!(
                is_loopback_registry(loopback),
                "expected {loopback} to be loopback"
            );
        }

        for non_loopback in [
            "docker.io",
            "quay.io:443",
            "localhost.evil.com",
            "192.168.1.1:5000",
            "10.0.0.1:5000",
        ] {
            assert!(
                !is_loopback_registry(non_loopback),
                "expected {non_loopback} NOT to be loopback"
            );
        }
    }

    #[tokio::test]
    async fn should_verify_loopback_http_registry_with_basic_auth() {
        use base64::Engine as _;
        use httpmock::prelude::*;

        use crate::util::Sha256Digest;

        let server = MockServer::start_async().await;
        let addr = server.address();
        let registry = format!("{}:{}", addr.ip(), addr.port());
        let repo = "library/alpine";
        let image_ref = format!("{registry}/{repo}:latest");

        let (ca_pem, _, leaf_der, leaf_key_pem) = generate_ca_and_leaf_cert(true, true);
        let (other_ca_pem, _, other_leaf_der, _) = generate_ca_and_leaf_cert(true, true);
        let mut bundle = ca_pem;
        bundle.push(b'\n');
        bundle.extend_from_slice(&other_ca_pem);
        let truststore = TrustStore::from_bundle_bytes(&bundle).unwrap();
        let valid_verifier = parse_der_certificate_verifier(&leaf_der, Some(&truststore)).unwrap();
        let wrong_verifier =
            parse_der_certificate_verifier(&other_leaf_der, Some(&truststore)).unwrap();

        let target_manifest_digest =
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let sig_tag = format!("{}.sig", target_manifest_digest.replace(':', "-"));

        let layer = make_layer_signed_by_pem_key(&leaf_key_pem, &image_ref, target_manifest_digest);
        let layer_bytes = serde_json::to_vec(&layer.simple_signing).unwrap();
        let layer_digest = format!("sha256:{}", Sha256Digest::hash(&layer_bytes));
        let config_bytes = b"{}";
        let config_digest = format!("sha256:{}", Sha256Digest::hash(config_bytes));
        let signature_b64 = layer.signature.clone().unwrap();

        let sig_manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config_bytes.len(),
            },
            "layers": [
                {
                    "mediaType": "application/vnd.dev.cosign.simplesigning.v1+json",
                    "digest": layer_digest,
                    "size": layer_bytes.len(),
                    "annotations": {
                        "dev.cosignproject.cosign/signature": signature_b64,
                    }
                }
            ]
        });
        let sig_manifest_bytes = serde_json::to_vec(&sig_manifest).unwrap();
        let sig_manifest_digest = format!("sha256:{}", Sha256Digest::hash(&sig_manifest_bytes));

        let expected_auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("testuser:testpassword")
        );

        server
            .mock_async(|when, then| {
                when.method(GET).path("/v2/");
                then.status(401)
                    .header("WWW-Authenticate", r#"Basic realm="Registry Realm""#);
            })
            .await;

        server
            .mock_async(|when, then| {
                when.method(Method::HEAD)
                    .path(format!("/v2/{repo}/manifests/latest"))
                    .header("Authorization", &expected_auth);
                then.status(200)
                    .header("Docker-Content-Digest", target_manifest_digest);
            })
            .await;

        server
            .mock_async(|when, then| {
                when.method(Method::HEAD)
                    .path(format!("/v2/{repo}/manifests/{target_manifest_digest}"))
                    .header("Authorization", &expected_auth);
                then.status(200)
                    .header("Docker-Content-Digest", target_manifest_digest);
            })
            .await;

        server
            .mock_async(|when, then| {
                when.method(GET)
                    .path(format!("/v2/{repo}/manifests/{sig_tag}"))
                    .header("Authorization", &expected_auth);
                then.status(200)
                    .header("Content-Type", "application/vnd.oci.image.manifest.v1+json")
                    .header("Docker-Content-Digest", &sig_manifest_digest)
                    .body(&sig_manifest_bytes);
            })
            .await;

        server
            .mock_async(|when, then| {
                when.method(GET)
                    .path(format!("/v2/{repo}/blobs/{config_digest}"))
                    .header("Authorization", &expected_auth);
                then.status(200).body(config_bytes);
            })
            .await;

        server
            .mock_async(|when, then| {
                when.method(GET)
                    .path(format!("/v2/{repo}/blobs/{layer_digest}"))
                    .header("Authorization", &expected_auth);
                then.status(200).body(&layer_bytes);
            })
            .await;

        let creds = DockerCredentials {
            username: Some("testuser".to_string()),
            password: Some("testpassword".to_string()),
            ..Default::default()
        };

        let cosign = CosignVerifier::default();

        let digest = cosign
            .verify_for_pull(
                &image_ref,
                Some(creds.clone()),
                &valid_verifier,
                Some(&truststore),
            )
            .await
            .unwrap();
        assert_eq!(digest, target_manifest_digest);

        assert!(
            cosign
                .verify_manifest_digest(
                    &image_ref,
                    target_manifest_digest,
                    Some(creds.clone()),
                    &valid_verifier,
                    Some(&truststore)
                )
                .await
                .unwrap()
        );

        assert!(matches!(
            cosign
                .verify_for_pull(
                    &image_ref,
                    Some(creds.clone()),
                    &wrong_verifier,
                    Some(&truststore)
                )
                .await,
            Err(SignatureError::VerificationFailed { .. })
        ));

        assert!(
            !cosign
                .verify_manifest_digest(
                    &image_ref,
                    target_manifest_digest,
                    Some(creds),
                    &wrong_verifier,
                    Some(&truststore)
                )
                .await
                .unwrap()
        );
    }
}
