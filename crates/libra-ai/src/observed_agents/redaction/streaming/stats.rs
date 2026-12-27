//! One shared sample budget, with original rule priority preserved.

use std::io;

use super::{MAX_REDACTION_MATCH_SAMPLES, RedactionMatch, RedactionReport};

pub(super) struct Stats {
    pub input_bytes: usize,
    pub stages: Vec<RedactionReport>,
    samples: usize,
    last_sampled_stage: Option<usize>,
    #[cfg(test)]
    pub bypassed: Vec<usize>,
}

impl Stats {
    pub fn new(rules: usize) -> Self {
        Self {
            input_bytes: 0,
            stages: vec![RedactionReport::default(); rules],
            samples: 0,
            last_sampled_stage: None,
            #[cfg(test)]
            bypassed: vec![0; rules],
        }
    }

    // A later stage cannot displace any earlier sample. While the caller
    // holds the stats lock this stays true for the entire run of matches.
    pub fn samples_full_for(&self, index: usize) -> bool {
        self.samples == MAX_REDACTION_MATCH_SAMPLES
            && self.last_sampled_stage.is_some_and(|last| last <= index)
    }

    pub fn record_unsampled(&mut self, index: usize, count: usize, bytes: usize) -> io::Result<()> {
        debug_assert!(self.samples_full_for(index));
        let report = self
            .stages
            .get_mut(index)
            .ok_or_else(|| io::Error::other("stream rule statistics are missing"))?;
        report.bytes_redacted = report
            .bytes_redacted
            .checked_add(bytes)
            .ok_or_else(|| io::Error::other("stream redaction byte counter overflow"))?;
        report.dropped_matches = report.dropped_matches.saturating_add(count);
        Ok(())
    }

    pub fn record(&mut self, index: usize, id: &str, start: usize, end: usize) -> io::Result<()> {
        let width = end
            .checked_sub(start)
            .ok_or_else(|| io::Error::other("invalid stream match span"))?;
        let report = self
            .stages
            .get_mut(index)
            .ok_or_else(|| io::Error::other("stream rule statistics are missing"))?;
        report.bytes_redacted = report
            .bytes_redacted
            .checked_add(width)
            .ok_or_else(|| io::Error::other("stream redaction byte counter overflow"))?;
        let keep = if self.samples < MAX_REDACTION_MATCH_SAMPLES {
            true
        } else if self.last_sampled_stage.is_some_and(|last| last > index) {
            self.evict_last()?;
            true
        } else {
            false
        };
        let report = self
            .stages
            .get_mut(index)
            .ok_or_else(|| io::Error::other("stream rule statistics are missing"))?;
        if keep {
            report.matches.push(RedactionMatch {
                rule_id: id.to_string(),
                start,
                end,
            });
            self.samples += 1;
            self.last_sampled_stage = Some(
                self.last_sampled_stage
                    .map_or(index, |last| last.max(index)),
            );
        } else {
            report.dropped_matches = report.dropped_matches.saturating_add(1);
        }
        Ok(())
    }

    fn evict_last(&mut self) -> io::Result<()> {
        let last = self
            .last_sampled_stage
            .ok_or_else(|| io::Error::other("stream sample priority is unavailable"))?;
        let report = self
            .stages
            .get_mut(last)
            .ok_or_else(|| io::Error::other("stream sample stage is unavailable"))?;
        report
            .matches
            .pop()
            .ok_or_else(|| io::Error::other("stream sample priority is empty"))?;
        report.dropped_matches = report.dropped_matches.saturating_add(1);
        self.samples -= 1;
        if report.matches.is_empty() {
            // Release the former stage's capacity as well as its strings.
            // Otherwise 50 successive priority changes retain 50 old arrays.
            report.matches = Vec::new();
            self.last_sampled_stage = self
                .stages
                .iter()
                .rposition(|stage| !stage.matches.is_empty());
        } else if report.matches.capacity() > report.matches.len() * 2 {
            report.matches.shrink_to_fit();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_rules_evict_later_samples_without_retaining_their_arrays() {
        let mut stats = Stats::new(50);
        for index in (0..50).rev() {
            let id = format!("rule{index}");
            for hit in 0..600 {
                stats.record(index, &id, hit * 3, hit * 3 + 3).unwrap();
                assert!(
                    stats
                        .stages
                        .iter()
                        .map(|stage| stage.matches.len())
                        .sum::<usize>()
                        <= MAX_REDACTION_MATCH_SAMPLES
                );
            }
        }
        assert_eq!(stats.stages[0].matches.len(), MAX_REDACTION_MATCH_SAMPLES);
        for (hit, sample) in stats.stages[0].matches.iter().enumerate() {
            assert_eq!(sample.rule_id, "rule0");
            assert_eq!((sample.start, sample.end), (hit * 3, hit * 3 + 3));
        }
        assert!(
            stats.stages[1..]
                .iter()
                .all(|stage| stage.matches.capacity() == 0)
        );
        assert!(
            stats
                .stages
                .iter()
                .all(|stage| stage.match_count() == 600 && stage.bytes_redacted == 1800)
        );
        assert_eq!(
            stats
                .stages
                .iter()
                .map(|stage| stage.dropped_matches)
                .sum::<usize>(),
            30_000 - MAX_REDACTION_MATCH_SAMPLES
        );
    }
}
