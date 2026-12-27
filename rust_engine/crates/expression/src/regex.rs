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

//! A compact backtracking regex used by the `regex(text, pattern)` predicate.
//!
//! Supported: literals, `.`, `*`, `+`, `?`, `{n}`, `{n,}`, `{n,m}`, alternation
//! `a|b`, groups `( … )` / `(?: … )`, character classes `[a-z]` / `[^…]`,
//! escapes `\s \d \w \S \D \W`, `\C` (any character), `\Q…\E` quoted
//! text and escaped literals, anchors `^` / `$`, and inline case flags
//! (`(?i)`, `(?i: … )`, `(?-i: … )`).

#[derive(Debug, Clone)]
enum Node {
    Char(char, bool),
    Any,
    Class(Vec<(char, char)>, bool, bool),
    Group(Vec<Vec<Node>>),
    Repeat(Box<Node>, usize, Option<usize>),
    Start,
    End,
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    ci: bool,
}

/// Returns `true` if `pattern` matches anywhere in `text`.
pub fn is_match(text: &str, pattern: &str) -> bool {
    let mut p = Parser {
        chars: pattern.chars().collect(),
        pos: 0,
        ci: false,
    };
    let alts = p.parse_alts(None);
    let hay: Vec<char> = text.chars().collect();
    let anchored = alts
        .iter()
        .all(|seq| matches!(seq.first(), Some(Node::Start)));
    if anchored {
        return !eval(seq_ref(&alts), &hay, 0, p.ci).is_empty();
    }
    for start in 0..=hay.len() {
        if !eval(seq_ref(&alts), &hay, start, p.ci).is_empty() {
            return true;
        }
    }
    false
}

fn seq_ref(alts: &[Vec<Node>]) -> &[Vec<Node>] {
    alts
}

fn whitespace_class() -> Vec<(char, char)> {
    vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')]
}

fn word_class() -> Vec<(char, char)> {
    vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')]
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    /// Parses alternatives until `end` (or end of input).
    fn parse_alts(&mut self, end: Option<char>) -> Vec<Vec<Node>> {
        let mut alts = vec![Vec::new()];
        while let Some(c) = self.peek() {
            if Some(c) == end {
                break;
            }
            if c == '|' {
                self.pos += 1;
                alts.push(Vec::new());
                continue;
            }
            if let Some(node) = self.parse_node() {
                alts.last_mut().unwrap().push(node);
            }
        }
        alts
    }

    fn parse_node(&mut self) -> Option<Node> {
        let c = self.peek()?;
        let atom = match c {
            '^' => {
                self.pos += 1;
                Node::Start
            }
            '$' => {
                self.pos += 1;
                Node::End
            }
            '.' => {
                self.pos += 1;
                Node::Any
            }
            '(' => {
                self.pos += 1;
                if self.peek() == Some('?') {
                    self.pos += 1;
                    return self.parse_group_extension();
                }
                return self.parse_normal_group();
            }
            '[' => return self.parse_class(),
            '\\' => return self.parse_escape(),
            c => {
                self.pos += 1;
                Node::Char(c, self.ci)
            }
        };
        Some(self.parse_quantifier(atom))
    }

    fn parse_normal_group(&mut self) -> Option<Node> {
        let inner = self.parse_alts(Some(')'));
        if self.peek() == Some(')') {
            self.pos += 1;
        }
        Some(self.parse_quantifier(Node::Group(inner)))
    }

    fn parse_group_extension(&mut self) -> Option<Node> {
        // Lookarounds are zero width in RE2; skip the group. This
        // port never used them, but skipping beats misparsing the
        // lookaround body as literal text.
        if matches!(self.peek(), Some('=') | Some('!')) {
            self.skip_group();
            return self.parse_node();
        }
        if self.peek() == Some('<') && matches!(self.chars.get(self.pos + 1), Some('=') | Some('!'))
        {
            self.skip_group();
            return self.parse_node();
        }
        self.parse_inline_flags()
    }

    fn parse_inline_flags(&mut self) -> Option<Node> {
        // Inline flags: `(?i)`, `(?i:…)`, `(?-i:…)`.
        let mut enable = true;
        let mut set_ci: Option<bool> = None;
        while let Some(c) = self.peek() {
            match c {
                'i' => {
                    set_ci = Some(enable);
                    self.pos += 1;
                }
                'm' | 's' | 'U' | 'R' | 'u' => self.pos += 1,
                '-' => {
                    enable = false;
                    self.pos += 1;
                }
                ':' | ')' => break,
                _ => break,
            }
        }
        match self.peek() {
            Some(':') => self.parse_flag_group(set_ci),
            Some(')') => {
                self.pos += 1;
                if let Some(v) = set_ci {
                    self.ci = v;
                }
                self.parse_node()
            }
            _ => {
                self.skip_group();
                self.parse_node()
            }
        }
    }

    fn parse_flag_group(&mut self, set_ci: Option<bool>) -> Option<Node> {
        self.pos += 1;
        let outer = self.ci;
        if let Some(v) = set_ci {
            self.ci = v;
        }
        let inner = self.parse_alts(Some(')'));
        self.ci = outer;
        if self.peek() == Some(')') {
            self.pos += 1;
        }
        Some(self.parse_quantifier(Node::Group(inner)))
    }

    fn parse_class(&mut self) -> Option<Node> {
        self.pos += 1;
        let neg = self.peek() == Some('^');
        if neg {
            self.pos += 1;
        }
        let mut ranges = Vec::new();
        while let Some(c) = self.peek() {
            if c == ']' {
                break;
            }
            self.pos += 1;
            let lo = if c == '\\' {
                self.escape_class().unwrap_or(c)
            } else {
                c
            };
            if self.peek() == Some('-') {
                self.pos += 1;
                if let Some(hi) = self.peek() {
                    self.pos += 1;
                    ranges.push((lo, hi));
                    continue;
                }
            }
            ranges.push((lo, lo));
        }
        if self.peek() == Some(']') {
            self.pos += 1;
        }
        Some(self.parse_quantifier(Node::Class(ranges, neg, self.ci)))
    }

    fn parse_escape(&mut self) -> Option<Node> {
        self.pos += 1;
        let c = self.peek()?;
        self.pos += 1;
        let atom = match c {
            's' => Node::Class(whitespace_class(), false, false),
            'S' => Node::Class(whitespace_class(), true, false),
            'd' => Node::Class(vec![('0', '9')], false, false),
            'D' => Node::Class(vec![('0', '9')], true, false),
            'w' => Node::Class(word_class(), false, false),
            'W' => Node::Class(word_class(), true, false),
            // `\C` matches any single character (RE2: any byte).
            'C' => Node::Any,
            // `\Q…\E` is literal text.
            'Q' => return self.parse_quoted_text(),
            c => Node::Char(c, self.ci),
        };
        Some(self.parse_quantifier(atom))
    }

    fn parse_quoted_text(&mut self) -> Option<Node> {
        let mut quoted = Vec::new();
        while self.pos < self.chars.len() {
            if self.chars[self.pos] == '\\' && self.chars.get(self.pos + 1) == Some(&'E') {
                self.pos += 2;
                break;
            }
            quoted.push(Node::Char(self.chars[self.pos], self.ci));
            self.pos += 1;
        }
        Some(self.parse_quantifier(Node::Group(vec![quoted])))
    }

    /// Consumes the body of a lookaround group whose opener was consumed.
    fn skip_group(&mut self) {
        let mut depth = 1i32;
        while let Some(c) = self.peek() {
            match c {
                '\\' => {
                    self.pos += 2;
                    continue;
                }
                '[' => {
                    self.pos += 1;
                    while let Some(c) = self.peek() {
                        self.pos += 1;
                        if c == ']' {
                            break;
                        }
                    }
                    continue;
                }
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        self.pos += 1;
                        return;
                    }
                }
                _ => {}
            }
            self.pos += 1;
        }
    }

    fn escape_class(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn parse_quantifier(&mut self, atom: Node) -> Node {
        match self.peek() {
            Some('*') => {
                self.pos += 1;
                Node::Repeat(Box::new(atom), 0, None)
            }
            Some('+') => {
                self.pos += 1;
                Node::Repeat(Box::new(atom), 1, None)
            }
            Some('?') => {
                self.pos += 1;
                Node::Repeat(Box::new(atom), 0, Some(1))
            }
            Some('{') => {
                let save = self.pos;
                self.pos += 1;
                let mut lo = String::new();
                while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                    lo.push(self.chars[self.pos]);
                    self.pos += 1;
                }
                if lo.is_empty() {
                    self.pos = save;
                    return atom;
                }
                let hi: Option<usize> = if self.peek() == Some(',') {
                    self.pos += 1;
                    let mut h = String::new();
                    while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                        h.push(self.chars[self.pos]);
                        self.pos += 1;
                    }
                    h.parse().ok() // empty => unbounded
                } else {
                    lo.parse().ok()
                };
                if self.peek() == Some('}') {
                    self.pos += 1;
                }
                let lo_n = lo.parse().unwrap_or(0);
                Node::Repeat(Box::new(atom), lo_n, hi)
            }
            _ => atom,
        }
    }
}

/// Applies an alternation, returning all reachable end positions.
fn eval(alts: &[Vec<Node>], text: &[char], start: usize, ci: bool) -> Vec<usize> {
    let mut out = Vec::new();
    for seq in alts {
        let mut positions = vec![start];
        for node in seq {
            let mut next = Vec::new();
            for &p in &positions {
                for e in apply(node, text, p, ci) {
                    if !next.contains(&e) {
                        next.push(e);
                    }
                }
            }
            positions = next;
            if positions.is_empty() {
                break;
            }
        }
        for p in positions {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

fn apply(node: &Node, text: &[char], pos: usize, ci: bool) -> Vec<usize> {
    match node {
        Node::Start => start_matches(pos),
        Node::End => end_matches(text, pos),
        Node::Char(c, ci) => char_matches(text, pos, *c, *ci),
        Node::Any => any_matches(text, pos),
        Node::Class(ranges, neg, ci) => class_matches(ranges, *neg, *ci, text, pos),
        Node::Group(alts) => eval(alts, text, pos, ci),
        Node::Repeat(inner, min, max) => apply_repeat(inner, *min, *max, text, pos, ci),
    }
}

fn start_matches(pos: usize) -> Vec<usize> {
    if pos == 0 {
        vec![pos]
    } else {
        Vec::new()
    }
}

fn end_matches(text: &[char], pos: usize) -> Vec<usize> {
    if pos == text.len() {
        vec![pos]
    } else {
        Vec::new()
    }
}

fn char_matches(text: &[char], pos: usize, expected: char, ci: bool) -> Vec<usize> {
    match text.get(pos) {
        Some(actual) if eq_char(*actual, expected, ci) => vec![pos + 1],
        _ => Vec::new(),
    }
}

fn any_matches(text: &[char], pos: usize) -> Vec<usize> {
    if pos < text.len() {
        vec![pos + 1]
    } else {
        Vec::new()
    }
}

fn class_matches(
    ranges: &[(char, char)],
    neg: bool,
    ci: bool,
    text: &[char],
    pos: usize,
) -> Vec<usize> {
    let Some(actual) = text.get(pos) else {
        return Vec::new();
    };
    let hit = ranges
        .iter()
        .any(|(lo, hi)| in_range(*actual, *lo, *hi, ci));
    if hit != neg {
        vec![pos + 1]
    } else {
        Vec::new()
    }
}

fn apply_repeat(
    inner: &Node,
    min: usize,
    max: Option<usize>,
    text: &[char],
    pos: usize,
    ci: bool,
) -> Vec<usize> {
    let limit = max.unwrap_or(usize::MAX);
    let mut results = Vec::new();
    let mut frontier = vec![pos];
    let mut count = 0usize;
    loop {
        if count >= min {
            push_unique(&mut results, &frontier);
        }
        if count >= limit {
            break;
        }
        let mut next = Vec::new();
        for &p in &frontier {
            for e in apply(inner, text, p, ci) {
                if e != p && !next.contains(&e) {
                    next.push(e);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
        count += 1;
    }
    results
}

fn push_unique(results: &mut Vec<usize>, values: &[usize]) {
    for p in values {
        if !results.contains(p) {
            results.push(*p);
        }
    }
}

fn in_range(c: char, lo: char, hi: char, ci: bool) -> bool {
    if c >= lo && c <= hi {
        return true;
    }
    if ci {
        for v in c.to_lowercase().chain(c.to_uppercase()) {
            if v >= lo && v <= hi {
                return true;
            }
        }
    }
    false
}

fn eq_char(a: char, b: char, ci: bool) -> bool {
    if a == b {
        return true;
    }
    if ci {
        return a.to_lowercase().eq(b.to_lowercase());
    }
    false
}

#[cfg(test)]
#[path = "regex_tests_ut.rs"]
mod tests;
