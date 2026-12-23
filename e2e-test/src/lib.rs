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

//! End-to-end test helpers and reusable fixtures for `edgehog-device-runtime`.

use std::future::Future;
use std::sync::Once;
use std::time::Duration;

use eyre::eyre;
use tracing::error;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub mod astarte;
pub mod env;
pub mod fixture;

pub use self::astarte::{AstarteClient, AstartePayload};
pub use self::env::{E2eEnv, generate_device_id};
pub use self::fixture::{RuntimeFixture, RuntimeFixtureBuilder};

static INIT: Once = Once::new();

/// Initializes process-wide error reporting, TLS crypto provider, and tracing for e2e tests.
///
/// Safe to call concurrently from multiple `#[tokio::test]` functions in the same test binary.
pub fn init() {
    INIT.call_once(|| {
        let _ = color_eyre::install();

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let _ = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_test_writer())
            .with(
                EnvFilter::builder()
                    .with_default_directive(LevelFilter::DEBUG.into())
                    .from_env_lossy(),
            )
            .try_init();
    });
}

/// Retries an async operation up to `times` attempts, waiting `period` between failures.
pub async fn retry<F, Fut, T>(times: usize, period: Duration, mut f: F) -> eyre::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = eyre::Result<T>>,
{
    if times == 0 {
        return Err(eyre!("retry attempts must be greater than zero"));
    }

    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // First tick completes immediately.
    interval.tick().await;

    let mut last_err = None;

    for i in 1..=times {
        match f().await {
            Ok(val) => return Ok(val),
            Err(err) => {
                error!(attempt = i, max_attempts = times, error = %err, "retry attempt failed");
                last_err = Some(err);

                if i < times {
                    interval.tick().await;
                }
            }
        }
    }

    match last_err {
        Some(err) => Err(err.wrap_err(format!("failed after {times} attempts"))),
        None => Err(eyre!("failed after {times} attempts")),
    }
}
