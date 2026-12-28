//! Gate 2 C3 empirical regression tests for `ff-search`:
//! `ondisk:`/`allocated:`, `SortField::AllocatedSize`, and `regex:` edge cases
//! across owned `Candidate` and borrowed `CandidateView` / `admit_view` paths.

use ff_search::query::{Candidate, CandidateView, FilterRegistry, parse_query};
use ff_search::search::{
    SearchAccumulator, SearchRequest, SearchScope, SortField, execute_search, execute_search_views,
};

fn make_cand(
    name: &str,
    folder: &str,
    size_bytes: u64,
    allocated_bytes: u64,
    allocated_known: bool,
    is_directory: bool,
    id: u64,
) -> Candidate {
    Candidate {
        name: name.to_string(),
        folder: folder.to_string(),
        size_bytes,
        modified_time: 1000 + id,
        is_directory,
        created_time: 500 + id,
        volume_id: 1,
        id,
        parent_id: 5,
        persistent_indexed: true,
        allocated_size_bytes: allocated_bytes,
        allocated_size_known: allocated_known,
        is_hidden: false,
    }
}

fn assert_owned_view_parity(corpus: &[Candidate], query_text: &str, expected_ids: &[u64]) {
    let reg = FilterRegistry::with_defaults();
    let q = parse_query(query_text, reg);
    let mut owned_ids = Vec::new();
    let mut view_ids = Vec::new();
    for c in corpus {
        let mut buf = Vec::new();
        let v = CandidateView::from_candidate(c, &mut buf);
        if q.matches(c) {
            owned_ids.push(c.id);
        }
        if q.matches_view(&v, None) {
            view_ids.push(c.id);
        }
    }
    assert_eq!(
        owned_ids, expected_ids,
        "owned mismatch for query `{query_text}`"
    );
    assert_eq!(
        view_ids, expected_ids,
        "view mismatch for query `{query_text}`"
    );
}

#[test]
fn ondisk_and_allocated_boundary_and_negation_parity() {
    let corpus = vec![
        make_cand("zero_known.bin", r"C:\D", 0, 0, true, false, 1),
        make_cand(
            "unknown_nonzero_hint.bin",
            r"C:\D",
            1024,
            4096,
            false,
            false,
            2,
        ),
        make_cand("unknown_zero.bin", r"C:\D", 512, 0, false, false, 3),
        make_cand("fractional_kib.bin", r"C:\D", 1500, 1536, true, false, 4),
        make_cand("four_kib.bin", r"C:\D", 3000, 4096, true, false, 5),
        make_cand("dir_known_zero", r"C:\D", 0, 0, true, true, 6),
        make_cand(
            "huge_known.bin",
            r"C:\D",
            20 * 1024 * 1024,
            24 * 1024 * 1024,
            true,
            false,
            7,
        ),
    ];

    // Known vs unknown separation (even when unknown has non-zero placeholder bytes).
    assert_owned_view_parity(&corpus, "ondisk:>=0", &[1, 4, 5, 6, 7]);
    assert_owned_view_parity(&corpus, "allocated:>=0", &[1, 4, 5, 6, 7]);
    assert_owned_view_parity(&corpus, "!ondisk:>=0", &[2, 3]);
    assert_owned_view_parity(&corpus, "-allocated:>=0", &[2, 3]);

    // Exact 0, empty alias, fractional units, ranges, and > / <.
    assert_owned_view_parity(&corpus, "ondisk:0", &[1, 6]);
    assert_owned_view_parity(&corpus, "allocated:empty", &[1, 6]);
    assert_owned_view_parity(&corpus, "ondisk:1.5kb", &[4]);
    assert_owned_view_parity(&corpus, "allocated:1kib..4kib", &[4, 5]);
    assert_owned_view_parity(&corpus, "ondisk:>10mb", &[7]);
    assert_owned_view_parity(&corpus, "ondisk:huge", &[7]);
    assert_owned_view_parity(&corpus, "ondisk:<=4096", &[1, 4, 5, 6]);

    // Invalid / overflow / inverted ranges MUST match nothing (never fall back to match-all).
    for invalid in [
        "ondisk:",
        "allocated:",
        "ondisk:>",
        "ondisk:4kb..1kb",
        "allocated:999999999999tb",
        "ondisk:1.",
        "ondisk:abc",
    ] {
        let reg = FilterRegistry::with_defaults();
        let q = parse_query(invalid, reg);
        assert!(
            !q.invalid_filters.is_empty(),
            "expected invalid filter for `{invalid}`"
        );
        assert_owned_view_parity(&corpus, invalid, &[]);
    }
}

#[test]
fn sort_field_allocated_size_unknown_always_last_and_top_n_parity() {
    let reg = FilterRegistry::with_defaults();
    let corpus = vec![
        make_cand("unk_b.dat", r"C:\D", 100, 999_999, false, false, 1),
        make_cand("known_4k.dat", r"C:\D", 500, 4096, true, false, 2),
        make_cand("known_0.dat", r"C:\D", 0, 0, true, false, 3),
        make_cand("unk_a.dat", r"C:\D", 200, 0, false, false, 4),
        make_cand("known_64k.dat", r"C:\D", 50000, 65536, true, false, 5),
        make_cand("known_4k_tie.dat", r"C:\D", 100, 4096, true, false, 6),
    ];

    for desc in [false, true] {
        let full_req = SearchRequest {
            query: parse_query("dat", reg),
            scope: SearchScope::AllIndexedLocations,
            sort_field: SortField::AllocatedSize,
            descending: desc,
            max_results: 0,
            ..Default::default()
        };
        let full = execute_search(&corpus, &full_req, None);
        assert_eq!(full.results.len(), 6);
        // Unknowns MUST sort after all knowns in BOTH ascending and descending order,
        // and tie-break by name ascending (`unk_a.dat` before `unk_b.dat`).
        assert!(full.results[0].candidate.allocated_size_known);
        assert!(full.results[1].candidate.allocated_size_known);
        assert!(full.results[2].candidate.allocated_size_known);
        assert!(full.results[3].candidate.allocated_size_known);
        assert!(!full.results[4].candidate.allocated_size_known);
        assert!(!full.results[5].candidate.allocated_size_known);
        assert_eq!(full.results[4].candidate.name, "unk_a.dat");
        assert_eq!(full.results[5].candidate.name, "unk_b.dat");

        if !desc {
            assert_eq!(full.results[0].candidate.allocated_size_bytes, 0);
            assert_eq!(full.results[1].candidate.id, 2); // known_4k < known_4k_tie
            assert_eq!(full.results[2].candidate.id, 6);
            assert_eq!(full.results[3].candidate.allocated_size_bytes, 65536);
        } else {
            assert_eq!(full.results[0].candidate.allocated_size_bytes, 65536);
            assert_eq!(full.results[1].candidate.id, 2);
            assert_eq!(full.results[2].candidate.id, 6);
            assert_eq!(full.results[3].candidate.allocated_size_bytes, 0);
        }

        // Top-N (max_results = 2, 3, 5) with forward/reverse order & admit_view + execute_search_views.
        for cap in [2usize, 3, 5] {
            let top_req = SearchRequest {
                max_results: cap,
                ..full_req.clone()
            };
            let reversed: Vec<Candidate> = corpus.iter().rev().cloned().collect();
            let top_fwd = execute_search(&corpus, &top_req, None);
            let top_rev = execute_search(&reversed, &top_req, None);

            let mut acc = SearchAccumulator::new(&top_req, None, None);
            for c in &reversed {
                let mut buf = Vec::new();
                let v = CandidateView::from_candidate(c, &mut buf);
                if top_req.query.matches_view(&v, None) && acc.admit_view(&v) {
                    assert!(acc.add_view_matched(c.clone(), None));
                }
            }
            let acc_resp = acc.finish();

            let view_resp = execute_search_views(
                |visit| {
                    for c in &reversed {
                        let mut buf = Vec::new();
                        let v = CandidateView::from_candidate(c, &mut buf);
                        if !visit(&v) {
                            break;
                        }
                    }
                },
                &top_req,
                &|v| reversed.iter().find(|c| c.id == v.id).cloned(),
                None,
                None,
            );

            assert!(top_fwd.truncated);
            assert!(top_rev.truncated);
            assert!(acc_resp.truncated);
            assert!(view_resp.truncated);

            let expected_ids: Vec<u64> =
                full.results[..cap].iter().map(|r| r.candidate.id).collect();
            assert_eq!(
                top_fwd
                    .results
                    .iter()
                    .map(|r| r.candidate.id)
                    .collect::<Vec<_>>(),
                expected_ids
            );
            assert_eq!(
                top_rev
                    .results
                    .iter()
                    .map(|r| r.candidate.id)
                    .collect::<Vec<_>>(),
                expected_ids
            );
            assert_eq!(
                acc_resp
                    .results
                    .iter()
                    .map(|r| r.candidate.id)
                    .collect::<Vec<_>>(),
                expected_ids
            );
            assert_eq!(
                view_resp
                    .results
                    .iter()
                    .map(|r| r.candidate.id)
                    .collect::<Vec<_>>(),
                expected_ids
            );
        }
    }
}

#[test]
fn regex_edge_cases_bounds_anchors_escaping_alternation_and_surrogates() {
    let corpus = vec![
        make_cand("alpha_01.log", r"C:\Logs", 10, 4096, true, false, 1),
        make_cand("BETA_99.TXT", r"C:\Logs", 10, 4096, true, false, 2),
        make_cand(
            "[v1](42)_build.tar.gz",
            r"C:\Build",
            10,
            4096,
            true,
            false,
            3,
        ),
        make_cand("Caf\u{00E9}-Menu.pdf", r"C:\Docs", 10, 4096, true, false, 4),
        make_cand(
            "aaaaaaaaaaaaaaaaaaaaaaaaac",
            r"C:\Stress",
            10,
            4096,
            true,
            false,
            5,
        ),
    ];

    // Case-insensitive anchors, quoted alternation, escaping, Unicode, negation.
    assert_owned_view_parity(&corpus, r#"regex:"^alpha_\d+\.log$""#, &[1]);
    assert_owned_view_parity(&corpus, r#"regex:"^alpha|^beta""#, &[1, 2]);
    assert_owned_view_parity(&corpus, r#"regex:"\[v1\]\(\d+\)""#, &[3]);
    assert_owned_view_parity(&corpus, r#"regex:"caf\u{00E9}""#, &[4]);
    assert_owned_view_parity(&corpus, r#"!regex:"^alpha" ext:log;txt"#, &[2]);

    // Potential catastrophic backtracking pattern on non-matching string must finish rapidly (NFA/DFA).
    assert_owned_view_parity(&corpus, r#"regex:"^(a+)+b$""#, &[]);

    // Exact 256 UTF-16 code units allowed; 257 rejected.
    let reg = FilterRegistry::with_defaults();
    let max_ok = format!("regex:{}", "a".repeat(256));
    let parsed_ok = parse_query(&max_ok, reg);
    assert!(parsed_ok.invalid_filters.is_empty());

    let too_long = format!("regex:{}", "a".repeat(257));
    let parsed_bad = parse_query(&too_long, reg);
    assert_eq!(parsed_bad.invalid_filters, vec!["regex"]);
    assert_owned_view_parity(&corpus, &too_long, &[]);

    // Non-BMP char (2 UTF-16 code units) pushing UTF-16 len to 257 must be rejected even though char len is 256.
    let surrogate_pair_257 = format!("regex:{}\u{1F4C4}", "a".repeat(255));
    assert_eq!(
        surrogate_pair_257
            .strip_prefix("regex:")
            .unwrap()
            .encode_utf16()
            .count(),
        257
    );
    let parsed_surrogate = parse_query(&surrogate_pair_257, reg);
    assert_eq!(parsed_surrogate.invalid_filters, vec!["regex"]);

    // Invalid regex syntax and empty regex must match 0 entries.
    for bad in ["regex:", "regex:[unclosed", "regex:(?P<bad", "regex:*"] {
        let q = parse_query(bad, reg);
        assert_eq!(
            q.invalid_filters,
            vec!["regex"],
            "expected invalid for `{bad}`"
        );
        assert_owned_view_parity(&corpus, bad, &[]);
    }

    // Unpaired UTF-16 surrogate in CandidateView name must not panic and must match replacement char / dot.
    let raw_u16 = [0xD800u16, b'_' as u16, b'x' as u16];
    let view = CandidateView {
        name: &raw_u16,
        folder: r"C:\Bad",
        name_is_ascii: false,
        ..Default::default()
    };
    let q_dot = parse_query(r#"regex:"^._x$""#, reg);
    assert!(q_dot.matches_view(&view, None));
}
