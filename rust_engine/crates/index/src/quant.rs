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

//! Quantization estimators shared by the RaBitQ and SPANN stores.

/// Recovered inner product from the quantized code (`recover_ip`).
pub(crate) fn recover_ip(
    ip: f32,
    dim: usize,
    base_sum: f32,
    query_sum: f32,
    lower: f32,
    delta: f32,
) -> f32 {
    let inv_sqrt_d = 1.0 / (dim as f32).sqrt();
    let d = dim as f32;
    let p1 = inv_sqrt_d * 2.0 * delta * ip;
    let p2 = inv_sqrt_d * 2.0 * lower * base_sum;
    let p3 = inv_sqrt_d * delta * query_sum;
    let p4 = d * inv_sqrt_d * lower;
    p1 + p2 - p3 - p4
}

/// Recovered squared L2 from the recovered inner product.
pub(crate) fn recover_l2(ip: f32, base_norm: f32, query_norm: f32) -> f32 {
    base_norm * base_norm + query_norm * query_norm - 2.0 * base_norm * query_norm * ip
}
