// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! MySQL lexical and read-only rules for the shared source-query validator.

use super::SourceQueryError;
use sqlparser::{
    ast::{BinaryOperator, Expr, FunctionArguments, Statement, UnaryOperator},
    dialect::{BindPlaceholderStyle, Dialect, MySqlDialect, Precedence},
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::{Token, TokenWithSpan, Whitespace},
};

macro_rules! mysql_flags {
    ($($name:ident),+ $(,)?) => {
        $(fn $name(&self) -> bool { MySqlDialect {}.$name() })+
    };
}

/// Keep executable comments opaque and XOR conservative under the checked session modes.
#[derive(Debug)]
pub(super) struct MySql;

impl Dialect for MySql {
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
    fn ordered_bind_placeholder_style(&self) -> Option<BindPlaceholderStyle> {
        MySqlDialect {}.ordered_bind_placeholder_style()
    }
    fn supports_string_literal_table_alias(&self, explicit: bool) -> bool {
        MySqlDialect {}.supports_string_literal_table_alias(explicit)
    }
    fn parse_prefix(&self, parser: &mut Parser<'_>) -> Option<Result<Expr, ParserError>> {
        // sqlparser parses prefix `BINARY expr` with lowest precedence, which can
        // swallow trailing `OR`/`XOR` predicates. MySQL 8.4 gives prefix `BINARY`
        // high unary precedence; `CAST(expr AS BINARY[(N)])` does not use parse_prefix.
        if parser.parse_keyword(Keyword::BINARY) {
            let prec = MySqlDialect {}.prec_value(Precedence::DoubleColon);
            return Some(parser.parse_subexpr(prec).map(|expr| Expr::Cast {
                kind: sqlparser::ast::CastKind::Cast,
                expr: Box::new(expr),
                data_type: sqlparser::ast::DataType::Binary(None),
                format: None,
            }));
        }
        // MySQL 8.4 supports prefix `!` at high unary precedence (above comparisons),
        // unlike sqlparser's `supports_bang_not_operator` which uses `UnaryNot`.
        if parser.consume_token(&Token::ExclamationMark) {
            let prec = MySqlDialect {}.prec_value(Precedence::DoubleColon);
            return Some(parser.parse_subexpr(prec).map(|expr| Expr::UnaryOp {
                op: UnaryOperator::BangNot,
                expr: Box::new(expr),
            }));
        }
        MySqlDialect {}.parse_prefix(parser)
    }
    fn parse_infix(
        &self,
        parser: &mut Parser<'_>,
        expr: &Expr,
        precedence: u8,
    ) -> Option<Result<Expr, ParserError>> {
        if parser.parse_keyword(Keyword::MOD) {
            return Some(
                parser
                    .parse_subexpr(precedence)
                    .map(|right| Expr::BinaryOp {
                        left: Box::new(expr.clone()),
                        op: BinaryOperator::Modulo,
                        right: Box::new(right),
                    }),
            );
        }
        MySqlDialect {}.parse_infix(parser, expr, precedence)
    }
    fn parse_statement(&self, parser: &mut Parser<'_>) -> Option<Result<Statement, ParserError>> {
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
    fn get_next_precedence(&self, parser: &Parser<'_>) -> Option<Result<u8, ParserError>> {
        if matches!(&parser.peek_token_ref().token, Token::Word(word)
            if word.quote_style.is_none() && word.value.eq_ignore_ascii_case("XOR"))
        {
            Some(Ok(MySqlDialect {}.prec_value(Precedence::Or)))
        } else if matches!(&parser.peek_token_ref().token, Token::Word(word)
            if word.quote_style.is_none() && word.value.eq_ignore_ascii_case("MOD"))
        {
            Some(Ok(MySqlDialect {}.prec_value(Precedence::MulDivModOp)))
        } else {
            MySqlDialect {}.get_next_precedence(parser)
        }
    }
    // Deliberately omit executable-comment and optimizer-hint expansion.
    mysql_flags!(
        supports_string_literal_backslash_escape,
        supports_string_literal_concatenation,
        ignores_wildcard_escapes,
        supports_numeric_prefix,
        supports_literal_prefix_in_qualified_name,
        supports_bitwise_shift_operators,
        supports_singular_value_keyword,
        require_interval_qualifier,
        supports_limit_comma,
        supports_create_table_select,
        supports_insert_set,
        supports_user_host_grantee,
        supports_table_hints,
        requires_single_line_comment_whitespace,
        supports_hash_comment,
        supports_match_against,
        supports_select_modifiers,
        supports_set_names,
        supports_comma_separated_set_assignments,
        supports_alter_column_position,
        supports_update_order_by,
        supports_data_type_signed_suffix,
        supports_data_type_zerofill_suffix,
        supports_cross_join_constraint,
        supports_double_ampersand_operator,
        supports_binary_kw_as_cast,
        supports_constraint_keyword_without_name,
        supports_key_column_option,
        supports_table_partitions,
        supports_group_by_with_modifier,
        supports_left_associative_joins_without_parens,
    );
}

pub(super) fn validate_tokens(sql: &str, tokens: &[TokenWithSpan]) -> Result<(), SourceQueryError> {
    let mut positions = None;
    let is_ident = |ch: char| ch != '@' && MySql.is_identifier_part(ch);
    for token in tokens {
        match &token.token {
            Token::Whitespace(Whitespace::MultiLineComment(text))
                if text.starts_with(['!', '+']) || text.starts_with("M!") =>
            {
                return Err(SourceQueryError::Statement);
            }
            // sqlparser accepts any Unicode char::is_whitespace after `--`, whereas
            // MySQL 8.4 requires an ASCII space/control byte. Reject non-ASCII
            // whitespace after `--` so live SQL cannot be hidden as a comment.
            Token::Whitespace(Whitespace::SingleLineComment { prefix, comment })
                if prefix == "--" && comment.chars().next().is_some_and(|ch| !ch.is_ascii()) =>
            {
                return Err(SourceQueryError::Syntax);
            }
            Token::Assignment => return Err(SourceQueryError::Statement),
            // PostgreSQL regex operators do not exist in MySQL 8.4.
            Token::TildeAsterisk | Token::ExclamationMarkTildeAsterisk => {
                return Err(SourceQueryError::Syntax);
            }
            // MySQL 8.4 has no Spark/Hive `L` numeric suffix.
            Token::Number(_, true) => return Err(SourceQueryError::Syntax),
            Token::Number(_, false) => {
                let offsets = positions.get_or_insert_with(|| super::offsets(sql));
                let range = super::byte_range(offsets, token.span)?;
                if sql
                    .get(range.end..)
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(is_ident)
                {
                    return Err(SourceQueryError::Syntax);
                }
            }
            // Reject sqlparser decimal-keyword merges (`1.0or`), invalid `@` shapes,
            // and post-period exponent splits (`c.1e1where`) that diverge from MySQL 8.4.
            Token::Word(word) if word.quote_style.is_none() => {
                let body = word
                    .value
                    .strip_prefix("@@")
                    .or_else(|| word.value.strip_prefix('@'))
                    .unwrap_or(&word.value);
                if body.is_empty() || !body.chars().all(is_ident) {
                    return Err(SourceQueryError::Syntax);
                }
                let offsets = positions.get_or_insert_with(|| super::offsets(sql));
                let range = super::byte_range(offsets, token.span)?;
                if sql
                    .get(range.end..)
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(is_ident)
                {
                    return Err(SourceQueryError::Syntax);
                }
            }
            // sqlparser tokenizes b'...' / b"..." / X'...' with quote/escape rules that
            // diverge from MySQL 8.4 bit/hex literals. Validate the raw source span so
            // decoded escapes and odd-length quoted hex literals cannot pass.
            Token::DoubleQuotedByteStringLiteral(_)
            | Token::TripleSingleQuotedByteStringLiteral(_)
            | Token::TripleDoubleQuotedByteStringLiteral(_) => {
                return Err(SourceQueryError::Syntax);
            }
            Token::SingleQuotedByteStringLiteral(_) | Token::HexStringLiteral(_) => {
                let offsets = positions.get_or_insert_with(|| super::offsets(sql));
                let range = super::byte_range(offsets, token.span)?;
                let raw = sql.get(range.clone()).ok_or(SourceQueryError::Syntax)?;
                match &token.token {
                    Token::SingleQuotedByteStringLiteral(_) => {
                        let inner = raw
                            .strip_prefix("b'")
                            .or_else(|| raw.strip_prefix("B'"))
                            .and_then(|rest| rest.strip_suffix('\''))
                            .ok_or(SourceQueryError::Syntax)?;
                        if !inner.bytes().all(|b| matches!(b, b'0' | b'1')) {
                            return Err(SourceQueryError::Syntax);
                        }
                    }
                    Token::HexStringLiteral(_) => {
                        if let Some(inner) = raw
                            .strip_prefix("x'")
                            .or_else(|| raw.strip_prefix("X'"))
                            .and_then(|rest| rest.strip_suffix('\''))
                        {
                            if !inner.len().is_multiple_of(2)
                                || !inner.bytes().all(|b| b.is_ascii_hexdigit())
                            {
                                return Err(SourceQueryError::Syntax);
                            }
                        } else if let Some(inner) = raw.strip_prefix("0x") {
                            // MySQL only treats lowercase `0x` as hex and lexes `0x<hex><ident>`
                            // as a single identifier rather than hex + trailing keyword.
                            let followed_by_ident = sql
                                .get(range.end..)
                                .and_then(|rest| rest.chars().next())
                                .is_some_and(is_ident);
                            if inner.is_empty()
                                || followed_by_ident
                                || !inner.bytes().all(|b| b.is_ascii_hexdigit())
                            {
                                return Err(SourceQueryError::Syntax);
                            }
                        } else {
                            return Err(SourceQueryError::Syntax);
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn proof_tokens(tokens: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut prev: Option<&Token> = None;
    let mut out = Vec::with_capacity(tokens.len());
    for token in tokens {
        match &token.token {
            Token::StringConcat => {
                let mut next = token.clone();
                next.token = Token::make_word("OR", None);
                out.push(next);
            }
            Token::Overlap => {
                let mut next = token.clone();
                next.token = Token::make_word("AND", None);
                out.push(next);
            }
            // sqlparser merges adjacent `!!` and `!~` into PostgreSQL operators;
            // MySQL 8.4 lexes them as separate unary `!` / `~` prefix tokens.
            Token::DoubleExclamationMark => {
                for _ in 0..2 {
                    let mut next = token.clone();
                    next.token = Token::ExclamationMark;
                    out.push(next);
                }
            }
            Token::ExclamationMarkTilde => {
                let mut bang = token.clone();
                bang.token = Token::ExclamationMark;
                out.push(bang);
                let mut tilde = token.clone();
                tilde.token = Token::Tilde;
                out.push(tilde);
            }
            // MySQL lexes unquoted lowercase `0b[01]+` (not immediately after `.`)
            // as a bit-value literal, never an identifier or column alias.
            Token::Word(word)
                if prev != Some(&Token::Period)
                    && word.quote_style.is_none()
                    && word.value.strip_prefix("0b").is_some_and(|bits| {
                        !bits.is_empty() && bits.bytes().all(|b| matches!(b, b'0' | b'1'))
                    }) =>
            {
                let mut next = token.clone();
                next.token = Token::SingleQuotedByteStringLiteral(word.value[2..].to_owned());
                out.push(next);
            }
            _ => out.push(token.clone()),
        }
        prev = Some(&token.token);
    }
    out
}

pub(super) fn side_effecting(expr: &Expr) -> bool {
    let Expr::Function(function) = expr else {
        return false;
    };
    let Some(name) = function.name.0.last().and_then(|part| part.as_ident()) else {
        return false;
    };
    let no_args = matches!((&function.parameters, &function.args),
        (FunctionArguments::None, FunctionArguments::List(args)) if args.args.is_empty());
    matches!(
        name.value.to_ascii_uppercase().as_str(),
        "GET_LOCK"
            | "RELEASE_LOCK"
            | "RELEASE_ALL_LOCKS"
            | "LOAD_FILE"
            | "SLEEP"
            | "BENCHMARK"
            | "MASTER_POS_WAIT"
            | "SOURCE_POS_WAIT"
            | "WAIT_FOR_EXECUTED_GTID_SET"
    ) || name.value.eq_ignore_ascii_case("LAST_INSERT_ID") && !no_args
}
