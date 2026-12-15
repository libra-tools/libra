//! Git-compatible version string comparison (`versioncmp` / glibc `strverscmp`).
//!
//! Implements the exact state machine from Git's `versioncmp.c` (without
//! `versionsort.suffix` / `versionsort.prereleaseSuffix`, see `DEFER-TG-02`).
//! Single-pass linear scan over both byte slices with zero heap allocation.

use std::cmp::Ordering;

/// Compare two strings using Git's `versioncmp` (glibc `strverscmp`) state
/// machine.
///
/// Key differences from naive numeric sorting:
/// - Leading zeros enter a fractional state (`S_Z`/`S_F`), so e.g.
///   `v1.001 < v1.01 < v1.010 < v1.09 < v1.0 < v1.1 < v1.9 < v1.10`.
/// - Non-zero digit runs compare by length first, then lexicographically.
pub(crate) fn git_versioncmp(a: &str, b: &str) -> Ordering {
    const S_N: usize = 0;
    const S_I: usize = 3;
    const S_F: usize = 6;
    const S_Z: usize = 9;

    const CMP: i8 = 2;
    const LEN: i8 = 3;

    // Symbol class: 0 = non-digit (x), 1 = [1-9] (d), 2 = '0' (0).
    const NEXT_STATE: [usize; 12] = [
        // state   x    d    0
        /* S_N */ S_N, S_I, S_Z, //
        /* S_I */ S_N, S_I, S_I, //
        /* S_F */ S_N, S_F, S_F, //
        /* S_Z */ S_N, S_F, S_Z,
    ];

    const RESULT_TYPE: [i8; 36] = [
        // state   x/x  x/d  x/0  d/x  d/d  d/0  0/x  0/d  0/0
        /* S_N */ CMP, CMP,
        CMP, CMP, LEN, CMP, CMP, CMP, CMP, //
        /* S_I */ CMP, -1, -1, 1, LEN, LEN, 1, LEN, LEN, //
        /* S_F */ CMP, CMP, CMP, CMP, CMP, CMP, CMP, CMP, CMP, //
        /* S_Z */ CMP, 1, 1, -1, CMP, CMP, -1, CMP, CMP,
    ];

    #[inline]
    fn char_class(c: u8) -> usize {
        usize::from(c == b'0') + usize::from(c.is_ascii_digit())
    }

    let b1 = a.as_bytes();
    let b2 = b.as_bytes();
    if b1 == b2 {
        return Ordering::Equal;
    }

    let mut i = 0usize;
    let mut c1 = b1.first().copied().unwrap_or(0);
    let mut c2 = b2.first().copied().unwrap_or(0);
    let mut state = S_N + char_class(c1);

    while c1 == c2 {
        if i >= b1.len() && i >= b2.len() {
            return Ordering::Equal;
        }
        state = NEXT_STATE[state];
        i += 1;
        c1 = b1.get(i).copied().unwrap_or(0);
        c2 = b2.get(i).copied().unwrap_or(0);
        state += char_class(c1);
    }

    match RESULT_TYPE[state * 3 + char_class(c2)] {
        CMP => c1.cmp(&c2),
        LEN => {
            let mut j = i + 1;
            loop {
                let d1 = b1.get(j).is_some_and(u8::is_ascii_digit);
                let d2 = b2.get(j).is_some_and(u8::is_ascii_digit);
                if !d1 {
                    return if d2 { Ordering::Less } else { c1.cmp(&c2) };
                }
                if !d2 {
                    return Ordering::Greater;
                }
                j += 1;
            }
        }
        other if other < 0 => Ordering::Less,
        _ => Ordering::Greater,
    }
}

#[cfg(test)]
mod tests {
    use super::git_versioncmp;

    #[test]
    fn matches_git_versioncmp_vectors() {
        let mut names = vec![
            "v1.10", "v1.0a", "v1.09", "v1.0", "v1.1", "v1.001", "v1.0.0", "v1.010", "v1.9",
            "v1.0-rc1", "v1.01",
        ];
        names.sort_by(|a, b| git_versioncmp(a, b));
        assert_eq!(
            names,
            vec![
                "v1.001", "v1.01", "v1.010", "v1.09", "v1.0", "v1.0-rc1", "v1.0.0", "v1.0a",
                "v1.1", "v1.9", "v1.10",
            ]
        );
    }
}
