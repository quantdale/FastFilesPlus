//! Black-box acceptance and regression tests for `ff-search`.
//!
//! Ports all `SearchTests.cpp` scenarios: path helpers, ordinal matching,
//! `AsciiFoldNeedle` (anchor + BMH), surrogate-aware `glob_matches`, all query
//! filters & macros, boolean OR/NOT/quotes, incomplete-filter 0-match guard,
//! `ondisk:`/`allocated:` unknown exclusion, `SortField::AllocatedSize`
//! unknown-always-last in asc & desc, bounded top-N heap + `admit_view` parity,
//! cooperative cancellation, `reconstruct_path`, and `SearchHistory` atomic TSV.

use std::cell::Cell;

use ff_protocol::ui_protocol::K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS;
use ff_search::history::SearchHistory;
use ff_search::needle::{
    ascii_fold_contains, glob_matches, ordinal_contains, ordinal_equal, prepare_ascii_fold_needle,
};
use ff_search::path::{leaf_name, parent_path, same_volume, volume_id};
use ff_search::query::{Candidate, CandidateView, FilterRegistry, parse_query};
use ff_search::search::{
    MatchTier, SearchAccumulator, SearchRequest, SearchScope, SortField, classify_match,
    classify_match_view, execute_search, folder_noise_penalty, reconstruct_path,
};
use tempfile::tempdir;

const K_DAY_TICKS: u64 = 24 * 60 * 60 * 10_000_000;

fn make_candidate(
    name: &str,
    folder: &str,
    size_bytes: u64,
    allocated_bytes: u64,
    allocated_known: bool,
    is_directory: bool,
    id: u64,
) -> Candidate {
    Candidate {
        name: name.to_owned(),
        folder: folder.to_owned(),
        size_bytes,
        modified_time: 1000 + id,
        is_directory,
        created_time: 500 + id,
        volume_id: 1,
        id,
        parent_id: 0,
        persistent_indexed: true,
        allocated_size_bytes: allocated_bytes,
        allocated_size_known: allocated_known,
        is_hidden: false,
    }
}

fn check_parity(corpus: &[Candidate], query_text: &str, expected_ids: &[u64]) {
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
    assert_eq!(owned_ids, expected_ids, "owned mismatch for `{query_text}`");
    assert_eq!(view_ids, expected_ids, "view mismatch for `{query_text}`");
}

#[test]
fn path_helpers_drive_unc_and_extended_length_roots() {
    assert_eq!(parent_path(r"C:\Users\Alice\file.txt"), r"C:\Users\Alice");
    assert_eq!(parent_path(r"C:\Users\"), r"C:\");
    assert_eq!(parent_path(r"C:\"), "");
    assert_eq!(parent_path(r"\\?\C:\"), "");
    assert_eq!(parent_path(r"\\?\C:\Dir\Sub"), r"\\?\C:\Dir");
    assert_eq!(parent_path(r"\\server\share"), "");
    assert_eq!(parent_path(r"\\server\share\sub"), r"\\server\share");
    assert_eq!(parent_path(r"\\?\UNC\server\share"), "");
    assert_eq!(
        parent_path(r"\\?\UNC\server\share\sub"),
        r"\\?\UNC\server\share"
    );

    assert_eq!(leaf_name(r"C:\Users\Alice\"), "Alice");
    assert_eq!(leaf_name(r"C:\"), r"C:\");
    assert_eq!(leaf_name(r"\\server\share"), r"\\server\share");

    assert!(same_volume(r"c:\a\b", r"\\?\C:\x\y"));
    assert!(!same_volume(r"C:\a", r"D:\a"));
    assert!(same_volume(r"\\Srv\Share\a", r"\\?\UNC\srv\share\b"));
    assert_eq!(volume_id(r"c:\foo"), volume_id(r"\\?\C:\bar"));
}

#[test]
fn filters_negation_or_quotes_regex_and_view_parity() {
    let corpus = vec![
        make_candidate(
            "DesignDoc.pdf",
            r"C:\Work\Specs",
            2048,
            4096,
            true,
            false,
            1,
        ),
        make_candidate("EmptyKnown.txt", r"C:\Work\Notes", 0, 0, true, false, 2),
        make_candidate(
            "UnknownAlloc.txt",
            r"C:\Work\Notes",
            512,
            0,
            false,
            false,
            3,
        ),
        make_candidate(
            "temp_cache.tmp",
            r"C:\Work\Build",
            8192,
            8192,
            true,
            false,
            4,
        ),
        make_candidate("SubFolder", r"C:\Work", 0, 0, true, true, 5),
        make_candidate(
            "Caf\u{00E9}_Report.md",
            r"C:\Work\Docs",
            1500,
            4096,
            true,
            false,
            6,
        ),
        make_candidate(
            "My Design Notes.txt",
            r"C:\Work\Docs",
            256,
            4096,
            true,
            false,
            7,
        ),
    ];

    check_parity(&corpus, "ext:pdf size:>1kb", &[1]);
    check_parity(&corpus, "ext:txt !empty", &[3, 7]);
    // ondisk:/allocated: MUST evaluate to false when allocated_size_known is false (id=3).
    check_parity(&corpus, "ondisk:>=0", &[1, 2, 4, 5, 6, 7]);
    check_parity(&corpus, "allocated:>=0", &[1, 2, 4, 5, 6, 7]);
    check_parity(&corpus, "ondisk:0", &[2, 5]);
    check_parity(&corpus, "ondisk:4096..8192", &[1, 4, 6, 7]);
    check_parity(&corpus, "is:folder", &[5]);
    check_parity(&corpus, "is:file size:0", &[2]);
    check_parity(&corpus, "is:empty", &[2]);
    check_parity(&corpus, "design OR caf\u{00E9}", &[1, 6, 7]);
    check_parity(&corpus, r#""My Design Notes""#, &[7]);
    check_parity(&corpus, "folder:notes ext:txt", &[2, 3]);
    check_parity(&corpus, "path:Work\\Build", &[4]);
    check_parity(&corpus, "name:DesignDoc", &[1]);
    check_parity(&corpus, "temp* -ext:pdf", &[4]);
    check_parity(&corpus, r#"regex:"^design.*\.pdf$""#, &[1]);

    // created: and modified:/dm:/date: filters.
    let mut dated = vec![
        make_candidate("recent.log", r"C:\Logs", 100, 4096, true, false, 1),
        make_candidate("old.log", r"C:\Logs", 100, 4096, true, false, 2),
    ];
    let now_ft = {
        use std::time::{SystemTime, UNIX_EPOCH};
        const UNIX_TO_FILETIME: u64 = 116_444_736_000_000_000;
        let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        UNIX_TO_FILETIME + d.as_secs() * 10_000_000
    };
    dated[0].modified_time = now_ft;
    dated[0].created_time = now_ft;
    dated[1].modified_time = now_ft - 20 * K_DAY_TICKS;
    dated[1].created_time = now_ft - 20 * K_DAY_TICKS;
    check_parity(&dated, "dm:today", &[1]);
    check_parity(&dated, "modified:today..today", &[1]);
    check_parity(&dated, "date:last7days", &[1]);
    check_parity(&dated, "created:today", &[1]);
    check_parity(&dated, "!dm:today", &[2]);

    // Unrecognized key & invalid filter diagnostics.
    let reg = FilterRegistry::with_defaults();
    let bad = parse_query("boguskey:123 size:notanumber", reg);
    assert_eq!(bad.unrecognized_keys.len(), 1);
    assert_eq!(bad.invalid_filters.len(), 1);
}

#[test]
fn multi_ext_size_buckets_macros_kind_drive_and_incomplete_filter_guard() {
    let reg = FilterRegistry::with_defaults();
    let ext_corpus = vec![
        make_candidate("clip.mp4", r"C:\Media", 100, 4096, true, false, 1),
        make_candidate("movie.MKV", r"C:\Media", 200, 4096, true, false, 2),
        make_candidate("intro.mov", r"C:\Media", 300, 4096, true, false, 3),
        make_candidate("readme.txt", r"C:\Media", 50, 4096, true, false, 4),
        make_candidate("sample.avi", r"C:\Media", 400, 4096, true, false, 5),
    ];
    check_parity(&ext_corpus, "ext:mp4;*.mkv,.mov", &[1, 2, 3]);
    check_parity(&ext_corpus, "!ext:mp4;*.mkv,.mov", &[4, 5]);

    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    let size_corpus = vec![
        make_candidate("s_empty.bin", r"C:\S", 0, 0, true, false, 1),
        make_candidate("s_tiny.bin", r"C:\S", 5 * KIB, 8 * KIB, true, false, 2),
        make_candidate("s_small.bin", r"C:\S", 50 * KIB, 52 * KIB, true, false, 3),
        make_candidate(
            "s_medium.bin",
            r"C:\S",
            512 * KIB,
            512 * KIB,
            true,
            false,
            4,
        ),
        make_candidate("s_large.bin", r"C:\S", 4 * MIB, 4 * MIB, true, false, 5),
        make_candidate("s_huge.bin", r"C:\S", 64 * MIB, 64 * MIB, true, false, 6),
        make_candidate(
            "s_gigantic.bin",
            r"C:\S",
            200 * MIB,
            200 * MIB,
            true,
            false,
            7,
        ),
    ];
    check_parity(&size_corpus, "size:empty", &[1]);
    check_parity(&size_corpus, "size:tiny", &[2]);
    check_parity(&size_corpus, "size:large", &[5]);
    check_parity(&size_corpus, "size:huge", &[6]);
    check_parity(&size_corpus, "size:1kb..1mb", &[2, 3, 4]);
    check_parity(&size_corpus, "size:4mb..64mb", &[5, 6]);

    let macro_corpus = vec![
        make_candidate("SrcDir", r"C:\Repo", 0, 0, true, true, 1),
        make_candidate("demo.mp4", r"C:\Media", 1024, 4096, true, false, 2),
        make_candidate("photo.PNG", r"C:\Media", 2048, 4096, true, false, 3),
        make_candidate("spec.pdf", r"C:\Docs", 3072, 4096, true, false, 4),
        make_candidate(
            "SearchPanel.cpp",
            r"C:\Repo\src\ui",
            4096,
            4096,
            true,
            false,
            5,
        ),
        make_candidate("bundle.zip", r"C:\Releases", 8192, 8192, true, false, 6),
        make_candidate(
            "FastFiles.exe",
            r"C:\Releases",
            16384,
            16384,
            true,
            false,
            7,
        ),
    ];

    assert!(!parse_query("folder:", reg).requires_folder);
    check_parity(&macro_corpus, "folder:", &[1]);
    check_parity(&macro_corpus, "dir:", &[1]);
    check_parity(&macro_corpus, "dir:src", &[1]);
    check_parity(&macro_corpus, "file:", &[2, 3, 4, 5, 6, 7]);
    check_parity(&macro_corpus, "file:panel", &[5]);
    check_parity(&macro_corpus, "video:", &[2]);
    check_parity(&macro_corpus, "pic:", &[3]);
    check_parity(&macro_corpus, "kind:image", &[3]);
    check_parity(&macro_corpus, "doc:", &[4]);
    check_parity(&macro_corpus, "code:", &[5]);
    check_parity(&macro_corpus, "code:search", &[5]);
    check_parity(&macro_corpus, "zip:", &[6]);
    check_parity(&macro_corpus, "exe:", &[7]);
    check_parity(&macro_corpus, "!folder:", &[2, 3, 4, 5, 6, 7]);
    check_parity(&macro_corpus, "file: !code: !exe:", &[2, 3, 4, 6]);

    // Incomplete-filter 0-match guard.
    for incomplete in ["ext:", "size:>", "dm:", "kind:", "ext: OR size:>"] {
        let q = parse_query(incomplete, reg);
        assert!(!q.invalid_filters.is_empty());
        for c in &macro_corpus {
            let mut buf = Vec::new();
            let v = CandidateView::from_candidate(c, &mut buf);
            assert!(!q.matches(c));
            assert!(!q.matches_view(&v, None));
        }
    }

    // Bare drive & relative path tokens.
    let path_corpus = vec![
        make_candidate(
            "SearchPanel.cpp",
            r"C:\Repo\src\ui",
            4096,
            4096,
            true,
            false,
            1,
        ),
        make_candidate(
            "SearchPanel.cpp",
            r"C:\Repo\src\engine",
            4096,
            4096,
            true,
            false,
            2,
        ),
        make_candidate("README.md", r"D:\Repo\src\ui", 512, 4096, true, false, 3),
        make_candidate("Notes.txt", r"c:\Users\Alice", 256, 4096, true, false, 4),
    ];
    check_parity(&path_corpus, "c:", &[1, 2, 4]);
    check_parity(&path_corpus, "d:", &[3]);
    check_parity(&path_corpus, "!c:", &[3]);
    check_parity(&path_corpus, r"src\ui\SearchPanel", &[1]);
    check_parity(&path_corpus, "src/ui/SearchPanel", &[1]);
    check_parity(&path_corpus, "src/ui/README", &[3]);
}

#[test]
fn ascii_fold_needle_ordinal_and_surrogate_aware_glob_matches() {
    let short_needle = prepare_ascii_fold_needle("xy");
    assert!(short_needle.ascii);
    assert!(ascii_fold_contains("abXY", &short_needle));
    assert!(!ascii_fold_contains("abX", &short_needle));

    let long_needle = prepare_ascii_fold_needle("RePoRt");
    assert!(long_needle.ascii);
    assert!(ascii_fold_contains("2026_ANNUAL_report.pdf", &long_needle));
    assert!(!ascii_fold_contains("2026_ANNUAL_repo.pdf", &long_needle));

    assert!(ordinal_equal("Caf\u{00E9}", "caf\u{00E9}"));
    assert!(ordinal_contains("Caf\u{00E9}_Report.md", "CAF\u{00C9}"));

    // Surrogate pair '?' matches a single Unicode code point (not two).
    assert!(glob_matches("a\u{1F4C4}b", "a?b"));
    assert!(!glob_matches("a\u{1F4C4}b", "a??b"));
    assert!(glob_matches("FastFilesEngine.exe", "fast*engine.???"));
    assert!(!glob_matches("FastFilesEngine.exe", "fast*svc.exe"));
}

#[test]
fn scopes_match_tiers_noise_penalty_top_n_heap_and_admit_view() {
    let reg = FilterRegistry::with_defaults();

    // MatchTier parity
    let tier_cases = [
        ("engine.exe", MatchTier::Exact),
        ("engine_core.cpp", MatchTier::Prefix),
        ("fast_engine.cpp", MatchTier::WordBoundary),
        ("fast-engine.cpp", MatchTier::WordBoundary),
        ("fast engine.cpp", MatchTier::WordBoundary),
        ("fast.engine.cpp", MatchTier::WordBoundary),
        ("FastFilesEngine.exe", MatchTier::WordBoundary),
        ("preengine.cpp", MatchTier::Substring),
        ("MYENGINE.exe", MatchTier::Substring),
        ("unrelated.txt", MatchTier::PathOnly),
    ];
    for (name, expected) in tier_cases {
        let c = make_candidate(name, r"C:\Work", 100, 4096, true, false, 1);
        let mut buf = Vec::new();
        let v = CandidateView::from_candidate(&c, &mut buf);
        assert_eq!(classify_match(&c, "engine"), expected);
        assert_eq!(classify_match_view(v.name, "engine"), expected);
    }

    // Scope component boundary & trailing backslash
    let scope_corpus = vec![
        make_candidate("app.exe", r"C:\App", 100, 4096, true, false, 1),
        make_candidate("app_config.json", r"C:\App\Sub", 100, 4096, true, false, 2),
        make_candidate("my_app_tool.bin", r"C:\AppData", 100, 4096, true, false, 3),
        Candidate {
            persistent_indexed: false,
            ..make_candidate("degraded_app.txt", r"C:\App", 100, 0, false, false, 4)
        },
    ];
    let scope_req = SearchRequest {
        query: parse_query("app", reg),
        scope: SearchScope::CurrentFolderAndSubfolders,
        scope_path: r"C:\App\".to_owned(),
        persistent_only: true,
        ..Default::default()
    };
    let scope_resp = execute_search(&scope_corpus, &scope_req, None);
    assert_eq!(scope_resp.results.len(), 2);
    assert_eq!(scope_resp.results[0].candidate.id, 1);
    assert_eq!(scope_resp.results[1].candidate.id, 2);

    // Folder noise penalty
    assert_eq!(folder_noise_penalty(r"C:\Windows\WinSxS\amd64"), 1);
    assert_eq!(folder_noise_penalty(r"C:\Proj\node_modules\pkg"), 1);
    assert_eq!(folder_noise_penalty(r"C:\Proj\.git\hooks"), 1);
    assert_eq!(folder_noise_penalty(r"C:\Proj\src"), 0);

    // AllocatedSize unknown-always-last in BOTH asc and desc + bounded top-N + admit_view parity.
    let items = vec![
        make_candidate("item_a.dat", r"C:\D", 500, 0, false, false, 1),
        make_candidate("item_b.dat", r"C:\D", 100, 4096, true, false, 2),
        make_candidate("item_c.dat", r"C:\D", 900, 0, true, false, 3),
        make_candidate("item_d.dat", r"C:\D", 300, 16384, true, false, 4),
        make_candidate("item_e.dat", r"C:\D", 700, 8192, true, false, 5),
        make_candidate("item_f.dat", r"C:\D", 200, 0, false, false, 6),
    ];

    for desc in [false, true] {
        let full_req = SearchRequest {
            query: parse_query("item", reg),
            sort_field: SortField::AllocatedSize,
            descending: desc,
            ..Default::default()
        };
        let full_resp = execute_search(&items, &full_req, None);
        assert_eq!(full_resp.results.len(), 6);
        for i in 0..4 {
            assert!(full_resp.results[i].candidate.allocated_size_known);
        }
        assert!(!full_resp.results[4].candidate.allocated_size_known);
        assert!(!full_resp.results[5].candidate.allocated_size_known);
        if !desc {
            assert_eq!(full_resp.results[0].candidate.allocated_size_bytes, 0);
            assert_eq!(full_resp.results[3].candidate.allocated_size_bytes, 16384);
        } else {
            assert_eq!(full_resp.results[0].candidate.allocated_size_bytes, 16384);
            assert_eq!(full_resp.results[3].candidate.allocated_size_bytes, 0);
        }

        let top_req = SearchRequest {
            max_results: 3,
            ..full_req
        };
        let top_fwd = execute_search(&items, &top_req, None);
        let reversed: Vec<Candidate> = items.iter().rev().cloned().collect();
        let top_rev = execute_search(&reversed, &top_req, None);
        assert!(top_fwd.truncated);
        assert!(top_rev.truncated);

        let mut acc = SearchAccumulator::new(&top_req, None, None);
        for c in &reversed {
            let mut buf = Vec::new();
            let v = CandidateView::from_candidate(c, &mut buf);
            if !top_req.query.matches_view(&v, None) {
                continue;
            }
            if !acc.admit_view(&v) {
                continue;
            }
            assert!(acc.add_view_matched(c.clone(), None));
        }
        let acc_resp = acc.finish();
        assert_eq!(acc_resp.results.len(), 3);
        assert!(acc_resp.truncated);

        for i in 0..3 {
            assert_eq!(
                top_fwd.results[i].candidate.id,
                full_resp.results[i].candidate.id
            );
            assert_eq!(
                top_rev.results[i].candidate.id,
                full_resp.results[i].candidate.id
            );
            assert_eq!(
                acc_resp.results[i].candidate.id,
                full_resp.results[i].candidate.id
            );
        }
    }
}

#[test]
fn cancellation_path_reconstruction_and_atomic_tsv_history() {
    let reg = FilterRegistry::with_defaults();
    let items: Vec<Candidate> = (1..=20)
        .map(|i| make_candidate("match.txt", r"C:\D", i, i, true, false, i))
        .collect();
    let req = SearchRequest {
        query: parse_query("match", reg),
        chunk_size: 4,
        ..Default::default()
    };
    let checks = Cell::new(0usize);
    let cancel_fn = || {
        let next = checks.get() + 1;
        checks.set(next);
        next >= 2
    };
    let cancelled = execute_search(&items, &req, Some(&cancel_fn));
    assert!(cancelled.cancelled);
    assert!(cancelled.results.is_empty());
    assert!(cancelled.candidates_visited < items.len());

    let tree = vec![
        Candidate {
            is_directory: true,
            parent_id: 1,
            ..make_candidate("C:", "", 0, 0, true, true, 1)
        },
        Candidate {
            is_directory: true,
            parent_id: 1,
            ..make_candidate("Work", "", 0, 0, true, true, 2)
        },
        Candidate {
            parent_id: 2,
            ..make_candidate("Doc.txt", "", 10, 10, true, false, 3)
        },
        Candidate {
            is_directory: true,
            parent_id: 11,
            ..make_candidate("CycleA", "", 0, 0, true, true, 10)
        },
        Candidate {
            is_directory: true,
            parent_id: 10,
            ..make_candidate("CycleB", "", 0, 0, true, true, 11)
        },
    ];
    let ok = reconstruct_path(&tree, 2);
    assert!(ok.complete);
    assert_eq!(ok.segments, vec!["C:", "Work", "Doc.txt"]);

    let cycle = reconstruct_path(&tree, 3);
    assert!(!cycle.complete);
    assert_ne!(cycle.unresolved_parent_id, 0);

    // SearchHistory in-memory & atomic TSV persistence.
    let dir = tempdir().expect("tempdir");
    let history_path = dir.path().join("sub").join("search_history.tsv");

    let mut history = SearchHistory::new(true);
    assert!(history.load(&history_path));
    assert!(history.queries().is_empty());

    assert!(history.record("alpha", &history_path, 2));
    assert!(history.record("beta", &history_path, 2));
    assert!(history.record("ALPHA", &history_path, 2));
    assert_eq!(history.queries(), &["ALPHA", "beta"]);
    assert!(history.record("gamma", &history_path, 2));
    assert_eq!(history.queries(), &["gamma", "ALPHA"]);

    let mut reloaded = SearchHistory::new(true);
    assert!(reloaded.load(&history_path));
    assert_eq!(reloaded.queries(), &["gamma", "ALPHA"]);

    reloaded.set_recording_enabled(false);
    assert!(!reloaded.record_query("delta", 2));
    assert_eq!(reloaded.queries().len(), 2);

    let too_long = "q".repeat(K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize + 1);
    assert!(!reloaded.record(too_long, &history_path, 10));

    assert!(reloaded.clear(&history_path));
    assert!(!history_path.exists());
}
