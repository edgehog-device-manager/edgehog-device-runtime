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

//! Environment configuration and binary resolution for e2e tests.

use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use eyre::{Context, bail, eyre};
use url::Url;
use uuid::Uuid;

/// Configuration parsed from `E2E_*` environment variables.
#[derive(Debug, Clone)]
pub struct E2eEnv {
    /// Astarte API base URL.
    pub api_url: Url,
    /// Astarte realm name.
    pub realm: String,
    /// Token with access to the Astarte AppEngine APIs.
    pub token: String,
    /// Device pairing token for registering new devices.
    pub pairing_token: Option<String>,
    /// Pre-registered device credentials secret.
    pub credentials_secret: Option<String>,
    /// Optional explicit Astarte device ID override.
    pub device_id: Option<String>,
    /// Ignore TLS certificate errors when talking to Astarte.
    pub ignore_ssl: bool,
    /// Path to the pre-built `edgehog-device-runtime` binary.
    pub runtime_bin: PathBuf,
}

impl E2eEnv {
    /// Loads e2e configuration from process environment variables.
    pub fn from_env() -> eyre::Result<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Loads e2e configuration using a custom environment lookup function.
    pub fn from_lookup<F>(lookup: F) -> eyre::Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let api_url_raw = required_var(&lookup, "E2E_API_URL")?;
        let api_url = Url::parse(&api_url_raw)
            .wrap_err_with(|| format!("invalid E2E_API_URL: {api_url_raw}"))?;

        let realm = required_var(&lookup, "E2E_REALM")?;
        let token = required_var(&lookup, "E2E_TOKEN")?;

        let pairing_token = optional_var(&lookup, "E2E_PAIRING_TOKEN");
        let credentials_secret = optional_var(&lookup, "E2E_CREDENTIALS_SECRET");
        if pairing_token.is_none() && credentials_secret.is_none() {
            bail!("either E2E_PAIRING_TOKEN or E2E_CREDENTIALS_SECRET must be set");
        }

        let device_id = optional_var(&lookup, "E2E_DEVICE_ID");
        let ignore_ssl = parse_bool_var(&lookup, "E2E_IGNORE_SSL")?.unwrap_or(false);

        let runtime_bin = resolve_runtime_bin(&lookup)?;

        Ok(Self {
            api_url,
            realm,
            token,
            pairing_token,
            credentials_secret,
            device_id,
            ignore_ssl,
            runtime_bin,
        })
    }

    /// Computes the Astarte pairing URL from `api_url`.
    pub fn pairing_url(&self) -> eyre::Result<Url> {
        let mut url = self.api_url.clone();

        url.path_segments_mut()
            .map_err(|()| eyre!("couldn't get path segments for pairing url"))?
            .push("pairing");

        Ok(url)
    }
}

/// Generates a random 128-bit Astarte device ID encoded as URL-safe base64 without padding.
pub fn generate_device_id() -> String {
    URL_SAFE_NO_PAD.encode(Uuid::new_v4().as_bytes())
}

fn required_var<F>(lookup: &F, key: &str) -> eyre::Result<String>
where
    F: Fn(&str) -> Option<String>,
{
    optional_var(lookup, key).ok_or_else(|| eyre!("missing required environment variable {key}"))
}

fn optional_var<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key).filter(|v| !v.is_empty())
}

fn parse_bool_var<F>(lookup: &F, key: &str) -> eyre::Result<Option<bool>>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = optional_var(lookup, key) else {
        return Ok(None);
    };

    match raw.to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(Some(true)),
        "false" | "0" => Ok(Some(false)),
        _ => bail!("invalid boolean value for {key}: {raw}"),
    }
}

fn resolve_runtime_bin<F>(lookup: &F) -> eyre::Result<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let bin_path = if let Some(path) = optional_var(lookup, "E2E_RUNTIME_BIN") {
        PathBuf::from(path)
    } else {
        let target_dir = optional_var(lookup, "CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../target"));

        target_dir.join("debug").join(format!(
            "edgehog-device-runtime{}",
            std::env::consts::EXE_SUFFIX
        ))
    };

    if !bin_path.is_file() {
        bail!(
            "pre-built edgehog-device-runtime binary not found at {}; \
             build it with `cargo build --bin edgehog-device-runtime` or set E2E_RUNTIME_BIN",
            bin_path.display()
        );
    }

    Ok(bin_path)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use pretty_assertions::assert_eq;
    use tempfile::NamedTempFile;

    use super::*;

    fn base_env(bin_path: &Path) -> HashMap<&'static str, String> {
        HashMap::from([
            ("E2E_API_URL", "https://api.astarte.example.com".to_string()),
            ("E2E_REALM", "test".to_string()),
            ("E2E_TOKEN", "api-token".to_string()),
            ("E2E_PAIRING_TOKEN", "pairing-token".to_string()),
            ("E2E_RUNTIME_BIN", bin_path.display().to_string()),
        ])
    }

    #[test]
    fn generates_valid_device_id() {
        let id = generate_device_id();
        let decoded = URL_SAFE_NO_PAD.decode(&id).unwrap();
        assert_eq!(id.len(), 22);
        assert_eq!(decoded.len(), 16);
    }

    #[test]
    fn builds_pairing_url() {
        let bin = NamedTempFile::new().unwrap();
        let vars = base_env(bin.path());
        let env = E2eEnv::from_lookup(|k| vars.get(k).cloned()).unwrap();

        assert_eq!(
            env.pairing_url().unwrap().as_str(),
            "https://api.astarte.example.com/pairing"
        );
    }

    #[test]
    fn parses_optional_fields() {
        let bin = NamedTempFile::new().unwrap();
        let mut vars = base_env(bin.path());
        vars.insert("E2E_IGNORE_SSL", "true".to_string());
        vars.insert("E2E_DEVICE_ID", "my-device".to_string());

        let env = E2eEnv::from_lookup(|k| vars.get(k).cloned()).unwrap();
        assert!(env.ignore_ssl);
        assert_eq!(env.device_id.as_deref(), Some("my-device"));
    }

    #[test]
    fn fails_when_credentials_missing() {
        let bin = NamedTempFile::new().unwrap();
        let mut vars = base_env(bin.path());
        vars.remove("E2E_PAIRING_TOKEN");

        let err = E2eEnv::from_lookup(|k| vars.get(k).cloned()).unwrap_err();
        assert!(err.to_string().contains("E2E_PAIRING_TOKEN"));
    }

    #[test]
    fn fails_when_runtime_binary_missing() {
        let missing = PathBuf::from("/nonexistent/path/to/edgehog-device-runtime");
        let vars = base_env(&missing);

        let err = E2eEnv::from_lookup(|k| vars.get(k).cloned()).unwrap_err();
        assert!(
            err.to_string()
                .contains("pre-built edgehog-device-runtime binary not found")
        );
    }
}
