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

//! Global/session variables (`SHOW VARIABLE`).
//!
//! C++: `GlobalVariable` / `SessionVariable` / `VarUtil`
//! (`src/main/variables.cppm`, `src/main/variables_impl.cpp`) and the name
//! constants in `src/common/default_values.cppm`. The name tables and the
//! "unknown name is an error" rule are what `infinity_ut.cpp::test2` asserts.

/// C++: `SetScope` (`src/parser/statement/set_statement.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetScope {
    Global,
    Session,
}

/// C++: `GlobalVariable` (`src/main/variables.cppm:22`).
///
/// `RunningOptimizeTask` mirrors the reference enum but, as in
/// `variables_impl.cpp:24`, no name is registered for it.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalVariable {
    QueryCount,
    SessionCount,
    BufferPoolUsage,
    SchedulePolicy,
    NextTxnId,
    BufferedObjectCount,
    UnusedBufferObjectCount,
    ActiveTxnCount,
    CurrentTs,
    TotalCommitCount,
    TotalRollbackCount,
    ActiveWalFilename,
    ProfileRecordCapacity,
    BackgroundTaskCount,
    RunningBgTask,
    RunningCompactTask,
    RunningOptimizeTask,
    SystemMemoryUsage,
    OpenFileCount,
    CpuUsage,
    JeProf,
    FollowerNum,
    ResultCache,
    CacheResultCapacity,
    CacheResultNum,
    MemoryCacheMiss,
    DiskCacheMiss,
    EnableProfile,
}

impl GlobalVariable {
    /// C++: `VarUtil::global_name_map_` (`variables_impl.cpp:24`), whose keys
    /// are the `*_VAR_NAME` strings in `default_values.cppm:312`.
    pub fn from_name(name: &str) -> Option<Self> {
        const NAMES: &[(&str, GlobalVariable)] = &[
            ("query_count", GlobalVariable::QueryCount),
            ("session_count", GlobalVariable::SessionCount),
            ("buffer_usage", GlobalVariable::BufferPoolUsage),
            ("schedule_policy", GlobalVariable::SchedulePolicy),
            ("next_transaction_id", GlobalVariable::NextTxnId),
            ("buffer_object_count", GlobalVariable::BufferedObjectCount),
            (
                "unused_buffer_object",
                GlobalVariable::UnusedBufferObjectCount,
            ),
            ("active_txn_count", GlobalVariable::ActiveTxnCount),
            ("current_timestamp", GlobalVariable::CurrentTs),
            ("total_commit_count", GlobalVariable::TotalCommitCount),
            ("total_rollback_count", GlobalVariable::TotalRollbackCount),
            ("active_wal_filename", GlobalVariable::ActiveWalFilename),
            (
                "profile_record_capacity",
                GlobalVariable::ProfileRecordCapacity,
            ),
            ("bg_task_count", GlobalVariable::BackgroundTaskCount),
            ("running_bg_task", GlobalVariable::RunningBgTask),
            ("running_compact_task", GlobalVariable::RunningCompactTask),
            ("system_memory_usage", GlobalVariable::SystemMemoryUsage),
            ("open_file_count", GlobalVariable::OpenFileCount),
            ("cpu_usage", GlobalVariable::CpuUsage),
            ("jeprof", GlobalVariable::JeProf),
            ("follower_number", GlobalVariable::FollowerNum),
            ("result_cache", GlobalVariable::ResultCache),
            ("cache_result_capacity", GlobalVariable::CacheResultCapacity),
            ("cache_result_num", GlobalVariable::CacheResultNum),
            ("memory_cache_miss", GlobalVariable::MemoryCacheMiss),
            ("disk_cache_miss", GlobalVariable::DiskCacheMiss),
            ("profile", GlobalVariable::EnableProfile),
        ];
        NAMES
            .iter()
            .find(|(candidate, _)| *candidate == name)
            .map(|(_, variable)| *variable)
    }
}

/// Every global variable name, in the order C++'s `global_name_map_` (a
/// `std::map`) iterates them, i.e. alphabetical.
pub const ALL_GLOBAL_NAMES: [&str; 27] = [
    "active_txn_count",
    "active_wal_filename",
    "bg_task_count",
    "buffer_object_count",
    "buffer_usage",
    "cache_result_capacity",
    "cache_result_num",
    "cpu_usage",
    "current_timestamp",
    "disk_cache_miss",
    "follower_number",
    "jeprof",
    "memory_cache_miss",
    "next_transaction_id",
    "open_file_count",
    "profile",
    "profile_record_capacity",
    "query_count",
    "result_cache",
    "running_bg_task",
    "running_compact_task",
    "schedule_policy",
    "session_count",
    "system_memory_usage",
    "total_commit_count",
    "total_rollback_count",
    "unused_buffer_object",
];

/// Every session variable name, in `VarUtil::session_name_map_` order.
pub const ALL_SESSION_NAMES: [&str; 4] = [
    "connected_timestamp",
    "query_count",
    "total_commit_count",
    "total_rollback_count",
];

/// C++: `SessionVariable` (`src/main/variables.cppm:54`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionVariable {
    QueryCount,
    TotalCommitCount,
    TotalRollbackCount,
    ConnectedTime,
}

impl SessionVariable {
    /// C++: `VarUtil::session_name_map_` (`variables_impl.cpp:53`).
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "query_count" => Self::QueryCount,
            "total_commit_count" => Self::TotalCommitCount,
            "total_rollback_count" => Self::TotalRollbackCount,
            "connected_timestamp" => Self::ConnectedTime,
            _ => return None,
        })
    }
}

#[cfg(test)]
#[path = "variables_tests_ut.rs"]
mod tests;
