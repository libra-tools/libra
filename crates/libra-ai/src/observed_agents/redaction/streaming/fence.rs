//! Closing-fence validation for the exact shared built-in private-key rules.
//!
//! PEM headers end at a class delimiter. JSON values end at an unescaped
//! quote; their escape-aware rule cannot consume following records. Changed
//! patterns are not inferred safe merely because they contain BEGIN/END text.

use std::{io, sync::Arc};

use regex::bytes::Regex;
use regex_syntax::hir::{Class, Hir, HirKind};

use super::{CONTEXT, MAX_TOKEN_BYTES, class_width, compile, one_class};

#[derive(Clone, Copy, Debug)]
enum Family {
    Pem,
    Json,
}

#[derive(Debug)]
enum Gate {
    Literal(Box<[u8]>),
    Space(Class),
}

pub(super) struct Plan {
    pub head: String,
    pub width: usize,
    family: Family,
    gate: Vec<Gate>,
    header: Option<Class>,
    private_marker: Box<[u8]>,
    prefix: String,
    suffix: String,
}

#[derive(Debug)]
pub(super) struct Validator {
    family: Family,
    gate: Vec<Gate>,
    header: Option<Class>,
    private_marker: Box<[u8]>,
    prefix: Regex,
    full: Regex,
    suffix: Regex,
}

pub(super) enum Progress {
    NeedMore,
    Done(Option<usize>),
}

pub(super) struct Candidate {
    validator: Arc<Validator>,
    start: usize,
    position: usize,
    gate: usize,
    header_done: bool,
    suffix_start: usize,
    escaped: bool,
    private_marker_seen: bool,
}

pub(super) fn plan(pattern: &str, hir: &Hir) -> Option<Plan> {
    let family = super::super::DEFAULT_RULE_PATTERNS
        .iter()
        .find_map(|&(id, source)| {
            if source != pattern {
                return None;
            }
            match id {
                "private-key-pem" => Some(Family::Pem),
                "google-service-account-private-key" => Some(Family::Json),
                _ => None,
            }
        })?;
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let marker = parts.iter().position(|part| {
        matches!(part.kind(), HirKind::Literal(literal)
        if literal.0.ends_with(b"PRIVATE KEY-----"))
    })?;
    let HirKind::Literal(private_marker) = parts[marker].kind() else {
        return None;
    };
    let body = marker + 1;
    let HirKind::Literal(head) = parts.first()?.kind() else {
        return None;
    };
    let header_index = body.checked_sub(2)?;
    let HirKind::Repetition(header) = parts[header_index].kind() else {
        return None;
    };
    let mut gate = Vec::new();
    for part in &parts[1..header_index] {
        match part.kind() {
            HirKind::Literal(literal) => gate.push(Gate::Literal(literal.0.clone())),
            HirKind::Repetition(rep) if rep.min == 0 && rep.max.is_none() && rep.greedy => {
                gate.push(Gate::Space(one_class(&rep.sub)?))
            }
            _ => return None,
        }
    }
    Some(Plan {
        head: parts[0].to_string(),
        width: head.0.len(),
        family,
        gate,
        header: match family {
            Family::Pem => Some(one_class(&header.sub)?),
            Family::Json => None,
        },
        private_marker: private_marker.0.clone(),
        prefix: Hir::concat(parts[..body].to_vec()).to_string(),
        suffix: Hir::concat(parts[body..].to_vec()).to_string(),
    })
}

impl Plan {
    pub fn compile(self, pattern: &str, id: &str) -> io::Result<Arc<Validator>> {
        Ok(Arc::new(Validator {
            family: self.family,
            gate: self.gate,
            header: self.header,
            private_marker: self.private_marker,
            prefix: compile(&self.prefix, id)?,
            full: compile(pattern, id)?,
            suffix: compile(&self.suffix, id)?,
        }))
    }
}

impl Validator {
    pub fn candidate(self: &Arc<Self>, start: usize, head_end: usize) -> Candidate {
        Candidate {
            validator: self.clone(),
            start,
            position: head_end,
            gate: 0,
            header_done: false,
            suffix_start: 0,
            escaped: false,
            private_marker_seen: false,
        }
    }
}

impl Candidate {
    fn check_budget(&self, end: usize) -> io::Result<()> {
        if end - self.start > MAX_TOKEN_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "streaming private key exceeds 16384 bytes; no completion issued",
            ));
        }
        Ok(())
    }

    pub fn advance(&mut self, bytes: &[u8], eof: bool) -> io::Result<Progress> {
        while let Some(gate) = self.validator.gate.get(self.gate) {
            match gate {
                Gate::Literal(literal) => {
                    if !eof && bytes.len() - self.position < literal.len() {
                        return Ok(Progress::NeedMore);
                    }
                    if !bytes[self.position..].starts_with(literal) {
                        return Ok(Progress::Done(None));
                    }
                    self.position += literal.len();
                    self.gate += 1;
                }
                Gate::Space(class) => loop {
                    if !eof && bytes.len() - self.position < CONTEXT {
                        return Ok(Progress::NeedMore);
                    }
                    let Some(width) = class_width(class, &bytes[self.position..]) else {
                        self.gate += 1;
                        break;
                    };
                    self.position += width;
                    self.check_budget(self.position)?;
                },
            }
            self.check_budget(self.position)?;
        }
        if matches!(self.validator.family, Family::Json) {
            return self.advance_json(bytes, eof);
        }
        if !self.header_done {
            loop {
                if !eof && bytes.len() - self.position < CONTEXT {
                    return Ok(Progress::NeedMore);
                }
                let header = self
                    .validator
                    .header
                    .as_ref()
                    .ok_or_else(|| io::Error::other("missing PEM header plan"))?;
                let Some(width) = class_width(header, &bytes[self.position..]) else {
                    break;
                };
                self.position += width;
                self.check_budget(self.position)?;
            }
            let prefix_end = match self.validator.family {
                Family::Pem => {
                    if !eof && bytes.len() - self.position < 5 {
                        return Ok(Progress::NeedMore);
                    }
                    self.position.saturating_add(5).min(bytes.len())
                }
                Family::Json => self.position,
            };
            let Some(prefix) = self
                .validator
                .prefix
                .find_at(&bytes[..prefix_end], self.start)
                .filter(|hit| hit.start() == self.start)
            else {
                return Ok(Progress::Done(None));
            };
            self.suffix_start = prefix.end();
            self.header_done = true;
            if matches!(self.validator.family, Family::Pem) {
                self.position = prefix_end;
            }
        }
        while self.position < bytes.len() {
            self.position += 1;
            self.check_budget(self.position)?;
            let terminal = match self.validator.family {
                Family::Pem => bytes[..self.position].ends_with(b"-----"),
                Family::Json => bytes[self.position - 1] == b'"',
            };
            if terminal
                && let Some(hit) = self
                    .validator
                    .suffix
                    .find_at(&bytes[..self.position], self.suffix_start)
                    .filter(|hit| hit.start() == self.suffix_start)
            {
                return Ok(Progress::Done(Some(hit.end())));
            }
        }
        if eof {
            if let Some(hit) = self
                .validator
                .full
                .find_at(bytes, self.start)
                .filter(|hit| hit.start() == self.start)
            {
                return Ok(Progress::Done(Some(hit.end())));
            }
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "streaming private key is not closed; no completion issued",
            ))
        } else {
            Ok(Progress::NeedMore)
        }
    }

    fn advance_json(&mut self, bytes: &[u8], eof: bool) -> io::Result<Progress> {
        while self.position < bytes.len() {
            let byte = bytes[self.position];
            self.position += 1;
            self.check_budget(self.position)?;
            self.private_marker_seen |=
                bytes[..self.position].ends_with(&self.validator.private_marker);
            if self.escaped {
                self.escaped = false;
                continue;
            }
            if byte == b'\\' {
                self.escaped = true;
                continue;
            }
            if byte == b'"' {
                if let Some(hit) = self
                    .validator
                    .full
                    .find_at(&bytes[..self.position], self.start)
                    .filter(|hit| hit.start() == self.start && hit.end() == self.position)
                {
                    return Ok(Progress::Done(Some(hit.end())));
                }
                if self.private_marker_seen {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "streaming JSON private key is not closed within its string; no completion issued",
                    ));
                }
                return Ok(Progress::Done(None));
            }
        }
        if eof && self.private_marker_seen {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "streaming JSON private key is not closed; no completion issued",
            ))
        } else if eof {
            Ok(Progress::Done(None))
        } else {
            Ok(Progress::NeedMore)
        }
    }
}
