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

//! CRC-32/IEEE — matches Infinity's `CRC32IEEE` (`src/common/utility/crc.cppm:49`,
//! poly `0xEDB88320`, init/`final_xor` = `0xFFFFFFFF`).
//!
//! The slicing-by-8 implementation is shared with the `crc32fast` patch crate
//! through `common::crc32`.

pub use common::crc32::{crc32_ieee, Hasher as Crc32};

#[cfg(test)]
#[path = "crc_tests_ut.rs"]
mod tests;
