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

//! End-to-end tests verifying initial telemetry properties sent by `edgehog-device-runtime`.

use e2e_test::RuntimeFixture;
use edgehog::telemetry::status::hardware_info::HardwareInfo;
use edgehog::telemetry::status::os_release::{OsInfo, OsRelease};
use edgehog::telemetry::status::runtime_info::{RUNTIME_INFO, RuntimeInfo};
use eyre::OptionExt;
use pretty_assertions::assert_eq;

#[tokio::test]
#[ignore = "requires an Astarte cluster"]
async fn os_info() -> eyre::Result<()> {
    let mut fixture = RuntimeFixture::start().await?;

    let local = OsRelease::read().await.os_info;
    let expected_name = local.os_name.clone().ok_or_eyre("missing local osName")?;
    let expected_version = local
        .os_version
        .clone()
        .ok_or_eyre("missing local osVersion")?;

    let astarte_info = fixture
        .wait_for_interface_data("io.edgehog.devicemanager.OSInfo", |info: &OsInfo| {
            info.os_name.is_some() && info.os_version.is_some()
        })
        .await?;

    let astarte_name = astarte_info
        .os_name
        .ok_or_eyre("missing osName from Astarte")?;
    let astarte_version = astarte_info
        .os_version
        .ok_or_eyre("missing osVersion from Astarte")?;

    assert_eq!(expected_name, astarte_name);
    assert_eq!(expected_version, astarte_version);

    fixture.stop().await?;

    Ok(())
}

#[tokio::test]
#[ignore = "requires an Astarte cluster"]
async fn hardware_info() -> eyre::Result<()> {
    let mut fixture = RuntimeFixture::start().await?;

    let local_hw = HardwareInfo::read().await;

    let astarte_hw = fixture
        .wait_for_interface_data(
            "io.edgehog.devicemanager.HardwareInfo",
            |hw: &HardwareInfo| {
                (local_hw.cpu.model.is_none() || hw.cpu.model.is_some())
                    && (local_hw.cpu.model_name.is_none() || hw.cpu.model_name.is_some())
                    && (local_hw.cpu.vendor.is_none() || hw.cpu.vendor.is_some())
                    && (local_hw.mem.total_bytes.is_none() || hw.mem.total_bytes.is_some())
            },
        )
        .await?;

    assert_eq!(local_hw.cpu.architecture, astarte_hw.cpu.architecture);
    assert_eq!(local_hw.cpu.model, astarte_hw.cpu.model);
    assert_eq!(local_hw.cpu.model_name, astarte_hw.cpu.model_name);
    assert_eq!(local_hw.cpu.vendor, astarte_hw.cpu.vendor);
    assert_eq!(local_hw.mem.total_bytes, astarte_hw.mem.total_bytes);

    fixture.stop().await?;

    Ok(())
}

#[tokio::test]
#[ignore = "requires an Astarte cluster"]
async fn runtime_info() -> eyre::Result<()> {
    let mut fixture = RuntimeFixture::start().await?;

    let local_rt = RUNTIME_INFO;

    let astarte_rt = fixture
        .wait_for_interface_data(
            "io.edgehog.devicemanager.RuntimeInfo",
            |rt: &RuntimeInfo<'_>| {
                !rt.environment.is_empty()
                    && !rt.name.is_empty()
                    && !rt.url.is_empty()
                    && !rt.version.is_empty()
            },
        )
        .await?;

    assert_eq!(local_rt.environment, astarte_rt.environment);
    assert_eq!(local_rt.name, astarte_rt.name);
    assert_eq!(local_rt.url, astarte_rt.url);
    assert_eq!(local_rt.version, astarte_rt.version);

    fixture.stop().await?;

    Ok(())
}
