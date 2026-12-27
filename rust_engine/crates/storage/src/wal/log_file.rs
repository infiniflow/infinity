// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Port of `src/storage/wal/log_file.{cppm,impl}`.
//!
//! Mechanical translation first: the same structs, the same functions and the
//! same ordering as the reference. Idiomatic refactoring is a later pass.
//!
//! The reference is responsible for parsing and generating the names of the
//! WAL files: the active log is `wal.log`, and each sealed log is
//! `wal.log.<checkpoint_ts>` (`WAL_FILE_PREFIX` / `WAL_FILE_TEMP_FILE` are
//! both `"wal.log"`, `default_values.cppm:132-133`).

use std::cmp::Ordering;
use std::fs;
use std::path::Path;

use ::common::{Error, Result, TxnTimeStamp};

/// C++ `WAL_FILE_TEMP_FILE` (`default_values.cppm:132`): the active log's name.
pub const WAL_FILE_TEMP_FILE: &str = "wal.log";
/// C++ `WAL_FILE_PREFIX` (`default_values.cppm:133`): the sealed logs' prefix.
pub const WAL_FILE_PREFIX: &str = "wal.log";

/// C++ `TempWalFileInfo` (`log_file.cppm:26`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TempWalFileInfo {
    pub path: String,
}

/// C++ `WalFileInfo` (`log_file.cppm:30`).
///
/// `operator<=>` compares the numeric suffix of the path
/// (`log_file.cppm:34-39`), not the whole path string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalFileInfo {
    pub path: String,
    pub max_commit_ts: TxnTimeStamp,
}

impl WalFileInfo {
    fn path_num(&self) -> u64 {
        self.path
            .rsplit('.')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }
}

impl PartialOrd for WalFileInfo {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WalFileInfo {
    fn cmp(&self, other: &Self) -> Ordering {
        self.path_num().cmp(&other.path_num())
    }
}

/// C++ `WalFile` (`log_file.cppm:42`).
pub struct WalFile;

impl WalFile {
    /// C++ `WalFile::ParseWalFilenames` (`log_file_impl.cpp:32`).
    ///
    /// Returns the active log (if present) and every sealed log, sorted by the
    /// numeric suffix descending (the reference's
    /// `std::ranges::sort(wal_infos, std::greater)`).
    pub fn parse_wal_filenames(
        wal_dir: &str,
    ) -> Result<(Option<TempWalFileInfo>, Vec<WalFileInfo>)> {
        let dir = Path::new(wal_dir);
        if !dir.exists() {
            return Ok((None, Vec::new()));
        }
        let mut cur_wal_info: Option<TempWalFileInfo> = None;
        let mut wal_infos: Vec<WalFileInfo> = Vec::new();
        for entry in fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
            let entry = entry.map_err(|e| Error::io(dir, e))?;
            if !entry.file_type().map_err(|e| Error::io(dir, e))?.is_file() {
                continue;
            }
            let path = entry.path();
            let path_str = path.to_string_lossy().into_owned();
            let filename = entry.file_name().to_string_lossy().into_owned();
            if filename == Self::temp_wal_filename() {
                if cur_wal_info.is_some() {
                    return Err(Error::Storage(format!(
                        "Multiple current wal files found in the wal directory: {wal_dir}"
                    )));
                }
                cur_wal_info = Some(TempWalFileInfo { path: path_str });
            } else {
                let Some(dot_pos) = filename.rfind('.') else {
                    continue;
                };
                let Ok(checkpoint_ts) = filename[dot_pos + 1..].parse::<TxnTimeStamp>() else {
                    continue;
                };
                if &filename[..dot_pos] != WAL_FILE_PREFIX {
                    continue;
                }
                wal_infos.push(WalFileInfo {
                    path: path_str,
                    max_commit_ts: checkpoint_ts,
                });
            }
        }
        // `std::ranges::sort(wal_infos, std::greater)` — descending.
        wal_infos.sort_by(|a, b| b.cmp(a));
        Ok((cur_wal_info, wal_infos))
    }

    /// C++ `WalFile::WalFilename` (`log_file_impl.cpp:89`).
    pub fn wal_filename(max_commit_ts: TxnTimeStamp) -> String {
        format!("{WAL_FILE_PREFIX}.{max_commit_ts}")
    }

    /// C++ `WalFile::TempWalFilename` (`log_file_impl.cpp:91`).
    pub fn temp_wal_filename() -> String {
        WAL_FILE_TEMP_FILE.to_string()
    }
}

#[cfg(test)]
#[path = "log_file_tests_ut.rs"]
mod tests;
