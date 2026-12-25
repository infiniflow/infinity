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

type StatementParser = for<'a> fn(&'a mut Parser) -> Result<Statement>;
type LimitOffset = (Option<u64>, Option<ExprAst>, Option<u64>, Option<ExprAst>);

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
            // lexer, and an option value may legitimately be either.
            let key = match self.advance() {
                Token::Ident(k) | Token::Str(k) | Token::QuotedIdent(k) => k,
                _ => continue,
            };
            if self.peek() == &Token::Op("=".into()) {
                self.advance();
            }
            let value = self.option_value();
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

    fn option_value(&mut self) -> String {
        match self.peek().clone() {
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
        }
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
        if kw == "SET"
            && matches!(self.toks.get(self.pos + 1), Some(Token::Ident(k)) if k.eq_ignore_ascii_case("CONFIG"))
        {
            return self.parse_set_config_stmt();
        }
        let dispatch: &[(&str, StatementParser)] = &[
            ("CREATE", Self::parse_create_stmt),
            ("DROP", Self::parse_drop_stmt),
            ("RESTORE", Self::parse_restore_stmt),
            ("USE", Self::parse_use_stmt),
            ("DESCRIBE", Self::parse_describe_stmt),
            ("DESC", Self::parse_describe_stmt),
            ("FLUSH", Self::parse_flush_stmt),
            ("SET", Self::parse_utility_stmt),
            ("SNAPSHOT", Self::parse_utility_stmt),
            ("DUMP", Self::parse_utility_stmt),
            ("PRAGMA", Self::parse_utility_stmt),
            ("COMPACT", Self::parse_utility_stmt),
            ("OPTIMIZE", Self::parse_utility_stmt),
            ("CHECK", Self::parse_utility_stmt),
            ("INSERT", Self::parse_insert_stmt),
            ("ALTER", Self::parse_alter_stmt),
            ("WITH", Self::parse_with_stmt),
            ("SELECT", Self::parse_select_stmt),
            ("DELETE", Self::parse_delete_stmt),
            ("UPDATE", Self::parse_update_stmt),
            ("SHOW", Self::parse_show_stmt),
            ("EXPLAIN", Self::parse_explain_stmt),
            ("COPY", Self::parse_copy_stmt),
        ];
        if let Some((_, parse)) = dispatch.iter().find(|(k, _)| *k == kw.as_str()) {
            return parse(self);
        }
        self.err("unsupported statement")
    }

    /// The `"CREATE"` arm of [`Self::statement`].
    fn parse_create_stmt(&mut self) -> Result<Statement> {
        self.advance();
        if self.eat_kw("SNAPSHOT") {
            let name = self.expect_name()?;
            return self.parse_create_snapshot_after(name);
        }
        if self.eat_kw("COLLECTION") {
            return self.parse_create_collection_after();
        }
        if self.eat_kw("VIEW") {
            return self.parse_create_view_after();
        }
        if self.eat_kw("DATABASE") {
            // CREATE DATABASE [IF NOT EXISTS] name
            let ine = self.eat_kw("IF");
            let _ = self.eat_kw("NOT");
            let _ = self.eat_kw("EXISTS");
            let name = self.expect_ident()?;
            return Ok(Statement::CreateDatabase {
                name,
                if_not_exists: ine,
            });
        }
        if self.eat_kw("INDEX") {
            return self.parse_create_index_after();
        }
        self.expect_kw("TABLE")?;
        self.parse_create_table_after()
    }

    fn parse_create_snapshot_after(&mut self, name: String) -> Result<Statement> {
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
        Ok(Statement::CreateSystemSnapshot { name })
    }

    fn parse_create_collection_after(&mut self) -> Result<Statement> {
        let ine = self.eat_kw("IF");
        let _ = self.eat_kw("NOT");
        let _ = self.eat_kw("EXISTS");
        let name = self.expect_table_name()?;
        Ok(Statement::CreateCollection {
            name,
            if_not_exists: ine,
        })
    }

    fn parse_create_view_after(&mut self) -> Result<Statement> {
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
        Ok(Statement::CreateView {
            name,
            columns,
            query: Box::new(query),
            query_sql,
        })
    }

    fn parse_create_index_after(&mut self) -> Result<Statement> {
        let ine = self.eat_kw("IF");
        let _ = self.eat_kw("NOT");
        let _ = self.eat_kw("EXISTS");
        let name = self.expect_ident()?;
        self.expect_kw("ON")?;
        let table = self.expect_table_name()?;
        self.expect(Token::LParen)?;
        let toks = self.collect_index_target_tokens();
        let column = index_column_from(&toks)?;
        // tolerate additional index columns
        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            self.advance();
        }
        self.expect(Token::RParen)?;
        let (index_type, opts) = self.parse_index_tail()?;
        Ok(Statement::CreateIndex {
            name,
            table,
            column,
            index_type,
            opts,
            if_not_exists: ine,
        })
    }

    fn collect_index_target_tokens(&mut self) -> Vec<Token> {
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
        toks
    }

    fn parse_index_tail(&mut self) -> Result<(String, Vec<(String, String)>)> {
        let mut index_type = String::new();
        let mut opts: Vec<(String, String)> = Vec::new();
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            if self.eat_kw("USING") {
                index_type = self.expect_ident()?;
                continue;
            }
            if self.eat_kw("WITH") {
                self.expect(Token::LParen)?;
                self.parse_index_options(&mut opts)?;
                self.expect(Token::RParen)?;
                continue;
            }
            self.advance();
        }
        Ok((index_type, opts))
    }

    fn parse_index_options(&mut self, opts: &mut Vec<(String, String)>) -> Result<()> {
        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            // `"lvq"` is a quoted *name* to the lexer, and an index option may
            // legitimately be either a name or a string; both spell the same
            // text.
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
        Ok(())
    }

    fn parse_create_table_after(&mut self) -> Result<Statement> {
        // `CREATE TABLE IF NOT EXISTS <name>`: the `IF` belongs after `TABLE`.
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
        // `CREATE TABLE t (a INT) AS SELECT …` is a syntax error in the
        // reference ("unexpected AS, expecting end of file").
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("AS")) {
            return self.err("syntax error, unexpected AS, expecting end of file");
        }
        let opts = self.parse_table_properties()?;
        Ok(Statement::CreateTable {
            name,
            columns,
            opts,
            if_not_exists: ine,
        })
    }

    fn parse_table_properties(&mut self) -> Result<Vec<(String, String)>> {
        // `WITH (k = v, …)`: the reference reads the table's properties from
        // here. Anything else trailing the column list is tolerated and dropped.
        let mut opts: Vec<(String, String)> = Vec::new();
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            if self.eat_kw("WITH") || self.eat_kw("PROPERTIES") {
                opts.extend(self.option_list()?);
                continue;
            }
            if self.peek() == &Token::LParen {
                self.skip_paren_group();
            } else {
                self.advance();
            }
        }
        Ok(opts)
    }

    fn skip_paren_group(&mut self) {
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
        let columns = if self.peek() == &Token::LParen {
            Some(self.insert_column_list()?)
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
        let rows = self.insert_value_rows()?;
        Ok(Statement::Insert {
            table,
            columns,
            rows,
        })
    }

    fn insert_column_list(&mut self) -> Result<Vec<String>> {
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
        Ok(names)
    }

    fn insert_value_rows(&mut self) -> Result<Vec<Vec<Literal>>> {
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
        Ok(rows)
    }

    /// The `"ALTER"` arm of [`Self::statement`].
    fn parse_alter_stmt(&mut self) -> Result<Statement> {
        self.advance();
        if self.eat_kw("TABLE") {
            let table = self.expect_table_name()?;
            return self.parse_alter_table_stmt(table);
        }
        // `ALTER <index> ON <table> …` and other forms: tolerated.
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            self.advance();
        }
        Ok(Statement::Utility {
            text: "ALTER".into(),
        })
    }

    fn parse_alter_table_stmt(&mut self, table: String) -> Result<Statement> {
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
            return Ok(Statement::AlterTableAdd { table, columns });
        }
        if self.eat_kw("RENAME") {
            // `RENAME [COLUMN …] TO <new name>`
            while !matches!(self.peek(), Token::Semicolon | Token::Eof)
                && !matches!(self.peek(), Token::Ident(v) if v.eq_ignore_ascii_case("TO"))
            {
                self.advance();
            }
            let _ = self.eat_kw("TO");
            let new_name = self.expect_table_name()?;
            return Ok(Statement::RenameTable { table, new_name });
        }
        if self.eat_kw("DROP") {
            let _ = self.eat_kw("COLUMN");
            let column = self.alter_drop_column_name()?;
            return Ok(Statement::AlterTableDropColumn { table, column });
        }
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            self.advance();
        }
        Ok(Statement::Utility {
            text: format!("ALTER TABLE {table}"),
        })
    }

    fn alter_drop_column_name(&mut self) -> Result<String> {
        if self.peek() != &Token::LParen {
            return self.expect_ident();
        }
        self.advance();
        let c = self.expect_ident()?;
        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            self.advance();
        }
        self.expect(Token::RParen)?;
        Ok(c)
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
        let highlight = self.parse_select_highlight();
        let from = self.parse_select_from()?;
        let join = self.parse_select_joins()?;
        let cross_tables = self.parse_select_cross_tables()?;
        let search = self.parse_select_search()?;
        let where_pred = self.parse_select_where()?;
        let group_by = self.parse_select_group_by()?;
        let having = self.parse_select_having(&group_by)?;
        let order_by = self.parse_select_order_by()?;
        let (limit, limit_expr, offset, offset_expr) = self.parse_select_limit_offset()?;
        self.validate_select_offset(limit, &limit_expr, offset, &offset_expr)?;
        // `parser.y:1546`: only ORDER BY conflicts with SEARCH;
        // `SEARCH … LIMIT n [OFFSET m]` is valid.
        self.validate_select_search_order(&search, &order_by)?;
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
            ctes: Vec::new(),
            cross_tables,
            limit_expr,
            offset_expr,
        })
    }

    fn parse_select_from(&mut self) -> Result<Option<String>> {
        if self.eat_kw("FROM") {
            Ok(Some(self.table_ref()?))
        } else {
            Ok(None)
        }
    }

    fn parse_select_search(&mut self) -> Result<Option<Box<SearchClause>>> {
        if self.eat_kw("SEARCH") {
            Ok(Some(Box::new(self.search_clause()?)))
        } else {
            Ok(None)
        }
    }

    fn parse_select_where(&mut self) -> Result<Option<Predicate>> {
        if self.eat_kw("WHERE") {
            Ok(Some(self.predicate()?))
        } else {
            Ok(None)
        }
    }

    fn validate_select_offset(
        &self,
        limit: Option<u64>,
        limit_expr: &Option<ExprAst>,
        offset: Option<u64>,
        offset_expr: &Option<ExprAst>,
    ) -> Result<()> {
        if (offset.is_some() || offset_expr.is_some()) && limit.is_none() && limit_expr.is_none() {
            return self.err("OFFSET requires LIMIT");
        }
        Ok(())
    }

    fn validate_select_search_order(
        &self,
        search: &Option<Box<SearchClause>>,
        order_by: &[OrderKey],
    ) -> Result<()> {
        if search.is_some() && !order_by.is_empty() {
            return self.err("SEARCH cannot be combined with ORDER BY");
        }
        Ok(())
    }

    fn parse_select_highlight(&mut self) -> Vec<String> {
        if !self.eat_kw("HIGHLIGHT") {
            return Vec::new();
        }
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
    }

    fn parse_select_joins(&mut self) -> Result<Option<JoinClause>> {
        // Chained joins: `FROM a JOIN b ON … JOIN c ON …`. The AST keeps the
        // first join; the rest are parsed so the statement is valid.
        let mut join = None;
        loop {
            let save = self.pos;
            let kind = self.parse_join_kind();
            if !self.eat_kw("JOIN") {
                self.pos = save;
                break;
            }
            let table = self.table_ref()?;
            let (left, right) = self.parse_join_condition(kind)?;
            if join.is_none() {
                join = Some(JoinClause {
                    table,
                    left,
                    right,
                    kind,
                });
            }
        }
        Ok(join)
    }

    fn parse_join_kind(&mut self) -> JoinKind {
        if self.eat_kw("INNER") {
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
        }
    }

    fn parse_join_condition(&mut self, kind: JoinKind) -> Result<(String, String)> {
        if kind == JoinKind::Natural {
            return Ok((String::new(), String::new()));
        }
        if self.eat_kw("ON") {
            return Ok(join_keys(&self.predicate()?));
        }
        if self.eat_kw("USING") {
            let cols = self.paren_list_text()?;
            let mut it = cols.split(',').map(|c| c.trim().to_string());
            return Ok((it.next().unwrap_or_default(), it.next().unwrap_or_default()));
        }
        self.err("expected ON or USING after JOIN")
    }

    fn parse_select_cross_tables(&mut self) -> Result<Vec<String>> {
        // `FROM t1, t2, …`: a cross product expressed with commas.
        let mut cross_tables = Vec::new();
        while self.peek() == &Token::Comma {
            self.advance();
            cross_tables.push(self.table_ref()?);
        }
        Ok(cross_tables)
    }

    fn parse_select_group_by(&mut self) -> Result<Vec<ExprAst>> {
        if !self.eat_kw("GROUP") {
            return Ok(Vec::new());
        }
        self.expect_kw("BY")?;
        // group keys may be plain columns or arbitrary expressions
        let mut keys = vec![self.expr()?];
        while self.peek() == &Token::Comma {
            self.advance();
            keys.push(self.expr()?);
        }
        Ok(keys)
    }

    fn parse_select_having(&mut self, group_by: &[ExprAst]) -> Result<Option<Box<Predicate>>> {
        if !self.eat_kw("HAVING") {
            return Ok(None);
        }
        // C++ `parser.y:1575`: `HAVING` without `GROUP BY` is a syntax error.
        if group_by.is_empty() {
            return Err(Error::Invalid(
                "syntax error: HAVING clause should follow after GROUP BY clause".into(),
            ));
        }
        Ok(Some(Box::new(self.predicate()?)))
    }

    fn parse_select_order_by(&mut self) -> Result<Vec<OrderKey>> {
        if !self.eat_kw("ORDER") {
            return Ok(Vec::new());
        }
        self.expect_kw("BY")?;
        let mut keys: Vec<OrderKey> = Vec::new();
        loop {
            // The reference's grammar is `order_by_expr : expr order_by_type`
            // (`parser.y:1596-1600`), so an ORDER BY term is an arbitrary
            // expression: `abs(a)`, `-a`, `(a)`, `a * 2`.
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
        Ok(keys)
    }

    fn parse_select_limit_offset(&mut self) -> Result<LimitOffset> {
        let mut limit = None;
        let mut limit_expr = None;
        let mut offset = None;
        let mut offset_expr = None;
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
        Ok((limit, limit_expr, offset, offset_expr))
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
        if self.peek_kw("COLUMNS") {
            return self.err("SHOW COLUMNS requires a table");
        }
        if self.eat_kw("TABLE") {
            if let Some(stmt) = self.parse_show_table_stmt()? {
                return Ok(stmt);
            }
        }
        // SHOW GLOBAL VARIABLE <key>
        if self.eat_kw("GLOBAL") && self.eat_kw("VARIABLE") {
            if let Token::Ident(k) = self.peek().clone() {
                self.advance();
                return Ok(Statement::ShowVariable { key: k });
            }
        }
        let parts = self.rest_words();
        Ok(Statement::Show {
            text: parts.join(" "),
        })
    }

    fn parse_show_table_stmt(&mut self) -> Result<Option<Statement>> {
        if !matches!(self.peek(), Token::Ident(_)) {
            return Ok(None);
        }
        // SHOW TABLE <t> COLUMNS
        let Ok(t) = self.expect_table_name() else {
            return Ok(None);
        };
        if self.eat_kw("COLUMNS") {
            return Ok(Some(Statement::ShowTableColumns { table: t }));
        }
        // SHOW TABLE <t> INDEX <name>
        if let Some(index) = self.parse_show_table_index() {
            return Ok(Some(Statement::ShowTableIndex { table: t, index }));
        }
        // A bare `SHOW TABLE <t>`. `SHOW TABLE <t> SEGMENTS …`
        // (and the other detail forms) keep their text so the
        // executor can ignore them, as the reference does.
        let suffix = self.show_suffix_words();
        if suffix.is_empty() {
            return Ok(Some(Statement::ShowTable { table: t }));
        }
        Ok(Some(Statement::Show {
            text: format!("TABLE {t} {}", suffix.join(" ")),
        }))
    }

    fn parse_show_table_index(&mut self) -> Option<String> {
        let save = self.pos;
        if self.eat_kw("INDEX") {
            if let Token::Ident(name) = self.peek().clone() {
                self.advance();
                // tolerate a trailing `SEGMENT n [CHUNKS]`
                while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                    self.advance();
                }
                return Some(name);
            }
            self.pos = save;
        }
        None
    }

    fn show_suffix_words(&mut self) -> Vec<String> {
        let mut suffix: Vec<String> = Vec::new();
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            suffix.push(match self.advance() {
                Token::Ident(s) => s,
                Token::Int(i) => i.to_string(),
                Token::Star => "*".to_string(),
                _ => String::new(),
            });
        }
        suffix
    }

    /// The `"EXPLAIN"` arm of [`Self::statement`].
    fn parse_explain_stmt(&mut self) -> Result<Statement> {
        self.advance();
        let kind = self.explain_kind();
        let inner = self.statement()?;
        Ok(Statement::Explain {
            kind,
            inner: Box::new(inner),
        })
    }

    fn explain_kind(&mut self) -> ExplainKind {
        let Token::Ident(name) = self.peek().clone() else {
            return ExplainKind::Physical;
        };
        let kind = match name.to_ascii_lowercase().as_str() {
            "ast" => ExplainKind::Ast,
            "unoptimized" => ExplainKind::UnOpt,
            "optimized" => ExplainKind::Opt,
            "logical" => ExplainKind::Logical,
            "physical" => ExplainKind::Physical,
            "fragment" => ExplainKind::Fragment,
            "pipeline" => ExplainKind::Pipeline,
            "analyze" => ExplainKind::Analyze,
            "raw" => ExplainKind::Raw,
            _ => return ExplainKind::Physical,
        };
        self.advance();
        kind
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
            if let Some(p) = self.parenthesized_predicate()? {
                return Ok(p);
            }
        }
        self.comparison()
    }

    fn parenthesized_predicate(&mut self) -> Result<Option<Predicate>> {
        let save = self.pos;
        // `(c2 + 1) IN (8, 9, 10)`: a parenthesised *expression* followed by
        // `IN`, which is not a grouped predicate.
        if let Ok(left) = self.expr() {
            if self.peek_kw("IN") {
                self.advance();
                let values = self.in_rhs()?;
                return Ok(Some(Predicate::In(left, values, false)));
            }
            // `(c2) = 'x'`, `(f(x)) LIKE 'a%'`: a parenthesised *expression*
            // followed by a comparison is not a grouped predicate.
            if self.peek_is_cmp_start() {
                return Ok(Some(self.comparison_from(left)?));
            }
        }
        self.pos = save;
        self.advance();
        let parsed = if let Ok(p) = self.or_predicate() {
            if self.peek() == &Token::RParen {
                self.advance();
                Some(p)
            } else {
                None
            }
        } else {
            None
        };
        if parsed.is_none() {
            self.pos = save;
        }
        Ok(parsed)
    }

    fn peek_is_cmp_start(&self) -> bool {
        match self.peek() {
            Token::Op(s) => cmp_op(s).is_some(),
            Token::Ident(s) => s.eq_ignore_ascii_case("IS") || s.eq_ignore_ascii_case("LIKE"),
            _ => false,
        }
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
        let between_neg = self.eat_negated_keyword("BETWEEN");
        if self.eat_kw("BETWEEN") {
            return self.between_predicate(left, between_neg);
        }
        if self.eat_kw("IS") {
            return self.is_null_predicate(left);
        }
        // `[NOT] LIKE <pattern> [ESCAPE '<c>']`
        let like_neg = self.eat_negated_keyword("LIKE");
        if self.peek_kw("LIKE") {
            return self.like_predicate(left, like_neg);
        }
        let neg_in = self.eat_negated_keyword("IN");
        if self.peek_kw("IN") {
            self.advance();
            let values = self.in_rhs()?;
            return Ok(Predicate::In(left, values, neg_in));
        }
        self.comparison_op_predicate(left)
    }

    fn eat_negated_keyword(&mut self, kw: &str) -> bool {
        if !self.peek_kw("NOT") {
            return false;
        }
        let save = self.pos;
        self.advance();
        if self.peek_kw(kw) {
            true
        } else {
            self.pos = save;
            false
        }
    }

    fn peek_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn between_predicate(&mut self, left: ExprAst, neg: bool) -> Result<Predicate> {
        let low = self.expr()?;
        self.expect_kw("AND")?;
        let high = self.expr()?;
        let ge = Predicate::Cmp(left.clone(), CmpOp::Ge, low);
        let le = Predicate::Cmp(left, CmpOp::Le, high);
        let between = Predicate::Bool(Box::new(ge), BoolOp::And, Box::new(le));
        Ok(if neg {
            Predicate::Not(Box::new(between))
        } else {
            between
        })
    }

    fn is_null_predicate(&mut self, left: ExprAst) -> Result<Predicate> {
        let neg = self.eat_kw("NOT");
        self.expect_kw("NULL")?;
        Ok(Predicate::IsNull(left, neg))
    }

    fn like_predicate(&mut self, left: ExprAst, neg: bool) -> Result<Predicate> {
        self.advance();
        let pat = self.expr()?;
        let escape = self.like_escape()?;
        Ok(Predicate::Like(left, pat, escape, neg))
    }

    fn like_escape(&mut self) -> Result<Option<char>> {
        if !self.eat_kw("ESCAPE") {
            return Ok(None);
        }
        match self.advance() {
            Token::Str(c) if c.chars().count() == 1 => Ok(c.chars().next()),
            _ => self.err("ESCAPE must be a single-character string"),
        }
    }

    fn comparison_op_predicate(&mut self, left: ExprAst) -> Result<Predicate> {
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
        let left = self.term()?;
        self.add_tail(left, true)
    }

    fn add_tail(&mut self, mut left: ExprAst, time_unit: bool) -> Result<ExprAst> {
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
                    if time_unit {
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
                    }
                    left = ExprAst::Binary(Box::new(left), op, Box::new(right));
                }
                None => break,
            }
        }
        Ok(left)
    }

    fn mul_tail(&mut self, mut left: ExprAst) -> Result<ExprAst> {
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
        let left = self.atom()?;
        self.mul_tail(left)
    }

    /// Parses a scalar atom: column ref, literal (incl. array), or function call.
    fn atom(&mut self) -> Result<ExprAst> {
        if let Some(value) = self.try_unary_sign()? {
            return Ok(value);
        }
        match self.peek().clone() {
            Token::Int(_) | Token::Float(_) | Token::Str(_) => {
                Ok(ExprAst::Literal(self.literal()?))
            }
            Token::LParen => {
                if self.is_subquery_start() {
                    self.subquery_expr()
                } else {
                    self.atom_parenthesized()
                }
            }
            Token::LBracket => Ok(ExprAst::Literal(self.array_literal()?)),
            Token::LBrace => Ok(ExprAst::Literal(self.brace_literal()?)),
            Token::QuotedIdent(s) => self.atom_quoted_ident(s),
            Token::Ident(s) => self.atom_ident(s),
            _ => self.err("expected expression"),
        }
    }

    fn try_unary_sign(&mut self) -> Result<Option<ExprAst>> {
        let Some(Token::Op(op)) = Some(self.peek().clone()) else {
            return Ok(None);
        };
        if !(op == "-" || op == "+") {
            return Ok(None);
        }
        self.advance();
        let inner = self.atom()?;
        if op == "-" {
            return Ok(Some(match inner {
                ExprAst::Literal(Literal::Int(i)) => ExprAst::Literal(Literal::Int(-i)),
                ExprAst::Literal(Literal::Float(f)) => ExprAst::Literal(Literal::Float(-f)),
                other => ExprAst::Binary(
                    Box::new(ExprAst::Literal(Literal::Int(0))),
                    BinOp::Sub,
                    Box::new(other),
                ),
            }));
        }
        Ok(Some(inner))
    }

    fn atom_parenthesized(&mut self) -> Result<ExprAst> {
        self.advance();
        // A parenthesised expression may be a *predicate* (`(a > 1 OR b < 2)`,
        // `(filter_text(...) OR num > 2)`), not just arithmetic, so try a
        // predicate first and fall back to a scalar expression.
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

    fn atom_quoted_ident(&mut self, s: String) -> Result<ExprAst> {
        self.advance();
        if matches!(self.toks.get(self.pos), Some(Token::LParen)) {
            self.expect(Token::LParen)?;
            let args = self.parse_call_args()?;
            self.expect(Token::RParen)?;
            return Ok(ExprAst::Func { name: s, args });
        }
        // A qualified quoted column (`"t"."a"`, `t."a"`) is a name like any
        // other: the identifier branch walks the dots.
        let name = self.finish_dotted_name(s);
        Ok(ExprAst::Column(name.to_ascii_lowercase()))
    }

    fn atom_ident(&mut self, s: String) -> Result<ExprAst> {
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
            return self.atom_cast_expr();
        }
        // `EXTRACT(field FROM source)`.
        if s.eq_ignore_ascii_case("EXTRACT") {
            self.advance();
            return self.atom_extract_expr();
        }
        // `INTERVAL <n> <UNIT>` (unquoted form), e.g. `INTERVAL -100 YEAR`.
        if s.eq_ignore_ascii_case("INTERVAL")
            && !matches!(self.toks.get(self.pos + 1), Some(Token::Str(_)))
        {
            self.advance();
            return self.atom_interval_expr();
        }
        // An aggregate in an expression position (`HAVING COUNT(*) > 1`,
        // `SELECT SUM(DISTINCT c1) + 1`): the aggregate keeps its DISTINCT flag
        // and its `(*)` marker.
        if matches!(self.toks.get(self.pos + 1), Some(Token::LParen))
            && is_agg_name(&s.to_ascii_uppercase())
        {
            self.advance();
            return self.atom_aggregate_expr(s);
        }
        // Typed date/time literals can also appear inside expressions.
        if matches!(
            s.to_ascii_uppercase().as_str(),
            "DATE" | "TIME" | "TIMESTAMP" | "DATETIME" | "INTERVAL" | "JSON"
        ) && matches!(self.toks.get(self.pos + 1), Some(Token::Str(_)))
        {
            self.advance();
            return self.atom_typed_literal_expr(s);
        }
        if matches!(self.toks.get(self.pos + 1), Some(Token::LParen)) {
            self.advance();
            return self.atom_call_expr(s);
        }
        self.advance();
        // A qualified column may be dotted (`t1.c1`).
        let name = self.finish_dotted_name(s);
        Ok(ExprAst::Column(name))
    }

    fn finish_dotted_name(&mut self, mut name: String) -> String {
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
        name
    }

    fn parse_call_args(&mut self) -> Result<Vec<ExprAst>> {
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
        Ok(args)
    }

    fn atom_cast_expr(&mut self) -> Result<ExprAst> {
        self.expect(Token::LParen)?;
        let inner = self.expr()?;
        self.expect_kw("AS")?;
        let ty = self.expect_ident()?;
        // consume an optional balanced parameter list (e.g. `VARCHAR(10)`)
        if self.peek() == &Token::LParen {
            self.skip_paren_group();
        }
        self.expect(Token::RParen)?;
        Ok(ExprAst::Func {
            name: "CAST".to_string(),
            args: vec![
                inner,
                ExprAst::Literal(Literal::Str(ty.to_ascii_uppercase())),
            ],
        })
    }

    fn atom_extract_expr(&mut self) -> Result<ExprAst> {
        self.expect(Token::LParen)?;
        let field = match self.advance() {
            Token::Ident(f) => f,
            Token::Str(f) => f,
            _ => return self.err("expected a field name in EXTRACT"),
        };
        self.expect_kw("FROM")?;
        let src = self.expr()?;
        self.expect(Token::RParen)?;
        // The reference rewrites `EXTRACT(<field> FROM …)` to a function named
        // `extract_<field>`.
        Ok(ExprAst::Func {
            name: format!("extract_{}", field.to_ascii_lowercase()),
            args: vec![src],
        })
    }

    fn atom_interval_expr(&mut self) -> Result<ExprAst> {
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
        Ok(ExprAst::Func {
            name: "INTERVAL".to_string(),
            args: vec![ExprAst::Literal(Literal::Str(format!(
                "{} {}",
                sign * n,
                unit
            )))],
        })
    }

    fn atom_aggregate_expr(&mut self, s: String) -> Result<ExprAst> {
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
        Ok(ExprAst::Agg {
            func: agg.func,
            args,
            distinct: agg.distinct,
            star,
        })
    }

    fn atom_typed_literal_expr(&mut self, s: String) -> Result<ExprAst> {
        let kind = s.to_ascii_uppercase();
        let inner = self.literal()?;
        Ok(ExprAst::Literal(match inner {
            Literal::Str(v) => Literal::Str(typed_literal_value(&kind, &v)?),
            other => other,
        }))
    }

    fn atom_call_expr(&mut self, s: String) -> Result<ExprAst> {
        self.expect(Token::LParen)?;
        let args = self.parse_call_args()?;
        self.expect(Token::RParen)?;
        self.validate_filter_call_args(&s, &args)?;
        Ok(ExprAst::Func { name: s, args })
    }

    fn validate_filter_call_args(&mut self, s: &str, args: &[ExprAst]) -> Result<()> {
        if !(s.eq_ignore_ascii_case("FILTER_FULLTEXT") || s.eq_ignore_ascii_case("FILTER_TEXT"))
            || args.len() < 3
        {
            return Ok(());
        }
        let ExprAst::Literal(Literal::Str(opts)) = &args[2] else {
            return Ok(());
        };
        let has_topn = opts.split(';').any(|p| {
            p.split_once('=')
                .map(|(k, _)| k.trim().eq_ignore_ascii_case("topn"))
                .unwrap_or(false)
        });
        if has_topn {
            return self.err("topn is not a valid filter_fulltext option");
        }
        validate_fulltext_options(opts)?;
        Ok(())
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
            if self.search_is_query() {
                self.parse_search_query_clause(&mut out)?;
            } else {
                self.parse_search_match_clause(&mut out)?;
            }
            self.parse_search_modifiers(&mut out)?;
            if !self.search_next_term() {
                self.parse_search_fusions(&mut out)?;
                break;
            }
            self.advance(); // comma
        }
        Ok(out)
    }

    fn search_is_query(&self) -> bool {
        matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("QUERY"))
    }

    fn parse_search_query_clause(&mut self, out: &mut SearchClause) -> Result<()> {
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
        Ok(())
    }

    fn parse_search_match_clause(&mut self, out: &mut SearchClause) -> Result<()> {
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
        Self::validate_search_match_args(&kind, &args)?;
        out.matches.push(MatchClause {
            kind,
            column,
            args,
            filter,
        });
        Ok(())
    }

    fn validate_search_match_args(kind: &str, args: &[ExprAst]) -> Result<()> {
        if kind.eq_ignore_ascii_case("TEXT") && args.len() >= 2 {
            if let ExprAst::Literal(Literal::Str(opts)) = &args[1] {
                validate_fulltext_options(opts)?;
            }
        }
        // `MATCH VECTOR (col, vec, 'elem', 'metric', k)`: the metric must suit
        // the element type (`hamming` only for bit vectors).
        if kind.eq_ignore_ascii_case("VECTOR") && args.len() >= 3 {
            if let (ExprAst::Literal(Literal::Str(elem)), ExprAst::Literal(Literal::Str(metric))) =
                (&args[1], &args[2])
            {
                let elem = elem.to_ascii_lowercase();
                let metric = metric.to_ascii_lowercase();
                let is_bit = elem.eq_ignore_ascii_case("bit");
                if is_bit && metric != "hamming" {
                    return Err(Error::Invalid(
                        "bit vectors support only the hamming metric".into(),
                    ));
                }
                if !is_bit && metric == "hamming" {
                    return Err(Error::Invalid(
                        "hamming metric requires a bit vector".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    fn parse_search_modifiers(&mut self, out: &mut SearchClause) -> Result<()> {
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
        Ok(())
    }

    fn search_next_term(&self) -> bool {
        self.peek() == &Token::Comma
            && matches!(self.toks.get(self.pos + 1), Some(Token::Ident(s))
                if s.eq_ignore_ascii_case("MATCH") || s.eq_ignore_ascii_case("QUERY"))
    }

    fn parse_search_fusions(&mut self, out: &mut SearchClause) -> Result<()> {
        // Zero or more `FUSION(…)` tails; `… , FUSION('rrf'),
        // FUSION('match_tensor', …)` chains them.
        loop {
            if !self.search_fusion_here() {
                break;
            }
            if self.peek() == &Token::Comma {
                self.advance();
            }
            self.eat_kw("FUSION");
            self.expect(Token::LParen)?;
            out.fusion = Some(self.parse_fusion_word()?);
            if self.peek() == &Token::Comma {
                self.advance();
                out.fusion_params = Some(self.parse_fusion_word()?);
            } else {
                out.fusion_params = None;
            }
            out.fusions.push((
                out.fusion.clone().unwrap_or_default(),
                out.fusion_params.clone().unwrap_or_default(),
            ));
            self.expect(Token::RParen)?;
        }
        Ok(())
    }

    fn search_fusion_here(&self) -> bool {
        let fusion_here =
            matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("FUSION"));
        let comma_fusion = self.peek() == &Token::Comma
            && matches!(self.toks.get(self.pos + 1), Some(Token::Ident(s))
                if s.eq_ignore_ascii_case("FUSION"));
        fusion_here || comma_fusion
    }

    fn parse_fusion_word(&mut self) -> Result<String> {
        Ok(match self.expr()? {
            ExprAst::Literal(Literal::Str(s)) => s,
            ExprAst::Column(c) => c,
            _ => String::new(),
        })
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
                Token::Eof | Token::Semicolon => break,
                t => parts.push(paren_token_text(t)),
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
            let (ty, type_text) = self.parse_type()?;
            let c = self.column_constraints(&name)?;
            let type_text = column_type_with_options(type_text, &c.column_options);
            // A primary key is implicitly `NOT NULL`, so pairing it with an
            // explicit `NULL` (either spelling) is contradictory, as is
            // `NOT NULL NULL`.
            if c.explicit_null && (c.primary_key || c.not_null) {
                return Err(Error::Invalid(format!(
                    "parser: conflicting NULL constraint on column '{name}'"
                )));
            }
            cols.push(ColumnDef {
                name,
                ty,
                type_text,
                default: c.default,
                not_null: c.not_null,
                comment: c.comment,
                sparse_store: c.sparse_store,
            });
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        Ok(cols)
    }

    fn column_constraints(&mut self, name: &str) -> Result<ColumnConstraints> {
        let mut c = ColumnConstraints::default();
        // Column constraints. The reference rejects a stray identifier
        // between columns (e.g. a missing comma), so only known constraint
        // forms are accepted here.
        loop {
            // `with_index_param_list` after the type (`parser.y:820`):
            // e.g. `SPARSE(FLOAT, 30000) WITH (SORTED)`.
            if self.eat_kw("WITH") {
                let (store, options) = self.column_option_list()?;
                if store.is_some() {
                    c.sparse_store = store;
                }
                c.column_options.extend(options);
                continue;
            }
            if self.eat_kw("NOT") {
                let _ = self.eat_kw("NULL");
                c.not_null = true;
                continue;
            }
            if self.eat_kw("NULL") {
                c.explicit_null = true;
                continue;
            }
            if self.eat_kw("PRIMARY") {
                let _ = self.eat_kw("KEY");
                c.primary_key = true;
                continue;
            }
            if self.eat_kw("UNIQUE") {
                continue;
            }
            if self.eat_kw("DEFAULT") {
                c.default = Some(self.literal()?);
                continue;
            }
            if self.eat_kw("COMMENT") {
                if let Token::Str(comment) = self.peek().clone() {
                    self.advance();
                    c.comment = Some(comment);
                }
                continue;
            }
            match self.peek() {
                Token::Comma | Token::RParen | Token::Eof => break,
                // consume a balanced group (e.g. `WITH (sort)`)
                Token::LParen => self.skip_balanced_parens(),
                _ => {
                    return Err(Error::Invalid(format!(
                        "parser: unexpected token after column '{}'",
                        name
                    )));
                }
            }
        }
        Ok(c)
    }

    fn skip_balanced_parens(&mut self) {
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

    fn parse_type(&mut self) -> Result<(LogicalType, String)> {
        let t = self.expect_ident()?.to_ascii_uppercase();
        let base = base_logical_type(&t);
        let text = if self.peek() == &Token::LParen {
            let inner = self.type_param_text();
            format!("{t}({inner})")
        } else {
            t
        };
        Ok((base, text))
    }

    fn type_param_text(&mut self) -> String {
        // Consume a balanced parameter list, e.g. `TENSOR(FLOAT,16)` or `VARCHAR(20)`.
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
        inner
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
            Token::Ident(s) => self.typed_literal(s),
            _ => self.err("expected literal"),
        }
    }

    fn typed_literal(&mut self, s: String) -> Result<Literal> {
        let kind = s.to_ascii_uppercase();
        if !matches!(
            kind.as_str(),
            "DATE" | "TIME" | "TIMESTAMP" | "DATETIME" | "INTERVAL" | "JSON"
        ) {
            return self.err("expected literal");
        }
        self.advance();
        match self.literal()? {
            Literal::Str(v) => Ok(Literal::Str(typed_literal_value(&kind, &v)?)),
            other => Ok(other),
        }
    }

    fn select_items(&mut self) -> Result<(Vec<SelectItem>, Vec<Option<String>>)> {
        let mut aliases: Vec<Option<String>> = Vec::new();
        let mut items = Vec::new();
        loop {
            let item = self.select_item_head()?;
            // Absorb a trailing `IS [NOT] NULL` (projected as a boolean expression).
            let item = self.select_item_is_null(item)?;
            // Absorb boolean connectives (`expr AND expr` / `expr OR expr`).
            let item = self.select_item_boolean_tail(item)?;
            // Absorb a trailing comparison (projected as a boolean expression).
            let item = self.select_item_comparison_tail(item)?;
            // Absorb a trailing arithmetic expression (`MAX(c1)+SUM(c2)`).
            let item = self.select_item_binary_tail(item)?;
            items.push(item);
            aliases.push(self.parse_select_alias());
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        Ok((items, aliases))
    }

    fn parse_select_alias(&mut self) -> Option<String> {
        let mut alias = None;
        if self.eat_kw("AS") {
            if let Token::Ident(n) = self.peek().clone() {
                alias = Some(n);
                self.advance();
            }
        }
        alias
    }

    fn select_item_head(&mut self) -> Result<SelectItem> {
        if let Some(item) = self.select_item_prefix()? {
            return Ok(item);
        }
        self.select_item_word()
    }

    fn select_item_prefix(&mut self) -> Result<Option<SelectItem>> {
        match self.peek() {
            Token::Star => {
                self.advance();
                Ok(Some(SelectItem::Star))
            }
            Token::LParen => Ok(Some(SelectItem::Expr(self.expr()?))),
            Token::Int(_) | Token::Float(_) | Token::Str(_) => {
                Ok(Some(SelectItem::Literal(self.literal()?)))
            }
            // A quoted name is a select-list name.
            Token::QuotedIdent(_) => Ok(Some(select_expr_item(self.expr()?))),
            // A leading unary sign (`SELECT -a`, `SELECT -1`).
            Token::Op(op) if op == "-" || op == "+" => Ok(Some(SelectItem::Expr(self.expr()?))),
            _ => Ok(None),
        }
    }

    fn select_item_word(&mut self) -> Result<SelectItem> {
        match self.peek() {
            Token::Ident(n) if n.eq_ignore_ascii_case("NOT") => self.select_item_not(),
            Token::Ident(s) if s.eq_ignore_ascii_case("NULL") => {
                Ok(SelectItem::Literal(self.literal()?))
            }
            Token::Ident(_) => self.select_item_ident(),
            _ => self.err("expected select item"),
        }
    }

    fn select_item_not(&mut self) -> Result<SelectItem> {
        self.advance();
        let (mut items, _) = self.select_items()?;
        let item = if items.is_empty() {
            SelectItem::Literal(Literal::Null)
        } else {
            items.remove(0)
        };
        Ok(match select_item_to_expr(&item) {
            Some(inner) => SelectItem::Expr(ExprAst::Not(Box::new(inner))),
            None => SelectItem::Literal(Literal::Null),
        })
    }

    fn select_item_ident(&mut self) -> Result<SelectItem> {
        if matches!(self.toks.get(self.pos + 1), Some(Token::LParen)) {
            return self.select_item_call();
        }
        if matches!(
            self.toks.get(self.pos + 1),
            Some(Token::Op(o)) if is_comparison_op_text(o)
        ) {
            return self.select_item_predicate();
        }
        if matches!(self.toks.get(self.pos + 1), Some(Token::Op(_))) {
            // `c1 + 1` / `c2 * 2.0` — a projected expression, not a bare column.
            return Ok(select_expr_item(self.expr()?));
        }
        Ok(SelectItem::Column(self.expect_ident()?))
    }

    fn select_item_call(&mut self) -> Result<SelectItem> {
        let name = match self.peek() {
            Token::Ident(s) => s.to_ascii_uppercase(),
            _ => unreachable!(),
        };
        if is_agg_name(&name) {
            let n = self.expect_ident()?;
            return Ok(SelectItem::Aggregate(self.aggregate_name(n)?));
        }
        // let `atom` handle CAST and generic function calls
        Ok(match self.atom()? {
            ExprAst::Func { name, args } => SelectItem::Func { name, args },
            other => SelectItem::Expr(other),
        })
    }

    fn select_item_predicate(&mut self) -> Result<SelectItem> {
        // `c1 > 0.1 and c2 < 3.0` — a projected predicate.
        let p = self.predicate()?;
        match predicate_to_expr(&p) {
            Some(e) => Ok(SelectItem::Expr(e)),
            None => self.err("unsupported expression in select list"),
        }
    }

    fn select_item_is_null(&mut self, item: SelectItem) -> Result<SelectItem> {
        let is_null = matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("IS"));
        if !is_null {
            return Ok(item);
        }
        let Some(inner) = select_item_to_expr(&item) else {
            return Ok(item);
        };
        self.advance(); // IS
        let neg = self.eat_kw("NOT");
        self.expect_kw("NULL")?;
        Ok(SelectItem::Func {
            name: if neg { "IS_NOT_NULL" } else { "IS_NULL" }.to_string(),
            args: vec![inner],
        })
    }

    fn select_item_boolean_tail(&mut self, item: SelectItem) -> Result<SelectItem> {
        let mut acc = item;
        loop {
            let is_and = matches!(self.peek(), Token::Ident(k) if k.eq_ignore_ascii_case("AND"));
            let is_or = matches!(self.peek(), Token::Ident(k) if k.eq_ignore_ascii_case("OR"));
            if !is_and && !is_or {
                break;
            }
            let Some(left) = select_item_to_expr(&acc) else {
                break;
            };
            self.advance();
            let right = self.select_item_boolean_rhs()?;
            acc = SelectItem::Expr(if is_and {
                ExprAst::And(Box::new(left), Box::new(right))
            } else {
                ExprAst::Or(Box::new(left), Box::new(right))
            });
        }
        Ok(acc)
    }

    fn select_item_boolean_rhs(&mut self) -> Result<ExprAst> {
        // the right-hand side is a predicate (`num > 2`) or a value
        let save = self.pos;
        if let Some(e) = self.comparison().ok().and_then(|p| predicate_to_expr(&p)) {
            return Ok(e);
        }
        self.pos = save;
        let right_item = match self.select_items() {
            Ok((mut v, _)) if !v.is_empty() => v.remove(0),
            _ => SelectItem::Literal(Literal::Null),
        };
        Ok(select_item_to_expr(&right_item).unwrap_or(ExprAst::Literal(Literal::Null)))
    }

    fn select_item_comparison_tail(&mut self, item: SelectItem) -> Result<SelectItem> {
        let Token::Op(s) = self.peek().clone() else {
            return Ok(item);
        };
        let Some(op) = cmp_op(&s) else {
            return Ok(item);
        };
        let Some(left) = select_item_to_expr(&item) else {
            return Ok(item);
        };
        self.advance();
        let right = self.expr()?;
        Ok(SelectItem::Expr(ExprAst::Cmp(
            Box::new(left),
            op,
            Box::new(right),
        )))
    }

    fn select_item_binary_tail(&mut self, item: SelectItem) -> Result<SelectItem> {
        let needs_more = match self.peek() {
            Token::Star => true,
            Token::Op(s) => s == "+" || s == "-" || s == "/" || s == "%",
            _ => false,
        };
        if !needs_more {
            return Ok(item);
        }
        let Some(left) = select_item_to_expr(&item) else {
            return Ok(item);
        };
        Ok(SelectItem::Expr(self.continue_binary(left)?))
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
    fn continue_binary(&mut self, left: ExprAst) -> Result<ExprAst> {
        let left = self.mul_tail(left)?;
        self.add_tail(left, false)
    }
}

#[derive(Default)]
struct ColumnConstraints {
    default: Option<Literal>,
    not_null: bool,
    explicit_null: bool,
    primary_key: bool,
    comment: Option<String>,
    sparse_store: Option<SparseStore>,
    column_options: Vec<(String, String)>,
}

fn column_type_with_options(mut type_text: String, options: &[(String, String)]) -> String {
    // A `MULTIVECTOR` column's `WITH (…)` options are part of its
    // declared type: the storage codec travels with the type text
    // through the catalog, WAL and block encoder, the same way
    // `SPARSE … WITH (SORTED)` does.
    if !options.is_empty()
        && type_text
            .trim_start()
            .to_ascii_uppercase()
            .starts_with("MULTIVECTOR")
    {
        let suffix = options
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(", ");
        type_text = format!("{type_text} WITH ({suffix})");
    }
    type_text
}

fn base_logical_type(t: &str) -> LogicalType {
    match t {
        "BOOL" | "BOOLEAN" => LogicalType::Boolean,
        "TINYINT" => LogicalType::TinyInt,
        "SMALLINT" => LogicalType::SmallInt,
        "INT" | "INTEGER" => LogicalType::Integer,
        "BIGINT" => LogicalType::BigInt,
        "FLOAT" | "REAL" => LogicalType::Float,
        "DOUBLE" => LogicalType::Double,
        "VARCHAR" | "TEXT" | "STRING" => LogicalType::Varchar,
        _ => LogicalType::Invalid, // tolerate unknown/extra types
    }
}

fn paren_token_text(t: Token) -> String {
    match t {
        Token::Comma => ",".into(),
        Token::Colon => ":".into(),
        Token::Star => "*".into(),
        Token::LBracket => "[".into(),
        Token::RBracket => "]".into(),
        Token::LBrace => "{".into(),
        Token::RBrace => "}".into(),
        Token::Ident(s) => s,
        Token::QuotedIdent(s) => format!("\"{s}\""),
        Token::Int(i) => i.to_string(),
        Token::Float(f) => fmt_float(f),
        Token::Str(s) => s,
        Token::Op(o) => o,
        _ => String::new(),
    }
}

fn select_expr_item(expr: ExprAst) -> SelectItem {
    match expr {
        ExprAst::Column(c) => SelectItem::Column(c),
        other => SelectItem::Expr(other),
    }
}

/// Converts a select item into an expression so a binary tail can be parsed.
/// Converts a parsed predicate back into an expression (for projected
/// `expr AND/OR predicate` terms).
fn predicate_to_expr(p: &Predicate) -> Option<ExprAst> {
    Some(match p {
        Predicate::Cmp(a, op, b) => ExprAst::Cmp(Box::new(a.clone()), *op, Box::new(b.clone())),
        Predicate::Bool(a, op, b) => predicate_bool_to_expr(a, *op, b)?,
        Predicate::Not(a) => ExprAst::Not(Box::new(predicate_to_expr(a)?)),
        // A bare value is a "truthy" predicate; its expression is the value.
        Predicate::IsTrue(e) => e.clone(),
        other => predicate_value_to_expr(other)?,
    })
}

fn predicate_bool_to_expr(a: &Predicate, op: BoolOp, b: &Predicate) -> Option<ExprAst> {
    let left = Box::new(predicate_to_expr(a)?);
    let right = Box::new(predicate_to_expr(b)?);
    Some(match op {
        BoolOp::And => ExprAst::And(left, right),
        BoolOp::Or => ExprAst::Or(left, right),
    })
}

fn predicate_value_to_expr(p: &Predicate) -> Option<ExprAst> {
    Some(match p {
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
        _ => return None,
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
        validate_fulltext_option(&key, v.trim())?;
    }
    Ok(())
}

fn validate_fulltext_option(key: &str, value: &str) -> Result<()> {
    // The reference parses every option of a `filter_fulltext` with
    // `SearchOptions` and rejects a value it does not understand
    // (`filter_expression_push_down_indexscanfilter_impl.cpp:856-952`).
    // Accepting one silently answers a different question than the one
    // asked: `operator=bogus` would fall back to the default `or`.
    match key {
        "operator" => validate_operator_option(value),
        "similarity" => validate_similarity_option(value),
        "block_max" => validate_block_max_option(value),
        "bm25_param_b" => validate_bm25_param_b(value),
        "bm25_param_k1"
        | "bm25_param_delta"
        | "bm25_param_delta_term"
        | "bm25_param_delta_phrase" => validate_nonneg_float(key, value),
        "minimum_should_match" => validate_minimum_should_match(value),
        // Options the reference reads but does not validate by value, and
        // the ones its service layer consumes.
        _ => Ok(()),
    }
}

fn validate_operator_option(value: &str) -> Result<()> {
    if !value.eq_ignore_ascii_case("and") && !value.eq_ignore_ascii_case("or") {
        return Err(Error::Invalid(
            "operator option must be \"and\" or \"or\"".into(),
        ));
    }
    Ok(())
}

fn validate_similarity_option(value: &str) -> Result<()> {
    if !value.eq_ignore_ascii_case("bm25") && !value.eq_ignore_ascii_case("boolean") {
        return Err(Error::Invalid(
            "similarity option must be \"BM25\" or \"boolean\"".into(),
        ));
    }
    Ok(())
}

fn validate_block_max_option(value: &str) -> Result<()> {
    let known = matches!(
        value.to_ascii_lowercase().as_str(),
        "" | "auto" | "batch" | "false" | "heap_bmw" | "heap" | "true" | "bmw" | "compare"
    );
    if !known {
        return Err(Error::Invalid(
            "block_max option must be empty, auto, heap_bmw, batch, false, true, bmw, or compare"
                .into(),
        ));
    }
    Ok(())
}

fn validate_bm25_param_b(value: &str) -> Result<()> {
    // `bm25_param_b` is a weight in [0, 1]; the deltas are
    // non-negative additions to the score.
    let b = value
        .parse::<f64>()
        .map_err(|_| Error::Invalid("bm25_param_b must be a float in [0.0, 1.0]".into()))?;
    if !(0.0..=1.0).contains(&b) {
        return Err(Error::Invalid(
            "bm25_param_b must be in the range [0.0, 1.0]. default value: 0.75".into(),
        ));
    }
    Ok(())
}

fn validate_nonneg_float(key: &str, value: &str) -> Result<()> {
    let n = value
        .parse::<f64>()
        .map_err(|_| Error::Invalid(format!("{key} must be a non-negative float")))?;
    if n < 0.0 {
        return Err(Error::Invalid(format!(
            "{key} must be a non-negative float"
        )));
    }
    Ok(())
}

fn validate_minimum_should_match(value: &str) -> Result<()> {
    for clause in value.split_whitespace() {
        validate_msm_clause(clause)?;
    }
    Ok(())
}

fn validate_msm_clause(clause: &str) -> Result<()> {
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
        if !push_sql_token(&mut out, t) {
            break;
        }
    }
    out
}

fn push_sql_token(out: &mut String, t: &Token) -> bool {
    match t {
        Token::Str(s) => push_quoted_sql(out, &s.replace('\'', "''"), '\''),
        Token::Ident(s) => out.push_str(s),
        // A quoted name keeps its quotes: the text is re-parsed, and an
        // unquoted rendering would let a name that needs quoting (a dash,
        // a keyword) change meaning.
        Token::QuotedIdent(s) => push_quoted_sql(out, s, '"'),
        Token::Int(i) => out.push_str(&i.to_string()),
        Token::Float(f) => out.push_str(&fmt_float(*f)),
        Token::Op(o) => out.push_str(o),
        Token::Eof => return false,
        other => {
            if let Some(c) = sql_punct(other) {
                out.push(c);
            }
        }
    }
    true
}

fn push_quoted_sql(out: &mut String, text: &str, quote: char) {
    out.push(quote);
    out.push_str(text);
    out.push(quote);
}

fn sql_punct(t: &Token) -> Option<char> {
    Some(match t {
        Token::Star => '*',
        Token::LParen => '(',
        Token::RParen => ')',
        Token::Comma => ',',
        Token::Colon => ':',
        Token::Semicolon => ';',
        Token::LBracket => '[',
        Token::RBracket => ']',
        Token::LBrace => '{',
        Token::RBrace => '}',
        _ => return None,
    })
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
        return index_func_column(toks);
    }
    // a top-level expression is supported only over a single column
    if index_expr_column_count(toks) == 1 {
        // no materialised index for an expression target
        Ok(String::new())
    } else {
        Err(Error::Invalid("unsupported index expression".into()))
    }
}

fn index_unsupported(f: &str) -> Error {
    Error::Invalid(format!("unsupported index expression '{f}'"))
}

fn index_func_column(toks: &[Token]) -> Result<String> {
    let Token::Ident(f) = &toks[0] else {
        return Err(index_unsupported(""));
    };
    if agg_func(&f.to_ascii_uppercase()).is_some() {
        return Err(index_unsupported(f));
    }
    let inner = &toks[2..toks.len() - 1];
    if !index_func_has_column(f, inner)? {
        return Err(index_unsupported(f));
    }
    // Record the canonical expression text (`sqrt(c1)`, `substring(c2,0,5)`)
    // so the planner can match a functional-index predicate.
    Ok(format!(
        "{}({})",
        f.to_ascii_lowercase(),
        index_inner_text(inner)
    ))
}

fn index_func_has_column(f: &str, inner: &[Token]) -> Result<bool> {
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
            Token::Op(_) | Token::Star if depth == 0 => return Err(index_unsupported(f)),
            _ => {}
        }
    }
    Ok(has_column)
}

fn index_inner_text(inner: &[Token]) -> String {
    inner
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
        .collect()
}

fn index_expr_column_count(toks: &[Token]) -> usize {
    toks.iter()
        .enumerate()
        .filter(|(i, t)| {
            matches!(t, Token::Ident(s) if !s.eq_ignore_ascii_case("AS")
                && !matches!(toks.get(i + 1), Some(Token::LParen)))
        })
        .count()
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

fn is_comparison_op_text(s: &str) -> bool {
    ["=", "==", "!=", "<>", "<", ">", "<=", ">="].contains(&s)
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
