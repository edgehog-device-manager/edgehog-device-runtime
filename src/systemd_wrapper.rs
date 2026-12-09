// This file is part of Edgehog.
//
// Copyright 2023, 2026 SECO Mind Srl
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

//! Wrapper to notify systemd for the status
use std::env::{self, VarError};
use std::time::Duration;

use systemd::daemon;
use systemd::daemon::{
    STATE_ERRNO, STATE_RELOADING, STATE_STATUS, STATE_STOPPING, STATE_WATCHDOG, STATE_WATCHDOG_USEC,
};

use tokio::task::JoinSet;
use tokio::time::{self, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use tracing::{debug, error};
/// Check the result of the call to [`daemon::notify`].
///
/// The notify function, internally calls `sd_notify` which can return:
/// - `result > 0` systemd was notified successfully
/// - `result < 0` with the corresponding io error
/// - `result = 0` couldn't contact systemd, it's probably not running
///
/// See more here [systemd sd-daemon.h](https://github.com/systemd/systemd/blob/000680a68dbdb07d77807868df0b4f978180e4cd/src/systemd/sd-daemon.h#L237)
fn check_notify_result(notify: systemd::Result<bool>) {
    match notify {
        Ok(true) => {}
        Ok(false) => {
            // Result of `sd_notify == 0`, systemd is probably not running
            error!("couldn't notify systemd");
        }
        Err(err) => {
            error!("couldn't notify status to systemd: {err}");
        }
    }
}

/// Notify systemd of a new free-form status message.
///
/// The message is sent as the `STATUS=` field of `sd_notify` and is shown in the output of
/// `systemctl status`. It doesn't change the state of the service, so it can be called any number
/// of times to describe what the service is currently doing
pub fn systemd_notify_status(service_status: &str) {
    let systemd_state_pairs = [(STATE_STATUS, service_status)];
    let notify = daemon::notify(systemd_state_pairs.iter());

    check_notify_result(notify);
}

/// Notify systemd that the service has encountered an error
pub fn systemd_notify_errno_status(err_no: i32, service_status: &str) {
    let systemd_state_pairs = [
        (STATE_ERRNO, err_no.to_string()),
        (STATE_STATUS, service_status.to_string()),
    ];
    let notify = daemon::notify(systemd_state_pairs.iter());

    check_notify_result(notify);
}

/// Tells systemd that the service is about to go down.
pub fn systemd_notify_stopping_status(service_status: &str) {
    let systemd_state_pairs = [(STATE_STOPPING, "1"), (STATE_STATUS, service_status)];
    let notify = daemon::notify(systemd_state_pairs.iter());
    check_notify_result(notify);
}

/// Tell systemd that the service began reloading its configuration.
/// When the configuration has been reloaded completely, READY=1 should
/// be sent.
pub fn systemd_notify_reloading_status(service_status: &str) {
    let systemd_state_pairs = [(STATE_RELOADING, "1"), (STATE_STATUS, service_status)];
    let notify = daemon::notify(systemd_state_pairs.iter());
    check_notify_result(notify);
}

/// Keep-alive for the systemd watchdog (`WATCHDOG=1`).
pub fn systemd_notify_watchdog() {
    let systemd_state_pairs = [(STATE_WATCHDOG, "1")];
    let notify = daemon::notify(systemd_state_pairs.iter());

    check_notify_result(notify);
}

/// Reads the watchdog timeout set by systemd.
fn systemd_get_watchdog_period() -> Option<Duration> {
    let usec = match env::var(STATE_WATCHDOG_USEC) {
        Ok(usec) => usec, //returns a string with the value
        Err(VarError::NotPresent) => {
            debug!("{STATE_WATCHDOG_USEC} env variable not set");

            return None;
        }
        Err(VarError::NotUnicode(_)) => {
            error!("{STATE_WATCHDOG_USEC} is not valid UTF-8");

            return None;
        }
    };

    let usec: u64 = usec
        .parse()
        .inspect_err(|error| error!(%error,"invalid {STATE_WATCHDOG_USEC}"))
        .ok()?;

    Some(Duration::from_micros(usec.div_ceil(2)))
}

/// Spawns the task that notifies the systemd watchdog.
///
/// The task is not spawned if the watchdog is not enabled (no `WatchdogSec=` in the unit) or if
/// the timeout can't be read. It stops when the `cancel` token, or its parent, is cancelled.
pub fn systemd_spawn_watchdog(tasks: &mut JoinSet<eyre::Result<()>>, cancel: &CancellationToken) {
    let timeout = match systemd_get_watchdog_period() {
        Some(timeout) => timeout,
        None => {
            debug!("systemd watchdog timeout not set");
            return;
        }
    };

    debug!("starting the systemd watchdog");

    tasks.spawn({
        let cancel = cancel.child_token();

        async move {
            // created a timer that goes off every period
            let mut interval = time::interval(timeout);

            // Don't burst the missed ticks if the runtime was busy
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

            // The first tick is immediate
            while cancel.run_until_cancelled(interval.tick()).await.is_some() {
                systemd_notify_watchdog();
            }
            debug!("watchdog exiting");

            Ok(())
        }
    });
}
