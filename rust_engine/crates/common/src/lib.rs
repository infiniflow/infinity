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

//! `infinity-common`: base types, errors and shared primitives.
//!
//! This is the foundation crate for the Rust rewrite (see `RUST_REWRITE_PLAN.md`
//! §4.1). Keep it dependency-light and `#![forbid(unsafe_code)]`.

#![forbid(unsafe_code)]

/// Shared backing mapping type for mapped index and block windows.
pub type ByteBacking = std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>;

/// The Infinity product version shared by the server and configuration parser.
pub const INFINITY_VERSION: &str = "0.7.5";

pub mod bitmask;
pub mod cast;
pub mod crc32;
pub mod datetime;
pub mod error;
pub mod float_fmt;
pub mod fp16;
pub mod json;
pub mod log;
pub mod md5;
pub mod mt19937;
pub mod row_text;
pub mod simd;
pub mod types;
pub mod utility;
pub mod varchar;

pub use bitmask::{Bitmask, RowBitmap, RowMask, SharedRows};
pub use cast::{
    bind_integer_cast, integer_try_cast_to_fixlen, integer_try_cast_to_varlen, CastError,
};
pub use error::{Error, Result};
pub use float_fmt::{fmt_f32_cpp, fmt_f64_cpp};
pub use types::{
    DataType, DateT, DateTOld, DateTimeT, DecimalInfo, DecimalT, EmbeddingDataType, EmbeddingInfo,
    HugeIntT, IntervalT, LogicalType, MixedT, NullValue, RowID, TimeT, TimeUnit, TimestampT,
    TxnTimeStamp, TypeInfo, UuidT, PARSER_EMBEDDING_LIMIT,
};
pub use utility::{extract_u64_from_string_suffix, trim_path};

pub mod loser_tree;

// The unit-test binary links the shipped allocator (see `[dev-dependencies]`);
// this is the reference that keeps the linker from dropping it as unused.
// `alloc_mimalloc` declares `#[global_allocator]` itself, so naming it is all
// that is needed.
#[cfg(test)]
use alloc_mimalloc as _;
