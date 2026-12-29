//! Process-level bounds for preview and image workers that outlive their window (H8-H11).
//!
//! Kept in its own binary and run one test at a time, because the assertions compare the
//! thread, handle and GDI object counts of the whole process.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ff_ui::app_messages::{WM_APP_ICON_READY, WM_APP_THUMBNAIL_READY};
use ff_ui::features::{PreviewController, PreviewDeliverySlot, PreviewProvider, QuickLookWindow};
use ff_ui::shell::icon_cache::{IconCache, IconCacheBudget};
use ff_ui::shell::thumbnail_cache::{
    ContentRevision, ThumbnailCache, ThumbnailCacheBudget, ThumbnailCacheMetrics,
};
use ff_ui::shell_bridge::{BridgeHwnd, BridgePreviewDescriptor, BridgePreviewState, PreviewHost};
use ff_ui::worker_lane::{
    K_MAX_IMAGE_WORKERS, K_MAX_PREVIEW_WORKERS, WorkerLifetimeConfig, WorkerPool,
};
use ff_ui_core::preview_model::{MatchResult, PreviewKind, PreviewResult, PreviewState};
use ff_ui_win32::guards::{OwnedHbitmap, OwnedHicon};
use parking_lot::{Condvar, Mutex, MutexGuard};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS,
};
use windows::Win32::System::Threading::{
    GR_GDIOBJECTS, GetCurrentProcess, GetCurrentProcessId, GetGuiResources, GetProcessHandleCount,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIcon, CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE,
    PeekMessageW, WINDOW_EX_STYLE, WINDOW_STYLE,
};

/// Upper bound the process promises for preview workers, stuck ones included.
const PREVIEW_WORKER_CAP: usize = K_MAX_PREVIEW_WORKERS;
/// The same for icon and thumbnail workers together.
const IMAGE_WORKER_CAP: usize = K_MAX_IMAGE_WORKERS;

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock()
}

#[repr(C)]
struct ThreadEntry32 {
    size: u32,
    usage: u32,
    thread_id: u32,
    owner_process_id: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> HANDLE;
    fn Thread32First(snapshot: HANDLE, entry: *mut ThreadEntry32) -> i32;
    fn Thread32Next(snapshot: HANDLE, entry: *mut ThreadEntry32) -> i32;
}

fn thread_count() -> usize {
    const TH32CS_SNAPTHREAD: u32 = 4;
    // SAFETY: A thread snapshot takes no pointers; the returned handle is closed below.
    let (snapshot, me) = unsafe {
        (
            CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0),
            GetCurrentProcessId(),
        )
    };
    assert!(!snapshot.is_invalid(), "thread snapshot");
    let mut entry = ThreadEntry32 {
        size: std::mem::size_of::<ThreadEntry32>() as u32,
        usage: 0,
        thread_id: 0,
        owner_process_id: 0,
        base_priority: 0,
        delta_priority: 0,
        flags: 0,
    };
    let mut count = 0;
    // SAFETY: `entry` is a valid THREADENTRY32 with its size set.
    let mut more = unsafe { Thread32First(snapshot, &raw mut entry) } != 0;
    while more {
        count += usize::from(entry.owner_process_id == me);
        // SAFETY: As above.
        more = unsafe { Thread32Next(snapshot, &raw mut entry) } != 0;
    }
    // SAFETY: `snapshot` is owned by this function.
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    count
}

fn handle_count() -> usize {
    let mut count = 0u32;
    // SAFETY: Reads this process's handle count into a valid u32.
    unsafe {
        let _ = GetProcessHandleCount(GetCurrentProcess(), &raw mut count);
    }
    count as usize
}

fn gdi_count() -> usize {
    // SAFETY: Reads this process's GDI object count.
    unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) as usize }
}

fn eventually(limit: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn pump() {
    let mut msg = MSG::default();
    for _ in 0..256 {
        // SAFETY: Drains this thread's queue without blocking.
        if !unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            break;
        }
        // SAFETY: Dispatches the message just read.
        unsafe {
            let _ = DispatchMessageW(&raw const msg);
        }
    }
}

/// Holds callers until opened; opens on drop so a failed assertion strands nothing.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
    entered: AtomicUsize,
}

impl Gate {
    fn pass(&self) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let mut open = self.open.lock();
        while !*open {
            self.cv.wait(&mut open);
        }
    }
    fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }
    fn open(&self) {
        *self.open.lock() = true;
        self.cv.notify_all();
    }
}

struct OpenOnDrop(Arc<Gate>);
impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

fn gate() -> (Arc<Gate>, OpenOnDrop) {
    let gate = Arc::new(Gate::default());
    (Arc::clone(&gate), OpenOnDrop(gate))
}

/// Ignores cancellation while its gate is closed, like a hung shell extension.
struct GatedProvider(Arc<Gate>);

impl PreviewProvider for GatedProvider {
    fn check_priority(&self, _: &BridgePreviewDescriptor, _: &AtomicBool) -> MatchResult {
        MatchResult::ExtensionMatch
    }
    fn create_preview(&self, desc: &BridgePreviewDescriptor, _: &AtomicBool) -> PreviewResult {
        self.0.pass();
        PreviewResult {
            kind: PreviewKind::Text,
            state: PreviewState::Ready,
            text: desc.path.clone(),
            ..Default::default()
        }
    }
}

fn descriptor(name: &str) -> BridgePreviewDescriptor {
    BridgePreviewDescriptor {
        path: format!("C:\\none\\{name}"),
        size_bytes: 8,
        attributes: 0x80,
        ..Default::default()
    }
}

fn open_slot() -> Arc<PreviewDeliverySlot> {
    Arc::new(PreviewDeliverySlot::new_open(BridgeHwnd(0), 0, 1))
}

fn controller(gate: &Arc<Gate>, slot: &Arc<PreviewDeliverySlot>) -> PreviewController {
    PreviewController::with_providers_and_slot(
        vec![Box::new(GatedProvider(Arc::clone(gate)))],
        Arc::clone(slot),
        Duration::ZERO,
    )
}

/// Opens a preview that gets stuck in its provider, then retires it.
fn open_and_retire(gate: &Arc<Gate>) {
    let entered = gate.entered();
    let ctrl = controller(gate, &open_slot());
    ctrl.request(descriptor("stuck.txt"));
    assert!(eventually(Duration::from_secs(5), || gate.entered() > entered));
    ctrl.retire_nonblocking();
}

fn make_dib(width: i32, height: i32) -> OwnedHbitmap {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: Creates a 32bpp DIB section owned by the returned guard.
    let raw =
        unsafe { CreateDIBSection(None, &raw const bmi, DIB_RGB_COLORS, &raw mut bits, None, 0) }
            .expect("CreateDIBSection");
    OwnedHbitmap::from_raw(raw).expect("bitmap")
}

fn make_icon() -> OwnedHicon {
    let mask = [0u8; 32];
    // SAFETY: Creates a 16x16 monochrome icon from two valid 32-byte masks.
    let raw =
        unsafe { CreateIcon(None, 16, 16, 1, 1, mask.as_ptr(), mask.as_ptr()) }.expect("icon");
    OwnedHicon::from_raw(raw).expect("owned icon")
}

fn revision(n: u64) -> ContentRevision {
    ContentRevision {
        modified_time: n,
        attributes: 0x80,
        ..Default::default()
    }
}

fn settled(tc: &ThumbnailCache) -> ThumbnailCacheMetrics {
    assert!(eventually(Duration::from_secs(5), || {
        let m = tc.metrics();
        m.queued_count == 0 && m.active_count == 0
    }));
    tc.metrics()
}

#[test]
fn h8_finished_previews_are_released_while_the_oldest_is_still_blocked() {
    let _serial = serial();
    let (oldest, _oldest_guard) = gate();
    open_and_retire(&oldest);

    let threads = thread_count();
    let handles = handle_count();
    for _ in 0..30 {
        let (later, later_guard) = gate();
        open_and_retire(&later);
        drop(later_guard);
        assert!(eventually(Duration::from_secs(5), || thread_count() <= threads));
    }
    let settled = eventually(Duration::from_secs(5), || handle_count() <= handles + 4);
    eprintln!(
        "H8 later previews: handles {handles} -> {}, threads {threads} -> {}",
        handle_count(),
        thread_count()
    );
    assert!(
        settled,
        "finished previews kept handles: {handles} -> {}",
        handle_count()
    );
}

#[test]
fn h8_stuck_previews_plateau_and_capacity_recovers() {
    let _serial = serial();
    let threads = thread_count();
    let (stuck, stuck_guard) = gate();
    let mut peak = 0;
    let mut refused = 0;
    for _ in 0..40 {
        let entered = stuck.entered();
        let slot = open_slot();
        let ctrl = controller(&stuck, &slot);
        ctrl.request(descriptor("stuck.txt"));
        // Either a worker takes the preview, or it is answered as unavailable.
        assert!(eventually(Duration::from_secs(5), || {
            if let Some(answer) = slot.take_latest() {
                assert_eq!(answer.result.state, BridgePreviewState::Unavailable);
                refused += 1;
                return true;
            }
            stuck.entered() > entered
        }));
        ctrl.retire_nonblocking();
        peak = peak.max(thread_count());
    }
    eprintln!("H8 stuck previews: threads {threads}, peak {peak}, refused {refused}");
    assert!(
        peak <= threads + PREVIEW_WORKER_CAP + 1,
        "stuck previews grew from {threads} to {peak} threads"
    );
    assert!(refused > 0);

    drop(stuck_guard);
    assert!(eventually(Duration::from_secs(5), || thread_count() <= threads + 1));
    let (free, _free_guard) = gate();
    free.open();
    let slot = open_slot();
    let ctrl = controller(&free, &slot);
    ctrl.request(descriptor("after.txt"));
    assert!(eventually(Duration::from_secs(5), || {
        slot.take_latest()
            .is_some_and(|d| d.result.state == BridgePreviewState::Ready)
    }));
}

#[test]
fn h8_quick_look_reopens_while_its_first_preview_is_blocked() {
    let _serial = serial();
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "a").expect("write");
    let file = file.to_string_lossy().into_owned();

    // The first window starts system threads (COM, graphics) that stay for the process.
    let mut warm = QuickLookWindow::new();
    assert!(warm.show(HWND::default(), vec![file.clone()], 0, true, 1024));
    eventually(Duration::from_millis(200), || {
        pump();
        !warm.is_loading()
    });
    let threads = thread_count();
    drop(warm);

    let (stuck, stuck_guard) = gate();
    let mut ql = QuickLookWindow::new();
    let provider_gate = Arc::clone(&stuck);
    ql.set_preview_controller_factory(Some(Arc::new(move |slot| {
        PreviewController::with_providers_and_slot(
            vec![Box::new(GatedProvider(Arc::clone(&provider_gate)))],
            slot,
            Duration::ZERO,
        )
    })));
    let mut peak = 0;
    for _ in 0..24 {
        assert!(ql.show(HWND::default(), vec![file.clone()], 0, true, 1024));
        let entered = stuck.entered();
        eventually(Duration::from_millis(50), || {
            pump();
            stuck.entered() > entered || !ql.is_loading()
        });
        let closing = Instant::now();
        ql.close();
        assert!(closing.elapsed() < Duration::from_secs(1), "close waited");
        pump();
        peak = peak.max(thread_count());
    }
    eprintln!("H8 Quick Look: threads {threads}, peak {peak}");
    assert_eq!(WorkerPool::previews().live(), PREVIEW_WORKER_CAP);
    assert!(
        peak <= threads + PREVIEW_WORKER_CAP + 1,
        "{threads} -> {peak}"
    );

    drop(stuck_guard);
    // The window recovers without being recreated.
    assert!(eventually(Duration::from_secs(5), || {
        ql.close();
        assert!(ql.show(HWND::default(), vec![file.clone()], 0, true, 1024));
        eventually(Duration::from_millis(500), || {
            pump();
            !ql.is_loading()
        }) && ql.preview_state() == BridgePreviewState::Ready
    }));
    ql.close();
}

#[test]
fn h10_closing_does_not_wait_for_blocked_preview_icon_or_thumbnail_work() {
    let _serial = serial();
    let (stuck, stuck_guard) = gate();
    let (done_tx, done_rx) = crossbeam_channel::unbounded();
    let threads = thread_count();
    let gdi = gdi_count();

    let owner_gate = Arc::clone(&stuck);
    let owner = std::thread::spawn(move || {
        let (g_icon, g_thumb) = (Arc::clone(&owner_gate), Arc::clone(&owner_gate));
        let icons = IconCache::with_budget_and_resolver(
            HWND::default(),
            IconCacheBudget::default(),
            Some(Arc::new(move |_, _| {
                g_icon.pass();
                Some(make_icon())
            })),
        );
        let thumbs = ThumbnailCache::with_budget_and_resolver(
            HWND::default(),
            ThumbnailCacheBudget::default(),
            Some(Arc::new(move |_, _, _, _| {
                g_thumb.pass();
                Some(make_dib(8, 8))
            })),
        );
        let preview = controller(&owner_gate, &open_slot());
        icons.prefetch(".a");
        thumbs.prefetch_with_revision("C:\\a.png", 8, revision(1));
        preview.request(descriptor("a.txt"));
        assert!(eventually(Duration::from_secs(5), || owner_gate.entered() == 3));
        for (what, close) in [
            ("icons", Box::new(move || drop(icons)) as Box<dyn FnOnce()>),
            ("thumbnails", Box::new(move || drop(thumbs))),
            ("preview", Box::new(move || drop(preview))),
        ] {
            let closing = Instant::now();
            close();
            let _ = done_tx.send((what, closing.elapsed()));
        }
    });
    let mut closed = Vec::new();
    while closed.len() < 3 {
        match done_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(done) => closed.push(done),
            Err(_) => break,
        }
    }
    eprintln!("H10 closed before release: {closed:?}");
    drop(stuck_guard);
    owner.join().expect("owner");
    assert_eq!(
        closed.len(),
        3,
        "closing waited for blocked work after {closed:?}"
    );

    // The late icon and bitmap are released by the workers that made them.
    assert!(eventually(Duration::from_secs(5), || thread_count() <= threads + 1));
    assert!(eventually(Duration::from_secs(5), || gdi_count() <= gdi));
}

#[test]
fn h10_blocked_image_workers_plateau_across_windows_and_recover() {
    let _serial = serial();
    let (stuck, stuck_guard) = gate();
    let threads = thread_count();
    let mut peak = 0;
    for n in 0..40 {
        let g = Arc::clone(&stuck);
        let thumbs = ThumbnailCache::with_budget_and_resolver(
            HWND::default(),
            ThumbnailCacheBudget::default(),
            Some(Arc::new(move |_, _, _, _| {
                g.pass();
                Some(make_dib(8, 8))
            })),
        );
        let entered = stuck.entered();
        thumbs.prefetch_with_revision("C:\\a.png", 8, revision(n));
        eventually(Duration::from_millis(50), || stuck.entered() > entered);
        drop(thumbs);
        peak = peak.max(thread_count());
    }
    eprintln!("H10 plateau: threads {threads}, peak {peak}");
    assert!(
        peak <= threads + IMAGE_WORKER_CAP + 1,
        "{threads} -> {peak}"
    );

    // A cache opened while there is no capacity starts working once it returns.
    let thumbs = ThumbnailCache::with_budget_and_resolver(
        HWND::default(),
        ThumbnailCacheBudget::default(),
        Some(Arc::new(|_, _, _, _| Some(make_dib(8, 8)))),
    );
    thumbs.prefetch_with_revision("C:\\b.png", 8, revision(1));
    assert_eq!(thumbs.metrics().resolutions_started, 0);
    drop(stuck_guard);
    assert!(eventually(Duration::from_secs(5), || {
        thumbs.prefetch_with_revision("C:\\b.png", 8, revision(1));
        thumbs.metrics().pending_count == 1
    }));
    drop(thumbs);
    assert!(eventually(Duration::from_secs(5), || thread_count() <= threads + 1));
}

fn tiny_cache(bytes: usize, calls: &Arc<AtomicUsize>) -> ThumbnailCache {
    let calls = Arc::clone(calls);
    ThumbnailCache::with_budget_and_resolver(
        HWND::default(),
        ThumbnailCacheBudget {
            max_pending_bytes: bytes,
            ..Default::default()
        },
        // The path names the bitmap to return: `<width>x<height>-<anything>`.
        Some(Arc::new(move |path, _, _, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            let name = path.rsplit('\\').next()?;
            let (w, h) = name.split('-').next()?.split_once('x')?;
            Some(make_dib(w.parse().ok()?, h.parse().ok()?))
        })),
    )
}

#[test]
fn h11_an_oversized_bitmap_never_displaces_fitting_ones_or_loops() {
    let _serial = serial();
    let gdi = gdi_count();
    let calls = Arc::new(AtomicUsize::new(0));
    // Room for exactly four 8x8 bitmaps.
    let budget = 4 * 8 * 8 * 4;
    let tc = tiny_cache(budget, &calls);
    for i in 0..3 {
        tc.prefetch_with_revision(&format!("C:\\8x8-{i}"), 8, revision(1));
        settled(&tc);
    }
    tc.prefetch_with_revision("C:\\64x64-big", 8, revision(1));
    let m = settled(&tc);
    eprintln!("H11 after oversize: {m:?}");
    assert_eq!((m.pending_count, m.pending_bytes), (3, 3 * 256));
    assert!(
        m.peak_pending_bytes <= budget,
        "peak {}",
        m.peak_pending_bytes
    );

    // Repainting asks again; the same content is not extracted again.
    for _ in 0..20 {
        tc.prefetch_with_revision("C:\\64x64-big", 8, revision(1));
        settled(&tc);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    // Changed content and another size are separate attempts.
    tc.prefetch_with_revision("C:\\64x64-big", 8, revision(2));
    settled(&tc);
    tc.prefetch_with_revision("C:\\64x64-big", 16, revision(2));
    settled(&tc);
    assert_eq!(calls.load(Ordering::SeqCst), 6);

    // Released handles are counted just after the state lock is dropped.
    assert!(eventually(Duration::from_secs(5), || {
        let m = tc.metrics();
        m.native_acquired - m.native_released == m.pending_count as u64
    }));
    drop(tc);
    assert!(eventually(Duration::from_secs(5), || gdi_count() <= gdi));
}

#[test]
fn h11_a_bitmap_equal_to_the_budget_is_admitted() {
    let _serial = serial();
    let gdi = gdi_count();
    let calls = Arc::new(AtomicUsize::new(0));
    let tc = tiny_cache(16 * 16 * 4, &calls);
    tc.prefetch_with_revision("C:\\8x8-small", 8, revision(1));
    settled(&tc);
    tc.prefetch_with_revision("C:\\16x16-exact", 8, revision(1));
    let m = settled(&tc);
    assert_eq!((m.pending_count, m.pending_bytes), (1, 16 * 16 * 4));
    assert!(tc.take_pending_handle_for_test("C:\\16x16-exact", 8, revision(1)));
    // One row more than the budget is refused.
    tc.prefetch_with_revision("C:\\16x17-over", 8, revision(1));
    assert_eq!(settled(&tc).pending_count, 0);
    drop(tc);
    assert!(eventually(Duration::from_secs(5), || gdi_count() <= gdi));
}

/// A pool whose next `failing` thread starts fail.
fn failing_pool(limit: usize, failing: &Arc<AtomicUsize>) -> WorkerPool {
    let failing = Arc::clone(failing);
    let real = WorkerLifetimeConfig::default().spawner;
    WorkerPool::new(
        limit,
        Arc::new(move |name, body| {
            let fail =
                failing.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            if fail.is_ok() {
                return Err(std::io::Error::other("injected thread start failure"));
            }
            real(name, body)
        }),
    )
}

#[test]
fn h9_failed_thread_starts_leave_nothing_behind_and_the_next_request_recovers() {
    let _serial = serial();
    let (free, _free_guard) = gate();
    free.open();
    let failing = Arc::new(AtomicUsize::new(1));
    let pool = failing_pool(2, &failing);

    // Preview: the request is answered at once, and the next one runs.
    let slot = open_slot();
    let ctrl = PreviewController::with_pool(
        vec![Box::new(GatedProvider(Arc::clone(&free)))],
        Arc::clone(&slot),
        Duration::ZERO,
        pool.clone(),
    );
    let id = ctrl.request(descriptor("first.txt"));
    let answer = slot.take_latest().expect("answered immediately");
    assert_eq!(
        (answer.request_id, answer.result.state),
        (id, BridgePreviewState::Unavailable)
    );
    assert_eq!(pool.live(), 0, "a failed start keeps no capacity");
    ctrl.request(descriptor("second.txt"));
    assert!(eventually(Duration::from_secs(5), || {
        slot.take_latest()
            .is_some_and(|d| d.result.state == BridgePreviewState::Ready)
    }));
    drop(ctrl);
    assert!(eventually(Duration::from_secs(5), || pool.live() == 0));

    // Images: the request stays queued and the next repaint starts the worker.
    failing.store(2, Ordering::SeqCst);
    let icons = IconCache::with_pool(
        HWND::default(),
        IconCacheBudget::default(),
        Some(Arc::new(|_, _| Some(make_icon()))),
        pool.clone(),
    );
    let thumbs = ThumbnailCache::with_pool(
        HWND::default(),
        ThumbnailCacheBudget::default(),
        Some(Arc::new(|_, _, _, _| Some(make_dib(8, 8)))),
        pool.clone(),
    );
    icons.prefetch(".a");
    thumbs.prefetch_with_revision("C:\\a.png", 8, revision(1));
    assert_eq!(pool.live(), 0);
    icons.prefetch(".a");
    thumbs.prefetch_with_revision("C:\\a.png", 8, revision(1));
    assert!(eventually(Duration::from_secs(5), || {
        icons.metrics().pending_count == 1 && thumbs.metrics().pending_count == 1
    }));
    drop((icons, thumbs));
    assert!(eventually(Duration::from_secs(5), || pool.live() == 0));
}

struct PanickingProvider;

impl PreviewProvider for PanickingProvider {
    fn check_priority(&self, _: &BridgePreviewDescriptor, _: &AtomicBool) -> MatchResult {
        MatchResult::ExtensionMatch
    }
    fn create_preview(&self, _: &BridgePreviewDescriptor, _: &AtomicBool) -> PreviewResult {
        std::panic::resume_unwind(Box::new("provider crashed"));
    }
}

#[test]
fn h9_a_crashing_provider_or_resolver_settles_its_request() {
    let _serial = serial();
    let slot = open_slot();
    let ctrl = PreviewController::with_providers_and_slot(
        vec![Box::new(PanickingProvider)],
        Arc::clone(&slot),
        Duration::ZERO,
    );
    for name in ["a.txt", "b.txt", "c.txt"] {
        ctrl.request(descriptor(name));
        assert!(eventually(Duration::from_secs(5), || {
            slot.take_latest()
                .is_some_and(|d| d.result.state == BridgePreviewState::Unavailable)
        }));
    }

    let thumbs = ThumbnailCache::with_budget_and_resolver(
        HWND::default(),
        ThumbnailCacheBudget::default(),
        Some(Arc::new(|path, _, _, _| {
            if path.ends_with("bad.png") {
                std::panic::resume_unwind(Box::new("resolver crashed"));
            }
            Some(make_dib(8, 8))
        })),
    );
    thumbs.prefetch_with_revision("C:\\bad.png", 8, revision(1));
    let m = settled(&thumbs);
    assert_eq!((m.failed_count, m.pending_count), (1, 0));
    thumbs.prefetch_with_revision("C:\\good.png", 8, revision(1));
    assert_eq!(settled(&thumbs).pending_count, 1);
}

#[test]
fn h10_late_results_never_wake_a_window_that_reuses_the_handle() {
    let _serial = serial();
    // The window outlives the caches, standing in for one that received the same HWND value.
    // SAFETY: Creates a hidden message-only window of a system class, destroyed below.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows::core::w!("STATIC"),
            None,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }
    .expect("window");
    let woken = |first: u32, last: u32| {
        let mut msg = MSG::default();
        // SAFETY: Reads this thread's queue for `hwnd` without blocking.
        unsafe { PeekMessageW(&raw mut msg, Some(hwnd), first, last, PM_REMOVE).as_bool() }
    };
    let (stuck, stuck_guard) = gate();
    let (g_icon, g_thumb) = (Arc::clone(&stuck), Arc::clone(&stuck));
    let pool = failing_pool(2, &Arc::new(AtomicUsize::new(0)));
    let icons = IconCache::with_pool(
        hwnd,
        IconCacheBudget::default(),
        Some(Arc::new(move |key, _| {
            if key.contains("slow") {
                g_icon.pass();
            }
            Some(make_icon())
        })),
        pool.clone(),
    );
    let thumbs = ThumbnailCache::with_pool(
        hwnd,
        ThumbnailCacheBudget::default(),
        Some(Arc::new(move |path, _, _, _| {
            if path.contains("slow") {
                g_thumb.pass();
            }
            Some(make_dib(8, 8))
        })),
        pool.clone(),
    );
    // Live caches do wake their owner.
    icons.prefetch(".fast");
    thumbs.prefetch_with_revision("C:\\fast.png", 8, revision(1));
    assert!(eventually(Duration::from_secs(5), || woken(
        WM_APP_ICON_READY,
        WM_APP_ICON_READY
    )));
    assert!(eventually(Duration::from_secs(5), || woken(
        WM_APP_THUMBNAIL_READY,
        WM_APP_THUMBNAIL_READY
    )));
    let _ = (
        icons.acknowledge_ready_signal(),
        thumbs.acknowledge_ready_signal(),
    );

    icons.prefetch(".slow");
    thumbs.prefetch_with_revision("C:\\slow.png", 8, revision(1));
    assert!(eventually(Duration::from_secs(5), || stuck.entered() == 2));
    drop((icons, thumbs));
    drop(stuck_guard);
    assert!(eventually(Duration::from_secs(5), || pool.live() == 0));
    assert!(
        !woken(0, 0),
        "a closed owner's worker posted to the reused handle"
    );
    // SAFETY: Destroys the window created above on its own thread.
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}
