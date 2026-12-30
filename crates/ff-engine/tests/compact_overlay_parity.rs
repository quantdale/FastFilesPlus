//! After a few entries change, a search answers from the published compact index plus the
//! changed rows. These tests drive the same commits through a pipeline that has an index and one
//! that never does, and require identical responses.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use ff_engine::index_pipeline::{CompactTestHooks, IndexPipeline, SearchTimings};
use ff_indexstore::identity::{VolumeKey, VolumeRowId};
use ff_protocol::records::{
    K_USN_FIELD_MASK_ALL, MftRecordFixedV2, MftRecordV2, UsnDeltaFixedV2, UsnDeltaV2,
};
use ff_protocol::settings::{DirectoryRule, VolumeSetting};
use ff_protocol::ui_protocol::{IndexedSearchRequest, IndexedSearchResponse, IndexedSearchStatus};
use tempfile::TempDir;

const CREATE: u32 = 0x0000_0100;
const DELETE: u32 = 0x0000_0200;
const RENAME: u32 = 0x0000_2000;
const HIDDEN: u32 = 0x02;
const DIRECTORY: u32 = 0x10;
const ARCHIVE: u32 = 0x20;

const ALL: u8 = 3;
const FOLDER: u8 = 0;
const SUBTREE: u8 = 1;

#[derive(Clone)]
struct Entry {
    frn: u64,
    parent: u64,
    name: String,
    size: u64,
    modified: u64,
    attributes: u32,
}

impl Entry {
    fn file(frn: u64, parent: u64, name: &str) -> Self {
        Self {
            frn,
            parent,
            name: name.to_owned(),
            size: 100 + frn * 37 % 9_000,
            modified: 132_000_000_000_000_000 + frn * 1_000_000_007 % 9_000_000_000_000,
            attributes: ARCHIVE,
        }
    }

    fn dir(frn: u64, parent: u64, name: &str) -> Self {
        Self {
            attributes: DIRECTORY,
            ..Self::file(frn, parent, name)
        }
    }

    fn mft(&self) -> MftRecordV2 {
        let file_name: Vec<u16> = self.name.encode_utf16().collect();
        MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: self.frn,
                parent_file_reference_number: self.parent,
                creation_time: self.modified - 500,
                last_modified_time: self.modified,
                last_access_time: self.modified,
                size_bytes: self.size,
                allocated_size_bytes: self.size,
                file_attributes: self.attributes,
                file_name_length_chars: file_name.len() as u16,
            },
            file_name,
        }
    }

    fn usn(&self, reason: u32) -> UsnDeltaV2 {
        let mft = self.mft();
        UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                file_reference_number: self.frn,
                parent_file_reference_number: self.parent,
                usn: 1,
                reason,
                file_attributes: self.attributes,
                size_bytes: self.size,
                timestamp: self.modified,
                creation_time: mft.fixed.creation_time,
                last_modified_time: self.modified,
                last_access_time: self.modified,
                field_mask: K_USN_FIELD_MASK_ALL,
                file_name_length_chars: mft.fixed.file_name_length_chars,
            },
            file_name: mft.file_name,
        }
    }
}

/// The same commits applied with and without a compact index.
struct Pair {
    _tmp: TempDir,
    indexed: Arc<IndexPipeline>,
    plain: IndexPipeline,
    volume: VolumeRowId,
}

impl Pair {
    fn new(entries: &[Entry]) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let open = |name: &str| {
            let pipe = IndexPipeline::new();
            assert!(pipe.open(&tmp.path().join(name).to_string_lossy(), None));
            let volume = pipe.resolve_volume(&VolumeKey::new([0x0B; 16], 0x0B));
            assert!(pipe.set_volume_available(volume, true, 1));
            pipe.set_volume_rules(volume, setting(Vec::new()));
            let records: Vec<_> = entries.iter().map(Entry::mft).collect();
            assert!(pipe.apply_mft_batch_v2(volume, &records));
            assert!(pipe.mark_scan_complete(volume));
            // The state after a restart, in which the read plane streams from SQLite.
            pipe.unload_volume_from_projection(volume);
            (pipe, volume)
        };
        let (indexed, volume) = open("indexed.db");
        let (plain, plain_volume) = open("plain.db");
        assert_eq!(volume, plain_volume);
        assert!(indexed.rebuild_compact_index(None));
        Self {
            _tmp: tmp,
            indexed: Arc::new(indexed),
            plain,
            volume,
        }
    }

    fn commit(&self, changes: &[UsnDeltaV2]) {
        for pipe in [&*self.indexed, &self.plain] {
            assert!(pipe.apply_usn_batch_v2(self.volume, changes));
        }
    }

    /// Compares every request and returns how many the compact index answered.
    #[track_caller]
    fn compare(&self, requests: &[IndexedSearchRequest]) -> usize {
        let mut from_index = 0;
        for request in requests {
            let mut timings = SearchTimings::default();
            let actual = self
                .indexed
                .search_indexed(request, Some(&mut timings), None);
            let expected = self.plain.search_indexed(request, None, None);
            assert_eq!(expected.status, IndexedSearchStatus::Completed);
            assert_same(&actual, &expected, request);
            from_index += usize::from(timings.filename_index_used);
        }
        from_index
    }
}

fn setting(rules: Vec<DirectoryRule>) -> VolumeSetting {
    VolumeSetting {
        key: r"C:\".to_owned(),
        enabled: true,
        rules,
    }
}

#[track_caller]
fn assert_same(
    actual: &IndexedSearchResponse,
    expected: &IndexedSearchResponse,
    request: &IndexedSearchRequest,
) {
    let context = format!(
        "query {:?} scope {} {:?} sort {} descending {} limit {}",
        String::from_utf16_lossy(&request.query),
        request.scope,
        String::from_utf16_lossy(&request.scope_path),
        request.sort_field,
        request.descending,
        request.max_results
    );
    let names = |r: &IndexedSearchResponse| -> Vec<(u64, String)> {
        r.candidates
            .iter()
            .map(|c| {
                (
                    c.id,
                    String::from_utf16_lossy(&c.folder) + "|" + &String::from_utf16_lossy(&c.name),
                )
            })
            .collect()
    };
    assert_eq!(names(actual), names(expected), "{context}");
    assert_eq!(actual, expected, "{context}");
}

fn request(query: &str, scope: u8, scope_path: &str, sort: u8, limit: u32) -> IndexedSearchRequest {
    IndexedSearchRequest {
        request_id: 1,
        scope,
        sort_field: sort,
        descending: false,
        max_results: limit,
        query: query.encode_utf16().collect(),
        scope_path: scope_path.encode_utf16().collect(),
    }
}

/// Every kind of query, in each scope, sort order and direction, with and without truncation.
fn request_matrix(scopes: &[(u8, &str)]) -> Vec<IndexedSearchRequest> {
    let queries = [
        "a",
        "re",
        "report",
        "report 2",
        "ext:txt",
        "ext:txt;log",
        "*.log",
        "re*t",
        "regex:^r.*[0-9]",
        "fuzzy:rpt",
        "-report ext:txt",
        "report OR note",
        "size:>4kb",
        "is:folder",
        "is:hidden",
        "path:sub",
        "é",
        "résumé",
        "kind:document",
        "date:>2020-01-01",
        "nothing_matches_this",
    ];
    let mut out = Vec::new();
    for (i, query) in queries.iter().enumerate() {
        for &(scope, path) in scopes {
            for sort in 0..=4u8 {
                let mut r = request(
                    query,
                    scope,
                    path,
                    sort,
                    [1, 7, 500][(i + sort as usize) % 3],
                );
                r.descending = (i + sort as usize) % 2 == 1;
                out.push(r);
            }
        }
    }
    out
}

/// A small deterministic generator (SplitMix64).
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn name(&mut self) -> String {
        let stem = [
            "report",
            "Report",
            "REPORT",
            "note",
            "résumé",
            "Área",
            "data",
            "a",
            "İstanbul",
            "re",
            "日本語",
        ][self.below(11)];
        let sep = ["", " ", "_", "-", "."][self.below(5)];
        let ext = [".txt", ".log", ".TXT", ".rs", "", ".tar.gz"][self.below(6)];
        format!("{stem}{sep}{}{ext}", self.below(40))
    }
}

fn corpus(rng: &mut Rng) -> Vec<Entry> {
    let mut entries = vec![Entry::dir(5, 5, "C:")];
    for d in 0..24u64 {
        let parent = if d < 4 {
            5
        } else {
            100 + rng.below(d as usize) as u64
        };
        entries.push(Entry::dir(100 + d, parent, &format!("Sub{d}")));
    }
    for f in 0..500u64 {
        let mut file = Entry::file(1_000 + f, 100 + rng.below(20) as u64, &rng.name());
        if f % 11 == 0 {
            file.attributes |= HIDDEN;
        }
        entries.push(file);
    }
    entries
}

/// A drive is not a search result, whichever path answers.
#[test]
fn drives_are_not_search_results() {
    let pair = Pair::new(&[Entry::dir(5, 5, "C:"), Entry::dir(100, 5, "Sub")]);
    let requests: Vec<_> = ["is:folder", "C:", "*", "regex:."]
        .iter()
        .map(|query| request(query, ALL, "", 0, 100))
        .collect();
    assert_eq!(pair.compare(&requests), requests.len());
    pair.commit(&[
        Entry::dir(101, 5, "Sub2").usn(CREATE),
        Entry::dir(5, 5, "C:").usn(CREATE),
    ]);
    assert_eq!(pair.compare(&requests), requests.len());
    let found = pair.plain.search_indexed(&requests[0], None, None);
    assert_eq!(found.candidates.len(), 2);

    // Entries held in memory, as right after a scan.
    let tmp = TempDir::new().expect("tempdir");
    let pipe = IndexPipeline::new();
    assert!(pipe.open(&tmp.path().join("hot.db").to_string_lossy(), None));
    let volume = pipe.resolve_volume(&VolumeKey::new([0x0B; 16], 0x0B));
    assert!(pipe.set_volume_available(volume, true, 1));
    let records = [
        Entry::dir(5, 5, "C:").mft(),
        Entry::dir(100, 5, "Sub").mft(),
    ];
    pipe.set_volume_rules(volume, setting(Vec::new()));
    assert!(pipe.apply_mft_batch_v2(volume, &records));
    let found = pipe.search_indexed(&requests[0], None, None);
    assert_eq!(found.candidates.len(), 1);
}

/// Names on which a shortcut of the compact index once disagreed with the read plane: folders
/// and dotfiles with an extension, extensions with unusual characters, and names in which the
/// byte after a match differs from the search term by one.
#[test]
fn unusual_names_match_the_read_plane() {
    let mut entries = vec![Entry::dir(5, 5, "C:"), Entry::dir(100, 5, "src.rs")];
    let names = [
        "main.rs",
        "MAIN.RS",
        ".rs",
        ".gitignore",
        "list.c++",
        "list.c",
        "a.7z",
        "b.x-y",
        "c.averyveryverylongextensionname",
        "no_extension",
        "trailing.",
        "archive.tar.gz",
        "photo.é",
        "translation.txt",
        "moon.txt",
        "book_on_noon.txt",
        "nnoonnoo.txt",
        "ooonnnonon.txt",
    ];
    for (i, name) in names.iter().enumerate() {
        entries.push(Entry::file(1_000 + i as u64, 100, name));
        entries.push(Entry::dir(2_000 + i as u64, 5, &format!("dir {name}")));
    }
    // Enough distinct extensions to need more than one lookup page, none of them special.
    for i in 0..300u64 {
        entries.push(Entry::file(5_000 + i, 100, &format!("filler{i}.ext{i}")));
    }
    let pair = Pair::new(&entries);
    let mut requests = Vec::new();
    for query in [
        "ext:rs",
        "*.rs",
        "ext:rs is:folder",
        "ext:rs is:file",
        "-ext:rs a",
        "ext:gitignore",
        "ext:c++",
        "ext:c;c++",
        "ext:c++;txt",
        "ext:x-y",
        "ext:averyveryverylongextensionname",
        "ext:é",
        "ext:c;é",
        "ext:rs ext:c",
        "ext:gz",
        "*.tar.gz",
        "kind:code",
        "oo",
        "on",
        "no",
        "nn",
        "noo",
        "onn",
        "nono",
    ] {
        for (scope, path) in [(ALL, ""), (SUBTREE, r"C:\src.rs"), (FOLDER, r"C:\")] {
            for limit in [3, 500] {
                requests.push(request(query, scope, path, 0, limit));
            }
        }
    }
    assert_eq!(pair.compare(&requests), requests.len());
}

/// Nested include and exclude rules, on folders, files and the whole drive, give the results of
/// the read plane, before and after files change.
#[test]
fn indexing_rules_match_the_read_plane() {
    let entries = vec![
        Entry::dir(5, 5, "C:"),
        Entry::dir(10, 5, "Work"),
        Entry::file(11, 10, "report 1.txt"),
        Entry::dir(12, 10, "Private"),
        Entry::file(13, 12, "report 2.txt"),
        Entry::dir(14, 12, "Shared"),
        Entry::file(15, 14, "report 3.txt"),
        Entry::dir(20, 5, "Work2"),
        Entry::file(21, 20, "report 4.txt"),
        Entry::dir(30, 5, "Résumés"),
        Entry::file(31, 30, "report 5.txt"),
        Entry::dir(40, 5, "$RECYCLE.BIN"),
        Entry::file(41, 40, "report 6.txt"),
        Entry::file(50, 5, "report 7.txt"),
    ];
    let rule = |path: &str, include: bool| DirectoryRule {
        path: path.to_owned(),
        include,
    };
    let mut requests = Vec::new();
    for query in ["report", "ext:txt", "is:file", "é", "regex:^r", "a OR r"] {
        for (scope, path) in [
            (ALL, ""),
            (SUBTREE, r"C:\Work"),
            (SUBTREE, r"C:\Work\Private"),
            (FOLDER, r"C:\Résumés"),
        ] {
            for limit in [2, 500] {
                requests.push(request(query, scope, path, 0, limit));
            }
        }
    }
    let sets = [
        vec![rule(r"C:\$Recycle.Bin", false)],
        vec![rule(r"C:\Work", false)],
        vec![
            rule(r"c:\work\private\", false),
            rule(r"C:\Work\Private\Shared", true),
        ],
        vec![
            rule(r"C:\Work\Private\Shared", true),
            rule(r"C:\Work", false),
        ],
        vec![rule(r"C:\RÉSUMÉS", false), rule(r"C:\report 7.txt", false)],
        vec![rule(r"C:\", false), rule(r"C:\Work", true)],
        vec![rule(r"C:\Work", true), rule(r"C:\Work", false)],
        vec![rule(r"C:\Missing", false), rule(r"D:\Work", false)],
    ];
    for rules in sets {
        let pair = Pair::new(&entries);
        for pipe in [&*pair.indexed, &pair.plain] {
            pipe.set_volume_rules(pair.volume, setting(rules.clone()));
        }
        assert_eq!(pair.compare(&requests), requests.len(), "{rules:?}");
        pair.commit(&[
            Entry::file(60, 12, "report 8.txt").usn(CREATE),
            Entry::file(61, 5, "report 9.txt").usn(CREATE),
        ]);
        assert_eq!(pair.compare(&requests), requests.len(), "{rules:?}");
    }
}

#[test]
fn random_file_changes_match_the_read_plane() {
    let scopes = [
        (ALL, ""),
        (FOLDER, r"C:\Sub0"),
        (SUBTREE, r"C:\Sub1"),
        (SUBTREE, r"C:\"),
    ];
    let matrix = request_matrix(&scopes);
    let check_seed = |seed: u64| {
        let mut rng = Rng(seed);
        let mut live = corpus(&mut rng);
        let pair = Pair::new(&live);
        let mut next_frn = 50_000;
        for round in 0..5 {
            let mut changes = Vec::new();
            for _ in 0..=rng.below(12) {
                // Files only: the entries after the root and its 24 folders.
                let at = 25 + rng.below(live.len() - 25);
                match rng.below(5) {
                    0 | 1 => {
                        let entry = Entry::file(next_frn, 100 + rng.below(24) as u64, &rng.name());
                        next_frn += 1;
                        changes.push(entry.usn(CREATE));
                        live.push(entry);
                    }
                    2 => changes.push(live.swap_remove(at).usn(DELETE)),
                    3 => {
                        live[at].name = rng.name();
                        live[at].parent = 100 + rng.below(24) as u64;
                        changes.push(live[at].usn(RENAME));
                    }
                    _ => {
                        live[at].size = rng.below(20_000) as u64;
                        live[at].modified += 77;
                        live[at].attributes ^= HIDDEN;
                        changes.push(live[at].usn(0));
                    }
                }
            }
            pair.commit(&changes);
            // Between them, the seeds and rounds cover the whole matrix.
            let part = seed as usize * 5 + round;
            let requests: Vec<_> = matrix.iter().skip(part % 7).step_by(7).cloned().collect();
            assert_eq!(
                pair.compare(&requests),
                requests.len(),
                "seed {seed} round {round}: the index must answer every search"
            );
        }
        // A rebuild absorbs the changes and the next ones start over.
        assert!(pair.indexed.rebuild_compact_index(None));
        pair.commit(&[live[30].usn(DELETE)]);
        assert_eq!(pair.compare(&matrix[..40]), 40);
    };
    thread::scope(|s| {
        for seed in 0..4 {
            s.spawn(move || check_seed(seed));
        }
    });
}

#[test]
fn truncation_stays_exact_when_changed_entries_were_the_best_hits() {
    let mut entries = vec![Entry::dir(5, 5, "C:")];
    entries.extend((0..60).map(|i| Entry::file(100 + i, 5, &format!("hit{i:02}.txt"))));
    let pair = Pair::new(&entries);
    let requests: Vec<_> = [1, 9, 10, 11, 39, 40, 41, 49, 50, 51, 60, 61, 500]
        .into_iter()
        .flat_map(|limit| (0..=4).map(move |sort| request("hit", ALL, "", sort, limit)))
        .collect();
    // Removing the best ten leaves exactly 50, then ten of the rest are renamed away.
    let removed: Vec<_> = entries[1..11].iter().map(|e| e.usn(DELETE)).collect();
    pair.commit(&removed);
    assert_eq!(pair.compare(&requests), requests.len());
    let renamed: Vec<_> = entries[11..21]
        .iter()
        .map(|e| Entry::file(e.frn, 5, &format!("other{}.txt", e.frn)).usn(RENAME))
        .collect();
    pair.commit(&renamed);
    assert_eq!(pair.compare(&requests), requests.len());
}

/// Folder changes that alter the paths of indexed entries must not be served from the index.
#[test]
fn folder_changes_match_the_read_plane() {
    let entries = [
        Entry::dir(5, 5, "C:"),
        Entry::dir(100, 5, "Sub0"),
        Entry::dir(101, 100, "Sub1"),
        Entry::dir(102, 5, "Empty"),
        Entry::file(200, 101, "report 1.txt"),
        Entry::file(201, 100, "report 2.txt"),
        Entry::file(202, 5, "report 3.txt"),
    ];
    let scopes = [
        (ALL, ""),
        (SUBTREE, r"C:\Sub0"),
        (SUBTREE, r"C:\Moved"),
        (FOLDER, r"C:\Moved\Sub1"),
        (SUBTREE, r"C:\Empty"),
        (SUBTREE, r"C:\Filled"),
    ];
    let requests: Vec<_> = request_matrix(&scopes).into_iter().step_by(4).collect();

    // Only the folder's own row changes: the index still applies.
    let pair = Pair::new(&entries);
    let mut touched = entries[1].clone();
    touched.modified += 5;
    pair.commit(&[touched.usn(0)]);
    let answered = pair.compare(&requests);
    assert!(answered > requests.len() / 3, "only {answered} answered");

    // A new folder with a file in it.
    pair.commit(&[
        Entry::dir(300, 101, "Subnew").usn(CREATE),
        Entry::file(301, 300, "report new.txt").usn(CREATE),
    ]);
    assert!(pair.compare(&requests) > 0);

    // An empty folder renamed and then filled.
    pair.commit(&[
        Entry::dir(102, 5, "Filled").usn(RENAME),
        Entry::file(302, 102, "report filled.txt").usn(CREATE),
    ]);
    assert!(pair.compare(&requests) > 0);

    let renamed = Entry::dir(100, 5, "Moved").usn(RENAME);
    let moved = Entry::dir(101, 102, "Sub1").usn(RENAME);
    let deleted = entries[1].usn(DELETE);
    let became_file = Entry::file(100, 100, "Sub0").usn(0);
    for change in [renamed, moved, deleted, became_file] {
        let pair = Pair::new(&entries);
        pair.commit(&[change]);
        assert_eq!(pair.compare(&requests), 0);
    }
}

/// Maintenance locks the database for longer than a commit waits for it. A commit that failed for
/// that reason made the engine scan the whole drive again.
#[test]
fn commits_succeed_while_the_store_is_maintained() {
    let pair = Pair::new(&corpus(&mut Rng(5)));
    let running = Arc::new(AtomicBool::new(true));
    let maintenance = {
        let (pipe, running) = (Arc::clone(&pair.indexed), Arc::clone(&running));
        thread::spawn(move || {
            // Called again and again while SQLite works, which keeps the database locked.
            let slow: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| {
                thread::sleep(std::time::Duration::from_millis(400));
                false
            });
            pipe.run_store_maintenance(true, 0, 0, Some(slow));
            running.store(false, Ordering::Release);
        })
    };
    let mut commits = 0;
    while running.load(Ordering::Acquire) {
        let change = Entry::file(20_000 + commits, 101, "during.txt").usn(CREATE);
        assert!(
            pair.indexed.apply_usn_batch_v2(pair.volume, &[change]),
            "commit {commits} failed"
        );
        assert!(pair.indexed.set_journal_position(pair.volume, 1, commits));
        commits += 1;
        thread::sleep(std::time::Duration::from_millis(20));
    }
    maintenance.join().expect("maintenance");
    assert!(commits > 0);
}

/// On a busy drive files change during every build. The new index is used all the same.
#[test]
fn an_index_built_while_files_change_is_used_with_the_changes() {
    let mut rng = Rng(11);
    let entries = corpus(&mut rng);
    let pair = Arc::new(Pair::new(&entries));
    // More changes than an overlay holds, so only a new index can answer from here on.
    let many: Vec<_> = (0..2_100)
        .map(|i| Entry::file(10_000 + i, 101, &format!("bulk {i}.txt")).usn(CREATE))
        .collect();
    pair.commit(&many);
    let requests = request_matrix(&[(ALL, ""), (SUBTREE, r"C:\Sub1")]);
    assert_eq!(pair.compare(&requests), 0);

    let commit_during_build = |round: u64| {
        let weak = Arc::downgrade(&pair);
        let deleted = entries[30].usn(DELETE);
        CompactTestHooks {
            on_before_publish: Some(Arc::new(move |_| {
                if let Some(pair) = weak.upgrade() {
                    pair.commit(&[
                        Entry::file(20_000 + round, 102, "report during build.txt").usn(CREATE),
                        deleted.clone(),
                    ]);
                }
            })),
            ..Default::default()
        }
    };
    for round in 0..2 {
        pair.indexed
            .set_compact_test_hooks(commit_during_build(round));
        let outcome = pair.indexed.rebuild_compact_index_detailed(None);
        assert!(outcome.superseded && outcome.published_with_changes);
        assert!(pair.indexed.compact_pending_mutations() > 0);
        assert!(pair.compare(&requests) > requests.len() / 3);
    }
    pair.indexed
        .set_compact_test_hooks(CompactTestHooks::default());
    pair.commit(&[Entry::file(30_000, 103, "report after.txt").usn(CREATE)]);
    assert!(pair.compare(&requests) > requests.len() / 3);
    assert!(pair.indexed.rebuild_compact_index(None));
    let requests = request_matrix(&[(SUBTREE, r"C:\Sub1")]);
    assert_eq!(pair.compare(&requests), requests.len());
}

/// The index keeps entries whose folder is unknown. The read plane does not return them.
#[test]
fn entries_without_a_path_match_the_read_plane() {
    let entries = [
        Entry::dir(5, 5, "C:"),
        Entry::dir(100, 5, "Sub0"),
        Entry::file(200, 100, "report 1.txt"),
        Entry::file(201, 999, "report orphan.txt"),
        Entry::dir(300, 301, "Sub cycle a"),
        Entry::dir(301, 300, "Sub cycle b"),
        Entry::file(302, 301, "report cycle.txt"),
    ];
    let requests = request_matrix(&[(ALL, ""), (SUBTREE, r"C:\Sub0"), (SUBTREE, r"C:\Found")]);
    let pair = Pair::new(&entries);
    pair.commit(&[Entry::file(400, 100, "report 2.txt").usn(CREATE)]);
    assert!(pair.compare(&requests) > 0);
    // A file created in a folder nobody knows, and one leaving such a folder.
    pair.commit(&[
        Entry::file(401, 888, "report lost.txt").usn(CREATE),
        Entry::file(302, 100, "report rescued.txt").usn(RENAME),
    ]);
    assert!(pair.compare(&requests) > 0);
    // The missing folder appears, which gives the indexed orphan a path.
    pair.commit(&[Entry::dir(999, 5, "Found").usn(CREATE)]);
    assert_eq!(pair.compare(&requests), 0);
}

#[test]
fn changes_that_reach_past_single_entries_use_the_read_plane() {
    let entries = [
        Entry::dir(5, 5, "C:"),
        Entry::dir(100, 5, "Sub0"),
        Entry::file(200, 100, "report 1.txt"),
    ];
    let create = Entry::file(400, 100, "report 2.txt").usn(CREATE);
    let requests = request_matrix(&[(ALL, "")]);

    // Too many entries.
    let pair = Pair::new(&entries);
    let many: Vec<_> = (0..3_000)
        .map(|i| Entry::file(1_000 + i, 100, &format!("report {i}.txt")).usn(CREATE))
        .collect();
    pair.commit(&many);
    assert_eq!(pair.compare(&requests), 0);
    assert!(pair.indexed.rebuild_compact_index(None));
    pair.commit(std::slice::from_ref(&create));
    assert_eq!(pair.compare(&requests), requests.len());

    // Path rules, added after a file change and taken away again.
    let pair = Pair::new(&entries);
    pair.commit(std::slice::from_ref(&create));
    for rules in [
        vec![DirectoryRule {
            path: r"C:\Sub0".to_owned(),
            include: false,
        }],
        Vec::new(),
    ] {
        for pipe in [&*pair.indexed, &pair.plain] {
            pipe.set_volume_rules(pair.volume, setting(rules.clone()));
        }
        // Rules decide what a search shows, not what the index holds, so it stays in use.
        assert_eq!(pair.compare(&requests), requests.len());
        pair.commit(&[Entry::file(401, 5, "report 3.txt").usn(0)]);
        assert_eq!(pair.compare(&requests), requests.len());
    }

    // The drive letter changed.
    let pair = Pair::new(&entries);
    pair.commit(std::slice::from_ref(&create));
    for pipe in [&*pair.indexed, &pair.plain] {
        let mut moved = setting(Vec::new());
        moved.key = r"E:\".to_owned();
        pipe.set_volume_rules(pair.volume, moved);
    }
    assert_eq!(pair.compare(&requests), 0);

    // The volume's visibility changed.
    let pair = Pair::new(&entries);
    pair.commit(std::slice::from_ref(&create));
    for pipe in [&*pair.indexed, &pair.plain] {
        assert!(pipe.set_volume_available(pair.volume, false, 2));
        // The files of an unplugged drive are not found, on either path.
        for request in &requests {
            let response = pipe.search_indexed(request, None, None);
            assert_eq!(response.status, IndexedSearchStatus::Unavailable);
            assert!(response.candidates.is_empty());
        }
        assert!(pipe.set_volume_available(pair.volume, true, 2));
    }
    assert_eq!(pair.compare(&requests), 0);
}

/// A committed change is visible to every search that starts after it, while others are running.
#[test]
fn concurrent_searches_never_miss_a_committed_change() {
    let mut rng = Rng(99);
    let pair = Pair::new(&corpus(&mut rng));
    let stop = AtomicBool::new(false);
    let count = |pipe: &IndexPipeline, query: &str| {
        let resp = pipe.search_indexed(&request(query, ALL, "", 0, 500), None, None);
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
        resp.candidates.len()
    };
    /// Lets the background threads finish even when an assertion fails.
    struct StopOnDrop<'a>(&'a AtomicBool);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    thread::scope(|s| {
        let _stop = StopOnDrop(&stop);
        for _ in 0..3 {
            s.spawn(|| {
                while !stop.load(Ordering::Acquire) {
                    count(&pair.indexed, "marker");
                    count(&pair.indexed, "report");
                }
            });
        }
        s.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                pair.indexed.rebuild_compact_index(None);
            }
        });
        for i in 0..120u64 {
            let file = Entry::file(90_000 + i, 100, &format!("marker{i:03}.txt"));
            assert!(
                pair.indexed
                    .apply_usn_batch_v2(pair.volume, &[file.usn(CREATE)])
            );
            assert_eq!(count(&pair.indexed, "marker"), i as usize + 1);
            if i % 3 == 0 {
                let name = format!("marker{i:03}");
                assert_eq!(count(&pair.indexed, &name), 1);
            }
        }
    });
}
