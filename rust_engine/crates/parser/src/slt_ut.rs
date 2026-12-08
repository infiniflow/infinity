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

//! Every `test/sql/**/*.slt` file as a parser corpus.
//!
//! `corpora_ut` replays the reference's `tpch`/`hyrise` files, which cover the
//! shapes those tests happened to use. The `.slt` suite is the project's own
//! statement corpus - 200-odd files of `CREATE`/`ALTER`/`INSERT`/`SELECT`/
//! `COPY`/index DDL - and every line in it is a statement the engine is
//! expected to accept, so it is the widest parse-only net available without a
//! server.
//!
//! Only `statement` blocks are read: `query` blocks hold a `SELECT` followed by
//! expected rows, and the rows are not SQL.

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use crate::parse;

    fn sql_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../test/sql")
    }

    fn slt_files(dir: &Path, out: &mut Vec<PathBuf>) {
        // A directory the corpus is expected to hold must not be skipped: an
        // unreadable one would let the count checks pass without parsing it.
        let entries = fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("cannot read slt directory {}: {e}", dir.display()));
        for entry in entries {
            let entry =
                entry.unwrap_or_else(|e| panic!("cannot read an entry of {}: {e}", dir.display()));
            let path = entry.path();
            if path.is_dir() {
                slt_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "slt") {
                out.push(path);
            }
        }
    }

    /// The statements a `.slt` file declares with `statement ok`, up to the blank
    /// line that terminates the block.
    ///
    /// `statement error` blocks are skipped: they are statements the *engine* is
    /// expected to reject (a duplicate index, a bad option, a dangling comma),
    /// and which layer rejects them is not part of this test.
    ///
    /// The block boundary and line joining follow the conformance reader: a
    /// record ends only at a truly empty line (a whitespace-only line is part of
    /// the SQL), and the lines keep their own newlines, so an inline `--`
    /// comment does not swallow the line after it.
    fn ok_statements(text: &str) -> Vec<(usize, String)> {
        let mut out = Vec::new();
        let mut lines = text.lines().enumerate();
        while let Some((i, line)) = lines.next() {
            let Some(rest) = line.strip_prefix("statement ") else {
                continue;
            };
            // `statement ok`, and the runner's `statement ok retry N backoff …`
            // variant: the first word after `statement` is the expectation.
            let expect_ok = rest.split_whitespace().next() == Some("ok");
            let mut sql = String::new();
            for (_, l) in lines.by_ref() {
                if l.is_empty() {
                    break;
                }
                if !sql.is_empty() {
                    sql.push('\n');
                }
                sql.push_str(l);
            }
            if expect_ok && !sql.is_empty() {
                out.push((i + 1, sql));
            }
        }
        out
    }

    /// Every `statement ok` in the `.slt` suite parses.
    #[test]
    fn every_slt_statement_parses() {
        let mut files = Vec::new();
        slt_files(&sql_dir(), &mut files);
        assert!(files.len() > 100, "expected the slt suite, got {files:?}");
        files.sort();

        let mut parsed = 0usize;
        let mut failed = Vec::new();
        for file in &files {
            let text = fs::read_to_string(file).unwrap();
            for (line, sql) in ok_statements(&text) {
                match parse(&sql) {
                    Ok(_) => parsed += 1,
                    Err(e) => failed.push(format!(
                        "{}:{}: {sql}\n    {e}",
                        file.strip_prefix(sql_dir()).unwrap_or(file).display(),
                        line
                    )),
                }
            }
        }
        assert!(parsed > 1000, "expected a large corpus, parsed {parsed}");
        assert!(
            failed.is_empty(),
            "{} of {} statements did not parse:\n{}",
            failed.len(),
            parsed + failed.len(),
            failed.join("\n")
        );
    }
}
