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

//! Mandatory literal extraction from a `regex()` pattern.
//!
//! Port of the reference's `ExtractRegexLiteralRuns`
//! (`src/planner/optimizer/regex_literal_extractor.h`): the returned runs are
//! substrings every match must contain, so a full-text index can narrow the
//! candidates while the exact regular expression still verifies them. The
//! extractor only under-approximates: anything it cannot prove mandatory ends
//! the current run or abandons the pattern.

/// C++ `SPARSE_GRAM_DEFAULT_MIN`.
pub const SPARSE_GRAM_DEFAULT_MIN: u32 = 3;
/// C++ `SPARSE_GRAM_DEFAULT_MAX`.
pub const SPARSE_GRAM_DEFAULT_MAX: u32 = 12;
/// C++ `SPARSE_GRAM_DENSE_SPARSE_MIN`.
const SPARSE_GRAM_DENSE_SPARSE_MIN: u32 = 4;

#[derive(Clone, Copy)]
struct GroupFrame {
    runs_begin: usize,
    has_alternation: bool,
    case_insensitive: bool,
}

/// C++ `IsDenseCodePoint`: scripts whose single code point is already dense.
pub fn is_dense_code_point(cp: u32) -> bool {
    (0x3040..=0x30FF).contains(&cp)     // Hiragana, Katakana
        || (0x3400..=0x4DBF).contains(&cp) // CJK Ext. A
        || (0x4E00..=0x9FFF).contains(&cp) // CJK Unified
        || (0xAC00..=0xD7AF).contains(&cp) // Hangul
        || (0xF900..=0xFAFF).contains(&cp) // CJK Compatibility
        || (0x20000..=0x2FA1F).contains(&cp) // CJK Ext. B..F
}

fn is_unfoldable_cased(cp: u32) -> bool {
    cp >= 0x80 && !is_dense_code_point(cp)
}

/// C++ `SkipClass`: index just past the `]` closing the class at `open`.
fn skip_class(p: &[u8], open: usize) -> Option<usize> {
    let mut i = open + 1;
    if i < p.len() && p[i] == b'^' {
        i += 1;
    }
    if i < p.len() && p[i] == b']' {
        i += 1;
    }
    let mut depth = 1i32;
    while i < p.len() {
        match p[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// C++ `RepetitionEnd`: `(end, min_repeat)` for `{n}`, `{n,}` or `{n,m}`.
fn repetition_end(p: &[u8], open: usize) -> Option<(usize, u32)> {
    let mut i = open + 1;
    let digits = |i: &mut usize| -> Option<u32> {
        let start = *i;
        let mut value = 0u32;
        while *i < p.len() && p[*i].is_ascii_digit() {
            value = value * 10 + u32::from(p[*i] - b'0');
            *i += 1;
        }
        (*i > start).then_some(value)
    };
    let lower = digits(&mut i)?;
    if i < p.len() && p[i] == b',' {
        i += 1;
        let _ = digits(&mut i);
    }
    if i >= p.len() || p[i] != b'}' {
        return None;
    }
    Some((i + 1, lower))
}

/// The literal runs a pattern requires, in order of first appearance.
///
/// `allow_folded_index` mirrors the reference: a case-insensitive run can only
/// be required when the index stores ASCII-folded grams.
pub fn extract_regex_literal_runs(
    pattern: &str,
    case_insensitive: bool,
    allow_folded_index: bool,
) -> Vec<String> {
    Extractor::new(pattern.as_bytes(), case_insensitive, allow_folded_index).run()
}

struct Extractor<'a> {
    p: &'a [u8],
    allow_fold: bool,
    frames: Vec<GroupFrame>,
    collected: Vec<String>,
    run: String,
    ci: bool,
    last_atom_len: usize,
    run_open: bool,
    last_atom_is_group: bool,
    last_group_runs_begin: usize,
    after_quantifier: bool,
    top_level_alternation: bool,
}

impl<'a> Extractor<'a> {
    fn new(p: &'a [u8], case_insensitive: bool, allow_folded_index: bool) -> Self {
        Self {
            p,
            allow_fold: allow_folded_index,
            frames: Vec::new(),
            collected: Vec::new(),
            run: String::new(),
            ci: case_insensitive,
            last_atom_len: 0,
            run_open: false,
            last_atom_is_group: false,
            last_group_runs_begin: 0,
            after_quantifier: false,
            top_level_alternation: false,
        }
    }

    fn flush(&mut self) {
        if !self.run.is_empty() {
            if self.ci && !self.allow_fold {
                // The index has no folded terms; nothing in this run can be
                // required without risking a missed match.
            } else if !self.ci {
                self.collected.push(std::mem::take(&mut self.run));
            } else {
                // Keep only what ASCII folding can answer for: caseless code
                // points stay verbatim, cased non-ASCII splits the run.
                let text = std::mem::take(&mut self.run);
                let mut piece = String::new();
                for ch in text.chars() {
                    if is_unfoldable_cased(ch as u32) {
                        if !piece.is_empty() {
                            self.collected.push(std::mem::take(&mut piece));
                        }
                    } else if ch.is_ascii_uppercase() {
                        piece.push(ch.to_ascii_lowercase());
                    } else {
                        piece.push(ch);
                    }
                }
                if !piece.is_empty() {
                    self.collected.push(piece);
                }
            }
            self.run.clear();
        }
        self.run_open = false;
        self.last_atom_len = 0;
        self.last_atom_is_group = false;
    }

    fn push_atom(&mut self, text: &[u8]) {
        // Only ASCII escapes reach here; literal code points are pushed by
        // `push_char`.
        for &b in text {
            self.run.push(b as char);
        }
        self.last_atom_len = text.len();
        self.run_open = true;
        self.last_atom_is_group = false;
    }

    fn push_char(&mut self, ch: char) {
        self.run.push(ch);
        self.last_atom_len = ch.len_utf8();
        self.run_open = true;
        self.last_atom_is_group = false;
    }

    fn bail(&self) -> Vec<String> {
        Vec::new()
    }

    fn run(mut self) -> Vec<String> {
        let p = self.p;
        let mut i = 0usize;
        while i < p.len() {
            let Some(next) = self.step(p, i) else {
                return self.bail();
            };
            i = next;
        }
        if !self.frames.is_empty() {
            return self.bail();
        }
        self.flush();
        if self.top_level_alternation {
            return self.bail();
        }
        std::mem::take(&mut self.collected)
    }

    fn step(&mut self, p: &'a [u8], i: usize) -> Option<usize> {
        match p[i] {
            b'\\' => self.step_escape(p, i),
            b'[' => self.step_class(p, i),
            b'(' => self.step_group(p, i),
            b')' => self.step_close_group(i),
            b'|' => self.step_alternation(i),
            b'*' | b'?' | b'+' | b'{' => self.step_quantifier(p, i),
            b'.' | b'^' | b'$' => {
                self.flush();
                self.after_quantifier = false;
                Some(i + 1)
            }
            b'}' | b']' => {
                self.push_atom(&[p[i]]);
                self.after_quantifier = false;
                Some(i + 1)
            }
            _ => self.step_char(p, i),
        }
    }

    fn step_char(&mut self, p: &[u8], i: usize) -> Option<usize> {
        let ch = std::str::from_utf8(&p[i..])
            .ok()
            .and_then(|s| s.chars().next())?;
        self.push_char(ch);
        self.after_quantifier = false;
        Some(i + ch.len_utf8())
    }

    fn step_escape(&mut self, p: &[u8], i: usize) -> Option<usize> {
        if i + 1 >= p.len() {
            return None;
        }
        let next = p[i + 1];
        match next {
            b'd' | b'D' | b'w' | b'W' | b's' | b'S' | b'b' | b'B' | b'A' | b'z' | b'Z' | b'C' => {
                self.flush();
                self.after_quantifier = false;
                Some(i + 2)
            }
            b'1'..=b'9' | b'k' | b'g' | b'K' | b'G' => None,
            b'x' => self.step_escape_hex(p, i),
            b'Q' | b'E' | b'u' | b'p' | b'P' => None,
            b'n' | b'r' | b't' | b'f' | b'v' | b'a' => {
                let value = match next {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'f' => 0x0c,
                    b'v' => 0x0b,
                    _ => 0x07,
                };
                self.push_atom(&[value]);
                self.after_quantifier = false;
                Some(i + 2)
            }
            b'0' => None,
            _ => {
                self.push_atom(&[next]);
                self.after_quantifier = false;
                Some(i + 2)
            }
        }
    }

    fn step_escape_hex(&mut self, p: &[u8], i: usize) -> Option<usize> {
        let hex = |c: u8| -> Option<u32> {
            match c {
                b'0'..=b'9' => Some(u32::from(c - b'0')),
                b'a'..=b'f' => Some(u32::from(c - b'a' + 10)),
                b'A'..=b'F' => Some(u32::from(c - b'A' + 10)),
                _ => None,
            }
        };
        if i + 3 < p.len() {
            if let (Some(hi), Some(lo)) = (hex(p[i + 2]), hex(p[i + 3])) {
                let value = hi * 16 + lo;
                if value < 0x80 {
                    self.push_atom(&[value as u8]);
                    self.after_quantifier = false;
                    return Some(i + 4);
                }
            }
        }
        None
    }

    fn step_class(&mut self, p: &[u8], i: usize) -> Option<usize> {
        let end = skip_class(p, i)?;
        self.flush();
        self.after_quantifier = false;
        Some(end)
    }

    fn step_group(&mut self, p: &[u8], i: usize) -> Option<usize> {
        let mut group_open_len = 1usize;
        if i + 1 < p.len() && p[i + 1] == b'?' {
            if i + 2 >= p.len() {
                return None;
            }
            let kind = p[i + 2];
            if kind == b'=' || kind == b'!' {
                let end = Self::skip_lookahead(p, i)?;
                self.flush();
                self.after_quantifier = false;
                return Some(end);
            }
            if kind == b'<' {
                if i + 3 < p.len() && (p[i + 3] == b'=' || p[i + 3] == b'!') {
                    let end = Self::skip_lookbehind(p, i)?;
                    self.flush();
                    self.after_quantifier = false;
                    return Some(end);
                }
                return None;
            }
            if kind == b':' || kind == b'>' {
                group_open_len = 3;
            } else if matches!(kind, b'i' | b'm' | b's' | b'u' | b'U' | b'R' | b'-' | b'x') {
                return self.step_inline_flags(p, i);
            } else {
                return None;
            }
        }
        self.flush();
        self.frames.push(GroupFrame {
            runs_begin: self.collected.len(),
            has_alternation: false,
            case_insensitive: self.ci,
        });
        self.after_quantifier = false;
        Some(i + group_open_len)
    }

    fn skip_lookahead(p: &[u8], i: usize) -> Option<usize> {
        let mut depth = 1i32;
        let mut j = i + 2;
        while j < p.len() && depth > 0 {
            match p[j] {
                b'\\' => {
                    j += 2;
                    continue;
                }
                b'[' => {
                    j = skip_class(p, j)?;
                    continue;
                }
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        if depth != 0 {
            None
        } else {
            Some(j)
        }
    }

    fn skip_lookbehind(p: &[u8], i: usize) -> Option<usize> {
        let mut depth = 1i32;
        let mut j = i + 3;
        while j < p.len() && depth > 0 {
            match p[j] {
                b'\\' => {
                    j += 2;
                    continue;
                }
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        if depth != 0 {
            None
        } else {
            Some(j)
        }
    }

    fn step_inline_flags(&mut self, p: &[u8], i: usize) -> Option<usize> {
        // Inline flags: `x` changes how the rest is lexed, but the extractor
        // declines any pattern that turns it on.
        let mut j = i + 2;
        let mut enable = true;
        let mut saw_x = false;
        while j < p.len() && p[j] != b')' && p[j] != b':' {
            match p[j] {
                b'-' => enable = false,
                b'x' => saw_x = true,
                b'i' | b'm' | b's' | b'u' | b'U' | b'R' => {}
                _ => return None,
            }
            j += 1;
        }
        if j >= p.len() || saw_x {
            return None;
        }
        self.flush();
        let scoped = p[j] == b':';
        if scoped {
            self.frames.push(GroupFrame {
                runs_begin: self.collected.len(),
                has_alternation: false,
                case_insensitive: self.ci,
            });
        }
        let mut sets_case = false;
        let mut case_value = false;
        for &c in &p[i + 2..j] {
            if c == b'i' {
                sets_case = true;
                case_value = enable;
            }
        }
        if sets_case {
            self.ci = case_value;
        }
        self.after_quantifier = false;
        Some(j + 1)
    }

    fn step_close_group(&mut self, i: usize) -> Option<usize> {
        if let Some(frame) = self.frames.pop() {
            self.flush();
            self.ci = frame.case_insensitive;
            if frame.has_alternation {
                self.collected.truncate(frame.runs_begin);
            }
            self.last_atom_is_group = true;
            self.last_group_runs_begin = frame.runs_begin;
        }
        self.after_quantifier = false;
        Some(i + 1)
    }

    fn step_alternation(&mut self, i: usize) -> Option<usize> {
        self.flush();
        if let Some(frame) = self.frames.last_mut() {
            frame.has_alternation = true;
        } else {
            self.collected.clear();
            self.top_level_alternation = true;
        }
        self.after_quantifier = false;
        Some(i + 1)
    }

    fn step_quantifier(&mut self, p: &[u8], i: usize) -> Option<usize> {
        let ch = p[i];
        if self.after_quantifier && ch == b'?' {
            return Some(i + 1);
        }
        if self.after_quantifier && ch == b'+' {
            return None;
        }
        let mut min_repeat = 1u32;
        let mut next = i + 1;
        if ch == b'{' {
            match repetition_end(p, i) {
                Some((end, lower)) => {
                    min_repeat = lower;
                    next = end;
                }
                None => {
                    self.push_atom(b"{");
                    self.after_quantifier = false;
                    return Some(i + 1);
                }
            }
        }
        if ch == b'*' || ch == b'?' {
            min_repeat = 0;
        }
        if min_repeat == 0 {
            self.undo_zero_repeat();
        }
        self.flush();
        self.after_quantifier = true;
        Some(next)
    }

    fn undo_zero_repeat(&mut self) {
        if self.last_atom_is_group {
            if self.collected.len() > self.last_group_runs_begin {
                self.collected.truncate(self.last_group_runs_begin);
            }
        } else if self.run_open && self.last_atom_len > 0 {
            let keep = self.run.len().saturating_sub(self.last_atom_len);
            self.run.truncate(keep);
        }
    }
}

/// C++ `HasAnySparseGram`: whether the analyzer would emit a gram for `text`.
///
/// The boundary-bigram selection only narrows the windows further, so the
/// length/script test is a safe over-approximation: a run it accepts may still
/// produce no gram, but one it rejects never does.
pub fn has_any_sparse_gram(text: &str, min_n: u32, max_n: u32) -> bool {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return false;
    }
    let all_dense = chars.iter().all(|c| is_dense_code_point(*c as u32));
    let effective_min = if all_dense {
        min_n.max(SPARSE_GRAM_DENSE_SPARSE_MIN)
    } else {
        min_n
    };
    let len = chars.len() as u32;
    len >= effective_min && len <= max_n
}

/// Parse `sparsegram[-<min>[-<max>]][-fold]`.
///
/// C++: `ParseSparseGramAnalyzerName` (`common/utility/sparse_gram.h`). Every
/// byte after the family must belong to a `-`-introduced segment; a segment is
/// either `fold` or a decimal number no larger than 1024, at most two numbers
/// are accepted, and the resulting window must satisfy `min != 0` and
/// `max >= min` (defaults 3/12). An empty segment is a syntax error, the name
/// is matched case sensitively, and a third number is rejected.
pub fn parse_sparsegram_analyzer(name: &str) -> Option<(u32, u32, bool)> {
    const MAX_N: u32 = 1024;
    let rest = name.strip_prefix("sparsegram")?;
    let mut numbers = [0u32; 2];
    let mut number_count = 0usize;
    let mut fold = false;
    let mut rest = rest;
    while !rest.is_empty() {
        rest = rest.strip_prefix('-')?;
        let segment = match rest.find('-') {
            Some(dash) => {
                let segment = &rest[..dash];
                rest = &rest[dash..];
                segment
            }
            None => std::mem::take(&mut rest),
        };
        if segment == "fold" {
            fold = true;
            continue;
        }
        if segment.is_empty() || number_count >= 2 {
            return None;
        }
        let mut value = 0u32;
        for byte in segment.bytes() {
            if !byte.is_ascii_digit() {
                return None;
            }
            value = value * 10 + u32::from(byte - b'0');
            if value > MAX_N {
                return None;
            }
        }
        numbers[number_count] = value;
        number_count += 1;
    }
    let min_n = if number_count >= 1 {
        numbers[0]
    } else {
        SPARSE_GRAM_DEFAULT_MIN
    };
    let max_n = if number_count >= 2 {
        numbers[1]
    } else {
        SPARSE_GRAM_DEFAULT_MAX
    };
    if min_n == 0 || max_n < min_n {
        return None;
    }
    Some((min_n, max_n, fold))
}

#[cfg(test)]
#[path = "regex_literal_tests_ut.rs"]
mod tests;
