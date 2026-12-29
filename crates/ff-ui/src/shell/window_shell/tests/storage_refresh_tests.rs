//! Shell-level checks that storage refresh shares tree payloads (S8, S9).

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ff_ui_core::storage::{
    BoundedStorageTreeCache, CushionTreemap, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR,
    ScanCoverageStatus, StorageNode, StorageTree, TreemapLayoutOptions,
    compute_storage_ranking_snapshot,
};

use super::*;
use crate::features::parallel_storage_scanner::ScanEvent;
use crate::features::storage_classifier::StorageClassifier;
use crate::shell::worker_lane::test_support::{Gate, OpenOnDrop, lifetime_with_failures, wait_for};

const EXTENSIONS: [&str; 8] = [
    ".pdf", ".rs", ".mp4", ".zip", ".png", ".mp3", ".iso", ".xyzzy",
];

/// `dirs` folders of `files` files each, classified with the built-in rules.
fn storage_tree(root: &str, dirs: usize, files: usize) -> StorageTree {
    let mut tree = StorageTree::new();
    tree.root_path = root.to_owned();
    let dir_flags = K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN;
    let (name_offset, name_len) = tree.append_name(root);
    tree.nodes.push(StorageNode {
        parent_idx: u32::MAX,
        first_child_idx: 1,
        child_count: dirs as u32,
        name_offset,
        name_len,
        flags: dir_flags,
        ..Default::default()
    });
    for d in 0..dirs {
        let (name_offset, name_len) = tree.append_name(&format!("dir_{d:04}"));
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: (1 + dirs + d * files) as u32,
            child_count: files as u32,
            name_offset,
            name_len,
            flags: dir_flags,
            ..Default::default()
        });
    }
    for d in 0..dirs {
        for f in 0..files {
            let name = format!("file_{d:04}_{f:04}{}", EXTENSIONS[f % EXTENSIONS.len()]);
            let (name_offset, name_len) = tree.append_name(&name);
            let (ext_id, category_index) = tree.intern_extension_for_name(&name);
            let bytes = ((d + 1) * (f + 1) * 512) as u64;
            tree.nodes.push(StorageNode {
                parent_idx: (1 + d) as u32,
                name_offset,
                name_len,
                ext_id,
                category_index,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                logical_bytes: bytes,
                allocated_bytes: bytes,
                ..Default::default()
            });
        }
    }
    tree.scan_complete = true;
    tree.finalize_rollups_at(false, 134_100_000_000_000_000);
    tree
}

fn payload(tree: &StorageTree) -> (usize, usize) {
    (
        tree.nodes.as_ptr() as usize,
        tree.name_pool.as_ptr() as usize,
    )
}

/// The trees held by the cache entry for `scope`, the disk map and the analysis view.
fn held(shell: &WindowShell, scope: &str) -> [Arc<StorageTree>; 3] {
    [
        shell.storage_tree_cache.get(scope).expect("cached tree"),
        Arc::clone(shell.disk_map.tree().expect("map tree")),
        Arc::clone(shell.storage_analysis.tree().expect("analysis tree")),
    ]
}

/// Headless shell whose cache and both storage views show `tree` for `scope`.
fn shell_showing(scope: &str, tree: Arc<StorageTree>) -> WindowShell {
    let mut shell = new_headless_shell_for_uia_test();
    shell.storage_tree_cache = BoundedStorageTreeCache::with_capacity(4);
    shell
        .storage_tree_cache
        .insert(scope.to_lowercase(), Arc::clone(&tree));
    shell.open_storage_analysis(scope);
    settle_ranking(&mut shell);
    shell
}

fn settle_ranking(shell: &mut WindowShell) {
    assert!(
        shell
            .storage_analysis
            .wait_for_ranking_ready(Duration::from_secs(30))
    );
}

fn begin_fake_scan(shell: &mut WindowShell, scope: &str) -> u64 {
    shell.active_storage_scan_id += 1;
    let id = shell.active_storage_scan_id;
    shell.storage_scan_delivery.begin_scan(id);
    shell.active_storage_scan_scope = Some(scope.to_lowercase());
    id
}

fn deliver(shell: &mut WindowShell, id: u64, scope: &str, event: ScanEvent) {
    let _ = shell
        .storage_scan_delivery
        .publish(id, &scope.to_lowercase(), event, || true);
    assert!(shell.drain_storage_scan_delivery());
}

fn cancel(shell: &mut WindowShell) {
    shell
        .actions
        .lock()
        .unwrap()
        .push_back(ShellAction::CancelStorageScan);
    shell.drain_actions();
}

fn commit(shell: &mut WindowShell, name: &str, rules: &str) {
    shell.settings.storage_categories = vec![(name.to_owned(), rules.to_owned())];
    shell.sync_committed_storage_categories();
}

fn finished(state: ScanTerminalState, tree: Option<Arc<StorageTree>>) -> ScanEvent {
    ScanEvent::Finished {
        state,
        files: 1,
        folders: 1,
        bytes: 1,
        tree,
    }
}

#[test]
fn s8_cancel_and_failure_share_the_payload_and_keep_rankings() {
    for failure in [false, true] {
        let tree = Arc::new(storage_tree(r"C:\One", 20, 20));
        let mut shell = shell_showing(r"C:\One", Arc::clone(&tree));
        let id = begin_fake_scan(&mut shell, r"C:\One");
        let ranked = shell.storage_analysis.ranking_stats();
        let rows = shell.storage_analysis.leaderboard_row_count();

        let expected = if failure {
            deliver(
                &mut shell,
                id,
                r"C:\One",
                finished(ScanTerminalState::Failed, None),
            );
            ScanCoverageStatus::Failed
        } else {
            cancel(&mut shell);
            ScanCoverageStatus::Cancelled
        };

        for held in held(&shell, r"c:\one") {
            assert_eq!(held.coverage_status, expected);
            assert_eq!(payload(&held), payload(&tree), "bulk data was copied");
        }
        assert!(!shell.storage_analysis.is_ranking_pending());
        assert_eq!(shell.storage_analysis.leaderboard_row_count(), rows);
        assert_eq!(
            shell.storage_analysis.ranking_stats().completed_jobs,
            ranked.completed_jobs,
            "a status change ranked the same data again"
        );
    }
}

#[test]
fn s8_cancelling_one_scope_leaves_a_different_displayed_scope_alone() {
    let mut shell = shell_showing(r"C:\Shown", Arc::new(storage_tree(r"C:\Shown", 5, 8)));
    let mut progressive = storage_tree(r"C:\Scanned", 5, 8);
    progressive.mark_coverage_status(ScanCoverageStatus::InProgress);
    shell
        .storage_tree_cache
        .insert(r"c:\scanned".to_owned(), Arc::new(progressive));
    let _ = begin_fake_scan(&mut shell, r"C:\Scanned");
    cancel(&mut shell);
    assert_eq!(
        shell
            .storage_tree_cache
            .get(r"c:\scanned")
            .unwrap()
            .coverage_status,
        ScanCoverageStatus::Cancelled
    );
    for held in held(&shell, r"c:\shown") {
        assert_eq!(held.coverage_status, ScanCoverageStatus::Complete);
    }
}

#[test]
fn s9_category_commits_share_the_payload_of_every_cached_tree() {
    let tree = Arc::new(storage_tree(r"C:\One", 20, 20));
    let mut shell = shell_showing(r"C:\One", Arc::clone(&tree));
    let cold = Arc::new(storage_tree(r"C:\Cold", 10, 20));
    shell
        .storage_tree_cache
        .insert(r"c:\cold".to_owned(), Arc::clone(&cold));
    commit(&mut shell, "First", ".pdf");
    commit(&mut shell, "Second", ".pdf;.rs");
    for held in held(&shell, r"c:\one") {
        assert_eq!(payload(&held), payload(&tree), "bulk data was copied");
    }
    let cold_now = shell.storage_tree_cache.get(r"c:\cold").unwrap();
    assert_eq!(payload(&cold_now), payload(&cold), "cold data was copied");
}

/// Checks labels, colors, totals, hit data and ranking of the displayed tree against an
/// independent per-node evaluation of the committed rules.
fn assert_matches_committed_rules(shell: &mut WindowShell, scope: &str) {
    let rules = Arc::clone(&shell.committed_category_ruleset);
    for tree in held(shell, scope) {
        assert!(tree.is_classified_by(&rules));
        let expected =
            |node: &StorageNode| rules.classify_extension(tree.extension_of(node.ext_id));
        let mut totals = vec![(0u64, 0u32); rules.category_count()];
        for node in tree.nodes.iter().filter(|n| !n.is_dir()) {
            assert_eq!(tree.file_category(node), expected(node));
            let total = &mut totals[usize::from(expected(node))];
            total.0 += node.logical_bytes;
            total.1 += 1;
        }
        for (category, &(bytes, files)) in totals.iter().enumerate() {
            let summary = tree
                .category_breakdown
                .iter()
                .find(|c| usize::from(c.category_index) == category);
            assert_eq!(
                summary.map_or((0, 0), |s| (s.logical_bytes, s.file_count)),
                (bytes, files)
            );
            if let Some(summary) = summary {
                assert_eq!(summary.label, rules.category_label(category as u8));
            }
        }
        for ext in &tree.extension_breakdown {
            assert_eq!(
                ext.category_index,
                rules.classify_extension(tree.extension_of(ext.ext_id))
            );
        }
        let mut map = CushionTreemap::new();
        map.build_layout(
            &tree,
            &TreemapLayoutOptions {
                width: 640.0,
                height: 480.0,
                ..Default::default()
            },
        );
        let mut files = 0;
        for tile in map
            .leaf_tiles()
            .iter()
            .filter(|t| !t.is_dir && !t.is_aggregated)
        {
            let node = &tree.nodes[tile.node_idx as usize];
            assert_eq!(tile.category_index, expected(node));
            files += 1;
        }
        assert!(files > 0);
    }
    settle_ranking(shell);
    let tree = Arc::clone(shell.storage_analysis.tree().unwrap());
    let oracle = compute_storage_ranking_snapshot(&tree, &rules, -1, false, 200);
    assert_eq!(
        shell.storage_analysis.category_breakdown(),
        oracle.category_breakdown
    );
    assert_eq!(
        shell.storage_analysis.leaderboard_row_count(),
        oracle.largest_files.len()
    );
    for (row, &node) in oracle.largest_files.iter().enumerate() {
        let shown = shell.storage_analysis.leaderboard_row_summary(row);
        assert_eq!(shown.unwrap().node_idx, node);
    }
}

#[test]
fn s9_rapid_commits_racing_stale_deliveries_publish_only_current_rules_once() {
    let first = Arc::new(storage_tree(r"C:\One", 10, 24));
    let mut shell = shell_showing(r"C:\One", first);
    let id = begin_fake_scan(&mut shell, r"C:\One");

    // Hold the classifier so that both commits and the delivery overlap its first job.
    let gate = Arc::new(Gate::default());
    let _open = OpenOnDrop(Arc::clone(&gate));
    let classifier = StorageClassifier::default();
    let hold = Arc::clone(&gate);
    classifier.set_before_job(Some(Arc::new(move || hold.pass())));
    shell.disk_map.set_classifier(classifier);

    commit(&mut shell, "First", ".pdf");
    wait_for("the first classification", || gate.entered() == 1);
    commit(&mut shell, "Second", ".pdf;.rs");
    let delivered = Arc::new(storage_tree(r"C:\One", 12, 24));
    deliver(
        &mut shell,
        id,
        r"C:\One",
        ScanEvent::Progress {
            files: 1,
            folders: 1,
            bytes: 1,
            tree: Some(Arc::clone(&delivered)),
        },
    );
    // Nothing of the old rules is presented while the current ones are being applied.
    assert!(shell.disk_map.is_classification_pending());
    assert_eq!(shell.disk_map.legend_row_count(), 0);
    cancel(&mut shell);

    gate.open();
    settle_storage(&mut shell);
    for held in held(&shell, r"c:\one") {
        assert_eq!(payload(&held), payload(&delivered));
        assert_eq!(held.coverage_status, ScanCoverageStatus::Cancelled);
    }
    assert_matches_committed_rules(&mut shell, r"c:\one");
    // The first job had started; of the rest only the newest tree and rules ran.
    assert_eq!(shell.disk_map.completed_classifications(), 2);
    for _ in 0..20 {
        pump_storage(&mut shell);
        shell.sync_committed_storage_categories();
    }
    assert_eq!(shell.disk_map.completed_classifications(), 2);
}

#[test]
fn s9_cold_scopes_are_classified_only_when_shown_and_never_shown_stale() {
    let mut shell = shell_showing(r"C:\One", Arc::new(storage_tree(r"C:\One", 10, 24)));
    let cold = Arc::new(storage_tree(r"C:\Cold", 10, 24));
    shell
        .storage_tree_cache
        .insert(r"c:\cold".to_owned(), Arc::clone(&cold));
    commit(&mut shell, "First", ".pdf");
    settle_storage(&mut shell);
    commit(&mut shell, "Second", ".pdf;.rs");
    settle_storage(&mut shell);
    assert_matches_committed_rules(&mut shell, r"c:\one");
    assert_eq!(shell.disk_map.completed_classifications(), 2);

    shell.open_storage_analysis(r"C:\Cold");
    assert!(!shell.disk_map.is_classification_pending() || shell.disk_map.legend_row_count() == 0);
    settle_storage(&mut shell);
    assert_matches_committed_rules(&mut shell, r"c:\cold");
    let shown = shell.storage_tree_cache.get(r"c:\cold").unwrap();
    assert_eq!(payload(&shown), payload(&cold));

    // Going back and forth derives nothing again.
    shell.open_storage_analysis(r"C:\One");
    shell.open_storage_analysis(r"C:\Cold");
    settle_storage(&mut shell);
    assert_eq!(shell.disk_map.completed_classifications(), 3);
}

#[test]
fn s9_a_classifier_that_cannot_start_recovers_from_the_poll_timer() {
    let mut shell = shell_showing(r"C:\One", Arc::new(storage_tree(r"C:\One", 5, 8)));
    let failing = Arc::new(AtomicUsize::new(1));
    shell.disk_map.set_classifier(StorageClassifier::new(
        lifetime_with_failures(4, &failing).spawner,
    ));
    commit(&mut shell, "First", ".pdf");
    assert_eq!(failing.load(Ordering::SeqCst), 0);
    assert!(shell.disk_map.is_classification_pending());
    wait_for("recovery", || {
        shell.handle_message(
            HWND::default(),
            WM_TIMER,
            WPARAM(K_TIMER_STORAGE_SCAN_POLL),
            LPARAM(0),
        );
        !shell.disk_map.is_classification_pending()
    });
    assert_matches_committed_rules(&mut shell, r"c:\one");
}

/// Bulk copies stay visible as distinct payloads, before, during and after a release.
#[test]
fn s8_released_views_and_cache_leave_no_tree_behind() {
    let tree = Arc::new(storage_tree(r"C:\One", 20, 20));
    let alive = ff_ui_core::storage::StorageTreePayload::of(&tree);
    let mut shell = shell_showing(r"C:\One", tree);
    let _ = begin_fake_scan(&mut shell, r"C:\One");
    commit(&mut shell, "First", ".pdf");
    cancel(&mut shell);
    settle_storage(&mut shell);
    let trees: HashSet<_> = held(&shell, r"c:\one").iter().map(|t| payload(t)).collect();
    assert_eq!(trees.len(), 1);
    assert!(alive.is_alive());
    commit(&mut shell, "Second", ".rs");
    shell.workspace.navigate_path(r"C:\Work".to_owned());
    shell.release_inactive_storage_resources();
    wait_for("the workers to let go", || !alive.is_alive());
}

fn private_bytes() -> usize {
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: The extended structure starts with the base one and `size` covers it.
    unsafe {
        let _ = GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut c).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        );
    }
    c.PrivateUsage
}

fn pct(samples: &mut [f64], p: usize) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[(samples.len() * p / 100).min(samples.len() - 1)]
}

/// Lets every outstanding classification and ranking reach the shell.
fn settle_storage(shell: &mut WindowShell) {
    settle_ranking(shell);
    wait_for("classification", || {
        shell.follow_storage_classification();
        !shell.disk_map.is_classification_pending()
    });
}

fn pump_storage(shell: &mut WindowShell) {
    let _ = shell.drain_storage_scan_delivery();
    shell.follow_storage_classification();
    let _ = shell.storage_analysis.poll_and_apply_ranking();
}

#[test]
#[ignore = "benchmark"]
fn bench_s8_s9_shell_storage_refresh() {
    const SCOPE: &str = r"C:\One";
    // Dispatch time of each transition, 1,001,001 nodes shared by cache, map and analysis.
    let big = Arc::new(storage_tree(SCOPE, 1000, 1000));
    for case in ["cancel", "failure", "stale_delivery", "two_commits"] {
        let (mut ms, mut distinct, mut grown) = (Vec::new(), 0usize, 0usize);
        for trial in 0..24usize {
            let mut shell = shell_showing(SCOPE, Arc::clone(&big));
            for cold in 0..2 {
                shell
                    .storage_tree_cache
                    .insert(format!(r"c:\cold{cold}"), Arc::clone(&big));
            }
            let id = begin_fake_scan(&mut shell, SCOPE);
            if case == "stale_delivery" {
                commit(&mut shell, "First", ".pdf");
                settle_storage(&mut shell);
                let mut fresh = (*big).clone();
                fresh.nodes[1].modified_time = 1; // Deliveries own their payload.
                let _ = shell.storage_scan_delivery.publish(
                    id,
                    r"c:\one",
                    ScanEvent::Progress {
                        files: 1,
                        folders: 1,
                        bytes: 1,
                        tree: Some(Arc::new(fresh)),
                    },
                    || true,
                );
            }
            let before = private_bytes();
            let t = Instant::now();
            match case {
                "cancel" => cancel(&mut shell),
                "failure" => deliver(
                    &mut shell,
                    id,
                    SCOPE,
                    finished(ScanTerminalState::Failed, None),
                ),
                "stale_delivery" => assert!(shell.drain_storage_scan_delivery()),
                _ => {
                    commit(&mut shell, "First", ".pdf");
                    commit(&mut shell, "Second", ".pdf;.rs");
                }
            }
            let elapsed = t.elapsed().as_secs_f64() * 1000.0;
            let mut trees: HashSet<_> =
                held(&shell, r"c:\one").iter().map(|t| payload(t)).collect();
            for cold in 0..2 {
                let cold = shell.storage_tree_cache.get(&format!(r"c:\cold{cold}"));
                trees.insert(payload(&cold.unwrap()));
            }
            if trial >= 4 {
                ms.push(elapsed);
                distinct = distinct.max(trees.len());
                grown = grown.max(private_bytes().saturating_sub(before));
            }
            settle_storage(&mut shell);
        }
        println!(
            "BENCH_METRIC track=S name=shell_{case}_1m p50_ms={:.3} p95_ms={:.3} max_distinct_trees={distinct} private_growth_mib={:.1}",
            pct(&mut ms, 50),
            pct(&mut ms, 95),
            grown as f64 / 1048576.0
        );
    }
    drop(big);

    // A slow consumer with progressive deliveries, commits and a final cancellation.
    // Input is due every millisecond and waits while the shell is dispatching.
    let (mut p50s, mut p95s, mut maxes) = (Vec::new(), Vec::new(), Vec::new());
    let (mut peak_private, mut peak_trees) = (0usize, 0usize);
    for trial in 0..8usize {
        let first = Arc::new(storage_tree(SCOPE, 500, 1000));
        let mut shell = shell_showing(SCOPE, first);
        let id = begin_fake_scan(&mut shell, SCOPE);
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicUsize::new(0));
        let sampler = {
            let (stop, peak) = (Arc::clone(&stop), Arc::clone(&peak));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    peak.fetch_max(private_bytes(), Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        let producer = {
            let (stop, slot) = (Arc::clone(&stop), Arc::clone(&shell.storage_scan_delivery));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let tree = Arc::new(storage_tree(SCOPE, 500, 1000));
                    let event = ScanEvent::Progress {
                        files: 500_000,
                        folders: 500,
                        bytes: 1,
                        tree: Some(tree),
                    };
                    let _ = slot.publish(id, r"c:\one", event, || true);
                }
            })
        };
        let base = private_bytes();
        let mut delays = Vec::new();
        for frame in 0..80usize {
            let t = Instant::now();
            pump_storage(&mut shell);
            if frame % 10 == 5 {
                let rules = if frame % 20 == 5 { ".pdf" } else { ".pdf;.rs" };
                commit(&mut shell, "Mine", rules);
            }
            if frame == 79 {
                cancel(&mut shell);
            }
            let busy = t.elapsed().as_secs_f64() * 1000.0;
            let mut due = 0.0;
            while due < busy + 25.0 {
                delays.push((busy - due).max(0.0));
                due += 1.0;
            }
            let trees: HashSet<_> = held(&shell, r"c:\one").iter().map(|t| payload(t)).collect();
            peak_trees = peak_trees.max(trees.len());
            std::thread::sleep(Duration::from_millis(25));
        }
        stop.store(true, Ordering::Relaxed);
        producer.join().unwrap();
        sampler.join().unwrap();
        if trial >= 2 {
            peak_private = peak_private.max(peak.load(Ordering::Relaxed).saturating_sub(base));
            p50s.push(pct(&mut delays, 50));
            p95s.push(pct(&mut delays, 95));
            maxes.push(pct(&mut delays, 100));
        }
    }
    println!(
        "BENCH_METRIC track=S name=slow_consumer_real_shell_500k trials=6 input_delay_p50_ms={:.3} input_delay_p95_ms={:.3} input_delay_max_ms={:.3} held_distinct_trees={peak_trees} peak_private_growth_mib={:.1}",
        pct(&mut p50s, 50),
        pct(&mut p95s, 50),
        pct(&mut maxes, 100),
        peak_private as f64 / 1048576.0
    );
}
