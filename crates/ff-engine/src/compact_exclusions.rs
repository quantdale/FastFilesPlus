//! Applies the indexing rules to a published [`CompactSearchIndex`].
//!
//! The index holds every stored entry, whatever the rules say, so editing a rule does not make
//! it stale. A folder's subtree is one contiguous range of records, which turns a set of path
//! rules into a few ranges a search has to leave out.

use std::ops::Range;

use ff_indexstore::compact_index::CompactSearchIndex;
use ff_indexstore::identity::VolumeRowId;
use ff_protocol::settings::VolumeSetting;
use ff_protocol::windows_path::windows_path_equal;

/// The records of `index` a search must not return, as ascending ranges that do not overlap.
///
/// These are the entries without a path, which the read plane never returns either, and what the
/// rules exclude. That part gives the same answer as `is_path_included` on the path of every record: the longest
/// matching rule decides, and of two rules for one path the later one.
pub(crate) fn excluded_records<'a>(
    index: &CompactSearchIndex,
    setting_of: impl Fn(VolumeRowId) -> Option<&'a VolumeSetting>,
) -> Vec<Range<u32>> {
    let mut scopes: Vec<(Range<u32>, bool)> = unreachable_records(index)
        .into_iter()
        .map(|range| (range, false))
        .collect();
    for volume in &index.volumes {
        let Some(setting) = setting_of(volume.row_id) else {
            continue;
        };
        let Some(whole_volume) = subtree(index, volume.root_idx) else {
            continue;
        };
        if !setting.enabled {
            scopes.push((whole_volume, false));
            continue;
        }
        for rule in &setting.rules {
            let mut segments = rule.path.trim_end_matches(['\\', '/']).split('\\');
            if !segments
                .next()
                .is_some_and(|drive| windows_path_equal(drive, &volume.prefix))
            {
                continue;
            }
            // Folders with case-sensitive names can hold two entries one rule applies to.
            let mut matched = vec![volume.root_idx];
            for segment in segments {
                matched = matched
                    .iter()
                    .flat_map(|&dir| index.children_of(dir))
                    .copied()
                    .filter(|&child| {
                        let rec = &index.records[child as usize];
                        windows_path_equal(index.name_utf8_at(rec), segment)
                    })
                    .collect();
            }
            scopes.extend(
                matched
                    .into_iter()
                    .filter_map(|rec| Some((subtree(index, rec)?, rule.include))),
            );
        }
    }
    flatten(scopes)
}

/// Whether `rec_idx` is in one of the ranges [`excluded_records`] returned.
#[inline]
pub(crate) fn is_excluded(excluded: &[Range<u32>], rec_idx: u32) -> bool {
    let next = excluded.partition_point(|range| range.end <= rec_idx);
    excluded
        .get(next)
        .is_some_and(|range| range.contains(&rec_idx))
}

/// Records with no path to their volume root. They are laid out between or after the volumes,
/// each of which is one contiguous subtree.
pub(crate) fn unreachable_records(index: &CompactSearchIndex) -> Vec<Range<u32>> {
    let total = index.records.len() as u32;
    let mut volumes: Vec<Range<u32>> = index
        .volumes
        .iter()
        .filter_map(|v| subtree(index, v.root_idx))
        .collect();
    volumes.sort_unstable_by_key(|range| range.start);
    volumes.push(total..total);
    let mut gaps = Vec::new();
    let mut next = 0u32;
    for volume in volumes {
        if volume.start > next {
            gaps.push(next..volume.start);
        }
        next = next.max(volume.end);
    }
    gaps
}

fn subtree(index: &CompactSearchIndex, rec_idx: u32) -> Option<Range<u32>> {
    let end = *index.subtree_end.get(rec_idx as usize)?;
    (rec_idx < end).then_some(rec_idx..end)
}

/// Resolves scopes that are nested or disjoint. The innermost scope decides, and the last one
/// given for the same range.
fn flatten(mut scopes: Vec<(Range<u32>, bool)>) -> Vec<Range<u32>> {
    // Outer scopes first. The sort is stable, so equal ranges keep the order of their rules.
    scopes.sort_by_key(|(range, _)| (range.start, std::cmp::Reverse(range.end)));
    let mut excluded: Vec<Range<u32>> = Vec::new();
    let mut open: Vec<(u32, bool)> = Vec::new();
    let mut at = 0u32;
    let mut advance = |open: &mut Vec<(u32, bool)>, to: u32| {
        while at < to {
            let (end, included) = open
                .last()
                .map_or((to, true), |&(end, included)| (end.min(to), included));
            if !included && at < end {
                match excluded.last_mut() {
                    Some(last) if last.end == at => last.end = end,
                    _ => excluded.push(at..end),
                }
            }
            at = at.max(end);
            while open.last().is_some_and(|&(end, _)| end <= at) {
                open.pop();
            }
        }
    };
    for (range, included) in scopes {
        advance(&mut open, range.start);
        open.push((range.end, included));
    }
    advance(&mut open, u32::MAX);
    excluded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_innermost_scope_decides() {
        assert_eq!(flatten(Vec::new()), Vec::<Range<u32>>::new());
        assert_eq!(flatten(vec![(3..9, false)]), vec![3..9]);
        assert_eq!(flatten(vec![(3..9, true)]), Vec::<Range<u32>>::new());
        assert_eq!(
            flatten(vec![(5..7, true), (3..9, false), (12..13, false)]),
            vec![3..5, 7..9, 12..13]
        );
        assert_eq!(
            flatten(vec![(3..9, false), (3..5, true), (8..9, true)]),
            vec![5..8]
        );
        // Neighbours join, and the later rule for one folder wins.
        assert_eq!(flatten(vec![(3..5, false), (5..9, false)]), vec![3..9]);
        assert_eq!(
            flatten(vec![(3..5, false), (3..5, true)]),
            Vec::<Range<u32>>::new()
        );
        assert_eq!(flatten(vec![(3..5, true), (3..5, false)]), vec![3..5]);
    }

    #[test]
    fn lookup_covers_the_edges_of_every_range() {
        let ranges = [3..5, 8..9];
        let hits: Vec<u32> = (0..12).filter(|&i| is_excluded(&ranges, i)).collect();
        assert_eq!(hits, [3, 4, 8]);
        assert!(!is_excluded(&[], 0));
    }
}
