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

/// `std::mt19937` (the reference seeds it with 42).
///
/// The generator itself is standard; what matters is that the reference's
/// sequence is reproduced bit for bit, because the projection matrix is part
/// of the on-disk chunk.
#[derive(Debug, Clone)]
pub struct Mt19937 {
    state: [u32; 624],
    at: usize,
    spare: Option<f32>,
}

impl Mt19937 {
    pub fn new(seed: u32) -> Self {
        let mut state = [0u32; 624];
        state[0] = seed;
        for i in 1..624 {
            state[i] = 1_812_433_253u32
                .wrapping_mul(state[i - 1] ^ (state[i - 1] >> 30))
                .wrapping_add(i as u32);
        }
        Self {
            state,
            at: 624,
            spare: None,
        }
    }

    fn twist(&mut self) {
        for i in 0..624 {
            let y = (self.state[i] & 0x8000_0000) | (self.state[(i + 1) % 624] & 0x7fff_ffff);
            let mut next = self.state[(i + 397) % 624] ^ (y >> 1);
            if y & 1 != 0 {
                next ^= 0x9908_b0df;
            }
            self.state[i] = next;
        }
        self.at = 0;
    }

    pub fn next_u32(&mut self) -> u32 {
        if self.at >= 624 {
            self.twist();
        }
        let mut y = self.state[self.at];
        self.at += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^= y >> 18;
        y
    }

    /// libstdc++ `normal_distribution<float>` uses a polar draw and saves its pair.
    pub fn gaussian(&mut self) -> f32 {
        if let Some(sample) = self.spare.take() {
            return sample;
        }
        loop {
            let mut draw = || 2.0 * (self.next_u32() as f32 / 4_294_967_296.0f32) - 1.0;
            let x = draw();
            let y = draw();
            // The reference compiler contracts `x * x + y * y` to an FMA on
            // `x`; the projection matrix in the SMVE chunk depends on it.
            let r2 = x.mul_add(x, y * y);
            if r2 > 1.0 || r2 == 0.0 {
                continue;
            }
            let scale = (-2.0 * r2.ln() / r2).sqrt();
            self.spare = Some(x * scale);
            return y * scale;
        }
    }

    /// libstdc++ draws a canonical double for `bernoulli_distribution(0.5)`.
    pub fn bernoulli(&mut self) -> bool {
        let low = f64::from(self.next_u32());
        let high = f64::from(self.next_u32());
        high * 4_294_967_296.0 + low < 9_223_372_036_854_775_808.0
    }

    /// libstdc++ scales a full-width generator by multiply-high and rejects
    /// the incomplete interval to keep every output equally likely.
    pub fn uniform(&mut self, max_val: u32) -> u32 {
        if max_val == 0 {
            return 0;
        }
        let threshold = max_val.wrapping_neg() % max_val;
        loop {
            let product = u64::from(self.next_u32()) * u64::from(max_val);
            if product as u32 >= threshold {
                return (product >> 32) as u32;
            }
        }
    }
}
