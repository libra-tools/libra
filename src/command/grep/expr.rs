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

/// Maximum total tokens allowed in a single boolean pattern expression.
pub(crate) const MAX_EXPR_TOKENS: usize = 4096;

/// Maximum nesting depth of parentheses and `--not` operators.
pub(crate) const MAX_EXPR_DEPTH: usize = 64;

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

impl Drop for Expr {
    fn drop(&mut self) {
        fn detach(node: &mut Expr, stack: &mut Vec<Expr>) {
            match node {
                Expr::Operand(_) => {}
                Expr::Not(inner) => {
                    stack.push(std::mem::replace(&mut **inner, Expr::Operand(0)));
                }
                Expr::And(left, right) | Expr::Or(left, right) => {
                    stack.push(std::mem::replace(&mut **right, Expr::Operand(0)));
                    stack.push(std::mem::replace(&mut **left, Expr::Operand(0)));
                }
            }
        }
        let mut stack: Vec<Expr> = Vec::new();
        detach(self, &mut stack);
        while let Some(mut node) = stack.pop() {
            detach(&mut node, &mut stack);
        }
    }
}

fn expr_usage_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
}

/// Parse an ordered token slice into a Git-compatible boolean expression tree.
pub(crate) fn parse_expression(tokens: &[ExprToken]) -> CliResult<Expr> {
    if tokens.len() > MAX_EXPR_TOKENS {
        return Err(expr_usage_error(format!(
            "pattern expression exceeds maximum token limit ({MAX_EXPR_TOKENS})"
        )));
    }
    let mut pos = 0;
    let expr = parse_or(tokens, &mut pos, 0)?;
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

fn parse_or(tokens: &[ExprToken], pos: &mut usize, depth: usize) -> CliResult<Expr> {
    let mut terms: Vec<Expr> = Vec::new();
    loop {
        skip_ors(tokens, pos);
        terms.push(parse_and(tokens, pos, depth)?);
        skip_ors(tokens, pos);
        match tokens.get(*pos).copied() {
            Some(ExprToken::Operand(_) | ExprToken::LParen | ExprToken::Not) => continue,
            Some(ExprToken::And) => {
                // Only reachable when an explicit `--or` separated `left` and `--and`.
                return Err(expr_usage_error("--and not preceded by pattern expression"));
            }
            _ => break,
        }
    }
    // Right-associative fold: `[a, b, c]` -> `Or(a, Or(b, c))`.
    terms
        .into_iter()
        .rev()
        .reduce(|right, left| Expr::Or(Box::new(left), Box::new(right)))
        .ok_or_else(|| expr_usage_error("at least one search pattern is required"))
}

fn parse_and(tokens: &[ExprToken], pos: &mut usize, depth: usize) -> CliResult<Expr> {
    let mut terms: Vec<Expr> = vec![parse_not(tokens, pos, depth)?];
    while matches!(tokens.get(*pos), Some(ExprToken::And)) {
        *pos += 1;
        match tokens.get(*pos).copied() {
            Some(ExprToken::Operand(_) | ExprToken::LParen | ExprToken::Not) => {
                terms.push(parse_not(tokens, pos, depth)?);
            }
            _ => return Err(expr_usage_error("--and not followed by pattern expression")),
        }
    }
    // Right-associative fold: `[a, b, c]` -> `And(a, And(b, c))`.
    terms
        .into_iter()
        .rev()
        .reduce(|right, left| Expr::And(Box::new(left), Box::new(right)))
        .ok_or_else(|| expr_usage_error("at least one search pattern is required"))
}

fn parse_not(tokens: &[ExprToken], pos: &mut usize, depth: usize) -> CliResult<Expr> {
    let mut not_count = 0usize;
    while matches!(tokens.get(*pos), Some(ExprToken::Not)) {
        not_count += 1;
        if depth + not_count > MAX_EXPR_DEPTH {
            return Err(expr_usage_error(format!(
                "pattern expression nesting exceeds maximum depth ({MAX_EXPR_DEPTH})"
            )));
        }
        *pos += 1;
        match tokens.get(*pos).copied() {
            None => return Err(expr_usage_error("--not not followed by pattern expression")),
            Some(ExprToken::Operand(_) | ExprToken::LParen | ExprToken::Not) => {}
            Some(ExprToken::And | ExprToken::Or | ExprToken::RParen) => {
                return Err(expr_usage_error("--not followed by non pattern expression"));
            }
        }
    }
    let mut expr = parse_atom(tokens, pos, depth + not_count)?;
    for _ in 0..not_count {
        expr = Expr::Not(Box::new(expr));
    }
    Ok(expr)
}

fn parse_atom(tokens: &[ExprToken], pos: &mut usize, depth: usize) -> CliResult<Expr> {
    match tokens.get(*pos).copied() {
        Some(ExprToken::Operand(index)) => {
            *pos += 1;
            Ok(Expr::Operand(index))
        }
        Some(ExprToken::LParen) => {
            if depth + 1 > MAX_EXPR_DEPTH {
                return Err(expr_usage_error(format!(
                    "pattern expression nesting exceeds maximum depth ({MAX_EXPR_DEPTH})"
                )));
            }
            *pos += 1;
            if matches!(tokens.get(*pos), Some(ExprToken::RParen)) {
                return Err(expr_usage_error("incomplete pattern expression group: )"));
            }
            if tokens.get(*pos).is_none() {
                return Err(expr_usage_error("unmatched ( for expression group"));
            }
            let inner = parse_or(tokens, pos, depth + 1)?;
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
        Expr::Not(_) => {
            let mut invert = false;
            let mut current = expr;
            while let Expr::Not(inner) = current {
                invert = !invert;
                current = inner.as_ref();
            }
            let inner_res = eval_expression_with_columns(current, matchers, line, collect_columns)?;
            if invert {
                Ok(ExprEvalResult {
                    matched: !inner_res.matched,
                    col: inner_res.icol,
                    icol: inner_res.col,
                })
            } else {
                Ok(inner_res)
            }
        }
        Expr::And(_, _) => {
            let mut matched = true;
            let mut col = None;
            let mut icol = None;
            let mut current = expr;
            loop {
                match current {
                    Expr::And(left, right) => {
                        let left_res =
                            eval_expression_with_columns(left, matchers, line, collect_columns)?;
                        matched = matched && left_res.matched;
                        col = min_opt(col, left_res.col);
                        icol = min_opt(icol, left_res.icol);
                        if !collect_columns && !matched {
                            return Ok(ExprEvalResult::default());
                        }
                        current = right.as_ref();
                    }
                    tail => {
                        let tail_res =
                            eval_expression_with_columns(tail, matchers, line, collect_columns)?;
                        return Ok(ExprEvalResult {
                            matched: matched && tail_res.matched,
                            col: min_opt(col, tail_res.col),
                            icol: min_opt(icol, tail_res.icol),
                        });
                    }
                }
            }
        }
        Expr::Or(_, _) => {
            let mut matched = false;
            let mut col = None;
            let mut icol = None;
            let mut current = expr;
            loop {
                match current {
                    Expr::Or(left, right) => {
                        let left_res =
                            eval_expression_with_columns(left, matchers, line, collect_columns)?;
                        matched = matched || left_res.matched;
                        col = min_opt(col, left_res.col);
                        icol = min_opt(icol, left_res.icol);
                        if !collect_columns && matched {
                            return Ok(ExprEvalResult {
                                matched: true,
                                col: None,
                                icol: None,
                            });
                        }
                        current = right.as_ref();
                    }
                    tail => {
                        let tail_res =
                            eval_expression_with_columns(tail, matchers, line, collect_columns)?;
                        return Ok(ExprEvalResult {
                            matched: matched || tail_res.matched,
                            col: min_opt(col, tail_res.col),
                            icol: min_opt(icol, tail_res.icol),
                        });
                    }
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expr_syntax_errors_use_git_exit_code_128() {
        let cases: &[(&[ExprToken], &str)] = &[
            (
                &[ExprToken::And, ExprToken::Operand(0)],
                "--and not preceded by pattern expression",
            ),
            (
                &[ExprToken::Operand(0), ExprToken::And],
                "--and not followed by pattern expression",
            ),
            (
                &[ExprToken::Operand(0), ExprToken::Or, ExprToken::And],
                "--and not preceded by pattern expression",
            ),
            (
                &[ExprToken::Not],
                "--not not followed by pattern expression",
            ),
            (
                &[ExprToken::Not, ExprToken::And, ExprToken::Operand(0)],
                "--not followed by non pattern expression",
            ),
            (
                &[ExprToken::LParen, ExprToken::Operand(0)],
                "unmatched ( for expression group",
            ),
            (
                &[ExprToken::Operand(0), ExprToken::RParen],
                "incomplete pattern expression group: )",
            ),
        ];
        for (tokens, expected_msg) in cases {
            let err = parse_expression(tokens).expect_err("invalid expression must error");
            assert_eq!(
                err.exit_code(),
                128,
                "expected exit 128 for {tokens:?}, got {:?}",
                err.exit_code()
            );
            assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
            assert_eq!(err.message(), *expected_msg);
        }
    }
}
