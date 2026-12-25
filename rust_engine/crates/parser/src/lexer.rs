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

//! Hand-written lexer. Keywords are lexed as [`Token::Ident`]; the parser matches
//! them case-insensitively.

use common::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Ident(String),
    /// A name written in double quotes (`"a"`), which the reference's lexer
    /// returns as `IDENTIFIER` (`lexer.l:260-266`).
    ///
    /// Kept apart from [`Token::Str`] because the two are not interchangeable:
    /// `SELECT "a"` names a column, `SELECT 'a'` is the constant `a`. Positions
    /// that want a name accept either (a quoted name is also a legal name), and
    /// positions that want a value accept only [`Token::Str`].
    QuotedIdent(String),
    Int(i64),
    Float(f64),
    Str(String),
    Op(String),
    Comma,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Colon,
    Star,
    Semicolon,
    Eof,
}

/// True if the previous token ends a value (so `-`/`+` is a binary operator
/// rather than a sign).
fn prev_is_value(out: &[Token]) -> bool {
    matches!(
        out.last(),
        Some(
            Token::Ident(_)
                | Token::QuotedIdent(_)
                | Token::Int(_)
                | Token::Float(_)
                | Token::Str(_)
                | Token::RParen
                | Token::RBracket
        )
    )
}

pub fn tokenize(sql: &str) -> Result<Vec<Token>> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < len {
        i = lex_one(sql, bytes, i, &mut out)?;
    }
    out.push(Token::Eof);
    Ok(out)
}

fn single_char_token(b: u8) -> Option<Token> {
    Some(match b {
        b',' => Token::Comma,
        b'(' => Token::LParen,
        b')' => Token::RParen,
        b'[' => Token::LBracket,
        b']' => Token::RBracket,
        b'{' => Token::LBrace,
        b'}' => Token::RBrace,
        b':' => Token::Colon,
        b'*' => Token::Star,
        b';' => Token::Semicolon,
        b'.' => Token::Op(".".into()),
        _ => return None,
    })
}

fn skip_block_comment(bytes: &[u8], i: usize) -> Result<usize> {
    let len = bytes.len();
    let mut j = i + 2;
    loop {
        if j + 1 >= len {
            return Err(Error::Invalid("unterminated block comment".into()));
        }
        if bytes[j] == b'*' && bytes[j + 1] == b'/' {
            return Ok(j + 2);
        }
        j += 1;
    }
}

fn lex_quoted_identifier(sql: &str, bytes: &[u8], i: usize, out: &mut Vec<Token>) -> Result<usize> {
    let len = bytes.len();
    let start = i + 1;
    let mut j = start;
    while j < len && bytes[j] != b'"' {
        j += 1;
    }
    if j >= len {
        return Err(Error::Invalid("unterminated quoted identifier".into()));
    }
    out.push(Token::QuotedIdent(sql[start..j].to_owned()));
    Ok(j + 1)
}

fn lex_string(sql: &str, bytes: &[u8], i: usize, out: &mut Vec<Token>) -> Result<usize> {
    let len = bytes.len();
    let start = i + 1;
    let mut j = start;
    let mut escaped: Option<String> = None;
    let mut seg_start = start;
    loop {
        if j >= len {
            return Err(Error::Invalid("unterminated string literal".into()));
        }
        if bytes[j] == b'\'' {
            // `''` inside a literal is an escaped quote.
            if j + 1 < len && bytes[j + 1] == b'\'' {
                let buf = escaped.get_or_insert_with(String::new);
                buf.push_str(&sql[seg_start..j]);
                buf.push('\'');
                j += 2;
                seg_start = j;
                continue;
            }
            let s = match escaped {
                Some(mut buf) => {
                    buf.push_str(&sql[seg_start..j]);
                    buf
                }
                None => sql[start..j].to_owned(),
            };
            out.push(Token::Str(s));
            return Ok(j + 1);
        }
        j += 1;
    }
}

fn lex_number(sql: &str, bytes: &[u8], i: usize, out: &mut Vec<Token>) -> Result<usize> {
    let start = i;
    let (end, is_float) = scan_number_literal(bytes, i);
    let text = &sql[start..end];
    out.push(parse_number_token(text, is_float)?);
    Ok(end)
}

fn scan_number_literal(bytes: &[u8], i: usize) -> (usize, bool) {
    let start = if bytes[i] == b'-' { i + 1 } else { i };
    let (mut j, mut is_float) = scan_decimal_digits(bytes, start);
    // An exponent belongs to the literal: `1e-5`, `2.5E+3`. Without this the
    // array reader saw `1`, `e`, `-`, `5`.
    if j < bytes.len() && (bytes[j] == b'e' || bytes[j] == b'E') {
        if let Some(end) = scan_exponent_end(bytes, j) {
            j = end;
            is_float = true;
        }
    }
    (j, is_float)
}

fn scan_decimal_digits(bytes: &[u8], mut j: usize) -> (usize, bool) {
    let mut is_float = false;
    while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
        if bytes[j] == b'.' {
            is_float = true;
        }
        j += 1;
    }
    (j, is_float)
}

fn scan_exponent_end(bytes: &[u8], e_pos: usize) -> Option<usize> {
    let mut k = e_pos + 1;
    if k < bytes.len() && (bytes[k] == b'+' || bytes[k] == b'-') {
        k += 1;
    }
    if k >= bytes.len() || !bytes[k].is_ascii_digit() {
        return None;
    }
    while k < bytes.len() && bytes[k].is_ascii_digit() {
        k += 1;
    }
    Some(k)
}

fn parse_number_token(text: &str, is_float: bool) -> Result<Token> {
    if is_float {
        Ok(Token::Float(text.parse().map_err(|_| {
            Error::Invalid(format!("bad float {text}"))
        })?))
    } else {
        Ok(Token::Int(
            text.parse()
                .map_err(|_| Error::Invalid(format!("bad int {text}")))?,
        ))
    }
}

fn lex_word(sql: &str, bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start + sql[start..].chars().next().map_or(1, char::len_utf8);
    while i < len {
        if bytes[i] < 0x80 {
            if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' {
                i += 1;
            } else {
                break;
            }
        } else {
            let c = sql[i..].chars().next().unwrap();
            if c.is_alphanumeric() || c == '_' {
                i += c.len_utf8();
            } else {
                break;
            }
        }
    }
    i
}

fn lex_operator(sql: &str, bytes: &[u8], i: usize, out: &mut Vec<Token>) -> Option<usize> {
    let b = bytes[i];
    let next = bytes.get(i + 1).copied();
    match b {
        // `==` is accepted as an alias for `=`
        b'=' => {
            let step = if next == Some(b'=') { 2 } else { 1 };
            out.push(Token::Op("=".into()));
            Some(i + step)
        }
        b'!' if next == Some(b'=') => {
            out.push(Token::Op("!=".into()));
            Some(i + 2)
        }
        b'<' => {
            if next == Some(b'=') {
                out.push(Token::Op("<=".into()));
                Some(i + 2)
            } else if next == Some(b'>') {
                out.push(Token::Op("<>".into()));
                Some(i + 2)
            } else {
                out.push(Token::Op("<".into()));
                Some(i + 1)
            }
        }
        b'>' => {
            if next == Some(b'=') {
                out.push(Token::Op(">=".into()));
                Some(i + 2)
            } else {
                out.push(Token::Op(">".into()));
                Some(i + 1)
            }
        }
        b'+' | b'-' | b'/' | b'%' => {
            out.push(Token::Op(sql[i..i + 1].to_owned()));
            Some(i + 1)
        }
        _ => None,
    }
}

fn lex_non_ascii(sql: &str, bytes: &[u8], i: usize, out: &mut Vec<Token>) -> Result<usize> {
    let c = sql[i..].chars().next().unwrap();
    if c.is_whitespace() {
        return Ok(i + c.len_utf8());
    }
    if c.is_alphabetic() {
        let end = lex_word(sql, bytes, i);
        out.push(Token::Ident(sql[i..end].to_owned()));
        return Ok(end);
    }
    Err(Error::Invalid(format!("unexpected character '{c}'")))
}

fn lex_one(sql: &str, bytes: &[u8], i: usize, out: &mut Vec<Token>) -> Result<usize> {
    let b = bytes[i];
    if let Some(next) = lex_whitespace_or_punct(bytes, i, out)? {
        return Ok(next);
    }
    if let Some(next) = lex_comments_or_quotes(sql, bytes, i, out)? {
        return Ok(next);
    }
    if let Some(next) = lex_number_or_ident(sql, bytes, i, out)? {
        return Ok(next);
    }
    if let Some(next) = lex_operator(sql, bytes, i, out) {
        return Ok(next);
    }
    if b >= 0x80 {
        return lex_non_ascii(sql, bytes, i, out);
    }
    Err(Error::Invalid(format!(
        "unexpected character '{}'",
        b as char
    )))
}

fn lex_whitespace_or_punct(bytes: &[u8], i: usize, out: &mut Vec<Token>) -> Result<Option<usize>> {
    let b = bytes[i];
    if b.is_ascii_whitespace() || b == b'\x0b' {
        return Ok(Some(i + 1));
    }
    if let Some(token) = single_char_token(b) {
        out.push(token);
        return Ok(Some(i + 1));
    }
    Ok(None)
}

fn lex_comments_or_quotes(
    sql: &str,
    bytes: &[u8],
    i: usize,
    out: &mut Vec<Token>,
) -> Result<Option<usize>> {
    let len = bytes.len();
    let b = bytes[i];
    // A `--` comment runs to the end of the line, and `/* … */` to its closing
    // marker.
    if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
        let mut j = i + 2;
        while j < len && bytes[j] != b'\n' {
            j += 1;
        }
        return Ok(Some(j));
    }
    if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
        return skip_block_comment(bytes, i).map(Some);
    }
    if b == b'"' {
        return lex_quoted_identifier(sql, bytes, i, out).map(Some);
    }
    if b == b'\'' {
        return lex_string(sql, bytes, i, out).map(Some);
    }
    Ok(None)
}

fn lex_number_or_ident(
    sql: &str,
    bytes: &[u8],
    i: usize,
    out: &mut Vec<Token>,
) -> Result<Option<usize>> {
    let b = bytes[i];
    if b.is_ascii_digit()
        || (b == b'-'
            && bytes.get(i + 1).is_some_and(|c| c.is_ascii_digit())
            && !prev_is_value(out))
    {
        return lex_number(sql, bytes, i, out).map(Some);
    }
    if b.is_ascii_alphabetic() || b == b'_' {
        let end = lex_word(sql, bytes, i);
        out.push(Token::Ident(sql[i..end].to_owned()));
        return Ok(Some(end));
    }
    Ok(None)
}

#[cfg(test)]
#[path = "lexer_tests_ut.rs"]
mod tests;
