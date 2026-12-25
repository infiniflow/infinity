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

//! Recursive-descent SQL parser (subset).

use common::{Error, LogicalType, Result};

use crate::ast::{
    AggFunc, BinOp, BoolOp, CmpOp, ColumnDef, Cte, ExplainKind, ExprAst, FlushKind, JoinClause,
    JoinKind, Literal, MatchClause, OrderKey, Predicate, SearchClause, SelectAgg, SelectItem,
    SparseStore, Statement,
};
use crate::lexer::{tokenize, Token};

/// Parses one projection (`c1`, `*`, `count(*)`, `abs(c1) AS a`) and rejects
/// anything after it. This is the entry point for a REST `output` entry.
///
/// A projection is not an expression: `*` and the aggregates are only accepted
/// by the select-list grammar, so they need this rather than [`parse_expr`].
pub fn parse_select_item(sql: &str) -> Result<(SelectItem, Option<String>)> {
    let mut p = Parser {
        toks: tokenize(sql)?,
        pos: 0,
    };
    let (mut items, mut aliases) = p.select_items()?;
    if p.peek() != &Token::Eof {
        return Err(Error::Invalid(format!(
            "parse error near {:?}: unexpected trailing input",
            p.peek()
        )));
    }
    if items.len() != 1 {
        return Err(Error::Invalid(format!(
            "expected one select item, got {}",
            items.len()
        )));
    }
    Ok((items.remove(0), aliases.pop().flatten()))
}

/// Parses zero or more `;`-separated statements.
pub fn parse(sql: &str) -> Result<Vec<Statement>> {
    let mut p = Parser {
        toks: tokenize(sql)?,
        pos: 0,
    };
    let mut out = Vec::new();
    loop {
        while p.peek() == &Token::Semicolon {
            p.advance();
        }
        if p.peek() == &Token::Eof {
            break;
        }
        out.push(p.statement()?);
        if p.peek() == &Token::Semicolon {
            p.advance();
        }
    }
    Ok(out)
}

/// Parses **exactly one** statement and rejects trailing input.
///
/// A front end that carries a fragment of SQL (a REST `filter` string, an SDK
/// `where` expression) parses it with this, then builds its request as an AST.
/// [`parse`] accepts `a; b` and would let the fragment smuggle a second
/// statement into a request that only ever meant to filter rows.
pub fn parse_one(sql: &str) -> Result<Statement> {
    let mut p = Parser {
        toks: tokenize(sql)?,
        pos: 0,
    };
    while p.peek() == &Token::Semicolon {
        p.advance();
    }
    if p.peek() == &Token::Eof {
        return Err(Error::Invalid("parse error: empty statement".into()));
    }
    let stmt = p.statement()?;
    while p.peek() == &Token::Semicolon {
        p.advance();
    }
    if p.peek() != &Token::Eof {
        return Err(Error::Invalid(format!(
            "parse error near {:?}: unexpected trailing input",
            p.peek()
        )));
    }
    Ok(stmt)
}

/// Parses a bare boolean expression as a `WHERE` predicate, rejecting anything
/// after it. This is the entry point for a filter the client sent as text.
///
/// Only end-of-input is accepted here, not `;`: a filter is a fragment, never a
/// statement, so `c1 = 1; DROP TABLE t` must fail rather than stop at the
/// semicolon and run the rest as a second statement.
pub fn parse_predicate(sql: &str) -> Result<Predicate> {
    let mut p = Parser {
        toks: tokenize(sql)?,
        pos: 0,
    };
    let pred = p.predicate()?;
    if p.peek() != &Token::Eof {
        return Err(Error::Invalid(format!(
            "parse error near {:?}: unexpected trailing input",
            p.peek()
        )));
    }
    Ok(pred)
}

/// Parses a bare expression (a projection or a `SET col = <expr>` value),
/// rejecting anything after it. End-of-input only, for the same reason
/// [`parse_predicate`] takes no `;`.
pub fn parse_expr(sql: &str) -> Result<ExprAst> {
    let mut p = Parser {
        toks: tokenize(sql)?,
        pos: 0,
    };
    let e = p.expr()?;
    if p.peek() != &Token::Eof {
        return Err(Error::Invalid(format!(
            "parse error near {:?}: unexpected trailing input",
            p.peek()
        )));
    }
    Ok(e)
}

struct Parser {
    toks: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.toks[self.pos]
    }
    fn advance(&mut self) -> Token {
        let t = self.toks[self.pos].clone();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }
    fn err<T>(&self, msg: &str) -> Result<T> {
        Err(Error::Invalid(format!(
            "parse error near {:?}: {msg}",
            self.peek()
        )))
    }
    fn eat_kw(&mut self, kw: &str) -> bool {
        if let Token::Ident(s) = self.peek() {
            if s.eq_ignore_ascii_case(kw) {
                self.advance();
                return true;
            }
        }
        false
    }
    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            self.err(&format!("expected keyword {kw}"))
        }
    }
    /// The remaining tokens of a tolerated statement, rendered as words
    /// (`SET …`, `PRAGMA …`, and a `FLUSH` target this parser does not know).
    fn rest_words(&mut self) -> Vec<String> {
        let mut parts: Vec<String> = Vec::new();
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            parts.push(match self.advance() {
                Token::Ident(s) => s,
                Token::Int(i) => i.to_string(),
                Token::Float(f) => f.to_string(),
                Token::Str(s) => s,
                Token::Star => "*".to_string(),
                Token::Comma => ",".to_string(),
                Token::LParen => "(".to_string(),
                Token::RParen => ")".to_string(),
                Token::Op(o) => o,
                _ => String::new(),
            });
        }
        parts
    }
    /// `(k = v, …)`: a property list as `WITH (…)` / `PROPERTIES (…)` spells
    /// it. Keys are upper-cased; a bare flag (`HEADER`) has an empty value.
    fn option_list(&mut self) -> Result<Vec<(String, String)>> {
        let mut opts = Vec::new();
        if self.peek() != &Token::LParen {
            return Ok(opts);
        }
        self.advance();
        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            // `"c1,c2"` (a double-quoted string) is a quoted *name* for the
            // lexer, and an option value may legitimately be either. Both
            // spell the same text, so accept both as the key and as the value.
            let key = match self.advance() {
                Token::Ident(k) | Token::Str(k) | Token::QuotedIdent(k) => k,
                _ => continue,
            };
            if self.peek() == &Token::Op("=".into()) {
                self.advance();
            }
            let value = match self.peek().clone() {
                Token::RParen | Token::Comma => String::new(),
                Token::Op(sign) if sign == "-" || sign == "+" => {
                    self.advance();
                    match self.advance() {
                        Token::Int(i) => format!("{sign}{i}"),
                        Token::Float(f) => format!("{sign}{f}"),
                        _ => String::new(),
                    }
                }
                _ => match self.advance() {
                    Token::Ident(v) | Token::QuotedIdent(v) => v,
                    Token::Int(i) => i.to_string(),
                    Token::Float(f) => f.to_string(),
                    Token::Str(v) => v,
                    _ => String::new(),
                },
            };
            opts.push((key.to_ascii_uppercase(), value));
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(Token::RParen)?;
        Ok(opts)
    }

    fn expect_ident(&mut self) -> Result<String> {
        match self.advance() {
            Token::Ident(mut s) => {
                // tolerate `db.table` / `db.schema.table`: keep the base name
                while self.peek() == &Token::Op(".".into()) {
                    self.advance();
                    if let Token::Ident(next) = self.advance() {
                        s = next;
                    } else {
                        break;
                    }
                }
                Ok(s)
            }
            // A quoted name is a name: `SELECT "a"`, `CREATE TABLE "t" (…)`.
            // The reference's lexer returns `IDENTIFIER` for both forms
            // (`lexer.l:260-272`).
            Token::QuotedIdent(s) => Ok(s),
            _ => self.err("expected identifier"),
        }
    }

    /// A name that may also be written as a double-quoted literal or a plain
    /// one (`CREATE SNAPSHOT "snap-1" …`, `SET CONFIG k "on"`): snapshot and
    /// table names in the reference come straight from the RPC and may contain
    /// dashes, and a config value may be quoted as a word.
    fn expect_name(&mut self) -> Result<String> {
        match self.peek() {
            Token::Str(_) | Token::QuotedIdent(_) => match self.advance() {
                Token::Str(s) | Token::QuotedIdent(s) => Ok(s),
                _ => unreachable!(),
            },
            _ => self.expect_ident(),
        }
    }

    /// Reads a (possibly `db.table`-qualified) table name, keeping the dotted
    /// form so the executor can resolve it against the current database.
    /// Consumes a balanced `( … )` run holding a subquery and returns its SQL
    /// text, with string literals re-quoted so the executor can parse it again.
    fn paren_subquery_sql(&mut self) -> Result<String> {
        self.expect(Token::LParen)?;
        let mut toks: Vec<Token> = Vec::new();
        let mut depth = 1i32;
        while depth > 0 {
            match self.advance() {
                Token::LParen => {
                    depth += 1;
                    toks.push(Token::LParen);
                }
                Token::RParen => {
                    depth -= 1;
                    if depth > 0 {
                        toks.push(Token::RParen);
                    }
                }
                Token::Eof => return self.err("unterminated subquery"),
                t => toks.push(t),
            }
        }
        let sql = render_tokens_as_sql(&toks);
        // Validate the nested statement now; the executor re-parses this text
        // later, so a parse failure must surface here.
        parse(&sql)?;
        Ok(sql)
    }

    /// A `LIMIT`/`OFFSET` operand: a plain non-negative integer becomes the
    /// numeric field, anything else (arithmetic or a parenthesised subquery)
    /// is kept as an expression.
    fn limit_value(&mut self) -> Result<(Option<u64>, Option<ExprAst>)> {
        if self.peek() == &Token::LParen
            && matches!(
                self.toks.get(self.pos + 1),
                Some(Token::Ident(s)) if s.eq_ignore_ascii_case("SELECT")
            )
        {
            let sql = self.paren_subquery_sql()?;
            return Ok((
                None,
                Some(ExprAst::Func {
                    name: "SUBQUERY".to_string(),
                    args: vec![ExprAst::Literal(Literal::Str(sql))],
                }),
            ));
        }
        let expr = self.expr()?;
        match expr {
            ExprAst::Literal(Literal::Int(n)) if n >= 0 => Ok((Some(n as u64), None)),
            other => Ok((None, Some(other))),
        }
    }

    fn expect_table_name(&mut self) -> Result<String> {
        match self.advance() {
            Token::Ident(mut s) | Token::QuotedIdent(mut s) => {
                while self.peek() == &Token::Op(".".into()) {
                    self.advance();
                    match self.advance() {
                        Token::Ident(next) | Token::QuotedIdent(next) => {
                            s.push('.');
                            s.push_str(&next);
                        }
                        _ => break,
                    }
                }
                Ok(s)
            }
            _ => self.err("expected table name"),
        }
    }
    fn expect(&mut self, t: Token) -> Result<()> {
        if self.peek() == &t {
            self.advance();
            Ok(())
        } else {
            self.err(&format!("expected {t:?}"))
        }
    }

    /// Consumes `[IF] [NOT] EXISTS` if present.
    fn eat_if_exists(&mut self) -> bool {
        if self.eat_kw("IF") {
            let _ = self.eat_kw("NOT");
            let _ = self.eat_kw("EXISTS");
            true
        } else {
            false
        }
    }

    /// True when the cursor is on `( SELECT … )`.
    fn is_subquery_start(&self) -> bool {
        self.peek() == &Token::LParen
            && matches!(
                self.toks.get(self.pos + 1),
                Some(Token::Ident(s)) if s.eq_ignore_ascii_case("SELECT")
            )
    }

    /// Parses `( <statement> )` as a scalar-expression subquery. The parsed
    /// statement is rendered back to SQL text (the executor re-parses derived
    /// tables from text), but the inner statement is validated by this parser.
    fn subquery_expr(&mut self) -> Result<ExprAst> {
        self.expect(Token::LParen)?;
        let start = self.pos;
        let _ = self.statement()?;
        let end = self.pos;
        self.expect(Token::RParen)?;
        Ok(ExprAst::Func {
            name: "SUBQUERY".to_string(),
            args: vec![ExprAst::Literal(Literal::Str(render_tokens_as_sql(
                &self.toks[start..end],
            )))],
        })
    }

    /// One `FROM` entry: a table or a derived table, with an optional alias
    /// (`[AS] name [(col, …)]`). A derived table keeps the subquery's SQL text.
    fn table_ref(&mut self) -> Result<String> {
        let table = if self.peek() == &Token::LParen {
            self.paren_subquery_sql()?
        } else {
            self.expect_table_name()?
        };
        self.eat_table_alias()?;
        Ok(table)
    }

    /// Consumes `[AS] alias [(col, …)]` when one follows a table reference.
    fn eat_table_alias(&mut self) -> Result<()> {
        let aliased = if self.eat_kw("AS") {
            let _ = self.expect_ident()?;
            true
        } else if matches!(self.peek(), Token::Ident(s) if !is_clause_keyword(s)) {
            self.advance();
            true
        } else {
            false
        };
        if aliased && self.peek() == &Token::LParen {
            // Derived-table column aliases, e.g. `(…) AS c (a, b)`.
            self.paren_list_text()?;
        }
        Ok(())
    }

    /// The right-hand side of `[NOT] IN`: either a parenthesised value list or
    /// a parenthesised subquery.
    fn in_rhs(&mut self) -> Result<Vec<ExprAst>> {
        if self.is_subquery_start() {
            return Ok(vec![self.subquery_expr()?]);
        }
        self.expect(Token::LParen)?;
        let mut values = Vec::new();
        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            values.push(self.expr()?);
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(Token::RParen)?;
        Ok(values)
    }

    /// `CASE [operand] WHEN cond THEN value … [ELSE value] END`, encoded as
    /// `Func("CASE", [operand?, cond, value, …, else?])`.
    fn case_expr(&mut self) -> Result<ExprAst> {
        let mut args = Vec::new();
        if !matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("WHEN")) {
            args.push(self.expr()?);
        }
        let mut saw_when = false;
        while self.eat_kw("WHEN") {
            saw_when = true;
            let cond = self.predicate()?;
            let cond = predicate_to_expr(&cond)
                .ok_or_else(|| Error::Invalid("unsupported CASE condition".into()))?;
            self.expect_kw("THEN")?;
            let value = self.expr()?;
            args.push(cond);
            args.push(value);
        }
        if !saw_when {
            return self.err("CASE requires at least one WHEN");
        }
        if self.eat_kw("ELSE") {
            args.push(self.expr()?);
        }
        self.expect_kw("END")?;
        Ok(ExprAst::Func {
            name: "CASE".to_string(),
            args,
        })
    }

    fn statement(&mut self) -> Result<Statement> {
        // A parenthesised SELECT is a statement in its own right
        // (`(SELECT a FROM t WHERE …);`).
        if self.is_subquery_start() {
            self.advance(); // (
            let stmt = self.statement()?;
            self.expect(Token::RParen)?;
            return Ok(stmt);
        }
        let kw = match self.peek() {
            Token::Ident(s) => s.to_ascii_uppercase(),
            _ => return self.err("expected statement"),
        };
        match kw.as_str() {
            "CREATE" => self.parse_create_stmt(),
            "DROP" => self.parse_drop_stmt(),
            "SET" if matches!(self.toks.get(self.pos + 1), Some(Token::Ident(k)) if k.eq_ignore_ascii_case("CONFIG")) => {
                self.parse_set_config_stmt()
            }
            "RESTORE" => self.parse_restore_stmt(),
            "USE" => self.parse_use_stmt(),
            "DESCRIBE" | "DESC" => self.parse_describe_stmt(),
            // `FLUSH DATA|CATALOG|LOG|BUFFER` (C++ `FlushStatement`). An
            // unknown target keeps the old tolerated `Utility` shape.
            "FLUSH" => self.parse_flush_stmt(),
            "SET" | "SNAPSHOT" | "DUMP" | "PRAGMA" | "COMPACT" | "OPTIMIZE" | "CHECK" => {
                self.parse_utility_stmt()
            }
            "INSERT" => self.parse_insert_stmt(),
            "ALTER" => self.parse_alter_stmt(),
            "WITH" => self.parse_with_stmt(),
            "SELECT" => self.parse_select_stmt(),
            "DELETE" => self.parse_delete_stmt(),
            "UPDATE" => self.parse_update_stmt(),
            "SHOW" => self.parse_show_stmt(),
            "EXPLAIN" => self.parse_explain_stmt(),
            "COPY" => self.parse_copy_stmt(),
            _ => self.err("unsupported statement"),
        }
    }

    /// The `"CREATE"` arm of [`Self::statement`].
    fn parse_create_stmt(&mut self) -> Result<Statement> {
        self.advance();
        if self.eat_kw("SNAPSHOT") {
            let name = self.expect_name()?;
            self.expect_kw("ON")?;
            if self.eat_kw("TABLE") {
                let table = self.expect_table_name()?;
                return Ok(Statement::CreateSnapshot { name, table });
            }
            if self.eat_kw("DATABASE") {
                let database = self.expect_ident()?;
                return Ok(Statement::CreateDatabaseSnapshot { name, database });
            }
            self.expect_kw("SYSTEM")?;
            return Ok(Statement::CreateSystemSnapshot { name });
        }
        if self.eat_kw("COLLECTION") {
            let ine = self.eat_kw("IF");
            let _ = self.eat_kw("NOT");
            let _ = self.eat_kw("EXISTS");
            let name = self.expect_table_name()?;
            return Ok(Statement::CreateCollection {
                name,
                if_not_exists: ine,
            });
        }
        if self.eat_kw("VIEW") {
            let name = self.expect_table_name()?;
            let mut columns = Vec::new();
            if self.peek() == &Token::LParen {
                self.advance();
                while !matches!(self.peek(), Token::RParen | Token::Eof) {
                    if let Token::Ident(c) = self.peek().clone() {
                        columns.push(c);
                    }
                    self.advance();
                    if self.peek() == &Token::Comma {
                        self.advance();
                    }
                }
                self.expect(Token::RParen)?;
            }
            self.expect_kw("AS")?;
            let sql_start = self.pos;
            let query = self.statement()?;
            let sql_end = self.pos;
            let query_sql = render_tokens_as_sql(&self.toks[sql_start..sql_end]);
            return Ok(Statement::CreateView {
                name,
                columns,
                query: Box::new(query),
                query_sql,
            });
        }
        if self.eat_kw("DATABASE") {
            // CREATE DATABASE [IF NOT EXISTS] name
            let ine = self.eat_kw("IF");
            let _ = self.eat_kw("NOT");
            let _ = self.eat_kw("EXISTS");
            let name = self.expect_ident()?;
            Ok(Statement::CreateDatabase {
                name,
                if_not_exists: ine,
            })
        } else if self.eat_kw("INDEX") {
            let ine = self.eat_kw("IF");
            let _ = self.eat_kw("NOT");
            let _ = self.eat_kw("EXISTS");
            let name = self.expect_ident()?;
            self.expect_kw("ON")?;
            let table = self.expect_table_name()?;
            self.expect(Token::LParen)?;
            // a plain column, or a functional-index expression
            let mut toks: Vec<Token> = Vec::new();
            let mut depth = 0i32;
            while !matches!(self.peek(), Token::Eof) {
                match self.peek().clone() {
                    Token::RParen if depth == 0 => break,
                    Token::LParen => {
                        depth += 1;
                        toks.push(self.advance());
                    }
                    Token::RParen => {
                        depth -= 1;
                        toks.push(self.advance());
                    }
                    Token::Comma if depth == 0 => break,
                    _ => {
                        toks.push(self.advance());
                    }
                }
            }
            let column = index_column_from(&toks)?;
            // tolerate additional index columns
            while !matches!(self.peek(), Token::RParen | Token::Eof) {
                self.advance();
            }
            self.expect(Token::RParen)?;
            // trailing `USING <kind>` / `WITH (k = v, …)`
            let mut index_type = String::new();
            let mut opts: Vec<(String, String)> = Vec::new();
            while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                if self.eat_kw("USING") {
                    index_type = self.expect_ident()?;
                    continue;
                }
                if self.eat_kw("WITH") {
                    self.expect(Token::LParen)?;
                    while !matches!(self.peek(), Token::RParen | Token::Eof) {
                        // `"lvq"` is a quoted *name* to the lexer, and
                        // an index option may legitimately be either a
                        // name or a string; both spell the same text.
                        let k = match self.advance() {
                            Token::Ident(k) | Token::QuotedIdent(k) | Token::Str(k) => k,
                            _ => continue,
                        };
                        if self.peek() == &Token::Op("=".into()) {
                            self.advance();
                        }
                        let v = match self.advance() {
                            Token::Ident(v) | Token::QuotedIdent(v) => v,
                            Token::Int(i) => i.to_string(),
                            Token::Float(f) => f.to_string(),
                            Token::Str(v) => v,
                            _ => String::new(),
                        };
                        opts.push((k.to_ascii_uppercase(), v));
                        if self.peek() == &Token::Comma {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    self.expect(Token::RParen)?;
                    continue;
                }
                self.advance();
            }
            Ok(Statement::CreateIndex {
                name,
                table,
                column,
                index_type,
                opts,
                if_not_exists: ine,
            })
        } else {
            self.expect_kw("TABLE")?;
            // `CREATE TABLE IF NOT EXISTS <name>`: the `IF` belongs
            // after `TABLE`. It used to be eaten before it, so the
            // standard spelling failed to parse and the flag was always
            // false.
            let ine = self.eat_kw("IF");
            if ine {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
            }
            let name = self.expect_table_name()?;
            if self.eat_kw("AS") {
                let query = self.statement()?;
                return Ok(Statement::CreateTableAs {
                    name,
                    columns: Vec::new(),
                    query: Box::new(query),
                });
            }
            self.expect(Token::LParen)?;
            let columns = self.column_defs()?;
            self.expect(Token::RParen)?;
            // `CREATE TABLE t (a INT) AS SELECT …` is a syntax error
            // in the reference ("unexpected AS, expecting end of
            // file"): its grammar has no `CREATE TABLE … AS` form, so
            // the port refuses it here rather than silently dropping
            // the `AS <query>` tail.
            if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("AS")) {
                return self.err("syntax error, unexpected AS, expecting end of file");
            }
            // `WITH (k = v, …)`: the reference reads the table's
            // properties from here (`bloom_filter_columns`). Anything
            // else trailing the column list is tolerated and dropped,
            // as the reference's grammar allows a bare `PROPERTIES`
            // list it does not interpret either.
            let mut opts: Vec<(String, String)> = Vec::new();
            while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                if self.eat_kw("WITH") || self.eat_kw("PROPERTIES") {
                    opts.extend(self.option_list()?);
                    continue;
                }
                if self.peek() == &Token::LParen {
                    let mut depth = 0i32;
                    loop {
                        match self.advance() {
                            Token::LParen => depth += 1,
                            Token::RParen => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            Token::Eof | Token::Semicolon => break,
                            _ => {}
                        }
                    }
                } else {
                    self.advance();
                }
            }
            Ok(Statement::CreateTable {
                name,
                columns,
                opts,
                if_not_exists: ine,
            })
        }
    }

    /// The `"DROP"` arm of [`Self::statement`].
    fn parse_drop_stmt(&mut self) -> Result<Statement> {
        self.advance();
        if self.eat_kw("DATABASE") {
            let if_exists = self.eat_if_exists();
            let name = self.expect_ident()?;
            Ok(Statement::DropDatabase { name, if_exists })
        } else if self.eat_kw("COLLECTION") {
            let if_exists = self.eat_if_exists();
            let name = self.expect_table_name()?;
            Ok(Statement::DropCollection { name, if_exists })
        } else if self.eat_kw("SNAPSHOT") {
            self.eat_if_exists();
            let name = self.expect_name()?;
            Ok(Statement::DropSnapshot { name })
        } else if self.eat_kw("INDEX") {
            let if_exists = self.eat_if_exists();
            let name = self.expect_ident()?;
            // `DROP INDEX if_exists IDENTIFIER ON table_name`
            // (`parser.y`): the table is the one index to drop, since
            // two tables may each have an index of this name.
            let table = if self.eat_kw("ON") {
                Some(self.expect_table_name()?)
            } else {
                None
            };
            Ok(Statement::DropIndex {
                name,
                table,
                if_exists,
            })
        } else if self.eat_kw("VIEW") {
            let if_exists = self.eat_if_exists();
            let name = self.expect_table_name()?;
            Ok(Statement::DropView { name, if_exists })
        } else {
            self.expect_kw("TABLE")?;
            let if_exists = self.eat_if_exists();
            let name = self.expect_table_name()?;
            Ok(Statement::DropTable { name, if_exists })
        }
    }

    /// The `"SET" if matches!(self.toks.get(self.pos + 1), Some(Token::Ident(k)) if k.eq_ignore_ascii_case("CONFIG"))` arm of [`Self::statement`].
    fn parse_set_config_stmt(&mut self) -> Result<Statement> {
        self.advance(); // SET
        self.advance(); // CONFIG
        let key = self.expect_ident()?;
        let value = match self.advance() {
            Token::Ident(v) | Token::QuotedIdent(v) | Token::Str(v) => v,
            Token::Int(i) => i.to_string(),
            Token::Float(f) => f.to_string(),
            Token::Op(sign) if sign == "-" || sign == "+" => match self.advance() {
                Token::Int(i) => format!("{sign}{i}"),
                Token::Float(f) => format!("{sign}{f}"),
                _ => return self.err("expected a number after the sign"),
            },
            _ => String::new(),
        };
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            self.advance();
        }
        Ok(Statement::SetConfig { key, value })
    }

    /// The `"RESTORE"` arm of [`Self::statement`].
    fn parse_restore_stmt(&mut self) -> Result<Statement> {
        self.advance();
        if self.eat_kw("DATABASE") {
            self.expect_kw("SNAPSHOT")?;
            let name = self.expect_name()?;
            return Ok(Statement::RestoreDatabaseSnapshot { name });
        }
        if self.eat_kw("SYSTEM") {
            self.expect_kw("SNAPSHOT")?;
            let name = self.expect_name()?;
            return Ok(Statement::RestoreSystemSnapshot { name });
        }
        self.expect_kw("TABLE")?;
        self.expect_kw("SNAPSHOT")?;
        let name = self.expect_name()?;
        Ok(Statement::RestoreSnapshot { name })
    }

    /// The `"USE"` arm of [`Self::statement`].
    fn parse_use_stmt(&mut self) -> Result<Statement> {
        self.advance();
        let name = self.expect_ident()?;
        Ok(Statement::Use { name })
    }

    /// The `"DESCRIBE" | "DESC"` arm of [`Self::statement`].
    fn parse_describe_stmt(&mut self) -> Result<Statement> {
        self.advance();
        let table = self.expect_table_name()?;
        Ok(Statement::Describe { table })
    }

    /// The `"FLUSH"` arm of [`Self::statement`].
    fn parse_flush_stmt(&mut self) -> Result<Statement> {
        self.advance();
        let kind = match self.peek() {
            Token::Ident(s) if s.eq_ignore_ascii_case("DATA") => Some(FlushKind::Data),
            Token::Ident(s) if s.eq_ignore_ascii_case("CATALOG") => Some(FlushKind::Catalog),
            Token::Ident(s) if s.eq_ignore_ascii_case("LOG") => Some(FlushKind::Log),
            Token::Ident(s) if s.eq_ignore_ascii_case("BUFFER") => Some(FlushKind::Buffer),
            _ => None,
        };
        if let Some(kind) = kind {
            self.advance();
            while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                self.advance();
            }
            return Ok(Statement::Flush { kind });
        }
        let parts = self.rest_words();
        Ok(Statement::Utility {
            text: parts.join(" "),
        })
    }

    /// The `"SET" | "SNAPSHOT" | "DUMP" | "PRAGMA" | "COMPACT" | "OPTIMIZE" | "CHECK"` arm of [`Self::statement`].
    fn parse_utility_stmt(&mut self) -> Result<Statement> {
        self.advance();
        let parts = self.rest_words();
        Ok(Statement::Utility {
            text: parts.join(" "),
        })
    }

    /// The `"INSERT"` arm of [`Self::statement`].
    fn parse_insert_stmt(&mut self) -> Result<Statement> {
        self.advance();
        self.expect_kw("INTO")?;
        let table = self.expect_table_name()?;
        // an explicit column list: INSERT INTO t (a, b) VALUES …
        let columns = if self.peek() == &Token::LParen {
            self.advance();
            let mut names = Vec::new();
            while !matches!(self.peek(), Token::RParen | Token::Eof) {
                if let Token::Ident(n) = self.peek().clone() {
                    names.push(n);
                }
                self.advance();
                if self.peek() == &Token::Comma {
                    self.advance();
                }
            }
            self.expect(Token::RParen)?;
            Some(names)
        } else {
            None
        };
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("SELECT"))
            || self.is_subquery_start()
        {
            let query = self.statement()?;
            return Ok(Statement::InsertSelect {
                table,
                columns,
                query: Box::new(query),
            });
        }
        self.expect_kw("VALUES")?;
        let mut rows = Vec::new();
        loop {
            self.expect(Token::LParen)?;
            rows.push(self.literals()?);
            self.expect(Token::RParen)?;
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        Ok(Statement::Insert {
            table,
            columns,
            rows,
        })
    }

    /// The `"ALTER"` arm of [`Self::statement`].
    fn parse_alter_stmt(&mut self) -> Result<Statement> {
        self.advance();
        if self.eat_kw("TABLE") {
            let table = self.expect_table_name()?;
            // tolerate `ADD COLUMN (...)`; other ALTER forms are no-ops.
            if self.eat_kw("ADD") {
                let _ = self.eat_kw("COLUMN");
                let mut columns = Vec::new();
                if self.peek() == &Token::LParen {
                    self.advance();
                    columns = self.column_defs()?;
                    self.expect(Token::RParen)?;
                } else if matches!(self.peek(), Token::Ident(_)) {
                    columns = self.column_defs()?;
                }
                Ok(Statement::AlterTableAdd { table, columns })
            } else if self.eat_kw("RENAME") {
                // `RENAME [COLUMN …] TO <new name>`
                while !matches!(self.peek(), Token::Semicolon | Token::Eof)
                    && !matches!(self.peek(), Token::Ident(v) if v.eq_ignore_ascii_case("TO"))
                {
                    self.advance();
                }
                let _ = self.eat_kw("TO");
                let new_name = self.expect_table_name()?;
                Ok(Statement::RenameTable { table, new_name })
            } else if self.eat_kw("DROP") {
                let _ = self.eat_kw("COLUMN");
                let column = if self.peek() == &Token::LParen {
                    self.advance();
                    let c = self.expect_ident()?;
                    while !matches!(self.peek(), Token::RParen | Token::Eof) {
                        self.advance();
                    }
                    self.expect(Token::RParen)?;
                    c
                } else {
                    self.expect_ident()?
                };
                Ok(Statement::AlterTableDropColumn { table, column })
            } else {
                while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                    self.advance();
                }
                Ok(Statement::Utility {
                    text: format!("ALTER TABLE {table}"),
                })
            }
        } else {
            // `ALTER <index> ON <table> …` and other forms: tolerated.
            while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                self.advance();
            }
            Ok(Statement::Utility {
                text: "ALTER".into(),
            })
        }
    }

    /// The `"WITH"` arm of [`Self::statement`].
    fn parse_with_stmt(&mut self) -> Result<Statement> {
        self.advance();
        let mut ctes = Vec::new();
        loop {
            let alias = self.expect_ident()?;
            // Optional column aliases: `WITH x (a, b) AS (…)`.
            let columns = if self.peek() == &Token::LParen {
                self.ident_list()?
            } else {
                Vec::new()
            };
            self.expect_kw("AS")?;
            self.expect(Token::LParen)?;
            let query = self.statement()?;
            self.expect(Token::RParen)?;
            ctes.push(Cte {
                alias,
                columns,
                query: Box::new(query),
            });
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        let mut stmt = self.statement()?;
        match &mut stmt {
            Statement::Select { ctes: slot, .. } => *slot = ctes,
            _ => return self.err("WITH must be followed by SELECT"),
        }
        Ok(stmt)
    }

    /// The `"SELECT"` arm of [`Self::statement`].
    fn parse_select_stmt(&mut self) -> Result<Statement> {
        self.advance();
        let distinct = self.eat_kw("DISTINCT");
        let (items, aliases) = self.select_items()?;
        // `SELECT …, body HIGHLIGHT body, doctitle FROM …`
        let highlight = if self.eat_kw("HIGHLIGHT") {
            let mut cols = Vec::new();
            while let Token::Ident(c) = self.peek().clone() {
                self.advance();
                cols.push(c);
                if self.peek() == &Token::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
            cols
        } else {
            Vec::new()
        };
        let from = if self.eat_kw("FROM") {
            Some(self.table_ref()?)
        } else {
            None
        };
        // Chained joins: `FROM a JOIN b ON … JOIN c ON …`. The AST keeps
        // the first join; the rest are parsed so the statement is valid.
        let mut join = None;
        loop {
            let save = self.pos;
            let kind = if self.eat_kw("INNER") {
                JoinKind::Inner
            } else if self.eat_kw("LEFT") {
                let _ = self.eat_kw("OUTER");
                JoinKind::Left
            } else if self.eat_kw("RIGHT") {
                let _ = self.eat_kw("OUTER");
                JoinKind::Right
            } else if self.eat_kw("FULL") {
                let _ = self.eat_kw("OUTER");
                JoinKind::Full
            } else if self.eat_kw("OUTER") {
                JoinKind::Full
            } else if self.eat_kw("NATURAL") {
                JoinKind::Natural
            } else if self.eat_kw("CROSS") {
                JoinKind::Cross
            } else {
                JoinKind::Inner
            };
            if !self.eat_kw("JOIN") {
                self.pos = save;
                break;
            }
            let table = self.table_ref()?;
            let (left, right) = if kind == JoinKind::Natural {
                (String::new(), String::new())
            } else if self.eat_kw("ON") {
                join_keys(&self.predicate()?)
            } else if self.eat_kw("USING") {
                let cols = self.paren_list_text()?;
                let mut it = cols.split(',').map(|c| c.trim().to_string());
                (it.next().unwrap_or_default(), it.next().unwrap_or_default())
            } else {
                return self.err("expected ON or USING after JOIN");
            };
            if join.is_none() {
                join = Some(JoinClause {
                    table,
                    left,
                    right,
                    kind,
                });
            }
        }
        let join = join;
        // `FROM t1, t2, …`: a cross product expressed with commas.
        let mut cross_tables = Vec::new();
        while self.peek() == &Token::Comma {
            self.advance();
            cross_tables.push(self.table_ref()?);
        }
        let search = if self.eat_kw("SEARCH") {
            Some(Box::new(self.search_clause()?))
        } else {
            None
        };
        let where_pred = if self.eat_kw("WHERE") {
            Some(self.predicate()?)
        } else {
            None
        };
        let group_by = if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            // group keys may be plain columns or arbitrary expressions
            let mut keys = vec![self.expr()?];
            while self.peek() == &Token::Comma {
                self.advance();
                keys.push(self.expr()?);
            }
            keys
        } else {
            Vec::new()
        };
        let having = if self.eat_kw("HAVING") {
            // C++ `parser.y:1575`: `HAVING` without `GROUP BY` is a
            // syntax error ("HAVING clause should follow after GROUP BY
            // clause"). Accepting it made `SELECT 1 FROM t HAVING
            // COUNT(*) > 100` return rows, which the reference rejects.
            if group_by.is_empty() {
                return Err(Error::Invalid(
                    "syntax error: HAVING clause should follow after GROUP BY clause".into(),
                ));
            }
            Some(Box::new(self.predicate()?))
        } else {
            None
        };
        let order_by = if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            let mut keys: Vec<OrderKey> = Vec::new();
            loop {
                // The reference's grammar is `order_by_expr : expr
                // order_by_type` (`parser.y:1596-1600`), so an ORDER BY
                // term is an arbitrary expression: `abs(a)`, `-a`,
                // `(a)`, `a * 2`. Parsing only a leading identifier here
                // used to drop both the expression and the direction.
                let expr = self.expr()?;
                let column = match &expr {
                    ExprAst::Column(c) => c.clone(),
                    other => expr_text(other),
                };
                let asc = if self.eat_kw("DESC") {
                    false
                } else {
                    let _ = self.eat_kw("ASC");
                    true
                };
                keys.push(OrderKey {
                    column,
                    asc,
                    expr: Some(expr),
                });
                if self.peek() == &Token::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
            keys
        } else {
            Vec::new()
        };
        let mut limit = None;
        let mut limit_expr = None;
        let mut offset = None;
        let mut offset_expr = None;
        let ctes = Vec::new();
        if self.eat_kw("LIMIT") {
            let (n, e) = self.limit_value()?;
            limit = n;
            limit_expr = e;
            if self.eat_kw("OFFSET") {
                let (n, e) = self.limit_value()?;
                offset = n;
                offset_expr = e;
            }
        } else if self.eat_kw("OFFSET") {
            let (n, e) = self.limit_value()?;
            offset = n;
            offset_expr = e;
            if self.eat_kw("LIMIT") {
                let (n, e) = self.limit_value()?;
                limit = n;
                limit_expr = e;
            }
        }
        if (offset.is_some() || offset_expr.is_some()) && limit.is_none() && limit_expr.is_none() {
            return self.err("OFFSET requires LIMIT");
        }
        // `parser.y:1546`: only ORDER BY conflicts with SEARCH;
        // `SEARCH … LIMIT n [OFFSET m]` is valid.
        if search.is_some() && !order_by.is_empty() {
            return self.err("SEARCH cannot be combined with ORDER BY");
        }
        Ok(Statement::Select {
            items,
            from,
            join,
            where_pred,
            group_by,
            aliases,
            having,
            order_by,
            limit,
            offset,
            search,
            distinct,
            highlight,
            ctes,
            cross_tables,
            limit_expr,
            offset_expr,
        })
    }

    /// The `"DELETE"` arm of [`Self::statement`].
    fn parse_delete_stmt(&mut self) -> Result<Statement> {
        self.advance();
        self.expect_kw("FROM")?;
        let table = self.expect_table_name()?;
        let where_pred = if self.eat_kw("WHERE") {
            Some(self.predicate()?)
        } else {
            None
        };
        Ok(Statement::Delete { table, where_pred })
    }

    /// The `"UPDATE"` arm of [`Self::statement`].
    fn parse_update_stmt(&mut self) -> Result<Statement> {
        self.advance();
        let table = self.expect_table_name()?;
        self.expect_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.expect_ident()?;
            self.expect(Token::Op("=".into()))?;
            let val = self.expr()?;
            assignments.push((col, val));
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        let where_pred = if self.eat_kw("WHERE") {
            Some(self.predicate()?)
        } else {
            None
        };
        Ok(Statement::Update {
            table,
            assignments,
            where_pred,
        })
    }

    /// The `"SHOW"` arm of [`Self::statement`].
    fn parse_show_stmt(&mut self) -> Result<Statement> {
        self.advance();
        // A bare `SHOW COLUMNS` has no table to describe; the
        // reference rejects it.
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("COLUMNS")) {
            return self.err("SHOW COLUMNS requires a table");
        }
        // SHOW TABLE <t> COLUMNS
        let is_table = self.eat_kw("TABLE");
        if is_table && matches!(self.peek(), Token::Ident(_)) {
            if let Ok(t) = self.expect_table_name() {
                if self.eat_kw("COLUMNS") {
                    return Ok(Statement::ShowTableColumns { table: t });
                }
                // SHOW TABLE <t> INDEX <name>
                {
                    let save = self.pos;
                    if self.eat_kw("INDEX") {
                        if let Token::Ident(name) = self.peek().clone() {
                            self.advance();
                            // tolerate a trailing `SEGMENT n [CHUNKS]`
                            while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                                self.advance();
                            }
                            return Ok(Statement::ShowTableIndex {
                                table: t,
                                index: name,
                            });
                        }
                        self.pos = save;
                    }
                }
                // A bare `SHOW TABLE <t>`. `SHOW TABLE <t> SEGMENTS …`
                // (and the other detail forms) keep their text so the
                // executor can ignore them, as the reference does.
                let mut suffix: Vec<String> = Vec::new();
                while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                    suffix.push(match self.advance() {
                        Token::Ident(s) => s,
                        Token::Int(i) => i.to_string(),
                        Token::Star => "*".to_string(),
                        _ => String::new(),
                    });
                }
                if suffix.is_empty() {
                    return Ok(Statement::ShowTable { table: t });
                }
                return Ok(Statement::Show {
                    text: format!("TABLE {t} {}", suffix.join(" ")),
                });
            }
        }
        // SHOW GLOBAL VARIABLE <key>
        let is_global = self.eat_kw("GLOBAL");
        if is_global && self.eat_kw("VARIABLE") {
            if let Token::Ident(k) = self.peek().clone() {
                self.advance();
                return Ok(Statement::ShowVariable { key: k });
            }
        }
        let mut parts: Vec<String> = Vec::new();
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            parts.push(match self.advance() {
                Token::Ident(s) => s,
                Token::Int(i) => i.to_string(),
                Token::Float(f) => f.to_string(),
                Token::Str(s) => s,
                Token::Star => "*".to_string(),
                Token::Comma => ",".to_string(),
                Token::LParen => "(".to_string(),
                Token::RParen => ")".to_string(),
                Token::Op(o) => o,
                _ => String::new(),
            });
        }
        Ok(Statement::Show {
            text: parts.join(" "),
        })
    }

    /// The `"EXPLAIN"` arm of [`Self::statement`].
    fn parse_explain_stmt(&mut self) -> Result<Statement> {
        self.advance();
        // `EXPLAIN [AST|UNOPTIMIZED|OPTIMIZED|LOGICAL|PHYSICAL|FRAGMENT|PIPELINE] <statement>`
        let kind = match self.peek() {
            Token::Ident(s) if s.eq_ignore_ascii_case("ast") => {
                self.advance();
                ExplainKind::Ast
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("unoptimized") => {
                self.advance();
                ExplainKind::UnOpt
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("optimized") => {
                self.advance();
                ExplainKind::Opt
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("logical") => {
                self.advance();
                ExplainKind::Logical
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("physical") => {
                self.advance();
                ExplainKind::Physical
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("fragment") => {
                self.advance();
                ExplainKind::Fragment
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("pipeline") => {
                self.advance();
                ExplainKind::Pipeline
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("analyze") => {
                self.advance();
                ExplainKind::Analyze
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("raw") => {
                self.advance();
                ExplainKind::Raw
            }
            _ => ExplainKind::Physical,
        };
        let inner = self.statement()?;
        Ok(Statement::Explain {
            kind,
            inner: Box::new(inner),
        })
    }

    /// The `"COPY"` arm of [`Self::statement`].
    fn parse_copy_stmt(&mut self) -> Result<Statement> {
        self.advance();
        let table = self.expect_table_name()?;
        let from = if self.eat_kw("FROM") {
            true
        } else {
            self.expect_kw("TO")?;
            false
        };
        let path = match self.advance() {
            Token::Str(s) => s,
            _ => return self.err("expected string path in COPY"),
        };
        let mut opts = Vec::new();
        if self.eat_kw("WITH") {
            self.expect(Token::LParen)?;
            while !matches!(self.peek(), Token::RParen | Token::Eof) {
                if let Token::Ident(k) = self.peek().clone() {
                    self.advance();
                    if self.peek() == &Token::Op("=".into()) {
                        self.advance();
                    }
                    // A bare flag (`HEADER`) has no value.
                    let v = match self.peek() {
                        Token::RParen | Token::Comma => String::new(),
                        _ => self.copy_option_value(),
                    };
                    opts.push((k.to_ascii_uppercase(), v));
                } else {
                    self.advance();
                }
                if self.peek() == &Token::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        }
        // tolerate a trailing option list without WITH
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            self.advance();
        }
        Ok(Statement::Copy {
            table,
            from,
            path,
            opts,
        })
    }

    /// Parses a boolean `WHERE` predicate (`OR` > `AND` > `NOT` > comparison).
    fn predicate(&mut self) -> Result<Predicate> {
        self.or_predicate()
    }

    fn or_predicate(&mut self) -> Result<Predicate> {
        let mut p = self.and_predicate()?;
        while self.eat_kw("OR") {
            let r = self.and_predicate()?;
            p = Predicate::Bool(Box::new(p), BoolOp::Or, Box::new(r));
        }
        Ok(p)
    }

    fn and_predicate(&mut self) -> Result<Predicate> {
        let mut p = self.not_predicate()?;
        while self.eat_kw("AND") {
            let r = self.not_predicate()?;
            p = Predicate::Bool(Box::new(p), BoolOp::And, Box::new(r));
        }
        Ok(p)
    }

    fn not_predicate(&mut self) -> Result<Predicate> {
        if self.eat_kw("NOT") {
            return Ok(Predicate::Not(Box::new(self.not_predicate()?)));
        }
        // `[NOT] EXISTS (SELECT …)`
        if self.eat_kw("EXISTS") {
            let sub = self.subquery_expr()?;
            return Ok(Predicate::IsTrue(ExprAst::Func {
                name: "EXISTS".to_string(),
                args: vec![sub],
            }));
        }
        if self.peek() == &Token::LParen {
            let save = self.pos;
            // `(c2 + 1) IN (8, 9, 10)`: a parenthesised *expression* followed by
            // `IN`, which is not a grouped predicate.
            if let Ok(left) = self.expr() {
                if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("IN")) {
                    self.advance();
                    let values = self.in_rhs()?;
                    return Ok(Predicate::In(left, values, false));
                }
                // `(c2) = 'x'`, `(f(x)) LIKE 'a%'`: a parenthesised *expression*
                // followed by a comparison is not a grouped predicate.
                let is_cmp = match self.peek() {
                    Token::Op(s) => cmp_op(s).is_some(),
                    Token::Ident(s) => {
                        s.eq_ignore_ascii_case("IS") || s.eq_ignore_ascii_case("LIKE")
                    }
                    _ => false,
                };
                if is_cmp {
                    return self.comparison_from(left);
                }
            }
            self.pos = save;
            self.advance();
            if let Ok(p) = self.or_predicate() {
                if self.peek() == &Token::RParen {
                    self.advance();
                    return Ok(p);
                }
            }
            self.pos = save;
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<Predicate> {
        let left = self.expr()?;
        self.comparison_from(left)
    }

    /// The tail of a comparison, once its left operand has been parsed.
    fn comparison_from(&mut self, left: ExprAst) -> Result<Predicate> {
        // `expr [NOT] BETWEEN low AND high` desugars to
        // `expr >= low AND expr <= high` (the same rewrite the planner would
        // apply; it keeps every existing `Predicate` consumer unchanged).
        let between_neg = if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("NOT"))
        {
            let save = self.pos;
            self.advance();
            if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("BETWEEN")) {
                true
            } else {
                self.pos = save;
                false
            }
        } else {
            false
        };
        if self.eat_kw("BETWEEN") {
            let low = self.expr()?;
            self.expect_kw("AND")?;
            let high = self.expr()?;
            let ge = Predicate::Cmp(left.clone(), CmpOp::Ge, low);
            let le = Predicate::Cmp(left, CmpOp::Le, high);
            let between = Predicate::Bool(Box::new(ge), BoolOp::And, Box::new(le));
            return Ok(if between_neg {
                Predicate::Not(Box::new(between))
            } else {
                between
            });
        }
        if self.eat_kw("IS") {
            let neg = self.eat_kw("NOT");
            self.expect_kw("NULL")?;
            return Ok(Predicate::IsNull(left, neg));
        }
        // `[NOT] LIKE <pattern> [ESCAPE '<c>']`
        let like_neg = if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("NOT")) {
            let save = self.pos;
            self.advance();
            if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("LIKE")) {
                true
            } else {
                self.pos = save;
                false
            }
        } else {
            false
        };
        let is_like = matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("LIKE"));
        if is_like {
            self.advance();
            let pat = self.expr()?;
            let mut escape = None;
            if self.eat_kw("ESCAPE") {
                match self.advance() {
                    Token::Str(c) if c.chars().count() == 1 => escape = c.chars().next(),
                    _ => {
                        return self.err("ESCAPE must be a single-character string");
                    }
                }
            }
            return Ok(Predicate::Like(left, pat, escape, like_neg));
        }
        let neg_in = if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("NOT")) {
            let save = self.pos;
            self.advance();
            if !matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("IN")) {
                self.pos = save;
                false
            } else {
                true
            }
        } else {
            false
        };
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("IN")) {
            self.advance();
            let values = self.in_rhs()?;
            return Ok(Predicate::In(left, values, neg_in));
        }
        if let Token::Op(s) = self.peek().clone() {
            if let Some(op) = cmp_op(&s) {
                self.advance();
                let right = self.expr()?;
                return Ok(Predicate::Cmp(left, op, right));
            }
        }
        Ok(Predicate::IsTrue(left))
    }

    /// Parses a scalar expression with `+ - * / %` precedence.
    fn expr(&mut self) -> Result<ExprAst> {
        let mut left = self.term()?;
        loop {
            let op = match self.peek() {
                Token::Op(s) if s == "+" => Some(BinOp::Add),
                Token::Op(s) if s == "-" => Some(BinOp::Sub),
                _ => None,
            };
            match op {
                Some(op) => {
                    self.advance();
                    let mut right = self.term()?;
                    // `a + 3 day`: attach a trailing time unit to the integer
                    // operand, mirroring the C++ `ConstantExpr` interval form.
                    if let ExprAst::Literal(Literal::Int(n)) = right {
                        if let Some(unit) = self.eat_time_unit() {
                            right = ExprAst::Func {
                                name: "INTERVAL".to_string(),
                                args: vec![
                                    ExprAst::Literal(Literal::Int(n)),
                                    ExprAst::Literal(Literal::Str(unit)),
                                ],
                            };
                        }
                    }
                    left = ExprAst::Binary(Box::new(left), op, Box::new(right));
                }
                None => break,
            }
        }
        Ok(left)
    }

    /// Consumes `YEAR|MONTH|DAY|HOUR|MINUTE|SECOND` (singular or plural).
    fn eat_time_unit(&mut self) -> Option<String> {
        if let Token::Ident(s) = self.peek() {
            let upper = s.to_ascii_uppercase();
            let base = upper.strip_suffix('S').unwrap_or(&upper);
            if matches!(
                base,
                "YEAR" | "MONTH" | "DAY" | "HOUR" | "MINUTE" | "SECOND"
            ) {
                self.advance();
                return Some(base.to_string());
            }
        }
        None
    }

    fn term(&mut self) -> Result<ExprAst> {
        let mut left = self.atom()?;
        loop {
            let op = match self.peek() {
                Token::Star => Some(BinOp::Mul),
                Token::Op(s) if s == "/" => Some(BinOp::Div),
                Token::Op(s) if s == "%" => Some(BinOp::Mod),
                _ => None,
            };
            match op {
                Some(op) => {
                    self.advance();
                    let right = self.atom()?;
                    left = ExprAst::Binary(Box::new(left), op, Box::new(right));
                }
                None => break,
            }
        }
        Ok(left)
    }

    /// Parses a scalar atom: column ref, literal (incl. array), or function call.
    fn atom(&mut self) -> Result<ExprAst> {
        // unary minus / plus
        if let Token::Op(op) = self.peek().clone() {
            if op == "-" || op == "+" {
                self.advance();
                let inner = self.atom()?;
                if op == "-" {
                    return Ok(match inner {
                        ExprAst::Literal(Literal::Int(i)) => ExprAst::Literal(Literal::Int(-i)),
                        ExprAst::Literal(Literal::Float(f)) => ExprAst::Literal(Literal::Float(-f)),
                        other => ExprAst::Binary(
                            Box::new(ExprAst::Literal(Literal::Int(0))),
                            BinOp::Sub,
                            Box::new(other),
                        ),
                    });
                }
                return Ok(inner);
            }
        }
        match self.peek().clone() {
            Token::Int(_) | Token::Float(_) | Token::Str(_) => {
                Ok(ExprAst::Literal(self.literal()?))
            }
            Token::LParen if self.is_subquery_start() => self.subquery_expr(),
            Token::LParen => {
                self.advance();
                // A parenthesised expression may be a *predicate*
                // (`(a > 1 OR b < 2)`, `(filter_text(...) OR num > 2)`), not
                // just arithmetic, so try a predicate first and fall back to a
                // scalar expression.
                let save = self.pos;
                if let Ok(p) = self.predicate() {
                    if self.peek() == &Token::RParen {
                        // A bare value comes back as `IsTrue(expr)`.
                        let e = match &p {
                            Predicate::IsTrue(e) => Some(e.clone()),
                            other => predicate_to_expr(other),
                        };
                        if let Some(e) = e {
                            self.advance();
                            return Ok(e);
                        }
                    }
                }
                self.pos = save;
                let inner = self.expr()?;
                self.expect(Token::RParen)?;
                Ok(inner)
            }
            Token::LBracket => Ok(ExprAst::Literal(self.array_literal()?)),
            Token::LBrace => Ok(ExprAst::Literal(self.brace_literal()?)),
            // A quoted name is always a **name**: never a keyword and never a
            // literal. `"null"` is the column called `null`; `"abs"(a)` is a
            // call to the function named `abs`. Rewriting it to `Ident` here
            // and skipping the keyword arms below is what keeps it a name.
            Token::QuotedIdent(s) => {
                self.advance();
                if matches!(self.toks.get(self.pos), Some(Token::LParen)) {
                    self.expect(Token::LParen)?;
                    let mut args = Vec::new();
                    if self.peek() != &Token::RParen {
                        loop {
                            args.push(self.expr()?);
                            if self.peek() == &Token::Comma {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect(Token::RParen)?;
                    return Ok(ExprAst::Func { name: s, args });
                }
                // A qualified quoted column (`"t"."a"`, `t."a"`) is a name
                // like any other; the identifier branch below already walks
                // the dots, and this one used to return the first segment and
                // leave the `.` to fail as trailing input.
                let mut name = s;
                while matches!(self.peek(), Token::Op(o) if o == ".") {
                    self.advance();
                    match self.advance() {
                        Token::Ident(part) | Token::QuotedIdent(part) => {
                            name.push('.');
                            name.push_str(&part);
                        }
                        _ => break,
                    }
                }
                Ok(ExprAst::Column(name.to_ascii_lowercase()))
            }
            Token::Ident(s) => {
                if s.eq_ignore_ascii_case("CASE") {
                    self.advance();
                    return self.case_expr();
                }
                if s.eq_ignore_ascii_case("NULL") {
                    self.advance();
                    return Ok(ExprAst::Literal(Literal::Null));
                }
                if s.eq_ignore_ascii_case("TRUE") || s.eq_ignore_ascii_case("FALSE") {
                    self.advance();
                    return Ok(ExprAst::Literal(Literal::Str(s.to_ascii_lowercase())));
                }
                // `CAST(expr AS TYPE)` / `TRY_CAST(...)`: encode the type name as a
                // string literal argument.
                if s.eq_ignore_ascii_case("CAST") || s.eq_ignore_ascii_case("TRY_CAST") {
                    self.advance();
                    self.expect(Token::LParen)?;
                    let inner = self.expr()?;
                    self.expect_kw("AS")?;
                    let ty = self.expect_ident()?;
                    // consume an optional balanced parameter list (e.g. `VARCHAR(10)`)
                    if self.peek() == &Token::LParen {
                        let mut depth = 0i32;
                        loop {
                            match self.advance() {
                                Token::LParen => depth += 1,
                                Token::RParen => {
                                    depth -= 1;
                                    if depth == 0 {
                                        break;
                                    }
                                }
                                Token::Eof | Token::Semicolon => break,
                                _ => {}
                            }
                        }
                    }
                    self.expect(Token::RParen)?;
                    return Ok(ExprAst::Func {
                        name: "CAST".to_string(),
                        args: vec![
                            inner,
                            ExprAst::Literal(Literal::Str(ty.to_ascii_uppercase())),
                        ],
                    });
                }
                // `EXTRACT(field FROM source)`.
                if s.eq_ignore_ascii_case("EXTRACT") {
                    self.advance();
                    self.expect(Token::LParen)?;
                    let field = match self.advance() {
                        Token::Ident(f) => f,
                        Token::Str(f) => f,
                        _ => return self.err("expected a field name in EXTRACT"),
                    };
                    self.expect_kw("FROM")?;
                    let src = self.expr()?;
                    self.expect(Token::RParen)?;
                    // The reference rewrites `EXTRACT(<field> FROM …)` to a
                    // function named `extract_<field>`.
                    return Ok(ExprAst::Func {
                        name: format!("extract_{}", field.to_ascii_lowercase()),
                        args: vec![src],
                    });
                }
                // `INTERVAL <n> <UNIT>` (unquoted form), e.g. `INTERVAL -100 YEAR`.                // `INTERVAL <n> <UNIT>` (unquoted form), e.g. `INTERVAL -100 YEAR`.
                if s.eq_ignore_ascii_case("INTERVAL")
                    && !matches!(self.toks.get(self.pos + 1), Some(Token::Str(_)))
                {
                    self.advance();
                    let mut sign = 1i64;
                    if let Token::Op(op) = self.peek().clone() {
                        if op == "-" {
                            self.advance();
                            sign = -1;
                        } else if op == "+" {
                            self.advance();
                        }
                    }
                    let n = match self.advance() {
                        Token::Int(i) => i,
                        Token::Float(f) => f as i64,
                        _ => 0,
                    };
                    let unit = self.expect_ident()?.to_ascii_uppercase();
                    return Ok(ExprAst::Func {
                        name: "INTERVAL".to_string(),
                        args: vec![ExprAst::Literal(Literal::Str(format!(
                            "{} {}",
                            sign * n,
                            unit
                        )))],
                    });
                }
                // `EXTRACT(<field> FROM <expr>)`
                if s.eq_ignore_ascii_case("EXTRACT") {
                    self.advance();
                    self.expect(Token::LParen)?;
                    let field = self.expr()?;
                    self.expect_kw("FROM")?;
                    let src = self.expr()?;
                    self.expect(Token::RParen)?;
                    return Ok(ExprAst::Func {
                        name: "EXTRACT".to_string(),
                        args: vec![field, src],
                    });
                }
                // An aggregate in an expression position (`HAVING COUNT(*) > 1`,
                // `SELECT SUM(DISTINCT c1) + 1`): the aggregate keeps its
                // DISTINCT flag and its `(*)` marker.
                if matches!(self.toks.get(self.pos + 1), Some(Token::LParen))
                    && is_agg_name(&s.to_ascii_uppercase())
                {
                    self.advance(); // the name
                    let agg = self.aggregate_name(s)?;
                    let star = agg.args.is_empty() && agg.arg_exprs.is_empty();
                    let args: Vec<ExprAst> = agg
                        .args
                        .iter()
                        .zip(agg.arg_exprs.iter())
                        .map(|(text, expr)| match expr {
                            Some(e) => e.clone(),
                            None => ExprAst::Column(text.clone()),
                        })
                        .collect();
                    return Ok(ExprAst::Agg {
                        func: agg.func,
                        args,
                        distinct: agg.distinct,
                        star,
                    });
                }
                // Typed date/time literals can also appear inside expressions.
                if matches!(
                    s.to_ascii_uppercase().as_str(),
                    "DATE" | "TIME" | "TIMESTAMP" | "DATETIME" | "INTERVAL" | "JSON"
                ) && matches!(self.toks.get(self.pos + 1), Some(Token::Str(_)))
                {
                    self.advance();
                    let kind = s.to_ascii_uppercase();
                    let inner = self.literal()?;
                    return Ok(ExprAst::Literal(match inner {
                        Literal::Str(v) => Literal::Str(typed_literal_value(&kind, &v)?),
                        other => other,
                    }));
                }
                if matches!(self.toks.get(self.pos + 1), Some(Token::LParen)) {
                    self.advance();
                    self.expect(Token::LParen)?;
                    let mut args = Vec::new();
                    if self.peek() != &Token::RParen {
                        loop {
                            args.push(self.expr()?);
                            if self.peek() == &Token::Comma {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect(Token::RParen)?;
                    if (s.eq_ignore_ascii_case("FILTER_FULLTEXT")
                        || s.eq_ignore_ascii_case("FILTER_TEXT"))
                        && args.len() >= 3
                    {
                        if let ExprAst::Literal(Literal::Str(opts)) = &args[2] {
                            let has_topn = opts.split(';').any(|p| {
                                p.split_once('=')
                                    .map(|(k, _)| k.trim().eq_ignore_ascii_case("topn"))
                                    .unwrap_or(false)
                            });
                            if has_topn {
                                return self.err("topn is not a valid filter_fulltext option");
                            }
                            validate_fulltext_options(opts)?;
                        }
                    }
                    Ok(ExprAst::Func { name: s, args })
                } else {
                    self.advance();
                    // A qualified column may be dotted (`t1.c1`).
                    let mut name = s;
                    while matches!(self.peek(), Token::Op(o) if o == ".") {
                        self.advance();
                        match self.advance() {
                            Token::Ident(part) | Token::QuotedIdent(part) => {
                                name.push('.');
                                name.push_str(&part);
                            }
                            _ => break,
                        }
                    }
                    Ok(ExprAst::Column(name))
                }
            }
            _ => self.err("expected expression"),
        }
    }

    /// Parses `[a, b, …]`, `[a b c]` or a sparse `[i:v, …]`. Elements are stored as
    /// their textual form (re-joined without spaces) so rendering round-trips.
    fn array_literal(&mut self) -> Result<Literal> {
        self.expect(Token::LBracket)?;
        let mut items: Vec<String> = Vec::new();
        loop {
            if self.peek() == &Token::RBracket {
                break;
            }
            let first = self.atom_text()?;
            if self.peek() == &Token::Colon {
                self.advance();
                let second = self.atom_text()?;
                items.push(format!("{first}:{second}"));
            } else {
                items.push(first);
            }
            if self.peek() == &Token::Comma {
                self.advance();
            } else if self.peek() == &Token::RBracket {
                break;
            }
            // space-separated elements continue the loop
        }
        self.expect(Token::RBracket)?;
        Ok(Literal::Array(items))
    }

    fn atom_text(&mut self) -> Result<String> {
        if self.peek() == &Token::LBracket {
            return Ok(self.array_literal()?.to_slt_string());
        }
        if self.peek() == &Token::LBrace {
            return Ok(self.brace_literal()?.to_slt_string());
        }
        match self.advance() {
            Token::Int(i) => Ok(i.to_string()),
            Token::Float(f) => Ok(fmt_float(f)),
            Token::Str(s) => Ok(s),
            Token::Ident(s) => Ok(s),
            other => self.err(&format!("bad array element {other:?}")),
        }
    }

    /// Parses a brace set literal `{0, 1, 2}`.
    fn brace_literal(&mut self) -> Result<Literal> {
        self.expect(Token::LBrace)?;
        let mut items: Vec<String> = Vec::new();
        while self.peek() != &Token::RBrace && self.peek() != &Token::Eof {
            let t = self.atom_text()?;
            items.push(t);
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(Token::RBrace)?;
        Ok(Literal::Array(items))
    }

    /// Parses
    /// `SEARCH MATCH <KIND> (col, args…) [, MATCH …] [, QUERY(…)] [, FUSION(…)]`.
    fn search_clause(&mut self) -> Result<SearchClause> {
        let mut out = SearchClause::default();
        loop {
            // `QUERY('…')` is a bare search term; `MATCH <KIND> (…)` is the
            // keyword form (TEXT / VECTOR / …).
            let is_query =
                matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("QUERY"));
            if is_query {
                self.advance();
                self.expect(Token::LParen)?;
                let column = match self.expr()? {
                    ExprAst::Column(c) => c,
                    ExprAst::Literal(Literal::Str(s)) => s,
                    _ => return self.err("expected query text"),
                };
                let mut args = Vec::new();
                while self.peek() == &Token::Comma {
                    self.advance();
                    args.push(self.expr()?);
                }
                self.expect(Token::RParen)?;
                out.matches.push(MatchClause {
                    kind: "QUERY".into(),
                    column,
                    args,
                    filter: None,
                });
            } else {
                self.expect_kw("MATCH")?;
                let kind = self.expect_ident()?.to_ascii_uppercase();
                self.expect(Token::LParen)?;
                let column = match self.expr()? {
                    ExprAst::Column(c) => c,
                    ExprAst::Literal(Literal::Str(s)) => s,
                    _ => return self.err("expected match column"),
                };
                let mut args = Vec::new();
                let mut filter = None;
                while self.peek() == &Token::Comma {
                    self.advance();
                    if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("WHERE")) {
                        self.advance();
                        filter = Some(self.predicate()?);
                        break;
                    }
                    args.push(self.expr()?);
                }
                self.expect(Token::RParen)?;
                if kind.eq_ignore_ascii_case("TEXT") && args.len() >= 2 {
                    if let ExprAst::Literal(Literal::Str(opts)) = &args[1] {
                        validate_fulltext_options(opts)?;
                    }
                }
                // `MATCH VECTOR (col, vec, 'elem', 'metric', k)`: the metric must
                // suit the element type (`hamming` only for bit vectors).
                if kind.eq_ignore_ascii_case("VECTOR") && args.len() >= 3 {
                    if let (
                        ExprAst::Literal(Literal::Str(elem)),
                        ExprAst::Literal(Literal::Str(metric)),
                    ) = (&args[1], &args[2])
                    {
                        let elem = elem.to_ascii_lowercase();
                        let metric = metric.to_ascii_lowercase();
                        let is_bit = elem.eq_ignore_ascii_case("bit");
                        if is_bit && metric != "hamming" {
                            return self.err("bit vectors support only the hamming metric");
                        }
                        if !is_bit && metric == "hamming" {
                            return self.err("hamming metric requires a bit vector");
                        }
                    }
                }
                out.matches.push(MatchClause {
                    kind,
                    column,
                    args,
                    filter,
                });
            }
            if self.eat_kw("WITH") {
                out.with_opts = Some(self.paren_list_text()?);
            }
            if self.eat_kw("USING") {
                self.expect_kw("INDEX")?;
                out.using_index = Some(self.paren_list_text()?);
            }
            // `IGNORE INDEX` disables index selection
            if self.eat_kw("IGNORE") {
                self.expect_kw("INDEX")?;
            }
            let next_is_term = self.peek() == &Token::Comma
                && matches!(self.toks.get(self.pos + 1), Some(Token::Ident(s))
                    if s.eq_ignore_ascii_case("MATCH") || s.eq_ignore_ascii_case("QUERY"));
            if next_is_term {
                self.advance(); // comma
                continue;
            }
            // Zero or more `FUSION(…)` tails; `… , FUSION('rrf'), FUSION('match_tensor', …)`
            // chains them. The last one decides the final score in the executor.
            loop {
                let fusion_here =
                    matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("FUSION"));
                let comma_fusion = self.peek() == &Token::Comma
                    && matches!(self.toks.get(self.pos + 1), Some(Token::Ident(s)) if s.eq_ignore_ascii_case("FUSION"));
                if !fusion_here && !comma_fusion {
                    break;
                }
                if self.peek() == &Token::Comma {
                    self.advance();
                }
                self.eat_kw("FUSION");
                self.expect(Token::LParen)?;
                out.fusion = Some(match self.expr()? {
                    ExprAst::Literal(Literal::Str(s)) => s,
                    ExprAst::Column(c) => c,
                    _ => String::new(),
                });
                if self.peek() == &Token::Comma {
                    self.advance();
                    out.fusion_params = Some(match self.expr()? {
                        ExprAst::Literal(Literal::Str(s)) => s,
                        ExprAst::Column(c) => c,
                        _ => String::new(),
                    });
                } else {
                    out.fusion_params = None;
                }
                out.fusions.push((
                    out.fusion.clone().unwrap_or_default(),
                    out.fusion_params.clone().unwrap_or_default(),
                ));
                self.expect(Token::RParen)?;
            }
            break;
        }
        Ok(out)
    }

    /// Reads a single COPY option value (string / identifier / number).
    fn copy_option_value(&mut self) -> String {
        match self.advance() {
            Token::Str(s) => s,
            Token::Ident(s) => s,
            Token::Int(i) => i.to_string(),
            Token::Float(f) => fmt_float(f),
            _ => String::new(),
        }
    }

    /// Parses a parenthesised, comma-separated identifier list
    /// (used by `WITH <name> (<col>, …) AS …`).
    fn ident_list(&mut self) -> Result<Vec<String>> {
        self.expect(Token::LParen)?;
        let mut names = Vec::new();
        loop {
            names.push(self.expect_ident()?);
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(Token::RParen)?;
        Ok(names)
    }

    /// Consumes a parenthesised token run and returns its text joined by spaces.
    fn paren_list_text(&mut self) -> Result<String> {
        self.expect(Token::LParen)?;
        let mut depth = 1i32;
        let mut parts: Vec<String> = Vec::new();
        while depth > 0 {
            match self.advance() {
                Token::LParen => {
                    depth += 1;
                    parts.push("(".into());
                }
                Token::RParen => {
                    depth -= 1;
                    if depth > 0 {
                        parts.push(")".into());
                    }
                }
                Token::Comma => parts.push(",".into()),
                Token::Colon => parts.push(":".into()),
                Token::Star => parts.push("*".into()),
                Token::LBracket => parts.push("[".into()),
                Token::RBracket => parts.push("]".into()),
                Token::LBrace => parts.push("{".into()),
                Token::RBrace => parts.push("}".into()),
                Token::Ident(s) => parts.push(s),
                Token::QuotedIdent(s) => parts.push(format!("\"{s}\"")),
                Token::Int(i) => parts.push(i.to_string()),
                Token::Float(f) => parts.push(fmt_float(f)),
                Token::Str(s) => parts.push(s),
                Token::Op(o) => parts.push(o),
                Token::Eof => break,
                Token::Semicolon => break,
            }
        }
        Ok(parts.join(" "))
    }

    /// Parses the `(name [= value], …)` list following a column type
    /// (`with_index_param_list`, `parser.y:4302`) and maps the sparse storage
    /// hints `sort` / `sorted` to [`SparseStore`] (`sparse_info.cpp:29-42`).
    ///
    /// Every other option is returned as `(KEY, value)` so a `MULTIVECTOR`
    /// column can carry its storage codec in its declared type text (the
    /// `WITH (STORAGE = …)` suffix the catalog also persists). For other
    /// column types the list stays inert, as in the reference.
    #[allow(clippy::type_complexity)]
    fn column_option_list(&mut self) -> Result<(Option<SparseStore>, Vec<(String, String)>)> {
        let mut store = None;
        let mut options = Vec::new();
        for (key, value) in self.option_list()? {
            match key.to_ascii_lowercase().as_str() {
                "sort" => store = Some(SparseStore::Sort),
                "sorted" => store = Some(SparseStore::Sorted),
                _ => options.push((key, value)),
            }
        }
        Ok((store, options))
    }

    fn column_defs(&mut self) -> Result<Vec<ColumnDef>> {
        let mut cols = Vec::new();
        loop {
            let name = self.expect_ident()?;
            let (ty, mut type_text) = self.parse_type()?;
            let mut default = None;
            let mut not_null = false;
            let mut explicit_null = false;
            let mut primary_key = false;
            let mut comment = None;
            let mut sparse_store = None;
            let mut column_options: Vec<(String, String)> = Vec::new();
            // Column constraints. The reference rejects a stray identifier
            // between columns (e.g. a missing comma), so only known constraint
            // forms are accepted here.
            loop {
                // `with_index_param_list` after the type (`parser.y:820`):
                // e.g. `SPARSE(FLOAT, 30000) WITH (SORTED)`.
                if self.eat_kw("WITH") {
                    let (store, options) = self.column_option_list()?;
                    if store.is_some() {
                        sparse_store = store;
                    }
                    column_options.extend(options);
                    continue;
                }
                if self.eat_kw("NOT") {
                    let _ = self.eat_kw("NULL");
                    not_null = true;
                    continue;
                }
                if self.eat_kw("NULL") {
                    explicit_null = true;
                    continue;
                }
                if self.eat_kw("PRIMARY") {
                    let _ = self.eat_kw("KEY");
                    primary_key = true;
                    continue;
                }
                if self.eat_kw("UNIQUE") {
                    continue;
                }
                if self.eat_kw("DEFAULT") {
                    default = Some(self.literal()?);
                    continue;
                }
                if self.eat_kw("COMMENT") {
                    if let Token::Str(c) = self.peek().clone() {
                        self.advance();
                        comment = Some(c);
                    }
                    continue;
                }
                match self.peek() {
                    Token::Comma | Token::RParen | Token::Eof => break,
                    // consume a balanced group (e.g. `WITH (sort)`)
                    Token::LParen => {
                        let mut depth = 0i32;
                        loop {
                            match self.advance() {
                                Token::LParen => depth += 1,
                                Token::RParen => {
                                    depth -= 1;
                                    if depth == 0 {
                                        break;
                                    }
                                }
                                Token::Eof | Token::Semicolon => break,
                                _ => {}
                            }
                        }
                    }
                    _ => {
                        return Err(Error::Invalid(format!(
                            "parser: unexpected token after column '{}'",
                            name
                        )));
                    }
                }
            }
            // A `MULTIVECTOR` column's `WITH (…)` options are part of its
            // declared type: the storage codec travels with the type text
            // through the catalog, WAL and block encoder, the same way
            // `SPARSE … WITH (SORTED)` does.
            if !column_options.is_empty()
                && type_text
                    .trim_start()
                    .to_ascii_uppercase()
                    .starts_with("MULTIVECTOR")
            {
                let suffix = column_options
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                type_text = format!("{type_text} WITH ({suffix})");
            }
            // A primary key is implicitly `NOT NULL`, so pairing it with an
            // explicit `NULL` (either spelling) is contradictory, as is
            // `NOT NULL NULL`.
            if explicit_null && (primary_key || not_null) {
                return Err(Error::Invalid(format!(
                    "parser: conflicting NULL constraint on column '{name}'"
                )));
            }
            cols.push(ColumnDef {
                name,
                ty,
                type_text,
                default,
                not_null,
                comment,
                sparse_store,
            });
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        Ok(cols)
    }

    fn parse_type(&mut self) -> Result<(LogicalType, String)> {
        let t = self.expect_ident()?.to_ascii_uppercase();
        let base = match t.as_str() {
            "BOOL" | "BOOLEAN" => LogicalType::Boolean,
            "TINYINT" => LogicalType::TinyInt,
            "SMALLINT" => LogicalType::SmallInt,
            "INT" | "INTEGER" => LogicalType::Integer,
            "BIGINT" => LogicalType::BigInt,
            "FLOAT" | "REAL" => LogicalType::Float,
            "DOUBLE" => LogicalType::Double,
            "VARCHAR" | "TEXT" | "STRING" => LogicalType::Varchar,
            _ => LogicalType::Invalid, // tolerate unknown/extra types
        };
        let mut text = t.clone();
        // Consume a balanced parameter list, e.g. `TENSOR(FLOAT,16)` or `VARCHAR(20)`.
        if self.peek() == &Token::LParen {
            let mut depth = 0i32;
            let mut inner = String::new();
            loop {
                match self.advance() {
                    Token::LParen => {
                        depth += 1;
                        if depth > 1 {
                            inner.push('(');
                        }
                    }
                    Token::RParen => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                        inner.push(')');
                    }
                    Token::Eof | Token::Semicolon => break,
                    Token::Comma => inner.push(','),
                    Token::Ident(s) => inner.push_str(&s.to_ascii_uppercase()),
                    Token::Int(i) => inner.push_str(&i.to_string()),
                    Token::Star => inner.push('*'),
                    Token::LBracket => inner.push('['),
                    Token::RBracket => inner.push(']'),
                    Token::Str(s) => inner.push_str(&s),
                    Token::Op(o) => inner.push_str(&o),
                    Token::Float(f) => inner.push_str(&format!("{f}")),
                    _ => {}
                }
            }
            text = format!("{t}({inner})");
        }
        Ok((base, text))
    }

    fn literals(&mut self) -> Result<Vec<Literal>> {
        let mut out = Vec::new();
        loop {
            out.push(self.literal()?);
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        Ok(out)
    }

    fn literal(&mut self) -> Result<Literal> {
        match self.peek().clone() {
            Token::Int(i) => {
                self.advance();
                Ok(Literal::Int(i))
            }
            Token::Float(f) => {
                self.advance();
                Ok(Literal::Float(f))
            }
            Token::Str(s) => {
                self.advance();
                Ok(Literal::Str(s))
            }
            Token::LBracket => self.array_literal(),
            Token::LBrace => self.brace_literal(),
            Token::Ident(s) if s.eq_ignore_ascii_case("NULL") => {
                self.advance();
                Ok(Literal::Null)
            }
            Token::Ident(s)
                if s.eq_ignore_ascii_case("TRUE") || s.eq_ignore_ascii_case("FALSE") =>
            {
                self.advance();
                Ok(Literal::Str(s.to_ascii_lowercase()))
            }
            // Typed literals: `DATE '…'`, `TIMESTAMP '…'`, `INTERVAL '…'`, …
            Token::Ident(s)
                if matches!(
                    s.to_ascii_uppercase().as_str(),
                    "DATE" | "TIME" | "TIMESTAMP" | "DATETIME" | "INTERVAL" | "JSON"
                ) =>
            {
                self.advance();
                let kind = s.to_ascii_uppercase();
                let inner = self.literal()?;
                match inner {
                    Literal::Str(v) => Ok(Literal::Str(typed_literal_value(&kind, &v)?)),
                    other => Ok(other),
                }
            }
            _ => self.err("expected literal"),
        }
    }

    fn select_items(&mut self) -> Result<(Vec<SelectItem>, Vec<Option<String>>)> {
        let mut aliases: Vec<Option<String>> = Vec::new();
        let mut items = Vec::new();
        loop {
            let item = match self.peek() {
                Token::Star => {
                    self.advance();
                    SelectItem::Star
                }
                Token::LParen => SelectItem::Expr(self.expr()?),
                Token::Ident(n) if n.eq_ignore_ascii_case("NOT") => {
                    self.advance();
                    match select_item_to_expr(&self.select_items().map(|(mut v, _)| {
                        if v.is_empty() {
                            SelectItem::Literal(Literal::Null)
                        } else {
                            v.remove(0)
                        }
                    })?) {
                        Some(inner) => SelectItem::Expr(ExprAst::Not(Box::new(inner))),
                        None => SelectItem::Literal(Literal::Null),
                    }
                }
                Token::Int(_) | Token::Float(_) | Token::Str(_) => {
                    SelectItem::Literal(self.literal()?)
                }
                // A quoted name is a select-list name, so it can be aggregated
                // (`SELECT "c"`), projected as an expression (`SELECT "c" + 1`)
                // or, with no operator, a plain column.
                Token::QuotedIdent(_) => match self.expr()? {
                    ExprAst::Column(c) => SelectItem::Column(c),
                    other => SelectItem::Expr(other),
                },
                // A leading unary sign (`SELECT -a`, `SELECT -1`).
                Token::Op(op) if op == "-" || op == "+" => SelectItem::Expr(self.expr()?),
                Token::Ident(s) if s.eq_ignore_ascii_case("NULL") => {
                    SelectItem::Literal(self.literal()?)
                }
                Token::Ident(_) => {
                    if matches!(self.toks.get(self.pos + 1), Some(Token::LParen)) {
                        let name = match self.peek() {
                            Token::Ident(s) => s.to_ascii_uppercase(),
                            _ => unreachable!(),
                        };
                        if is_agg_name(&name) {
                            let n = self.expect_ident()?;
                            SelectItem::Aggregate(self.aggregate_name(n)?)
                        } else {
                            // let `atom` handle CAST and generic function calls
                            match self.atom()? {
                                ExprAst::Func { name, args } => SelectItem::Func { name, args },
                                other => SelectItem::Expr(other),
                            }
                        }
                    } else if matches!(
                        self.toks.get(self.pos + 1),
                        Some(Token::Op(o)) if matches!(o.as_str(), "=" | "==" | "!=" | "<>" | "<" | ">" | "<=" | ">=")
                    ) {
                        // `c1 > 0.1 and c2 < 3.0` — a projected predicate.
                        let p = self.predicate()?;
                        match predicate_to_expr(&p) {
                            Some(e) => SelectItem::Expr(e),
                            None => return self.err("unsupported expression in select list"),
                        }
                    } else if matches!(self.toks.get(self.pos + 1), Some(Token::Op(_))) {
                        // `c1 + 1` / `c2 * 2.0` — a projected expression, not a
                        // bare column.
                        match self.expr()? {
                            ExprAst::Column(c) => SelectItem::Column(c),
                            other => SelectItem::Expr(other),
                        }
                    } else {
                        SelectItem::Column(self.expect_ident()?)
                    }
                }
                _ => return self.err("expected select item"),
            };
            // Absorb a trailing `IS [NOT] NULL` (projected as a boolean expression).
            let item = if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("IS")) {
                match select_item_to_expr(&item) {
                    Some(inner) => {
                        self.advance(); // IS
                        let neg = self.eat_kw("NOT");
                        self.expect_kw("NULL")?;
                        SelectItem::Func {
                            name: if neg { "IS_NOT_NULL" } else { "IS_NULL" }.to_string(),
                            args: vec![inner],
                        }
                    }
                    None => item,
                }
            } else {
                item
            };
            // Absorb boolean connectives (`expr AND expr` / `expr OR expr`).
            let item = {
                let mut acc = item;
                loop {
                    let is_and =
                        matches!(self.peek(), Token::Ident(k) if k.eq_ignore_ascii_case("AND"));
                    let is_or =
                        matches!(self.peek(), Token::Ident(k) if k.eq_ignore_ascii_case("OR"));
                    if !is_and && !is_or {
                        break;
                    }
                    let left = match select_item_to_expr(&acc) {
                        Some(l) => l,
                        None => break,
                    };
                    self.advance();
                    // the right-hand side is a predicate (`num > 2`) or a value
                    let save = self.pos;
                    let right = match self.comparison().ok().and_then(|p| predicate_to_expr(&p)) {
                        Some(e) => e,
                        None => {
                            self.pos = save;
                            let right_item = match self.select_items() {
                                Ok((mut v, _)) if !v.is_empty() => v.remove(0),
                                _ => SelectItem::Literal(Literal::Null),
                            };
                            select_item_to_expr(&right_item)
                                .unwrap_or(ExprAst::Literal(Literal::Null))
                        }
                    };
                    acc = SelectItem::Expr(if is_and {
                        ExprAst::And(Box::new(left), Box::new(right))
                    } else {
                        ExprAst::Or(Box::new(left), Box::new(right))
                    });
                }
                acc
            };
            // Absorb a trailing comparison (projected as a boolean expression).
            let item = match self.peek().clone() {
                Token::Op(s) if cmp_op(&s).is_some() => match select_item_to_expr(&item) {
                    Some(left) => {
                        let op = cmp_op(&s).unwrap();
                        self.advance();
                        let right = self.expr()?;
                        SelectItem::Expr(ExprAst::Cmp(Box::new(left), op, Box::new(right)))
                    }
                    None => item,
                },
                _ => item,
            };
            // Absorb a trailing arithmetic expression (`MAX(c1)+SUM(c2)`).
            let needs_more = match self.peek() {
                Token::Star => true,
                Token::Op(s) => s == "+" || s == "-" || s == "/" || s == "%",
                _ => false,
            };
            let item = if needs_more {
                match select_item_to_expr(&item) {
                    Some(left) => SelectItem::Expr(self.continue_binary(left)?),
                    None => item,
                }
            } else {
                item
            };
            items.push(item);
            // capture an output alias: `<expr> AS name`
            let mut alias = None;
            if self.eat_kw("AS") {
                if let Token::Ident(n) = self.peek().clone() {
                    alias = Some(n);
                    self.advance();
                }
            }
            aliases.push(alias);
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        Ok((items, aliases))
    }

    fn aggregate_name(&mut self, name: String) -> Result<SelectAgg> {
        let name = name.to_ascii_uppercase();
        let func =
            agg_func(&name).ok_or_else(|| Error::Invalid(format!("unknown aggregate {name}")))?;
        self.expect(Token::LParen)?;
        let distinct = self.eat_kw("DISTINCT");
        let mut args: Vec<String> = Vec::new();
        let mut arg_exprs: Vec<Option<ExprAst>> = Vec::new();
        let mut saw_star = false;
        if self.peek() == &Token::Star {
            self.advance();
            saw_star = true;
        } else {
            loop {
                if self.peek() == &Token::RParen {
                    break;
                }
                // A plain column becomes an `args` name; anything else (e.g.
                // `c1 + 1`, `CAST(c2 AS INTEGER)`) is kept as an expression.
                let e = self.expr()?;
                match e {
                    ExprAst::Column(c) => {
                        args.push(c);
                        arg_exprs.push(None);
                    }
                    other => {
                        args.push(expr_text(&other));
                        arg_exprs.push(Some(other));
                    }
                }
                if self.peek() == &Token::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        // tolerate trailing tokens before the closing paren
        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            self.advance();
        }
        self.expect(Token::RParen)?;
        // `COUNT()` / `SUM()` with no argument is invalid; a sentinel empty
        // argument fails column resolution later.
        if args.is_empty() && !saw_star {
            args.push(String::new());
            arg_exprs.push(None);
        }
        Ok(SelectAgg {
            func,
            args,
            arg_exprs,
            distinct,
        })
    }

    /// Continues a binary expression from an already-parsed left operand.
    fn continue_binary(&mut self, mut left: ExprAst) -> Result<ExprAst> {
        loop {
            let op = match self.peek() {
                Token::Star => Some(BinOp::Mul),
                Token::Op(s) if s == "/" => Some(BinOp::Div),
                Token::Op(s) if s == "%" => Some(BinOp::Mod),
                _ => None,
            };
            match op {
                Some(op) => {
                    self.advance();
                    let right = self.atom()?;
                    left = ExprAst::Binary(Box::new(left), op, Box::new(right));
                }
                None => break,
            }
        }
        loop {
            let op = match self.peek() {
                Token::Op(s) if s == "+" => Some(BinOp::Add),
                Token::Op(s) if s == "-" => Some(BinOp::Sub),
                _ => None,
            };
            match op {
                Some(op) => {
                    self.advance();
                    let right = self.term()?;
                    left = ExprAst::Binary(Box::new(left), op, Box::new(right));
                }
                None => break,
            }
        }
        Ok(left)
    }
}

/// Converts a select item into an expression so a binary tail can be parsed.
/// Converts a parsed predicate back into an expression (for projected
/// `expr AND/OR predicate` terms).
fn predicate_to_expr(p: &Predicate) -> Option<ExprAst> {
    Some(match p {
        Predicate::Cmp(a, op, b) => ExprAst::Cmp(Box::new(a.clone()), *op, Box::new(b.clone())),
        Predicate::Bool(a, BoolOp::And, b) => ExprAst::And(
            Box::new(predicate_to_expr(a)?),
            Box::new(predicate_to_expr(b)?),
        ),
        Predicate::Bool(a, BoolOp::Or, b) => ExprAst::Or(
            Box::new(predicate_to_expr(a)?),
            Box::new(predicate_to_expr(b)?),
        ),
        Predicate::Not(a) => ExprAst::Not(Box::new(predicate_to_expr(a)?)),
        // A bare value is a "truthy" predicate; its expression is the value.
        Predicate::IsTrue(e) => e.clone(),
        Predicate::Like(a, pat, _, neg) => ExprAst::Func {
            name: if *neg { "NOT LIKE" } else { "LIKE" }.to_string(),
            args: vec![a.clone(), pat.clone()],
        },
        Predicate::IsNull(a, neg) => ExprAst::Func {
            name: if *neg { "IS_NOT_NULL" } else { "IS_NULL" }.to_string(),
            args: vec![a.clone()],
        },
        Predicate::In(a, values, neg) => {
            let mut args = vec![a.clone()];
            args.extend(values.iter().cloned());
            ExprAst::Func {
                name: if *neg { "NOT IN" } else { "IN" }.to_string(),
                args,
            }
        }
    })
}

fn select_item_to_expr(item: &SelectItem) -> Option<ExprAst> {
    match item {
        SelectItem::Column(c) => Some(ExprAst::Column(c.clone())),
        SelectItem::Literal(l) => Some(ExprAst::Literal(l.clone())),
        SelectItem::Func { name, args } => Some(ExprAst::Func {
            name: name.clone(),
            args: args.clone(),
        }),
        // The aggregate keeps its own shape: a flattening to `Func` dropped
        // `distinct` and the computed argument, so `SUM(DISTINCT c1) + 0`
        // silently became a plain SUM and `SUM(c1 + 1) + 0` looked for a
        // column named `(c1Add1)`.
        SelectItem::Aggregate(a) => Some(ExprAst::Agg {
            func: a.func,
            args: a
                .args
                .iter()
                .zip(a.arg_exprs.iter())
                .map(|(text, expr)| match expr {
                    Some(e) => e.clone(),
                    None => ExprAst::Column(text.clone()),
                })
                .collect(),
            distinct: a.distinct,
            star: a.args.is_empty() && a.arg_exprs.is_empty(),
        }),
        _ => None,
    }
}

/// Normalises a typed date/time literal to Infinity's zero-padded text form.
/// Validates fulltext option strings. `minimum_should_match` follows the
/// Lucene spec: whitespace-separated `<int>` / `<int>%` / `<int><<int>%`
/// clauses, with percentages within -100..=100.
fn validate_fulltext_options(opts: &str) -> Result<()> {
    for part in opts.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let value = v.trim();
        // The reference parses every option of a `filter_fulltext` with
        // `SearchOptions` and rejects a value it does not understand
        // (`filter_expression_push_down_indexscanfilter_impl.cpp:856-952`).
        // Accepting one silently answers a different question than the one
        // asked: `operator=bogus` would fall back to the default `or`.
        match key.as_str() {
            "operator" => {
                if !value.eq_ignore_ascii_case("and") && !value.eq_ignore_ascii_case("or") {
                    return Err(Error::Invalid(
                        "operator option must be \"and\" or \"or\"".into(),
                    ));
                }
            }
            "similarity" => {
                if !value.eq_ignore_ascii_case("bm25") && !value.eq_ignore_ascii_case("boolean") {
                    return Err(Error::Invalid(
                        "similarity option must be \"BM25\" or \"boolean\"".into(),
                    ));
                }
            }
            "block_max" => {
                let known = matches!(
                    value.to_ascii_lowercase().as_str(),
                    "" | "auto"
                        | "batch"
                        | "false"
                        | "heap_bmw"
                        | "heap"
                        | "true"
                        | "bmw"
                        | "compare"
                );
                if !known {
                    return Err(Error::Invalid(
                        "block_max option must be empty, auto, heap_bmw, batch, false, true, bmw, or compare"
                            .into(),
                    ));
                }
            }
            // `bm25_param_b` is a weight in [0, 1]; the deltas are
            // non-negative additions to the score.
            "bm25_param_b" => {
                let b = value.parse::<f64>().map_err(|_| {
                    Error::Invalid("bm25_param_b must be a float in [0.0, 1.0]".into())
                })?;
                if !(0.0..=1.0).contains(&b) {
                    return Err(Error::Invalid(
                        "bm25_param_b must be in the range [0.0, 1.0]. default value: 0.75".into(),
                    ));
                }
            }
            "bm25_param_k1"
            | "bm25_param_delta"
            | "bm25_param_delta_term"
            | "bm25_param_delta_phrase" => {
                let n = value
                    .parse::<f64>()
                    .map_err(|_| Error::Invalid(format!("{key} must be a non-negative float")))?;
                if n < 0.0 {
                    return Err(Error::Invalid(format!(
                        "{key} must be a non-negative float"
                    )));
                }
            }
            "minimum_should_match" => {
                for clause in value.split_whitespace() {
                    // an optional `n<` conditional prefix
                    let spec = match clause.split_once('<') {
                        Some((prefix, rest)) => {
                            if prefix.trim().parse::<i64>().is_err() {
                                return Err(Error::Invalid(
                                    "minimum_should_match prefix must be an integer".into(),
                                ));
                            }
                            rest
                        }
                        None => clause,
                    };
                    let (num, pct) = match spec.strip_suffix('%') {
                        Some(num) => (num, true),
                        None => (spec, false),
                    };
                    let Ok(n) = num.trim().parse::<i64>() else {
                        return Err(Error::Invalid(
                            "minimum_should_match must be an integer count or percentage".into(),
                        ));
                    };
                    if pct && !(-100..=100).contains(&n) {
                        return Err(Error::Invalid(
                            "minimum_should_match percentage must be within -100..=100%".into(),
                        ));
                    }
                }
            }
            // Options the reference reads but does not validate by value, and
            // the ones its service layer consumes.
            "threshold" | "default_field" | "filter" | "index_name" | "ignore_index" | "topn"
            | "tail" | "alpha" | "beta" | "use_tail" | "rank_features" => {}
            _ => {}
        }
    }
    Ok(())
}

/// Validates the parenthesised CREATE INDEX target. Supported forms:
/// a plain column; a function call whose first argument is a column and whose
/// remaining arguments are atoms; or a top-level expression over a single
/// column. Aggregates, multi-column and function-of-expression forms fail.
/// Renders tokens back into SQL text (string literals re-quoted) so a captured
/// subquery can be re-parsed by the executor.
pub fn render_tokens_as_sql(toks: &[Token]) -> String {
    let mut out = String::new();
    for (i, t) in toks.iter().enumerate() {
        if i > 0 && !matches!(t, Token::Comma | Token::RParen | Token::Semicolon) {
            out.push(' ');
        }
        match t {
            Token::Str(s) => {
                out.push('\'');
                out.push_str(&s.replace('\'', "''"));
                out.push('\'');
            }
            Token::Ident(s) => out.push_str(s),
            // A quoted name keeps its quotes: the text is re-parsed, and an
            // unquoted rendering would let a name that needs quoting (a dash,
            // a keyword) change meaning.
            Token::QuotedIdent(s) => {
                out.push('"');
                out.push_str(s);
                out.push('"');
            }
            Token::Int(i) => out.push_str(&i.to_string()),
            Token::Float(f) => out.push_str(&fmt_float(*f)),
            Token::Op(o) => out.push_str(o),
            Token::Star => out.push('*'),
            Token::LParen => out.push('('),
            Token::RParen => out.push(')'),
            Token::Comma => out.push(','),
            Token::Colon => out.push(':'),
            Token::Semicolon => out.push(';'),
            Token::Eof => break,
            Token::LBracket => out.push('['),
            Token::RBracket => out.push(']'),
            Token::LBrace => out.push('{'),
            Token::RBrace => out.push('}'),
        }
    }
    out
}

fn index_column_from(toks: &[Token]) -> Result<String> {
    if toks.is_empty() {
        return Err(Error::Invalid("empty index expression".into()));
    }
    if toks.len() == 1 {
        return match &toks[0] {
            Token::Ident(n) => Ok(n.clone()),
            _ => Err(Error::Invalid("invalid index column".into())),
        };
    }
    let is_func = matches!(
        (toks.first(), toks.get(1)),
        (Some(Token::Ident(_)), Some(Token::LParen))
    ) && toks.last() == Some(&Token::RParen);
    if is_func {
        let Token::Ident(f) = &toks[0] else {
            return Err(Error::Invalid("unsupported index expression".into()));
        };
        if agg_func(&f.to_ascii_uppercase()).is_some() {
            return Err(Error::Invalid(format!(
                "unsupported index expression '{f}'"
            )));
        }
        let inner = &toks[2..toks.len() - 1];
        let mut depth = 0i32;
        let mut has_column = false;
        for (i, t) in inner.iter().enumerate() {
            match t {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::Ident(_) if depth == 0 => {
                    // a bare identifier (not a nested call) is a column
                    if !matches!(inner.get(i + 1), Some(Token::LParen)) {
                        has_column = true;
                    }
                }
                Token::Op(_) | Token::Star if depth == 0 => {
                    return Err(Error::Invalid(format!(
                        "unsupported index expression '{f}'"
                    )))
                }
                _ => {}
            }
        }
        // Record the canonical expression text (`sqrt(c1)`, `substring(c2,0,5)`)
        // so the planner can match a functional-index predicate.
        let inner_txt: String = inner
            .iter()
            .map(|t| match t {
                Token::Ident(s) => s.clone(),
                Token::Int(i) => i.to_string(),
                Token::Str(s) => s.clone(),
                Token::Star => "*".to_string(),
                Token::Op(o) => o.clone(),
                Token::Comma => ",".to_string(),
                Token::LParen => "(".to_string(),
                Token::RParen => ")".to_string(),
                other => format!("{other:?}"),
            })
            .collect();
        return if has_column {
            Ok(format!("{}({inner_txt})", f.to_ascii_lowercase()))
        } else {
            Err(Error::Invalid(format!(
                "unsupported index expression '{f}'"
            )))
        };
    }
    // a top-level expression is supported only over a single column
    let columns = toks
        .iter()
        .enumerate()
        .filter(|(i, t)| {
            matches!(t, Token::Ident(s) if !s.eq_ignore_ascii_case("AS")
                && !matches!(toks.get(i + 1), Some(Token::LParen)))
        })
        .count();
    if columns == 1 {
        // no materialised index for an expression target
        Ok(String::new())
    } else {
        Err(Error::Invalid("unsupported index expression".into()))
    }
}

/// A canonical text for an expression (used to label aggregate arguments).
fn expr_text(e: &ExprAst) -> String {
    match e {
        ExprAst::Column(c) => c.clone(),
        ExprAst::Literal(l) => l.to_slt_string(),
        ExprAst::Func { name, args } => format!(
            "{}({})",
            name.to_ascii_lowercase(),
            args.iter().map(expr_text).collect::<Vec<_>>().join(",")
        ),
        ExprAst::Agg {
            func,
            args,
            distinct,
            star,
        } => {
            let inner = if *star {
                "*".to_string()
            } else {
                args.iter().map(expr_text).collect::<Vec<_>>().join(",")
            };
            format!(
                "{}({}{})",
                func.as_str(),
                if *distinct { "distinct " } else { "" },
                inner
            )
        }
        ExprAst::Binary(a, op, b) => format!("({}{:?}{})", expr_text(a), op, expr_text(b)),
        ExprAst::Cmp(a, op, b) => format!("({}{:?}{})", expr_text(a), op, expr_text(b)),
        ExprAst::Not(a) => format!("not({})", expr_text(a)),
        ExprAst::And(a, b) => format!("({} and {})", expr_text(a), expr_text(b)),
        ExprAst::Or(a, b) => format!("({} or {})", expr_text(a), expr_text(b)),
    }
}

/// Validates and normalises a typed literal (`DATE '…'`, `INTERVAL '…'`, …).
/// The reference rejects impossible dates and malformed interval payloads at
/// parse time, so the parser does too.
fn typed_literal_value(kind: &str, raw: &str) -> Result<String> {
    match kind {
        "DATE" => {
            validate_date(raw)?;
            Ok(normalize_datetime(kind, raw))
        }
        "TIME" => {
            validate_time(raw)?;
            Ok(normalize_datetime(kind, raw))
        }
        "TIMESTAMP" | "DATETIME" => {
            if let Some((date, time)) = raw.trim().split_once(' ') {
                validate_date(date)?;
                validate_time(time)?;
            } else {
                validate_date(raw)?;
            }
            Ok(normalize_datetime(kind, raw))
        }
        "INTERVAL" => {
            let mut parts = raw.split_whitespace();
            let (Some(n), Some(unit), None) = (parts.next(), parts.next(), parts.next()) else {
                return Err(Error::Invalid(format!("invalid interval literal '{raw}'")));
            };
            n.parse::<i64>()
                .map_err(|_| Error::Invalid(format!("invalid interval amount '{n}'")))?;
            let unit = unit.to_ascii_uppercase();
            let base = unit.strip_suffix('S').unwrap_or(&unit);
            if !matches!(
                base,
                "YEAR" | "MONTH" | "DAY" | "HOUR" | "MINUTE" | "SECOND"
            ) {
                return Err(Error::Invalid(format!("invalid interval unit '{unit}'")));
            }
            Ok(normalize_datetime(kind, raw))
        }
        _ => Ok(normalize_datetime(kind, raw)),
    }
}

fn validate_date(raw: &str) -> Result<()> {
    let s = raw.trim().replace('/', "-");
    let parts: Vec<&str> = s.split('-').collect();
    let [y, m, d] = parts.as_slice() else {
        return Err(Error::Invalid(format!("invalid date literal '{raw}'")));
    };
    if y.len() > 4
        || [y, m, d]
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return Err(Error::Invalid(format!("invalid date literal '{raw}'")));
    }
    let (y, m, d): (i64, i64, i64) = (
        y.parse().unwrap_or(0),
        m.parse().unwrap_or(0),
        d.parse().unwrap_or(0),
    );
    if !(1..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(Error::Invalid(format!("invalid date literal '{raw}'")));
    }
    Ok(())
}

fn validate_time(raw: &str) -> Result<()> {
    let parts: Vec<&str> = raw.trim().split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err(Error::Invalid(format!("invalid time literal '{raw}'")));
    }
    let mut nums = Vec::new();
    for p in &parts {
        let n: u32 = p
            .split('.')
            .next()
            .unwrap_or(p)
            .parse()
            .map_err(|_| Error::Invalid(format!("invalid time literal '{raw}'")))?;
        nums.push(n);
    }
    if nums[0] > 23 || nums[1] > 59 || nums.get(2).copied().unwrap_or(0) > 59 {
        return Err(Error::Invalid(format!("invalid time literal '{raw}'")));
    }
    Ok(())
}

pub fn normalize_datetime(kind: &str, raw: &str) -> String {
    // INTERVAL and JSON payloads are kept verbatim
    if kind == "INTERVAL" || kind == "JSON" {
        return raw.trim().to_string();
    }
    // A NULL keeps its marker. Rendering it through the arms below dropped it
    // for TIME ("null" has no date part, so the default "00:00:00" replaced it)
    // and produced "null 00:00:00" for DATETIME/TIMESTAMP; either way the row
    // read back as an epoch value instead of NULL.
    if raw.trim().eq_ignore_ascii_case("null") {
        return "null".to_string();
    }
    // accept `/` as a date separator, e.g. `DATE '2222/11/11'`
    let s = raw.trim().replace('/', "-");
    let s = s.as_str();
    let (date_part, time_part) = if let Some((a, b)) = s.split_once(' ') {
        (Some(a.to_string()), Some(b.to_string()))
    } else if s.contains(':') {
        (None, Some(s.to_string()))
    } else {
        (Some(s.to_string()), None)
    };
    let date_norm = date_part.map(|d| {
        let parts: Vec<&str> = d.split('-').collect();
        if parts.len() == 3 {
            let y: i64 = parts[0].parse().unwrap_or(0);
            let m: i64 = parts[1].parse().unwrap_or(0);
            let dd: i64 = parts[2].parse().unwrap_or(0);
            format!("{y:04}-{m:02}-{dd:02}")
        } else {
            d
        }
    });
    let time_norm = time_part.map(|t| {
        let parts: Vec<&str> = t.split(':').collect();
        let get = |i: usize| -> i64 {
            parts
                .get(i)
                .map(|v| v.split('.').next().unwrap_or(v).trim().parse().unwrap_or(0))
                .unwrap_or(0)
        };
        format!("{:02}:{:02}:{:02}", get(0), get(1), get(2))
    });
    match kind {
        "DATE" => date_norm.unwrap_or_default(),
        "TIME" => time_norm.unwrap_or_else(|| "00:00:00".to_string()),
        _ => format!(
            "{} {}",
            date_norm.unwrap_or_default(),
            time_norm.unwrap_or_else(|| "00:00:00".to_string())
        ),
    }
}

fn cmp_op(s: &str) -> Option<CmpOp> {
    Some(match s {
        "=" => CmpOp::Eq,
        "!=" | "<>" => CmpOp::Ne,
        "<" => CmpOp::Lt,
        "<=" => CmpOp::Le,
        ">" => CmpOp::Gt,
        ">=" => CmpOp::Ge,
        _ => return None,
    })
}

/// Keywords that can follow a `FROM` entry and therefore cannot be a table
/// alias.
fn is_clause_keyword(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "WHERE"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "NATURAL"
            | "ON"
            | "USING"
            | "SEARCH"
            | "HIGHLIGHT"
            | "UNION"
            | "EXCEPT"
            | "INTERSECT"
    )
}

/// The unqualified `left`/`right` keys of a simple `ON a = b` join predicate.
fn join_keys(p: &Predicate) -> (String, String) {
    if let Predicate::Cmp(ExprAst::Column(a), CmpOp::Eq, ExprAst::Column(b)) = p {
        (unqualified(a), unqualified(b))
    } else {
        (String::new(), String::new())
    }
}

fn unqualified(name: &str) -> String {
    name.rsplit('.').next().unwrap_or(name).to_string()
}

fn is_agg_name(name: &str) -> bool {
    agg_func(name).is_some()
}

fn agg_func(name: &str) -> Option<AggFunc> {
    Some(match name {
        "COUNT" => AggFunc::Count,
        "SUM" => AggFunc::Sum,
        "AVG" => AggFunc::Avg,
        "MIN" => AggFunc::Min,
        "MAX" => AggFunc::Max,
        "FIRST" => AggFunc::First,
        "LAST" => AggFunc::Last,
        _ => return None,
    })
}

/// Renders a float the way Infinity does inside vectors (shortest, no trailing zeros).
fn fmt_float(f: f64) -> String {
    let s = format!("{f}");
    s
}

#[cfg(test)]
#[path = "parser_tests_ut.rs"]
mod tests;
