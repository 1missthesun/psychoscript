//! Where a lowered source's positions differ from the source it was lowered from.
//!
//! A host that rewrites a program's text before compiling it (`psychoscript-std`'s module lowering) keeps every line
//! of the source where it was, so a position's line is right as compiled, but a replacement longer or shorter than
//! what it replaces moves the columns after it on its line, and code the host adds in a prologue has no position in
//! the source at all. A [`PositionMap`] records both once, when the text is rewritten, and every position the run
//! reports (a diagnostic's location, a `stack` line, a host call's location) is turned back through it into the line
//! and column of the text as written.

use std::ops::Range;

/// The replacements a lowered source was made with, and where the code it added stands for, for reporting its
/// positions in the source as written. Built with [`PositionMap::new`] and handed to the compiler with
/// [`CompileOptions::positions`](crate::CompileOptions::positions).
#[derive(Clone, Debug, Default)]
pub struct PositionMap {
    /// Replacements that move columns, in source order.
    shifts: Box<[Shift]>,
    /// Added code reported at another position of the lowered text, in order.
    anchors: Box<[Anchor]>,
    /// Whether lowering changed any text (including equal-width replacements that leave columns unshifted).
    /// Used only at compile time to avoid showing lowered code in a parse-error excerpt; never serialized.
    rewritten: bool,
}

impl PartialEq for PositionMap {
    fn eq(&self, other: &Self) -> bool {
        self.shifts == other.shifts && self.anchors == other.anchors
    }
}

impl Eq for PositionMap {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shift {
    /// The replacement's byte range in the lowered text.
    start: u32,
    end: u32,
    /// The 1-based line of the lowered text it ends on.
    end_line: u32,
    /// How many UTF-16 units further right its end line's columns after it are than they were written.
    delta: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Anchor {
    /// The added code's byte range in the lowered text.
    start: u32,
    end: u32,
    /// The byte offset in the lowered text it is reported at.
    to: u32,
}

/// Whether `offset` falls inside any anchor of a sorted, non-overlapping slice (`start <= offset < end`).
#[inline]
fn in_any_anchor(anchors: &[Anchor], offset: u32) -> bool {
    let i = anchors.partition_point(|b| b.end <= offset);
    anchors.get(i).is_some_and(|b| b.start <= offset)
}

impl PositionMap {
    /// The map of `lowered`, made by replacing, for each of `edits`, the written text `original` with what `lowered`
    /// holds at `range`, and by adding, for each of `anchors`, the code at `range` that is reported where `to` is
    /// (both byte offsets into `lowered`). Edits are in source order, don't overlap, and keep the number of newlines
    /// they replace; only those that change a line's length are kept. Anchors are in order and don't overlap, and
    /// `to` is outside every anchor. Invalid, out-of-order, overlapping, or out-of-range entries are ignored so the
    /// resulting map always satisfies the serialization invariants.
    pub fn new<'s>(
        lowered: &str,
        edits: impl IntoIterator<Item = (Range<u32>, &'s str)>,
        anchors: impl IntoIterator<Item = (Range<u32>, u32)>,
    ) -> Self {
        let tail = |text: &str| -> i64 {
            let last = text.rfind('\n').map_or(0, |i| i + 1);
            text[last..].encode_utf16().count() as i64
        };
        let mut shifts = Vec::new();
        let mut rewritten = false;
        let (mut line, mut scanned) = (1u32, 0usize);
        for (range, original) in edits {
            let (start, end) = (range.start as usize, range.end as usize);
            if start < scanned || start > end {
                continue;
            }
            let (Some(before), Some(replaced)) =
                (lowered.get(scanned..end), lowered.get(start..end))
            else {
                continue;
            };
            if replaced != original {
                rewritten = true;
            }
            line = line.saturating_add(before.matches('\n').count() as u32);
            scanned = end;
            let delta = tail(replaced) - tail(original);
            if delta != 0 {
                shifts.push(Shift {
                    start: range.start,
                    end: range.end,
                    end_line: line,
                    delta: delta.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                });
            }
        }
        let max_offset = u32::try_from(lowered.len()).unwrap_or(u32::MAX);
        let mut valid_anchors = Vec::new();
        let mut previous_end = 0u32;
        for (range, to) in anchors {
            if range.start >= range.end
                || range.start < previous_end
                || range.end > max_offset
                || to > max_offset
            {
                continue;
            }
            previous_end = range.end;
            valid_anchors.push(Anchor {
                start: range.start,
                end: range.end,
                to,
            });
        }
        // Drop any anchor whose target lands inside an anchor; because the kept anchors are a
        // subsequence of `valid_anchors`, no surviving anchor can point into another either.
        let anchors: Box<[Anchor]> = valid_anchors
            .iter()
            .copied()
            .filter(|a| !in_any_anchor(&valid_anchors, a.to))
            .collect();
        let rewritten = rewritten || !shifts.is_empty() || !anchors.is_empty();
        Self {
            shifts: shifts.into(),
            anchors,
            rewritten,
        }
    }

    /// Whether the map changes no position.
    pub fn is_empty(&self) -> bool {
        self.shifts.is_empty() && self.anchors.is_empty()
    }

    /// Whether the map came from lowered text (including equal-width edits that leave columns unshifted).
    pub(crate) fn has_rewrites(&self) -> bool {
        self.rewritten || !self.is_empty()
    }

    /// Heap bytes owned by the shift and anchor slices (for `mem_stats`).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.shifts
            .len()
            .saturating_mul(std::mem::size_of::<Shift>())
            .saturating_add(
                self.anchors
                    .len()
                    .saturating_mul(std::mem::size_of::<Anchor>()),
            )
    }

    /// Whether every shift and anchor offset fits within a source of `source_len` bytes.
    pub(crate) fn fits_source(&self, source_len: usize) -> bool {
        self.shifts.iter().all(|s| s.end as usize <= source_len)
            && self
                .anchors
                .iter()
                .all(|a| a.end as usize <= source_len && a.to as usize <= source_len)
    }

    /// The 1-based line and UTF-16 column, as written, of byte `offset` of the lowered `code`. A position inside a
    /// replacement is its start's, the start of the text it replaced; one inside added code is its anchor's.
    pub(crate) fn line_col(&self, code: &str, offset: u32) -> (u32, u32) {
        let mut at = offset;
        let anchored = self.anchors.partition_point(|a| a.end <= at);
        let from_anchor = if let Some(a) = self.anchors.get(anchored)
            && a.start <= at
        {
            at = a.to;
            true
        } else {
            false
        };
        let before = if from_anchor {
            // An anchor targeting the start of a zero-length shift (an erased declaration)
            // reports at that start rather than shifting past the erased span.
            self.shifts.partition_point(|s| s.end <= at && s.start < at)
        } else {
            self.shifts.partition_point(|s| s.end <= at)
        };
        if let Some(s) = self.shifts.get(before)
            && s.start <= at
        {
            at = s.start;
        }
        let (line, column) = crate::run::line_col(code, at);
        let moved: i64 = self.shifts[..before]
            .iter()
            .rev()
            .take_while(|s| s.end_line == line)
            .fold(0i64, |acc, s| acc.saturating_add(s.delta as i64));
        (
            line,
            (column as i64)
                .saturating_sub(moved)
                .clamp(1, u32::MAX as i64) as u32,
        )
    }

    /// The map as plain numbers, for a snapshot or module bytes: `[start, end, end_line, delta]` per replacement and
    /// `[start, end, to]` per anchor.
    pub(crate) fn to_parts(&self) -> (Vec<[i64; 4]>, Vec<[i64; 3]>) {
        (
            self.shifts
                .iter()
                .map(|s| {
                    [
                        s.start as i64,
                        s.end as i64,
                        s.end_line as i64,
                        s.delta as i64,
                    ]
                })
                .collect(),
            self.anchors
                .iter()
                .map(|a| [a.start as i64, a.end as i64, a.to as i64])
                .collect(),
        )
    }

    /// [`to_parts`](Self::to_parts) read back: `None` unless every entry is in range and in order, and the map
    /// changes a position.
    pub(crate) fn from_parts(shifts: &[[i64; 4]], anchors: &[[i64; 3]]) -> Option<Self> {
        let offset = |n: i64| u32::try_from(n).ok();
        let mut read_shifts = Vec::with_capacity(shifts.len());
        let mut previous_end = 0u32;
        let mut previous_line = 1u32;
        for &[start, end, end_line, delta] in shifts {
            let (start, end, end_line) = (offset(start)?, offset(end)?, offset(end_line)?);
            let delta = i32::try_from(delta).ok()?;
            if start > end || start < previous_end || end_line < previous_line || delta == 0 {
                return None;
            }
            previous_end = end;
            previous_line = end_line;
            read_shifts.push(Shift {
                start,
                end,
                end_line,
                delta,
            });
        }
        let mut read_anchors = Vec::with_capacity(anchors.len());
        let mut previous_end = 0u32;
        for &[start, end, to] in anchors {
            let (start, end, to) = (offset(start)?, offset(end)?, offset(to)?);
            if start >= end || start < previous_end {
                return None;
            }
            previous_end = end;
            read_anchors.push(Anchor { start, end, to });
        }
        if read_anchors
            .iter()
            .any(|a| in_any_anchor(&read_anchors, a.to))
        {
            return None;
        }
        let rewritten = !read_shifts.is_empty() || !read_anchors.is_empty();
        let map = Self {
            shifts: read_shifts.into(),
            anchors: read_anchors.into(),
            rewritten,
        };
        (!map.is_empty()).then_some(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: [(Range<u32>, u32); 0] = [];

    #[test]
    fn columns_after_a_replacement_are_those_written() {
        // Written: `x = a(1) + null.x`.
        let lowered = "x = (0,ns.a)(1) + null.x";
        let map = PositionMap::new(lowered, [(4..12, "a")], NONE);
        // `null` is at 12 as written.
        assert_eq!(
            map.line_col(lowered, lowered.find("null").unwrap() as u32),
            (1, 12)
        );
        // Inside the replacement: the start of what it replaced.
        assert_eq!(map.line_col(lowered, 7), (1, 5));
        // Before it, and on another line, nothing moves.
        assert_eq!(map.line_col(lowered, 0), (1, 1));
        let two = "x = (0,ns.a)(1)\nnull.x";
        let map = PositionMap::new(two, [(4..12, "a")], NONE);
        assert_eq!(map.line_col(two, two.find("null").unwrap() as u32), (2, 1));
    }

    #[test]
    fn a_replacement_over_lines_moves_only_its_last_line() {
        // An erased declaration over two lines keeps only its newline; what follows it is at its written column.
        let written = "import {\n  a } from 'm'; null.x";
        let lowered = "\n; null.x";
        let erased_end = written.find("; null").unwrap();
        let map = PositionMap::new(lowered, [(0..1, &written[..erased_end])], NONE);
        assert_eq!(
            map.line_col(lowered, lowered.find("null").unwrap() as u32),
            (2, 17)
        );
    }

    #[test]
    fn added_code_is_reported_at_its_anchor() {
        // A prologue line loads what a declaration on the second line imports; the declaration is blanked, after a
        // replacement on its line.
        let lowered = "load('m');\nx = (0,ns.a)(1);             ";
        let declaration = lowered.rfind(' ').unwrap() as u32 - 12;
        let map = PositionMap::new(lowered, [(15..23, "a")], [(0..10, declaration)]);
        // Written: `x = a(1); import 'm'` on the line after the prologue, the declaration at 10.
        assert_eq!(map.line_col(lowered, 5), (2, 10));
        assert_eq!(map.line_col(lowered, declaration), (2, 10));
    }

    #[test]
    fn parts_round_trip_and_bad_parts_are_refused() {
        let lowered = "load('m');\nx = (0,ns.a)(1) + (0,ns.b)()";
        let map = PositionMap::new(lowered, [(15..23, "a"), (29..37, "b")], [(0..10, 11)]);
        let (shifts, anchors) = map.to_parts();
        assert_eq!(PositionMap::from_parts(&shifts, &anchors), Some(map));
        assert_eq!(PositionMap::from_parts(&[[5, 4, 1, 1]], &[]), None);
        assert_eq!(
            PositionMap::from_parts(&[[0, 4, 1, 1], [2, 6, 1, 1]], &[]),
            None
        );
        assert_eq!(PositionMap::from_parts(&[[0, 4, 0, 1]], &[]), None);
        // Decreasing end_line across shifts is refused.
        assert_eq!(
            PositionMap::from_parts(&[[0, 4, 2, 1], [5, 8, 1, 1]], &[]),
            None
        );
        assert_eq!(PositionMap::from_parts(&[], &[[0, 10, 5]]), None);
        assert_eq!(PositionMap::from_parts(&[], &[[4, 4, 11]]), None);
        assert_eq!(PositionMap::from_parts(&[], &[]), None);
    }

    #[test]
    fn huge_negative_shift_clamps_to_u32_max_instead_of_wrapping() {
        // Three shifts summing to -3 * 2^30 - 1 would wrap (column - moved) as u32 past 2^32.
        let map = PositionMap::from_parts(
            &[
                [0, 0, 1, i64::from(i32::MIN)],
                [0, 0, 1, i64::from(i32::MIN)],
                [0, 0, 1, -1],
            ],
            &[],
        )
        .expect("valid shifts");
        let (line, col) = map.line_col("x", 0);
        assert_eq!(line, 1);
        assert_eq!(col, u32::MAX);
    }

    #[test]
    fn from_parts_25k_anchors_is_n_log_n() {
        let n = 25_000i64;
        let base = n * 2;
        let anchors: Vec<[i64; 3]> = (0..n).map(|i| [i * 2, i * 2 + 1, base + i]).collect();
        let start = std::time::Instant::now();
        let map = PositionMap::from_parts(&[], &anchors).expect("valid 25k anchors");
        let elapsed = start.elapsed();
        assert_eq!(map.anchors.len(), n as usize);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "25k anchors took {elapsed:?}, expected O(N log N)"
        );
        // And an anchor pointing into another anchor is still rejected.
        let mut bad = anchors;
        bad[24_999][2] = 0;
        assert_eq!(PositionMap::from_parts(&[], &bad), None);
    }

    #[test]
    fn new_ignores_invalid_edits_and_anchors_so_round_trip_always_succeeds() {
        let lowered = "load('m');\nx = (0,ns.a)(1) + null.x";
        let map = PositionMap::new(
            lowered,
            [
                (15..23, "a"),
                // Overlapping edit (starts before previous end 23) — ignored.
                (20..26, "bb"),
                // Inverted edit — ignored.
                (Range { start: 26, end: 24 }, "c"),
                // Out-of-bounds edit — ignored.
                (25..999, "d"),
            ],
            [
                // Empty anchor — ignored.
                (0..0, 11),
                // Valid anchor.
                (0..10, 11),
                // Overlapping anchor — ignored.
                (5..12, 13),
                // Target out of bounds — ignored.
                (11..14, 999),
                // Target inside another anchor — ignored.
                (11..14, 5),
            ],
        );
        assert!(!map.is_empty());
        assert!(map.fits_source(lowered.len()));
        let (shifts, anchors) = map.to_parts();
        assert_eq!(PositionMap::from_parts(&shifts, &anchors), Some(map));
    }

    #[test]
    fn zero_length_shift_anchor_reports_at_start_not_past_erased_span() {
        // Written line 2: `import 'a';null.x` (`import 'a';` at col 1..12, `null` at col 12).
        // Lowered: `load('a');\nnull.x` where `import 'a';` was erased to "" at 11..11.
        let lowered = "load('a');\nnull.x";
        let map = PositionMap::new(lowered, [(11..11, "import 'a';")], [(0..10, 11)]);
        // Anchor pointing at the erased declaration's start reports col 1, NOT col 12.
        assert_eq!(map.line_col(lowered, 5), (2, 1));
        // Code directly at byte 11 (after the erased declaration) reports col 12 (`null`).
        assert_eq!(map.line_col(lowered, 11), (2, 12));

        // Also with an earlier replacement on the same line:
        // Written line 2: `x = a(1); import 'm';null.x`
        //   `x = a(1); ` is cols 1..11, `import 'm';` starts at col 11, `null` at col 22.
        // Lowered: `load('m');\nx = (0,ns.a)(1); null.x`
        //   `a` (1) -> `(0,ns.a)` (8) at 15..23 (+7); `import 'm';` (11) -> "" at 28..28 (-11).
        let lowered2 = "load('m');\nx = (0,ns.a)(1); null.x";
        let at_erased = lowered2.find("null").unwrap() as u32;
        let map2 = PositionMap::new(
            lowered2,
            [(15..23, "a"), (at_erased..at_erased, "import 'm';")],
            [(0..10, at_erased)],
        );
        assert_eq!(map2.line_col(lowered2, 5), (2, 11));
        assert_eq!(map2.line_col(lowered2, at_erased), (2, 22));
    }
}
