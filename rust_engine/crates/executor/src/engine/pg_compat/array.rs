// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use super::{BindError, QueryError, Type};

pub struct ArrayShape {
    pub lower_bound: i32,
    pub length: i32,
}

/// Visit elements without retaining a second copy of the array. The subscript
/// is its PostgreSQL index, which need not start at one.
pub fn visit_array(
    value: &str,
    data_type: Type,
    mut visit: impl FnMut(i32, Option<&str>) -> Result<(), QueryError>,
) -> Result<ArrayShape, QueryError> {
    if data_type == Type::Int2Vector {
        return visit_int2_vector(value, &mut visit);
    }
    let (contents, lower_bound, expected) = array_parts(value)?;
    let mut length = 0_i32;
    if !contents.trim_ascii().is_empty() {
        length = visit_array_contents(contents, lower_bound, expected, &mut visit)?;
    }
    if expected.is_some_and(|expected| expected != length) {
        return Err(invalid_array());
    }
    Ok(ArrayShape {
        lower_bound,
        length,
    })
}

fn visit_int2_vector(
    value: &str,
    visit: &mut impl FnMut(i32, Option<&str>) -> Result<(), QueryError>,
) -> Result<ArrayShape, QueryError> {
    let mut length = 0_i32;
    for value in value.split_ascii_whitespace() {
        visit(length, Some(value))?;
        length = length.checked_add(1).ok_or_else(invalid_array)?;
    }
    Ok(ArrayShape {
        lower_bound: 0,
        length,
    })
}

fn visit_array_contents(
    contents: &str,
    lower_bound: i32,
    expected: Option<i32>,
    visit: &mut impl FnMut(i32, Option<&str>) -> Result<(), QueryError>,
) -> Result<i32, QueryError> {
    let mut chars = contents.chars().peekable();
    let mut length = 0_i32;
    loop {
        skip_whitespace(&mut chars);
        let (field, quoted, escaped) = read_array_field(&mut chars)?;
        if expected.is_some_and(|expected| length >= expected) {
            return Err(invalid_array());
        }
        let index = lower_bound.checked_add(length).ok_or_else(invalid_array)?;
        let value =
            (quoted || escaped || !field.eq_ignore_ascii_case("null")).then_some(field.as_str());
        visit(index, value)?;
        length = length.checked_add(1).ok_or_else(invalid_array)?;
        match chars.next() {
            None => return Ok(length),
            Some(',') => {}
            _ => return Err(invalid_array()),
        }
    }
}

fn skip_whitespace(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars.peek().is_some_and(char::is_ascii_whitespace) {
        chars.next();
    }
}

fn read_array_field(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<(String, bool, bool), QueryError> {
    let quoted = chars.next_if_eq(&'"').is_some();
    if quoted {
        let field = read_quoted_field(chars)?;
        skip_whitespace(chars);
        return Ok((field, true, false));
    }
    let (field, escaped) = read_unquoted_field(chars)?;
    Ok((field, false, escaped))
}

fn read_quoted_field(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<String, QueryError> {
    let mut field = String::new();
    loop {
        match chars.next() {
            Some('"') => return Ok(field),
            Some('\\') => field.push(chars.next().ok_or_else(invalid_array)?),
            Some(ch) => field.push(ch),
            None => return Err(invalid_array()),
        }
    }
}

fn read_unquoted_field(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<(String, bool), QueryError> {
    let mut field = String::new();
    let mut escaped = false;
    let mut unquoted_end = 0;
    while let Some(ch) = chars.next_if(|ch| *ch != ',') {
        match ch {
            '"' | '{' | '}' => return Err(invalid_array()),
            '\\' => {
                escaped = true;
                field.push(chars.next().ok_or_else(invalid_array)?);
                unquoted_end = field.len();
            }
            other => {
                field.push(other);
                if !other.is_ascii_whitespace() {
                    unquoted_end = field.len();
                }
            }
        }
    }
    field.truncate(unquoted_end);
    if field.is_empty() {
        return Err(invalid_array());
    }
    Ok((field, escaped))
}

fn array_parts(input: &str) -> Result<(&str, i32, Option<i32>), QueryError> {
    let mut value = input.trim_ascii();
    let mut lower_bound = 1;
    let mut length = None;
    if let Some(bounds) = value.strip_prefix('[') {
        let (bounds, data) = bounds.split_once(']').ok_or_else(invalid_array)?;
        let (lower, upper) = bounds.split_once(':').ok_or_else(invalid_array)?;
        let parse = |value: &str| {
            value
                .trim_ascii()
                .parse::<i32>()
                .map_err(|_| invalid_array())
        };
        lower_bound = parse(lower)?;
        let upper = parse(upper)?;
        length = upper
            .checked_sub(lower_bound)
            .and_then(|span| span.checked_add(1))
            .filter(|length| *length > 0);
        if length.is_none() {
            return Err(invalid_array());
        }
        value = data
            .trim_ascii_start()
            .strip_prefix('=')
            .ok_or_else(invalid_array)?
            .trim_ascii_start();
    }
    let contents = value
        .strip_prefix('{')
        .and_then(|value| value.strip_suffix('}'))
        .ok_or_else(invalid_array)?;
    Ok((contents, lower_bound, length))
}

fn invalid_array() -> QueryError {
    QueryError::new("22P02", "invalid one-dimensional PostgreSQL array")
}

/// Builds the canonical array text held in a bound Value. Checking length
/// before appending also caps binary arrays whose text form expands.
pub(super) struct ArrayText {
    output: String,
    vector: bool,
    length: i32,
}

impl ArrayText {
    pub(super) fn new(data_type: Type) -> Self {
        Self {
            output: String::new(),
            vector: data_type == Type::Int2Vector,
            length: 0,
        }
    }

    pub(super) fn push(&mut self, value: Option<&str>) -> Result<(), BindError> {
        let text = value.unwrap_or("NULL");
        let quote = value.is_some() && quote_element(text);
        let escapes = if quote {
            text.bytes()
                .filter(|byte| matches!(byte, b'"' | b'\\'))
                .count()
        } else {
            0
        };
        let width = text
            .len()
            .saturating_add(escapes)
            .saturating_add(usize::from(quote) * 2 + usize::from(self.length != 0));
        self.reserve(width)?;
        if self.length != 0 {
            self.output.push(if self.vector { ' ' } else { ',' });
        }
        write_element(&mut self.output, text, quote);
        self.length = self.length.checked_add(1).ok_or(BindError::ResourceLimit)?;
        Ok(())
    }

    pub(super) fn finish(mut self, lower_bound: i32) -> Result<String, BindError> {
        if self.vector {
            return Ok(self.output);
        }
        let prefix = if lower_bound != 1 && self.length != 0 {
            let upper = lower_bound
                .checked_add(self.length - 1)
                .ok_or(BindError::InvalidBinary)?;
            format!("[{lower_bound}:{upper}]={{")
        } else {
            "{".to_owned()
        };
        self.reserve(prefix.len() + 1)?;
        self.output.insert_str(0, &prefix);
        self.output.push('}');
        Ok(self.output)
    }

    fn reserve(&mut self, extra: usize) -> Result<(), BindError> {
        use super::parameters::BIND_VALUE_BYTES;

        let needed = self.output.len().saturating_add(extra);
        if needed > BIND_VALUE_BYTES {
            return Err(BindError::ResourceLimit);
        }
        if needed > self.output.capacity() {
            let capacity = needed
                .max(self.output.capacity().saturating_mul(2))
                .min(BIND_VALUE_BYTES);
            self.output
                .try_reserve_exact(capacity - self.output.len())
                .map_err(|_| BindError::ResourceLimit)?;
        }
        Ok(())
    }
}

fn quote_element(text: &str) -> bool {
    text.is_empty()
        || text.eq_ignore_ascii_case("NULL")
        || text.bytes().any(|byte| {
            byte.is_ascii_whitespace() || matches!(byte, b'{' | b'}' | b',' | b'"' | b'\\')
        })
}

fn write_element(output: &mut String, text: &str, quote: bool) {
    if !quote {
        output.push_str(text);
        return;
    }
    output.push('"');
    for ch in text.chars() {
        if matches!(ch, '\\' | '"') {
            output.push('\\');
        }
        output.push(ch);
    }
    output.push('"');
}

pub(super) fn name_array(names: &[String]) -> String {
    let mut output = String::from("{");
    for (index, name) in names.iter().enumerate() {
        if index != 0 {
            output.push(',');
        }
        write_element(&mut output, name, quote_element(name));
    }
    output.push('}');
    output
}
