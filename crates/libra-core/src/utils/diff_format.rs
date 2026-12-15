//! Canonical unified-diff hunk header formatting (ADR-LG-04).
//!
//! Git prints a hunk range as `start` when the length is 1, `start,0` for an
//! empty side, and `start,length` otherwise. Before this module the patch
//! writers hard-coded `start,length`, so single-line hunks and empty sides
//! differed from Git (and `format-patch` output could not be applied by Git
//! byte-for-byte). Every patch output surface must call this one helper.

/// Format one side of a hunk header (`start` is the 1-based first line, or the
/// anchor line for an empty side; `count` is the number of lines).
pub fn format_hunk_span(start: usize, count: usize) -> String {
    match count {
        1 => start.to_string(),
        0 => format!("{start},0"),
        _ => format!("{start},{count}"),
    }
}

/// Format a complete `@@ -old +new @@` header (without a section heading).
pub fn format_hunk_header(
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
) -> String {
    format!(
        "@@ -{} +{} @@",
        format_hunk_span(old_start, old_count),
        format_hunk_span(new_start, new_count)
    )
}

/// One changed file's input to a `--dirstat` distribution. `raw_diff` is the
/// unified patch (used by the default byte-damage metric), `binary` carries the
/// `(old_size, new_size)` byte counts when the file is binary.
pub struct DirstatEntry<'a> {
    pub name: &'a str,
    pub insertions: usize,
    pub deletions: usize,
    pub raw_diff: &'a str,
    pub binary: Option<(u64, u64)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirstatMode {
    /// Git's default: byte damage (removed + added bytes).
    Changes,
    /// `lines`: added + deleted line counts (binary bytes / 64).
    Lines,
    /// `files`: each changed file contributes 1.
    Files,
}

/// Parse `--dirstat` parameters the way Git does: `changes`/`lines`/`files`,
/// `cumulative`/`noncumulative`, and a percentage cut-off (permille precision,
/// truncated after the first decimal digit). Returns the mode, cumulative flag,
/// and permille threshold.
fn parse_dirstat_params(param: &str) -> Result<(DirstatMode, bool, u64), String> {
    let mut mode = DirstatMode::Changes;
    let mut cumulative = false;
    let mut threshold: u64 = 30; // 3% default
    for part in param.split(',').filter(|part| !part.is_empty()) {
        match part {
            "changes" => mode = DirstatMode::Changes,
            "lines" => mode = DirstatMode::Lines,
            "files" => mode = DirstatMode::Files,
            "noncumulative" => cumulative = false,
            "cumulative" => cumulative = true,
            other if other.starts_with(|c: char| c.is_ascii_digit()) => {
                let int_end = other
                    .bytes()
                    .position(|b| !b.is_ascii_digit())
                    .unwrap_or(other.len());
                let integer = &other[..int_end];
                let mut permille: u64 = integer
                    .parse::<u64>()
                    .ok()
                    .and_then(|v| v.checked_mul(10))
                    .ok_or_else(|| format!("invalid --dirstat parameter '{other}'"))?;
                let tail = &other[int_end..];
                if !tail.is_empty() {
                    let Some(frac) = tail.strip_prefix('.') else {
                        return Err(format!("invalid --dirstat parameter '{other}'"));
                    };
                    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(format!("invalid --dirstat parameter '{other}'"));
                    }
                    if let Some(digit) = frac.chars().next().and_then(|c| c.to_digit(10)) {
                        permille = permille
                            .checked_add(u64::from(digit))
                            .ok_or_else(|| format!("invalid --dirstat parameter '{other}'"))?;
                    }
                }
                threshold = permille;
            }
            other => return Err(format!("unknown --dirstat parameter '{other}'")),
        }
    }
    Ok((mode, cumulative, threshold))
}

/// Hash one text line into Git's 64-byte/LF-delimited spanhash multiset
/// (`diffcore-delta.c::hash_chars`), ignoring `\r` in CRLF sequences.
fn hash_line_spans(bytes: &[u8], counts: &mut std::collections::HashMap<u32, u64>) {
    const HASHBASE: u32 = 107_927;
    let mut n: u32 = 0;
    let mut accum1: u32 = 0;
    let mut accum2: u32 = 0;
    for (idx, &byte) in bytes.iter().enumerate() {
        if byte == b'\r' && bytes.get(idx + 1) == Some(&b'\n') {
            continue;
        }
        let old_1 = accum1;
        accum1 = (accum1 << 7) ^ (accum2 >> 25);
        accum2 = (accum2 << 7) ^ (old_1 >> 25);
        accum1 = accum1.wrapping_add(u32::from(byte));
        n += 1;
        if n < 64 && byte != b'\n' {
            continue;
        }
        let hashval = accum1.wrapping_add(accum2.wrapping_mul(0x61)) % HASHBASE;
        *counts.entry(hashval).or_insert(0) += u64::from(n);
        n = 0;
        accum1 = 0;
        accum2 = 0;
    }
    if n > 0 {
        let hashval = accum1.wrapping_add(accum2.wrapping_mul(0x61)) % HASHBASE;
        *counts.entry(hashval).or_insert(0) += u64::from(n);
    }
}

/// Byte damage matching Git's `show_dirstat` + `diffcore_count_changes`:
/// because `hash_chars` resets at every `\n`, unchanged lines cancel out
/// identically across both sides, so hashing only `-` and `+` hunk lines into
/// spanhash multisets yields the exact same `(src_size - copied) + added`
/// damage — in particular, purely rearranged lines cancel to 0 (then clamped
/// to 1 when the file content changed, matching `t4047-diff-dirstat.sh`).
fn patch_byte_damage(raw_diff: &str) -> u64 {
    let mut src_spans: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    let mut dst_spans: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    let mut in_hunk = false;
    let mut line_buf = Vec::new();
    let mut lines = raw_diff.lines().peekable();
    while let Some(line) = lines.next() {
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        let (target, rest) = if let Some(rest) = line.strip_prefix('-') {
            (&mut src_spans, rest)
        } else if let Some(rest) = line.strip_prefix('+') {
            (&mut dst_spans, rest)
        } else {
            continue;
        };
        let has_newline = !matches!(lines.peek(), Some(next) if next.starts_with("\\ No newline"));
        line_buf.clear();
        line_buf.extend_from_slice(rest.as_bytes());
        if has_newline {
            line_buf.push(b'\n');
        }
        hash_line_spans(&line_buf, target);
    }
    let mut damage = 0u64;
    for (&hashval, &src_cnt) in &src_spans {
        let dst_cnt = dst_spans.get(&hashval).copied().unwrap_or(0);
        damage += src_cnt.abs_diff(dst_cnt);
    }
    for (&hashval, &dst_cnt) in &dst_spans {
        if !src_spans.contains_key(&hashval) {
            damage += dst_cnt;
        }
    }
    damage
}

fn is_exact_rename_without_hunks(raw_diff: &str) -> bool {
    raw_diff.contains("similarity index 100%")
        && !raw_diff.contains("\n@@ ")
        && !raw_diff.starts_with("@@ ")
        && !raw_diff.contains("Binary files ")
        && !raw_diff.contains("GIT binary patch")
}

struct DirstatFile<'a> {
    name: &'a str,
    changed: u64,
}

/// Recursive distribution gather, mirroring Git: a directory is printed only
/// when it is not the top level and does not funnel everything through a single
/// subdirectory; `cumulative` keeps child counts in the parent total.
fn gather_dirstat(
    files: &[DirstatFile<'_>],
    cursor: &mut usize,
    changed_total: u64,
    base: &str,
    cumulative: bool,
    threshold: u64,
    out: &mut Vec<String>,
) -> u64 {
    let mut sum = 0u64;
    let mut sources = 0u32;
    while *cursor < files.len() {
        let name = files[*cursor].name;
        if !name.starts_with(base) {
            break;
        }
        let rest = &name[base.len()..];
        if let Some(slash) = rest.find('/') {
            let new_base = &name[..base.len() + slash + 1];
            let changes = gather_dirstat(
                files,
                cursor,
                changed_total,
                new_base,
                cumulative,
                threshold,
                out,
            );
            sources += 1;
            sum += changes;
        } else {
            sum += files[*cursor].changed;
            *cursor += 1;
            sources += 2;
        }
    }
    if !base.is_empty() && sources != 1 && sum > 0 {
        let permille = ((u128::from(sum) * 1000) / u128::from(changed_total)) as u64;
        if permille >= threshold {
            out.push(format!(
                "{:4}.{:01}% {}",
                permille / 10,
                permille % 10,
                base
            ));
            if !cumulative {
                return 0;
            }
        }
    }
    sum
}

/// Render a `--dirstat` block for `entries`, sorted by path.
pub fn format_dirstat(entries: &[DirstatEntry<'_>], param: &str) -> Result<String, String> {
    let tagged: Vec<(DirstatEntry<'_>, bool)> = entries
        .iter()
        .map(|entry| {
            let unchanged = is_exact_rename_without_hunks(entry.raw_diff);
            (
                DirstatEntry {
                    name: entry.name,
                    insertions: entry.insertions,
                    deletions: entry.deletions,
                    raw_diff: entry.raw_diff,
                    binary: entry.binary,
                },
                unchanged,
            )
        })
        .collect();
    format_dirstat_with_unchanged(&tagged, param)
}

/// Render a `--dirstat` block where each entry carries Git's
/// `one->oid_valid && two->oid_valid && oideq(&one->oid, &two->oid)` flag
/// (`diff.c:3390`). Entries whose pre-/post-image OIDs are both valid and equal
/// (e.g. exact renames or tree-to-tree mode-only changes) contribute 0 damage;
/// entries whose sides may differ (including live worktree mode-only changes)
/// clamp 0-byte damage to 1 in `changes` mode, matching Git `diff.c:3440`.
pub fn format_dirstat_with_unchanged(
    entries: &[(DirstatEntry<'_>, bool)],
    param: &str,
) -> Result<String, String> {
    let (mode, cumulative, threshold) = parse_dirstat_params(param)?;

    let mut files: Vec<DirstatFile<'_>> = entries
        .iter()
        .map(|(entry, unchanged_oid)| {
            let changed = if *unchanged_oid {
                0
            } else if let Some((old, new)) = entry.binary {
                match mode {
                    DirstatMode::Changes => old.saturating_add(new).max(1),
                    DirstatMode::Lines => old.saturating_add(new).div_ceil(64),
                    DirstatMode::Files => 1,
                }
            } else {
                match mode {
                    DirstatMode::Changes => patch_byte_damage(entry.raw_diff).max(1),
                    DirstatMode::Lines => (entry.insertions + entry.deletions) as u64,
                    DirstatMode::Files => 1,
                }
            };
            DirstatFile {
                name: entry.name,
                changed,
            }
        })
        .collect();
    files.sort_by(|a, b| a.name.cmp(b.name));

    let changed_total: u64 = files.iter().map(|file| file.changed).sum();
    if changed_total == 0 {
        return Ok(String::new());
    }

    let mut out = Vec::new();
    let mut cursor = 0usize;
    gather_dirstat(
        &files,
        &mut cursor,
        changed_total,
        "",
        cumulative,
        threshold,
        &mut out,
    );
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_spans_match_git() {
        // New one-line file: `@@ -0,0 +1 @@`.
        assert_eq!(format_hunk_header(0, 0, 1, 1), "@@ -0,0 +1 @@");
        // New three-line file: `@@ -0,0 +1,3 @@`.
        assert_eq!(format_hunk_header(0, 0, 1, 3), "@@ -0,0 +1,3 @@");
        // Single-line modification: `@@ -1 +1 @@`.
        assert_eq!(format_hunk_header(1, 1, 1, 1), "@@ -1 +1 @@");
        // Two lines to one: `@@ -1,2 +1 @@`.
        assert_eq!(format_hunk_header(1, 2, 1, 1), "@@ -1,2 +1 @@");
        // Pure insertion after old line 5: `@@ -5,0 +6 @@`.
        assert_eq!(format_hunk_header(5, 0, 6, 1), "@@ -5,0 +6 @@");
        // Emptied file: `@@ -1,5 +0,0 @@`.
        assert_eq!(format_hunk_header(1, 5, 0, 0), "@@ -1,5 +0,0 @@");
    }
}

#[cfg(test)]
mod dirstat_tests {
    use super::*;

    #[test]
    fn dirstat_changes_uses_byte_damage() {
        let entries = [
            DirstatEntry {
                name: "dir1/sub/x",
                insertions: 3,
                deletions: 0,
                raw_diff: "@@ -1,3 +1,6 @@\n a\n b\n c\n+d\n+e\n+f\n",
                binary: None,
            },
            DirstatEntry {
                name: "dir1/new.txt",
                insertions: 2,
                deletions: 1,
                raw_diff: "@@ -1 +1,2 @@\n-old\n+a\n+b\n",
                binary: None,
            },
            DirstatEntry {
                name: "dir2/z",
                insertions: 1,
                deletions: 0,
                raw_diff: "@@ -2,0 +3 @@\n+c\n",
                binary: None,
            },
        ];
        let out = format_dirstat(&entries, "").unwrap();
        assert_eq!(out, "  37.5% dir1/sub/\n  50.0% dir1/\n  12.5% dir2/");
    }

    #[test]
    fn dirstat_files_and_cumulative_modes() {
        let entries = [
            DirstatEntry {
                name: "dir1/sub/x",
                insertions: 3,
                deletions: 0,
                raw_diff: "",
                binary: None,
            },
            DirstatEntry {
                name: "dir1/sub/y",
                insertions: 3,
                deletions: 0,
                raw_diff: "",
                binary: None,
            },
            DirstatEntry {
                name: "dir1/new.txt",
                insertions: 2,
                deletions: 1,
                raw_diff: "",
                binary: None,
            },
            DirstatEntry {
                name: "dir2/z",
                insertions: 1,
                deletions: 0,
                raw_diff: "",
                binary: None,
            },
        ];
        assert_eq!(
            format_dirstat(&entries, "files,0").unwrap(),
            "  50.0% dir1/sub/\n  25.0% dir1/\n  25.0% dir2/"
        );
        assert_eq!(
            format_dirstat(&entries, "files,cumulative").unwrap(),
            "  50.0% dir1/sub/\n  75.0% dir1/\n  25.0% dir2/"
        );
    }

    #[test]
    fn dirstat_rejects_bad_parameters() {
        assert!(format_dirstat(&[], "bogus").is_err());
        assert!(format_dirstat(&[], "=20").is_err());
        assert!(format_dirstat(&[], "10abc").is_err());
        assert!(format_dirstat(&[], "10.").is_err());
    }

    #[test]
    fn dirstat_rearranged_lines_clamp_to_one_and_low_children_roll_up() {
        let mut big = String::from("@@ -1,48 +1,48 @@\n");
        for _ in 0..48 {
            big.push_str("-old-line\n+new-line\n");
        }
        let mut small = String::from("@@ -1,2 +1,2 @@\n");
        for _ in 0..2 {
            small.push_str("-old-line\n+new-line\n");
        }
        let entries = [
            DirstatEntry {
                name: "a/b/x.txt",
                insertions: 48,
                deletions: 48,
                raw_diff: &big,
                binary: None,
            },
            DirstatEntry {
                name: "a/c/y.txt",
                insertions: 2,
                deletions: 2,
                raw_diff: &small,
                binary: None,
            },
            DirstatEntry {
                name: "a/d/z.txt",
                insertions: 2,
                deletions: 2,
                raw_diff: &small,
                binary: None,
            },
            DirstatEntry {
                name: "e/w.txt",
                insertions: 48,
                deletions: 48,
                raw_diff: &big,
                binary: None,
            },
        ];
        assert_eq!(
            format_dirstat(&entries, "").unwrap(),
            "  48.0% a/b/\n   4.0% a/\n  48.0% e/"
        );
        assert_eq!(
            format_dirstat(&entries, "cumulative").unwrap(),
            "  48.0% a/b/\n  52.0% a/\n  48.0% e/"
        );

        // Pure line swap has 0 spanhash damage -> clamped to 1 byte (matching Git t4047).
        let rearranged = [
            DirstatEntry {
                name: "rearranged/text",
                insertions: 1,
                deletions: 1,
                raw_diff: "@@ -1,2 +1,2 @@\n-same line\n other\n+same line\n",
                binary: None,
            },
            DirstatEntry {
                name: "added/text",
                insertions: 1,
                deletions: 0,
                raw_diff: "@@ -0,0 +1 @@\n+0123456789012345678901234567890123456789\n",
                binary: None,
            },
        ];
        // rearranged = 1 byte (2.3% < 3%), added = 41 bytes (97.6%).
        assert_eq!(format_dirstat(&rearranged, "").unwrap(), "  97.6% added/");
    }

    #[test]
    fn dirstat_binary_lines_and_unchanged_renames() {
        let entries = [
            DirstatEntry {
                name: "bin/a.bin",
                insertions: 0,
                deletions: 0,
                raw_diff: "diff --git a/bin/a.bin b/bin/a.bin\nBinary files a/bin/a.bin and b/bin/a.bin differ\n",
                binary: Some((64, 128)),
            },
            DirstatEntry {
                name: "txt/b.txt",
                insertions: 3,
                deletions: 0,
                raw_diff: "@@ -0,0 +1,3 @@\n+a\n+b\n+c\n",
                binary: None,
            },
            DirstatEntry {
                name: "exact/c.txt",
                insertions: 0,
                deletions: 0,
                raw_diff: "diff --git a/old/c.txt b/exact/c.txt\nsimilarity index 100%\nrename from old/c.txt\nrename to exact/c.txt\n",
                binary: None,
            },
        ];
        // bin: (64+128)/64 = 3 lines; txt: 3 lines; exact rename: 0.
        assert_eq!(
            format_dirstat(&entries, "lines,0").unwrap(),
            "  50.0% bin/\n  50.0% txt/"
        );
        // `files` mode also ignores unchanged exact renames.
        assert_eq!(
            format_dirstat(&entries, "files,0").unwrap(),
            "  50.0% bin/\n  50.0% txt/"
        );
    }
}
