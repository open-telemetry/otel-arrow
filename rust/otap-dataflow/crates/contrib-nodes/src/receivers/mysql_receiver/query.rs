// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Immutable MySQL 8.4 query preparation, without credentials or database I/O.
//!
//! [`MySqlQueryPlan::prepare`] preserves native lexemes, comments, predicates
//! and ordering, replaces named binds on their original UTF-8 spans, and appends
//! a genuine `LIMIT ?`. Canonical SQL normalizes whitespace/comments only when
//! the significant token stream is preserved. Authored final LIMIT/OFFSET
//! clauses, including parenthesized result arms, are rejected rather than
//! silently changing completeness. Limits within source relations remain
//! operator-owned.
//!
//! This is an invariant checker, not a SQL sandbox or a substitute for native
//! preparation. The adapter must disable NO_BACKSLASH_ESCAPES, ANSI_QUOTES,
//! HIGH_NOT_PRECEDENCE and PIPES_AS_CONCAT, validate unambiguous live cursor
//! labels/types/nullability/precision, and execute with restricted grants in a
//! read-only transaction. Source uniqueness, immutability and commit visibility
//! remain operator obligations. Arbitrary stored functions require appropriate
//! restricted privileges.
//!
//! Incremental cursor projections must refer directly to columns; computed keys
//! can be exposed through a derived table or CTE. Other projections, joins,
//! subqueries, grouping and set operations are not subject to a syntax allowlist.
//! Each emitting arm must retain its complete keyset and fixed source domain.
//! Cursor binds outside proven comparisons are rejected, including nested uses.
//! Snapshots require no cursor columns or order.

use super::{MySqlConfigError, MySqlReceiverConfig};
use otel_arrow_dfe_scraper::database::{
    CompiledQuery, MAX_QUERY_BYTES, OutputConfig, WatermarkConfig,
};
use secrecy::zeroize::Zeroizing;
use serde_json::json;
use sqlparser::{
    ast::{
        BinaryOperator as Op, Expr, FunctionArguments, GroupByExpr, OrderByKind, OrderBySort,
        Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetOperator,
        Statement, TableFactor, Value, Visit, Visitor,
    },
    dialect::{Dialect, MySqlDialect, Precedence},
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::{Token, TokenWithSpan, Tokenizer, Whitespace},
};
use std::{collections::BTreeMap, fmt, ops::ControlFlow};

const MAX_TOKENS: usize = 4096;
const MAX_DEPTH: usize = 32;
const UNSAFE_SQL: &str = "writes, locks, file output and side-effecting forms are not allowed";
type Result<T> = std::result::Result<T, MySqlConfigError>;

/// Source of one positional parameter; repeated roles occupy separate slots.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MySqlParameter {
    /// The committed signed scalar cursor.
    ScalarInt64,
    /// The committed composite timestamp, converted using validated live precision.
    Timestamp,
    /// The committed signed composite tie-breaker.
    TieBreaker,
    /// [`MySqlQueryPlan::page_limit`], including the extra-row probe.
    PageLimit,
}

/// A compiled shared plan and its native SQL, bind roles and compatibility identity.
#[derive(Clone)]
pub struct MySqlQueryPlan {
    query: CompiledQuery,
    driver_sql: String,
    parameters: Vec<MySqlParameter>,
    fingerprint: String,
}

impl fmt::Debug for MySqlQueryPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MySqlQueryPlan(<redacted>)")
    }
}

impl MySqlQueryPlan {
    /// Prepares one bounded result query without opening a connection or checkpoint.
    pub fn prepare(config: &MySqlReceiverConfig) -> Result<Self> {
        Self::preflight(config)
    }

    fn preflight(config: &MySqlReceiverConfig) -> Result<Self> {
        let keys = keys(config.watermark());
        let LexedSql {
            tokens,
            canonical,
            native,
        } = tokenize(config.statement())?;
        if canonical.len() > MAX_QUERY_BYTES {
            return Err(error(
                "canonical query.statement exceeds the SQL byte limit",
            ));
        }
        let dialect = MySqlDialect {};
        let mut proof_tokens = Tokenizer::new(&dialect, &canonical)
            .tokenize()
            .map_err(|_| syntax_error())?
            .into_iter()
            .filter(|token| !matches!(token, Token::Whitespace(_)))
            .collect::<Vec<_>>();
        // MySQL's ||/&& are boolean, but sqlparser assigns them arithmetic
        // precedence. Keep XOR opaque: an OR overapproximation can prove a
        // lower bound but cannot prove that every continuation remains present.
        for token in &mut proof_tokens {
            if *token == Token::StringConcat {
                *token = Token::make_word("OR", None);
            } else if *token == Token::Overlap {
                *token = Token::make_word("AND", None);
            }
        }
        let proof_dialect = ProofMySql;
        let mut parser = Parser::new(&proof_dialect)
            .with_recursion_limit(MAX_DEPTH)
            .with_tokens(proof_tokens);
        let mut statements = parser.parse_statements().map_err(|_| syntax_error())?;
        if statements.len() != 1 || parser.peek_token_ref().token != Token::EOF {
            return Err(syntax_error());
        }
        let Some(Statement::Query(ast)) = statements.pop() else {
            return Err(error("query.statement must be one read-only result query"));
        };
        if ast.limit_clause.is_some() || ast.fetch.is_some() {
            return Err(limit_error());
        }
        validate_result_limits(&ast.body, 0, true)?;
        if let ControlFlow::Break(message) = ast.visit(&mut ReadOnly { depth: 0, nodes: 0 }) {
            return Err(error(message));
        }
        if !ast.locks.is_empty()
            || ast.for_clause.is_some()
            || ast.settings.is_some()
            || ast.format_clause.is_some()
            || !ast.pipe_operators.is_empty()
        {
            return Err(error(
                "query.statement must produce an unlocked ordinary row result",
            ));
        }
        let mut parameters = Vec::new();
        for token in &tokens {
            if let Token::Placeholder(bind) = token {
                let key = keys
                    .iter()
                    .find(|key| bind.strip_prefix(':') == Some(key.bind))
                    .ok_or_else(|| {
                        if keys.is_empty() {
                            error("snapshot queries must not contain bind parameters")
                        } else {
                            error("query contains undeclared bind parameters")
                        }
                    })?;
                parameters.push(key.role);
            }
        }
        if keys.iter().any(|key| !parameters.contains(&key.role)) {
            return Err(error("query must use every configured cursor bind"));
        }
        if !keys.is_empty() {
            validate_keyset(&ast, &keys, parameters.len())?;
        }
        let output = OutputConfig {
            timestamp_column: match config.watermark() {
                WatermarkConfig::Composite { timestamp, .. } => Some(timestamp.column.clone()),
                _ => None,
            },
            validation_columns: keys
                .iter()
                .filter(|key| key.role != MySqlParameter::Timestamp)
                .map(|key| key.name.to_owned())
                .collect(),
        };
        let query = CompiledQuery::compile(
            canonical,
            config.polling().clone(),
            config.watermark(),
            config.checkpoint(),
            output,
        )
        .map_err(|_| error("query does not satisfy the shared query-plan contract"))?;
        let fingerprint = fingerprint(config, &query)?;
        parameters.push(MySqlParameter::PageLimit);
        Ok(Self {
            query,
            driver_sql: native,
            parameters,
            fingerprint,
        })
    }

    /// Returns canonical operator SQL, shared budgets, watermark and output mapping.
    #[must_use]
    pub const fn query(&self) -> &CompiledQuery {
        &self.query
    }

    /// Returns native SQL; supply every value separately through typed driver binding.
    #[must_use]
    pub fn driver_sql(&self) -> &str {
        &self.driver_sql
    }

    /// Returns roles in native placeholder order, including repeated cursor binds.
    #[must_use]
    pub fn parameters(&self) -> &[MySqlParameter] {
        &self.parameters
    }

    /// Returns the versioned source/query/cursor/mapping identity, excluding operational tuning.
    #[must_use]
    pub fn config_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Returns max_rows + 1 for every mode, never an unbounded driver parameter.
    ///
    /// Snapshots must fail without emitting anything when the probe exists,
    /// or when a row/byte/operation bound prevents establishing a complete result.
    /// Incremental adapters must compare the next cursor with the last admitted
    /// row at every page boundary, including earlier byte-limited boundaries,
    /// rejecting duplicates/non-increasing cursors, then discard the probe.
    /// Never emit it or advance progress through it. Fail the page if a probe
    /// cannot finish within the adapter's row/byte/operation budgets.
    #[must_use]
    pub fn page_limit(&self) -> usize {
        self.query.max_rows() + 1
    }
}

struct Key<'a> {
    name: &'a str,
    bind: &'a str,
    role: MySqlParameter,
}

fn keys(watermark: &WatermarkConfig) -> Vec<Key<'_>> {
    match watermark {
        WatermarkConfig::Snapshot {} => vec![],
        WatermarkConfig::Scalar { column, bind, .. } => vec![Key {
            name: column,
            bind,
            role: MySqlParameter::ScalarInt64,
        }],
        WatermarkConfig::Composite {
            timestamp,
            tie_breaker,
        } => vec![
            Key {
                name: &timestamp.column,
                bind: &timestamp.bind,
                role: MySqlParameter::Timestamp,
            },
            Key {
                name: &tie_breaker.column,
                bind: &tie_breaker.bind,
                role: MySqlParameter::TieBreaker,
            },
        ],
    }
}

fn fingerprint(config: &MySqlReceiverConfig, query: &CompiledQuery) -> Result<String> {
    let cursor = match config.watermark() {
        WatermarkConfig::Snapshot {} => json!(["snapshot"]),
        WatermarkConfig::Scalar {
            column,
            bind,
            initial,
        } => json!(["scalar", column, bind, initial]),
        WatermarkConfig::Composite {
            timestamp,
            tie_breaker,
        } => json!([
            "composite",
            timestamp.column,
            timestamp.bind,
            timestamp.initial,
            "UTC",
            tie_breaker.column,
            tie_breaker.bind,
            tie_breaker.initial
        ]),
    };
    // Tuples fix field ordering independently of serde_json's preserve_order feature.
    let bytes = Zeroizing::new(
        serde_json::to_vec(&(
            "mysql_query_v1",
            config.source_id(),
            (
                config.connection().host(),
                config.connection().port(),
                config.connection().database(),
            ),
            query.sql(),
            cursor,
            (
                "all_columns_v1",
                &query.output().timestamp_column,
                &query.output().validation_columns,
            ),
        ))
        .map_err(|_| error("failed to fingerprint MySQL query semantics"))?,
    );
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

macro_rules! mysql_flags {
    ($($name:ident),+ $(,)?) => {
        $(fn $name(&self) -> bool { MySqlDialect {}.$name() })+
    };
}

// Preserve all MySQL-specific parser behavior while keeping XOR at conservative
// OR precedence. Its AST operator stays opaque instead of becoming a proof of
// completeness. This wrapper does not tokenize or render the native SQL.
#[derive(Debug)]
struct ProofMySql;

impl Dialect for ProofMySql {
    fn dialect(&self) -> std::any::TypeId {
        MySqlDialect {}.dialect()
    }
    fn is_identifier_start(&self, ch: char) -> bool {
        MySqlDialect {}.is_identifier_start(ch)
    }
    fn is_identifier_part(&self, ch: char) -> bool {
        MySqlDialect {}.is_identifier_part(ch)
    }
    fn is_delimited_identifier_start(&self, ch: char) -> bool {
        MySqlDialect {}.is_delimited_identifier_start(ch)
    }
    fn identifier_quote_style(&self, identifier: &str) -> Option<char> {
        MySqlDialect {}.identifier_quote_style(identifier)
    }
    fn parse_infix(
        &self,
        parser: &mut Parser<'_>,
        expr: &Expr,
        precedence: u8,
    ) -> Option<std::result::Result<Expr, ParserError>> {
        MySqlDialect {}.parse_infix(parser, expr, precedence)
    }
    fn parse_statement(
        &self,
        parser: &mut Parser<'_>,
    ) -> Option<std::result::Result<Statement, ParserError>> {
        MySqlDialect {}.parse_statement(parser)
    }
    fn is_table_factor_alias(
        &self,
        explicit: bool,
        keyword: &Keyword,
        parser: &mut Parser<'_>,
    ) -> bool {
        MySqlDialect {}.is_table_factor_alias(explicit, keyword, parser)
    }
    fn get_next_precedence(
        &self,
        parser: &Parser<'_>,
    ) -> Option<std::result::Result<u8, ParserError>> {
        if word(Some(&parser.peek_token_ref().token), "XOR") {
            Some(Ok(MySqlDialect {}.prec_value(Precedence::Or)))
        } else {
            MySqlDialect {}.get_next_precedence(parser)
        }
    }
    mysql_flags!(
        supports_string_literal_backslash_escape,
        supports_string_literal_concatenation,
        ignores_wildcard_escapes,
        supports_numeric_prefix,
        supports_bitwise_shift_operators,
        supports_multiline_comment_hints,
        require_interval_qualifier,
        supports_limit_comma,
        supports_create_table_select,
        supports_insert_set,
        supports_user_host_grantee,
        supports_table_hints,
        requires_single_line_comment_whitespace,
        supports_match_against,
        supports_select_modifiers,
        supports_set_names,
        supports_comma_separated_set_assignments,
        supports_update_order_by,
        supports_data_type_signed_suffix,
        supports_cross_join_constraint,
        supports_double_ampersand_operator,
        supports_binary_kw_as_cast,
        supports_comment_optimizer_hint,
        supports_constraint_keyword_without_name,
        supports_key_column_option,
    );
}

// sqlparser's MySQL lexer expands executable comments before exposing tokens.
// Use identical lexical rules but retain those comments so they can be rejected.
#[derive(Debug)]
struct CommentPreservingMySql;

impl Dialect for CommentPreservingMySql {
    fn dialect(&self) -> std::any::TypeId {
        MySqlDialect {}.dialect()
    }
    fn is_identifier_start(&self, ch: char) -> bool {
        MySqlDialect {}.is_identifier_start(ch)
    }
    fn is_identifier_part(&self, ch: char) -> bool {
        MySqlDialect {}.is_identifier_part(ch)
    }
    fn is_delimited_identifier_start(&self, ch: char) -> bool {
        MySqlDialect {}.is_delimited_identifier_start(ch)
    }
    fn supports_string_literal_backslash_escape(&self) -> bool {
        true
    }
    fn ignores_wildcard_escapes(&self) -> bool {
        true
    }
    fn supports_numeric_prefix(&self) -> bool {
        true
    }
    fn requires_single_line_comment_whitespace(&self) -> bool {
        true
    }
}

struct LexedSql {
    tokens: Vec<Token>,
    canonical: String,
    native: String,
}

fn tokenize(sql: &str) -> Result<LexedSql> {
    if sql.len() > MAX_QUERY_BYTES {
        return Err(error("query.statement exceeds the SQL byte limit"));
    }
    let raw = Tokenizer::new(&CommentPreservingMySql, sql)
        .with_unescape(false)
        .tokenize_with_location()
        .map_err(|_| syntax_error())?;
    if raw.len() > MAX_TOKENS {
        return Err(error("query.statement exceeds the SQL token limit"));
    }
    // As in the PostgreSQL parameter compiler, map character locations to UTF-8
    // offsets. Token Display changes native spellings (e.g. 0x123 to X'123'),
    // and inserting spaces can change MySQL's COUNT(*) function recognition.
    let mut offsets = BTreeMap::new();
    let (mut line, mut col) = (1u64, 1u64);
    for (index, ch) in sql.char_indices() {
        _ = offsets.insert((line, col), index);
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    _ = offsets.insert((line, col), sql.len());
    let last = raw
        .iter()
        .rposition(|token| !matches!(token.token, Token::Whitespace(_)))
        .ok_or_else(syntax_error)?;
    let mut tokens = Vec::new();
    let mut native_tokens = Vec::new();
    let mut native = String::new();
    let mut copied_until = 0;
    let mut depth = 0usize;
    let mut index = 0;
    while let Some(located) = raw.get(index) {
        match &located.token {
            Token::Whitespace(Whitespace::MultiLineComment(text))
                if text.starts_with(['!', '+']) || text.starts_with("M!") =>
            {
                return Err(error(
                    "executable comments and optimizer hints are not allowed",
                ));
            }
            Token::Whitespace(_) => {
                index += 1;
                continue;
            }
            Token::Colon => {
                let next = raw.get(index + 1).ok_or_else(syntax_error)?;
                let Token::Word(word) = &next.token else {
                    return Err(syntax_error());
                };
                if word.quote_style.is_some() || next.span.start != located.span.end {
                    return Err(syntax_error());
                }
                let start = *offsets
                    .get(&(located.span.start.line, located.span.start.column))
                    .ok_or_else(syntax_error)?;
                let end = *offsets
                    .get(&(next.span.end.line, next.span.end.column))
                    .ok_or_else(syntax_error)?;
                native.push_str(sql.get(copied_until..start).ok_or_else(syntax_error)?);
                native.push('?');
                copied_until = end;
                tokens.push(Token::Placeholder(format!(":{}", word.value)));
                native_tokens.push(Token::Placeholder("?".into()));
                index += 2;
                continue;
            }
            Token::Placeholder(_) => {
                return Err(error("use only configured named cursor bind parameters"));
            }
            Token::Assignment => return Err(error("session variable assignments are not allowed")),
            Token::LParen => {
                depth += 1;
                check_depth(depth)?;
            }
            Token::RParen => {
                depth = depth.checked_sub(1).ok_or_else(syntax_error)?;
            }
            Token::SemiColon if index != last => return Err(syntax_error()),
            Token::SemiColon => {
                let start = *offsets
                    .get(&(located.span.start.line, located.span.start.column))
                    .ok_or_else(syntax_error)?;
                let end = *offsets
                    .get(&(located.span.end.line, located.span.end.column))
                    .ok_or_else(syntax_error)?;
                native.push_str(sql.get(copied_until..start).ok_or_else(syntax_error)?);
                copied_until = end;
                index += 1;
                continue;
            }
            _ => {}
        }
        tokens.push(located.token.clone());
        native_tokens.push(located.token.clone());
        index += 1;
    }
    if tokens.is_empty() || depth != 0 {
        return Err(syntax_error());
    }
    native.push_str(sql.get(copied_until..).ok_or_else(syntax_error)?);
    let body_end = if raw[last].token == Token::SemiColon {
        raw[..last]
            .iter()
            .rposition(|token| !matches!(token.token, Token::Whitespace(_)))
            .ok_or_else(syntax_error)?
    } else {
        last
    };
    let body = &raw[..=body_end];
    let source_tokens = body
        .iter()
        .filter(|token| !matches!(token.token, Token::Whitespace(_)))
        .map(|token| token.token.clone())
        .collect::<Vec<_>>();
    let mut canonical = canonicalize(sql, body, &offsets, false)?;
    if significant_tokens(&canonical).as_ref() != Ok(&source_tokens) {
        // An empty block comment retains a lexical boundary when replacing it
        // with whitespace would create another token, such as a -- line comment.
        canonical = canonicalize(sql, body, &offsets, true)?;
        if significant_tokens(&canonical)? != source_tokens {
            return Err(error("canonicalization changed MySQL token boundaries"));
        }
    }
    let line_comment = raw.iter().any(|token| {
        matches!(
            token.token,
            Token::Whitespace(Whitespace::SingleLineComment { .. })
        )
    });
    native.push_str(if line_comment {
        "\nLIMIT ?"
    } else {
        " LIMIT ?"
    });
    let bounded = significant_tokens(&native)?;
    if bounded.len() != native_tokens.len() + 2
        || bounded[..native_tokens.len()] != native_tokens
        || !word(bounded.get(native_tokens.len()), "LIMIT")
        || bounded.last() != Some(&Token::Placeholder("?".into()))
    {
        return Err(error(
            "native SQL does not retain its query tokens and bound limit",
        ));
    }
    Ok(LexedSql {
        tokens,
        canonical,
        native,
    })
}

fn canonicalize(
    sql: &str,
    raw: &[TokenWithSpan],
    offsets: &BTreeMap<(u64, u64), usize>,
    keep_boundaries: bool,
) -> Result<String> {
    let mut result = String::new();
    let (mut separated, mut comment, mut seen) = (false, false, 0usize);
    for located in raw {
        if let Token::Whitespace(space) = &located.token {
            separated = true;
            comment |= matches!(
                space,
                Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_)
            );
            continue;
        }
        if seen != 0 {
            if seen == 1 || separated && !(keep_boundaries && comment) {
                result.push(' ');
            }
            if keep_boundaries && comment {
                result.push_str("/**/");
            }
        }
        let start = *offsets
            .get(&(located.span.start.line, located.span.start.column))
            .ok_or_else(syntax_error)?;
        let end = *offsets
            .get(&(located.span.end.line, located.span.end.column))
            .ok_or_else(syntax_error)?;
        result.push_str(sql.get(start..end).ok_or_else(syntax_error)?);
        (separated, comment) = (false, false);
        seen += 1;
    }
    Ok(result)
}

fn significant_tokens(sql: &str) -> Result<Vec<Token>> {
    Ok(Tokenizer::new(&CommentPreservingMySql, sql)
        .with_unescape(false)
        .tokenize()
        .map_err(|_| syntax_error())?
        .into_iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect())
}

fn word(token: Option<&Token>, expected: &str) -> bool {
    matches!(token, Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(expected))
}

struct ReadOnly {
    depth: usize,
    nodes: usize,
}

impl ReadOnly {
    fn node(&mut self) -> ControlFlow<&'static str> {
        self.nodes += 1;
        if self.nodes > MAX_TOKENS {
            ControlFlow::Break("query.statement exceeds the SQL syntax node limit")
        } else {
            ControlFlow::Continue(())
        }
    }
    fn enter(&mut self) -> ControlFlow<&'static str> {
        self.node()?;
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            ControlFlow::Break("query.statement exceeds the SQL nesting limit")
        } else {
            ControlFlow::Continue(())
        }
    }
}

impl Visitor for ReadOnly {
    type Break = &'static str;

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<Self::Break> {
        self.node()?;
        if matches!(statement, Statement::Query(_)) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(UNSAFE_SQL)
        }
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        self.enter()?;
        if !query.locks.is_empty() {
            return ControlFlow::Break(UNSAFE_SQL);
        }
        if validate_result_limits(&query.body, 0, false).is_err() {
            return ControlFlow::Break("query.statement exceeds the SQL nesting limit");
        }
        ControlFlow::Continue(())
    }
    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<Self::Break> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<Self::Break> {
        self.enter()?;
        if select.into.is_some() {
            ControlFlow::Break(UNSAFE_SQL)
        } else {
            ControlFlow::Continue(())
        }
    }
    fn post_visit_select(&mut self, _: &Select) -> ControlFlow<Self::Break> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
    fn pre_visit_table_factor(&mut self, _: &TableFactor) -> ControlFlow<Self::Break> {
        self.enter()
    }
    fn post_visit_table_factor(&mut self, _: &TableFactor) -> ControlFlow<Self::Break> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        self.enter()?;
        if let Expr::Function(function) = expr
            && let Some(name) = function.name.0.last().and_then(|part| part.as_ident())
        {
            let name = name.value.to_ascii_uppercase();
            let no_args = matches!((&function.parameters, &function.args),
                (FunctionArguments::None, FunctionArguments::List(args)) if args.args.is_empty());
            if matches!(
                name.as_str(),
                "GET_LOCK"
                    | "RELEASE_LOCK"
                    | "RELEASE_ALL_LOCKS"
                    | "LOAD_FILE"
                    | "SLEEP"
                    | "BENCHMARK"
                    | "MASTER_POS_WAIT"
                    | "SOURCE_POS_WAIT"
                    | "WAIT_FOR_EXECUTED_GTID_SET"
            ) || name == "LAST_INSERT_ID" && !no_args
            {
                return ControlFlow::Break(UNSAFE_SQL);
            }
        }
        ControlFlow::Continue(())
    }
    fn post_visit_expr(&mut self, _: &Expr) -> ControlFlow<Self::Break> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
}

#[derive(Clone)]
struct Projection {
    column: Vec<String>,
    index: Option<usize>,
}

fn unnest(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

fn column(expr: &Expr) -> Option<Vec<String>> {
    match unnest(expr) {
        Expr::Identifier(id) => Some(vec![id.value.clone()]),
        Expr::CompoundIdentifier(ids) => Some(ids.iter().map(|id| id.value.clone()).collect()),
        _ => None,
    }
}

fn same_column(expr: &Expr, expected: &[String]) -> bool {
    let Some(actual) = column(expr) else {
        return false;
    };
    // Column names ignore case in MySQL, but qualifiers can be case-sensitive.
    actual.len() == expected.len()
        && actual.iter().zip(expected).enumerate().all(|(i, (a, b))| {
            if i + 1 == actual.len() {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        })
}

fn item_expr(item: &SelectItem) -> Option<&Expr> {
    match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    }
}

fn wildcard(item: &SelectItem) -> Option<Vec<String>> {
    match item {
        SelectItem::Wildcard(_) => Some(vec![]),
        SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(name), _) => name
            .0
            .iter()
            .map(|part| part.as_ident().map(|id| id.value.clone()))
            .collect(),
        _ => None,
    }
}

fn projection(select: &Select, name: &str, position: Option<usize>) -> Result<Projection> {
    if let Some(index) = position {
        if select
            .projection
            .iter()
            .any(|item| wildcard(item).is_some())
        {
            return Err(keyset_error());
        }
        let column = select
            .projection
            .get(index)
            .and_then(item_expr)
            .and_then(column)
            .ok_or_else(keyset_error)?;
        return Ok(Projection {
            column,
            index: Some(index),
        });
    }
    let mut found = Vec::new();
    let mut stars = Vec::new();
    for (index, item) in select.projection.iter().enumerate() {
        if let Some(mut prefix) = wildcard(item) {
            prefix.push(name.to_owned());
            stars.push(Projection {
                column: prefix,
                index: None,
            });
        }
        let matches = match item {
            SelectItem::ExprWithAlias { alias, .. } => alias.value.eq_ignore_ascii_case(name),
            SelectItem::UnnamedExpr(expr) => column(expr)
                .and_then(|c| c.last().cloned())
                .is_some_and(|c| c.eq_ignore_ascii_case(name)),
            _ => false,
        };
        if matches {
            let column = item_expr(item).and_then(column).ok_or_else(keyset_error)?;
            found.push(Projection {
                column,
                index: stars.is_empty().then_some(index),
            });
        }
    }
    if found.is_empty() {
        found = stars;
    }
    if found.len() != 1 {
        return Err(keyset_error());
    }
    found.pop().ok_or_else(keyset_error)
}

fn first_select(body: &SetExpr, depth: usize) -> Result<&Select> {
    check_depth(depth)?;
    match body {
        SetExpr::Select(select) => Ok(select),
        SetExpr::Query(query) => first_select(&query.body, depth + 1),
        SetExpr::SetOperation { left, .. } => first_select(left, depth + 1),
        _ => Err(keyset_error()),
    }
}

fn validate_result_limits(body: &SetExpr, depth: usize, check_limits: bool) -> Result<()> {
    check_depth(depth)?;
    match body {
        SetExpr::Query(query) => {
            if check_limits && (query.limit_clause.is_some() || query.fetch.is_some()) {
                return Err(limit_error());
            }
            validate_result_limits(&query.body, depth + 1, check_limits)
        }
        SetExpr::SetOperation { left, right, .. } => {
            validate_result_limits(left, depth + 1, check_limits)?;
            validate_result_limits(right, depth + 1, check_limits)
        }
        _ => Ok(()),
    }
}

fn validate_keyset(query: &Query, keys: &[Key<'_>], bind_count: usize) -> Result<()> {
    let first = first_select(&query.body, 0)?;
    let columns = keys
        .iter()
        .map(|key| projection(first, key.name, None))
        .collect::<Result<Vec<_>>>()?;
    let set = !matches!(query.body.as_ref(), SetExpr::Select(_));
    let positions = columns
        .iter()
        .map(|p| if set { p.index } else { None })
        .collect::<Vec<_>>();
    if set && positions.iter().any(Option::is_none) {
        return Err(keyset_error());
    }
    let mut used_binds = 0;
    if !validate_result_keysets(&query.body, keys, &positions, &mut used_binds, 0)? {
        return Err(keyset_error());
    }
    // Account for every lexical bind, not only WHERE/HAVING expressions we
    // understand. Binds in sources, subqueries or other opaque expressions
    // can move membership even when an outer keyset comparison is complete.
    if used_binds != bind_count {
        return Err(error(
            "cursor bind parameters may only occur in proven keyset comparisons",
        ));
    }
    let Some(order) = &query.order_by else {
        return Err(order_error());
    };
    let OrderByKind::Expressions(ordering) = &order.kind else {
        return Err(order_error());
    };
    if ordering.len() < keys.len() || order.interpolate.is_some() {
        return Err(order_error());
    }
    for ((order, key), projection) in ordering.iter().zip(keys).zip(&columns) {
        let matches = match unnest(&order.expr) {
            Expr::Identifier(id) => id.value.eq_ignore_ascii_case(key.name),
            Expr::CompoundIdentifier(_) => !set && same_column(&order.expr, &projection.column),
            Expr::Value(v) => matches!(&v.value, Value::Number(n, false)
                if projection.index.is_some_and(|i| n.parse::<usize>() == Ok(i + 1))),
            _ => false,
        };
        if !matches
            || !matches!(order.options.sort, None | Some(OrderBySort::Asc))
            || order.options.nulls_first.is_some()
            || order.with_fill.is_some()
        {
            return Err(order_error());
        }
    }
    Ok(())
}

fn validate_result_keysets(
    body: &SetExpr,
    keys: &[Key<'_>],
    positions: &[Option<usize>],
    used_binds: &mut usize,
    depth: usize,
) -> Result<bool> {
    check_depth(depth)?;
    match body {
        SetExpr::Query(query) => {
            validate_result_keysets(&query.body, keys, positions, used_binds, depth + 1)
        }
        SetExpr::SetOperation {
            left, right, op, ..
        } => {
            if matches!(op, SetOperator::Intersect | SetOperator::Except) {
                for operand in [left, right] {
                    let mut membership = MembershipInputs::default();
                    let _ = operand.visit(&mut membership);
                    if membership.parameter && membership.window {
                        return Err(error(
                            "incremental INTERSECT/EXCEPT operands must not combine cursor binds and window functions; filter the cursor outside a fixed derived set",
                        ));
                    }
                }
            }
            let left = validate_result_keysets(left, keys, positions, used_binds, depth + 1)?;
            // EXCEPT's right side is a fixed source filter. Any cursor binds
            // there remain unaccounted for and are rejected by the caller.
            if *op == SetOperator::Except {
                return Ok(left);
            }
            let right = validate_result_keysets(right, keys, positions, used_binds, depth + 1)?;
            match op {
                SetOperator::Union => Ok(left && right),
                SetOperator::Intersect => Ok(left || right),
                _ => Err(keyset_error()),
            }
        }
        SetExpr::Select(select) => {
            let columns = keys
                .iter()
                .zip(positions)
                .map(|(key, position)| projection(select, key.name, *position))
                .collect::<Result<Vec<_>>>()?;
            let plain_groups = matches!(&select.group_by, GroupByExpr::Expressions(_, modifiers) if modifiers.is_empty());
            // HAVING can resolve output aliases, unlike WHERE. Do not mistake
            // a shadowing alias for the input column constrained by the predicate.
            let shadowed = columns.iter().any(|p| p.column.len() == 1 && select.projection.iter().any(|item|
                matches!(item, SelectItem::ExprWithAlias { expr, alias }
                    if alias.value.eq_ignore_ascii_case(&p.column[0]) && !same_column(expr, &p.column))));
            let mut domain = None;
            let mut bounded = true;
            for state in 0..if keys.len() == 1 { 3 } else { 9 } {
                let mut state_binds = 0;
                let selection = if plain_groups {
                    predicate(
                        select.selection.as_ref(),
                        keys,
                        &columns,
                        state,
                        &mut state_binds,
                        0,
                    )?
                } else {
                    Predicate::Constant(true)
                };
                let having = if shadowed {
                    Predicate::Constant(true)
                } else {
                    predicate(
                        select.having.as_ref(),
                        keys,
                        &columns,
                        state,
                        &mut state_binds,
                        0,
                    )?
                };
                let condition = Predicate::combine(selection, having, &Op::And);
                if state == 0 {
                    *used_binds += state_binds;
                }
                let after = if keys.len() == 1 {
                    state == 2
                } else {
                    state / 3 == 2 || state == 5
                };
                if after {
                    if condition == Predicate::Constant(false)
                        || domain
                            .as_ref()
                            .is_some_and(|previous| previous != &condition)
                    {
                        return Err(keyset_error());
                    }
                    domain = Some(condition);
                } else {
                    bounded &= condition == Predicate::Constant(false);
                }
            }
            Ok(bounded)
        }
        _ => Err(keyset_error()),
    }
}

#[derive(Default)]
struct MembershipInputs {
    parameter: bool,
    window: bool,
}

impl Visitor for MembershipInputs {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        self.parameter |=
            matches!(expr, Expr::Value(value) if matches!(value.value, Value::Placeholder(_)));
        self.window |= matches!(expr, Expr::Function(function) if function.over.is_some());
        ControlFlow::Continue(())
    }
}

// Keep independent source filters symbolic: replacing them with true lets a
// different OR branch hide holes. Identity is deliberately syntactic and local
// to one SELECT; equivalence between unrelated domains is never assumed.
// Filters represent SQL's accepted-true condition, including nullable inputs.
// NOT and XOR remain opaque, never classical Boolean complements.
enum Predicate<'a> {
    Constant(bool),
    Filter(&'a Expr),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

impl PartialEq for Predicate<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Constant(a), Self::Constant(b)) => a == b,
            (Self::Filter(a), Self::Filter(b)) => same_filter(a, b, 0),
            (Self::And(a, b), Self::And(c, d)) | (Self::Or(a, b), Self::Or(c, d)) => {
                a == c && b == d
            }
            _ => false,
        }
    }
}

impl Eq for Predicate<'_> {}

fn same_filter(a: &Expr, b: &Expr, depth: usize) -> bool {
    if std::ptr::eq(a, b) {
        return true;
    }
    if depth >= MAX_DEPTH {
        return false;
    }
    match (unnest(a), unnest(b)) {
        (Expr::Identifier(a), Expr::Identifier(b)) => a == b,
        (Expr::CompoundIdentifier(a), Expr::CompoundIdentifier(b)) => a == b,
        (Expr::Value(a), Expr::Value(b)) => a.value == b.value,
        (
            Expr::BinaryOp {
                left: a,
                op: left_op,
                right: b,
            },
            Expr::BinaryOp {
                left: c,
                op: right_op,
                right: d,
            },
        ) => left_op == right_op && same_filter(a, c, depth + 1) && same_filter(b, d, depth + 1),
        _ => false,
    }
}

impl<'a> Predicate<'a> {
    fn combine(a: Self, b: Self, op: &Op) -> Self {
        let conjunction = *op == Op::And;
        match (a, b) {
            (Self::Constant(value), other) | (other, Self::Constant(value)) => {
                if value == conjunction {
                    other
                } else {
                    Self::Constant(value)
                }
            }
            (a, b) if a == b => a,
            (a, b) if conjunction => Self::And(Box::new(a), Box::new(b)),
            (a, b) => Self::Or(Box::new(a), Box::new(b)),
        }
    }
}

// Abstract evaluation over <, =, > relative to each bound (3 or 9 states),
// preserving the fixed source domain without exponential DNF expansion.
fn predicate<'a>(
    expr: Option<&'a Expr>,
    keys: &[Key<'_>],
    columns: &[Projection],
    state: usize,
    used_binds: &mut usize,
    depth: usize,
) -> Result<Predicate<'a>> {
    check_depth(depth)?;
    let Some(expr) = expr else {
        return Ok(Predicate::Constant(true));
    };
    let expr = unnest(expr);
    let Expr::BinaryOp { left, op, right } = expr else {
        return Ok(Predicate::Filter(expr));
    };
    if *op == Op::And || *op == Op::Or {
        let a = predicate(Some(left), keys, columns, state, used_binds, depth + 1)?;
        let b = predicate(Some(right), keys, columns, state, used_binds, depth + 1)?;
        return Ok(Predicate::combine(a, b, op));
    }
    let bound = |expr: &Expr, key: &Key<'_>| {
        matches!(unnest(expr), Expr::Value(v)
        if matches!(&v.value, Value::Placeholder(p) if p.strip_prefix(':') == Some(key.bind)))
    };
    let relation = |left: &Expr, right: &Expr| {
        for (index, (key, col)) in keys.iter().zip(columns).enumerate() {
            if same_column(left, &col.column) && bound(right, key) {
                let order = if keys.len() == 1 {
                    state
                } else if index == 0 {
                    state / 3
                } else {
                    state % 3
                };
                return Some((order, 1));
            }
        }
        if let (Expr::Tuple(l), Expr::Tuple(r)) = (unnest(left), unnest(right))
            && l.len() == keys.len()
            && r.len() == keys.len()
            && l.iter()
                .zip(columns)
                .all(|(expr, col)| same_column(expr, &col.column))
            && r.iter().zip(keys).all(|(expr, key)| bound(expr, key))
        {
            let order = if keys.len() == 1 {
                state
            } else if state / 3 == 1 {
                state % 3
            } else {
                state / 3
            };
            return Some((order, keys.len()));
        }
        None
    };
    let Some((order, binds)) =
        relation(left, right).or_else(|| relation(right, left).map(|(o, binds)| (2 - o, binds)))
    else {
        return Ok(Predicate::Filter(expr));
    };
    let result = match op {
        Op::Gt => order == 2,
        Op::GtEq => order >= 1,
        Op::Eq => order == 1,
        Op::NotEq => order != 1,
        Op::Lt => order == 0,
        Op::LtEq => order <= 1,
        _ => return Ok(Predicate::Filter(expr)),
    };
    *used_binds += binds;
    Ok(Predicate::Constant(result))
}

fn error(message: &'static str) -> MySqlConfigError {
    MySqlConfigError::new(message)
}
fn syntax_error() -> MySqlConfigError {
    error("query.statement must be one parseable MySQL query within the nesting limit")
}
fn keyset_error() -> MySqlConfigError {
    error(
        "every result row must have a complete strict keyset restriction on the projected cursor columns",
    )
}
fn order_error() -> MySqlConfigError {
    error("final ORDER BY must begin with the ascending result cursor keys")
}
fn limit_error() -> MySqlConfigError {
    error("final LIMIT/OFFSET/FETCH conflicts with bounded paging and overflow detection")
}
fn check_depth(depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        Err(error("query.statement exceeds the SQL nesting limit"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: An AST traversal reaches its independent depth or node budget.
    /// Guarantees: The last permitted node succeeds and the next visit fails before further recursion.
    #[test]
    fn visitor_budgets_are_bounded() {
        let mut nodes = ReadOnly {
            depth: 0,
            nodes: MAX_TOKENS - 1,
        };
        assert!(nodes.node().is_continue());
        assert!(nodes.node().is_break());
        let mut depth = ReadOnly {
            depth: MAX_DEPTH - 1,
            nodes: 0,
        };
        assert!(depth.enter().is_continue());
        assert!(depth.enter().is_break());
    }
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod query_tests;
