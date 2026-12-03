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

//! Mock RAUC D-Bus service (`de.pengutronix.rauc.Installer`) for simulating OTA updates.

use std::collections::HashMap;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use zbus::fdo;
use zbus::object_server::{ObjectServer, SignalEmitter};
use zbus::zvariant::{DeserializeDict, SerializeDict, Type};
use zbus::{Connection, OwnedVariant, Str, interface};

/// Well-known D-Bus service name for RAUC.
pub const SERVICE_NAME: &str = "de.pengutronix.rauc";
/// Object path where the RAUC Installer interface is exposed.
pub const OBJECT_PATH: &str = "/";

const INSTALL_STEPS: [(i32, &str, i32); 4] = [
    (20, "Determining slot states done.", 2),
    (40, "Checking bundle done.", 2),
    (60, "Verifying signature done.", 2),
    (80, "Installing image to target slot done.", 2),
];

/// Initial booted slot choice for the simulated A/B system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "UPPER")]
enum BootSlotChoice {
    A,
    B,
}

/// CLI options for the mock RAUC D-Bus service.
#[derive(Debug, Clone, Parser)]
#[command(about = "Mock RAUC D-Bus service for simulating Edgehog OTA updates")]
struct Cli {
    /// Use the D-Bus session bus instead of the system bus.
    #[arg(short, long, default_value_t = false)]
    session: bool,

    /// System compatible string exposed by the `Compatible` property.
    #[arg(long, default_value = "rauc-demo-x86")]
    compatible: String,

    /// Override the bundle `compatible` string returned by `Info`/`InspectBundle`
    /// (defaults to `--compatible`).
    #[arg(long)]
    bundle_compatible: Option<String>,

    /// Bundle version returned by `Info`/`InspectBundle` and applied to `SystemVersion` on success.
    #[arg(long, default_value = "2.0.0")]
    bundle_version: String,

    /// Initial `SystemVersion` property.
    #[arg(long, default_value = "1.0.0")]
    system_version: String,

    /// System `Variant` property.
    #[arg(long, default_value = "")]
    variant: String,

    /// Initial booted slot bootname (`A` or `B`).
    #[arg(long, value_enum, default_value_t = BootSlotChoice::A)]
    boot_slot: BootSlotChoice,

    /// Delay in milliseconds between simulated installation progress steps.
    #[arg(long, default_value_t = 200)]
    step_delay_ms: u64,

    /// Simulate failures on `Info` and `InspectBundle` calls.
    #[arg(long, default_value_t = false)]
    fail_info: bool,

    /// Simulate asynchronous installation failures (`Completed(1)` and `LastError` populated).
    #[arg(long, default_value_t = false)]
    fail_install: bool,

    /// Simulate failures on `Mark` calls.
    #[arg(long, default_value_t = false)]
    fail_mark: bool,
}

/// Configuration for initializing [`RaucInstaller`].
#[derive(Debug, Clone)]
struct RaucConfig {
    compatible: String,
    bundle_compatible: String,
    bundle_version: String,
    system_version: String,
    variant: String,
    boot_slot: BootSlotChoice,
    step_delay: Duration,
    fail_info: bool,
    fail_install: bool,
    fail_mark: bool,
}

impl From<Cli> for RaucConfig {
    fn from(cli: Cli) -> Self {
        let bundle_compatible = cli
            .bundle_compatible
            .unwrap_or_else(|| cli.compatible.clone());

        Self {
            compatible: cli.compatible,
            bundle_compatible,
            bundle_version: cli.bundle_version,
            system_version: cli.system_version,
            variant: cli.variant,
            boot_slot: cli.boot_slot,
            step_delay: Duration::from_millis(cli.step_delay_ms),
            fail_info: cli.fail_info,
            fail_install: cli.fail_install,
            fail_mark: cli.fail_mark,
        }
    }
}

/// D-Bus dictionary representation of a RAUC slot's status (`a{sv}`).
#[derive(Debug, Clone, PartialEq, Eq, DeserializeDict, SerializeDict, Type)]
#[zvariant(signature = "dict")]
pub struct SlotStatus {
    #[zvariant(rename = "boot-status")]
    pub boot_status: Option<String>,
    pub bootname: Option<String>,
    pub class: String,
    pub device: String,
    pub state: String,
    #[zvariant(rename = "type")]
    pub type_: String,
}

/// Simulated `de.pengutronix.rauc.Installer` D-Bus object.
#[derive(Debug)]
struct RaucInstaller {
    operation: String,
    last_error: String,
    progress: (i32, String, i32),
    compatible: String,
    variant: String,
    system_version: String,
    boot_slot: String,
    primary_slot: String,
    slots: Vec<(String, SlotStatus)>,
    bundle_compatible: String,
    bundle_version: String,
    step_delay: Duration,
    fail_info: bool,
    fail_install: bool,
    fail_mark: bool,
}

impl RaucInstaller {
    fn new(config: RaucConfig) -> Self {
        let (boot_slot, primary_slot, state_a, state_b) = match config.boot_slot {
            BootSlotChoice::A => ("A", "rootfs.0", "booted", "inactive"),
            BootSlotChoice::B => ("B", "rootfs.1", "inactive", "booted"),
        };

        let slots = vec![
            (
                "rootfs.0".to_string(),
                SlotStatus {
                    boot_status: Some("good".to_string()),
                    bootname: Some("A".to_string()),
                    class: "rootfs".to_string(),
                    device: "/dev/mmcblk0p1".to_string(),
                    state: state_a.to_string(),
                    type_: "ext4".to_string(),
                },
            ),
            (
                "rootfs.1".to_string(),
                SlotStatus {
                    boot_status: Some("good".to_string()),
                    bootname: Some("B".to_string()),
                    class: "rootfs".to_string(),
                    device: "/dev/mmcblk0p2".to_string(),
                    state: state_b.to_string(),
                    type_: "ext4".to_string(),
                },
            ),
        ];

        Self {
            operation: "idle".to_string(),
            last_error: String::new(),
            progress: (0, String::new(), 0),
            compatible: config.compatible,
            variant: config.variant,
            system_version: config.system_version,
            boot_slot: boot_slot.to_string(),
            primary_slot: primary_slot.to_string(),
            slots,
            bundle_compatible: config.bundle_compatible,
            bundle_version: config.bundle_version,
            step_delay: config.step_delay,
            fail_info: config.fail_info,
            fail_install: config.fail_install,
            fail_mark: config.fail_mark,
        }
    }

    async fn start_install(
        &mut self,
        source: &str,
        _args: HashMap<String, OwnedVariant>,
        server: &ObjectServer,
        emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if source.trim().is_empty() {
            return Err(fdo::Error::InvalidArgs(
                "Bundle source cannot be empty".to_string(),
            ));
        }

        if self.operation == "installing" {
            return Err(fdo::Error::Failed(
                "Already processing a different method".to_string(),
            ));
        }

        info!(%source, "starting simulated RAUC installation");

        self.operation = "installing".to_string();
        self.last_error.clear();
        self.progress = (0, "Installing".to_string(), 1);

        self.operation_changed(&emitter)
            .await
            .map_err(|err| fdo::Error::Failed(err.to_string()))?;
        self.progress_changed(&emitter)
            .await
            .map_err(|err| fdo::Error::Failed(err.to_string()))?;

        let server = server.clone();
        let source = source.to_string();
        let step_delay = self.step_delay;
        let fail_install = self.fail_install;

        tokio::spawn(run_installation(server, source, step_delay, fail_install));

        Ok(())
    }

    fn resolve_slot_index(&self, slot_identifier: &str) -> Option<usize> {
        match slot_identifier {
            "booted" => self
                .slots
                .iter()
                .position(|(_, status)| status.state == "booted"),
            "other" => self
                .slots
                .iter()
                .position(|(_, status)| status.state != "booted"),
            ident => self.slots.iter().position(|(name, status)| {
                name == ident || status.bootname.as_deref() == Some(ident)
            }),
        }
    }

    fn switch_active_slot(&mut self) {
        let current_idx = self
            .slots
            .iter()
            .position(|(_, status)| status.state == "booted")
            .unwrap_or(0);
        let next_idx = if current_idx == 0 { 1 } else { 0 };

        self.slots[current_idx].1.state = "inactive".to_string();
        self.slots[next_idx].1.state = "booted".to_string();
        self.slots[next_idx].1.boot_status = Some("good".to_string());

        self.primary_slot = self.slots[next_idx].0.clone();
        if let Some(bootname) = &self.slots[next_idx].1.bootname {
            self.boot_slot = bootname.clone();
        }
        self.system_version = self.bundle_version.clone();
    }
}

#[interface(name = "de.pengutronix.rauc.Installer")]
impl RaucInstaller {
    /// Triggers an installation (legacy method).
    async fn install(
        &mut self,
        source: &str,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.start_install(source, HashMap::new(), server, emitter)
            .await
    }

    /// Triggers the installation of a bundle asynchronously.
    async fn install_bundle(
        &mut self,
        source: &str,
        args: HashMap<String, OwnedVariant>,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.start_install(source, args, server, emitter).await
    }

    /// Provides bundle info (`compatible`, `version`).
    #[zbus(out_args("compatible", "version"))]
    fn info(&self, bundle: &str) -> fdo::Result<(String, String)> {
        if bundle.trim().is_empty() {
            return Err(fdo::Error::InvalidArgs(
                "Bundle path cannot be empty".to_string(),
            ));
        }

        if self.fail_info {
            return Err(fdo::Error::Failed(format!(
                "Failed to inspect bundle {bundle}: simulated error"
            )));
        }

        Ok((self.bundle_compatible.clone(), self.bundle_version.clone()))
    }

    /// Inspects a bundle and returns a dictionary of bundle metadata.
    #[zbus(out_args("info"))]
    fn inspect_bundle(
        &self,
        source: &str,
        _args: HashMap<String, OwnedVariant>,
    ) -> fdo::Result<HashMap<String, OwnedVariant>> {
        let (compatible, version) = self.info(source)?;

        let mut map = HashMap::new();
        map.insert(
            "compatible".to_string(),
            OwnedVariant::from(Str::from(compatible)),
        );
        map.insert(
            "version".to_string(),
            OwnedVariant::from(Str::from(version)),
        );

        Ok(map)
    }

    /// Marks a slot as `"good"`, `"bad"`, or `"active"`.
    #[zbus(out_args("slot_name", "message"))]
    fn mark(&mut self, state: &str, slot_identifier: &str) -> fdo::Result<(String, String)> {
        if self.fail_mark {
            return Err(fdo::Error::Failed(
                "Failed to mark slot: simulated error".to_string(),
            ));
        }

        let Some(idx) = self.resolve_slot_index(slot_identifier) else {
            return Err(fdo::Error::InvalidArgs(format!(
                "No matching slot for identifier '{slot_identifier}'"
            )));
        };

        let slot_name = self.slots[idx].0.clone();

        match state {
            "good" => {
                self.slots[idx].1.boot_status = Some("good".to_string());
                let msg = format!("marked slot {slot_name} as good");
                info!(%slot_name, "{msg}");
                Ok((slot_name, msg))
            }
            "bad" => {
                self.slots[idx].1.boot_status = Some("bad".to_string());
                if self.primary_slot == slot_name
                    && let Some((other_name, _)) =
                        self.slots.iter().find(|(name, _)| name != &slot_name)
                {
                    self.primary_slot = other_name.clone();
                }
                let msg = format!("marked slot {slot_name} as bad");
                info!(%slot_name, "{msg}");
                Ok((slot_name, msg))
            }
            "active" => {
                self.slots[idx].1.boot_status = Some("good".to_string());
                self.primary_slot = slot_name.clone();
                let msg = format!("activated slot {slot_name}");
                info!(%slot_name, "{msg}");
                Ok((slot_name, msg))
            }
            other => Err(fdo::Error::InvalidArgs(format!(
                "Invalid mark state '{other}', expected good, bad, or active"
            ))),
        }
    }

    /// Returns all slots' status.
    #[zbus(out_args("slot_status_array"))]
    fn get_slot_status(&self) -> fdo::Result<Vec<(String, SlotStatus)>> {
        Ok(self.slots.clone())
    }

    /// Returns artifact and repository status (empty in simulated mode).
    #[zbus(out_args("artifacts"))]
    fn get_artifact_status(&self) -> fdo::Result<Vec<HashMap<String, OwnedVariant>>> {
        Ok(Vec::new())
    }

    /// Returns the current primary boot slot.
    #[zbus(out_args("primary"))]
    fn get_primary(&self) -> fdo::Result<String> {
        Ok(self.primary_slot.clone())
    }

    /// Represents the current (global) operation RAUC performs (`"idle"` or `"installing"`).
    #[zbus(property)]
    fn operation(&self) -> String {
        self.operation.clone()
    }

    /// Holds the last message of the last error that occurred.
    #[zbus(property)]
    fn last_error(&self) -> String {
        self.last_error.clone()
    }

    /// Installation progress `(percentage, message, nesting depth)`.
    #[zbus(property)]
    fn progress(&self) -> (i32, String, i32) {
        self.progress.clone()
    }

    /// System compatible string.
    #[zbus(property)]
    fn compatible(&self) -> String {
        self.compatible.clone()
    }

    /// System variant string.
    #[zbus(property)]
    fn variant(&self) -> String {
        self.variant.clone()
    }

    /// System version string.
    #[zbus(property)]
    fn system_version(&self) -> String {
        self.system_version.clone()
    }

    /// Slot booted from.
    #[zbus(property)]
    fn boot_slot(&self) -> String {
        self.boot_slot.clone()
    }

    /// Emitted when an installation completes (`0` for success, non-zero for error).
    #[zbus(signal)]
    async fn completed(emitter: &SignalEmitter<'_>, result: i32) -> zbus::Result<()>;
}

async fn run_installation(
    server: ObjectServer,
    source: String,
    step_delay: Duration,
    fail_install: bool,
) {
    let iface_ref = match server.interface::<_, RaucInstaller>(OBJECT_PATH).await {
        Ok(iface_ref) => iface_ref,
        Err(err) => {
            error!(error = %err, "failed to get RaucInstaller interface reference");
            return;
        }
    };

    for (percentage, message, depth) in INSTALL_STEPS {
        tokio::time::sleep(step_delay).await;

        let mut iface = iface_ref.get_mut().await;
        iface.progress = (percentage, message.to_string(), depth);
        if let Err(err) = iface.progress_changed(iface_ref.signal_emitter()).await {
            warn!(error = %err, "failed to emit ProgressChanged signal");
        }
    }

    tokio::time::sleep(step_delay).await;

    let result_code = {
        let mut iface = iface_ref.get_mut().await;

        if fail_install {
            iface.last_error = format!("Failed to install bundle {source}: simulated error");
            iface.progress = (100, "Installing failed.".to_string(), 1);
            iface.operation = "idle".to_string();

            if let Err(err) = iface.last_error_changed(iface_ref.signal_emitter()).await {
                warn!(error = %err, "failed to emit LastErrorChanged signal");
            }

            error!(source, last_error = %iface.last_error, "simulated installation failed");
            1
        } else {
            iface.switch_active_slot();
            iface.progress = (100, "Installing done.".to_string(), 1);
            iface.operation = "idle".to_string();

            if let Err(err) = iface.boot_slot_changed(iface_ref.signal_emitter()).await {
                warn!(error = %err, "failed to emit BootSlotChanged signal");
            }
            if let Err(err) = iface
                .system_version_changed(iface_ref.signal_emitter())
                .await
            {
                warn!(error = %err, "failed to emit SystemVersionChanged signal");
            }

            info!(
                source,
                boot_slot = %iface.boot_slot,
                primary_slot = %iface.primary_slot,
                "simulated installation completed successfully"
            );
            0
        }
    };

    {
        let iface = iface_ref.get().await;
        if let Err(err) = iface.progress_changed(iface_ref.signal_emitter()).await {
            warn!(error = %err, "failed to emit final ProgressChanged signal");
        }
        if let Err(err) = iface.operation_changed(iface_ref.signal_emitter()).await {
            warn!(error = %err, "failed to emit OperationChanged signal");
        }
    }

    if let Err(err) = RaucInstaller::completed(iface_ref.signal_emitter(), result_code).await {
        error!(error = %err, "failed to emit Completed signal");
    }
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    color_eyre::install()?;

    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(
            EnvFilter::builder()
                .with_default_directive(tracing::level_filters::LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .try_init()?;

    let cli = Cli::parse();
    let use_session = cli.session;
    let installer = RaucInstaller::new(cli.into());

    let builder = if use_session {
        zbus::connection::Builder::session()
    } else {
        zbus::connection::Builder::system()
    };

    let _conn: Connection = builder
        .name(SERVICE_NAME)
        .serve_at(OBJECT_PATH, installer)
        .build()
        .await?;

    info!(
        service = SERVICE_NAME,
        path = OBJECT_PATH,
        bus = if use_session { "session" } else { "system" },
        "RAUC mock D-Bus service started"
    );

    tokio::signal::ctrl_c().await?;

    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::net::UnixStream;

    use edgehog::ota::rauc::RaucProxy;
    use futures::StreamExt;
    use pretty_assertions::assert_eq;

    use super::*;

    fn test_config() -> RaucConfig {
        RaucConfig {
            compatible: "rauc-demo-x86".to_string(),
            bundle_compatible: "rauc-demo-x86".to_string(),
            bundle_version: "2.0.0".to_string(),
            system_version: "1.0.0".to_string(),
            variant: String::new(),
            boot_slot: BootSlotChoice::A,
            step_delay: Duration::from_millis(20),
            fail_info: false,
            fail_install: false,
            fail_mark: false,
        }
    }

    async fn setup_p2p(installer: RaucInstaller) -> (Connection, Connection, RaucProxy<'static>) {
        let (s0, s1) = UnixStream::pair().unwrap();

        let server_builder = zbus::connection::Builder::unix_stream(s0)
            .p2p()
            .server("0123456789abcdef0123456789abcdef")
            .unique_name(":1.1")
            .serve_at(OBJECT_PATH, installer);

        let client_builder = zbus::connection::Builder::unix_stream(s1).p2p();

        let (server_conn, client_conn) =
            tokio::try_join!(server_builder.build(), client_builder.build()).unwrap();

        let proxy = RaucProxy::builder(&client_conn)
            .destination(":1.1")
            .build()
            .await
            .unwrap();

        (server_conn, client_conn, proxy)
    }

    #[tokio::test]
    async fn full_ota_lifecycle_and_slot_switch() {
        let installer = RaucInstaller::new(test_config());
        let (_server, _client, proxy) = setup_p2p(installer).await;

        assert_eq!(proxy.boot_slot().await.unwrap(), "A");
        assert_eq!(proxy.get_primary().await.unwrap(), "rootfs.0");
        assert_eq!(proxy.compatible().await.unwrap(), "rauc-demo-x86");
        assert_eq!(proxy.operation().await.unwrap(), "idle");

        let info = proxy.info("/tmp/update.bin").await.unwrap();
        assert_eq!(info.compatible, "rauc-demo-x86");
        assert_eq!(info.version, "2.0.0");

        let slots = proxy.get_slot_status().await.unwrap();
        assert_eq!(slots.len(), 2);

        let mut progress_stream = proxy.receive_progress_changed().await;
        let mut completed_stream = proxy.receive_completed().await.unwrap();

        proxy
            .install_bundle("/tmp/update.bin", HashMap::new())
            .await
            .unwrap();

        let completed = tokio::time::timeout(Duration::from_secs(5), completed_stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*completed.args().unwrap().result(), 0);

        let mut percentages = Vec::new();
        while let Ok(Some(prop)) =
            tokio::time::timeout(Duration::from_millis(50), progress_stream.next()).await
        {
            let (pct, _msg, _depth) = prop.get().await.unwrap();
            percentages.push(pct);
            if pct == 100 {
                break;
            }
        }
        assert!(percentages.contains(&100));

        assert_eq!(proxy.operation().await.unwrap(), "idle");
        assert_eq!(proxy.boot_slot().await.unwrap(), "B");
        assert_eq!(proxy.get_primary().await.unwrap(), "rootfs.1");

        let (marked_slot, msg) = proxy.mark("good", "rootfs.1").await.unwrap();
        assert_eq!(marked_slot, "rootfs.1");
        assert_eq!(msg, "marked slot rootfs.1 as good");
    }

    #[tokio::test]
    async fn consecutive_a_to_b_to_a_updates() {
        let installer = RaucInstaller::new(test_config());
        let (_server, _client, proxy) = setup_p2p(installer).await;

        assert_eq!(proxy.boot_slot().await.unwrap(), "A");
        assert_eq!(proxy.get_primary().await.unwrap(), "rootfs.0");

        let mut completed_stream = proxy.receive_completed().await.unwrap();

        proxy
            .install_bundle("/tmp/update1.bin", HashMap::new())
            .await
            .unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), completed_stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*completed.args().unwrap().result(), 0);
        assert_eq!(proxy.boot_slot().await.unwrap(), "B");
        assert_eq!(proxy.get_primary().await.unwrap(), "rootfs.1");

        proxy
            .install_bundle("/tmp/update2.bin", HashMap::new())
            .await
            .unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), completed_stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*completed.args().unwrap().result(), 0);
        assert_eq!(proxy.boot_slot().await.unwrap(), "A");
        assert_eq!(proxy.get_primary().await.unwrap(), "rootfs.0");
    }

    #[tokio::test]
    async fn install_failure_sets_last_error_and_keeps_slots() {
        let mut cfg = test_config();
        cfg.fail_install = true;

        let installer = RaucInstaller::new(cfg);
        let (_server, _client, proxy) = setup_p2p(installer).await;

        let mut completed_stream = proxy.receive_completed().await.unwrap();

        proxy
            .install_bundle("/tmp/bad.bin", HashMap::new())
            .await
            .unwrap();

        let completed = tokio::time::timeout(Duration::from_secs(5), completed_stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*completed.args().unwrap().result(), 1);
        assert!(!proxy.last_error().await.unwrap().is_empty());
        assert_eq!(proxy.boot_slot().await.unwrap(), "A");
        assert_eq!(proxy.get_primary().await.unwrap(), "rootfs.0");
        assert_eq!(proxy.operation().await.unwrap(), "idle");
    }

    #[tokio::test]
    async fn concurrent_install_rejected() {
        let mut cfg = test_config();
        cfg.step_delay = Duration::from_millis(100);

        let installer = RaucInstaller::new(cfg);
        let (_server, _client, proxy) = setup_p2p(installer).await;

        let mut completed_stream = proxy.receive_completed().await.unwrap();

        proxy
            .install_bundle("/tmp/first.bin", HashMap::new())
            .await
            .unwrap();

        let second = proxy
            .install_bundle("/tmp/second.bin", HashMap::new())
            .await;
        assert!(second.is_err());

        let completed = tokio::time::timeout(Duration::from_secs(5), completed_stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*completed.args().unwrap().result(), 0);
    }

    #[tokio::test]
    async fn error_flags_and_mark_variants() {
        let mut cfg = test_config();
        cfg.fail_info = true;
        cfg.fail_mark = true;

        let (_server_err, _client_err, err_proxy) = setup_p2p(RaucInstaller::new(cfg)).await;
        assert!(err_proxy.info("/tmp/update.bin").await.is_err());
        assert!(err_proxy.mark("good", "booted").await.is_err());

        let (_server_ok, _client_ok, ok_proxy) = setup_p2p(RaucInstaller::new(test_config())).await;

        let (slot, msg) = ok_proxy.mark("active", "other").await.unwrap();
        assert_eq!(slot, "rootfs.1");
        assert_eq!(msg, "activated slot rootfs.1");
        assert_eq!(ok_proxy.get_primary().await.unwrap(), "rootfs.1");

        let (slot, msg) = ok_proxy.mark("bad", "B").await.unwrap();
        assert_eq!(slot, "rootfs.1");
        assert_eq!(msg, "marked slot rootfs.1 as bad");
        assert_eq!(ok_proxy.get_primary().await.unwrap(), "rootfs.0");

        assert!(ok_proxy.mark("invalid", "booted").await.is_err());
        assert!(ok_proxy.mark("good", "nonexistent").await.is_err());
    }
}
