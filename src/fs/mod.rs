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

//! Filesystem space statistics and percentage helpers.

use std::io;
use std::path::Path;

use cfg_if::cfg_if;
use edgehog_config::Percentage;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

/// Max free space to keep on the device.
pub const DEFAULT_MAX_FREE_PERCENTAGE: Percentage = Percentage::new(20).unwrap();

/// Information of a mounted filesystem.
///
/// We use bytes to overcome cross system compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FsStat {
    /// Fragment size
    ///
    /// Size of a single contiguous fragment of data that can be stored.
    pub(crate) fragment_size: u64,
    /// Filesystem user space.
    ///
    /// Space on fs to store data for an unprivileged user, calculated as multiple of fragment size.
    pub(crate) user_avail: u64,
    /// Total filesystem space.
    ///
    /// Total filesystem space calculated as a multiple of fragment size.
    pub(crate) fs_total: u64,
}

impl FsStat {
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        cfg_if! {
            if #[cfg(windows)] {
                self::windows::get_disk_free_space(path)
            } else {
                self::unix::read_statvfs(path)
            }
        }
    }

    /// Reads filesystem stats for `path`, walking up `path.ancestors()` if a component is
    /// missing or inaccessible due to permissions.
    #[cfg(feature = "containers")]
    pub(crate) fn read_existing(path: &Path) -> io::Result<Self> {
        let mut last_err = None;

        for candidate in path.ancestors() {
            if candidate.as_os_str().is_empty() {
                continue;
            }

            match Self::read(candidate) {
                Ok(stat) => return Ok(stat),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }

        Err(last_err
            .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no accessible path")))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn read_stat_temp_dir() {
        let dir = TempDir::with_prefix("fs_stat").unwrap();

        let stat = FsStat::read(dir.path()).unwrap();

        assert!(stat.fs_total > 0);
        assert!(stat.fragment_size > 0);
    }

    #[cfg(feature = "containers")]
    #[test]
    fn read_existing_falls_back_to_ancestor() {
        let dir = TempDir::with_prefix("fs_stat").unwrap();
        let missing = dir.path().join("does").join("not").join("exist");

        let direct = FsStat::read(dir.path()).unwrap();
        let via_ancestor = FsStat::read_existing(&missing).unwrap();

        assert_eq!(via_ancestor.fs_total, direct.fs_total);
        assert_eq!(via_ancestor.fragment_size, direct.fragment_size);
    }
}
