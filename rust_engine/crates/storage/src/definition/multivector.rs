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
//!
//! The slot's token count is unchanged; the outline payload per row is
//! `count * dim * element_width(codec)` bytes. Decoding produces `f32`, the
//! arithmetic type every MaxSim path uses, so a compact column is read
//! without rendering its row to text and parsing it back.

use super::format::{element_width, f32_to_f16_bits, pack_tensor_body, read_embedding_element};
use common::{Error, Result};

/// The physical encoding of a `MULTIVECTOR` column's outline payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MultiVectorStorage {
    #[default]
    Raw,
    F16,
    BFloat16,
    ScalarU8,
    ScalarU16,
}

impl MultiVectorStorage {
    pub fn name(self) -> &'static str {
        match self {
            Self::Raw => "RAW",
            Self::F16 => "F16",
            Self::BFloat16 => "BF16",
            Self::ScalarU8 => "SCALAR_U8",
            Self::ScalarU16 => "SCALAR_U16",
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
                _ => return None,
            },
        )
    }

    pub fn is_scalar(self) -> bool {
        matches!(self, Self::ScalarU8 | Self::ScalarU16)
    }

    /// Bytes one element occupies for this storage kind.
    pub fn element_bytes(self) -> usize {
        match self {
            Self::Raw => 0,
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

/// A resolved codec: the storage kind plus the affine range for scalar codecs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MultiVectorCodec {
    pub storage: MultiVectorStorage,
    pub min: f32,
    pub max: f32,
}

impl Eq for MultiVectorCodec {}

impl Default for MultiVectorCodec {
    fn default() -> Self {
        Self {
            storage: MultiVectorStorage::Raw,
            min: -1.0,
            max: 1.0,
        }
    }
}

impl MultiVectorCodec {
    pub fn raw() -> Self {
        Self::default()
    }

    pub fn is_raw(self) -> bool {
        self.storage == MultiVectorStorage::Raw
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
        Ok(())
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

/// Parses the inside of `WITH ( … )` for a multivector column.
pub fn parse_type_options(inner: &str) -> Result<MultiVectorCodec> {
    let mut storage = None;
    let mut min: Option<f32> = None;
    let mut max: Option<f32> = None;
    for part in inner.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((key, value)) = part.split_once('=') else {
            return Err(Error::Invalid(format!(
                "multivector storage option '{part}' must be key = value"
            )));
        };
        let key = key.trim().to_ascii_uppercase();
        let value = value.trim().trim_matches(['\'', '"']);
        match key.as_str() {
            "STORAGE" => {
                if storage.is_some() {
                    return Err(Error::Invalid(
                        "duplicate multivector STORAGE option".to_string(),
                    ));
                }
                storage = Some(MultiVectorStorage::parse(value).ok_or_else(|| {
                    Error::Invalid(format!(
                        "unknown multivector storage codec '{value}' \
                         (expected RAW, F16, BF16, SCALAR_U8 or SCALAR_U16)"
                    ))
                })?);
            }
            "MIN" => {
                let parsed = value.parse::<f32>().map_err(|_| {
                    Error::Invalid(format!("invalid multivector MIN value '{value}'"))
                })?;
                min = Some(parsed);
            }
            "MAX" => {
                let parsed = value.parse::<f32>().map_err(|_| {
                    Error::Invalid(format!("invalid multivector MAX value '{value}'"))
                })?;
                max = Some(parsed);
            }
            other => {
                return Err(Error::Invalid(format!(
                    "unknown multivector storage option '{other}'"
                )));
            }
        }
    }
    let mut codec = MultiVectorCodec {
        storage: storage.unwrap_or(MultiVectorStorage::Raw),
        min: min.unwrap_or(-1.0),
        max: max.unwrap_or(1.0),
    };
    if !codec.storage.is_scalar() && (min.is_some() || max.is_some()) {
        return Err(Error::Invalid(
            "MIN/MAX are only valid with STORAGE = SCALAR_U8 or SCALAR_U16".to_string(),
        ));
    }
    if codec.is_raw() {
        codec.min = -1.0;
        codec.max = 1.0;
    }
    codec.validate()?;
    Ok(codec)
}

/// Appends the canonical `WITH (STORAGE=…)` suffix to a bare type text.
pub fn append_type_suffix(bare_type_text: &str, codec: MultiVectorCodec) -> String {
    let bare = bare_type_text.trim_end();
    if codec.is_raw() {
        return bare.to_string();
    }
    let mut out = format!("{bare} WITH (STORAGE={}", codec.storage.name());
    if codec.storage.is_scalar() {
        out.push_str(&format!(", MIN={}, MAX={}", codec.min, codec.max));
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
    } else {
        dim.checked_mul(codec.storage.element_bytes())
    }
}

/// Encodes a row's tokens into the outline and returns the slot word
/// (`{count:16; offset:48}`). `RAW` delegates to the reference packer.
pub fn encode_body(
    vectors: &[Vec<f64>],
    dim: usize,
    elem: i32,
    codec: MultiVectorCodec,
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
    let width = codec.storage.element_bytes();
    let token_bytes = dim
        .checked_mul(width)
        .ok_or_else(|| Error::Invalid("multivector row is too wide".to_string()))?;
    let total = count
        .checked_mul(token_bytes)
        .ok_or_else(|| Error::Invalid("multivector row is too large".to_string()))?;
    outline.try_reserve(total).map_err(|_| {
        Error::Storage(format!(
            "multivector codec cannot reserve {total} bytes for one row"
        ))
    })?;
    let range = codec.max - codec.min;
    for vector in vectors {
        for k in 0..dim {
            let v = vector.get(k).copied().unwrap_or(0.0) as f32;
            match codec.storage {
                MultiVectorStorage::Raw => unreachable!("handled above"),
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
    }
    Ok(storage_slot(count, offset))
}

fn quantize_unit(v: f32, min: f32, range: f32, levels: f32) -> f32 {
    if !v.is_finite() {
        return 0.0;
    }
    let unit = ((v - min) / range).clamp(0.0, 1.0);
    (unit * levels + 0.5).floor().clamp(0.0, levels)
}

fn storage_slot(count: usize, offset: u64) -> [u8; 8] {
    super::format::varlen_count_offset_slot(count as u64, offset)
}

/// Decodes one row of `count` tokens into `out` as contiguous `f32`
/// (`count * dim` values). `out` is cleared first.
pub fn decode_row_f32(
    outline: &[u8],
    offset: usize,
    count: usize,
    dim: usize,
    elem: i32,
    codec: MultiVectorCodec,
    out: &mut Vec<f32>,
) -> Option<()> {
    let token_width = row_width(dim, elem, codec)?;
    let total = count.checked_mul(token_width)?;
    let end = offset.checked_add(total)?;
    let bytes = outline.get(offset..end)?;
    let values = count.checked_mul(dim)?;
    out.clear();
    out.try_reserve(values).ok()?;
    if codec.is_raw() {
        if elem == 0 {
            for token in 0..count {
                let base = token * token_width;
                for k in 0..dim {
                    let byte = *bytes.get(base + k / 8)?;
                    out.push(f32::from(byte & (1 << (k % 8)) != 0));
                }
            }
            return Some(());
        }
        let width = element_width(elem);
        for token in 0..count {
            for k in 0..dim {
                let at = (token * dim + k) * width;
                let slot = bytes.get(at..at + width)?;
                out.push(read_embedding_element(slot, elem)? as f32);
            }
        }
        return Some(());
    }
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
            let value = match codec.storage {
                MultiVectorStorage::Raw => unreachable!("handled above"),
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
            };
            out.push(value);
        }
    }
    Some(())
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
    scratch: &mut Vec<f32>,
) -> Option<f32> {
    if codec.is_raw() && elem == 6 {
        if let Some(tokens) = super::fixed_f32::tensor_rows_f32(outline, offset, count, dim) {
            return Some(crate::simd::maxsim_f32_rows(query, &tokens));
        }
    }
    decode_row_f32(outline, offset, count, dim, elem, codec, scratch)?;
    Some(crate::simd::maxsim_f32_flat(query, scratch, dim))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_suffix_round_trips() {
        for (text, want) in [
            ("MULTIVECTOR(FLOAT,4)", MultiVectorCodec::raw()),
            (
                "MULTIVECTOR(FLOAT,4) WITH (STORAGE=F16)",
                MultiVectorCodec {
                    storage: MultiVectorStorage::F16,
                    min: -1.0,
                    max: 1.0,
                },
            ),
            (
                "MULTIVECTOR(FLOAT,4) WITH (STORAGE=SCALAR_U8, MIN=-2, MAX=2)",
                MultiVectorCodec {
                    storage: MultiVectorStorage::ScalarU8,
                    min: -2.0,
                    max: 2.0,
                },
            ),
        ] {
            assert_eq!(codec_of_type_text(text).unwrap(), want, "{text}");
        }
        let bare = "MULTIVECTOR(FLOAT,4)";
        let codec = MultiVectorCodec {
            storage: MultiVectorStorage::ScalarU16,
            min: -1.5,
            max: 2.5,
        };
        let text = append_type_suffix(bare, codec);
        assert_eq!(
            text,
            "MULTIVECTOR(FLOAT,4) WITH (STORAGE=SCALAR_U16, MIN=-1.5, MAX=2.5)"
        );
        assert_eq!(codec_of_type_text(&text).unwrap(), codec);
        assert_eq!(bare_type_text(&text), bare);
    }

    #[test]
    fn compact_codecs_shrink_and_approximate_the_raw_row() {
        let dim = 3;
        let rows = vec![vec![0.25, -0.5, 1.0], vec![-1.0, 0.0, 0.75]];
        let raw = MultiVectorCodec::raw();
        let mut raw_body = Vec::new();
        let raw_slot = encode_body(&rows, dim, 6, raw, &mut raw_body).unwrap();
        assert_eq!(raw_body.len(), rows.len() * dim * 4);

        for codec in [
            MultiVectorCodec {
                storage: MultiVectorStorage::F16,
                min: -1.0,
                max: 1.0,
            },
            MultiVectorCodec {
                storage: MultiVectorStorage::BFloat16,
                min: -1.0,
                max: 1.0,
            },
            MultiVectorCodec {
                storage: MultiVectorStorage::ScalarU8,
                min: -1.0,
                max: 1.0,
            },
            MultiVectorCodec {
                storage: MultiVectorStorage::ScalarU16,
                min: -1.0,
                max: 1.0,
            },
        ] {
            let mut body = Vec::new();
            let slot = encode_body(&rows, dim, 6, codec, &mut body).unwrap();
            let word = u64::from_le_bytes(slot);
            assert_eq!((word & 0xffff) as usize, rows.len());
            assert_eq!((word >> 16) as usize, 0);
            let width = row_width(dim, 6, codec).unwrap();
            assert_eq!(body.len(), rows.len() * width);
            let mut decoded = Vec::new();
            decode_row_f32(&body, 0, rows.len(), dim, 6, codec, &mut decoded).unwrap();
            for (got, want) in decoded.iter().zip(rows.iter().flatten()) {
                assert!(
                    (got - *want as f32).abs() < 0.05,
                    "{}: {got} vs {want}",
                    codec.storage.name()
                );
            }
        }
        let _ = raw_slot;
    }

    #[test]
    fn raw_decode_matches_the_packed_bytes() {
        let dim = 2;
        let rows = vec![vec![1.25, -3.5], vec![0.0, 2.0]];
        let raw = MultiVectorCodec::raw();
        let mut body = Vec::new();
        encode_body(&rows, dim, 6, raw, &mut body).unwrap();
        let mut decoded = Vec::new();
        decode_row_f32(&body, 0, 2, dim, 6, raw, &mut decoded).unwrap();
        assert_eq!(decoded, vec![1.25, -3.5, 0.0, 2.0]);
    }

    #[test]
    fn scoring_uses_decoded_values() {
        let dim = 2;
        let query = vec![vec![1.0, 2.0]];
        let rows = vec![vec![0.5, 0.5], vec![-1.0, 0.25]];
        let codec = MultiVectorCodec {
            storage: MultiVectorStorage::F16,
            min: -1.0,
            max: 1.0,
        };
        let mut body = Vec::new();
        encode_body(&rows, dim, 6, codec, &mut body).unwrap();
        let mut scratch = Vec::new();
        let got = score_row(&query, &body, 0, 2, dim, 6, codec, &mut scratch).unwrap();
        assert!((got - 1.5).abs() < 1e-3, "{got}");
    }

    #[test]
    fn invalid_options_are_rejected() {
        assert!(parse_type_options("STORAGE=PQ").is_err());
        assert!(parse_type_options("STORAGE=SCALAR_U8, MIN=2, MAX=1").is_err());
        assert!(parse_type_options("STORAGE=F16, MIN=-1, MAX=1").is_err());
        assert!(parse_type_options("BOGUS=1").is_err());
    }
}
