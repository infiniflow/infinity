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

//! On-disk storage codecs for `MULTIVECTOR` blocks.
//!
//! A `MULTIVECTOR(elem, dim)` column stores one `{count:16; offset:48}` slot
//! per row and its tokens in the column outline. By default each token
//! element is packed in the declared element type ("raw"). A column may ask
//! for a denser codec with a trailing `WITH (STORAGE = …)` clause on its
//! declared type:
//!
//! * `RAW` — the reference layout (the default; byte-for-byte compatible).
//! * `F16` / `BF16` — IEEE half / bfloat16 per element (2 bytes).
//! * `SCALAR_U8` / `SCALAR_U16` — affine quantization to `[min, max]`
//!   (1 or 2 bytes per element). `MIN` defaults to `-1` and `MAX` to `1`.
//! * `PQ` / `IVFPQ` — trained product quantization of each token: one code
//!   per subspace (4 or 8 bits), optionally preceded by a coarse centroid id
//!   and followed by an `f16` token norm (`NORMS=TRUE`). The codebook is
//!   trained from the first block written for the column and persisted beside
//!   the table's segment directories; the executor owns that lifecycle.
//!
//! The slot's token count is unchanged; the outline payload per row is
//! `count * token_width(codec)` bytes. Decoding produces `f32`, the arithmetic
//! type every MaxSim path uses, so a compact column is read without rendering
//! its row to text and parsing it back.

use super::format::{element_width, f32_to_f16_bits, pack_tensor_body, read_embedding_element};
use common::{Error, Result};

const CODEBOOK_MAGIC: &[u8; 8] = b"IMVPQCB1";
const CODEBOOK_VERSION: u32 = 1;
const KMEANS_ITERATIONS: usize = 6;
/// Upper bound on the training sample matrix (one `f32` per dimension per
/// token). A 2560-dimensional token therefore caps training at ~6.5k tokens
/// even when the DDL asks for more, which keeps `CREATE`/checkpoint memory
/// bounded.
const TRAIN_MEMORY_BYTES: usize = 64 * 1024 * 1024;

/// The physical encoding of a `MULTIVECTOR` column's outline payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MultiVectorStorage {
    #[default]
    Raw,
    F16,
    BFloat16,
    ScalarU8,
    ScalarU16,
    Pq,
    IvfPq,
}

impl MultiVectorStorage {
    pub fn name(self) -> &'static str {
        match self {
            Self::Raw => "RAW",
            Self::F16 => "F16",
            Self::BFloat16 => "BF16",
            Self::ScalarU8 => "SCALAR_U8",
            Self::ScalarU16 => "SCALAR_U16",
            Self::Pq => "PQ",
            Self::IvfPq => "IVFPQ",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(
            match text
                .trim()
                .trim_matches(['\'', '"'])
                .to_ascii_uppercase()
                .as_str()
            {
                "RAW" => Self::Raw,
                "F16" | "FP16" | "FLOAT16" => Self::F16,
                "BF16" | "BFLOAT16" => Self::BFloat16,
                "SCALAR_U8" | "U8" | "INT8" => Self::ScalarU8,
                "SCALAR_U16" | "U16" | "INT16" => Self::ScalarU16,
                "PQ" | "PRODUCT" | "PRODUCT_QUANTIZATION" => Self::Pq,
                "IVFPQ" | "IVF_PQ" => Self::IvfPq,
                _ => return None,
            },
        )
    }

    pub fn is_scalar(self) -> bool {
        matches!(self, Self::ScalarU8 | Self::ScalarU16)
    }

    pub fn is_pq(self) -> bool {
        matches!(self, Self::Pq | Self::IvfPq)
    }

    /// Bytes one element occupies for the element-wise codecs. Trained PQ
    /// codecs are token-granular and answer through
    /// [`MultiVectorCodec::token_width`].
    pub fn element_bytes(self) -> usize {
        match self {
            Self::Raw | Self::Pq | Self::IvfPq => 0,
            Self::F16 | Self::BFloat16 | Self::ScalarU16 => 2,
            Self::ScalarU8 => 1,
        }
    }

    /// Whether a declared element type can be stored by this codec. The compact
    /// codecs encode floating-point elements; `RAW` keeps the declared type.
    pub fn supports_element(self, elem: i32) -> bool {
        self == Self::Raw || matches!(elem, 6..=9)
    }
}

/// A resolved codec: the storage kind plus the affine range for scalar codecs
/// or the product-quantizer parameters for trained codecs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MultiVectorCodec {
    pub storage: MultiVectorStorage,
    pub min: f32,
    pub max: f32,
    /// Number of PQ subspaces (`dim` must be divisible by it).
    pub subspaces: u16,
    /// Bits per subspace code (4 or 8).
    pub bits: u8,
    /// Requested coarse centroid count for `IVFPQ` (`0` for plain `PQ`).
    pub coarse_centroids: u32,
    /// Store an `f16` norm beside each code and quantize the unit direction.
    pub norms: bool,
    /// Upper bound on the token sample used to train the codebook.
    pub train_tokens: u32,
}

impl Eq for MultiVectorCodec {}

impl Default for MultiVectorCodec {
    fn default() -> Self {
        Self {
            storage: MultiVectorStorage::Raw,
            min: -1.0,
            max: 1.0,
            subspaces: 8,
            bits: 8,
            coarse_centroids: 0,
            norms: false,
            train_tokens: 65536,
        }
    }
}

impl MultiVectorCodec {
    pub fn raw() -> Self {
        Self::default()
    }

    pub fn scalar(storage: MultiVectorStorage, min: f32, max: f32) -> Self {
        Self {
            storage,
            min,
            max,
            ..Self::default()
        }
    }

    pub fn is_raw(self) -> bool {
        self.storage == MultiVectorStorage::Raw
    }

    pub fn is_pq(self) -> bool {
        self.storage.is_pq()
    }

    pub fn validate(self) -> Result<()> {
        if self.storage.is_scalar()
            && (!self.min.is_finite() || !self.max.is_finite() || self.min >= self.max)
        {
            return Err(Error::Invalid(format!(
                "multivector {} requires finite MIN < MAX (got {} .. {})",
                self.storage.name(),
                self.min,
                self.max
            )));
        }
        if self.is_pq() {
            if !matches!(self.bits, 4 | 8) {
                return Err(Error::Invalid(format!(
                    "multivector {} requires BITS = 4 or 8 (got {})",
                    self.storage.name(),
                    self.bits
                )));
            }
            if self.subspaces == 0 {
                return Err(Error::Invalid(
                    "multivector PQ requires SUBSPACES > 0".to_string(),
                ));
            }
            if self.train_tokens == 0 {
                return Err(Error::Invalid(
                    "multivector PQ requires TRAIN_TOKENS > 0".to_string(),
                ));
            }
            if self.storage == MultiVectorStorage::IvfPq && self.coarse_centroids == 0 {
                return Err(Error::Invalid(
                    "multivector IVFPQ requires COARSE_CENTROIDS > 0".to_string(),
                ));
            }
            if self.storage == MultiVectorStorage::Pq && self.coarse_centroids != 0 {
                return Err(Error::Invalid(
                    "COARSE_CENTROIDS is only valid with STORAGE = IVFPQ".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Validates the codec against a concrete token dimension.
    pub fn validate_for_dim(self, dim: usize) -> Result<()> {
        self.validate()?;
        if self.is_pq() {
            if dim == 0 {
                return Err(Error::Invalid(
                    "multivector PQ requires a positive dimension".to_string(),
                ));
            }
            let subspaces = usize::from(self.subspaces);
            if subspaces > dim || !dim.is_multiple_of(subspaces) {
                return Err(Error::Invalid(format!(
                    "multivector {} SUBSPACES={} must divide dimension {dim}",
                    self.storage.name(),
                    self.subspaces
                )));
            }
        }
        Ok(())
    }

    /// Bytes one PQ token's packed subspace codes occupy.
    pub fn code_bytes(self) -> usize {
        (usize::from(self.subspaces) * usize::from(self.bits)).div_ceil(8)
    }

    /// Bytes one token occupies in the outline for this codec.
    pub fn token_width(self, dim: usize) -> usize {
        if self.is_pq() {
            let coarse = if self.storage == MultiVectorStorage::IvfPq {
                4
            } else {
                0
            };
            coarse + self.code_bytes() + if self.norms { 2 } else { 0 }
        } else {
            dim.saturating_mul(self.storage.element_bytes())
        }
    }

    /// Maximum number of training tokens collected for the codebook.
    pub fn training_sample_limit(self, dim: usize) -> usize {
        if !self.is_pq() || dim == 0 {
            return 0;
        }
        let token_bytes = dim.saturating_mul(4).max(1);
        (self.train_tokens as usize).min((TRAIN_MEMORY_BYTES / token_bytes).max(1))
    }
}

/// Splits a trailing `WITH ( … )` clause off a declared type text.
///
/// `MULTIVECTOR(FLOAT,2560) WITH (STORAGE=F16)` ->
/// `("MULTIVECTOR(FLOAT,2560)", Some("STORAGE=F16"))`.
pub fn split_type_options(type_text: &str) -> (&str, Option<&str>) {
    let trimmed = type_text.trim_end();
    let upper = trimmed.to_ascii_uppercase();
    let mut end = upper.len();
    while end > 0 {
        let Some(pos) = upper[..end].rfind("WITH") else {
            break;
        };
        let boundary = pos == 0
            || !matches!(
                upper.as_bytes()[pos - 1],
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_'
            );
        if boundary {
            let rest = trimmed[pos + 4..].trim();
            if rest.starts_with('(') && rest.ends_with(')') {
                return (trimmed[..pos].trim_end(), Some(&rest[1..rest.len() - 1]));
            }
        }
        if pos == 0 {
            break;
        }
        end = pos;
    }
    (trimmed, None)
}

/// The bare declared type, without any trailing `WITH ( … )` options.
pub fn bare_type_text(type_text: &str) -> &str {
    split_type_options(type_text).0
}

/// The codec a declared type asks for. A type without `WITH ( … )` is `RAW`.
pub fn codec_of_type_text(type_text: &str) -> Result<MultiVectorCodec> {
    match split_type_options(type_text).1 {
        Some(inner) => parse_type_options(inner),
        None => Ok(MultiVectorCodec::raw()),
    }
}

fn parse_bool(value: &str, key: &str) -> Result<bool> {
    match value.trim().to_ascii_uppercase().as_str() {
        "TRUE" | "1" | "YES" | "ON" => Ok(true),
        "FALSE" | "0" | "NO" | "OFF" => Ok(false),
        _ => Err(Error::Invalid(format!(
            "invalid multivector {key} value '{value}' (expected TRUE or FALSE)"
        ))),
    }
}

fn parse_u32(value: &str, key: &str) -> Result<u32> {
    value
        .trim()
        .parse::<u32>()
        .map_err(|_| Error::Invalid(format!("invalid multivector {key} value '{value}'")))
}

/// Parses the inside of `WITH ( … )` for a multivector column.
pub fn parse_type_options(inner: &str) -> Result<MultiVectorCodec> {
    let mut options = ParsedOptions::default();
    for part in inner.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key, value) = parse_option_pair(part)?;
        options.set(&key, &value)?;
    }
    options.finish()
}

#[derive(Default)]
struct ParsedOptions {
    storage: Option<MultiVectorStorage>,
    min: Option<f32>,
    max: Option<f32>,
    subspaces: Option<u32>,
    bits: Option<u32>,
    coarse: Option<u32>,
    norms: Option<bool>,
    train_tokens: Option<u32>,
}

fn parse_option_pair(part: &str) -> Result<(String, String)> {
    let Some((key, value)) = part.split_once('=') else {
        return Err(Error::Invalid(format!(
            "multivector storage option '{part}' must be key = value"
        )));
    };
    let key = key.trim().to_ascii_uppercase();
    let value = value.trim().trim_matches(['\'', '"']).to_owned();
    Ok((key, value))
}

impl ParsedOptions {
    fn set(&mut self, key: &str, value: &str) -> Result<()> {
        if self.set_pq_option(key, value)? {
            return Ok(());
        }
        match key {
            "STORAGE" => self.storage = Some(parse_storage_option(value)?),
            "MIN" => self.min = Some(parse_f32_option(value, "MIN")?),
            "MAX" => self.max = Some(parse_f32_option(value, "MAX")?),
            other => {
                return Err(Error::Invalid(format!(
                    "unknown multivector storage option '{other}'"
                )));
            }
        }
        Ok(())
    }

    fn set_pq_option(&mut self, key: &str, value: &str) -> Result<bool> {
        match key {
            "SUBSPACES" => self.subspaces = Some(parse_u32(value, "SUBSPACES")?),
            "BITS" => self.bits = Some(parse_u32(value, "BITS")?),
            "COARSE_CENTROIDS" => self.coarse = Some(parse_u32(value, "COARSE_CENTROIDS")?),
            "NORMS" => self.norms = Some(parse_bool(value, "NORMS")?),
            "TRAIN_TOKENS" => self.train_tokens = Some(parse_u32(value, "TRAIN_TOKENS")?),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn finish(self) -> Result<MultiVectorCodec> {
        self.check_ranges()?;
        let storage = self.storage.unwrap_or(MultiVectorStorage::Raw);
        let mut codec = self.build_codec(storage);
        self.check_storage_rules(storage)?;
        if !storage.is_scalar() {
            codec.min = -1.0;
            codec.max = 1.0;
        }
        codec.validate()?;
        Ok(codec)
    }

    fn check_ranges(&self) -> Result<()> {
        if let Some(subspaces) = self.subspaces {
            if subspaces > u32::from(u16::MAX) {
                return Err(Error::Invalid(format!(
                    "multivector SUBSPACES={subspaces} is too large"
                )));
            }
        }
        if let Some(bits) = self.bits {
            if bits > u32::from(u8::MAX) {
                return Err(Error::Invalid(format!(
                    "multivector BITS={bits} is too large"
                )));
            }
        }
        Ok(())
    }

    fn check_storage_rules(&self, storage: MultiVectorStorage) -> Result<()> {
        let pq_option = self.subspaces.is_some()
            || self.bits.is_some()
            || self.coarse.is_some()
            || self.norms.is_some()
            || self.train_tokens.is_some();
        if pq_option && !storage.is_pq() {
            return Err(Error::Invalid(
                "SUBSPACES/BITS/COARSE_CENTROIDS/NORMS/TRAIN_TOKENS are only valid with \
                 STORAGE = PQ or IVFPQ"
                    .to_string(),
            ));
        }
        if !storage.is_scalar() && (self.min.is_some() || self.max.is_some()) {
            return Err(Error::Invalid(
                "MIN/MAX are only valid with STORAGE = SCALAR_U8 or SCALAR_U16".to_string(),
            ));
        }
        if storage == MultiVectorStorage::Pq && self.coarse.is_some() {
            return Err(Error::Invalid(
                "COARSE_CENTROIDS is only valid with STORAGE = IVFPQ".to_string(),
            ));
        }
        Ok(())
    }

    fn build_codec(&self, storage: MultiVectorStorage) -> MultiVectorCodec {
        let default_coarse = if storage == MultiVectorStorage::IvfPq {
            64
        } else {
            0
        };
        MultiVectorCodec {
            storage,
            min: self.min.unwrap_or(-1.0),
            max: self.max.unwrap_or(1.0),
            subspaces: self.subspaces.unwrap_or(8) as u16,
            bits: self.bits.unwrap_or(8) as u8,
            coarse_centroids: self.coarse.unwrap_or(default_coarse),
            norms: self.norms.unwrap_or(false),
            train_tokens: self.train_tokens.unwrap_or(65536),
        }
    }
}

fn parse_storage_option(value: &str) -> Result<MultiVectorStorage> {
    MultiVectorStorage::parse(value).ok_or_else(|| {
        Error::Invalid(format!(
            "unknown multivector storage codec '{value}' \
             (expected RAW, F16, BF16, SCALAR_U8, SCALAR_U16, PQ or IVFPQ)"
        ))
    })
}

fn parse_f32_option(value: &str, key: &str) -> Result<f32> {
    value
        .parse::<f32>()
        .map_err(|_| Error::Invalid(format!("invalid multivector {key} value '{value}'")))
}

/// Appends the canonical `WITH (STORAGE=…)` suffix to a bare type text.
pub fn append_type_suffix(bare_type_text: &str, codec: MultiVectorCodec) -> String {
    let bare = bare_type_text.trim_end();
    if codec.is_raw() {
        return bare.to_string();
    }
    let mut out = format!("{bare} WITH (STORAGE={}", codec.storage.name());
    match codec.storage {
        MultiVectorStorage::ScalarU8 | MultiVectorStorage::ScalarU16 => {
            out.push_str(&format!(", MIN={}, MAX={}", codec.min, codec.max));
        }
        MultiVectorStorage::Pq => {
            out.push_str(&format!(
                ", SUBSPACES={}, BITS={}",
                codec.subspaces, codec.bits
            ));
            if codec.norms {
                out.push_str(", NORMS=TRUE");
            }
            out.push_str(&format!(", TRAIN_TOKENS={}", codec.train_tokens));
        }
        MultiVectorStorage::IvfPq => {
            out.push_str(&format!(
                ", SUBSPACES={}, BITS={}, COARSE_CENTROIDS={}",
                codec.subspaces, codec.bits, codec.coarse_centroids
            ));
            if codec.norms {
                out.push_str(", NORMS=TRUE");
            }
            out.push_str(&format!(", TRAIN_TOKENS={}", codec.train_tokens));
        }
        _ => {}
    }
    out.push(')');
    out
}

/// Bytes one token of `dim` elements occupies in the outline.
pub fn row_width(dim: usize, elem: i32, codec: MultiVectorCodec) -> Option<usize> {
    if codec.is_raw() {
        if elem == 0 {
            Some(dim.div_ceil(8))
        } else {
            dim.checked_mul(element_width(elem))
        }
    } else if codec.is_pq() {
        codec.validate_for_dim(dim).ok()?;
        Some(codec.token_width(dim))
    } else {
        dim.checked_mul(codec.storage.element_bytes())
    }
}

/// Encodes a row's tokens into the outline and returns the slot word
/// (`{count:16; offset:48}`). `RAW` delegates to the reference packer.
///
/// Trained PQ codecs require the column's codebook; it may be omitted only for
/// an empty row (which encodes no bytes).
#[allow(clippy::too_many_arguments)]
pub fn encode_body(
    vectors: &[Vec<f64>],
    dim: usize,
    elem: i32,
    codec: MultiVectorCodec,
    codebook: Option<&MultiVectorCodebook>,
    outline: &mut Vec<u8>,
) -> Result<[u8; 8]> {
    if !codec.storage.supports_element(elem) {
        return Err(Error::Invalid(format!(
            "multivector codec {} requires a floating-point element type",
            codec.storage.name()
        )));
    }
    codec.validate()?;
    let offset = outline.len() as u64;
    let count = vectors.len();
    if codec.is_raw() {
        let body = pack_tensor_body(vectors, dim, elem);
        outline.extend_from_slice(&body);
        return Ok(storage_slot(count, offset));
    }
    if codec.is_pq() {
        encode_pq_body(vectors, dim, codec, codebook, outline, offset)?;
        return Ok(storage_slot(count, offset));
    }
    let width = codec.storage.element_bytes();
    let token_bytes = dim
        .checked_mul(width)
        .ok_or_else(|| Error::Invalid("multivector row is too wide".to_string()))?;
    reserve_row_bytes(outline, count, token_bytes)?;
    encode_scalar_elements(vectors, dim, codec, outline);
    Ok(storage_slot(count, offset))
}

fn encode_pq_body(
    vectors: &[Vec<f64>],
    dim: usize,
    codec: MultiVectorCodec,
    codebook: Option<&MultiVectorCodebook>,
    outline: &mut Vec<u8>,
    offset: u64,
) -> Result<()> {
    codec.validate_for_dim(dim)?;
    if vectors.is_empty() {
        return Ok(());
    }
    let codebook = codebook.ok_or_else(|| {
        Error::Invalid(format!(
            "multivector {} column has no trained codebook",
            codec.storage.name()
        ))
    })?;
    if !codebook.matches(codec, dim) {
        return Err(Error::Invalid(format!(
            "multivector {} codebook does not match the column codec (dimension {dim}, \
             SUBSPACES={}, BITS={})",
            codec.storage.name(),
            codec.subspaces,
            codec.bits
        )));
    }
    let token_bytes = codec.token_width(dim);
    reserve_row_bytes(outline, vectors.len(), token_bytes)?;
    let mut work = vec![0.0f32; dim];
    let mut residual = vec![0.0f32; dim];
    for vector in vectors {
        work.fill(0.0);
        for (slot, value) in work.iter_mut().zip(vector.iter()) {
            *slot = *value as f32;
        }
        codebook.encode_token(&work, dim, &mut residual, outline)?;
    }
    let _ = offset;
    Ok(())
}

fn encode_scalar_elements(
    vectors: &[Vec<f64>],
    dim: usize,
    codec: MultiVectorCodec,
    outline: &mut Vec<u8>,
) {
    let range = codec.max - codec.min;
    for vector in vectors {
        for k in 0..dim {
            let v = vector.get(k).copied().unwrap_or(0.0) as f32;
            encode_scalar_element(v, codec, range, outline);
        }
    }
}

fn encode_scalar_element(v: f32, codec: MultiVectorCodec, range: f32, outline: &mut Vec<u8>) {
    match codec.storage {
        MultiVectorStorage::Raw | MultiVectorStorage::Pq | MultiVectorStorage::IvfPq => {
            unreachable!("handled above")
        }
        MultiVectorStorage::F16 => {
            outline.extend_from_slice(&f32_to_f16_bits(v).to_le_bytes());
        }
        MultiVectorStorage::BFloat16 => {
            let bits = (v.to_bits() >> 16) as u16;
            outline.extend_from_slice(&bits.to_le_bytes());
        }
        MultiVectorStorage::ScalarU8 => {
            let q = quantize_unit(v, codec.min, range, 255.0).min(255.0);
            outline.push(q as u8);
        }
        MultiVectorStorage::ScalarU16 => {
            let q = quantize_unit(v, codec.min, range, 65535.0);
            outline.extend_from_slice(&(q as u16).to_le_bytes());
        }
    }
}

fn quantize_unit(v: f32, min: f32, range: f32, levels: f32) -> f32 {
    if !v.is_finite() {
        return 0.0;
    }
    let unit = ((v - min) / range).clamp(0.0, 1.0);
    (unit * levels + 0.5).floor().clamp(0.0, levels)
}

fn reserve_row_bytes(outline: &mut Vec<u8>, count: usize, token_bytes: usize) -> Result<()> {
    let total = count
        .checked_mul(token_bytes)
        .ok_or_else(|| Error::Invalid("multivector row is too large".to_string()))?;
    outline.try_reserve(total).map_err(|_| {
        Error::Storage(format!(
            "multivector codec cannot reserve {total} bytes for one row"
        ))
    })?;
    Ok(())
}

fn storage_slot(count: usize, offset: u64) -> [u8; 8] {
    super::format::varlen_count_offset_slot(count as u64, offset)
}

/// Decodes one row of `count` tokens into `out` as contiguous `f32`
/// (`count * dim` values). `out` is cleared first.
#[allow(clippy::too_many_arguments)]
pub fn decode_row_f32(
    outline: &[u8],
    offset: usize,
    count: usize,
    dim: usize,
    elem: i32,
    codec: MultiVectorCodec,
    codebook: Option<&MultiVectorCodebook>,
    out: &mut Vec<f32>,
) -> Option<()> {
    let token_width = row_width(dim, elem, codec)?;
    let total = count.checked_mul(token_width)?;
    let end = offset.checked_add(total)?;
    let bytes = outline.get(offset..end)?;
    out.clear();
    out.try_reserve(count.checked_mul(dim)?).ok()?;
    if codec.is_pq() {
        return decode_pq_row(bytes, token_width, count, dim, codec, codebook, out);
    }
    if codec.is_raw() {
        return decode_raw_row(bytes, token_width, count, dim, elem, out);
    }
    decode_scalar_row(bytes, token_width, count, dim, codec, out)
}

#[allow(clippy::too_many_arguments)]
fn decode_pq_row(
    bytes: &[u8],
    token_width: usize,
    count: usize,
    dim: usize,
    codec: MultiVectorCodec,
    codebook: Option<&MultiVectorCodebook>,
    out: &mut Vec<f32>,
) -> Option<()> {
    if count == 0 {
        return Some(());
    }
    let codebook = codebook?;
    if !codebook.matches(codec, dim) {
        return None;
    }
    for token in 0..count {
        let at = token * token_width;
        let slot = bytes.get(at..at + token_width)?;
        codebook.decode_token(slot, dim, out)?;
    }
    Some(())
}

fn decode_raw_row(
    bytes: &[u8],
    token_width: usize,
    count: usize,
    dim: usize,
    elem: i32,
    out: &mut Vec<f32>,
) -> Option<()> {
    if elem == 0 {
        return decode_bit_row(bytes, token_width, count, dim, out);
    }
    let width = element_width(elem);
    for token in 0..count {
        for k in 0..dim {
            let at = (token * dim + k) * width;
            let slot = bytes.get(at..at + width)?;
            out.push(read_embedding_element(slot, elem)? as f32);
        }
    }
    Some(())
}

fn decode_bit_row(
    bytes: &[u8],
    token_width: usize,
    count: usize,
    dim: usize,
    out: &mut Vec<f32>,
) -> Option<()> {
    for token in 0..count {
        let base = token * token_width;
        for k in 0..dim {
            let byte = *bytes.get(base + k / 8)?;
            out.push(f32::from(byte & (1 << (k % 8)) != 0));
        }
    }
    Some(())
}

fn decode_scalar_row(
    bytes: &[u8],
    token_width: usize,
    count: usize,
    dim: usize,
    codec: MultiVectorCodec,
    out: &mut Vec<f32>,
) -> Option<()> {
    let width = codec.storage.element_bytes();
    let range = codec.max - codec.min;
    let scale = match codec.storage {
        MultiVectorStorage::ScalarU8 => range / 255.0,
        MultiVectorStorage::ScalarU16 => range / 65535.0,
        _ => 0.0,
    };
    for token in 0..count {
        let base = token * token_width;
        for k in 0..dim {
            let at = base + k * width;
            let slot = bytes.get(at..at + width)?;
            out.push(decode_scalar_element(slot, codec, scale)?);
        }
    }
    Some(())
}

fn decode_scalar_element(slot: &[u8], codec: MultiVectorCodec, scale: f32) -> Option<f32> {
    Some(match codec.storage {
        MultiVectorStorage::Raw | MultiVectorStorage::Pq | MultiVectorStorage::IvfPq => {
            unreachable!("handled above")
        }
        MultiVectorStorage::F16 => {
            let bits = u16::from_le_bytes(slot.try_into().ok()?);
            ::common::fp16::f16_bits_to_f32(bits)
        }
        MultiVectorStorage::BFloat16 => {
            let bits = u16::from_le_bytes(slot.try_into().ok()?);
            ::common::fp16::bf16_bits_to_f32(bits)
        }
        MultiVectorStorage::ScalarU8 => codec.min + f32::from(slot[0]) * scale,
        MultiVectorStorage::ScalarU16 => {
            let q = u16::from_le_bytes(slot.try_into().ok()?);
            codec.min + f32::from(q) * scale
        }
    })
}

/// MaxSim of one row against `query`, decoding straight from the outline.
///
/// A raw `FLOAT` row borrows its tokens in place; every other shape decodes
/// into `scratch` and scores the contiguous buffer.
#[allow(clippy::too_many_arguments)]
pub fn score_row(
    query: &[Vec<f32>],
    outline: &[u8],
    offset: usize,
    count: usize,
    dim: usize,
    elem: i32,
    codec: MultiVectorCodec,
    codebook: Option<&MultiVectorCodebook>,
    scratch: &mut Vec<f32>,
) -> Option<f32> {
    if codec.is_raw() && elem == 6 {
        if let Some(tokens) = super::fixed_f32::tensor_rows_f32(outline, offset, count, dim) {
            return Some(crate::simd::maxsim_f32_rows(query, &tokens));
        }
    }
    decode_row_f32(outline, offset, count, dim, elem, codec, codebook, scratch)?;
    Some(crate::simd::maxsim_f32_flat(query, scratch, dim))
}

/// A trained product-quantizer codebook for one `MULTIVECTOR` column.
#[derive(Clone, Debug, PartialEq)]
pub struct MultiVectorCodebook {
    pub dim: u32,
    pub subspaces: u16,
    pub bits: u8,
    /// Trained coarse centroid count (`0` for plain `PQ`).
    pub coarse_centroids: u32,
    pub norms: bool,
    /// `coarse_centroids * dim`, row-major.
    pub coarse: Vec<f32>,
    /// `subspaces * (1 << bits) * (dim / subspaces)`, row-major in subspace
    /// order (each subspace's centroid table is contiguous).
    pub pq: Vec<f32>,
}

impl MultiVectorCodebook {
    /// Whether this codebook was trained for `codec` at dimension `dim`.
    pub fn matches(&self, codec: MultiVectorCodec, dim: usize) -> bool {
        if !codec.is_pq() || self.dim as usize != dim {
            return false;
        }
        if self.subspaces != codec.subspaces || self.bits != codec.bits || self.norms != codec.norms
        {
            return false;
        }
        match codec.storage {
            MultiVectorStorage::Pq => self.coarse_centroids == 0,
            MultiVectorStorage::IvfPq => {
                self.coarse_centroids >= 1 && self.coarse_centroids <= codec.coarse_centroids
            }
            _ => false,
        }
    }

    pub fn codebook_bytes(&self, dim: usize) -> Result<Vec<u8>> {
        self.validate_layout(dim)?;
        let mut out = Vec::with_capacity(self.serialized_len());
        out.extend_from_slice(CODEBOOK_MAGIC);
        out.extend_from_slice(&CODEBOOK_VERSION.to_le_bytes());
        out.extend_from_slice(&self.dim.to_le_bytes());
        out.extend_from_slice(&self.subspaces.to_le_bytes());
        out.push(self.bits);
        out.push(u8::from(self.norms));
        out.extend_from_slice(&self.coarse_centroids.to_le_bytes());
        for value in &self.coarse {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in &self.pq {
            out.extend_from_slice(&value.to_le_bytes());
        }
        Ok(out)
    }

    fn serialized_len(&self) -> usize {
        8 + 4 + 4 + 2 + 1 + 1 + 4 + self.coarse.len() * 4 + self.pq.len() * 4
    }

    fn validate_layout(&self, dim: usize) -> Result<()> {
        let subspaces = usize::from(self.subspaces);
        let bits = usize::from(self.bits);
        if self.dim as usize != dim || subspaces == 0 || !matches!(bits, 4 | 8) {
            return Err(Error::Invalid(
                "multivector codebook has an invalid shape".to_string(),
            ));
        }
        if !dim.is_multiple_of(subspaces) {
            return Err(Error::Invalid(format!(
                "multivector codebook SUBSPACES={subspaces} does not divide dimension {dim}"
            )));
        }
        let expected_coarse = self.coarse_centroids as usize * dim;
        if self.coarse.len() != expected_coarse {
            return Err(Error::Invalid(
                "multivector codebook coarse table has the wrong length".to_string(),
            ));
        }
        let expected_pq = subspaces * (1usize << bits) * (dim / subspaces);
        if self.pq.len() != expected_pq {
            return Err(Error::Invalid(
                "multivector codebook product table has the wrong length".to_string(),
            ));
        }
        Ok(())
    }

    pub fn from_codebook_bytes(bytes: &[u8], codec: MultiVectorCodec, dim: usize) -> Result<Self> {
        if bytes.len() < 24 || &bytes[..8] != CODEBOOK_MAGIC {
            return Err(Error::Invalid(
                "multivector codebook file is not a v1 codebook".to_string(),
            ));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != CODEBOOK_VERSION {
            return Err(Error::Invalid(format!(
                "unsupported multivector codebook version {version}"
            )));
        }
        let stored_dim = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        if stored_dim != dim {
            return Err(Error::Invalid(format!(
                "multivector codebook dimension {stored_dim} does not match column dimension {dim}"
            )));
        }
        let subspaces = u16::from_le_bytes(bytes[16..18].try_into().unwrap());
        let bits = bytes[18];
        let norms = bytes[19] != 0;
        let coarse_centroids = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
        let mut at = 24usize;
        let coarse_len = coarse_centroids as usize * dim;
        let pq_len = usize::from(subspaces) * (1usize << bits) * (dim / usize::from(subspaces));
        let total = 24usize
            .checked_add(coarse_len.checked_mul(4).ok_or_else(|| {
                Error::Invalid("multivector codebook coarse table overflows".to_string())
            })?)
            .and_then(|n| n.checked_add(pq_len.checked_mul(4)?))
            .ok_or_else(|| Error::Invalid("multivector codebook size overflows".to_string()))?;
        if bytes.len() != total {
            return Err(Error::Invalid(format!(
                "multivector codebook length {} does not match its header ({total})",
                bytes.len()
            )));
        }
        let mut read_floats = |count: usize| -> Vec<f32> {
            let mut out = Vec::with_capacity(count);
            for _ in 0..count {
                out.push(f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()));
                at += 4;
            }
            out
        };
        let coarse = read_floats(coarse_len);
        let pq = read_floats(pq_len);
        let codebook = Self {
            dim: dim as u32,
            subspaces,
            bits,
            coarse_centroids,
            norms,
            coarse,
            pq,
        };
        codebook.validate_layout(dim)?;
        if !codebook.matches(codec, dim) {
            return Err(Error::Invalid(format!(
                "multivector codebook does not match the column codec {} \
                 (SUBSPACES={}, BITS={}, NORMS={})",
                codec.storage.name(),
                codec.subspaces,
                codec.bits,
                codec.norms
            )));
        }
        Ok(codebook)
    }

    /// Trains a codebook from token samples. Every sample must have `dim`
    /// values; fewer than the requested centroids are used when there are
    /// fewer samples.
    pub fn train(codec: MultiVectorCodec, dim: usize, samples: &[Vec<f32>]) -> Result<Self> {
        codec.validate_for_dim(dim)?;
        if !codec.is_pq() {
            return Err(Error::Invalid(
                "only PQ/IVFPQ columns train a multivector codebook".to_string(),
            ));
        }
        if samples.is_empty() {
            return Err(Error::Invalid(
                "cannot train a multivector codebook without any tokens".to_string(),
            ));
        }
        let n = samples.len();
        let subspaces = usize::from(codec.subspaces);
        let ksub = 1usize << codec.bits;
        let dsub = dim / subspaces;
        let mut work = Vec::with_capacity(n * dim);
        for sample in samples {
            for k in 0..dim {
                work.push(sample.get(k).copied().unwrap_or(0.0));
            }
            if codec.norms {
                let start = work.len() - dim;
                normalize_in_place(&mut work[start..]);
            }
        }

        let mut coarse_centroids = 0usize;
        let mut coarse = Vec::new();
        if codec.storage == MultiVectorStorage::IvfPq {
            let k = (codec.coarse_centroids as usize).min(n).max(1);
            coarse = kmeans_l2(&work, n, dim, k);
            coarse_centroids = k;
            // Replace each sample by its residual from the nearest centroid.
            let mut assignment = vec![0u32; n];
            assign_nearest(&work, n, dim, &coarse, k, &mut assignment);
            for (i, &cluster) in assignment.iter().enumerate() {
                let base = i * dim;
                let center = cluster as usize * dim;
                for d in 0..dim {
                    work[base + d] -= coarse[center + d];
                }
            }
        }

        let mut pq = vec![0.0f32; subspaces * ksub * dsub];
        let mut sub_work = Vec::new();
        for subspace in 0..subspaces {
            let offset = subspace * dsub;
            sub_work.clear();
            sub_work.reserve(n * dsub);
            for i in 0..n {
                sub_work.extend_from_slice(&work[i * dim + offset..i * dim + offset + dsub]);
            }
            let k = ksub.min(n).max(1);
            let trained = kmeans_l2(&sub_work, n, dsub, k);
            let base = subspace * ksub * dsub;
            pq[base..base + trained.len()].copy_from_slice(&trained);
        }

        let codebook = Self {
            dim: dim as u32,
            subspaces: codec.subspaces,
            bits: codec.bits,
            coarse_centroids: coarse_centroids as u32,
            norms: codec.norms,
            coarse,
            pq,
        };
        codebook.validate_layout(dim)?;
        Ok(codebook)
    }

    fn pq_layout(&self, dim: usize) -> (usize, usize, usize, usize) {
        let subspaces = usize::from(self.subspaces);
        let ksub = 1usize << self.bits;
        let code_bytes = (subspaces * usize::from(self.bits)).div_ceil(8);
        (subspaces, ksub, code_bytes, dim / subspaces)
    }

    fn encode_token(
        &self,
        vector: &[f32],
        dim: usize,
        residual: &mut [f32],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let (subspaces, ksub, code_bytes, dsub) = self.pq_layout(dim);
        let token_bytes = (if self.coarse_centroids > 0 { 4 } else { 0 })
            + code_bytes
            + if self.norms { 2 } else { 0 };
        let start = out.len();
        out.resize(start + token_bytes, 0);
        let token = &mut out[start..];

        let mut norm = 0.0f32;
        if self.norms {
            norm = vector.iter().take(dim).map(|v| v * v).sum::<f32>().sqrt();
        }
        if norm > 0.0 && norm.is_finite() {
            residual[..dim]
                .iter_mut()
                .zip(vector.iter().take(dim))
                .for_each(|(dst, src)| *dst = *src / norm);
        } else {
            residual[..dim].copy_from_slice(&vector[..dim]);
        }

        let mut code_at = 0usize;
        if self.coarse_centroids > 0 {
            let id = nearest_centroid(residual, dim, &self.coarse, self.coarse_centroids as usize);
            token[..4].copy_from_slice(&(id as u32).to_le_bytes());
            let center = id * dim;
            for d in 0..dim {
                residual[d] -= self.coarse[center + d];
            }
            code_at = 4;
        }

        let codes = &mut token[code_at..code_at + code_bytes];
        for subspace in 0..subspaces {
            let offset = subspace * dsub;
            let table = &self.pq[subspace * ksub * dsub..(subspace + 1) * ksub * dsub];
            let id = nearest_centroid(&residual[offset..offset + dsub], dsub, table, ksub);
            match self.bits {
                8 => codes[subspace] = id as u8,
                4 => {
                    let shift = (subspace % 2) * 4;
                    codes[subspace / 2] |= (id as u8) << shift;
                }
                _ => unreachable!("validated bits"),
            }
        }
        if self.norms {
            let at = code_at + code_bytes;
            token[at..at + 2].copy_from_slice(&f32_to_f16_bits(norm).to_le_bytes());
        }
        Ok(())
    }

    fn decode_token(&self, token: &[u8], dim: usize, out: &mut Vec<f32>) -> Option<()> {
        let (subspaces, ksub, code_bytes, dsub) = self.pq_layout(dim);
        let coarse_at = if self.coarse_centroids > 0 { 4 } else { 0 };
        let token_bytes = coarse_at + code_bytes + if self.norms { 2 } else { 0 };
        if token.len() != token_bytes {
            return None;
        }
        let start = out.len();
        out.resize(start + dim, 0.0);
        let dst = &mut out[start..];
        if self.coarse_centroids > 0 {
            let id = u32::from_le_bytes(token[..4].try_into().ok()?) as usize;
            if id >= self.coarse_centroids as usize {
                return None;
            }
            dst.copy_from_slice(&self.coarse[id * dim..(id + 1) * dim]);
        } else {
            dst.fill(0.0);
        }
        let codes = &token[coarse_at..coarse_at + code_bytes];
        for subspace in 0..subspaces {
            let id = match self.bits {
                8 => codes[subspace] as usize,
                4 => {
                    let shift = (subspace % 2) * 4;
                    (codes[subspace / 2] >> shift) as usize & 0x0f
                }
                _ => return None,
            };
            if id >= ksub {
                return None;
            }
            let base = subspace * ksub * dsub + id * dsub;
            let offset = subspace * dsub;
            for d in 0..dsub {
                dst[offset + d] += self.pq[base + d];
            }
        }
        if self.norms {
            let at = coarse_at + code_bytes;
            let bits = u16::from_le_bytes(token[at..at + 2].try_into().ok()?);
            let norm = ::common::fp16::f16_bits_to_f32(bits);
            for value in dst.iter_mut() {
                *value *= norm;
            }
        }
        Some(())
    }
}

fn normalize_in_place(vector: &mut [f32]) {
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 && norm.is_finite() {
        let inv = 1.0 / norm;
        for value in vector.iter_mut() {
            *value *= inv;
        }
    }
}

fn norm_sq(vector: &[f32]) -> f32 {
    crate::simd::dot_f32(vector, vector)
}

fn nearest_centroid(point: &[f32], dim: usize, table: &[f32], k: usize) -> usize {
    let point = &point[..dim];
    let point_norm = norm_sq(point);
    let mut best = 0usize;
    let mut best_distance = f32::INFINITY;
    for c in 0..k {
        let center = &table[c * dim..(c + 1) * dim];
        let dot = crate::simd::dot_f32(point, center);
        let distance = point_norm + norm_sq(center) - 2.0 * dot;
        if distance < best_distance {
            best_distance = distance;
            best = c;
        }
    }
    best
}

fn assign_nearest(
    points: &[f32],
    n: usize,
    dim: usize,
    centroids: &[f32],
    k: usize,
    assignment: &mut [u32],
) {
    let mut center_norms = Vec::with_capacity(k);
    for c in 0..k {
        center_norms.push(norm_sq(&centroids[c * dim..(c + 1) * dim]));
    }
    for i in 0..n {
        let point = &points[i * dim..(i + 1) * dim];
        let point_norm = norm_sq(point);
        let mut best = 0usize;
        let mut best_distance = f32::INFINITY;
        for c in 0..k {
            let center = &centroids[c * dim..(c + 1) * dim];
            let distance = point_norm + center_norms[c] - 2.0 * crate::simd::dot_f32(point, center);
            if distance < best_distance {
                best_distance = distance;
                best = c;
            }
        }
        assignment[i] = best as u32;
    }
}

/// Deterministic Lloyd k-means over row-major `samples` (`n * dim`).
fn kmeans_l2(samples: &[f32], n: usize, dim: usize, k: usize) -> Vec<f32> {
    debug_assert!(k >= 1 && k <= n && dim > 0);
    let mut centroids = vec![0.0f32; k * dim];
    seed_centroids(samples, n, dim, k, &mut centroids);

    let mut assignment = vec![0u32; n];
    let mut sums = vec![0.0f32; k * dim];
    let mut counts = vec![0u32; k];
    for _ in 0..KMEANS_ITERATIONS {
        assign_nearest(samples, n, dim, &centroids, k, &mut assignment);
        let moved = update_centroids(
            samples,
            n,
            dim,
            k,
            &assignment,
            &mut sums,
            &mut counts,
            &mut centroids,
        );
        if !moved {
            break;
        }
    }
    centroids
}

fn seed_centroids(samples: &[f32], n: usize, dim: usize, k: usize, centroids: &mut [f32]) {
    // Deterministic farthest-point seeding: start from the first sample, then
    // repeatedly pick the sample farthest from every chosen centroid.
    let mut min_distance = vec![f32::INFINITY; n];
    let mut chosen = vec![false; n];
    let mut next = 0usize;
    for c in 0..k {
        if c > 0 {
            let (best, _) = farthest_sample(&min_distance, &chosen);
            next = best;
        }
        chosen[next] = true;
        centroids[c * dim..(c + 1) * dim].copy_from_slice(&samples[next * dim..(next + 1) * dim]);
        let center = &samples[next * dim..(next + 1) * dim];
        update_min_distances(samples, n, dim, center, &chosen, &mut min_distance);
    }
}

fn farthest_sample(min_distance: &[f32], chosen: &[bool]) -> (usize, f32) {
    let mut best = 0usize;
    let mut best_distance = f32::NEG_INFINITY;
    for (i, distance) in min_distance.iter().enumerate() {
        if !chosen[i] && *distance > best_distance {
            best_distance = *distance;
            best = i;
        }
    }
    (best, best_distance)
}

fn update_min_distances(
    samples: &[f32],
    n: usize,
    dim: usize,
    center: &[f32],
    chosen: &[bool],
    min_distance: &mut [f32],
) {
    for i in 0..n {
        if chosen[i] {
            continue;
        }
        let point = &samples[i * dim..(i + 1) * dim];
        let distance = squared_distance(point, center);
        if distance < min_distance[i] {
            min_distance[i] = distance;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn update_centroids(
    samples: &[f32],
    n: usize,
    dim: usize,
    k: usize,
    assignment: &[u32],
    sums: &mut [f32],
    counts: &mut [u32],
    centroids: &mut [f32],
) -> bool {
    sums.fill(0.0);
    counts.fill(0);
    for (i, &cluster) in assignment.iter().enumerate() {
        let c = cluster as usize;
        counts[c] += 1;
        let row = &samples[i * dim..(i + 1) * dim];
        let dst = &mut sums[c * dim..(c + 1) * dim];
        for d in 0..dim {
            dst[d] += row[d];
        }
    }
    let mut moved = false;
    for c in 0..k {
        if counts[c] == 0 {
            continue;
        }
        let inv = 1.0 / counts[c] as f32;
        let dst = &mut centroids[c * dim..(c + 1) * dim];
        let src = &sums[c * dim..(c + 1) * dim];
        for d in 0..dim {
            let value = src[d] * inv;
            if (value - dst[d]).abs() > 1e-6 {
                moved = true;
            }
            dst[d] = value;
        }
    }
    let _ = n;
    moved
}

fn squared_distance(a: &[f32], b: &[f32]) -> f32 {
    let mut sum = 0.0f32;
    for (x, y) in a.iter().zip(b) {
        let d = x - y;
        sum += d * d;
    }
    sum
}

#[cfg(test)]
#[path = "multivector_tests_ut.rs"]
mod tests;
