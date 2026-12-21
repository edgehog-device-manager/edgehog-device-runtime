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

use super::PolicyError;

const DEFAULT_DOCKER_DOMAIN: &str = "docker.io";
const LEGACY_DOCKER_DOMAIN: &str = "index.docker.io";
const OFFICIAL_LIBRARY_NAMESPACE: &str = "library";

/// Normalizes and validates a policy repository scope (e.g. `docker.io`, `quay.io/my-org`,
/// `registry.example.com:5000/team/app`) for prefix matching.
pub(crate) fn normalize_policy_scope(scope: &str) -> Result<String, PolicyError> {
    let without_trailing = scope.trim().trim_end_matches('/');
    if without_trailing.is_empty() {
        return Err(PolicyError::EmptyRepository);
    }

    // Reject leading/trailing whitespace on non-empty scopes so raw hash matches canonical syntax,
    // as well as schemes, leading slashes, double slashes, digests, and internal whitespace.
    let trimmed = scope.trim_end_matches('/');
    if trimmed != without_trailing
        || trimmed.starts_with('/')
        || trimmed.contains("//")
        || trimmed.contains("://")
        || trimmed.contains('@')
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(PolicyError::InvalidRepository(scope.to_string()));
    }

    // Validate host[:port] and ensure no `:tag` appears in repository path components.
    match trimmed.split_once('/') {
        Some((host_part, repo_part)) => {
            if !is_valid_host_or_namespace(host_part) || repo_part.contains(':') {
                return Err(PolicyError::InvalidRepository(scope.to_string()));
            }
        }
        None => {
            if !is_valid_registry_domain(trimmed) {
                return Err(PolicyError::InvalidRepository(scope.to_string()));
            }
        }
    }

    if trimmed == LEGACY_DOCKER_DOMAIN {
        Ok(DEFAULT_DOCKER_DOMAIN.to_string())
    } else if let Some(rest) = trimmed.strip_prefix("index.docker.io/") {
        Ok(format!("{DEFAULT_DOCKER_DOMAIN}/{rest}"))
    } else {
        Ok(trimmed.to_string())
    }
}

fn is_valid_host_or_namespace(part: &str) -> bool {
    if part.is_empty() {
        return false;
    }

    match part.split_once(':') {
        None => true,
        Some((host, port)) => !host.is_empty() && u16::from_str(port).is_ok(),
    }
}

fn is_valid_registry_domain(domain: &str) -> bool {
    match domain.split_once(':') {
        Some((host, port)) => !host.is_empty() && u16::from_str(port).is_ok(),
        None => domain == "localhost" || domain.contains('.'),
    }
}

/// Normalizes and canonicalizes a Docker/OCI image reference into `<domain>/<repository>`
/// following `github.com/distribution/reference/normalize.go` (`splitDockerDomain`),
/// stripping any `:tag` and `@digest` suffixes.
pub(crate) fn normalize_image_reference(reference: &str) -> String {
    let reference = reference.trim();

    // 1. Strip @digest if present
    let without_digest = reference
        .split_once('@')
        .map_or(reference, |(before_digest, _)| before_digest);

    // 2. Strip :tag from the final path component only (preserving host:port)
    let without_tag = match without_digest.rfind('/') {
        Some(slash_idx) => match without_digest[slash_idx + 1..].split_once(':') {
            Some((repo_leaf, _tag)) => &without_digest[..slash_idx + 1 + repo_leaf.len()],
            None => without_digest,
        },
        None => without_digest
            .split_once(':')
            .map_or(without_digest, |(repo_name, _tag)| repo_name),
    };

    // 3. Split domain and remainder following distribution/reference splitDockerDomain
    let (mut domain, remainder) = match without_tag.split_once('/') {
        None => (DEFAULT_DOCKER_DOMAIN, without_tag),
        Some((first, _rest))
            if !first.contains(['.', ':'])
                && first != "localhost"
                && !first.chars().any(|c| c.is_ascii_uppercase()) =>
        {
            (DEFAULT_DOCKER_DOMAIN, without_tag)
        }
        Some((first, rest)) => (first, rest),
    };

    if domain == LEGACY_DOCKER_DOMAIN {
        domain = DEFAULT_DOCKER_DOMAIN;
    }

    if domain == DEFAULT_DOCKER_DOMAIN && !remainder.contains('/') {
        format!("{domain}/{OFFICIAL_LIBRARY_NAMESPACE}/{remainder}")
    } else {
        format!("{domain}/{remainder}")
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("postgres:15", "docker.io/library/postgres")]
    #[case("alpine", "docker.io/library/alpine")]
    #[case("docker.io/alpine:3.18", "docker.io/library/alpine")]
    #[case(
        "docker.io/library/nginx:stable-alpine-slim",
        "docker.io/library/nginx"
    )]
    #[case("index.docker.io/alpine:latest", "docker.io/library/alpine")]
    #[case("index.docker.io/myorg/myapp:1.0", "docker.io/myorg/myapp")]
    #[case("myorg/myapp:v1", "docker.io/myorg/myapp")]
    #[case("localhost/myapp:v1", "localhost/myapp")]
    #[case("localhost:5000/team/app:1.0", "localhost:5000/team/app")]
    #[case(
        "registry.example.com:5000/team/app",
        "registry.example.com:5000/team/app"
    )]
    #[case(
        "registry.example.com:5000/team/app:1.2.3@sha256:0123456789abcdef",
        "registry.example.com:5000/team/app"
    )]
    #[case("quay.io/my-org/app@sha256:0123456789abcdef", "quay.io/my-org/app")]
    fn should_normalize_image_reference(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(normalize_image_reference(input), expected);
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
