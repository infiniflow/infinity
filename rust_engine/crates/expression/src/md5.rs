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

//! MD5 scalar helper; the implementation lives in `common::md5`.

/// Lowercase hex MD5 digest of `input`.
pub fn md5_hex(input: &str) -> String {
    common::md5::md5_hex(input.as_bytes())
}

#[cfg(test)]
#[path = "md5_tests_ut.rs"]
mod tests;
