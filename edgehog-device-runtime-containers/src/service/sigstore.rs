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

use std::fmt::Debug;
use std::path::{Path, PathBuf};

use bollard::auth::DockerCredentials;
use sigstore::{
    cosign::{
        ClientBuilder, CosignCapabilities, SignatureLayer,
        verification_constraint::{CertificateVerifier, VerificationConstraint},
    },
    errors::SigstoreError,
    registry::{Auth, Certificate as RegistryCertificate, CertificateEncoding, OciReference},
};
use tracing::{debug, warn};
use x509_cert::{Certificate as X509Certificate, der::Decode as _};

use crate::docker::image::RegistryAuthError;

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
    /// container truststore bundle cannot be empty
    EmptyBundle,
    /// invalid PEM encoding in container truststore bundle
    InvalidPem(#[from] pem::PemError),
    /// unexpected PEM block `{0}` in container truststore bundle, expected `CERTIFICATE`
    UnsupportedPemTag(String),
    /// invalid DER X.509 certificate in container truststore bundle: {0}
    InvalidCertificate(String),
}

/// Collection of trusted CA certificates loaded from `[containers] truststore` and passed to
/// Sigstore's [`CertificateVerifier`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustStore {
    certs: Vec<RegistryCertificate>,
}

impl TrustStore {
    /// Parses a PEM multi-certificate bundle (or a single DER-encoded X.509 certificate) into a
    /// [`TrustStore`].
    pub fn from_bundle_bytes(bytes: &[u8]) -> Result<Self, TrustStoreError> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Err(TrustStoreError::EmptyBundle);
        }

        match pem::parse_many(bytes) {
            Ok(pems) if !pems.is_empty() => {
                let mut certs = Vec::with_capacity(pems.len());

                for block in pems {
                    if block.tag() != "CERTIFICATE" {
                        return Err(TrustStoreError::UnsupportedPemTag(block.tag().to_string()));
                    }

                    X509Certificate::from_der(block.contents())
                        .map_err(|err| TrustStoreError::InvalidCertificate(err.to_string()))?;

                    certs.push(RegistryCertificate {
                        encoding: CertificateEncoding::Der,
                        data: block.into_contents(),
                    });
                }

                Ok(Self { certs })
            }
            Ok(_) if bytes.windows(5).any(|w| w == b"-----") => {
                // Trigger exact PEM error for malformed PEM armor
                let Err(err) = pem::parse(bytes) else {
                    return Err(TrustStoreError::EmptyBundle);
                };
                Err(TrustStoreError::InvalidPem(err))
            }
            Err(err) if bytes.windows(5).any(|w| w == b"-----") => {
                Err(TrustStoreError::InvalidPem(err))
            }
            _ => {
                X509Certificate::from_der(bytes)
                    .map_err(|err| TrustStoreError::InvalidCertificate(err.to_string()))?;

                Ok(Self {
                    certs: vec![RegistryCertificate {
                        encoding: CertificateEncoding::Der,
                        data: bytes.to_vec(),
                    }],
                })
            }
        }
    }

    /// Reads and parses a [`TrustStore`] certificate bundle from `path`.
    pub async fn from_file(path: &Path) -> Result<Self, TrustStoreError> {
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|source| TrustStoreError::ReadFile {
                path: path.to_path_buf(),
                source,
            })?;

        Self::from_bundle_bytes(&bytes)
    }

    /// Returns the parsed certificates in DER form for [`CertificateVerifier`].
    #[must_use]
    pub(crate) fn certificates(&self) -> &[RegistryCertificate] {
        &self.certs
    }
}

/// Error returned when parsing an X.509 signing certificate.
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum KeyParseError {
    /// cannot verify X.509 certificate without a configured container truststore
    MissingTrustStore,
    /// expected a single PEM block in certificate data, got {0}
    MultiplePemBlocks(usize),
    /// unexpected PEM block `{0}` in certificate data, expected `CERTIFICATE`
    UnsupportedPemTag(String),
    /// invalid X.509 signing certificate material
    InvalidKeyMaterial(#[source] Box<SigstoreError>),
}

impl From<SigstoreError> for KeyParseError {
    fn from(value: SigstoreError) -> Self {
        Self::InvalidKeyMaterial(Box::new(value))
    }
}

/// Parses PEM or DER X.509 certificate `bytes` into a Sigstore [`CertificateVerifier`]
/// (`require_rekor_bundle = false`), verifying the certificate chain against `truststore`.
///
/// Returns [`KeyParseError::MissingTrustStore`] if `truststore` is `None`.
pub(crate) fn parse_certificate_verifier(
    bytes: &[u8],
    truststore: Option<&TrustStore>,
) -> Result<CertificateVerifier, KeyParseError> {
    let ts = truststore.ok_or(KeyParseError::MissingTrustStore)?;

    match pem::parse_many(bytes) {
        Ok(mut pems) if pems.len() == 1 => {
            let parsed = pems.pop().expect("checked len == 1");
            if parsed.tag() != "CERTIFICATE" {
                return Err(KeyParseError::UnsupportedPemTag(parsed.tag().to_string()));
            }

            Ok(CertificateVerifier::from_der(
                parsed.contents(),
                false,
                Some(ts.certificates()),
            )?)
        }
        Ok(pems) if pems.len() > 1 => Err(KeyParseError::MultiplePemBlocks(pems.len())),
        _ if bytes.starts_with(b"-----") => {
            let _ = pem::parse(bytes).map_err(SigstoreError::from)?;
            Err(KeyParseError::from(SigstoreError::CertificateParsingError(
                "empty PEM certificate".to_string(),
            )))
        }
        _ => Ok(CertificateVerifier::from_der(
            bytes,
            false,
            Some(ts.certificates()),
        )?),
    }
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
                let client = ClientBuilder::default()
                    .build()
                    .map_err(|err| SignatureError::BuildClient(Box::new(err)))?;
                triangulate_and_verify(client, &oci_ref, &auth, reference, verifier).await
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
                let client = ClientBuilder::default()
                    .build()
                    .map_err(|err| SignatureError::BuildClient(Box::new(err)))?;
                verify_pinned_layers(client, &pinned_ref, &auth, verifier).await
            }
            #[cfg(test)]
            CosignBackend::Mock(provider) => {
                let client = provider.make_client();
                verify_pinned_layers(client, &pinned_ref, &auth, verifier).await
            }
        }
    }
}

async fn triangulate_and_verify<C: CosignCapabilities + Send>(
    mut client: C,
    oci_ref: &OciReference,
    auth: &Auth,
    reference: &str,
    verifier: &CertificateVerifier,
) -> Result<String, SignatureError> {
    let (_sig_image, source_digest) =
        client.triangulate(oci_ref, auth).await.map_err(|source| {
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
    fn should_load_multi_cert_pem_and_der_truststore() {
        let (ca1_pem, _, _, _) = generate_ca_and_leaf_cert(true, true);
        let (ca2_pem, _, _, _) = generate_ca_and_leaf_cert(true, true);

        let mut bundle = ca1_pem.clone();
        bundle.push(b'\n');
        bundle.extend_from_slice(&ca2_pem);

        let ts = TrustStore::from_bundle_bytes(&bundle).unwrap();
        assert_eq!(ts.certificates().len(), 2);

        // Single DER certificate is also accepted
        let ca1_der = pem::parse(&ca1_pem).unwrap().into_contents();
        let der_ts = TrustStore::from_bundle_bytes(&ca1_der).unwrap();
        assert_eq!(der_ts.certificates().len(), 1);

        // Empty or non-certificate PEM blocks must fail
        assert!(matches!(
            TrustStore::from_bundle_bytes(b"   \n"),
            Err(TrustStoreError::EmptyBundle)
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

        let (ca_pem, _, _, _) = generate_ca_and_leaf_cert(true, true);
        tokio::fs::write(&bundle_path, &ca_pem).await.unwrap();

        let ts = TrustStore::from_file(&bundle_path).await.unwrap();
        assert_eq!(ts.certificates().len(), 1);

        assert!(matches!(
            TrustStore::from_file(&missing_path).await,
            Err(TrustStoreError::ReadFile { .. })
        ));
    }

    #[test]
    fn should_reject_spki_public_keys() {
        let (ca_pem, _, _, _) = generate_ca_and_leaf_cert(true, true);
        let truststore = TrustStore::from_bundle_bytes(&ca_pem).unwrap();

        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let (pub_pem, pub_der, _) = make_signed_layer(
            SigningScheme::ECDSA_P256_SHA256_ASN1,
            "quay.io/my-org/app:1.0",
            digest,
        );

        assert!(matches!(
            parse_certificate_verifier(&pub_pem, Some(&truststore)),
            Err(KeyParseError::UnsupportedPemTag(tag)) if tag == "PUBLIC KEY"
        ));
        assert!(matches!(
            parse_certificate_verifier(&pub_der, Some(&truststore)),
            Err(KeyParseError::InvalidKeyMaterial(_))
        ));
    }

    #[test]
    fn should_reject_certificates_when_truststore_is_missing() {
        let (_ca_pem, leaf_pem, leaf_der, _leaf_key) = generate_ca_and_leaf_cert(true, true);

        assert!(matches!(
            parse_certificate_verifier(&leaf_pem, None),
            Err(KeyParseError::MissingTrustStore)
        ));
        assert!(matches!(
            parse_certificate_verifier(&leaf_der, None),
            Err(KeyParseError::MissingTrustStore)
        ));
    }

    #[test]
    fn should_verify_leaf_certificate_against_truststore_and_reject_invalid_certs() {
        let digest = "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let (ca1_pem, leaf_pem, leaf_der, leaf_key_pem) = generate_ca_and_leaf_cert(true, true);
        let (ca2_pem, untrusted_leaf_pem, _, _) = generate_ca_and_leaf_cert(true, true);
        let (ca_no_eku, leaf_no_eku_pem, _, _) = generate_ca_and_leaf_cert(false, true);
        let (ca_no_san, leaf_no_san_pem, _, _) = generate_ca_and_leaf_cert(true, false);

        // Multi-CA truststore containing ca1 (plus another root CA)
        let mut bundle = ca1_pem.clone();
        bundle.push(b'\n');
        let (extra_ca_pem, _, _, _) = generate_ca_and_leaf_cert(true, true);
        bundle.extend_from_slice(&extra_ca_pem);
        let truststore = TrustStore::from_bundle_bytes(&bundle).unwrap();

        let pem_cert_verifier = parse_certificate_verifier(&leaf_pem, Some(&truststore)).unwrap();
        let der_cert_verifier = parse_certificate_verifier(&leaf_der, Some(&truststore)).unwrap();

        let valid_layer =
            make_layer_signed_by_pem_key(&leaf_key_pem, "quay.io/my-org/app:1.0", digest);
        assert!(verify_layers(
            &pem_cert_verifier,
            std::slice::from_ref(&valid_layer)
        ));
        assert!(verify_layers(
            &der_cert_verifier,
            std::slice::from_ref(&valid_layer)
        ));

        // Cert signed by untrusted CA2 must fail against truststore
        assert!(matches!(
            parse_certificate_verifier(&untrusted_leaf_pem, Some(&truststore)),
            Err(KeyParseError::InvalidKeyMaterial(_))
        ));
        // Confirm untrusted_leaf_pem IS valid against its own CA2 truststore
        let ts2 = TrustStore::from_bundle_bytes(&ca2_pem).unwrap();
        assert!(parse_certificate_verifier(&untrusted_leaf_pem, Some(&ts2)).is_ok());

        // Cert missing CodeSigning EKU or SAN must fail even against its own CA
        let ts_no_eku = TrustStore::from_bundle_bytes(&ca_no_eku).unwrap();
        assert!(parse_certificate_verifier(&leaf_no_eku_pem, Some(&ts_no_eku)).is_err());

        let ts_no_san = TrustStore::from_bundle_bytes(&ca_no_san).unwrap();
        assert!(parse_certificate_verifier(&leaf_no_san_pem, Some(&ts_no_san)).is_err());
    }
}
