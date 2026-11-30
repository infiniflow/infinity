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

use super::*;

/// C++: `SmallFloat::Float122ToUInt16` (`smallfloat.cppm`).
/// C++ `SmallFloat::UInt16ToFloat122`: the inverse of [`float122_to_uint16`],
/// used by `RankFeatureDocIterator` to turn a posting's doc-payload back into
/// the feature weight.
pub fn uint16_to_float122(i: u16) -> f32 {
    // `SmallFloat::UInt16ToFloat122` returns 0 for b == 0; the formula below
    // would produce 0.25 for it, and the encoder maps every f <= 0 to 0, so
    // the pair disagreed on the zero weight.
    if i == 0 {
        return 0.0;
    }
    let bits = ((i as i32 + ((127 - 2) << 12)) << (23 - 12)) as u32;
    f32::from_bits(bits)
}

pub(crate) fn float122_to_uint16(f: f32) -> u16 {
    let bits = f.to_bits() as i32;
    let smallfloat = bits >> (23 - 12);
    let zero = (127 - 2) << 12;
    if smallfloat < zero {
        if bits <= 0 {
            0
        } else {
            1
        }
    } else if smallfloat >= zero + 0x10000 {
        0xFFFF
    } else {
        (smallfloat - zero) as u16
    }
}

/// C++: `RankFeaturesAnalyzer` (`rank_features_analyzer_impl.cpp`).
///
/// Emits every field of every object in a JSON array. The numeric value is
/// encoded into `Term::payload` exactly as the reference does.
#[derive(Debug, Clone, Copy, Default)]
pub struct RankFeaturesAnalyzer;

impl RankFeaturesAnalyzer {
    pub fn analyze(&self, input: &str) -> Vec<Term> {
        use expression::json::Json;

        let Some(Json::Arr(items)) = expression::json::parse(input) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut offset = 0u32;
        for item in items {
            let Json::Obj(fields) = item else {
                continue;
            };
            for (key, value) in fields {
                let value = match value {
                    Json::Int(value) => value as f32,
                    Json::Float(value) => value as f32,
                    _ => continue,
                };
                out.push(Term {
                    text: key,
                    word_offset: offset,
                    char_offset: 0,
                    end_offset: 0,
                    is_index: false,
                    payload: float122_to_uint16(value),
                });
                offset += 1;
            }
        }
        out
    }
}

#[cfg(test)]
mod smallfloat_tests {
    use super::{float122_to_uint16, uint16_to_float122};

    /// The zero weight survives the round trip.
    ///
    /// `UInt16ToFloat122(0)` is 0 in the reference (`smallfloat.cppm`); the
    /// arithmetic form alone produced 0.25, so a stored zero weight came back
    /// as a quarter and perturbed every rank-feature score.
    #[test]
    fn a_zero_weight_round_trips_to_zero() {
        assert_eq!(uint16_to_float122(0), 0.0);
        assert_eq!(float122_to_uint16(0.0), 0);
        // A non-zero weight still round-trips approximately.
        let encoded = float122_to_uint16(2.5);
        assert!((uint16_to_float122(encoded) - 2.5).abs() < 1e-3);
    }
}
