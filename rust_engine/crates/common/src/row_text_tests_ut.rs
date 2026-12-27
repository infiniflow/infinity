use super::*;

fn round_trip(cells: &[&str]) {
    let owned: Vec<String> = cells.iter().map(|c| c.to_string()).collect();
    let text = encode(&owned);
    let back = split(&text);
    assert_eq!(back.len(), cells.len(), "cells: {cells:?} text: {text:?}");
    for (got, want) in back.iter().zip(cells) {
        assert_eq!(got.as_ref(), *want, "text: {text:?}");
    }
    // The single-cell reader has to agree with the split reader.
    if cells.len() == 1 {
        assert_eq!(decode_single(&text).as_ref(), cells[0]);
    }
}

fn marked(text: &str) -> bool {
    text.starts_with(MARKER) && text.ends_with(MARKER)
}

#[test]
fn plain_rows_keep_the_old_form() {
    let cells = vec!["a".to_string(), "b".to_string()];
    assert_eq!(encode(&cells), "a\tb");
    assert!(!encode(&cells).starts_with(MARKER));
}

#[test]
fn a_tab_inside_a_cell_survives() {
    round_trip(&["path", "line one\n\tline two", "code"]);
    round_trip(&["\t", "\t\t", ""]);
}

#[test]
fn a_backslash_survives() {
    round_trip(&[r"C:\temp\new", r"a\tb", r"\\"]);
}

#[test]
fn empty_cells_keep_their_positions() {
    round_trip(&["", "", ""]);
    round_trip(&["", "x", ""]);
}

/// A first cell that begins with the marker used to be written plainly and
/// then read back as a marked row, which dropped it and unescaped the rest.
#[test]
fn a_first_cell_that_begins_with_the_marker_is_escaped() {
    round_trip(&["\u{1}plain-looking", "b"]);
    round_trip(&["\u{1}", ""]);
    round_trip(&["\u{1}1", "b"]);
    // Even a lone cell, where the plain form has no separator to protect.
    round_trip(&["\u{1}only"]);
}

/// A marker anywhere in a cell would be read as the closing marker.
#[test]
fn a_marker_inside_a_cell_is_escaped() {
    round_trip(&["a\u{1}b", "c"]);
    round_trip(&["a", "b\u{1}"]);
    round_trip(&["\u{1}", "\u{1}"]);
    let text = encode(&["a\u{1}b".to_string()]);
    assert_eq!(text.matches(MARKER).count(), 2, "text: {text:?}");
}

#[test]
fn a_row_of_old_data_is_read_unchanged() {
    // What an earlier build wrote: no marker, tabs are separators.
    let cells = split("varchar-one\t42\tvarchar-three");
    assert_eq!(cells.len(), 3);
    assert_eq!(cells[1].as_ref(), "42");
    assert!(!marked("varchar-one\t42\tvarchar-three"));
}

/// A plain row that merely starts with the marker is not unescaped: the
/// prologue and the terminator are both required, and the writer never
/// emits a marked row without them.
#[test]
fn a_plain_row_that_starts_with_the_marker_is_not_marked() {
    let text = "\u{1}legacy\tvalue";
    let cells = split(text);
    assert_eq!(cells.len(), 2, "text: {text:?}");
    assert_eq!(cells[0].as_ref(), "\u{1}legacy");
    assert_eq!(decode_single(text).as_ref(), text);
}

/// The prologue alone is not enough: a cell that carried the version byte
/// after the marker used to end the body early instead of the row's end.
#[test]
fn a_prologue_without_the_closing_marker_is_plain() {
    let cells = split("\u{1}1no-terminator");
    assert_eq!(cells.len(), 1);
    assert_eq!(cells[0].as_ref(), "\u{1}1no-terminator");
}
