//! Ordinal case-insensitive string matching, `AsciiFoldNeedle` (anchor scan & BMH),
//! surrogate-pair-aware glob matching, `char_mask64`, and trigram extraction helpers.

use std::cmp::Ordering;

use crate::win32;

const fn fold_ascii_byte(b: u8) -> u8 {
    if b >= b'A' && b <= b'Z' {
        b + (b'a' - b'A')
    } else {
        b
    }
}

pub(crate) const fn fold_ascii_u16_unit(unit: u16) -> u16 {
    if unit >= b'A' as u16 && unit <= b'Z' as u16 {
        unit + (b'a' as u16 - b'A' as u16)
    } else {
        unit
    }
}

/// Returns `true` when every UTF-16 code unit in `units` is ASCII (`<= 0x7F`).
#[must_use]
pub fn is_ascii_u16(units: &[u16]) -> bool {
    units.iter().all(|&u| u <= 0x7f)
}

/// Folds ASCII `A-Z` to `a-z` across a UTF-16 slice.
#[must_use]
pub fn fold_ascii_u16(units: &[u16]) -> Vec<u16> {
    units.iter().map(|&u| fold_ascii_u16_unit(u)).collect()
}

/// Compares two UTF-16 slices using Win32 `CompareStringOrdinal(..., TRUE)`.
#[must_use]
pub fn compare_ordinal_u16(left: &[u16], right: &[u16]) -> Ordering {
    let min_len = left.len().min(right.len());
    for i in 0..min_len {
        let lu = left[i];
        let ru = right[i];
        if lu <= 0x7f && ru <= 0x7f {
            let a = (lu as u8).to_ascii_uppercase();
            let b = (ru as u8).to_ascii_uppercase();
            if a != b {
                return a.cmp(&b);
            }
        } else {
            return win32::compare_string_ordinal(&left[i..], &right[i..], true);
        }
    }
    left.len().cmp(&right.len())
}

/// Compares a UTF-16 slice against a UTF-8 string using Win32 `CompareStringOrdinal(..., TRUE)`.
#[must_use]
pub fn compare_ordinal_u16_str(left: &[u16], right: &str) -> Ordering {
    let rb = right.as_bytes();
    let min_len = left.len().min(rb.len());
    for i in 0..min_len {
        let lu = left[i];
        let ru = rb[i];
        if lu <= 0x7f && ru <= 0x7f {
            let a = (lu as u8).to_ascii_uppercase();
            let b = ru.to_ascii_uppercase();
            if a != b {
                return a.cmp(&b);
            }
        } else {
            let right_u16: Vec<u16> = right[i..].encode_utf16().collect();
            return win32::compare_string_ordinal(&left[i..], &right_u16, true);
        }
    }
    left.len().cmp(&rb.len())
}

/// Compares two UTF-8 strings using Win32 `CompareStringOrdinal(..., TRUE)`.
#[must_use]
pub fn compare_ordinal(left: &str, right: &str) -> Ordering {
    let lb = left.as_bytes();
    let rb = right.as_bytes();
    let min_len = lb.len().min(rb.len());
    for i in 0..min_len {
        let lu = lb[i];
        let ru = rb[i];
        if lu <= 0x7f && ru <= 0x7f {
            let a = lu.to_ascii_uppercase();
            let b = ru.to_ascii_uppercase();
            if a != b {
                return a.cmp(&b);
            }
        } else {
            let left_u16: Vec<u16> = left[i..].encode_utf16().collect();
            let right_u16: Vec<u16> = right[i..].encode_utf16().collect();
            return win32::compare_string_ordinal(&left_u16, &right_u16, true);
        }
    }
    lb.len().cmp(&rb.len())
}

/// Returns `true` if two UTF-16 slices are ordinally equal (case-insensitive).
#[must_use]
pub fn ordinal_equal_u16(left: &[u16], right: &[u16]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    if is_ascii_u16(left) && is_ascii_u16(right) {
        return left
            .iter()
            .zip(right.iter())
            .all(|(&a, &b)| fold_ascii_u16_unit(a) == fold_ascii_u16_unit(b));
    }
    win32::compare_string_ordinal(left, right, true) == Ordering::Equal
}

/// Returns `true` if two UTF-8 strings are ordinally equal (case-insensitive).
#[must_use]
pub fn ordinal_equal(left: &str, right: &str) -> bool {
    if left.is_ascii() && right.is_ascii() {
        return left.eq_ignore_ascii_case(right);
    }
    let left_u16: Vec<u16> = left.encode_utf16().collect();
    let right_u16: Vec<u16> = right.encode_utf16().collect();
    ordinal_equal_u16(&left_u16, &right_u16)
}

/// Returns `true` if `value` starts with `prefix` under ordinal case-insensitive comparison.
#[must_use]
pub fn ordinal_starts_with_u16(value: &[u16], prefix: &[u16]) -> bool {
    if value.len() < prefix.len() {
        return false;
    }
    ordinal_equal_u16(&value[..prefix.len()], prefix)
}

/// Returns `true` if `value` starts with `prefix` under ordinal case-insensitive comparison.
#[must_use]
pub fn ordinal_starts_with(value: &str, prefix: &str) -> bool {
    if value.is_ascii() && prefix.is_ascii() {
        return value.len() >= prefix.len() && value[..prefix.len()].eq_ignore_ascii_case(prefix);
    }
    let value_u16: Vec<u16> = value.encode_utf16().collect();
    let prefix_u16: Vec<u16> = prefix.encode_utf16().collect();
    ordinal_starts_with_u16(&value_u16, &prefix_u16)
}

/// Returns `true` if `haystack` contains `needle` under ordinal case-insensitive comparison (UTF-16).
#[must_use]
pub fn ordinal_contains_u16(haystack: &[u16], needle: &[u16]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    if is_ascii_u16(haystack) && is_ascii_u16(needle) {
        let first = fold_ascii_u16_unit(needle[0]);
        let nlen = needle.len();
        for i in 0..=haystack.len() - nlen {
            if fold_ascii_u16_unit(haystack[i]) == first
                && haystack[i + 1..i + nlen]
                    .iter()
                    .zip(&needle[1..])
                    .all(|(&h, &n)| fold_ascii_u16_unit(h) == fold_ascii_u16_unit(n))
            {
                return true;
            }
        }
        return false;
    }
    for i in 0..=haystack.len() - needle.len() {
        if win32::compare_string_ordinal(&haystack[i..i + needle.len()], needle, true)
            == Ordering::Equal
        {
            return true;
        }
    }
    false
}

/// Returns `true` if `haystack` contains `needle` under ordinal case-insensitive comparison.
#[must_use]
pub fn ordinal_contains(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let hb = haystack.as_bytes();
        let nb = needle.as_bytes();
        if hb.len() < nb.len() {
            return false;
        }
        return hb.windows(nb.len()).any(|win| win.eq_ignore_ascii_case(nb));
    }
    let haystack_u16: Vec<u16> = haystack.encode_utf16().collect();
    let needle_u16: Vec<u16> = needle.encode_utf16().collect();
    ordinal_contains_u16(&haystack_u16, &needle_u16)
}

/// Case-insensitive ASCII equality helper.
#[must_use]
pub fn ascii_fold_equals(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// Case-insensitive ASCII prefix helper.
#[must_use]
pub fn ascii_fold_starts_with(value: &str, prefix: &str) -> bool {
    value.len() >= prefix.len()
        && value.is_char_boundary(prefix.len())
        && value[..prefix.len()].eq_ignore_ascii_case(prefix)
}

const fn ascii_frequency(ch: u8) -> u8 {
    match ch {
        b'e' => 255,
        b't' => 245,
        b'a' => 235,
        b'o' => 230,
        b'i' => 225,
        b'n' => 220,
        b's' => 210,
        b'h' => 205,
        b'r' => 200,
        b'd' => 185,
        b'l' => 180,
        b'c' => 165,
        b'u' => 155,
        b'm' => 150,
        b'w' => 145,
        b'f' => 140,
        b'g' => 135,
        b'y' => 130,
        b'p' => 110,
        b'b' => 100,
        b'v' => 90,
        b'k' => 80,
        b'j' => 60,
        b'x' => 50,
        b'q' => 30,
        b'z' => 20,
        b'_' => 40,
        _ => 70,
    }
}

fn choose_ascii_anchor(folded: &[u8]) -> usize {
    let mut anchor = 0usize;
    for (idx, &ch) in folded.iter().enumerate().skip(1) {
        if ascii_frequency(ch) < ascii_frequency(folded[anchor]) {
            anchor = idx;
        }
    }
    anchor
}

fn build_ascii_shifts(folded: &[u8]) -> [u8; 128] {
    let default_shift = folded.len().min(usize::from(u8::MAX)) as u8;
    let mut shifts = [default_shift; 128];
    if folded.len() < 2 {
        return shifts;
    }
    for (idx, &ch) in folded[..folded.len() - 1].iter().enumerate() {
        let shift = (folded.len() - 1 - idx).min(usize::from(u8::MAX)) as u8;
        shifts[usize::from(ch)] = shift;
        if ch.is_ascii_lowercase() {
            shifts[usize::from(ch - (b'a' - b'A'))] = shift;
        }
    }
    shifts
}

/// Prepared case-insensitive ordinal needle using an anchor scan (`< 4` chars)
/// or Boyer-Moore-Horspool (`>= 4` chars) for pure-ASCII needles, falling back
/// to `CompareStringOrdinal` for non-ASCII needles.
#[derive(Debug, Clone)]
pub struct AsciiFoldNeedle {
    pub ascii: bool,
    pub value: String,
    pub value_u16: Vec<u16>,
    pub folded: Vec<u8>,
    pub anchor: u8,
    pub anchor_index: usize,
    pub shifts: [u8; 128],
}

impl AsciiFoldNeedle {
    #[must_use]
    pub fn new(value: &str) -> Self {
        let ascii = value.is_ascii();
        let value_u16: Vec<u16> = value.encode_utf16().collect();
        if !ascii {
            return Self {
                ascii: false,
                value: value.to_string(),
                value_u16,
                folded: Vec::new(),
                anchor: 0,
                anchor_index: 0,
                shifts: [0; 128],
            };
        }
        let folded: Vec<u8> = value.bytes().map(fold_ascii_byte).collect();
        let (anchor, anchor_index, shifts) = if folded.is_empty() {
            (0, 0, [0; 128])
        } else {
            let idx = choose_ascii_anchor(&folded);
            (folded[idx], idx, build_ascii_shifts(&folded))
        };
        Self {
            ascii: true,
            value: value.to_string(),
            value_u16,
            folded,
            anchor,
            anchor_index,
            shifts,
        }
    }

    #[must_use]
    pub fn contains(&self, haystack: &str) -> bool {
        if !self.ascii || self.folded.is_empty() {
            return ordinal_contains(haystack, &self.value);
        }
        let hb = haystack.as_bytes();
        if hb.len() < self.folded.len() {
            return false;
        }
        if self.folded.len() >= 4 {
            bmh_contains_bytes(hb, &self.folded, &self.shifts)
        } else {
            anchor_contains_bytes(hb, &self.folded, self.anchor, self.anchor_index)
        }
    }

    #[must_use]
    pub fn contains_u16(&self, haystack: &[u16], name_is_ascii: bool) -> bool {
        if self.value_u16.is_empty() {
            return true;
        }
        if haystack.len() < self.value_u16.len() {
            return false;
        }
        if self.ascii && name_is_ascii {
            if self.folded.len() >= 4 {
                bmh_contains_u16(haystack, &self.folded, &self.shifts)
            } else {
                anchor_contains_u16(haystack, &self.folded, self.anchor, self.anchor_index)
            }
        } else {
            ordinal_contains_u16(haystack, &self.value_u16)
        }
    }
}

/// Constructs a prepared [`AsciiFoldNeedle`].
#[must_use]
pub fn prepare_ascii_fold_needle(value: &str) -> AsciiFoldNeedle {
    AsciiFoldNeedle::new(value)
}

/// Evaluates a prepared [`AsciiFoldNeedle`] against a UTF-8 haystack.
#[must_use]
pub fn ascii_fold_contains(haystack: &str, needle: &AsciiFoldNeedle) -> bool {
    needle.contains(haystack)
}

fn anchor_contains_bytes(haystack: &[u8], folded: &[u8], anchor: u8, anchor_index: usize) -> bool {
    if folded.is_empty() {
        return true;
    }
    if haystack.len() < folded.len() {
        return false;
    }
    for pos in anchor_index..haystack.len() {
        if fold_ascii_byte(haystack[pos]) != anchor {
            continue;
        }
        let start = pos - anchor_index;
        if start + folded.len() > haystack.len() {
            return false;
        }
        if haystack[start..start + folded.len()]
            .iter()
            .zip(folded.iter())
            .all(|(&h, &n)| fold_ascii_byte(h) == n)
        {
            return true;
        }
    }
    false
}

fn bmh_contains_bytes(haystack: &[u8], folded: &[u8], shifts: &[u8; 128]) -> bool {
    if folded.is_empty() {
        return true;
    }
    if haystack.len() < folded.len() {
        return false;
    }
    let last_idx = folded.len() - 1;
    let last_byte = folded[last_idx];
    let mut pos = last_idx;
    while pos < haystack.len() {
        let raw_tail = haystack[pos];
        if fold_ascii_byte(raw_tail) == last_byte {
            let start = pos - last_idx;
            if haystack[start..start + folded.len()]
                .iter()
                .zip(folded.iter())
                .all(|(&h, &n)| fold_ascii_byte(h) == n)
            {
                return true;
            }
        }
        pos += if (raw_tail as usize) < shifts.len() {
            usize::from(shifts[usize::from(raw_tail)])
        } else {
            folded.len()
        };
    }
    false
}

fn anchor_contains_u16(haystack: &[u16], folded: &[u8], anchor: u8, anchor_index: usize) -> bool {
    if folded.is_empty() {
        return true;
    }
    if haystack.len() < folded.len() {
        return false;
    }
    let anchor_u16 = u16::from(anchor);
    for pos in anchor_index..haystack.len() {
        if fold_ascii_u16_unit(haystack[pos]) != anchor_u16 {
            continue;
        }
        let start = pos - anchor_index;
        if start + folded.len() > haystack.len() {
            return false;
        }
        if haystack[start..start + folded.len()]
            .iter()
            .zip(folded.iter())
            .all(|(&h, &n)| fold_ascii_u16_unit(h) == u16::from(n))
        {
            return true;
        }
    }
    false
}

fn bmh_contains_u16(haystack: &[u16], folded: &[u8], shifts: &[u8; 128]) -> bool {
    if folded.is_empty() {
        return true;
    }
    if haystack.len() < folded.len() {
        return false;
    }
    let last_idx = folded.len() - 1;
    let last_u16 = u16::from(folded[last_idx]);
    let mut pos = last_idx;
    while pos < haystack.len() {
        let raw_tail = haystack[pos];
        if fold_ascii_u16_unit(raw_tail) == last_u16 {
            let start = pos - last_idx;
            if haystack[start..start + folded.len()]
                .iter()
                .zip(folded.iter())
                .all(|(&h, &n)| fold_ascii_u16_unit(h) == u16::from(n))
            {
                return true;
            }
        }
        let raw_idx = usize::from(raw_tail);
        pos += if raw_idx < shifts.len() {
            usize::from(shifts[raw_idx])
        } else {
            folded.len()
        };
    }
    false
}

fn unit_width_u16(units: &[u16], offset: usize) -> usize {
    if offset + 1 < units.len()
        && (0xD800..=0xDBFF).contains(&units[offset])
        && (0xDC00..=0xDFFF).contains(&units[offset + 1])
    {
        2
    } else {
        1
    }
}

/// Surrogate-pair-aware ordinal case-insensitive glob match (`*` and `?`) on UTF-16 slices.
#[must_use]
pub fn glob_matches_u16(text: &[u16], pattern: &[u16]) -> bool {
    if is_ascii_u16(text) && is_ascii_u16(pattern) {
        let mut ti = 0usize;
        let mut pi = 0usize;
        let mut star: Option<usize> = None;
        let mut saved = 0usize;
        while ti < text.len() {
            if pi < pattern.len() && pattern[pi] == b'?' as u16 {
                ti += 1;
                pi += 1;
            } else if pi < pattern.len() && pattern[pi] != b'*' as u16 {
                if fold_ascii_u16_unit(text[ti]) == fold_ascii_u16_unit(pattern[pi]) {
                    ti += 1;
                    pi += 1;
                } else if let Some(s) = star {
                    pi = s + 1;
                    saved += 1;
                    ti = saved;
                } else {
                    return false;
                }
            } else if pi < pattern.len() && pattern[pi] == b'*' as u16 {
                star = Some(pi);
                pi += 1;
                saved = ti;
            } else if let Some(s) = star {
                pi = s + 1;
                saved += 1;
                ti = saved;
            } else {
                return false;
            }
        }
        while pi < pattern.len() && pattern[pi] == b'*' as u16 {
            pi += 1;
        }
        return pi == pattern.len();
    }

    let mut ti = 0usize;
    let mut pi = 0usize;
    let mut star: Option<usize> = None;
    let mut saved = 0usize;
    while ti < text.len() {
        if pi < pattern.len() && pattern[pi] == b'?' as u16 {
            ti += unit_width_u16(text, ti);
            pi += 1;
        } else if pi < pattern.len() && pattern[pi] != b'*' as u16 {
            let tw = unit_width_u16(text, ti);
            let pw = unit_width_u16(pattern, pi);
            if tw == pw && ordinal_equal_u16(&text[ti..ti + tw], &pattern[pi..pi + pw]) {
                ti += tw;
                pi += pw;
            } else if let Some(s) = star {
                pi = s + 1;
                saved += unit_width_u16(text, saved);
                ti = saved;
            } else {
                return false;
            }
        } else if pi < pattern.len() && pattern[pi] == b'*' as u16 {
            star = Some(pi);
            pi += 1;
            saved = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            saved += unit_width_u16(text, saved);
            ti = saved;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' as u16 {
        pi += 1;
    }
    pi == pattern.len()
}

/// Surrogate-pair-aware ordinal case-insensitive glob match (`*` and `?`) on UTF-8 strings.
#[must_use]
pub fn glob_matches(text: &str, pattern: &str) -> bool {
    if text.is_ascii() && pattern.is_ascii() {
        let tb = text.as_bytes();
        let pb = pattern.as_bytes();
        let mut ti = 0usize;
        let mut pi = 0usize;
        let mut star: Option<usize> = None;
        let mut saved = 0usize;
        while ti < tb.len() {
            if pi < pb.len() && pb[pi] == b'?' {
                ti += 1;
                pi += 1;
            } else if pi < pb.len() && pb[pi] != b'*' {
                if fold_ascii_byte(tb[ti]) == fold_ascii_byte(pb[pi]) {
                    ti += 1;
                    pi += 1;
                } else if let Some(s) = star {
                    pi = s + 1;
                    saved += 1;
                    ti = saved;
                } else {
                    return false;
                }
            } else if pi < pb.len() && pb[pi] == b'*' {
                star = Some(pi);
                pi += 1;
                saved = ti;
            } else if let Some(s) = star {
                pi = s + 1;
                saved += 1;
                ti = saved;
            } else {
                return false;
            }
        }
        while pi < pb.len() && pb[pi] == b'*' {
            pi += 1;
        }
        return pi == pb.len();
    }
    let text_u16: Vec<u16> = text.encode_utf16().collect();
    let pattern_u16: Vec<u16> = pattern.encode_utf16().collect();
    glob_matches_u16(&text_u16, &pattern_u16)
}

/// Returns `true` if `name` ends with `.ext` (case-insensitive ordinal).
#[must_use]
pub fn has_ordinal_extension(name: &str, extension: &str) -> bool {
    let Some(dot) = name.rfind('.') else {
        return false;
    };
    ordinal_equal(&name[dot + 1..], extension)
}

/// Returns `true` if `name` ends with `.ext` (case-insensitive ordinal, UTF-16).
#[must_use]
pub fn has_ordinal_extension_u16(name: &[u16], extension: &[u16]) -> bool {
    let Some(dot) = name.iter().rposition(|&u| u == b'.' as u16) else {
        return false;
    };
    ordinal_equal_u16(&name[dot + 1..], extension)
}

/// Computes the 64-bit ASCII-folded character bitmask matching `ff-indexstore::Projection`.
#[must_use]
pub fn char_mask64_u16(units: &[u16]) -> u64 {
    let mut mask = 0u64;
    for &raw in units {
        let ch = fold_ascii_u16_unit(raw);
        let bit = if (b'a' as u16..=b'z' as u16).contains(&ch) {
            u32::from(ch - b'a' as u16)
        } else if (b'0' as u16..=b'9' as u16).contains(&ch) {
            26 + u32::from(ch - b'0' as u16)
        } else if ch == b'.' as u16 {
            36
        } else if ch == b'-' as u16 {
            37
        } else if ch == b'_' as u16 {
            38
        } else if ch == b' ' as u16 {
            39
        } else if ch <= 0x7f {
            40 + ((u32::from(ch) * 31) % 23)
        } else {
            63
        };
        mask |= 1u64 << bit;
    }
    mask
}

/// Computes the 64-bit ASCII-folded character bitmask for a UTF-8 string.
#[must_use]
pub fn char_mask64(text: &str) -> u64 {
    let mut mask = 0u64;
    for unit in text.encode_utf16() {
        let ch = fold_ascii_u16_unit(unit);
        let bit = if (b'a' as u16..=b'z' as u16).contains(&ch) {
            u32::from(ch - b'a' as u16)
        } else if (b'0' as u16..=b'9' as u16).contains(&ch) {
            26 + u32::from(ch - b'0' as u16)
        } else if ch == b'.' as u16 {
            36
        } else if ch == b'-' as u16 {
            37
        } else if ch == b'_' as u16 {
            38
        } else if ch == b' ' as u16 {
            39
        } else if ch <= 0x7f {
            40 + ((u32::from(ch) * 31) % 23)
        } else {
            63
        };
        mask |= 1u64 << bit;
    }
    mask
}

/// Packs 3 UTF-16 code units into the 48-bit trigram key used by `ff-indexstore`.
#[must_use]
pub const fn pack_trigram_u16(u0: u16, u1: u16, u2: u16) -> u64 {
    (u0 as u64) | ((u1 as u64) << 16) | ((u2 as u64) << 32)
}

/// Extracts sorted, deduplicated ASCII-folded 48-bit trigrams from a UTF-16 slice.
#[must_use]
pub fn extract_trigrams_u16(units: &[u16]) -> Vec<u64> {
    if units.len() < 3 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(units.len() - 2);
    for i in 0..units.len() - 2 {
        out.push(pack_trigram_u16(
            fold_ascii_u16_unit(units[i]),
            fold_ascii_u16_unit(units[i + 1]),
            fold_ascii_u16_unit(units[i + 2]),
        ));
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Extracts sorted, deduplicated ASCII-folded 48-bit trigrams from a UTF-8 string.
#[must_use]
pub fn extract_trigrams(text: &str) -> Vec<u64> {
    let units: Vec<u16> = text.encode_utf16().collect();
    extract_trigrams_u16(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_fold_needle_and_glob_edge_cases() {
        let short_needle = prepare_ascii_fold_needle("xy");
        assert!(short_needle.ascii);
        assert!(ascii_fold_contains("abXY", &short_needle));
        assert!(!ascii_fold_contains("abX", &short_needle));
        // Anchor near tail edge case.
        let tail_anchor = prepare_ascii_fold_needle("ax");
        assert!(!ascii_fold_contains("zza", &tail_anchor));
        assert!(ascii_fold_contains("zzAx", &tail_anchor));

        let long_needle = prepare_ascii_fold_needle("RePoRt");
        assert!(long_needle.ascii);
        assert!(ascii_fold_contains("2026_ANNUAL_report.pdf", &long_needle));
        assert!(!ascii_fold_contains("2026_ANNUAL_repo.pdf", &long_needle));

        // UTF-8 haystack with non-ASCII prefix + ASCII match.
        assert!(ascii_fold_contains("Café_Report.md", &long_needle));

        // Surrogate pair '?' matches a single Unicode scalar value.
        assert!(glob_matches("a\u{1F4C4}b", "a?b"));
        assert!(!glob_matches("a\u{1F4C4}b", "a??b"));
        assert!(glob_matches("FastFilesEngine.exe", "fast*engine.???"));
        assert!(!glob_matches("FastFilesEngine.exe", "fast*svc.exe"));
    }

    #[test]
    fn ordinal_unicode_and_u16_parity() {
        assert!(ordinal_contains("Café_Report.md", "café"));
        assert!(!ordinal_contains("Cafe_Report.md", "café"));
        let hay_u16: Vec<u16> = "Café_Report.md".encode_utf16().collect();
        let needle_u16: Vec<u16> = "CAFÉ".encode_utf16().collect();
        assert!(ordinal_contains_u16(&hay_u16, &needle_u16));
    }

    #[test]
    fn char_mask64_and_trigrams_match_indexstore() {
        let m1 = char_mask64("Abc-0123_ .txt");
        let m2 = char_mask64("abc-0123_ .TXT");
        assert_eq!(m1, m2);
        assert_ne!(m1 & (1 << 0), 0); // 'a'
        assert_ne!(m1 & (1 << 26), 0); // '0'
        assert_ne!(m1 & (1 << 27), 0); // '1'
        assert_ne!(m1 & (1 << 36), 0); // '.'
        assert_ne!(m1 & (1 << 37), 0); // '-'
        assert_ne!(m1 & (1 << 38), 0); // '_'
        assert_ne!(m1 & (1 << 39), 0); // ' '
        assert_eq!(char_mask64("café") & (1 << 63), 1 << 63);

        let tris = extract_trigrams("AbCaBc");
        let mut expected = vec![
            pack_trigram_u16(b'a' as u16, b'b' as u16, b'c' as u16),
            pack_trigram_u16(b'b' as u16, b'c' as u16, b'a' as u16),
            pack_trigram_u16(b'c' as u16, b'a' as u16, b'b' as u16),
        ];
        expected.sort_unstable();
        assert_eq!(tris, expected);
        assert!(extract_trigrams("ab").is_empty());
    }

    #[test]
    fn compare_ordinal_ascii_fast_path_matches_win32_exhaustively() {
        // Exhaustive 128x128 single-character parity with Win32 CompareStringOrdinal.
        for a in 0u8..128u8 {
            let sa = [a];
            let a_str = std::str::from_utf8(&sa).expect("ascii");
            let a_u16 = [u16::from(a)];
            for b in 0u8..128u8 {
                let sb = [b];
                let b_str = std::str::from_utf8(&sb).expect("ascii");
                let b_u16 = [u16::from(b)];
                let expected = win32::compare_string_ordinal(&a_u16, &b_u16, true);
                assert_eq!(
                    compare_ordinal(a_str, b_str),
                    expected,
                    "str mismatch for {a:#x} vs {b:#x}"
                );
                assert_eq!(
                    compare_ordinal_u16(&a_u16, &b_u16),
                    expected,
                    "u16 mismatch for {a:#x} vs {b:#x}"
                );
                assert_eq!(
                    compare_ordinal_u16_str(&a_u16, b_str),
                    expected,
                    "u16_str mismatch for {a:#x} vs {b:#x}"
                );
            }
        }

        // Verify uppercase order around [\]^_` vs a-z.
        assert_eq!(compare_ordinal("a", "_"), Ordering::Less);
        assert_eq!(compare_ordinal("z", "["), Ordering::Less);
        assert_eq!(compare_ordinal("file_a", "file[a"), Ordering::Greater);

        // Verify mixed ASCII prefix + non-ASCII suffix parity.
        for &(l, r) in &[
            ("abc_café", "ABC_CAFÉ"),
            ("abc_café", "abc_cafe"),
            ("abc", "abc_café"),
            ("abc_café", "abc"),
        ] {
            let l_u16: Vec<u16> = l.encode_utf16().collect();
            let r_u16: Vec<u16> = r.encode_utf16().collect();
            let expected = win32::compare_string_ordinal(&l_u16, &r_u16, true);
            assert_eq!(compare_ordinal(l, r), expected);
            assert_eq!(compare_ordinal_u16(&l_u16, &r_u16), expected);
            assert_eq!(compare_ordinal_u16_str(&l_u16, r), expected);
        }

        // Verify BMH needle > 255 bytes (clamped u8 shift table).
        let long_needle_str = format!("{}Z", "a".repeat(280));
        let long_hay_match = format!("prefix_{}z_suffix", "A".repeat(280));
        let long_hay_miss = format!("prefix_{}y_suffix", "A".repeat(280));
        let needle = prepare_ascii_fold_needle(&long_needle_str);
        assert!(needle.contains(&long_hay_match));
        assert!(!needle.contains(&long_hay_miss));
        let hay_match_u16: Vec<u16> = long_hay_match.encode_utf16().collect();
        let hay_miss_u16: Vec<u16> = long_hay_miss.encode_utf16().collect();
        assert!(needle.contains_u16(&hay_match_u16, true));
        assert!(!needle.contains_u16(&hay_miss_u16, true));
    }
}
