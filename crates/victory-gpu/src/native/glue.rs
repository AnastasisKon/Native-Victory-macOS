//! The one native host the title-facing objects call on macOS: `queue.rs`, `fence.rs`, `list.rs`,
//! `descriptor.rs` and `resource.rs` forward to the functions here (the same call sites that go to
//! `crate::host` on Windows).
//!
//! Threads. The title calls from many threads; the backend's objects and the `Rc`s inside
//! [`Title`] are not thread safe, so everything that touches them runs under one lock (`TITLE`),
//! always taken before a list's own lock, and objects holding such `Rc`s (lists) are dropped under
//! it. The GPU never waits on the lock: submissions are asynchronous, and a timer thread moves held
//! work and fence values along.

use super::memory::{PoolObserver, PoolTable};
use super::state::Graphics;
use super::title::{Guessed, Pipe, TargetFormats, Title, TitleList, Wait};
use crate::object::This;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use victory_backend::resources::HeapKind;
use victory_metal::metal::Metal;

pub type MetalTitle = Title<Metal>;
pub type MetalList = TitleList<Metal>;

struct Shared(MetalTitle);
// SAFETY: every access to the title's `Rc`s and Objective-C objects is under `TITLE`.
unsafe impl Send for Shared {}

static TITLE: Mutex<Option<Shared>> = Mutex::new(None);
static FAILED: AtomicBool = AtomicBool::new(false);
static POOLS: OnceLock<Arc<PoolTable>> = OnceLock::new();

/// The table of the title's memory pools. Feed it through [`pool_observer`].
pub fn pools() -> &'static Arc<PoolTable> {
    POOLS.get_or_init(Default::default)
}

/// What `victory_hle`'s physical-memory observer forwards its four calls to
/// (`pool_created`, `pool_released`, `mapped`, `unmapped`): a plain handle on the pool table the
/// native host reads, safe to call from any title thread, before or after the GPU exists.
pub fn pool_observer() -> Arc<dyn PoolObserver> {
    pools().clone()
}

/// Called with the event handle (as the title gave it) when a fence a title waits on with
/// `SetEventOnCompletion` is reached. The runtime sets it; without one, events are not signalled.
static EVENT_HOOK: OnceLock<fn(usize)> = OnceLock::new();

pub fn set_event_hook(hook: fn(usize)) {
    let _ = EVENT_HOOK.set(hook);
}

pub(crate) fn signal_event(event: usize) {
    if let Some(hook) = EVENT_HOOK.get() {
        hook(event);
    }
}

fn lock() -> std::sync::MutexGuard<'static, Option<Shared>> {
    TITLE.lock().unwrap_or_else(|e| e.into_inner())
}

use super::textures::{lock_traced, SYNC_PHASES};

/// With [`lock_traced`]: `ExecuteIndirect` executions recorded, their records, and microseconds
/// under the lock finding the pipeline (`graphics`, `pipe`) and recording the records.
static INDIRECT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Adds one `ExecuteIndirect` of `records` to [`INDIRECT`]: begun at `start`, its pipeline found
/// at `found`, its records recorded now.
fn note_indirect(records: u32, start: std::time::Instant, found: std::time::Instant) {
    if lock_traced() {
        INDIRECT[0].fetch_add(1, Ordering::Relaxed);
        INDIRECT[1].fetch_add(u64::from(records), Ordering::Relaxed);
        INDIRECT[2].fetch_add((found - start).as_micros() as u64, Ordering::Relaxed);
        INDIRECT[3].fetch_add(found.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
}

/// Adds one taking of `TITLE` at `at` (file, line) to the trace, and logs it once a second.
fn note_lock(at: (&'static str, u32), wait: std::time::Duration, hold: std::time::Duration) {
    type Stats = std::collections::HashMap<(&'static str, u32), [u64; 4]>;
    static STATS: Mutex<Option<(std::time::Instant, Stats)>> = Mutex::new(None);
    let mut stats = STATS.lock().unwrap_or_else(|e| e.into_inner());
    let (since, by) = stats.get_or_insert_with(|| (std::time::Instant::now(), Default::default()));
    let s = by.entry(at).or_default();
    let (wait, hold) = (wait.as_micros() as u64, hold.as_micros() as u64);
    *s = [s[0] + 1, s[1] + wait, s[2] + hold, s[3].max(hold)];
    if since.elapsed().as_secs() < 1 {
        return;
    }
    let secs = since.elapsed().as_secs_f32();
    let mut rows: Vec<_> = by.drain().collect();
    rows.sort_by_key(|(_, s)| std::cmp::Reverse(s[2]));
    let held: u64 = rows.iter().map(|(_, s)| s[2]).sum();
    let waited: u64 = rows.iter().map(|(_, s)| s[1]).sum();
    let top: Vec<String> = rows
        .iter()
        .take(12)
        .map(|((file, line), s)| {
            let file = file.rsplit('/').next().unwrap_or(file);
            format!("{file}:{line} n={} held={}ms waited={}ms longest={}ms", s[0], s[2] / 1000, s[1] / 1000, s[3] / 1000)
        })
        .collect();
    let phase = |i: usize| SYNC_PHASES[i].swap(0, Ordering::Relaxed) / 1000;
    let indirect = |i: usize| INDIRECT[i].swap(0, Ordering::Relaxed);
    tracing::info!(
        "title lock in the last {secs:.1} s: held {} ms, waited {} ms; at submissions: keep_named {} ms, keep_to_budget {} ms, give_up_covered {} ms, probes {} ms; ExecuteIndirect: {} executions, {} records, pipelines {} ms, records {} ms; {}",
        held / 1000,
        waited / 1000,
        phase(0),
        phase(1),
        phase(2),
        phase(3),
        indirect(0),
        indirect(1),
        indirect(2) / 1000,
        indirect(3) / 1000,
        top.join("; ")
    );
    *stats = None;
}

/// Runs `f` on the native host, made on first use; `None` if there is no Metal device (the call
/// is then ignored, as when there is no host GPU on Windows).
#[track_caller]
pub(crate) fn with_title<R>(f: impl FnOnce(&mut MetalTitle) -> R) -> Option<R> {
    if !lock_traced() {
        return with_title_untraced(f);
    }
    let at = std::panic::Location::caller();
    let asked = std::time::Instant::now();
    let mut got = None;
    let r = with_title_untraced(|t| {
        got = Some(std::time::Instant::now());
        f(t)
    });
    if let Some(got) = got {
        note_lock((at.file(), at.line()), got - asked, got.elapsed());
    }
    r
}

fn with_title_untraced<R>(f: impl FnOnce(&mut MetalTitle) -> R) -> Option<R> {
    let mut guard = lock();
    if guard.is_none() {
        if FAILED.load(Ordering::Relaxed) {
            return None;
        }
        match Metal::new() {
            Ok(metal) => {
                let console = crate::console::current();
                let (gpu_optimal, standard) = console.title_memory();
                let budget =
                    super::textures::texture_budget(std::env::var("VICTORY_METAL_TEXTURE_BUDGET_MB").ok().as_deref());
                let suggested = super::textures::suggested_texture_budget(
                    metal.recommended_working_set(),
                    (gpu_optimal + standard) as u64,
                );
                tracing::info!(
                    console = console.name(),
                    title_memory_mib = (gpu_optimal + standard) / (1 << 20),
                    recommended_working_set_mib = metal.recommended_working_set() / (1 << 20),
                    texture_budget_mib = budget >> 20,
                    suggested_texture_budget_mib = suggested >> 20,
                    "native host: Metal"
                );
                let mut title = Title::new(metal, pools().clone());
                title.set_texture_budget(budget);
                *guard = Some(Shared(title));
                start_timer();
            }
            Err(e) => {
                FAILED.store(true, Ordering::Relaxed);
                tracing::warn!(error = %e, "no native host GPU");
                return None;
            }
        }
    }
    guard.as_mut().map(|t| f(&mut t.0))
}

/// Moves held work along and raises the title's copies of fence values as the GPU signals them
/// (titles read a fence's value from memory), without a call of the title's to drive it.
fn start_timer() {
    let _ = std::thread::Builder::new()
        .name("victory native host".into())
        .spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(1));
                let asked = std::time::Instant::now();
                let mut guard = lock();
                let got = std::time::Instant::now();
                if let Some(t) = guard.as_mut() {
                    refresh(&mut t.0);
                }
                drop(guard);
                if lock_traced() {
                    note_lock(("timer refresh", 0), got - asked, got.elapsed());
                }
            }
        });
}

fn refresh(t: &mut MetalTitle) {
    t.pump();
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|l| l.elapsed().as_secs() >= 5) {
            let stuck = t.stuck(std::time::Duration::from_secs(2));
            if !stuck.is_empty() {
                *last = Some(std::time::Instant::now());
                tracing::warn!("work held for a wait that does not hold: {stuck:?}");
                // What a held queue or a fence waits for may be owed by a command buffer the GPU
                // lost (out of memory): those are paid from the CPU so the title goes on.
                let lost = victory_metal::gfx::recover_lost();
                if lost > 0 {
                    tracing::warn!("recovered {lost} command buffers the GPU never reported on");
                }
                // Nothing is submitted while every queue is held, so the per-submission report
                // of command buffers the GPU has not finished would stay silent.
                if env_set!("VICTORY_TRACE_GPU_FAILS") {
                    let flying = victory_metal::gfx::report_in_flight();
                    let order: Vec<String> = t
                        .backend_queues()
                        .map(|(k, q)| (k, q.order_state()))
                        .filter(|(_, (done, made))| done != made)
                        .map(|(k, (done, made))| format!("queue {k:#x} at {done} of {made}"))
                        .collect();
                    tracing::warn!(
                        "command buffers in flight while work is held: {flying}; order events behind: {order:?}; commands dropped at unmapped memory so far: {}",
                        t.host.unmapped()
                    );
                }
            }
        }
    }
    for (fence, value) in t.completed() {
        crate::fence::sync_host(fence as This, value);
    }
}

/// Runs `f` on the native host and a title list's recording.
#[track_caller]
pub(crate) fn with_list<R>(
    this: This,
    f: impl FnOnce(&mut MetalTitle, &mut MetalList) -> R,
) -> Option<R> {
    if this.is_null() {
        return None;
    }
    with_title(|t| {
        let list = crate::list::native(this);
        let mut list = list.lock().unwrap_or_else(|e| e.into_inner());
        f(t, &mut list)
    })
}

// --- queues and fences ---

/// `ExecuteCommandLists`.
pub(crate) fn submit(queue: This, lists: &[This]) {
    if env_set!("VICTORY_TRACE_WRITES") {
        tracing::warn!("submit to queue {queue:p}: lists {lists:?}");
    }
    // One submission at a time, in the order they came: the lock below is let go while the
    // textures are read, and the next submission must not overtake this one meanwhile.
    static ORDER: Mutex<()> = Mutex::new(());
    let _order = ORDER.lock().unwrap_or_else(|e| e.into_inner());
    // Tests share one title and count the uploads of their own `sync_dirty` calls, which another
    // test's submission with textures read but not yet uploaded would upset: there the lock is
    // kept from the probes to the uploads (`Title::submit`).
    let unlocked = !cfg!(test);
    // The lists' snapshots hold `Rc`s the recording threads share: they are taken and dropped
    // under the title lock, once here and once for the submission below.
    let segments = |t: &MetalTitle| {
        let mut segments = Vec::new();
        for &l in lists.iter().filter(|l| !l.is_null()) {
            let list = crate::list::native(l);
            segments.extend(list.lock().unwrap_or_else(|e| e.into_inner()).segments(t));
        }
        segments
    };
    let mut named = Default::default();
    if unlocked {
        let jobs = with_title(|t| {
            if t.names_wanted() {
                named = t.keep_named(segments(t).iter().map(|(l, _)| l));
            }
            t.sync_jobs()
        })
        .unwrap_or_default();
        for batch in super::textures::batches(jobs) {
            // Without the lock: the title's other threads go on recording.
            let prepared = super::textures::prepare(&batch);
            with_title(|t| t.sync_apply(prepared));
        }
    }
    with_title(|t| {
        // What the GPU drew, cleared or wrote through views is no longer filled from title
        // memory, which the title changes under its render targets (noise uploaded over them).
        let drew = std::mem::take(&mut *DREW.lock().unwrap_or_else(|e| e.into_inner()));
        for key in drew.into_iter().chain(t.host.take_gpu_written()) {
            t.gpu_written(key);
        }
        if t.ensure_queue(queue as usize).is_err() {
            t.let_named_go(named);
            return;
        }
        let segments = segments(t);
        if unlocked {
            t.submit_synced(queue as usize, segments);
        } else {
            t.submit(queue as usize, segments);
        }
        t.let_named_go(named);
        // `VICTORY_TRACE_DESCRIPTORS=sites`: the heaps' pages are closed again for the next
        // interval, so the title's first store into each is seen.
        if super::descriptor_trace::sites() {
            victory_platform::watch::watch(&t.host.heap_ranges());
        }
    });
}

pub(crate) fn queue_signal(queue: This, fence: This, value: u64) {
    let initial = crate::fence::initial(fence);
    with_title(|t| {
        let _ = t.ensure_queue(queue as usize);
        t.signal_queue(queue as usize, fence as usize, initial, value);
    });
}

pub(crate) fn queue_wait(queue: This, fence: This, value: u64) {
    let initial = crate::fence::initial(fence);
    with_title(|t| {
        let _ = t.ensure_queue(queue as usize);
        t.wait_queue(queue as usize, fence as usize, initial, value);
    });
}

pub(crate) fn queue_released(queue: This) {
    with_title(|t| t.forget_queue(queue as usize));
}

/// `ID3D12Fence::Signal`.
pub(crate) fn fence_signal(fence: This, value: u64) -> bool {
    let initial = crate::fence::initial(fence);
    with_title(|t| {
        t.signal_cpu(fence as usize, initial, value);
        crate::fence::set(fence, value);
    })
    .is_some()
}

/// Syncs fence `fence`'s completed value from the host, queues pumped first.
pub(crate) fn fence_poll(fence: This) {
    let initial = crate::fence::initial(fence);
    with_title(|t| {
        t.pump();
        let value = t.fence_value(fence as usize, initial);
        crate::fence::sync_host(fence, value);
    });
}

/// `GetCompletedValue` of a fence that has no GPU behind it yet: nothing to ask.
pub(crate) fn fence_released(fence: This) {
    with_title(|t| t.forget_fence(fence as usize));
}

/// Blocks until fence `fence` reaches `value` (the title's `SetEventOnCompletion` with no event):
/// held work keeps moving while it waits. False after `timeout`.
pub(crate) fn fence_wait(fence: This, value: u64, timeout: std::time::Duration) -> bool {
    let initial = crate::fence::initial(fence);
    let start = std::time::Instant::now();
    loop {
        match with_title(|t| t.try_wait(fence as usize, initial, value)) {
            Some(true) => return true,
            None => return false,
            Some(false) => {}
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
}

// --- present ---

/// Gives the host the app's drawable layer (a `CAMetalLayer`, by address; it must outlive the
/// host): frames the title presents are drawn into it from then on. Without one, `PresentX` shows
/// nothing.
pub fn set_layer(layer: *mut std::ffi::c_void) -> Result<(), String> {
    with_title(|t| t.set_surface(layer)).unwrap_or_else(|| Err("no native host GPU".into()))
}

/// A layer drawing to the host's device, `width` by `height`, for an app that has none (or a test):
/// hand [`victory_metal::present::Layer::as_ptr`] to [`set_layer`] and keep the layer alive.
pub fn create_layer(width: usize, height: usize) -> Result<victory_metal::present::Layer, String> {
    with_title(|t| t.host.backend.create_layer(width, height)).ok_or_else(|| "no native host GPU".into())
}

/// `VICTORY_TRACE_TARGETS=1`: per frame, what drew into or cleared which title texture, and what
/// was presented (logged at each present).
pub(crate) fn tracing_targets() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_set!("VICTORY_TRACE_TARGETS"))
}

/// Draws and clears by title texture since the last present, and dropped texture operations.
static TRACE: Mutex<Option<std::collections::HashMap<usize, [u32; 3]>>> = Mutex::new(None);
/// Draws dropped since the last present, by reason (with `VICTORY_TRACE_TARGETS`).
static DROP_REASONS: Mutex<Vec<(&'static str, u32)>> = Mutex::new(Vec::new());
/// Draws dropped since the last present for want of a host pipeline, by shaders and targets.
static DROP_PIPES: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());
static DROPPED_OPS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Textures a recorded draw or clear writes, made the GPU's ([`Title::gpu_written`]) at the next
/// submission.
static DREW: Mutex<std::collections::BTreeSet<usize>> = Mutex::new(std::collections::BTreeSet::new());

/// Counts texture `key` for the frame trace: `which` 0 drawn or copied into, 1 cleared, 2 a draw
/// into it dropped. Drawn and cleared, it is also the GPU's from the next submission on ([`DREW`]).
fn trace_bump(key: usize, which: usize) {
    if which < 2 {
        DREW.lock().unwrap_or_else(|e| e.into_inner()).insert(key);
    }
    if tracing_targets() {
        TRACE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().entry(key).or_default()[which] += 1;
    }
}

/// `VICTORY_DUMP_TITLE=<dir>,<seconds>,<seconds>...`: at the first present after each time, the
/// title memory behind every 8-bit colour target drawn to since the last present is read whole,
/// the fraction of non-zero bytes logged, and the memory detiled into a scratch texture and
/// written as `<dir>/m<time>_<n>.ppm`: what the title (CPU, DMA) put there, whatever the GPU did.
#[inline(never)]
fn dump_title_memory(stats: &std::collections::HashMap<usize, [u32; 3]>) {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    static DONE: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let start = START.get_or_init(std::time::Instant::now);
    let Ok(v) = std::env::var("VICTORY_DUMP_TITLE") else { return };
    let mut parts = v.split(',');
    let dir = parts.next().unwrap_or(".").to_owned();
    let now = start.elapsed().as_secs();
    let Some(time) = parts
        .filter_map(|p| p.parse::<u64>().ok())
        .find(|&t| now >= t && !DONE.lock().unwrap_or_else(|e| e.into_inner()).contains(&t))
    else {
        return;
    };
    DONE.lock().unwrap_or_else(|e| e.into_inner()).push(time);
    with_title(|t| {
        for (n, key) in stats.keys().enumerate() {
            let Some(info) = crate::resource::texture_info(*key as This) else { continue };
            if !matches!(info.format, 28 | 87 | 91 | 29) {
                continue;
            }
            let tiled = super::textures::read_memory(info.memory, info.size);
            let nz = tiled.iter().filter(|&&b| b != 0).count();
            tracing::info!(time, n, key = format!("{key:#x}"), at = format!("{:#x}", info.memory as usize), size = info.size, nonzero = nz, fraction = nz as f64 / tiled.len().max(1) as f64, "title memory of a colour target");
            let Some(desc) = info.desc() else { continue };
            let Ok(tex) = t.host.texture(&desc) else { continue };
            if super::textures::upload(&t.host.backend, &tex, &info, &tiled).is_err() {
                continue;
            }
            let (w, h) = (info.width as usize, info.height as usize);
            let mut px = vec![0u8; w * h * 4];
            victory_backend::resources::ResourceBackend::read_texture(&t.host.backend, &tex, 0, 0, &mut px, w * 4, w * h * 4);
            let bgra = matches!(info.format, 87 | 91);
            let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
            out.extend(px.as_chunks::<4>().0.iter().flat_map(|p| if bgra { [p[2], p[1], p[0]] } else { [p[0], p[1], p[2]] }));
            write_dump(&dir, &format!("m{time}_{n}.ppm"), &out);
        }
    });
}

/// Writes one image of a dump switch (`VICTORY_DUMP_TITLE`, `VICTORY_DUMP_TARGETS`,
/// `VICTORY_TRACE_PASSES`) into `dir`, making the folder first. The first write that fails is
/// logged; later failures are not, so a bad folder costs one line, not one per image.
fn write_dump(dir: &str, name: &str, bytes: &[u8]) -> bool {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let dir = std::path::Path::new(dir);
    let result = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(dir.join(name), bytes));
    if let Err(e) = &result {
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!(error = %e, "dump image {} not written (later failures are not logged)", dir.join(name).display());
        }
    }
    result.is_ok()
}

#[cfg(test)]
#[test]
fn a_dump_makes_its_folder_and_reports_a_write_it_cannot_make() {
    let base = std::env::temp_dir().join(format!("victory-dump-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("not/made/yet");
    assert!(write_dump(dir.to_str().unwrap(), "p0.ppm", b"P6\n1 1\n255\n\0\0\0"));
    assert_eq!(std::fs::read(dir.join("p0.ppm")).unwrap().len(), 14);
    // A file where the folder should be: the write fails and says so, without a panic.
    let blocked = base.join("file");
    std::fs::write(&blocked, b"").unwrap();
    assert!(!write_dump(blocked.join("sub").to_str().unwrap(), "p1.ppm", b""));
    let _ = std::fs::remove_dir_all(&base);
}

/// `VICTORY_DUMP_TARGETS=<dir>,<seconds>`: once, at the first present after that many seconds,
/// every 8-bit colour target drawn to since the last present is written as `<dir>/t<n>.ppm`; HDR
/// and 10-bit targets (DXGI 2, 10, 24, 26) are tone-mapped into `..._f<format>.ppm`, their range logged.
fn dump_targets(stats: &std::collections::HashMap<usize, [u32; 3]>) {
    use std::sync::atomic::AtomicBool;
    static DONE: AtomicBool = AtomicBool::new(false);
    static LAST: Mutex<Option<u64>> = Mutex::new(None);
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    let Ok(v) = std::env::var("VICTORY_DUMP_TARGETS") else { return };
    // `<dir>,<seconds>[,<every>]`: from that second on, once or every that many seconds.
    let mut parts = v.split(',');
    let dir = parts.next().unwrap_or(".").to_owned();
    let secs = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(25);
    let every = parts.next().and_then(|s| s.parse::<u64>().ok());
    let now = start.elapsed().as_secs();
    let due = match (every, *LAST.lock().unwrap_or_else(|e| e.into_inner())) {
        (Some(e), Some(last)) => now >= last + e,
        _ => true,
    };
    if now < secs || !due || (every.is_none() && DONE.swap(true, Ordering::Relaxed)) {
        return;
    }
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
    with_title(|t| {
        for (n, key) in stats.keys().enumerate() {
            let Some(info) = crate::resource::texture_info(*key as This) else { continue };
            let (w, h) = (info.width as usize, info.height as usize);
            if matches!(info.format, 2 | 10 | 24 | 26) {
                // HDR and 10-bit targets: tone-mapped to 8 bits, with their range logged.
                let Some(tex) = t.texture_of(*key) else { continue };
                let bpp = match info.format { 2 => 16, 10 => 8, _ => 4 };
                let mut raw = vec![0u8; w * h * bpp];
                victory_backend::resources::ResourceBackend::read_texture(&t.host.backend, &tex, 0, 0, &mut raw, w * bpp, w * h * bpp);
                let rgb: Vec<[f32; 3]> = raw.chunks_exact(bpp).map(|p| decode_hdr(info.format, p)).collect();
                let finite = rgb.iter().flatten().filter(|v| v.is_finite());
                let (mut max, mut sum, mut count, mut lit) = (0f32, 0f64, 0usize, 0usize);
                for v in finite {
                    max = max.max(*v);
                    sum += f64::from(*v);
                    count += 1;
                    lit += usize::from(*v > 1e-4);
                }
                let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
                out.extend(rgb.iter().flat_map(|c| c.map(|v| if v.is_finite() && v > 0.0 { ((v / (1.0 + v)).sqrt() * 255.0) as u8 } else { 0 })));
                write_dump(&dir, &format!("t{n}_{now}_{:x}_f{}.ppm", info.memory as usize, info.format), &out);
                tracing::info!(n, key = format!("{key:#x}"), w, h, format = info.format, max, mean = sum / count.max(1) as f64, lit = lit as f64 / (rgb.len() * 3).max(1) as f64, "target dumped");
                continue;
            }
            if !matches!(info.format, 28 | 87 | 91 | 29) {
                continue;
            }
            let Some(tex) = t.texture_of(*key) else { continue };
            let mut px = vec![0u8; w * h * 4];
            victory_backend::resources::ResourceBackend::read_texture(&t.host.backend, &tex, 0, 0, &mut px, w * 4, w * h * 4);
            let bgra = matches!(info.format, 87 | 91);
            let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
            out.extend(px.as_chunks::<4>().0.iter().flat_map(|p| if bgra { [p[2], p[1], p[0]] } else { [p[0], p[1], p[2]] }));
            write_dump(&dir, &format!("t{n}_{now}_{:x}.ppm", info.memory as usize), &out);
            // The alpha channel as grey.
            let mut alpha = format!("P6\n{w} {h}\n255\n").into_bytes();
            alpha.extend(px.as_chunks::<4>().0.iter().flat_map(|p| [p[3], p[3], p[3]]));
            write_dump(&dir, &format!("t{n}_{now}_{:x}_alpha.ppm", info.memory as usize), &alpha);
            tracing::info!(n, key = format!("{key:#x}"), w, h, "target dumped");
        }
    });
}

/// One texel of an HDR or 10-bit colour target (DXGI 2, 10, 24, 26) as linear RGB.
fn decode_hdr(format: u32, p: &[u8]) -> [f32; 3] {
    let word = |i: usize| u32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
    // The magnitude of a small float with `mbits` mantissa bits and a 5-bit exponent.
    let small = |v: u32, mbits: u32| {
        let (e, m) = ((v >> mbits) & 0x1f, v & ((1 << mbits) - 1));
        match (e, m) {
            (0, m) => m as f32 * 2f32.powi(-14 - mbits as i32),
            (31, 0) => f32::INFINITY,
            (31, _) => f32::NAN,
            _ => (1.0 + m as f32 / (1 << mbits) as f32) * 2f32.powi(e as i32 - 15),
        }
    };
    match format {
        2 => [0, 4, 8].map(|i| f32::from_bits(word(i))),
        10 => [0, 2, 4].map(|i| {
            let h = u32::from(u16::from_le_bytes([p[i], p[i + 1]]));
            let v = small(h & 0x7fff, 10);
            if h >> 15 == 1 { -v } else { v }
        }),
        24 => [0, 10, 20].map(|s| ((word(0) >> s) & 0x3ff) as f32 / 1023.0),
        _ => {
            let v = word(0);
            [small(v & 0x7ff, 6), small((v >> 11) & 0x7ff, 6), small(v >> 22, 5)]
        }
    }
}

#[test]
fn hdr_dump_preserves_non_finite_channels() {
    let rgba16 = |words: [u16; 4]| {
        let bytes: Vec<u8> = words.into_iter().flat_map(u16::to_le_bytes).collect();
        decode_hdr(10, &bytes)
    };
    let rgb11 = |r: u32, g: u32, b: u32| {
        decode_hdr(26, &(r | (g << 11) | (b << 22)).to_le_bytes())
    };

    let [r, g, b] = rgba16([0x7c00, 0xfc00, 0xfe00, 0]);
    assert_eq!(r, f32::INFINITY);
    assert_eq!(g, f32::NEG_INFINITY);
    assert!(b.is_nan());
    assert_eq!(rgba16([0x3c00, 0xb800, 1, 0]), [1.0, -0.5, 2f32.powi(-24)]);

    let [r, g, b] = rgb11(0x7c0, 0x7e0, 0x3e0);
    assert_eq!(r, f32::INFINITY);
    assert!(g.is_nan());
    assert_eq!(b, f32::INFINITY);
    assert_eq!(rgb11(0x3c0, 1, 0x1c0), [1.0, 2f32.powi(-20), 0.5]);
}

/// A texture operation the native host does not do (copies, resolves), counted by the trace.
pub(crate) fn dropped_op(what: &str, dst: This, src: This) {
    crate::list::DROPPED_KINDS[3].fetch_add(1, Ordering::Relaxed);
    warn_once("a texture copy or resolve");
    // Once per operation and title formats (0: a buffer or not a texture), so a refused kind of
    // copy shows what it was.
    static SEEN: Mutex<Vec<(String, u32, u32)>> = Mutex::new(Vec::new());
    let format = |r: This| crate::resource::texture_info(r).map_or(0, |i| i.format);
    let key = (what.to_owned(), format(src), format(dst));
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&key) {
        tracing::warn!(what, src_format = key.1, dst_format = key.2, "a texture copy refused (first of this kind)");
        seen.push(key);
    }
    drop(seen);
    if tracing_targets() {
        DROPPED_OPS.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{what} {src:?}->{dst:?}"));
    }
}

/// `VICTORY_TRACE_RECORD_WRITERS`: one compute program's dispatches since the last present, run
/// or dropped: the buffers its tables hold for unordered access (title memory start and size),
/// and the textures they hold as shader resources and for unordered access.
#[derive(Default)]
struct RecordDispatches {
    buffers: std::collections::BTreeSet<(u64, u64)>,
    reads: std::collections::BTreeSet<usize>,
    writes: std::collections::BTreeSet<usize>,
}

/// `VICTORY_TRACE_RECORD_WRITERS`: the compute dispatches since the last present by program and
/// outcome, and each indirect mesh execution's first record address with its records and how
/// many had a group count of 0 in title memory as the execution was recorded.
#[derive(Default)]
struct RecordTrace {
    dispatches: std::collections::BTreeMap<String, RecordDispatches>,
    executions: std::collections::BTreeMap<u64, [u64; 2]>,
}

static RECORD_TRACE: Mutex<Option<RecordTrace>> = Mutex::new(None);

fn tracing_record_writers() -> bool {
    env_set!("VICTORY_TRACE_RECORD_WRITERS")
}

/// `VICTORY_TRACE_RECORD_WRITERS=<hash>[,<hash>...]`: the records watched are those of the
/// indirect dispatches of these compute shaders, not the mesh records (`None`: the mesh records).
fn record_writers_of() -> Option<&'static str> {
    static OF: OnceLock<Option<String>> = OnceLock::new();
    OF.get_or_init(|| std::env::var("VICTORY_TRACE_RECORD_WRITERS").ok().filter(|v| v.len() >= 16)).as_deref()
}

/// The records and zero records of the executions whose first record is inside one of `buffers`.
fn records_in(buffers: &std::collections::BTreeSet<(u64, u64)>, executions: &std::collections::BTreeMap<u64, [u64; 2]>) -> [u64; 2] {
    executions
        .iter()
        .filter(|(at, _)| buffers.iter().any(|&(start, size)| (start..start.saturating_add(size)).contains(at)))
        .fold([0; 2], |a, (_, n)| [a[0] + n[0], a[1] + n[1]])
}

/// A dropped pipeline is named once, so the log says which one, and the keys stop growing at the
/// limit rather than a title with thousands of dropped pipelines writing a line each frame.
#[cfg(test)]
#[test]
fn a_dropped_pipeline_is_named_once() {
    let mut seen = Vec::new();
    assert!(first_of_pipeline(&mut seen, "a", 2));
    assert!(!first_of_pipeline(&mut seen, "a", 2), "the same pipeline named twice");
    assert!(first_of_pipeline(&mut seen, "b", 2));
    assert!(!first_of_pipeline(&mut seen, "c", 2), "past the limit nothing more is named");
    assert_eq!(seen, ["a", "b"]);
}

#[cfg(test)]
#[test]
fn records_are_counted_for_the_buffers_that_hold_their_first_record() {
    let executions = [(0x1000, [4, 4]), (0x1ff4, [2, 1]), (0x2000, [8, 0])].into_iter().collect();
    assert_eq!(records_in(&[(0x1000, 0x1000)].into_iter().collect(), &executions), [6, 5]);
    assert_eq!(records_in(&[(0x1000, 0x1000), (0x1800, 0x1000)].into_iter().collect(), &executions), [14, 5]);
    assert_eq!(records_in(&[(0x3000, 0x10), (u64::MAX, 2)].into_iter().collect(), &executions), [0, 0]);
}

fn trace_record_dispatch(t: &MetalTitle, l: &MetalList, outcome: &str) {
    if !tracing_record_writers() {
        return;
    }
    let (buffers, reads, writes) = t.host.table_views(l.list.compute_args());
    let mut trace = RECORD_TRACE.lock().unwrap_or_else(|e| e.into_inner());
    let d = trace.get_or_insert_default().dispatches.entry(format!("{:?} {outcome}", stage_hashes(l.pipeline))).or_default();
    d.buffers.extend(buffers);
    d.reads.extend(reads);
    d.writes.extend(writes);
}

/// `VICTORY_TRACE_RECORD_WRITERS`, at each present: the frame's indirect mesh records and how
/// many were 0 as recorded (the GPU may still write them: a culling pass that ran fills them
/// later, one that was dropped never does); each compute program whose tables hold a record
/// buffer for unordered access, with the records in those buffers and the textures it reads;
/// and for each such texture, the compute programs that hold it for unordered access.
#[inline(never)]
fn trace_record_writers() {
    let Some(trace) = RECORD_TRACE.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    let total = trace.executions.values().fold([0u64; 2], |a, n| [a[0] + n[0], a[1] + n[1]]);
    if total[0] == 0 {
        return;
    }
    let texture = |r: usize| {
        let i = crate::resource::texture_info(r as This);
        let (f, w, h) = i.map_or((0, 0, 0), |i| (i.format, i.width, i.height));
        format!("{r:#x} fmt {f} {w}x{h}")
    };
    tracing::info!(records = total[0], zero = total[1], "mesh records");
    let mut read = std::collections::BTreeSet::new();
    for (name, d) in &trace.dispatches {
        let n = records_in(&d.buffers, &trace.executions);
        if n[0] == 0 {
            continue;
        }
        read.extend(&d.reads);
        let reads: Vec<String> = d.reads.iter().map(|&r| texture(r)).collect();
        tracing::info!(records = n[0], zero = n[1], holder = name, ?reads, "mesh record buffer holder");
    }
    for r in read {
        let writers: Vec<&String> = trace.dispatches.iter().filter(|(_, d)| d.writes.contains(&r)).map(|(n, _)| n).collect();
        tracing::info!(texture = texture(r), ?writers, "texture read by a mesh record buffer holder");
    }
}

#[inline(never)]
fn trace_present(resource: This) {
        let stats = TRACE.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        let ops = std::mem::take(&mut *DROPPED_OPS.lock().unwrap_or_else(|e| e.into_inner()));
        let reasons = std::mem::take(&mut *DROP_REASONS.lock().unwrap_or_else(|e| e.into_inner()));
        let mut pipes = std::mem::take(&mut *DROP_PIPES.lock().unwrap_or_else(|e| e.into_inner()));
        pipes.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        for (what, n) in &pipes {
            tracing::info!(n, what, "draws dropped (no host pipeline, or an indirect execution)");
        }
        let described: Vec<String> = with_title(|t| {
            stats
                .iter()
                .map(|(k, [d, c, x])| {
                    let i = crate::resource::texture_info(*k as This);
                    let (f, w, h, a) = i.map_or((0, 0, 0, 0), |i| (i.format, i.width, i.height, i.memory as usize));
                    let mark = if *k == resource as usize { " PRESENTED" } else { "" };
                    let _ = &t;
                    format!("{k:#x} fmt {f} {w}x{h} at {a:#x} draws {d} clears {c} dropped {x}{mark}")
                })
                .collect()
        })
        .unwrap_or_default();
        dump_targets(&stats);
        dump_title_memory(&stats);
        let pi = crate::resource::texture_info(resource);
        tracing::info!(
            present = ?resource,
            at = pi.as_ref().map_or(0, |i| i.memory as usize),
            fmt = pi.as_ref().map_or(0, |i| i.format),
            targets = ?described,
            dropped_ops = ?ops.iter().take(8).collect::<Vec<_>>(),
            dropped = ops.len(),
            copies = COPIES[1].swap(0, Ordering::Relaxed),
            ?reasons,
            "frame targets"
        );
}

/// `VICTORY_TRACE_PRESENT=<every>`: the title resources `PresentX` has shown.
static PRESENTED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Presents so far, counted before each one presents ([`skip_this_present`]).
static PRESENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn present_every() -> Option<u32> {
    static EVERY: OnceLock<Option<u32>> = OnceLock::new();
    *EVERY.get_or_init(|| std::env::var("VICTORY_TRACE_PRESENT").ok().and_then(|v| v.parse().ok()))
}

/// `VICTORY_TRACE_PRESENT=<every>`: a draw into a texture the title has presented (its present
/// pass), the first and then every `<every>`th, at most 12: its pipeline's shaders, root
/// parameters and binding, which textures its tables hold and how much of each is non-zero, and
/// the first bytes of its constant buffers, all as the draw is recorded.
fn trace_present_draw(t: &MetalTitle, l: &MetalList) {
    use std::sync::atomic::AtomicU32;
    static N: AtomicU32 = AtomicU32::new(0);
    let Some(every) = present_every().map(|e| e.max(1)) else { return };
    {
        let shown = PRESENTED.lock().unwrap_or_else(|e| e.into_inner());
        if !l.target_keys.iter().any(|k| shown.contains(k)) {
            return;
        }
    }
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n % every != 0 || n / every >= 12 {
        return;
    }
    let shaders = stage_hashes(l.pipeline);
    let targets: Vec<String> = l.target_keys.iter().map(|k| format!("{k:#x}")).collect();
    tracing::info!(n, pipeline = format!("{:#x}", l.pipeline), ?shaders, ?targets, "present draw");
    let (root, binding) = l.list.graphics_args();
    if let Some(b) = binding {
        // Filter, address u v w, mip LOD bias, anisotropy, comparison, border, min and max LOD.
        let ps = b.ps.as_ref().map(|p| &p.static_samplers);
        tracing::info!(vs = ?b.static_samplers, ?ps, "present draw static samplers");
    }
    t.host.trace_args(root, binding);
}

/// `PresentX` on title queue `queue`: title textures `planes` over the layer, the first under the
/// others (`Title::present`). The traces name the first.
pub(crate) fn present(queue: This, planes: &[This]) {
    let Some(&resource) = planes.first() else { return };
    PRESENTS.fetch_add(1, Ordering::Relaxed);
    if present_every().is_some() {
        let mut shown = PRESENTED.lock().unwrap_or_else(|e| e.into_inner());
        for &p in planes {
            if !shown.contains(&(p as usize)) {
                shown.push(p as usize);
            }
        }
    }
    // Diagnostic: VICTORY_PRESENT_DELAY_MS slows every present, to tell a trigger that follows
    // frames from one that follows time.
    static DELAY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let ms = *DELAY.get_or_init(|| {
        std::env::var("VICTORY_PRESENT_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
    });
    if ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    if tracing_record_writers() {
        trace_record_writers();
    }
    if tracing_targets() {
        trace_present(resource);
    }
    pass_present(resource);
    let shown = with_title(|t| {
        let _ = t.ensure_queue(queue as usize);
        let keys: Vec<usize> = planes.iter().map(|&p| p as usize).collect();
        t.present(queue as usize, &keys)
    });
    match shown {
        Some(Err(e)) => tracing::warn!(error = %e, "a frame was not presented"),
        Some(Ok(false)) => {
            NO_TEXTURE.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    }
}

/// Frames presented to the layer so far.
pub fn frames_presented() -> u64 {
    with_title(|t| t.surface().map_or(0, |s| s.frames())).unwrap_or(0)
}

/// The pixels (BGRA) of the last frame presented, once the GPU has drawn it; for tests.
pub fn last_frame() -> Option<(usize, usize, Vec<u8>)> {
    with_title(|t| t.surface().and_then(|s| s.read_last())).flatten()
}

// --- resources and descriptors ---

/// A buffer resource object `res` of `len` bytes at title address `addr`.
/// `own`: its memory is the host's (committed, or in a heap), not title memory a pool holds.
pub(crate) fn buffer_created(res: This, addr: u64, len: u64, own: bool) {
    with_title(|t| match own {
        true => t.host.register_own_buffer(res as usize, addr, len),
        false => t.host.register_buffer(res as usize, addr, len),
    });
}

/// A pipeline object's last reference went: the host pipelines made for it are forgotten, as the
/// title makes thousands of variants (device slot 0x1b8) a minute and a new one often gets a freed
/// one's address (which drew text with the old variant's blend state: glyphs as boxes).
pub(crate) fn pipeline_released(pipeline: This) {
    let key = pipeline as usize;
    with_title(|t| {
        t.pipelines.remove(&key);
        t.console_pipes.retain(|(k, _), _| *k != key);
        t.thread_pipes.remove(&key);
    });
}

pub(crate) fn resource_released(res: This) {
    with_title(|t| {
        t.host.release_resource(res as usize);
        t.texture_released(res as usize);
    });
}

/// A title texture object: its host texture is made, and filled from title memory when work is
/// next submitted.
pub(crate) fn texture_created(res: This) {
    if let Some(info) = crate::resource::texture_info(res) {
        with_title(|t| t.texture_created(res as usize, info));
    }
}

/// `OMSetRenderTargets`: the host textures of the views' resources, in the views' formats.
pub(crate) fn targets(this: This, color: &[u64], depth: u64) {
    with_list(this, |t, l| {
        let views: Vec<_> = color.iter().map(|&h| crate::descriptor::rtv_record(h)).collect();
        let depth_key = crate::descriptor::dsv_record(depth).map(|r| r.resource as usize);
        let depth = depth_key.and_then(|k| t.texture_of(k));
        l.target_keys = views.iter().flatten().map(|r| r.resource as usize).chain(depth_key).collect();
        // A view the host cannot make keeps its slot: binding the rest would move every later
        // target down one, and `SV_TargetN` would write a surface this pass does not own.
        let made: Option<Vec<_>> = views
            .iter()
            .map(|slot| slot.and_then(|r| t.target_of(r)))
            .collect();
        let Some(made) = made else {
            l.targets_ready = false;
            l.targets = TargetFormats::default();
            l.target_keys.clear();
            l.list.set_render_targets(&[], None);
            warn_once("a render target the host cannot make; the passes that use it are refused");
            return;
        };
        l.targets_ready = true;
        l.targets = TargetFormats {
            color: made.iter().map(|(_, format)| *format).collect(),
            depth: depth_key.and_then(|k| t.format_of(k)),
        };
        let color: Vec<_> = made.into_iter().map(|(texture, _)| texture).collect();
        // Debugging: no depth attachment at all.
        let drop_depth = env_set!("VICTORY_DEBUG_NO_DEPTH_ATTACH");
        if drop_depth {
            l.targets.depth = None;
        }
        l.list.set_render_targets(&color, depth.as_ref().filter(|_| !drop_depth));
    });
}

/// `ClearRenderTargetView` against the attachment named by the descriptor.
pub(crate) fn clear_rtv(this: This, handle: u64, color: [f32; 4], rects: &[crate::list::Rect]) {
    with_list(this, |t, l| {
        if let Some(record) = crate::descriptor::rtv_record(handle)
            && let Some((texture, _)) = t.target_of(record)
        {
            trace_bump(record.resource as usize, 1);
            if pass_on() {
                pass_note_op(l, &format!("clear-rtv {color:?} rects={}", rects.len()), None, Some(record.resource as usize));
            }
            if rects.is_empty() {
                l.list.clear_render_target(&texture, color);
            } else {
                l.list.clear_render_target_rects(&texture, color, rects);
            }
        }
    });
}

#[inline(never)]
fn trace_clear_dsv(flags: u32, depth: f32) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n < 6 || (n % 40 == 0 && n < 3000) {
        tracing::info!(flags, depth, n, "ClearDepthStencilView");
    }
}

/// `ClearDepthStencilView`: depth (flag 1) and stencil (flag 2) are independent.
pub(crate) fn clear_dsv(this: This, handle: u64, flags: u32, depth: f32, stencil: u8, count: u32) {
    if tracing_targets() {
        trace_clear_dsv(flags, depth);
    }
    // Neither rectangle bounds nor attachment mip/layer selection are represented by
    // NativeList's clear command. Do not widen an unsupported clear to the base texture.
    if count != 0 || flags & 3 == 0 {
        return;
    }
    let Some(record) = crate::descriptor::dsv_record(handle).filter(|r| r.native_dsv_base_view()) else {
        return;
    };
    if !crate::resource::native_dsv_clear_supported(record.resource) {
        return;
    }
    with_list(this, |t, l| {
        if let Some(tex) = t.texture_of(record.resource as usize) {
            trace_bump(record.resource as usize, 1);
            if pass_on() {
                pass_note_op(l, &format!("clear-dsv flags={flags} depth={depth}"), None, Some(record.resource as usize));
            }
            l.list.clear_depth_stencil(
                &tex,
                (flags & 1 != 0).then_some(depth),
                (flags & 2 != 0).then_some(stencil),
            );
        }
    });
}

/// Shader-visible descriptor heaps by address range: start, end, sampler heap, count. The host
/// heap is made when a list first names the heap, from what the title wrote by then.
static HEAPS: Mutex<Vec<(u64, u64, bool, usize)>> = Mutex::new(Vec::new());

pub(crate) fn heap_created(start: u64, samplers: bool, count: usize) {
    let step = if samplers { 16 } else { 32 };
    HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((start, start + step * count as u64, samplers, count));
}

pub(crate) fn heap_released(start: u64) {
    HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|h| h.0 != start);
    with_title(|t| t.host.drop_heap(start));
}

/// The host heap the descriptor at `handle` is in (made now if it was not) and its index.
fn heap_of(t: &mut MetalTitle, handle: u64) -> Option<(Rc<super::list::NativeHeap<Metal>>, usize)> {
    if let Some(found) = t.host.heap_at(handle) {
        return Some(found);
    }
    let (start, _, samplers, count) = HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .find(|h| (h.0..h.1).contains(&handle))?;
    let kind = if samplers {
        HeapKind::Sampler
    } else {
        HeapKind::Resource
    };
    let step = if samplers { 16 } else { 32 };
    match t.host.heap(kind, start, count) {
        Ok(heap) => {
            // What the title wrote before the heap was made.
            for i in 0..count as u64 {
                let _ = t.host.mirror(start + i * step);
            }
            t.host.heap_at(handle).or(Some((heap, 0)))
        }
        Err(e) => {
            tracing::warn!(error = %e, "no host descriptor heap");
            None
        }
    }
}

/// The title wrote a view at `handle` (the call `descriptor::mirror` is on Windows).
pub(crate) fn mirror(handle: u64) {
    with_title(|t| {
        match crate::descriptor::view(handle) {
            // A texture the title placed in its own memory has no resource object: the host
            // makes one the first time a view names it.
            Some(crate::descriptor::View::Placed(_, res, d)) if res[0] > 1 => {
                let address = u64::from(d[10]) | u64::from(d[11]) << 32;
                let key = super::textures::placed_key(address, &res);
                if !t.host.knows(key)
                    && let Some(info) = crate::resource::placed_info(address, &res)
                    && let Some((pool, _)) = t.host.memory().resolve(address, 1)
                {
                    t.texture_placed(address, key, pool.id, info.size);
                    if !t.alias_placed(address, key, &info) {
                        t.texture_created(key, info);
                        t.realize(key);
                    }
                }
            }
            // A view of a texture object that no list has used yet.
            Some(
                crate::descriptor::View::Shader(r, _) | crate::descriptor::View::Unordered(r, ..),
            ) => {
                t.realize(r);
            }
            _ => {}
        }
        if let Err(e) = t.host.mirror(handle) {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if N.fetch_add(1, Ordering::Relaxed) < 3000 {
                tracing::info!(error = %e, handle = format!("{handle:#x}"), "a descriptor was not mirrored");
            }
        }
    });
}

// --- list recording ---

pub(crate) fn set_pipeline(this: This, pipeline: This) {
    with_list(this, |_, l| l.pipeline = pipeline as usize);
}

/// The host pipeline of title pipeline `key` for a draw into `targets`, made at first use. A
/// console pipeline's state names no target formats, so it is made again for each set of targets.
fn pipe(t: &mut MetalTitle, key: usize, targets: &TargetFormats) -> Pipe<Metal> {
    if let Some(p) = t.pipelines.get(&key) {
        return p.clone();
    }
    let console_key = (key, targets.clone());
    if let Some(p) = t.console_pipes.get(&console_key) {
        return p.clone();
    }
    // A cold first world frame binds ~1,300 pipelines; translating them all here holds the frame
    // past the title's watchdog. Once the frame has spent its budget, a pipeline whose shaders are
    // not translated yet is put off: its work is dropped this time (not cached, so a later draw
    // makes it), and its shaders go to the front of the prewarm pool.
    let frame = crate::frame::current();
    let left = frame_left();
    if left.is_zero()
        && let Some((stages, _)) = crate::pipeline::native_stages(key as This)
        && stages.iter().any(|(_, s)| !s.native_ready())
    {
        for (_, s) in stages.iter().filter(|(_, s)| !s.native_ready()) {
            crate::pipeline::prewarm_next(s);
        }
        let n = PUT_OFF.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::info!(frame, put_off = n, "pipelines put off for their translations so far");
        }
        return Pipe::Refused;
    }
    // A pipeline Metal is still compiling when the budget ends is put off the same way.
    t.compile_wait = compile_wait(t);
    let put_off = t.shaders.put_off;
    let (made, console) = make_pipe(t, key, targets);
    if t.shaders.put_off != put_off {
        return made;
    }
    if console {
        t.console_pipes.insert(console_key, made.clone());
    } else {
        t.pipelines.insert(key, made.clone());
    }
    made
}

/// What the current frame has left of its budget for new pipelines (zero: spent).
fn frame_left() -> std::time::Duration {
    BUDGET.lock().unwrap_or_else(|e| e.into_inner()).left(crate::frame::current(), std::time::Instant::now(), crate::prewarm::FIRST_BIND_BUDGET)
}

/// [`frame_left`] for tests, which read it to see whether a compile spent its frame.
#[cfg(test)]
pub(crate) fn frame_left_now() -> std::time::Duration {
    frame_left()
}

/// Spends what the current frame has left of its budget for new pipelines: from here on [`pipe`]
/// puts off the frame's pipelines whose shaders are not translated yet, and [`compile_wait`] waits
/// 20 ms a pipeline then nothing, until the next frame starts with the budget whole again.
pub(crate) fn spend_frame_budget() {
    BUDGET.lock().unwrap_or_else(|e| e.into_inner()).spend(crate::frame::current(), std::time::Instant::now());
}

/// A pipeline compile that ended in `error`: if Metal's compiler died on it rather than refusing
/// a shader the host cannot run ([`victory_metal::is_compiler_crash`]), the frame spends the rest
/// of its pipeline budget. One frame on 27 November spent 7.3 s on nine crashes of the same
/// pipeline's compiles (issue #181), about 0.85 s each; with the budget spent, that frame's other
/// new pipelines are put off and retried in later frames, where the crash memory refuses the bad
/// ones at once. A single crash can still cost the frame the ~0.85 s it takes, or on macOS 15 the
/// ~30 s the compiler retries for, out of its budget.
pub(crate) fn compile_failed(name: &str, error: &str) {
    if !victory_metal::is_compiler_crash(error) {
        return;
    }
    spend_frame_budget();
    // The frame this was last logged for: one warning a frame, however many pipelines crash.
    static WARNED: Mutex<u64> = Mutex::new(u64::MAX);
    let frame = crate::frame::current();
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if *warned != frame {
        *warned = frame;
        tracing::warn!(frame, pipeline = name, "a compile crashed Metal's compiler; no new pipelines this frame");
    }
}

/// A compile that ended in a crash of Metal's compiler spends the rest of the frame's budget
/// (issue #181: nine of them held one frame for 7.3 s) and is what `compile_wait` sees, so the
/// frame is handed no new pipeline; one refused for a reason of the host's spends nothing.
#[cfg(test)]
#[test]
fn a_compiler_crash_spends_the_frame_budget() {
    fn whole_frame() {
        *BUDGET.lock().unwrap_or_else(|e| e.into_inner()) = crate::prewarm::FrameBudget::new();
    }
    struct Whole;
    impl Drop for Whole {
        fn drop(&mut self) {
            whole_frame();
        }
    }
    // The budget is the process's and every other test reads it under `TITLE`: hold it, and start
    // the frame here, so no test of theirs runs while this one has spent the budget.
    let _title = lock();
    whole_frame();
    let _whole = Whole;
    let before = frame_left_now();
    assert!(!before.is_zero(), "a frame starts with its budget");
    // A refusal of `make_render`'s, not a crash.
    compile_failed("a guessed pipeline", "a target format the host does not know");
    let left = frame_left_now();
    assert!(!left.is_zero(), "a refusal is not a crash");
    assert!(left <= before);
    assert!(!frame_spent_by_crash());

    compile_failed(
        "a guessed pipeline",
        "Compilation failed due to an interrupted connection: XPC_ERROR_CONNECTION_INTERRUPTED. \
         This error occurred after multiple retries.",
    );
    assert!(frame_left_now().is_zero(), "a crash spends the frame");
    assert!(frame_spent_by_crash(), "and `compile_wait` tells it from a frame out of time");
}

/// How long a new pipeline may hold the current frame while Metal makes it: what the frame has
/// left of its budget; past it, the few ms a pipeline the disk cache and the archive hold takes
/// (so a warm frame that outlasts its budget puts none off), until one is not made in them; then
/// nothing. A cold world frame asks for some 800 past its budget: 20 ms each would be 16 s. A
/// frame a crash spent gets nothing: the compiler service is down for the rest of it, and the
/// 20 ms window let 12 pipelines of one frame fail within 0.22 s, each refused and remembered as
/// a crash of its own.
fn compile_wait(t: &MetalTitle) -> std::time::Duration {
    const ARCHIVED: std::time::Duration = std::time::Duration::from_millis(20);
    /// The frame last past its budget, and the pipelines put off before that.
    static PAST: Mutex<(u64, u64)> = Mutex::new((0, 0));
    let left = frame_left();
    if !left.is_zero() {
        return left;
    }
    if frame_spent_by_crash() {
        return std::time::Duration::ZERO;
    }
    let frame = crate::frame::current();
    let mut past = PAST.lock().unwrap_or_else(|e| e.into_inner());
    if past.0 != frame {
        *past = (frame, t.shaders.put_off);
    }
    if past.1 == t.shaders.put_off { ARCHIVED } else { left }
}

/// Whether a compile that crashed Metal's compiler spent the current frame ([`frame_left`] is
/// zero for a frame that is merely past its time too; this tells the two apart).
fn frame_spent_by_crash() -> bool {
    BUDGET.lock().unwrap_or_else(|e| e.into_inner()).spent_by_crash()
}

/// When this frame made its first new pipeline, and pipelines put off since ([`pipe`]).
static BUDGET: Mutex<crate::prewarm::FrameBudget> = Mutex::new(crate::prewarm::FrameBudget::new());
static PUT_OFF: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Runs a translation `what` names on a thread of its own, once at a time per name, for a
/// pipeline put off past the frame's budget ([`guess`]).
fn put_off(what: String, translate: impl FnOnce() + Send + 'static) {
    static RUNNING: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);
    if !RUNNING.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(what.clone()) {
        return;
    }
    let n = PUT_OFF.fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        tracing::info!(put_off = n, "pipelines put off for their translations so far");
    }
    let _ = std::thread::Builder::new().name("shader-put-off".into()).spawn(move || {
        crate::prewarm::lower_priority();
        translate();
        if let Some(r) = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            r.remove(&what);
        }
    });
}

// Pass trace (`VICTORY_TRACE_PASSES=<dir>,<skip>,<presents>`, docs/native-host.md): every draw,
// dispatch, clear and copy of a few world frames in queue order (`PASS`), the commands the host
// could not prepare (`PASSFAIL`), and at the window's last present each texture they named
// (`PASSTEX`, with a .ppm in <dir>). Off unless the variable is set: callers test `pass_on()`
// before building a line, so with it unset no line is formatted and nothing is kept.
use super::pass_on;
static PASS_KEYS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
// Why the last draw on this thread was dropped, for its `PASS` line.
thread_local! { static LAST_WHY: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") }; }

/// `VICTORY_TRACE_PASSES`' value: the folder for images, how many world presents to let pass
/// first, and how many presents the window lasts after the one that opens it.
fn pass_config(v: &str) -> (String, u64, i64) {
    let mut parts = v.split(',');
    let dir = parts.next().filter(|d| !d.is_empty()).unwrap_or(".").to_owned();
    let skip = parts.next().and_then(|s| s.trim().parse().ok()).unwrap_or(100);
    let presents = parts.next().and_then(|s| s.trim().parse().ok()).unwrap_or(4);
    (dir, skip, presents)
}

#[cfg(test)]
#[test]
fn pass_trace_reads_its_switch_and_stays_off_without_it() {
    assert_eq!(pass_config("/tmp/p,8,5"), ("/tmp/p".into(), 8, 5));
    assert_eq!(pass_config("/tmp/p"), ("/tmp/p".into(), 100, 4));
    assert_eq!(pass_config(",x,"), (".".into(), 100, 4));
    // No test sets `VICTORY_TRACE_PASSES`, so the window never opens and nothing is noted.
    assert!(!pass_on());
}

fn pass_tex(k: usize) -> String {
    match crate::resource::texture_info(k as This) {
        Some(i) => format!("{k:#x}:f{}:{}x{}@{:#x}", i.format, i.width, i.height, i.memory as usize),
        None => format!("{k:#x}:?"),
    }
}

/// One piece of work, as it is recorded: its shaders, targets and the textures its tables name.
fn pass_note(t: &MetalTitle, l: &mut MetalList, kind: &str, outcome: &str, compute: bool, n: u32) {
    let sh = stage_hashes(l.pipeline);
    let (reads, writes, none, keys) = if compute {
        t.host.pass_views(l.list.compute_args(), &[])
    } else {
        let (root, binding) = l.list.graphics_args();
        let mut limits: Vec<(u8, usize)> = Vec::new();
        if let Some(b) = binding.filter(|_| outcome.starts_with("ran")) {
            limits.extend(b.table_entries.iter().copied());
            if let Some(ps) = &b.ps {
                limits.extend(ps.table_entries.iter().copied());
            }
            if limits.is_empty() { limits.push((255, 0)); }
        }
        t.host.pass_views(root, &limits)
    };
    let tg: Vec<String> = if compute { Vec::new() } else { l.target_keys.iter().map(|&k| pass_tex(k)).collect() };
    {
        let mut ks = PASS_KEYS.lock().unwrap_or_else(|e| e.into_inner());
        for k in keys.iter().chain(if compute { [].iter() } else { l.target_keys.iter() }) {
            if !ks.contains(k) { ks.push(*k); }
        }
    }
    let at = l.list.cmds.len();
    l.list.notes.push((at, format!("kind={kind} n={n} out={outcome:?} sh={sh:?} tg={tg:?} rd={reads:?} wr={writes:?} none={none} topo={}", l.topology)));
}

fn pass_note_op(l: &mut MetalList, what: &str, src: Option<usize>, dst: Option<usize>) {
    {
        let mut ks = PASS_KEYS.lock().unwrap_or_else(|e| e.into_inner());
        for k in src.iter().chain(dst.iter()) {
            if !ks.contains(k) { ks.push(*k); }
        }
    }
    let at = l.list.cmds.len();
    l.list.notes.push((at, format!("kind={what} src={:?} dst={:?}", src.map(pass_tex), dst.map(pass_tex))));
}

/// The description of a texture the pass trace named: the title's object at `key`, else the
/// host's own record (`host`). A placed texture's key is no object's address
/// (`textures::placed_key` sets its top bit), so only the host's record describes it: reading it
/// as an object crashed the game at the window's last present.
fn pass_info(key: usize, host: impl Fn(usize) -> Option<super::textures::TextureInfo>) -> Option<super::textures::TextureInfo> {
    if key >> (usize::BITS - 1) != 0 {
        return host(key);
    }
    crate::resource::texture_info(key as This).or_else(|| host(key))
}

#[cfg(test)]
#[test]
fn the_pass_trace_reads_no_object_at_a_placed_textures_key() {
    let key = super::textures::placed_key(0x1000, &[0; 14]);
    assert!(pass_info(key, |_| None).is_none());
}

/// At each present: switch the window on and off, and while on write every texture the window's
/// work named: its range, how much is non-zero and not finite, and (colour formats) an image.
fn pass_present(resource: This) {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    static LEFT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(i64::MIN);
    static NUM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static CONFIG: OnceLock<Option<(String, u64, i64)>> = OnceLock::new();
    let Some((dir, skip, presents)) =
        CONFIG.get_or_init(|| std::env::var("VICTORY_TRACE_PASSES").ok().map(|v| pass_config(&v)))
    else {
        return;
    };
    let (skip, presents) = (*skip, *presents);
    let num = NUM.fetch_add(1, Ordering::Relaxed);
    let now = START.get_or_init(std::time::Instant::now).elapsed().as_secs();
    let left = LEFT.load(Ordering::Relaxed);
    // `skip` counts world presents (500 draws or more recorded since the last present).
    static LASTREC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static WORLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let rec = RECORDED.load(Ordering::Relaxed);
    if rec - LASTREC.swap(rec, Ordering::Relaxed) >= 500 {
        WORLD.fetch_add(1, Ordering::Relaxed);
    }
    if left == i64::MIN {
        if WORLD.load(Ordering::Relaxed) >= skip {
            LEFT.store(presents, Ordering::Relaxed);
            super::PASS_ON.store(true, Ordering::Relaxed);
            eprintln!("PASSWINDOW start present={num} t={now}");
        }
        return;
    }
    if left < 0 {
        return;
    }
    eprintln!("PASSPRESENT present={num} left={left} resource={}", pass_tex(resource as usize));
    let dump = left == 0 || std::env::var("VICTORY_TRACE_PASSES_DUMP_EACH").is_ok();
    if left == 0 {
        super::PASS_ON.store(false, Ordering::Relaxed);
    }
    LEFT.store(left - 1, Ordering::Relaxed);
    if !dump {
        return;
    }
    let mut keys = PASS_KEYS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !keys.contains(&(resource as usize)) { keys.push(resource as usize); }
    with_title(|t| {
        for key in keys {
            let Some(info) = pass_info(key, |k| t.info_of(k).cloned()) else { continue };
            let (w, h) = (info.width as usize, info.height as usize);
            let bpp = match info.format { 2 => 16, 10 | 11 | 16 => 8, 24 | 26 | 28 | 29 | 34 | 41 | 42 | 67 | 87 | 91 => 4, 49 | 54 | 56 | 57 => 2, 61 | 62 | 65 => 1, _ => 0 };
            // A 3D texture (a colour grading table) is read whole; arrays are skipped.
            let d = if info.dimension == victory_formats::texture::Dimension::Tex3d { info.depth_or_layers.max(1) as usize } else { 1 };
            if bpp == 0 || w * h == 0 || w * h > 3840 * 2160 || d == 1 && info.depth_or_layers > 1 && info.format != 28 {
                eprintln!("PASSTEX present={num} key={key:#x} fmt={} {w}x{h} layers={} skipped{}", info.format, info.depth_or_layers, pass_mips(t, key, &info));
                continue;
            }
            let Some(tex) = t.texture_of(key) else {
                eprintln!("PASSTEX present={num} key={key:#x} fmt={} {w}x{h} no host texture", info.format);
                continue;
            };
            let mut raw = vec![0u8; w * h * d * bpp];
            victory_backend::resources::ResourceBackend::read_texture(&t.host.backend, &tex, 0, 0, &mut raw, w * bpp, w * h * bpp);
            let nonzero = raw.chunks_exact(bpp).filter(|p| p.iter().any(|&b| b != 0)).count() as f64 / (w * h * d) as f64;
            let mut slices = String::new();
            if d > 1 {
                let lit = raw.chunks_exact(w * h * bpp).filter(|s| s.iter().any(|&b| b != 0)).count();
                let distinct = raw.chunks_exact(bpp).collect::<std::collections::HashSet<_>>().len();
                slices = format!(" depth={d} slices_nonzero={lit} distinct_texels={distinct}");
            }
            let name = format!("p{num}_{key:x}_f{}_{w}x{h}.ppm", info.format);
            let mut out = format!("P6\n{w} {}\n255\n", h * d).into_bytes();
            let mut extra = String::new();
            match info.format {
                2 | 10 | 24 | 26 => {
                    let rgb: Vec<[f32; 3]> = raw.chunks_exact(bpp).map(|p| decode_hdr(info.format, p)).collect();
                    let (mut max, mut min, mut sum, mut bad, mut neg) = (f32::MIN, f32::MAX, 0f64, 0usize, 0usize);
                    for v in rgb.iter().flatten() {
                        if !v.is_finite() { bad += 1; continue; }
                        max = max.max(*v); min = min.min(*v); sum += f64::from(*v); neg += usize::from(*v < 0.0);
                    }
                    // format 10: count infinities and NaNs by their bits (decode_hdr folds inf).
                    let mut nan16 = 0usize;
                    if info.format == 10 {
                        nan16 = raw.chunks_exact(2).filter(|p| u16::from_le_bytes([p[0], p[1]]) & 0x7c00 == 0x7c00).count();
                    }
                    extra = format!(" max={max} min={min} mean={} notfinite={bad} infnan16={nan16} negative={neg}", sum / (rgb.len() * 3).max(1) as f64);
                    // A few texels of 32-bit floats (exposure and histogram results): every channel, alpha too.
                    if info.format == 2 && w * h <= 16 {
                        let v: Vec<f32> = raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
                        extra += &format!(" values={v:?}");
                    }
                    out.extend(rgb.iter().flat_map(|c| c.map(|v| if v.is_finite() && v > 0.0 { ((v / (1.0 + v)).sqrt() * 255.0) as u8 } else { 0 })));
                }
                28 | 29 | 87 | 91 => {
                    let bgra = matches!(info.format, 87 | 91);
                    out.extend(raw.chunks_exact(4).flat_map(|p| if bgra { [p[2], p[1], p[0]] } else { [p[0], p[1], p[2]] }));
                }
                _ => {
                    // Any other: the low byte of up to three channels, as grey or colour.
                    out.extend(raw.chunks_exact(bpp).flat_map(|p| [p[0], p[bpp / 2], p[bpp - 1]]));
                }
            }
            write_dump(dir, &name, &out);
            eprintln!("PASSTEX present={num} key={key:#x} fmt={} {w}x{h} at={:#x} nonzero={nonzero:.4}{slices}{extra} file={name}", info.format, info.memory as usize);
        }
    });
}

/// For a single 2D texture `PASSTEX` decodes no image of (block-compressed ones): the share of
/// non-zero elements (blocks) in each mip of the host texture, and in the title memory the
/// host read it from (mips in the tail, which share a block, are left out), so a trace shows
/// which mips the title had not filled and which the host had not uploaded.
fn pass_mips(t: &mut MetalTitle, key: usize, info: &super::textures::TextureInfo) -> String {
    let l = &info.layout;
    let n = l.desc.element_bytes as usize;
    if info.depth_or_layers > 1 || info.dimension != victory_formats::texture::Dimension::Tex2d || n == 0 {
        return String::new();
    }
    let Some(tex) = t.texture_of(key) else { return " no host texture".into() };
    let share = |bytes: &[u8]| bytes.chunks_exact(n).filter(|e| e.iter().any(|&b| b != 0)).count() as f64 / (bytes.len() / n).max(1) as f64;
    let (mut host, mut title) = (Vec::new(), Vec::new());
    for (mip, m) in l.mips.iter().enumerate() {
        let (w, h) = (m.width as usize, m.height as usize);
        let mut out = vec![0u8; w * h * n];
        victory_backend::resources::ResourceBackend::read_texture(&t.host.backend, &tex, mip, 0, &mut out, w * n, w * h * n);
        host.push(format!("{:.3}", share(&out)));
        if (mip as u32) < l.first_tail_mip {
            let bytes = super::textures::read_memory(info.memory.wrapping_add(m.offset as usize), (m.pitch * m.rows) as usize * n);
            title.push(format!("{:.3}", share(&bytes)));
        }
    }
    format!(" at={:#x} mips_nonzero=[{}] title_mips_nonzero=[{}]", info.memory as usize, host.join(","), title.join(","))
}

/// Work dropped because its pipeline has no host pipeline.
static DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A draw into `l`'s targets that the host drops, counted per target for the trace.
fn trace_drop(l: &MetalList) {
    l.target_keys.iter().for_each(|&k| trace_bump(k, 2));
}

/// A dropped draw or execution, by what it was (its shaders and targets), for the frame trace.
pub(crate) fn trace_drop_pipe(key: String) {
    let mut d = DROP_PIPES.lock().unwrap_or_else(|e| e.into_inner());
    match d.iter_mut().find(|(k, _)| *k == key) {
        Some((_, n)) => *n += 1,
        None => d.push((key, 1)),
    }
}

/// Pipelines [`warn_drop_pipe`] names: a title with thousands of them logs the first few rather
/// than a line each.
const DROP_PIPE_KEYS: usize = 64;

/// Whether `key` is the first of its pipeline seen, keeping it while there is room for `limit`.
fn first_of_pipeline(seen: &mut Vec<String>, key: &str, limit: usize) -> bool {
    if seen.iter().any(|k| k.as_str() == key) || seen.len() == limit {
        return false;
    }
    seen.push(key.to_owned());
    true
}

/// Whether `key` is the first of its pipeline dropped for want of a host pipeline, keeping it while
/// there is room ([`DROP_PIPE_KEYS`]). Split from the log so a caller can add what only the first
/// line is worth computing (a refused dispatch's unordered-access textures, say).
fn first_drop_pipe(key: &str) -> bool {
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    first_of_pipeline(&mut seen, key, DROP_PIPE_KEYS)
}

/// Logs a draw or execution dropped for want of a host pipeline, with its shaders and targets, the
/// first time for each. The reason alone ("refused or not translated") does not say which pipeline
/// went, so a run's log could not name the drops nothing else had explained (#531).
fn warn_drop_pipe(key: &str) {
    if first_drop_pipe(key) {
        tracing::warn!(
            pipeline = key,
            "a draw or execution dropped for want of a host pipeline (first of this pipeline)"
        );
    }
}

/// Work dropped since the last present, by reason, for the `VICTORY_TRACE_TARGETS` frame line.
pub(crate) fn trace_reason(why: &'static str) {
    if tracing_targets() {
        let mut r = DROP_REASONS.lock().unwrap_or_else(|e| e.into_inner());
        match r.iter_mut().find(|(w, _)| *w == why) {
            Some((_, n)) => *n += 1,
            None => r.push((why, 1)),
        }
    }
}

/// Counts a draw or dispatch the host drops, and warns the first time for each `why`.
fn dropped(why: &'static str) {
    DROPPED.fetch_add(1, Ordering::Relaxed);
    if pass_on() {
        LAST_WHY.with(|w| w.set(why));
    }
    warn_once(why);
    trace_reason(why);
}

/// `VICTORY_FRAME_GRID=<n>`: on every `n`-th frame the counters are logged for, the presented
/// drawable also becomes a grid of 32 by 18 average colours (four bits a channel, `rgb` per cell),
/// with the frame's mean and how many cells differ.
///
/// A frame cannot be seen from a log file any other way, and a report of "bad graphics" says
/// nothing a reader can act on: black, a single colour, a frozen menu, snow and a wrong colour
/// space all read off this grid at once, and two runs can be compared line for line.
pub(crate) fn log_frame_grid(frame: u64) {
    static EVERY: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let every = *EVERY.get_or_init(|| {
        std::env::var("VICTORY_FRAME_GRID")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&n| n > 0)
    });
    let Some(every) = every else { return };
    if frame % every != 0 {
        return;
    }
    let Some((w, h, bgra)) = last_frame() else { return };
    // `VICTORY_FRAME_DUMP=<path prefix>`: the same frames as uncompressed BMPs, so a reader can look
    // at the picture instead of a summary of it. Written beside the log, never in the repository.
    if let Some(prefix) = std::env::var("VICTORY_FRAME_DUMP").ok().filter(|p| !p.is_empty()) {
        write_bmp(&format!("{prefix}-{frame}.bmp"), w, h, &bgra);
    }
    const COLS: usize = 96;
    const ROWS: usize = 54;
    if w < COLS || h < ROWS {
        return;
    }
    let mut mean = [0u64; 3];
    let mut cells: Vec<(u64, u64, u64)> = Vec::with_capacity(COLS * ROWS);
    for row in 0..ROWS {
        let mut line = String::with_capacity(COLS * 4);
        for col in 0..COLS {
            let x0 = col * w / COLS;
            let x1 = ((col + 1) * w / COLS).max(x0 + 1);
            let y0 = row * h / ROWS;
            let y1 = ((row + 1) * h / ROWS).max(y0 + 1);
            let step_x = (x1 - x0).div_ceil(8).max(1);
            let step_y = (y1 - y0).div_ceil(8).max(1);
            let (mut sr, mut sg, mut sb, mut n) = (0u64, 0u64, 0u64, 0u64);
            for y in (y0..y1).step_by(step_y) {
                for x in (x0..x1).step_by(step_x) {
                    let i = (y * w + x) * 4;
                    // SAFETY-free: the pixels `read_last` filled, `w * h * 4` bytes.
                    let (b, g, r) = (bgra[i] as u64, bgra[i + 1] as u64, bgra[i + 2] as u64);
                    sr += r;
                    sg += g;
                    sb += b;
                    n += 1;
                }
            }
            let (r, g, b) = (sr / n.max(1), sg / n.max(1), sb / n.max(1));
            mean[0] += r;
            mean[1] += g;
            mean[2] += b;
            line.push_str(&format!("{:x}{:x}{:x} ", r >> 4, g >> 4, b >> 4));
            cells.push((r >> 4, g >> 4, b >> 4));
        }
        tracing::info!(frame, row, cells = %line, "frame grid row");
    }
    let n = (COLS * ROWS) as u64;
    let mut distinct = cells;
    distinct.sort_unstable();
    distinct.dedup();
    tracing::info!(
        frame,
        size = format_args!("{w}x{h}"),
        mean = format_args!("{:02x}{:02x}{:02x}", mean[0] / n, mean[1] / n, mean[2] / n),
        distinct = distinct.len(),
        "frame grid"
    );
}

/// `bgra` (the presented drawable, `w` by `h`, `w * 4` bytes a row) as a 24-bit BMP, bottom row
/// first as the format wants it. A failed write is a warning, never a stop: this is a diagnostic.
fn write_bmp(path: &str, w: usize, h: usize, bgra: &[u8]) {
    use std::io::Write;
    let row = (w * 3).div_ceil(4) * 4;
    let body = row * h;
    let mut header = Vec::with_capacity(54);
    header.extend_from_slice(b"BM");
    header.extend_from_slice(&((54 + body) as u32).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&54u32.to_le_bytes());
    header.extend_from_slice(&40u32.to_le_bytes());
    header.extend_from_slice(&(w as i32).to_le_bytes());
    header.extend_from_slice(&(h as i32).to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&24u16.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&(body as u32).to_le_bytes());
    header.extend_from_slice(&[0u8; 16]);
    let mut out = vec![0u8; row * h];
    for y in 0..h {
        let src = &bgra[y * w * 4..(y + 1) * w * 4];
        let dst = (h - 1 - y) * row;
        for x in 0..w {
            out[dst + x * 3] = src[x * 4];
            out[dst + x * 3 + 1] = src[x * 4 + 1];
            out[dst + x * 3 + 2] = src[x * 4 + 2];
        }
    }
    match std::fs::File::create(path).and_then(|mut f| {
        f.write_all(&header)?;
        f.write_all(&out)
    }) {
        Ok(()) => tracing::info!(path, "frame dumped"),
        Err(e) => tracing::warn!(path, error = %e, "frame not dumped"),
    }
}

/// A warning logged once per distinct `what` for the run.
pub(crate) fn warn_once(what: &'static str) {
    static SEEN: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&what) {
        seen.push(what);
        tracing::warn!("native host drops work: {what} (first time; counted in \"native draws so far\")");
    }
}

/// Draws the title recorded, and those that went on to the host list.
static RECORDED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ENCODED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Presents whose resource had no host texture.
static NO_TEXTURE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `(draws recorded, draws handed to the host list, draws dropped for want of a host pipeline,
/// presents that found no host texture)`, for the frame log.
pub(crate) fn draw_counts() -> (u64, u64, u64, u64) {
    (
        RECORDED.load(Ordering::Relaxed),
        ENCODED.load(Ordering::Relaxed),
        DROPPED.load(Ordering::Relaxed),
        NO_TEXTURE.load(Ordering::Relaxed),
    )
}

/// The frame log's line of native draw counters, and the commands dropped by kind (kept out of
/// `PresentX`, whose frame it would otherwise enlarge).
#[inline(never)]
pub(crate) fn log_draw_counts(frame: u64) {
    let (recorded, encoded, no_pipeline, no_texture) = draw_counts();
    let (mesh, mesh_indirect, _, copies, _) = crate::list::dropped_kinds();
    let copies_recorded = COPIES[0].load(Ordering::Relaxed);
    let indirect = crate::list::indirect_dropped();
    let (r, heap_cleared, [dropped_unset_root, dropped_unmapped, dropped_failed, typed_views, resource_heaps], metal_mb) = with_title(|t| {
        let h = &t.host;
        (h.backend.residency_counts(), h.cleared(), [h.unset_roots(), h.unmapped(), h.failed(), h.typed_views(), h.resource_heaps() as u64], victory_backend::backend::ComputeBackend::allocated_bytes(&h.backend) >> 20)
    })
    .unwrap_or_default();
    // Where the memory is when command buffers stall (#79): Metal's own count and the process footprint.
    #[cfg(target_os = "macos")]
    let footprint_mb = victory_platform::mem::footprint() >> 20;
    #[cfg(not(target_os = "macos"))]
    let footprint_mb = 0usize;
    tracing::info!(frame, recorded, encoded, no_pipeline, no_texture, mesh, mesh_indirect, indirect, texture_copies = copies, copies_recorded, use_resource = r.use_resource, heap_resources = r.heap_resources, heap_entries = r.heap_entries, heap_allocations = r.heap_allocations, heap_set_mb = r.heap_set_bytes >> 20, metal_mb, footprint_mb, heap_cleared, dropped_unset_root, dropped_unmapped, dropped_failed, typed_views, resource_heaps, "native draws so far");
    log_frame_grid(frame);
    if let Some(n) = super::host::heap_set_trace()
        && let Some([all, idle, never]) = with_title(|t| t.host.heap_set_report(n)).flatten()
    {
        let mb = |b: u64| b >> 20;
        tracing::info!(frame, idle_frames = n, textures = all.0, textures_mb = mb(all.1), buffers = all.2, buffers_mb = mb(all.3), idle_textures = idle.0, idle_textures_mb = mb(idle.1), idle_buffers = idle.2, idle_buffers_mb = mb(idle.3), never_textures = never.0, never_textures_mb = mb(never.1), never_buffers = never.2, never_buffers_mb = mb(never.3), "heap set: allocations (once over all heaps) no bound table named for that many frames (idle), or ever (never)");
    }
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *TRACE.get_or_init(|| std::env::var_os("VICTORY_TRACE_SHADER_CACHE").is_some_and(|v| !v.is_empty() && v != "0")) {
        let (shaders_cached, shaders_translated) = crate::shader_cache::counts();
        let (libraries_cached, libraries_converted) = victory_metal::disk::counts();
        tracing::info!(frame, shaders_cached, shaders_translated, libraries_cached, libraries_converted, "native shader cache so far");
    }
    let (typed_views, typed_views_live) =
        with_title(|t| (t.host.typed_views(), t.host.live_typed_views())).unwrap_or_default();
    if typed_views > 0 {
        tracing::info!(frame, typed_views, typed_views_live, "native typed buffer views");
    }
    super::descriptor_trace::log(frame);
}

/// A title pipeline object's host pipeline: its shaders translated for the host, then converted.
/// The second result says the pipeline depends on the draw's targets.
fn make_pipe(t: &mut MetalTitle, key: usize, targets: &TargetFormats) -> (Pipe<Metal>, bool) {
    let Some((stages, graphics)) = crate::pipeline::native_stages(key as This) else {
        return (Pipe::Refused, false);
    };
    let graphics = graphics.map(|g| {
        if g.names_targets() {
            (g, false)
        } else {
            (super::console_state::graphics_state_for(&g, targets.color.clone(), targets.depth), true)
        }
    });
    let console = graphics.as_ref().is_some_and(|g| g.1);
    if console && env_set!("VICTORY_TRACE_BIND") {
        tracing::info!(pipeline = key, ?targets, state = ?graphics.as_ref().map(|g| &g.0), "console pipeline state at its draw");
    }
    let graphics = graphics.map(|g| g.0);
    (make_host_pipe(t, stages, graphics), console)
}

/// The host pipeline of compute pipeline `key` for dispatches of thread counts, made at first
/// use: its shader translated for them (`Options::thread_counts`).
fn thread_pipe(t: &mut MetalTitle, key: usize) -> Pipe<Metal> {
    if let Some(p) = t.thread_pipes.get(&key) {
        return p.clone();
    }
    if frame_left().is_zero()
        && let Some(s) = crate::pipeline::compute_shader(key as This)
        && !s.threads_ready()
    {
        put_off(format!("{} threads", s.hash), move || drop(s.native_threads_shader()));
        return Pipe::Refused;
    }
    let (hash, shader) = crate::pipeline::native_threads(key as This);
    let name = format!("compute {hash} by thread counts");
    t.compile_wait = compile_wait(t);
    let put_off = t.shaders.put_off;
    let made = match shader {
        Ok(cs) => t.compute_pipe(&cs, &name),
        Err(e) => {
            t.refused_translation(&name, e);
            Pipe::Refused
        }
    };
    if t.shaders.put_off == put_off {
        t.thread_pipes.insert(key, made.clone());
    }
    made
}

fn make_host_pipe(
    t: &mut MetalTitle,
    stages: Vec<(&'static str, Arc<crate::pipeline::Shader>)>,
    graphics: Option<super::state::Graphics>,
) -> Pipe<Metal> {
    if stages.is_empty() && graphics.as_ref().is_some_and(|g| g.is_guessed()) {
        return Pipe::Skipped;
    }
    let name = stages
        .iter()
        .map(|(stage, s)| format!("{stage} {}", s.hash))
        .collect::<Vec<_>>()
        .join(" ");
    // A pixel shader drawing into integer targets is translated for them (Metal refuses a float
    // output for an integer attachment).
    let integer = graphics.as_ref().and_then(|g| g.color_formats().ok()).map_or(0, |c| super::shaders::integer_targets(&c));
    let mut hosts = Vec::new();
    for (stage, shader) in &stages {
        let made = shader.native().map(Arc::clone).map_err(str::to_owned);
        let made = match made {
            Ok(_) if *stage == "pixel" && integer != 0 => {
                if frame_left().is_zero() && !shader.targets_cached(integer) {
                    let s = shader.clone();
                    put_off(format!("{} targets {integer}", s.hash), move || drop(s.translate_targets(integer)));
                    // Counted as put off, so `pipe` does not keep the refusal.
                    t.shaders.put_off += 1;
                    return Pipe::Refused;
                }
                shader.translate_targets(integer).map_err(|e| format!("integer targets {integer:#b}: {e}"))
            }
            made => made,
        };
        match made {
            Ok(h) => hosts.push((*stage, h)),
            Err(e) => {
                t.refused_translation(&name, e.to_string());
                return Pipe::Refused;
            }
        }
    }
    let find = |stage: &str| hosts.iter().find(|h| h.0 == stage).map(|h| &*h.1);
    match graphics {
        None => match find("compute") {
            Some(cs) => t.compute_pipe(cs, &name),
            None => Pipe::Refused,
        },
        Some(g) if g.is_guessed() => match hosts.iter().find(|h| h.0 == "vertex") {
            Some((_, vs)) => Pipe::Guess(Rc::new(Guessed {
                vs_source: stages.iter().find(|s| s.0 == "vertex").expect("a vertex stage").1.clone(),
                vs: vs.clone(),
                ps: hosts.iter().find(|h| h.0 == "pixel").map(|h| h.1.clone()),
                name,
                state: g.clone(),
                made: Default::default(),
            })),
            None => Pipe::Refused,
        },
        Some(g) => match find("vertex") {
            Some(vs) => {
                let vs_source = &stages.iter().find(|s| s.0 == "vertex").expect("a vertex stage").1;
                let ps = find("pixel");
                let Ok(trimmed) = trim_mesh_if_needed(t, vs_source, vs, ps, &name) else {
                    return Pipe::Refused;
                };
                t.render_pipe(trimmed.as_deref().unwrap_or(vs), ps, &g, &name)
            }
            None => {
                t.refused_translation(&name, "a graphics pipeline without a vertex shader".into());
                Pipe::Refused
            }
        },
    }
}

/// When a mesh shader's output signature exceeds 12 rows and exports generic `TEXCOORD`/`HALF`
/// slots the paired pixel shader does not read, re-translate it with only the read outputs so
/// unused interpolants do not push the mesh past Metal's 32 KiB limit (issue #528).
fn trim_mesh_if_needed(
    t: &mut MetalTitle,
    vs_source: &Arc<crate::pipeline::Shader>,
    vs: &victory_shader::emit::HostShader,
    ps: Option<&victory_shader::emit::HostShader>,
    name: &str,
) -> Result<Option<Arc<victory_shader::emit::HostShader>>, ()> {
    use victory_shader::{FourCC, HwStage};
    let Some(ps) = ps.filter(|_| vs.stage == HwStage::Ms) else {
        return Ok(None);
    };
    if super::state::osg1_count(&vs.dxil) <= 12 {
        return Ok(None);
    }
    let (tc, halves) = super::state::pixel_reads(&ps.dxil);
    let (vs_tc, vs_halves, _) = super::state::sig_masks(&vs.dxil, FourCC::OSG1);
    if (vs_tc & !tc) == 0 && (vs_halves & !halves) == 0 {
        return Ok(None);
    }
    if frame_left().is_zero() && !vs_source.trim_mesh_cached((tc, halves)) {
        let s = vs_source.clone();
        put_off(format!("{} trim {tc} {halves}", s.hash), move || drop(s.translate_trim_mesh((tc, halves))));
        return Err(());
    }
    match vs_source.translate_trim_mesh((tc, halves)) {
        Ok(h) => Ok(Some(h)),
        Err(e) => {
            t.refused_translation(name, format!("trim mesh outputs: {e}"));
            Err(())
        }
    }
}

/// The shader path's counters: pipelines made and cached, refusals by reason.
pub fn shader_stats() -> Option<super::shaders::ShaderStats> {
    with_title(|t| t.shaders.clone())
}

/// Makes title pipeline `key` the compute pipeline of a pre-translated DXIL container with the
/// given group size (what a translated shader's pipeline is made of); for diagnostics and tests.
pub fn install_compute_pipeline(key: usize, dxil: &[u8], threads: [usize; 3]) -> Result<(), String> {
    with_title(|t| {
        let pso = t.host.compute_pipeline(dxil, threads)?;
        t.pipelines.insert(key, Pipe::Compute(pso));
        Ok(())
    })
    .unwrap_or_else(|| Err("no native host GPU".into()))
}

#[cfg(test)]
pub(crate) fn install_test_render_pipeline(
    key: usize,
    pso: Rc<<Metal as victory_backend::resources::GraphicsBackend>::RenderPipeline>,
) {
    with_title(|t| {
        t.pipelines.insert(key, Pipe::Render(pso, None));
    });
}

/// Records one MetalFX upscale of the title's frame into one of its own textures: `color` at the
/// input size, `out` at the output size, and `depth` and `motion` (either both, for a temporal
/// upscale, or both null, for a spatial one). False when they are not textures the host has, or
/// the list is not one of ours: the caller then keeps its own path.
pub(crate) fn metalfx(
    this: This,
    color: This,
    depth: This,
    motion: This,
    out: This,
    jitter: [f32; 2],
    motion_scale: [f32; 2],
    reset: bool,
) -> bool {
    with_list(this, |t, l| {
        let (Some(color), Some(out)) = (t.texture_of(color as usize), t.texture_of(out as usize))
        else {
            return false;
        };
        let frame = match (depth.is_null(), motion.is_null()) {
            (true, true) => None,
            (false, false) => match (
                t.texture_of(depth as usize),
                t.texture_of(motion as usize),
            ) {
                (Some(depth), Some(motion)) => Some((depth, motion)),
                _ => return false,
            },
            // One without the other is not a frame MetalFX can accumulate from.
            _ => return false,
        };
        l.list.metalfx(color, frame, out, jitter, motion_scale, reset);
        true
    })
    .unwrap_or(false)
}

/// Whether this host has the MetalFX upscaler an upscale would need: the temporal one when a frame
/// brings depth and motion vectors, the spatial one otherwise.
pub(crate) fn metalfx_available() -> bool {
    victory_metal::metalfx::spatial()
}

/// Whether the system has MetalFX's temporal scaler, which is what an upscale carrying depth and
/// motion vectors becomes (and the only one that can: the spatial scaler takes colour alone).
pub(crate) fn metalfx_temporal() -> bool {
    victory_metal::metalfx::temporal()
}

pub(crate) fn dispatch(this: This, x: u32, y: u32, z: u32) {
    with_list(this, |t, l| match pipe(t, l.pipeline, &TargetFormats::default()) {
        _ if skipped_dispatch(t, l, &format!("groups [{x}, {y}, {z}]")) => {}
        Pipe::Compute(pso) => {
            trace_record_dispatch(t, l, "ran");
            if pass_on() {
                pass_note(t, l, &format!("dispatch[{x},{y},{z}]"), "ran", true, 1);
            }
            l.list.set_compute_pipeline(&pso);
            if let Err(e) = l.list.dispatch(x, y, z) {
                tracing::warn!(error = %e, "dispatch");
            }
        }
        _ => dropped_dispatch(t, l, &format!("groups [{x}, {y}, {z}]")),
    });
}

/// A dispatch dropped for want of a host compute pipeline; with `VICTORY_TRACE_TARGETS`, counted
/// by its shader, `how` (group counts, or indirect) and the textures its tables hold as
/// unordered-access views (what it may have written) for the frame line.
fn dropped_dispatch(t: &MetalTitle, l: &mut MetalList, how: &str) {
    dropped("a dispatch without a host compute pipeline");
    if pass_on() {
        pass_note(t, l, &format!("dispatch {how}"), "a dispatch without a host compute pipeline", true, 1);
    }
    trace_record_dispatch(t, l, "dropped");
    let pipe = format!("{:?} {how}", stage_hashes(l.pipeline));
    // The first time, name the unordered-access textures the dispatch would have written: they keep
    // what they held, and a later CPU read of one is what a refused shader leaves behind (#15, #531).
    let first = first_drop_pipe(&pipe);
    if first || tracing_targets() {
        let uavs: Vec<String> = t
            .host
            .table_uav_textures(l.list.compute_args())
            .into_iter()
            .map(|r| {
                let i = crate::resource::texture_info(r as This);
                let (f, w, h) = i.map_or((0, 0, 0), |i| (i.format, i.width, i.height));
                format!("{r:#x} fmt {f} {w}x{h}")
            })
            .collect();
        // Only the first of its pipeline warns; with the frame trace on every drop is counted, and
        // a line each would be the spam this is here to avoid.
        if first {
            tracing::warn!(
                pipeline = %pipe,
                uavs = ?uavs,
                "a draw or execution dropped for want of a host pipeline (first of this pipeline), and the textures it would have written"
            );
        }
        if tracing_targets() {
            trace_drop_pipe(format!("{pipe} uavs {uavs:?}"));
        }
    }
}

/// The stages of title pipeline `pipeline` with their shader hashes (for traces).
fn stage_hashes(pipeline: usize) -> Vec<String> {
    crate::pipeline::native_stages(pipeline as This)
        .map(|(stages, _)| stages.iter().map(|(s, sh)| format!("{s} {}", sh.hash)).collect())
        .unwrap_or_default()
}

/// `VICTORY_SKIP_PIPELINES=<hash>[,<hash>...]` (debugging): whether title pipeline `pipeline`
/// has a shader of one of the listed 16-digit hashes, so that its draws and dispatches are
/// dropped (to see which work makes a fault in the picture). Read once; off when unset. With
/// `VICTORY_SKIP_PIPELINES_ALTERNATE=1` they are dropped in alternating frames instead.
fn skipped_pipeline(pipeline: usize) -> bool {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        crate::pipeline::parse_skip_hashes(&std::env::var("VICTORY_SKIP_PIPELINES").unwrap_or_default())
    });
    !hashes.is_empty()
        && skip_this_present(
            env_set!("VICTORY_SKIP_PIPELINES_ALTERNATE"),
            PRESENTS.load(Ordering::Relaxed),
        )
        && crate::pipeline::native_stages(pipeline as This)
            .is_some_and(|(stages, _)| stages.iter().any(|(_, sh)| hashes.contains(&sh.hash)))
}

/// Whether the frame recorded after `presents` presents drops the work
/// [`skipped_pipeline`] names: always, unless `alternate` asks for every other one, in which
/// case a frame after an even number of presents drops it and one after an odd number keeps it,
/// so one run's consecutive frames show the scene with and without it.
fn skip_this_present(alternate: bool, presents: u64) -> bool {
    !alternate || presents % 2 == 0
}

#[cfg(test)]
#[test]
fn skip_pipelines_drop_every_frame_or_every_other_one() {
    assert!(skip_this_present(false, 0), "without alternate every frame drops it");
    assert!(skip_this_present(false, 1));
    assert!(skip_this_present(true, 0), "alternate: the frame after an even number of presents");
    assert!(!skip_this_present(true, 1), "and the one after an odd number keeps it");
    assert!(skip_this_present(true, 2));
}

/// A dispatch of a pipeline `VICTORY_SKIP_PIPELINES` lists: counted as dropped and noted in the
/// pass trace. Returns whether it was skipped.
fn skipped_dispatch(t: &MetalTitle, l: &mut MetalList, how: &str) -> bool {
    if !skipped_pipeline(l.pipeline) {
        return false;
    }
    dropped("a dispatch skipped by VICTORY_SKIP_PIPELINES");
    if pass_on() {
        pass_note(t, l, &format!("dispatch {how}"), "skipped by VICTORY_SKIP_PIPELINES", true, 1);
    }
    true
}

/// `DispatchX` with thread counts (`crate::list::dispatch_x`). Without the translation for
/// them it is dropped: run as group counts, its lanes past the counts would write over memory
/// that is not theirs.
pub(crate) fn dispatch_threads(this: This, threads: [u32; 3]) {
    with_list(this, |t, l| match thread_pipe(t, l.pipeline) {
        _ if skipped_dispatch(t, l, &format!("threads {threads:?}")) => {}
        Pipe::Compute(pso) => {
            if pass_on() {
                pass_note(t, l, &format!("dispatch-threads{threads:?}"), "ran", true, 1);
            }
            l.list.set_compute_pipeline(&pso);
            if let Err(e) = l.list.dispatch_threads(threads) {
                tracing::warn!(error = %e, "dispatch of thread counts");
            }
        }
        _ => {
            dropped("a dispatch of thread counts without a host compute pipeline");
            warn_drop_pipe(&format!("{:?} threads {threads:?}", stage_hashes(l.pipeline)));
            if pass_on() {
                pass_note(t, l, &format!("dispatch-threads{threads:?}"), "a dispatch of thread counts without a host compute pipeline", true, 1);
            }
        }
    });
}

/// `IASetPrimitiveTopology`.
pub(crate) fn topology(this: This, topology: u32) {
    with_list(this, |_, l| l.topology = topology);
}

/// `RSSetViewports`: the first one.
pub(crate) fn viewports(this: This, first: Option<[f32; 6]>) {
    if tracing_targets() {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::info!(?first, "viewport set");
        }
    }
    with_list(this, |_, l| {
        l.list.set_viewport(first.map(|v| victory_backend::resources::Viewport {
            x: v[0],
            y: v[1],
            width: v[2],
            height: v[3],
            min_depth: v[4],
            max_depth: v[5],
        }))
    });
}

/// `RSSetScissorRects`: the first one (left, top, right, bottom).
pub(crate) fn scissors(this: This, first: Option<[i32; 4]>) {
    with_list(this, |_, l| l.list.set_scissor(first));
}

pub(crate) fn blend_factor(this: This, factor: Option<[f32; 4]>) {
    with_list(this, |_, l| l.list.set_blend_factor(factor.unwrap_or([1.0; 4])));
}

pub(crate) fn stencil_ref(this: This, reference: u32) {
    with_list(this, |_, l| l.list.set_stencil_ref(reference));
}

/// `IASetIndexBuffer`: the buffer's address, byte size, and whether its indices are 32 bits.
pub(crate) fn index_buffer(this: This, view: Option<(u64, u32, bool)>) {
    with_list(this, |_, l| match view {
        Some((address, size, wide)) => l.list.set_index_buffer_sized(address, size, wide),
        None => l.list.clear_index_buffer(),
    });
}

/// Title ABI for `D3D12_VERTEX_BUFFER_VIEW`.
#[repr(C)]
pub(crate) struct VertexBufferView {
    address: u64,
    size: u32,
    stride: u32,
}

pub(crate) fn vertex_buffers(this: This, start: u32, count: u32, views: &[VertexBufferView]) {
    with_list(this, |_, l| {
        for i in 0..count as usize {
            let slot = start as usize + i;
            let (address, size, stride) = match views.get(i) {
                Some(v) if v.address != 0 && v.size != 0 => (v.address, v.size, v.stride),
                _ => (0, 0, 0),
            };
            l.list.set_vertex_buffer_sized(slot, address, size);
            if l.strides.len() <= slot {
                l.strides.resize(slot + 1, 0);
            }
            l.strides[slot] = stride;
        }
    });
}

/// The host pipeline of a guessed pipeline for the targets and vertex buffers the list has bound.
fn guess(t: &mut MetalTitle, l: &MetalList, g: &Guessed<Metal>, rect: bool) -> Pipe<Metal> {
    let key = format!("{:?}{rect}", l.strides);
    if let Some(p) = g.made.borrow().get(&key) {
        return p.clone();
    }
    // As in `pipe`: past the frame's budget, a translation not made yet goes to a worker and the
    // draw is dropped this time (nothing is cached; the worker's result is, on disk or in the
    // shader).
    let spent = frame_left().is_zero();
    if spent && rect && !g.vs_source.rect_ready() {
        let s = g.vs_source.clone();
        put_off(format!("{} rect", s.hash), move || drop(s.native_rect()));
        return Pipe::Refused;
    }
    let rect_vs = if rect {
        match g.vs_source.native_rect() {
            Ok(h) => Some(h.clone()),
            Err(e) => {
                t.refused_translation(&g.name, format!("rectangle list: {e}"));
                return Pipe::Refused;
            }
        }
    } else {
        None
    };
    // Parameters the pixel shader reads and the vertex shader does not write: written (undefined)
    // too, as the converter refuses a pipeline whose fragment inputs the vertex stage lacks.
    let base_vs = rect_vs.as_deref().unwrap_or(&g.vs);
    let extra = g.ps.as_ref().map_or(0, |ps| {
        super::state::texcoords(&ps.dxil, victory_shader::FourCC::ISG1)
            & !super::state::texcoords(&base_vs.dxil, victory_shader::FourCC::OSG1)
    });
    let widened = if extra != 0 {
        let mut copy = [0u8; 32];
        for &(orig, new) in g.ps.as_ref().map_or(&[][..], |ps| &ps.splits[..]) {
            if orig < 32 && new < 32 {
                copy[new as usize] = orig as u8 + 1;
            }
        }
        if spent && !g.vs_source.extra_cached(rect, extra, copy) {
            let s = g.vs_source.clone();
            put_off(format!("{} {rect} {extra} {copy:?}", s.hash), move || drop(s.translate_extra(rect, extra, copy)));
            return Pipe::Refused;
        }
        match g.vs_source.translate_extra(rect, extra, copy) {
            Ok(h) => Some(h),
            Err(e) => {
                t.refused_translation(&g.name, format!("extra outputs: {e}"));
                return Pipe::Refused;
            }
        }
    } else {
        None
    };
    let base_vs = widened.as_deref().unwrap_or(base_vs);
    let trimmed = if widened.is_none() && !rect {
        let Ok(t_vs) = trim_mesh_if_needed(t, &g.vs_source, base_vs, g.ps.as_deref(), &g.name) else {
            return Pipe::Refused;
        };
        t_vs
    } else {
        None
    };
    let vs = trimmed.as_deref().unwrap_or(base_vs);
    let reads = super::state::vertex_inputs(&vs.dxil).unwrap_or_default();
    let state = g.state.for_draw(l.targets.color.clone(), l.targets.depth, l.strides.clone(), &reads, rect);
    t.compile_wait = compile_wait(t);
    let put_off = t.shaders.put_off;
    let made = t.render_pipe(vs, g.ps.as_deref(), &state, &g.name);
    // Put off, it is asked for again at every draw until Metal has made it: logged once made.
    if t.shaders.put_off == put_off {
        tracing::info!(name = %g.name, ?reads, targets = ?l.targets, strides = ?l.strides, "guessed pipeline");
        if tracing_targets() {
            tracing::info!(name = %g.name, ?state, depth_test = ?state.depth_test(), stencil = ?state.stencil(), cull = ?state.cull(), color = ?state.color_state(), "guessed pipeline state");
        }
        g.made.borrow_mut().insert(key, made.clone());
    }
    made
}

/// Sets the draw pipeline, topology and bindings. Returns rectangle mode for a drawable pipeline.
/// `mesh`: the call is a mesh dispatch, which only a mesh pipeline runs (and a draw only a vertex
/// pipeline).
fn graphics(t: &mut MetalTitle, l: &mut MetalList, mesh: bool) -> Option<bool> {
    if !pass_on() {
        return graphics_inner(t, l, mesh);
    }
    LAST_WHY.with(|w| w.set(""));
    let r = graphics_inner(t, l, mesh);
    let why = LAST_WHY.with(|w| w.get());
    let out = match r {
        Some(true) => "ran-rect",
        Some(false) => "ran",
        None if why.is_empty() => "dropped: a mesh pipeline without a vertex stage",
        None => why,
    };
    pass_note(t, l, if mesh { "mesh" } else { "draw" }, out, false, 1);
    r
}

fn graphics_inner(t: &mut MetalTitle, l: &mut MetalList, mesh: bool) -> Option<bool> {
    if skipped_pipeline(l.pipeline) {
        dropped("a draw skipped by VICTORY_SKIP_PIPELINES");
        trace_drop(l);
        return None;
    }
    if !l.targets_ready {
        dropped("a draw of a pass whose render targets the host cannot make");
        trace_drop(l);
        return None;
    }
    // A rectangle list (topology 17) of a guessed pipeline is drawn as instances of four
    // vertices, a triangle strip, each instance a rectangle (`Options::rect_list`). A described
    // pipeline has no fourth-corner shader translation, so it falls back to its supplied vertices
    // drawn as triangles rather than issuing 4-vertex instanced strips.
    let rect = l.topology == 17;
    let targets = l.targets.clone();
    let (made, rect) = match pipe(t, l.pipeline, &targets) {
        Pipe::Guess(g) => (guess(t, l, &g, rect), rect),
        p if rect => {
            if env_set!("VICTORY_TRACE_RECTS") {
                tracing::info!(pipeline = ?l.pipeline, kind = ?std::mem::discriminant(&p), "rect draw of a pipeline that is not guessed");
            }
            warn_once("a rectangle-list draw of a described pipeline, drawn without its fourth corner");
            (p, false)
        }
        Pipe::Skipped => {
            warn_once("a draw of a guessed pipeline without a vertex stage (a mesh pipeline)");
            trace_reason("a mesh pipeline");
            trace_drop(l);
            return None;
        }
        p => (p, false),
    };
    let Pipe::Render(pso, binding) = made else {
        dropped("a draw without a host render pipeline (refused or not translated)");
        trace_drop(l);
        let pipe = format!("{:?} into {:?}", stage_hashes(l.pipeline), l.targets);
        warn_drop_pipe(&pipe);
        if tracing_targets() {
            trace_drop_pipe(pipe);
        }
        return None;
    };
    if pso.mesh_threads().is_some() != mesh {
        dropped(if mesh { "a mesh dispatch of a vertex pipeline" } else { "a draw of a mesh pipeline" });
        trace_drop(l);
        return None;
    }
    let topology = if rect {
        Some(victory_backend::resources::Topology::TriangleStrip)
    } else if l.topology == 17 || mesh {
        // Described rectangle lists draw each 3-corner rectangle as a triangle; a mesh shader
        // declares its own topology and ignores the list's.
        Some(victory_backend::resources::Topology::Triangles)
    } else {
        super::state::topology(l.topology)
    };
    let Some(topology) = topology else {
        static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if l.topology < 64 && SEEN.fetch_or(1 << l.topology, Ordering::Relaxed) >> l.topology & 1 == 0 {
            tracing::warn!(topology = l.topology, "a draw dropped for its primitive topology");
        }
        dropped("a draw of a primitive topology the host does not draw");
        trace_drop(l);
        return None;
    };
    l.list.set_graphics_pipeline(&pso, topology);
    l.list.set_graphics_binding(binding);
    Some(rect)
}

pub(crate) fn draw(this: This, vertices: u32, instances: u32, first: u32, first_instance: u32) {
    RECORDED.fetch_add(1, Ordering::Relaxed);
    if tracing_targets() {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        let late = START.get_or_init(std::time::Instant::now).elapsed().as_secs() >= 26;
        let n = N.fetch_add(1, Ordering::Relaxed);
        if n < 8 || (late && n % 7 == 0 && n < 4000) {
            with_list(this, |_, l| {
                let mut head = [0u8; 72];
                let at = l.list.vertex_buffer_address(0);
                let ok = at.is_some_and(|a| super::safe_read(a as *const u8, &mut head));
                tracing::info!(vertices, instances, first, topology = l.topology, vb0 = ?at, ok, head = ?head, strides = ?l.strides, formats = ?l.targets, "draw");
            });
        }
    }
    // Debugging: only indexed draws (the content), not the boot passes.
    if env_set!("VICTORY_DEBUG_ONLY_INDEXED") {
        return;
    }
    with_list(this, |t, l| {
        if let Some(rect) = graphics(t, l, false) {
            if rect && env_set!("VICTORY_TRACE_RECTS") {
                static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap();
                if seen.iter().filter(|&&p| p == l.pipeline as usize).count() < 3 {
                    seen.push(l.pipeline as usize);
                    let stride = l.strides.first().copied().unwrap_or(0) as usize;
                    let mut head = vec![0u8; (stride * 3).clamp(12, 192)];
                    let at = l.list.vertex_buffer_address(0).map(|a| a + (first as u64) * stride as u64);
                    let ok = at.is_some_and(|a| super::safe_read(a as *const u8, &mut head));
                    let floats: Vec<f32> = head.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
                    tracing::info!(pipeline = ?l.pipeline, vertices, first, strides = ?l.strides, ok, ?floats, "rect draw");
                }
            }
            let call = if rect {
                l.list.draw_instanced(4, vertices / 3, 0, first / 3)
            } else {
                l.list.draw_instanced(vertices, instances, first, first_instance)
            };
            match call {
                Ok(()) => {
                    ENCODED.fetch_add(1, Ordering::Relaxed);
                    trace_present_draw(t, l);
                    l.target_keys.iter().for_each(|&k| trace_bump(k, 0));
                }
                Err(e) => tracing::warn!(error = %e, "draw"),
            }
        }
    });
}

/// A direct mesh dispatch (`DispatchMesh`, or `DispatchMeshX` without an argument address): the
/// bound mesh pipeline runs `[x, y, z]` groups, as an indirect one runs its record's (#353). With
/// no mesh pipeline it is dropped for the reason `graphics` gives, and counted in the frame line's
/// `mesh=` as before.
pub(crate) fn dispatch_mesh(this: This, x: u32, y: u32, z: u32) {
    RECORDED.fetch_add(1, Ordering::Relaxed);
    with_list(this, |t, l| {
        if graphics(t, l, true).is_none() {
            crate::list::DROPPED_KINDS[0].fetch_add(1, Ordering::Relaxed);
            return;
        }
        if pass_on() {
            pass_note_op(l, &format!("mesh[{x},{y},{z}]"), None, None);
        }
        match l.list.dispatch_mesh(x, y, z) {
            Ok(()) => {
                ENCODED.fetch_add(1, Ordering::Relaxed);
                l.target_keys.iter().for_each(|&k| trace_bump(k, 0));
                trace_present_draw(t, l);
            }
            Err(e) => tracing::warn!(error = %e, "mesh dispatch"),
        }
    });
}

pub(crate) fn draw_indexed(this: This, indices: u32, instances: u32, first: u32, base: i32, first_instance: u32) {
    RECORDED.fetch_add(1, Ordering::Relaxed);
    with_list(this, |t, l| {
        if let Some(rect) = graphics(t, l, false) {
            if rect {
                // shortcut: indexed rectangle lists are not drawn.
                dropped("an indexed rectangle-list draw");
                if pass_on() {
                    pass_note_op(l, "DROPPED-indexed-rect-list", None, None);
                }
                trace_drop(l);
                return;
            }
            match l.list.draw_indexed_instanced(indices, instances, first, base, first_instance) {
                Ok(()) => {
                    ENCODED.fetch_add(1, Ordering::Relaxed);
                    trace_present_draw(t, l);
                    l.target_keys.iter().for_each(|&k| trace_bump(k, 0));
                }
                Err(e) => tracing::warn!(error = %e, "indexed draw"),
            }
        }
    });
}

/// `ExecuteIndirect` of a single-command signature: `max` draws or dispatches, record `i` at title
/// address `records + i * stride`, each read on the GPU; with a count buffer at title address
/// `count`, record `i` runs only if `i` is below the count, also read on the GPU (D3D12 runs
/// min(count, max) records). False when the host cannot run it; the caller logs
/// that. Indexed rectangle lists drop here.
pub(crate) fn execute_indirect(
    this: This,
    command: crate::signature::Command,
    stride: u32,
    max: u32,
    records: u64,
    count: Option<u64>,
) -> bool {
    use crate::signature::Command;
    let at = |i: u32| records + u64::from(i) * u64::from(stride);
    match command {
        Command::DispatchMesh => {
            RECORDED.fetch_add(u64::from(max), Ordering::Relaxed);
            with_list(this, |t, l| {
                let start = std::time::Instant::now();
                if graphics(t, l, true).is_none() {
                    return;
                }
                let found = std::time::Instant::now();
                let _timed = Defer(|| note_indirect(max, start, found));
                if pass_on() {
                    pass_note_op(l, &format!("mesh-records n={max} counted={}", count.is_some()), None, None);
                }
                if tracing_record_writers() && record_writers_of().is_none() {
                    let zero = (0..max)
                        .filter(|&i| super::textures::read_memory(at(i) as *const u8, 4).iter().all(|&b| b == 0))
                        .count() as u64;
                    let mut trace = RECORD_TRACE.lock().unwrap_or_else(|e| e.into_inner());
                    let n = trace.get_or_insert_default().executions.entry(at(0)).or_default();
                    n[0] += u64::from(max);
                    n[1] += zero;
                }
                match l.list.indirect_records(at(0), stride, max, count, |l, r, c| l.dispatch_mesh_indirect(r, c)) {
                    Ok(()) => {
                        ENCODED.fetch_add(u64::from(max), Ordering::Relaxed);
                        l.target_keys.iter().for_each(|&k| (0..max).for_each(|_| trace_bump(k, 0)));
                    }
                    Err(e) => tracing::warn!(error = %e, "indirect mesh dispatch"),
                }
                trace_present_draw(t, l);
            });
            true
        }
        Command::Dispatch => {
            let mut start = std::time::Instant::now();
            with_list(this, |t, l| match (start = std::time::Instant::now(), pipe(t, l.pipeline, &TargetFormats::default())).1 {
                _ if skipped_dispatch(t, l, "indirect") => {}
                Pipe::Compute(pso) => {
                    let found = std::time::Instant::now();
                    let _timed = Defer(|| note_indirect(max, start, found));
                    trace_record_dispatch(t, l, "ran");
                    if pass_on() {
                        pass_note(t, l, "dispatch-indirect", "ran", true, max);
                    }
                    l.list.set_compute_pipeline(&pso);
                    for i in 0..max {
                        if let Some(of) = record_writers_of()
                            && stage_hashes(l.pipeline).iter().any(|h| h.strip_prefix("compute ").is_some_and(|h| of.contains(h)))
                        {
                            let zero = super::textures::read_memory(at(i) as *const u8, 4).iter().all(|&b| b == 0);
                            let mut trace = RECORD_TRACE.lock().unwrap_or_else(|e| e.into_inner());
                            let n = trace.get_or_insert_default().executions.entry(at(i)).or_default();
                            n[0] += 1;
                            n[1] += u64::from(zero);
                        }
                        if crate::list::trace_dispatch_flags() {
                            static SEEN: Mutex<Vec<(usize, bool)>> = Mutex::new(Vec::new());
                            let mut seen = SEEN.lock().unwrap();
                            let key = (l.pipeline as usize, count.is_some());
                            if seen.iter().filter(|k| **k == key).count() < 3 {
                                seen.push(key);
                                // What title memory holds now, not what the GPU will read.
                                let now: Vec<u32> = super::textures::read_memory(at(i) as *const u8, 12)
                                    .chunks_exact(4)
                                    .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
                                    .collect();
                                tracing::warn!(shader = ?stage_hashes(l.pipeline), ?command, counted = count.is_some(), stride, record = format_args!("{:#x}", at(i)), ?now, "an indirect dispatch (the first three of each pipeline)");
                            }
                        }
                    }
                    let r = l.list.indirect_records(at(0), stride, max, count, |l, r, c| match c {
                        Some((c, i)) => l.dispatch_indirect_counted(r, c, i),
                        None => l.dispatch_indirect(r),
                    });
                    if let Err(e) = r {
                        tracing::warn!(error = %e, "indirect dispatch");
                    }
                }
                _ => dropped_dispatch(t, l, "indirect"),
            });
            true
        }
        Command::Draw | Command::DrawIndexed => {
            RECORDED.fetch_add(u64::from(max), Ordering::Relaxed);
            let mut start = std::time::Instant::now();
            with_list(this, |t, l| match (start = std::time::Instant::now(), graphics(t, l, false)).1 {
                // shortcut: an indexed rectangle list is not drawn, as directly.
                Some(true) if command == Command::DrawIndexed => {
                    dropped("an indirect rectangle-list draw");
                    if pass_on() {
                        pass_note_op(l, &format!("DROPPED-indirect-rect-list n={max}"), None, None);
                    }
                    trace_drop(l);
                    true
                }
                Some(rect) => {
                    let found = std::time::Instant::now();
                    let _timed = Defer(|| note_indirect(max, start, found));
                    let indexed = command == Command::DrawIndexed;
                    let r = l.list.indirect_records(at(0), stride, max, count, |l, r, c| match c {
                        // As a direct one: four-vertex instances, the record rewritten on the GPU.
                        _ if rect => l.draw_rects_indirect(r, c),
                        Some((c, i)) => l.draw_indirect_counted(r, indexed, c, i),
                        None => l.draw_indirect(r, indexed),
                    });
                    match r {
                        Ok(()) => {
                            ENCODED.fetch_add(u64::from(max), Ordering::Relaxed);
                            l.target_keys.iter().for_each(|&k| (0..max).for_each(|_| trace_bump(k, 0)));
                        }
                        Err(e) => tracing::warn!(error = %e, "indirect draw"),
                    }
                    true
                }
                None => true,
            })
            .unwrap_or(true)
        }
    }
}

pub(crate) fn root_constants(this: This, compute: bool, slot: u32, offset: u32, words: &[u32]) {
    with_list(this, |_, l| {
        l.list
            .set_root_constants_at(compute, slot as usize, offset as usize, words)
    });
}

pub(crate) fn root_view(this: This, compute: bool, slot: u32, address: u64) {
    with_list(this, |_, l| {
        if compute {
            l.list.set_compute_root_view(slot as usize, address)
        } else {
            l.list.set_graphics_root_view(slot as usize, address)
        }
    });
}

pub(crate) fn root_table(this: This, compute: bool, slot: u32, handle: u64) {
    with_list(this, |t, l| {
        let Some((heap, index)) = heap_of(t, handle) else {
            return;
        };
        if compute {
            l.list.set_compute_root_table(slot as usize, &heap, index)
        } else {
            l.list.set_graphics_root_table(slot as usize, &heap, index)
        }
    });
}

/// `SetDescriptorHeaps`: the title's heap objects.
pub(crate) fn set_heaps(this: This, heaps: &[This]) {
    with_list(this, |t, l| {
        let (mut views, mut samplers) = (None, None);
        for &h in heaps {
            let Some((start, sampler, _)) = crate::descriptor::span(h) else {
                continue;
            };
            let Some((heap, _)) = heap_of(t, start) else {
                continue;
            };
            if sampler {
                samplers = Some(heap);
            } else {
                views = Some(heap);
            }
        }
        l.list.set_heaps(views.as_ref(), samplers.as_ref());
    });
}

/// `CopyBufferRegion` between title buffers.
pub(crate) fn copy_buffer(this: This, dst: (This, u64), src: (This, u64), len: u64) {
    let (Some((to, to_size)), Some((from, from_size))) = (
        crate::resource::buffer_bytes(dst.0),
        crate::resource::buffer_bytes(src.0),
    ) else {
        return;
    };
    if dst.1.saturating_add(len) > to_size || src.1.saturating_add(len) > from_size {
        tracing::warn!(len, "copy outside its buffer");
        return;
    }
    // SAFETY: inside the buffers, checked above.
    let (to, from) = unsafe { (to.add(dst.1 as usize), from.add(src.1 as usize)) };
    copy_memory(this, to as u64, from as u64, len);
}

/// `CopyMemoryToMemoryX` and buffer copies: title addresses.
pub(crate) fn copy_memory(this: This, dst: u64, src: u64, len: u64) {
    with_list(this, |_, l| {
        l.list.copy_buffer_region(dst, src, len as usize);
    });
}

fn subresource_mip_slice(info: &super::textures::TextureInfo, subresource: u32) -> Option<(usize, usize)> {
    let mips = info.layout.mips.len().max(1);
    let slices = if info.dimension == victory_formats::texture::Dimension::Tex3d {
        1
    } else {
        info.layout.slices.max(1) as usize
    };
    let sub = subresource as usize;
    (sub < mips * slices).then(|| (sub % mips, sub / mips))
}

/// The host texture's level for title level `mip`: `None` for a top level the host texture was
/// made without (`VICTORY_TEXTURE_DROP_TOP_MIP`). Host level `mip - dropped` has the title level's
/// size. Shortcut: a copy to or from a dropped level is skipped, not scaled; the switch is off by
/// default.
fn host_mip(info: &super::textures::TextureInfo, mip: usize) -> Option<usize> {
    mip.checked_sub(info.dropped_levels())
}

fn mip_dims(info: &super::textures::TextureInfo, mip: usize) -> [usize; 3] {
    [
        (info.width as usize >> mip).max(1),
        (info.height.max(1) as usize >> mip).max(1),
        info.layout.subresource_depth(mip as u32).max(1) as usize,
    ]
}

fn copy_box(
    info: &super::textures::TextureInfo,
    mip: usize,
    source_box: Option<[u32; 6]>,
) -> Option<([usize; 3], [usize; 3])> {
    let dims = mip_dims(info, mip);
    let Some([l, t, f, r, b, back]) = source_box else {
        return Some(([0, 0, 0], dims));
    };
    if r < l || b < t || back < f {
        return None;
    }
    let origin = [l as usize, t as usize, f as usize];
    let size = [(r - l) as usize, (b - t) as usize, (back - f) as usize];
    (0..3).all(|i| origin[i].saturating_add(size[i]) <= dims[i]).then_some((origin, size))
}

fn footprint_span(
    res: This,
    fp: &crate::resource::PlacedFootprint,
    at: [u32; 3],
    size: [u32; 3],
) -> Option<(u64, usize, usize, usize)> {
    // 115 (B4G4R4A4_UNORM) needs CPU nibble rotation; depth formats need plane-separated copies.
    if fp.format == 115 {
        return None;
    }
    let fmt = super::descriptors::format(fp.format)?;
    // A depth and stencil footprint names both planes in one element; the host copies the depth
    // plane alone (as a 4-byte format: `R32_TYPELESS` and the like).
    if fmt == victory_backend::resources::Format::D32FloatS8 {
        return None;
    }
    let (_, block) = crate::resource::element(fp.format)?;
    let (base, buf_size) = crate::resource::buffer_bytes(res)?;
    let (start, end) = fp.span(at, size)?;
    let byte_end = fp.offset.checked_add(end)?;
    if byte_end > buf_size {
        return None;
    }
    let addr = (base as u64).checked_add(fp.offset + start)?;
    let len = usize::try_from(end - start).ok()?;
    let row_pitch = fp.row_pitch as usize;
    let slice_pitch = row_pitch.checked_mul((fp.height as usize).div_ceil(block as usize))?;
    Some((addr, len, row_pitch, slice_pitch))
}

/// Texture copies recorded so far, and since the last present (the `VICTORY_TRACE_TARGETS` frame
/// line).
static COPIES: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// A texture copy was recorded: counted, logged once per kind with `VICTORY_TRACE_TARGETS`, and its
/// destination texture (if any) is the GPU's from now on ([`Title::gpu_written`]).
fn copied(t: &mut MetalTitle, what: &str, src: This, dst: Option<This>) {
    COPIES[0].fetch_add(1, Ordering::Relaxed);
    COPIES[1].fetch_add(1, Ordering::Relaxed);
    if let Some(d) = dst {
        t.gpu_written(d as usize);
        trace_bump(d as usize, 0);
    }
    if tracing_targets() {
        static KINDS: Mutex<Vec<(String, Option<victory_backend::resources::Format>, Option<victory_backend::resources::Format>)>> = Mutex::new(Vec::new());
        let kind = (what.to_owned(), t.format_of(src as usize), dst.and_then(|d| t.format_of(d as usize)));
        let mut kinds = KINDS.lock().unwrap_or_else(|e| e.into_inner());
        if !kinds.contains(&kind) {
            tracing::info!(what, src = ?kind.1, dst = ?kind.2, "a texture copy (first of its kind)");
            kinds.push(kind);
        }
    }
}

/// Whether texels of `src` copy into `dst` on the host: one blit (the same format, or plain
/// formats of one size through a view), or through a buffer, formats of one block size where one
/// is block-compressed or depth (plain texels into a GPU encoder's compressed blocks, a depth
/// plane into a 4-byte float), as D3D12 copies them.
fn copy_formats(src: victory_backend::resources::Format, dst: victory_backend::resources::Format) -> bool {
    use victory_backend::resources::Format;
    let bytes = |f: Format| if f == Format::D32FloatS8 { 4 } else { f.block().1 };
    let special = |f: Format| f.block().0 > 1 || f.is_depth();
    victory_metal::gfx::direct_copy(src, dst) || ((special(src) || special(dst)) && bytes(src) == bytes(dst))
}

/// `size` source texels in the destination's texels: a plain texel is a whole compressed block
/// (cut at the destination's edge, from `at`), and a block one texel.
fn dest_size(src: victory_backend::resources::Format, dst: victory_backend::resources::Format, size: [usize; 3], at: [usize; 3], dims: [usize; 3]) -> [usize; 3] {
    let (sw, dw) = (src.block().0, dst.block().0);
    std::array::from_fn(|i| match i {
        2 => size[2],
        _ if dw > sw => (size[i] * dw).min(dims[i].saturating_sub(at[i])),
        _ if sw > dw => size[i].div_ceil(sw),
        _ => size[i],
    })
}

/// Whether a footprint's rows hold the texels of a texture (a depth and stencil texture's: its
/// 4-byte depth plane).
fn rows_match(fp: &crate::resource::PlacedFootprint, info: &super::textures::TextureInfo) -> bool {
    match (super::descriptors::format(fp.format), info.desc()) {
        (Some(f), Some(d)) => copy_formats(f, d.format),
        _ => false,
    }
}

/// `ResolveSubresource`: host textures have one sample, so a resolve copies what both
/// subresources hold (the console clips a larger source to the destination, as the D3D12 host
/// does); the format argument names a view the copy makes when it needs one.
pub(crate) fn resolve(this: This, dst: This, dst_sub: u32, src: This, src_sub: u32) -> bool {
    let (Some(si), Some(di)) = (crate::resource::texture_info(src), crate::resource::texture_info(dst)) else {
        return false;
    };
    let (Some((sm, _)), Some((dm, _))) = (subresource_mip_slice(&si, src_sub), subresource_mip_slice(&di, dst_sub)) else {
        return false;
    };
    let (a, b) = (mip_dims(&si, sm), mip_dims(&di, dm));
    let region = [0, 0, 0, a[0].min(b[0]) as u32, a[1].min(b[1]) as u32, a[2].min(b[2]) as u32];
    copy_texture_region(this, crate::list::CopyLocation::sub(dst, dst_sub), [0; 3], crate::list::CopyLocation::sub(src, src_sub), Some(region))
}

/// `CopyResource` between two title textures. Returns `false` if the host cannot copy them.
pub(crate) fn copy_texture_resource(this: This, dst: This, src: This) -> bool {
    let (Some(src_info), Some(dst_info)) = (
        crate::resource::texture_info(src),
        crate::resource::texture_info(dst),
    ) else {
        return false;
    };
    let mips = src_info.layout.mips.len().max(1).min(dst_info.layout.mips.len().max(1));
    let src_slices = if src_info.dimension == victory_formats::texture::Dimension::Tex3d {
        1
    } else {
        src_info.layout.slices.max(1) as usize
    };
    let dst_slices = if dst_info.dimension == victory_formats::texture::Dimension::Tex3d {
        1
    } else {
        dst_info.layout.slices.max(1) as usize
    };
    let slices = src_slices.min(dst_slices);
    with_list(this, |t, l| {
        let (Some(src_tex), Some(dst_tex)) = (t.texture_of(src as usize), t.texture_of(dst as usize)) else {
            return false;
        };
        let (Some(sf), Some(df)) = (t.format_of(src as usize), t.format_of(dst as usize)) else {
            return false;
        };
        if !copy_formats(sf, df) {
            return false;
        }
        for slice in 0..slices {
            for mip in 0..mips {
                let (Some(src_mip), Some(dst_mip)) = (host_mip(&src_info, mip), host_mip(&dst_info, mip)) else {
                    continue;
                };
                let s = mip_dims(&src_info, mip);
                let d = mip_dims(&dst_info, mip);
                let size = [s[0].min(d[0]), s[1].min(d[1]), s[2].min(d[2])];
                l.list.copy_texture_region(
                    &src_tex,
                    src_mip,
                    slice,
                    [0, 0, 0],
                    size,
                    &dst_tex,
                    dst_mip,
                    slice,
                    [0, 0, 0],
                );
            }
        }
        copied(t, "CopyResource", src, Some(dst));
        if pass_on() {
            pass_note_op(l, "copy-resource", Some(src as usize), Some(dst as usize));
        }
        true
    })
    .unwrap_or(false)
}

/// `CopyTextureRegion` on macOS: texture-to-texture and placed footprint <-> texture.
pub(crate) fn copy_texture_region(
    this: This,
    dst: crate::list::CopyLocation,
    origin: [u32; 3],
    src: crate::list::CopyLocation,
    source_box: Option<[u32; 6]>,
) -> bool {
    const SUBRESOURCE: u32 = 0;
    const FOOTPRINT: u32 = 1;
    let dst_origin = [origin[0] as usize, origin[1] as usize, origin[2] as usize];
    match (dst.kind, src.kind) {
        (SUBRESOURCE, SUBRESOURCE) => {
            let (Some(src_info), Some(dst_info)) = (
                crate::resource::texture_info(src.resource),
                crate::resource::texture_info(dst.resource),
            ) else {
                return false;
            };
            let Some((src_mip, src_slice)) = subresource_mip_slice(&src_info, src.footprint.offset as u32) else {
                return false;
            };
            let Some((dst_mip, dst_slice)) = subresource_mip_slice(&dst_info, dst.footprint.offset as u32) else {
                return false;
            };
            let Some((src_origin, size)) = copy_box(&src_info, src_mip, source_box) else {
                return false;
            };
            let (Some(sf), Some(df)) = (src_info.desc().map(|d| d.format), dst_info.desc().map(|d| d.format)) else {
                return false;
            };
            if !copy_formats(sf, df) {
                return false;
            }
            let dst_dims = mip_dims(&dst_info, dst_mip);
            let to = dest_size(sf, df, size, dst_origin, dst_dims);
            if (0..3).any(|i| dst_origin[i].saturating_add(to[i]) > dst_dims[i]) {
                return false;
            }
            if size.contains(&0) {
                return true;
            }
            let (Some(src_mip), Some(dst_mip)) = (host_mip(&src_info, src_mip), host_mip(&dst_info, dst_mip)) else {
                return true;
            };
            with_list(this, |t, l| {
                let (Some(src_tex), Some(dst_tex)) =
                    (t.texture_of(src.resource as usize), t.texture_of(dst.resource as usize))
                else {
                    return false;
                };
                l.list.copy_texture_region(
                    &src_tex,
                    src_mip,
                    src_slice,
                    src_origin,
                    size,
                    &dst_tex,
                    dst_mip,
                    dst_slice,
                    dst_origin,
                );
                copied(t, "CopyTextureRegion", src.resource, Some(dst.resource));
                if pass_on() {
                    pass_note_op(l, "copy-region", Some(src.resource as usize), Some(dst.resource as usize));
                }
                true
            })
            .unwrap_or(false)
        }
        (SUBRESOURCE, FOOTPRINT) => {
            let Some(dst_info) = crate::resource::texture_info(dst.resource).filter(|i| rows_match(&src.footprint, i)) else {
                return false;
            };
            let Some((dst_mip, dst_slice)) = subresource_mip_slice(&dst_info, dst.footprint.offset as u32) else {
                return false;
            };
            let (src_at, size_u32) = match source_box {
                Some([l, t, f, r, b, back]) if r >= l && b >= t && back >= f => {
                    ([l, t, f], [r - l, b - t, back - f])
                }
                Some(_) => return false,
                None => (
                    [0, 0, 0],
                    [src.footprint.width, src.footprint.height, src.footprint.depth],
                ),
            };
            let size = size_u32.map(|v| v as usize);
            if size.contains(&0) {
                return true;
            }
            let dst_dims = mip_dims(&dst_info, dst_mip);
            if (0..3).any(|i| dst_origin[i].saturating_add(size[i]) > dst_dims[i]) {
                return false;
            }
            let Some(dst_mip) = host_mip(&dst_info, dst_mip) else {
                return true;
            };
            let Some((src_addr, len, row_pitch, slice_pitch)) =
                footprint_span(src.resource, &src.footprint, src_at, size_u32)
            else {
                return false;
            };
            with_list(this, |t, l| {
                let Some(dst_tex) = t.texture_of(dst.resource as usize) else {
                    return false;
                };
                l.list.copy_buffer_to_texture(
                    src_addr,
                    len,
                    row_pitch,
                    slice_pitch,
                    size,
                    &dst_tex,
                    dst_mip,
                    dst_slice,
                    dst_origin,
                );
                copied(t, "CopyTextureRegion", src.resource, Some(dst.resource));
                if pass_on() {
                    pass_note_op(l, "copy-region", Some(src.resource as usize), Some(dst.resource as usize));
                }
                true
            })
            .unwrap_or(false)
        }
        (FOOTPRINT, SUBRESOURCE) => {
            let Some(src_info) = crate::resource::texture_info(src.resource).filter(|i| rows_match(&dst.footprint, i)) else {
                return false;
            };
            let Some((src_mip, src_slice)) = subresource_mip_slice(&src_info, src.footprint.offset as u32) else {
                return false;
            };
            let Some((src_origin, size)) = copy_box(&src_info, src_mip, source_box) else {
                return false;
            };
            if size.contains(&0) {
                return true;
            }
            let Some(src_mip) = host_mip(&src_info, src_mip) else {
                return true;
            };
            let size_u32 = size.map(|v| v as u32);
            let Some((dst_addr, len, row_pitch, slice_pitch)) =
                footprint_span(dst.resource, &dst.footprint, origin, size_u32)
            else {
                return false;
            };
            with_list(this, |t, l| {
                let Some(src_tex) = t.texture_of(src.resource as usize) else {
                    return false;
                };
                l.list.copy_texture_to_buffer(
                    &src_tex,
                    src_mip,
                    src_slice,
                    src_origin,
                    size,
                    dst_addr,
                    len,
                    row_pitch,
                    slice_pitch,
                );
                copied(t, "CopyTextureRegion", src.resource, None);
                if pass_on() {
                    pass_note_op(l, "copy-to-buffer", Some(src.resource as usize), None);
                }
                true
            })
            .unwrap_or(false)
        }
        _ => false,
    }
}

/// A bottom-of-pipe value write of `value`, `bytes` long.
pub(crate) fn write_value(this: This, address: u64, value: u64, bytes: usize) -> bool {
    if env_set!("VICTORY_TRACE_WRITES") {
        let inside = pools().resolve(address, bytes as u64).is_some();
        tracing::warn!("list write {value:#x} ({bytes} bytes) at {address:#x}, in a pool: {inside}, list {this:p}");
    }
    with_list(this, |_, l| l.list.write_value(address, value, bytes)).is_some()
}

/// A wait for a memory value, recorded at the current position of the list.
pub(crate) fn wait_value(this: This, w: Wait) {
    if env_set!("VICTORY_TRACE_WRITES") {
        tracing::warn!("list wait at {:#x} cmp {} ref {:#x}, list {this:p}", w.address, w.comparison, w.reference);
    }
    with_list(this, |_, l| l.wait(w));
}

/// `Reset`: forgets what was recorded (the host objects it named go with it, under the lock).
pub(crate) fn reset_list(this: This) {
    with_list(this, |_, l| l.reset());
}

/// Drops a list object, whose `Rc`s must be dropped under the lock.
pub(crate) fn locked<R>(f: impl FnOnce() -> R) -> R {
    let mut f = Some(f);
    match with_title(|_| (f.take().expect("once"))()) {
        Some(r) => r,
        None => (f.take().expect("not run"))(),
    }
}

/// Counters of the host for tests and the frame line.
pub fn stats() -> Option<super::title::Stats> {
    with_title(|t| t.stats.clone())
}

/// Runs its closure when dropped (the end of a scope).
struct Defer<F: FnMut()>(F);

impl<F: FnMut()> Drop for Defer<F> {
    fn drop(&mut self) {
        (self.0)()
    }
}
