//! Case-insensitive snapshot directory lookup (`SnapshotPathLookup.h`).

use std::collections::BTreeMap;
use std::ops::Bound;

use ff_protocol::snapshot_format::SnapshotDirectory;
use ff_protocol::windows_path::{windows_path_equal, windows_path_equal_u16};

#[must_use]
pub fn matches_pending_snapshot_path(column_path: &str, pending_path: &str) -> bool {
    if pending_path.is_empty() {
        return true;
    }
    if column_path.is_ascii() && pending_path.is_ascii() {
        return column_path.eq_ignore_ascii_case(pending_path);
    }
    windows_path_equal(column_path, pending_path)
}

fn fill_ascii_upper_u8(dst: &mut [u8], src: &[u8]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = s.to_ascii_uppercase();
    }
}

fn backtrack_ascii_probe_u8(
    probe: &mut [u8],
    cand_prefix: &[u8],
    path: &[u8],
    limit: usize,
) -> bool {
    for j in (0..limit).rev() {
        if cand_prefix[j].is_ascii_uppercase() {
            probe[..j].copy_from_slice(&cand_prefix[..j]);
            probe[j] = path[j].to_ascii_lowercase();
            fill_ascii_upper_u8(&mut probe[j + 1..], &path[j + 1..]);
            return true;
        }
    }
    false
}

/// Lexicographic branch-and-bound case-insensitive search over a `BTreeMap<String, _>`
/// for an ASCII `path`. Always finds the lexicographically first ASCII match in O(log D)
/// probes (typical) without allocating for paths <= 512 bytes.
fn find_snapshot_directory_ascii_buf<'a>(
    snapshot: &'a BTreeMap<String, SnapshotDirectory>,
    pb: &[u8],
    probe: &mut [u8],
) -> Option<&'a SnapshotDirectory> {
    fill_ascii_upper_u8(probe, pb);

    loop {
        let probe_str = std::str::from_utf8(probe).ok()?;
        let (cand, dir) = snapshot
            .range::<str, _>((Bound::Included(probe_str), Bound::Unbounded))
            .next()?;
        let cb = cand.as_bytes();
        let common_len = pb.len().min(cb.len());
        let mut i = 0usize;
        while i < common_len && cb[i].eq_ignore_ascii_case(&pb[i]) {
            i += 1;
        }

        if i == pb.len() {
            if cb.len() == pb.len() {
                return Some(dir);
            }
            if !backtrack_ascii_probe_u8(probe, cb, pb, pb.len()) {
                return None;
            }
        } else if i == cb.len() {
            probe[..i].copy_from_slice(&cb[..i]);
            fill_ascii_upper_u8(&mut probe[i..], &pb[i..]);
        } else if pb[i].is_ascii_alphabetic() {
            let up = pb[i].to_ascii_uppercase();
            let lo = pb[i].to_ascii_lowercase();
            if cb[i] < up {
                probe[..i].copy_from_slice(&cb[..i]);
                probe[i] = up;
                fill_ascii_upper_u8(&mut probe[i + 1..], &pb[i + 1..]);
            } else if cb[i] < lo {
                probe[..i].copy_from_slice(&cb[..i]);
                probe[i] = lo;
                fill_ascii_upper_u8(&mut probe[i + 1..], &pb[i + 1..]);
            } else if !backtrack_ascii_probe_u8(probe, cb, pb, i) {
                return None;
            }
        } else if cb[i] < pb[i] {
            probe[..i].copy_from_slice(&cb[..i]);
            probe[i] = pb[i];
            fill_ascii_upper_u8(&mut probe[i + 1..], &pb[i + 1..]);
        } else if !backtrack_ascii_probe_u8(probe, cb, pb, i) {
            return None;
        }
    }
}

#[must_use]
pub fn find_snapshot_directory<'a>(
    snapshot: &'a BTreeMap<String, SnapshotDirectory>,
    path: &str,
) -> Option<&'a SnapshotDirectory> {
    if let Some(exact) = snapshot.get(path) {
        return Some(exact);
    }
    if snapshot.is_empty() {
        return None;
    }
    if path.is_ascii() {
        let pb = path.as_bytes();
        if pb.len() <= 512 {
            let mut stack_buf = [0u8; 512];
            return find_snapshot_directory_ascii_buf(snapshot, pb, &mut stack_buf[..pb.len()]);
        }
        let mut heap_buf = vec![0u8; pb.len()];
        return find_snapshot_directory_ascii_buf(snapshot, pb, &mut heap_buf);
    }
    snapshot
        .iter()
        .find(|(candidate, _)| !candidate.is_ascii() && windows_path_equal(candidate, path))
        .map(|(_, dir)| dir)
}

#[inline]
const fn is_ascii_u16(u: u16) -> bool {
    u <= 0x7F
}

#[inline]
const fn to_ascii_upper_u16(u: u16) -> u16 {
    if u >= b'a' as u16 && u <= b'z' as u16 {
        u - 32
    } else {
        u
    }
}

#[inline]
const fn to_ascii_lower_u16(u: u16) -> u16 {
    if u >= b'A' as u16 && u <= b'Z' as u16 {
        u + 32
    } else {
        u
    }
}

#[inline]
const fn is_ascii_upper_u16(u: u16) -> bool {
    u >= b'A' as u16 && u <= b'Z' as u16
}

#[inline]
const fn is_ascii_alpha_u16(u: u16) -> bool {
    (u >= b'A' as u16 && u <= b'Z' as u16) || (u >= b'a' as u16 && u <= b'z' as u16)
}

fn fill_ascii_upper_u16(dst: &mut [u16], src: &[u16]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = to_ascii_upper_u16(s);
    }
}

fn backtrack_ascii_probe_u16(
    probe: &mut [u16],
    cand_prefix: &[u16],
    path: &[u16],
    limit: usize,
) -> bool {
    for j in (0..limit).rev() {
        if is_ascii_upper_u16(cand_prefix[j]) {
            probe[..j].copy_from_slice(&cand_prefix[..j]);
            probe[j] = to_ascii_lower_u16(path[j]);
            fill_ascii_upper_u16(&mut probe[j + 1..], &path[j + 1..]);
            return true;
        }
    }
    false
}

fn find_snapshot_directory_u16_ascii_buf<'a>(
    snapshot: &'a BTreeMap<Vec<u16>, SnapshotDirectory>,
    path: &[u16],
    probe: &mut [u16],
) -> Option<&'a SnapshotDirectory> {
    fill_ascii_upper_u16(probe, path);

    loop {
        let (cand, dir) = snapshot
            .range::<[u16], _>((Bound::Included(&*probe), Bound::Unbounded))
            .next()?;
        let cb = cand.as_slice();
        let common_len = path.len().min(cb.len());
        let mut i = 0usize;
        while i < common_len && to_ascii_upper_u16(cb[i]) == to_ascii_upper_u16(path[i]) {
            i += 1;
        }

        if i == path.len() {
            if cb.len() == path.len() {
                return Some(dir);
            }
            if !backtrack_ascii_probe_u16(probe, cb, path, path.len()) {
                return None;
            }
        } else if i == cb.len() {
            probe[..i].copy_from_slice(&cb[..i]);
            fill_ascii_upper_u16(&mut probe[i..], &path[i..]);
        } else if is_ascii_alpha_u16(path[i]) {
            let up = to_ascii_upper_u16(path[i]);
            let lo = to_ascii_lower_u16(path[i]);
            if cb[i] < up {
                probe[..i].copy_from_slice(&cb[..i]);
                probe[i] = up;
                fill_ascii_upper_u16(&mut probe[i + 1..], &path[i + 1..]);
            } else if cb[i] < lo {
                probe[..i].copy_from_slice(&cb[..i]);
                probe[i] = lo;
                fill_ascii_upper_u16(&mut probe[i + 1..], &path[i + 1..]);
            } else if !backtrack_ascii_probe_u16(probe, cb, path, i) {
                return None;
            }
        } else if cb[i] < path[i] {
            probe[..i].copy_from_slice(&cb[..i]);
            probe[i] = path[i];
            fill_ascii_upper_u16(&mut probe[i + 1..], &path[i + 1..]);
        } else if !backtrack_ascii_probe_u16(probe, cb, path, i) {
            return None;
        }
    }
}

#[must_use]
pub fn find_snapshot_directory_u16<'a>(
    snapshot: &'a BTreeMap<Vec<u16>, SnapshotDirectory>,
    path: &[u16],
) -> Option<&'a SnapshotDirectory> {
    if let Some(exact) = snapshot.get(path) {
        return Some(exact);
    }
    if snapshot.is_empty() {
        return None;
    }
    if path.iter().all(|&u| is_ascii_u16(u)) {
        if path.len() <= 260 {
            let mut stack_buf = [0u16; 260];
            return find_snapshot_directory_u16_ascii_buf(
                snapshot,
                path,
                &mut stack_buf[..path.len()],
            );
        }
        let mut heap_buf = vec![0u16; path.len()];
        return find_snapshot_directory_u16_ascii_buf(snapshot, path, &mut heap_buf);
    }
    snapshot
        .iter()
        .find(|(candidate, _)| {
            candidate.len() == path.len() && windows_path_equal_u16(candidate, path)
        })
        .map(|(_, dir)| dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_with_tag(tag: u64) -> SnapshotDirectory {
        SnapshotDirectory {
            volume_row_id: tag as i64,
            ..SnapshotDirectory::default()
        }
    }

    #[test]
    fn ascii_lookup_matches_linear_win32_scan_on_all_edge_cases() {
        let mut snap = BTreeMap::new();
        let keys = [
            r"C:\A",
            r"C:\A\Sub",
            r"C:\A_extra",
            r"C:\Work",
            r"C:\Workspace\Group_00\Folder_0000",
            r"C:\Workspace\Group_01\Folder_0001",
            r"C:\Workspace\Group_01\Folder_0001\Nested",
            r"C:\[brackets]\File",
            r"C:\a\bar",
            r"C:\a\foo",
            r"C:\z\End",
            r"C:\Ünicode\Folder",
            r"c:\A\sub",
        ];
        for (i, k) in keys.iter().enumerate() {
            snap.insert((*k).to_owned(), dir_with_tag(i as u64 + 1));
        }

        let probes = [
            r"c:\a",
            r"c:\a\sub",
            r"C:\A\SUB",
            r"c:\work",
            r"c:\workspace\group_01\folder_0001",
            r"C:\WORKSPACE\GROUP_01\FOLDER_0001\NESTED",
            r"c:\[BRACKETS]\file",
            r"C:\A\BAR",
            r"C:\A\FOO",
            r"c:\z\end",
            r"c:\ünicode\folder",
            r"c:\ÜNICODE\FOLDER",
            r"c:\missing\path",
            r"c:\workspace\group_01\folder_0002",
            r"c:\a\s",
            r"c:\a\sub\extra",
        ];

        for probe in probes {
            let expected = snap
                .iter()
                .find(|(cand, _)| windows_path_equal(cand, probe))
                .map(|(_, d)| d.volume_row_id);
            let actual = find_snapshot_directory(&snap, probe).map(|d| d.volume_row_id);
            assert_eq!(actual, expected, "mismatch for probe {probe:?}");
        }

        let snap_u16: BTreeMap<Vec<u16>, SnapshotDirectory> = snap
            .iter()
            .map(|(k, v)| (k.encode_utf16().collect(), v.clone()))
            .collect();
        for probe in probes {
            let probe_u16: Vec<u16> = probe.encode_utf16().collect();
            let expected = snap_u16
                .iter()
                .find(|(cand, _)| windows_path_equal_u16(cand, &probe_u16))
                .map(|(_, d)| d.volume_row_id);
            let actual =
                find_snapshot_directory_u16(&snap_u16, &probe_u16).map(|d| d.volume_row_id);
            assert_eq!(actual, expected, "u16 mismatch for probe {probe:?}");
        }
    }

    #[test]
    fn no_non_ascii_bmp_code_unit_matches_ascii_ordinally() {
        for ascii in 0u16..=0x7F {
            let a = [ascii];
            for code in 0x80u16..=u16::MAX {
                if (0xD800..=0xDFFF).contains(&code) {
                    continue;
                }
                assert!(
                    !windows_path_equal_u16(&a, &[code]),
                    "unexpected ordinal match between ASCII 0x{ascii:02X} and U+{code:04X}"
                );
            }
        }
    }
}
