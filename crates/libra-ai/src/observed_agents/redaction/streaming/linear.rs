//! A Unicode counter validator for fixed-count prefixes and one greedy tail.
//! No expanded NFA is built for repeated Unicode classes.

use std::{io, sync::Arc};

use regex::bytes::Regex;
use regex_syntax::hir::{Class, Hir, HirKind};

use super::{
    CONTEXT, MAX_TOKEN_BYTES, MAX_WIDTH, class_width, compile, one_class, single_byte_class,
};

#[derive(Debug, Clone)]
enum Step {
    Literal(Box<[u8]>),
    Class { class: Class, count: u32 },
}

pub(super) struct Plan {
    pub head: String,
    pub width: usize,
    prefix: Vec<Step>,
    tail: Class,
    minimum: u32,
    assertions: String,
}

#[derive(Debug)]
pub(super) struct Validator {
    prefix: Vec<Step>,
    tail: Class,
    minimum: u32,
    assertions: Regex,
}

pub(super) enum Progress {
    NeedMore,
    Done(Option<usize>),
}

pub(super) struct Candidate {
    validator: Arc<Validator>,
    start: usize,
    position: usize,
    step: usize,
    count: u32,
    latest: Option<usize>,
}

fn prefix_steps(hir: &Hir, steps: &mut Vec<Step>) -> Option<()> {
    match hir.kind() {
        HirKind::Empty => {}
        HirKind::Literal(literal) => steps.push(Step::Literal(literal.0.clone())),
        HirKind::Class(class) => steps.push(Step::Class {
            class: class.clone(),
            count: 1,
        }),
        HirKind::Capture(capture) => prefix_steps(&capture.sub, steps)?,
        HirKind::Concat(parts) => {
            for part in parts {
                prefix_steps(part, steps)?;
            }
        }
        HirKind::Repetition(repetition) if repetition.max == Some(repetition.min) => {
            if repetition.min > 0 {
                steps.push(Step::Class {
                    class: one_class(&repetition.sub)?,
                    count: repetition.min,
                });
            }
        }
        _ => return None,
    }
    Some(())
}

pub(super) fn plan(hir: &Hir) -> Option<Plan> {
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let begin = parts
        .iter()
        .position(|part| !matches!(part.kind(), HirKind::Look(_) | HirKind::Empty))?;
    let tail_index = parts
        .iter()
        .rposition(|part| !matches!(part.kind(), HirKind::Look(_) | HirKind::Empty))?;
    if begin >= tail_index {
        return None;
    }
    let HirKind::Repetition(repetition) = parts[tail_index].kind() else {
        return None;
    };
    if repetition.max.is_some() || !repetition.greedy || repetition.min == 0 {
        return None;
    }
    let tail = one_class(&repetition.sub)?;
    // ASCII tails already have a small NFA and a faster byte-run validator.
    if single_byte_class(&repetition.sub).is_some() {
        return None;
    }
    let prefix_hir = Hir::concat(parts[begin..tail_index].to_vec());
    let maximum = prefix_hir.properties().maximum_len()?;
    if maximum > MAX_WIDTH
        || prefix_hir.properties().minimum_len()? == 0
        || maximum.checked_add(repetition.min as usize)? > MAX_TOKEN_BYTES
    {
        return None;
    }
    let mut prefix = Vec::new();
    prefix_steps(&prefix_hir, &mut prefix)?;
    let first = match prefix.first()? {
        Step::Literal(bytes) => Hir::literal(bytes.clone()),
        Step::Class { class, .. } => Hir::class(class.clone()),
    };
    let mut head = parts[..begin].to_vec();
    head.push(first);
    let head = Hir::concat(head);
    Some(Plan {
        width: head.properties().maximum_len()?,
        head: head.to_string(),
        prefix,
        tail,
        minimum: repetition.min,
        assertions: Hir::concat(parts[tail_index + 1..].to_vec()).to_string(),
    })
}

impl Plan {
    pub fn compile(self, id: &str) -> io::Result<Arc<Validator>> {
        Ok(Arc::new(Validator {
            prefix: self.prefix,
            tail: self.tail,
            minimum: self.minimum,
            assertions: compile(&self.assertions, id)?,
        }))
    }
}

impl Validator {
    pub fn candidate(self: &Arc<Self>, start: usize) -> Candidate {
        Candidate {
            validator: self.clone(),
            start,
            position: start,
            step: 0,
            count: 0,
            latest: None,
        }
    }
}

impl Candidate {
    fn check_budget(&self) -> io::Result<()> {
        if self.position - self.start > MAX_TOKEN_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "streaming Unicode token exceeds 16384 bytes; no completion issued",
            ));
        }
        Ok(())
    }

    pub fn advance(&mut self, bytes: &[u8], eof: bool) -> io::Result<Progress> {
        while let Some(step) = self.validator.prefix.get(self.step) {
            match step {
                Step::Literal(literal) => {
                    if !eof && bytes.len() - self.position < literal.len() + CONTEXT {
                        return Ok(Progress::NeedMore);
                    }
                    if !bytes[self.position..].starts_with(literal) {
                        return Ok(Progress::Done(None));
                    }
                    self.position += literal.len();
                    self.step += 1;
                }
                Step::Class { class, count } => {
                    while self.count < *count {
                        if !eof && bytes.len() - self.position < CONTEXT {
                            return Ok(Progress::NeedMore);
                        }
                        let Some(width) = class_width(class, &bytes[self.position..]) else {
                            return Ok(Progress::Done(None));
                        };
                        self.position += width;
                        self.count += 1;
                        self.check_budget()?;
                    }
                    self.step += 1;
                    self.count = 0;
                }
            }
            self.check_budget()?;
        }
        loop {
            if !eof && bytes.len() - self.position < CONTEXT {
                return Ok(Progress::NeedMore);
            }
            if self.count >= self.validator.minimum {
                // Search only the constant-size right context. An unanchored
                // boundary search over the whole remaining run per character
                // would be quadratic. Retain the most recent legal endpoint
                // so trailing '-' and Unicode boundaries preserve greediness.
                let right = self.position.saturating_add(CONTEXT).min(bytes.len());
                if self
                    .validator
                    .assertions
                    .find_at(&bytes[..right], self.position)
                    .is_some_and(|hit| hit.start() == self.position)
                {
                    self.latest = Some(self.position);
                }
            }
            let Some(width) = class_width(&self.validator.tail, &bytes[self.position..]) else {
                return Ok(Progress::Done(self.latest));
            };
            self.position += width;
            self.count = self
                .count
                .checked_add(1)
                .ok_or_else(|| io::Error::other("streaming Unicode character counter overflow"))?;
            self.check_budget()?;
        }
    }
}
