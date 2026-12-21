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

//! Normalization and validation of container image references and policy repository scopes.

use std::str::FromStr;

use sigstore::registry::OciReference;

use super::PolicyError;

const DEFAULT_DOCKER_DOMAIN: &str = "docker.io";
const LEGACY_DOCKER_DOMAIN: &str = "index.docker.io";

/// Normalizes and validates a policy repository scope (e.g. `docker.io`, `quay.io/my-org`,
/// `registry.example.com:5000/team/app`) for prefix matching.
pub(crate) fn normalize_policy_scope(scope: &str) -> Result<String, PolicyError> {
    let without_trailing = scope.trim().trim_end_matches('/');
    if without_trailing.is_empty() {
        return Err(PolicyError::EmptyRepository);
    }

    // Reject leading/trailing whitespace on non-empty scopes so raw hash matches canonical syntax,
    // as well as schemes, leading slashes, double slashes, digests, uppercase characters, and
    // internal whitespace.
    let trimmed = scope.trim_end_matches('/');
    if trimmed != without_trailing
        || trimmed.starts_with('/')
        || trimmed.contains("//")
        || trimmed.contains("://")
        || trimmed.contains('@')
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_uppercase())
    {
        return Err(PolicyError::InvalidRepository(scope.to_string()));
    }

    // Validate host[:port], ensure no `:tag` appears in repository path components, and verify
    // OCI reference syntax without letting Docker Hub shorthand rewrite `my-org` to `library/`.
    let probe = match trimmed.split_once('/') {
        Some((host_part, repo_part)) => {
            if !is_valid_registry_domain(host_part) || repo_part.contains(':') {
                return Err(PolicyError::InvalidRepository(scope.to_string()));
            }
            format!("{trimmed}/repo:latest")
        }
        None => {
            if !is_valid_registry_domain(trimmed) {
                return Err(PolicyError::InvalidRepository(scope.to_string()));
            }
            format!("{trimmed}/org/repo:latest")
        }
    };

    if OciReference::from_str(&probe).is_err() {
        return Err(PolicyError::InvalidRepository(scope.to_string()));
    }

    if trimmed == LEGACY_DOCKER_DOMAIN {
        Ok(DEFAULT_DOCKER_DOMAIN.to_string())
    } else if let Some(rest) = trimmed.strip_prefix("index.docker.io/") {
        Ok(format!("{DEFAULT_DOCKER_DOMAIN}/{rest}"))
    } else {
        Ok(trimmed.to_string())
    }
}

fn is_valid_registry_domain(domain: &str) -> bool {
    match domain.split_once(':') {
        Some((host, port)) => !host.is_empty() && u16::from_str(port).is_ok(),
        None => domain == "localhost" || domain.contains('.'),
    }
}

/// Normalizes and canonicalizes a Docker/OCI image reference into `<domain>/<repository>`
/// using [`OciReference`], stripping any `:tag` and `@digest` suffixes.
///
/// Returns `None` if `reference` is not a valid OCI image reference.
pub(crate) fn normalize_image_reference(reference: &str) -> Option<String> {
    let parsed = OciReference::from_str(reference.trim()).ok()?;
    Some(format!("{}/{}", parsed.registry(), parsed.repository()))
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("postgres:15", Some("docker.io/library/postgres"))]
    #[case("alpine", Some("docker.io/library/alpine"))]
    #[case("docker.io/alpine:3.18", Some("docker.io/library/alpine"))]
    #[case(
        "docker.io/library/nginx:stable-alpine-slim",
        Some("docker.io/library/nginx")
    )]
    #[case("index.docker.io/alpine:latest", Some("docker.io/library/alpine"))]
    #[case("index.docker.io/myorg/myapp:1.0", Some("docker.io/myorg/myapp"))]
    #[case("myorg/myapp:v1", Some("docker.io/myorg/myapp"))]
    #[case("localhost/myapp:v1", Some("localhost/myapp"))]
    #[case("localhost:5000/team/app:1.0", Some("localhost:5000/team/app"))]
    #[case(
        "registry.example.com:5000/team/app",
        Some("registry.example.com:5000/team/app")
    )]
    #[case(
        "registry.example.com:5000/team/app:1.2.3@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        Some("registry.example.com:5000/team/app")
    )]
    #[case(
        "quay.io/my-org/app@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        Some("quay.io/my-org/app")
    )]
    #[case("quay.io/my-org/app@sha256:short", None)]
    #[case("", None)]
    fn should_normalize_image_reference(#[case] input: &str, #[case] expected: Option<&str>) {
        assert_eq!(normalize_image_reference(input).as_deref(), expected);
    }

    #[rstest]
    #[case("")]
    #[case("   /")]
    fn should_reject_empty_repository_scope(#[case] scope: &str) {
        assert!(matches!(
            normalize_policy_scope(scope),
            Err(PolicyError::EmptyRepository)
        ));
    }

    #[rstest]
    #[case("quay.io/my-org/app:latest")]
    #[case("quay.io/my-org/app:15")]
    #[case("quay.io/my-org/app@sha256:0123456789abcdef")]
    #[case("https://quay.io/my-org")]
    #[case("/quay.io/my-org")]
    #[case("quay.io//my-org")]
    #[case("quay.io/my org")]
    #[case("alpine:latest")]
    #[case("postgres")]
    #[case(" docker.io")]
    #[case("  quay.io/my-org")]
    #[case("quay.io/my-org  ")]
    #[case("myorg")]
    #[case(":5000/myorg")]
    #[case("localhost:99999/myorg")]
    #[case("Quay.io/My-Org")]
    #[case("quay.io/My-Org")]
    #[case("quay.io/my-org/..")]
    #[case("myorg/myapp")]
    fn should_reject_malformed_repository_scopes(#[case] scope: &str) {
        assert!(matches!(
            normalize_policy_scope(scope),
            Err(PolicyError::InvalidRepository(_))
        ));
    }

    #[rstest]
    #[case("docker.io", "docker.io")]
    #[case("index.docker.io", "docker.io")]
    #[case("index.docker.io/my-org", "docker.io/my-org")]
    #[case("quay.io/my-org/", "quay.io/my-org")]
    #[case("localhost", "localhost")]
    #[case("localhost:5000", "localhost:5000")]
    #[case("localhost:5000/team/app", "localhost:5000/team/app")]
    #[case(
        "registry.example.com:5000/team/app",
        "registry.example.com:5000/team/app"
    )]
    fn should_normalize_valid_repository_scopes(#[case] scope: &str, #[case] expected: &str) {
        assert_eq!(normalize_policy_scope(scope).unwrap(), expected);
    }
}
