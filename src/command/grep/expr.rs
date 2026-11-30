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

/// Evaluate `expr` against a single line with short-circuiting AND/OR.
pub(crate) fn eval_expression(
    expr: &Expr,
    matchers: &[GrepMatcher],
    line: &str,
) -> CliResult<bool> {
    Ok(match expr {
        Expr::Operand(index) => match matchers.get(*index) {
            Some(matcher) => matcher.is_match(line)?,
            None => false,
        },
        Expr::Not(inner) => !eval_expression(inner, matchers, line)?,
        Expr::And(left, right) => {
            eval_expression(left, matchers, line)? && eval_expression(right, matchers, line)?
        }
        Expr::Or(left, right) => {
            eval_expression(left, matchers, line)? || eval_expression(right, matchers, line)?
        }
    })
}
