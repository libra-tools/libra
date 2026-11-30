//! Boolean pattern expression tree for `libra grep` (ADR-GP-04).
//!
//! Implements Git's `compile_pattern_expr` grammar and `--all-match` right-spine
//! requirement collection:
//!
//! ```text
//! or   := { --or } and { { --or } and } { --or }   (right-associative)
//! and  := not [ --and and ]                        (right-associative)
//! not  := --not not | atom
//! atom := <pattern> | '(' or ')'
//! ```

use crate::utils::{
    error::{CliError, CliResult, StableErrorCode},
    grep_pattern::GrepMatcher,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExprToken {
    Operand(usize),
    And,
    Or,
    Not,
    LParen,
    RParen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Expr {
    Operand(usize),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}

fn expr_usage_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message).with_stable_code(StableErrorCode::CliInvalidArguments)
}

/// Parse an ordered token slice into a Git-compatible boolean expression tree.
pub(crate) fn parse_expression(tokens: &[ExprToken]) -> CliResult<Expr> {
    let mut pos = 0;
    let expr = parse_or(tokens, &mut pos)?;
    if pos < tokens.len() {
        return match tokens[pos] {
            ExprToken::RParen => Err(expr_usage_error("incomplete pattern expression group: )")),
            ExprToken::And => Err(expr_usage_error("--and not preceded by pattern expression")),
            _ => Err(expr_usage_error(
                "unexpected trailing token in pattern expression",
            )),
        };
    }
    Ok(expr)
}

fn skip_ors(tokens: &[ExprToken], pos: &mut usize) {
    while matches!(tokens.get(*pos), Some(ExprToken::Or)) {
        *pos += 1;
    }
}

fn parse_or(tokens: &[ExprToken], pos: &mut usize) -> CliResult<Expr> {
    skip_ors(tokens, pos);
    let left = parse_and(tokens, pos)?;
    skip_ors(tokens, pos);
    match tokens.get(*pos).copied() {
        Some(ExprToken::Operand(_) | ExprToken::LParen | ExprToken::Not) => {
            let right = parse_or(tokens, pos)?;
            Ok(Expr::Or(Box::new(left), Box::new(right)))
        }
        Some(ExprToken::And) => {
            // Only reachable when an explicit `--or` separated `left` and `--and`.
            Err(expr_usage_error("--and not preceded by pattern expression"))
        }
        _ => Ok(left),
    }
}

fn parse_and(tokens: &[ExprToken], pos: &mut usize) -> CliResult<Expr> {
    let left = parse_not(tokens, pos)?;
    if matches!(tokens.get(*pos), Some(ExprToken::And)) {
        *pos += 1;
        match tokens.get(*pos).copied() {
            Some(ExprToken::Operand(_) | ExprToken::LParen | ExprToken::Not) => {
                let right = parse_and(tokens, pos)?;
                Ok(Expr::And(Box::new(left), Box::new(right)))
            }
            _ => Err(expr_usage_error("--and not followed by pattern expression")),
        }
    } else {
        Ok(left)
    }
}

fn parse_not(tokens: &[ExprToken], pos: &mut usize) -> CliResult<Expr> {
    if matches!(tokens.get(*pos), Some(ExprToken::Not)) {
        *pos += 1;
        match tokens.get(*pos).copied() {
            None => Err(expr_usage_error("--not not followed by pattern expression")),
            Some(ExprToken::Operand(_) | ExprToken::LParen | ExprToken::Not) => {
                let inner = parse_not(tokens, pos)?;
                Ok(Expr::Not(Box::new(inner)))
            }
            Some(ExprToken::And | ExprToken::Or | ExprToken::RParen) => {
                Err(expr_usage_error("--not followed by non pattern expression"))
            }
        }
    } else {
        parse_atom(tokens, pos)
    }
}

fn parse_atom(tokens: &[ExprToken], pos: &mut usize) -> CliResult<Expr> {
    match tokens.get(*pos).copied() {
        Some(ExprToken::Operand(index)) => {
            *pos += 1;
            Ok(Expr::Operand(index))
        }
        Some(ExprToken::LParen) => {
            *pos += 1;
            if matches!(tokens.get(*pos), Some(ExprToken::RParen)) {
                return Err(expr_usage_error("incomplete pattern expression group: )"));
            }
            if tokens.get(*pos).is_none() {
                return Err(expr_usage_error("unmatched ( for expression group"));
            }
            let inner = parse_or(tokens, pos)?;
            if !matches!(tokens.get(*pos), Some(ExprToken::RParen)) {
                return Err(expr_usage_error("unmatched ( for expression group"));
            }
            *pos += 1;
            Ok(inner)
        }
        Some(ExprToken::And) => Err(expr_usage_error("--and not preceded by pattern expression")),
        Some(ExprToken::RParen) => Err(expr_usage_error("incomplete pattern expression group: )")),
        Some(ExprToken::Not) => Err(expr_usage_error("--not not followed by pattern expression")),
        Some(ExprToken::Or) | None => {
            Err(expr_usage_error("at least one search pattern is required"))
        }
    }
}

/// Collect `--all-match` requirements along the right spine of the top-level
/// right-associative OR tree (ADR-GP-04).
pub(crate) fn collect_all_match_requirements(expr: &Expr) -> Vec<&Expr> {
    let mut reqs = Vec::new();
    let mut current = expr;
    while let Expr::Or(left, right) = current {
        reqs.push(left.as_ref());
        current = right.as_ref();
    }
    reqs.push(current);
    reqs
}

/// Result of evaluating a boolean pattern expression against a line (ADR-GP-05).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ExprEvalResult {
    pub matched: bool,
    /// 0-based leftmost match start among atoms under an even number of `--not`s.
    pub col: Option<usize>,
    /// 0-based leftmost match start among atoms under an odd number of `--not`s.
    pub icol: Option<usize>,
}

fn min_opt(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Evaluate `expr` against a single line. When `collect_columns` is true
/// (`--column`), AND/OR do not short-circuit and both positive (`col`, even
/// `--not` depth) and inverted (`icol`, odd `--not` depth) leftmost match
/// offsets are computed per ADR-GP-05.
pub(crate) fn eval_expression_with_columns(
    expr: &Expr,
    matchers: &[GrepMatcher],
    line: &str,
    collect_columns: bool,
) -> CliResult<ExprEvalResult> {
    match expr {
        Expr::Operand(index) => match matchers.get(*index) {
            Some(matcher) if collect_columns => match matcher.find(line)? {
                Some((start, _)) => Ok(ExprEvalResult {
                    matched: true,
                    col: Some(start),
                    icol: None,
                }),
                None => Ok(ExprEvalResult::default()),
            },
            Some(matcher) => Ok(ExprEvalResult {
                matched: matcher.is_match(line)?,
                col: None,
                icol: None,
            }),
            None => Ok(ExprEvalResult::default()),
        },
        Expr::Not(inner) => {
            let inner_res = eval_expression_with_columns(inner, matchers, line, collect_columns)?;
            Ok(ExprEvalResult {
                matched: !inner_res.matched,
                col: inner_res.icol,
                icol: inner_res.col,
            })
        }
        Expr::And(left, right) => {
            let left_res = eval_expression_with_columns(left, matchers, line, collect_columns)?;
            if !collect_columns && !left_res.matched {
                return Ok(ExprEvalResult::default());
            }
            let right_res = eval_expression_with_columns(right, matchers, line, collect_columns)?;
            Ok(ExprEvalResult {
                matched: left_res.matched && right_res.matched,
                col: min_opt(left_res.col, right_res.col),
                icol: min_opt(left_res.icol, right_res.icol),
            })
        }
        Expr::Or(left, right) => {
            let left_res = eval_expression_with_columns(left, matchers, line, collect_columns)?;
            if !collect_columns && left_res.matched {
                return Ok(ExprEvalResult {
                    matched: true,
                    col: None,
                    icol: None,
                });
            }
            let right_res = eval_expression_with_columns(right, matchers, line, collect_columns)?;
            Ok(ExprEvalResult {
                matched: left_res.matched || right_res.matched,
                col: min_opt(left_res.col, right_res.col),
                icol: min_opt(left_res.icol, right_res.icol),
            })
        }
    }
}

/// Evaluate `expr` against a single line with short-circuiting AND/OR.
pub(crate) fn eval_expression(
    expr: &Expr,
    matchers: &[GrepMatcher],
    line: &str,
) -> CliResult<bool> {
    Ok(eval_expression_with_columns(expr, matchers, line, false)?.matched)
}
