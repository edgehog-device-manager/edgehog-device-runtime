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

//! Shared utilities for container management.

use std::{
    fmt::{Debug, Display},
    str::FromStr,
};

use astarte_device_sdk::{
    AstarteData, astarte_device_error::Error as AstarteSdkError, types::TypeError,
};
use tracing::error;

/// 32-byte SHA-256 digest formatted and parsed as a 64-character lowercase hexadecimal string.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Computes the SHA-256 digest of `data`.
    #[must_use]
    pub fn hash(data: impl AsRef<[u8]>) -> Self {
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data.as_ref());
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(digest.as_ref());

        Self(bytes)
    }

    /// Returns the raw 32-byte SHA-256 digest.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Debug for Sha256Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Sha256Digest({self})")
    }
}

impl Display for Sha256Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }

        Ok(())
    }
}

/// Error returned when parsing a [`Sha256Digest`] from a hex string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, displaydoc::Display)]
pub enum Sha256DigestError {
    /// expected a 64-character lowercase hex SHA-256 digest
    InvalidHex,
}

impl FromStr for Sha256Digest {
    type Err = Sha256DigestError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 64 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Sha256DigestError::InvalidHex);
        }

        let mut bytes = [0u8; 32];
        hex::decode_to_slice(s, &mut bytes).map_err(|_| Sha256DigestError::InvalidHex)?;

        Ok(Self(bytes))
    }
}

impl TryFrom<&str> for Sha256Digest {
    type Error = Sha256DigestError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl TryFrom<AstarteData> for Sha256Digest {
    type Error = AstarteSdkError<TypeError>;

    fn try_from(value: AstarteData) -> Result<Self, Self::Error> {
        let value = String::try_from(value)?;

        Self::from_str(&value).map_err(|err| {
            error!(%err, value, "couldn't parse sha256 digest value");

            AstarteSdkError::with(TypeError::Conversion, "couldn't parse sha256 digest value")
                .set_ctx(value)
        })
    }
}

impl From<Sha256Digest> for AstarteData {
    fn from(value: Sha256Digest) -> Self {
        AstarteData::String(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn should_hash_format_and_parse_sha256_digest() {
        let digest = Sha256Digest::hash(b"quay.io/my-org");
        // Copy semantics check
        let copied = digest;
        assert_eq!(digest, copied);

        let hex_str = digest.to_string();
        assert_eq!(hex_str.len(), 64);
        assert!(
            hex_str
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );

        let parsed = Sha256Digest::from_str(&hex_str).unwrap();
        assert_eq!(parsed, digest);

        // Uppercase hex, wrong length, and non-hex characters must be rejected
        assert!(Sha256Digest::from_str(&hex_str.to_ascii_uppercase()).is_err());
        assert!(Sha256Digest::from_str(&hex_str[..63]).is_err());
        assert!(Sha256Digest::from_str(&format!("{}g", &hex_str[..63])).is_err());
    }
}
