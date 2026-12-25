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

//! Small utilities shared across the engine.
//!
//! C++: `src/common/utility/utility.cppm` / `utility_impl.cpp`.

/// C++: `TrimPath` (`utility.cppm:78`) — keeps everything from `/src/` onward,
/// so a `__FILE__`-style absolute path becomes repository-relative.
pub fn trim_path(path: &str) -> String {
    match path.find("/src/") {
        Some(pos) => path[pos + 1..].to_string(),
        None => path.to_string(),
    }
}

/// C++: `ExtractU64FromStringSuffix` (`utility_impl.cpp:155`) — parses the
/// digits starting at `offset`; a non-alphanumeric byte yields
/// `(u64::MAX, false)`, exactly as the reference reports failure.
pub fn extract_u64_from_string_suffix(src: &str, offset: usize) -> (u64, bool) {
    let mut res: u64 = 0;
    for &ch in src.as_bytes().get(offset..).unwrap_or_default() {
        if ch.is_ascii_alphanumeric() {
            res = res.wrapping_mul(10).wrapping_add((ch - b'0') as u64);
        } else {
            return (u64::MAX, false);
        }
    }
    (res, true)
}

#[cfg(test)]
#[path = "mod_tests_ut.rs"]
mod tests;
