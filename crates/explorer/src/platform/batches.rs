//! CreateProcessW counts UTF-16 units including the terminating NUL.
use std::ops::Range;

const LIMIT: usize = 32767;

/// Validate the entire selection before launching any batch. Reserve a
/// separator, quotes and a doubled trailing backslash for each path.
/// Windows filesystem names cannot contain quotes.
pub(super) fn batches(
    exe_units: usize,
    flags: &str,
    path_units: impl Iterator<Item = usize>,
) -> Option<Vec<Range<usize>>> {
    // Quoted executable, space, ASCII flags, NUL.
    let fixed = exe_units + flags.len() + 4;
    let mut used = fixed;
    let mut batch = 0..0;
    let mut ranges = Vec::new();
    for units in path_units {
        let cost = units + 4;
        if fixed + cost > LIMIT {
            return None;
        }
        if used + cost > LIMIT {
            let next = batch.end;
            ranges.push(batch);
            batch = next..next;
            used = fixed;
        }
        used += cost;
        batch.end += 1;
    }
    if !batch.is_empty() {
        ranges.push(batch);
    }
    Some(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_selection_keeps_every_argument_in_order() {
        let flags = "--keep-archive --extract-here";
        let paths: Vec<_> = (0..2000)
            .map(|i| {
                format!(r"C:\Games\空 & {} {i}.zip", "🦀".repeat(80))
                    .encode_utf16()
                    .count()
            })
            .collect();
        let ranges = batches(90, flags, paths.iter().copied()).unwrap();
        assert!(ranges.len() > 1);
        for range in &ranges {
            let units: usize = paths[range.clone()].iter().map(|n| n + 4).sum();
            assert!(90 + flags.len() + 4 + units <= LIMIT);
        }
        assert!(ranges.into_iter().flatten().eq(0..paths.len()));
    }

    #[test]
    fn a_single_oversized_argument_refuses_the_whole_selection() {
        let max = LIMIT - 90 - "--test".len() - 8;
        assert_eq!(
            batches(90, "--test", [max, 1].into_iter()),
            Some(vec![0..1, 1..2])
        );
        assert!(batches(90, "--test", [1, max + 1].into_iter()).is_none());
    }
}
