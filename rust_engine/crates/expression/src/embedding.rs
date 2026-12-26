// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Display rendering for a typed `Value::Embedding`: only paths that actually
//! need text (`.slt`, CLI, export) call this; query results keep the raw bytes.

fn element_width(element_type: i32) -> usize {
    common::types::embedding_element_width(element_type)
}

/// Renders one stored embedding element the way the C++ `ToString` does:
/// integers exactly, floats with `std::format("{}")` (including FLOAT16 /
/// BFLOAT16 widened to `f32`).
pub fn embedding_element_text(bytes: &[u8], element_type: i32) -> Option<String> {
    match element_type {
        1 | 2 | 3 | 4 | 5 => integer_element_text(bytes, element_type),
        6 | 7 | 8 | 9 => float_element_text(bytes, element_type),
        _ => None,
    }
}

fn integer_element_text(bytes: &[u8], element_type: i32) -> Option<String> {
    Some(match element_type {
        1 => bytes.first().copied()?.to_string(),
        2 => (bytes.first().copied()? as i8).to_string(),
        3 => i16::from_le_bytes(bytes.try_into().ok()?).to_string(),
        4 => i32::from_le_bytes(bytes.try_into().ok()?).to_string(),
        5 => i64::from_le_bytes(bytes.try_into().ok()?).to_string(),
        _ => return None,
    })
}

fn float_element_text(bytes: &[u8], element_type: i32) -> Option<String> {
    Some(match element_type {
        6 => {
            let v = f32::from_le_bytes(bytes.try_into().ok()?);
            common::fmt_f32_cpp(v)
        }
        7 => {
            let v = f64::from_le_bytes(bytes.try_into().ok()?);
            common::fmt_f64_cpp(v)
        }
        8 => {
            let half = u16::from_le_bytes(bytes.try_into().ok()?);
            common::fmt_f32_cpp(common::fp16::f16_bits_to_f32(half))
        }
        9 => {
            let hi = u16::from_le_bytes(bytes.try_into().ok()?);
            common::fmt_f32_cpp(common::fp16::bf16_bits_to_f32(hi))
        }
        _ => return None,
    })
}

/// Renders a stored embedding cell the way the C++ `ToString` does.
pub(crate) fn render_embedding(dimension: usize, element_type: i32, bytes: &[u8]) -> String {
    if element_type == 0 {
        let mut out = String::with_capacity(dimension + 2);
        out.push('[');
        for k in 0..dimension {
            let Some(byte) = bytes.get(k / 8) else {
                break;
            };
            out.push(if byte & (1 << (k % 8)) != 0 { '1' } else { '0' });
        }
        out.push(']');
        return out;
    }
    let width = element_width(element_type);
    let mut parts = Vec::with_capacity(dimension);
    for k in 0..dimension {
        let at = k * width;
        let Some(slot) = bytes.get(at..at + width) else {
            break;
        };
        let Some(text) = embedding_element_text(slot, element_type) else {
            break;
        };
        parts.push(text);
    }
    format!("[{}]", parts.join(","))
}
