//! Intel XeSS frame generation on larp's upscaler inputs.
//! The Intel SDK ABI and swap-chain setup are adapted from ReVIctory's
//! GPL-3.0-or-later XeFG integration, based on eikkapine/jaxe efc43eac, and
//! from CJWLai-poem's work carried in PR #2422. The proxy swap chain is the
//! SDK's own: only the layer's depth, motion vectors, camera and optional
//! pre-overlay colour are tagged onto it, so the selected upscaler is not
//! changed. A process selects it with `LARP_FRAME_GENERATOR=xefg` or `6`;
//! 5 stays reserved for ANR (#3384).
//!
//! The runtime module checks both pinned files before either is loaded, so a
//! modified, truncated or preloaded Intel DLL never initializes the SDK.
//! Frame inputs are ordered producer-then-consumer by the host, and the frame
//! clock's XeLL session (`crate::reflex`) supplies the one sleep and the frame
//! ids the markers and Present use.

use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_SOURCE, ID3D12CommandQueue, ID3D12Device,
    ID3D12Fence, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R10G10B10A2_UNORM,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SWAP_CHAIN_DESC1, IDXGIFactory2, IDXGISwapChain3, IDXGISwapChain4,
};

use windows::core::{GUID, Interface};

const SUCCESS: i32 = 0;

// xefg_swapchain.h / xefg_swapchain_d3d12.h (XeSS SDK 3.0.2), xell.h.
// Every supported adapter requests one generated frame.
const INTERPOLATED_FRAMES: u32 = 1;
const INIT_INVERTED_DEPTH: u32 = 1 << 0;
const RES_HUDLESS_COLOR: u32 = 0;
const RES_DEPTH: u32 = 1;
const RES_MOTION_VECTOR: u32 = 2;
const RV_ONLY_NOW: u32 = 1;
const UI_MODE_AUTO: u32 = 0;
const UI_MODE_NONE: u32 = 1;

mod runtime;
#[cfg(test)]
mod hud_probe;
const LOG_WARNING: u32 = 2;
const XELL_PRESENT_START: u32 = 4;
const XELL_PRESENT_END: u32 = 5;

#[repr(C)]
struct InitParams {
    application_swap_chain: *mut c_void,
    init_flags: u32,
    max_interpolated_frames: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
    temp_buffer_heap: *mut c_void,
    buffer_heap_offset: u64,
    temp_texture_heap: *mut c_void,
    texture_heap_offset: u64,
    pipeline_library: *mut c_void,
    ui_mode: u32,
}

#[repr(C)]
struct ResourceData {
    kind: u32,
    validity: u32,
    base: [u32; 2],
    size: [u32; 2],
    resource: *mut c_void,
    incoming_state: i32,
}

#[repr(C)]
struct FrameConstants {
    view: [f32; 16],
    projection: [f32; 16],
    jitter: [f32; 2],
    motion_scale: [f32; 2],
    reset_history: u32,
    frame_render_time: f32,
}

#[repr(C)]
#[derive(Default)]
struct PresentStatus {
    frames_presented: u32,
    frame_gen_result: i32,
    is_frame_gen_enabled: u32,
}

#[repr(C)]
struct SleepParams {
    minimum_interval_us: u32,
    /// Bit 0: latency reduction on.
    bits: u32,
}

const _: () = assert!(size_of::<InitParams>() == 72);
const _: () = assert!(size_of::<ResourceData>() == 40);
const _: () = assert!(size_of::<FrameConstants>() == 152);

type Handle = *mut c_void;
type LogFn = unsafe extern "C" fn(*const c_char, u32, *mut c_void);

struct Api {
    _fg_module: runtime::Module,
    _xell_module: runtime::Module,
    create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    set_logging: unsafe extern "C" fn(Handle, u32, LogFn, *mut c_void) -> i32,
    set_latency: unsafe extern "C" fn(Handle, Handle) -> i32,
    init_from_desc: unsafe extern "C" fn(
        Handle,
        HWND,
        *const DXGI_SWAP_CHAIN_DESC1,
        *const c_void,
        *mut c_void,
        *mut c_void,
        *const InitParams,
    ) -> i32,
    swap_chain_ptr: unsafe extern "C" fn(Handle, *const GUID, *mut *mut c_void) -> i32,
    set_enabled: unsafe extern "C" fn(Handle, u32) -> i32,
    set_ui_composition: unsafe extern "C" fn(Handle, u32) -> i32,
    tag_resource: unsafe extern "C" fn(Handle, *mut c_void, u32, *const ResourceData) -> i32,
    tag_constants: unsafe extern "C" fn(Handle, u32, *const FrameConstants) -> i32,
    set_present_id: unsafe extern "C" fn(Handle, u32) -> i32,
    last_status: unsafe extern "C" fn(Handle, *mut PresentStatus) -> i32,
    destroy: unsafe extern "C" fn(Handle) -> i32,
    xell_create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    /// Required (the SDK must have it): `xellSleep(context, frameId)` sleeps
    /// the tick before the simulation of the frame the markers name.
    xell_sleep: unsafe extern "C" fn(Handle, u32) -> i32,
    xell_sleep_mode: unsafe extern "C" fn(Handle, *const SleepParams) -> i32,
    xell_marker: unsafe extern "C" fn(Handle, u32, u32) -> i32,
    xell_destroy: unsafe extern "C" fn(Handle) -> i32,
}

static API: LazyLock<Result<Api, String>> = LazyLock::new(|| {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let dir = exe
        .parent()
        .ok_or_else(|| "could not find the LARP executable directory".to_owned())?
        .join("xess");
    load(&dir)
});

/// Why initialization failed, for the menu's status line. The first
/// failure of the process is kept: correcting the files needs a restart.
static FAILURE: Mutex<Option<String>> = Mutex::new(None);

fn note_failure(reason: impl Into<String>) {
    let mut failure = FAILURE.lock().unwrap_or_else(|e| e.into_inner());
    if failure.is_none() {
        *failure = Some(reason.into());
    }
}

fn failure_reason() -> String {
    FAILURE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| "the Intel XeSS runtime could not be initialized".to_owned())
}

/// Whether this run may not try XeSS again: a failed runtime, a proxy that
/// had to be retired, or an SDK refusal. Correcting it needs a restart.
static DISABLED: AtomicBool = AtomicBool::new(false);

fn refuse_for_run(reason: &str) {
    note_failure(reason.to_owned());
    INITIALIZATION_FAILED.store(true, Ordering::Release);
    DISABLED.store(true, Ordering::Release);
}

/// Stops XeSS for this run from the host: the proxy's output is no longer
/// one it presents or the SDK refused to stop. Needs a restart.
pub(crate) fn refuse_run(reason: &str) {
    refuse_for_run(reason);
}

/// The SDK's XeLL context, shared with the frame clock (`crate::reflex`) so
/// the tick's sleep and the proxy's markers use one frame timeline. The
/// presentation owns its `Arc`; the clock takes short-lived snapshots and
/// never holds a lock across a call.
pub(crate) struct XellSession {
    api: &'static Api,
    xell: Handle,
    epoch: u64,
}

// SAFETY: the SDK's context calls are thread-safe; the presentation
// serializes teardown after unpublishing and waiting for snapshots to drop.
unsafe impl Send for XellSession {}
unsafe impl Sync for XellSession {}

impl XellSession {
    /// The epoch a token carries: a replaced session's tokens never match.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// `xellSleep`: the tick's sleep before input and simulation.
    pub(crate) fn sleep(&self, frame_id: u32) -> bool {
        // SAFETY: this owned context and a header's `uint32_t` frame id.
        unsafe { (self.api.xell_sleep)(self.xell, frame_id) >= SUCCESS }
    }

    /// `xellAddMarkerData`, one of the `XELL_*` markers.
    pub(crate) fn marker(&self, frame_id: u32, marker: u32) -> bool {
        // SAFETY: this owned context and one of the header's markers.
        unsafe { (self.api.xell_marker)(self.xell, frame_id, marker) >= SUCCESS }
    }
}

/// The proxy's terminal state: a refusal to disable means this Present is
/// skipped and native presentation returns only after the proxy is retired.
#[derive(Default)]
struct Retirement {
    terminal: bool,
    completed: bool,
}

/// What this Present may do after the inputs were offered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PresentGate {
    /// Present through the proxy as recorded.
    Presenting,
    /// The SDK refused to stop interpolating: skip this Present and retire
    /// the proxy before anything presents natively.
    Retire,
}

/// Whether the SDK named this frame for the proxy Present.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PresentStart {
    /// `SetPresentId` took the frame: tag and present normally.
    Present,
    /// The frame could not be named while the proxy still runs: record the
    /// list once without the token so the base frame is presented.
    RetakeBase,
    /// The frame could not be named and the disable was refused too: skip
    /// this Present and retire the proxy first.
    Retire,
}

impl Retirement {
    fn refuse(&mut self) {
        self.terminal = true;
    }

    fn retiring(&self) -> bool {
        self.terminal && !self.completed
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

/// Finds the exports of the verified pair under `dir`.
#[allow(clippy::missing_transmute_annotations)]
fn load(dir: &Path) -> Result<Api, String> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    let (xell, fg) = runtime::load_pair(dir, runtime::load_module)?;
    let find = |module: &runtime::Module, name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module.handle(), name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("no {} export", name.to_string_lossy()))
    };
    // SAFETY: the SDK's exports, with the signatures of its headers.
    let api = unsafe {
        use std::mem::transmute as t;
        Api {
            create: t(find(&fg, c"xefgSwapChainD3D12CreateContext")?),
            set_logging: t(find(&fg, c"xefgSwapChainSetLoggingCallback")?),
            set_latency: t(find(&fg, c"xefgSwapChainSetLatencyReduction")?),
            init_from_desc: t(find(&fg, c"xefgSwapChainD3D12InitFromSwapChainDesc")?),
            swap_chain_ptr: t(find(&fg, c"xefgSwapChainD3D12GetSwapChainPtr")?),
            set_enabled: t(find(&fg, c"xefgSwapChainSetEnabled")?),
            set_ui_composition: t(find(&fg, c"xefgSwapChainSetUiCompositionState")?),
            tag_resource: t(find(&fg, c"xefgSwapChainD3D12TagFrameResource")?),
            tag_constants: t(find(&fg, c"xefgSwapChainTagFrameConstants")?),
            set_present_id: t(find(&fg, c"xefgSwapChainSetPresentId")?),
            last_status: t(find(&fg, c"xefgSwapChainGetLastPresentStatus")?),
            destroy: t(find(&fg, c"xefgSwapChainDestroy")?),
            xell_create: t(find(&xell, c"xellD3D12CreateContext")?),
            xell_sleep: t(find(&xell, c"xellSleep")?),
            xell_sleep_mode: t(find(&xell, c"xellSetSleepMode")?),
            xell_marker: t(find(&xell, c"xellAddMarkerData")?),
            xell_destroy: t(find(&xell, c"xellDestroyContext")?),
            _fg_module: fg,
            _xell_module: xell,
        }
    };
    Ok(api)
}

unsafe extern "C" fn log(message: *const c_char, level: u32, _: *mut c_void) {
    if message.is_null() {
        return;
    }
    // SAFETY: the SDK passes a NUL-terminated message for this call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    if level >= 3 {
        tracing::warn!(%text, "XeSS frame generation");
    } else {
        tracing::info!(%text, "XeSS frame generation");
    }
}

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

static READY: AtomicBool = AtomicBool::new(false);
static INITIALIZATION_FAILED: AtomicBool = AtomicBool::new(false);
static GENERATED: AtomicU32 = AtomicU32::new(0);

fn sdk() -> Result<&'static Api, &'static str> {
    API.as_ref().map_err(String::as_str)
}

pub(crate) fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

pub(crate) fn hudless_wanted() -> bool {
    ready() && crate::dlssfg::xefg_requested() && crate::dlssfg::asked_count() != 0
}

pub(crate) fn generated_each() -> u32 {
    GENERATED.load(Ordering::Relaxed)
}

pub(crate) fn status() -> String {
    if INITIALIZATION_FAILED.load(Ordering::Acquire) {
        return larp_core::i18n::format("status.xefg_fallback", &[&failure_reason()]);
    }
    if !ready() {
        return larp_core::i18n::text("status.xefg_starting").to_owned();
    }
    let generated = generated_each();
    if generated > 0 {
        return larp_core::i18n::format("status.xefg_active", &[&(generated + 1)]);
    }
    larp_core::i18n::text("status.xefg_waiting").to_owned()
}

/// Retires the host's proxy at an orderly exit. The presenter also does so
/// from its `Drop`; this gives the exit path a bounded attempt first.
pub(crate) fn shutdown() {
    if let Some(host) = crate::host::host_if_initialized() {
        host.shutdown_xefg();
    }
}

/// Rebuild the unjittered, reverse-Z projection solely from the upscaler
/// dispatch when the game hasn't published a matching viewport pose.
pub(crate) fn dispatch_matrices(
    render: [u32; 2],
    planes: [f32; 2],
    fov: f32,
) -> Option<([f32; 16], [f32; 16])> {
    let near = planes[0].min(planes[1]);
    let far = planes[0].max(planes[1]);
    if !planes.iter().all(|p| !p.is_nan())
        || !near.is_finite()
        || near <= 0.0
        || far <= near
        || !(0.01..3.1).contains(&fov)
        || render.contains(&0)
    {
        return None;
    }
    let sy = (fov * 0.5).tan().recip();
    let sx = sy * render[1] as f32 / render[0] as f32;
    let a = near / (far - near);
    let b = near * (1.0 + a);
    let view = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let projection = [
        sx, 0.0, 0.0, 0.0, 0.0, sy, 0.0, 0.0, 0.0, 0.0, a, -1.0, 0.0, 0.0, b, 0.0,
    ];
    Some((view, projection))
}

pub(crate) struct Frame<'a> {
    pub depth: &'a ID3D12Resource,
    pub motion: &'a ID3D12Resource,
    pub hudless: Option<(&'a ID3D12Resource, [u32; 2], &'static str)>,
    pub render: [u32; 2],
    pub view: [f32; 16],
    pub projection: [f32; 16],
    pub jitter: [f32; 2],
    pub motion_scale: [f32; 2],
    pub reset: bool,
}

/// The SDK's history must reset at a flagged discontinuity, at a UI
/// composition change, or whenever this frame does not follow the last one
/// it tagged (a skipped present, a loading frame, a gap).
pub(crate) fn resets_history(explicit: bool, last: Option<u64>, frame: u64) -> bool {
    explicit || last.and_then(|last| last.checked_add(1)) != Some(frame)
}

#[cfg(test)]
#[test]
fn a_gap_reseeds_history_and_the_next_valid_frame_carries_reset() {
    assert!(resets_history(true, Some(4), 5));
    assert!(!resets_history(false, Some(4), 5));
    assert!(resets_history(false, Some(3), 5));
    assert!(resets_history(false, None, 5));
    assert!(resets_history(false, Some(u64::MAX), u64::MAX));
}

fn ui_mode(can_toggle_composition: bool) -> u32 {
    // AUTO lets the SDK choose the composition mode from the inputs actually
    // tagged this frame. BACKBUFFER_HUDLESS requires a tag even with UI composition off.
    if can_toggle_composition { UI_MODE_AUTO } else { UI_MODE_NONE }
}

#[cfg(test)]
#[test]
fn hudless_init_allows_frames_without_a_hudless_tag() {
    assert_eq!(ui_mode(true), 0); // XEFG_SWAPCHAIN_UI_MODE_AUTO
    assert_eq!(ui_mode(false), 1); // XEFG_SWAPCHAIN_UI_MODE_NONE
}

// On a rejected toggle, keep the last known SDK state and retry on the next frame.
fn update_ui_composition(
    current: &mut bool,
    wanted: bool,
    set: impl FnOnce(bool) -> bool,
) -> Option<bool> {
    if *current == wanted {
        return Some(false);
    }
    if !set(wanted) {
        return None;
    }
    *current = wanted;
    Some(true)
}

#[cfg(test)]
#[test]
fn hud_composition_follows_input_and_retries_a_failed_toggle() {
    let mut enabled = false;
    assert_eq!(
        update_ui_composition(&mut enabled, false, |_| unreachable!()),
        Some(false)
    );
    assert_eq!(
        update_ui_composition(&mut enabled, true, |on| on),
        Some(true)
    );
    assert_eq!(update_ui_composition(&mut enabled, false, |_| false), None);
    assert!(enabled);
    assert_eq!(
        update_ui_composition(&mut enabled, false, |on| !on),
        Some(true)
    );
    assert!(!enabled);
}

#[derive(Default)]
struct Completion {
    value: u64,
    state: FenceState,
}

#[derive(Default)]
enum FenceState {
    #[default]
    Complete,
    Unsignalled,
    Pending,
}

impl Completion {
    fn work_added(&mut self) {
        self.state = FenceState::Unsignalled;
    }

    fn after_wait<T>(
        &mut self,
        signal: impl FnOnce(u64) -> bool,
        wait: impl FnOnce(u64) -> bool,
        action: impl FnOnce() -> T,
    ) -> Option<T> {
        if matches!(self.state, FenceState::Unsignalled) {
            let value = self.value + 1;
            if !signal(value) {
                return None;
            }
            self.value = value;
            self.state = FenceState::Pending;
        }
        if matches!(self.state, FenceState::Pending) {
            if !wait(self.value) {
                return None;
            }
            self.state = FenceState::Complete;
        }
        Some(action())
    }
}

/// Waits until `session` has no snapshot left but the caller's own, so the
/// context may be destroyed. False at the deadline.
fn wait_exclusive(session: &std::sync::Arc<XellSession>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if std::sync::Arc::strong_count(session) <= 1 {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

fn wait_for_fence(value: u64, deadline: Instant, completed: impl Fn() -> u64) -> bool {
    loop {
        match completed() {
            // D3D12 uses UINT64_MAX to report a removed device.
            u64::MAX => return false,
            done if done >= value => return true,
            _ if Instant::now() >= deadline => return false,
            _ => std::thread::sleep(Duration::from_micros(200)),
        }
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod completion_tests {
    use super::*;
    use crate::host::retire_presenter;
    use std::cell::Cell;

    #[test]
    fn resize_waits_for_confirmed_completion() {
        let mut completion = Completion::default();
        completion.work_added();
        let resize_calls = Cell::new(0);
        let resize = || resize_calls.set(resize_calls.get() + 1);
        assert_eq!(
            completion.after_wait(|_| false, |_| unreachable!(), resize),
            None
        );
        assert_eq!(
            completion.after_wait(
                |value| value == 1,
                |value| wait_for_fence(value, Instant::now(), || 0),
                resize,
            ),
            None
        );
        assert_eq!(
            completion.after_wait(
                |_| unreachable!(),
                |value| wait_for_fence(value, Instant::now(), || u64::MAX),
                resize,
            ),
            None
        );
        assert_eq!(resize_calls.get(), 0);
        assert_eq!(
            completion.after_wait(
                |_| unreachable!(),
                |value| wait_for_fence(value, Instant::now(), || 1),
                resize,
            ),
            Some(())
        );
        assert_eq!(resize_calls.get(), 1);
    }

    struct CountDrop<'a>(&'a Cell<u32>);

    impl Drop for CountDrop<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    struct TestPresenter<'a> {
        completion: Completion,
        proxy: Option<CountDrop<'a>>,
        // Mirrors HostList::hold: the input is owned by the command list.
        _lists: [(CountDrop<'a>, CountDrop<'a>); 1],
    }

    #[test]
    fn deferred_shutdown_keeps_the_proxy_lists_and_inputs_alive() {
        let proxy_drops = Cell::new(0);
        let list_drops = Cell::new(0);
        let input_drops = Cell::new(0);
        let signals = Cell::new(0);
        let sdk_destroys = Cell::new(0);
        let mut completion = Completion::default();
        completion.work_added();
        let mut presenter = Some(TestPresenter {
            completion,
            proxy: Some(CountDrop(&proxy_drops)),
            _lists: [(CountDrop(&list_drops), CountDrop(&input_drops))],
        });
        let completed = Cell::new(0);
        let shutdown = |p: &mut TestPresenter<'_>| {
            p.completion.after_wait(
                |value| {
                    assert_eq!(value, 1);
                    signals.set(signals.get() + 1);
                    true
                },
                |value| wait_for_fence(value, Instant::now(), || completed.get()),
                || {
                    drop(p.proxy.take());
                    assert_eq!(proxy_drops.get(), 1);
                    assert_eq!(list_drops.get(), 0);
                    assert_eq!(input_drops.get(), 0);
                    sdk_destroys.set(sdk_destroys.get() + 1);
                },
            )
        };

        for _ in 0..2 {
            assert_eq!(retire_presenter(&mut presenter, shutdown), None);
            assert!(presenter.is_some());
            assert_eq!(proxy_drops.get(), 0);
            assert_eq!(list_drops.get(), 0);
            assert_eq!(input_drops.get(), 0);
            assert_eq!(sdk_destroys.get(), 0);
        }

        completed.set(1);
        assert_eq!(retire_presenter(&mut presenter, shutdown), Some(()));
        assert_eq!(retire_presenter(&mut presenter, shutdown), None);
        assert_eq!(signals.get(), 1);
        assert_eq!(proxy_drops.get(), 1);
        assert_eq!(list_drops.get(), 1);
        assert_eq!(input_drops.get(), 1);
        assert_eq!(sdk_destroys.get(), 1);
    }

    #[test]
    fn new_work_requires_a_new_signal_even_if_the_old_wait_is_pending() {
        let mut completion = Completion::default();
        completion.work_added();
        assert_eq!(
            completion.after_wait(|value| value == 1, |_| false, || unreachable!()),
            None::<()>
        );
        completion.work_added();
        assert_eq!(
            completion.after_wait(|value| value == 2, |value| value == 2, || ()),
            Some(())
        );
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::Retirement;

    #[test]
    fn xefg_disable_failure_defers_native_replacement() {
        // A refused `SetEnabled(false)` marks the proxy for terminal
        // retirement: no Present is made through it and no native chain
        // replaces it...
        let mut retirement = Retirement::default();
        assert!(!retirement.retiring());
        retirement.refuse();
        assert!(retirement.retiring());
        // ...until the fence, proxy release and SDK destroy have completed.
        retirement.complete();
        assert!(!retirement.retiring());
    }
}

/// The generated frames the SDK reports for the Present that just returned:
/// only an accepted present with frame generation on and a successful
/// interpolation adds one. The base meter counts the title's frames itself.
fn generated_frames(presented: bool, status_code: i32, status: &PresentStatus) -> u32 {
    if presented
        && status_code == SUCCESS
        && status.frame_gen_result == SUCCESS
        && status.is_frame_gen_enabled != 0
    {
        status.frames_presented.saturating_sub(1).min(INTERPOLATED_FRAMES)
    } else {
        0
    }
}

#[cfg(test)]
#[test]
fn present_status_counts_generated_frames_only_when_the_sdk_reports_them() {
    let two = PresentStatus {
        frames_presented: 2,
        frame_gen_result: SUCCESS,
        is_frame_gen_enabled: 1,
    };
    // S_OK and two presented frames: one of them was generated.
    assert_eq!(generated_frames(true, SUCCESS, &two), 1);
    // A warmup present, an occluded or failed interpolation, frame
    // generation off, a refused Present, and a failed status call add none.
    assert_eq!(
        generated_frames(true, SUCCESS, &PresentStatus { frames_presented: 1, ..two }),
        0
    );
    assert_eq!(
        generated_frames(true, SUCCESS, &PresentStatus { frame_gen_result: -1, ..two }),
        0
    );
    assert_eq!(
        generated_frames(true, SUCCESS, &PresentStatus { is_frame_gen_enabled: 0, ..two }),
        0
    );
    assert_eq!(generated_frames(false, SUCCESS, &two), 0);
    assert_eq!(generated_frames(true, -2005270527, &two), 0);
    // One generated frame to each is the cap, however many are reported.
    assert_eq!(
        generated_frames(true, SUCCESS, &PresentStatus { frames_presented: 3, ..two }),
        1
    );
}

pub(crate) struct Presentation {
    api: &'static Api,
    fg: Handle,
    xell: std::sync::Arc<XellSession>,
    fence: ID3D12Fence,
    completion: Completion,
    retirement: Retirement,
    enabled: bool,
    ui_composition: bool,
    last_frame: Option<u64>,
    last_present: Option<Instant>,
    logged_presents: bool,
    logged_inputs: bool,
    last_diagnostic: Option<(&'static str, i32)>,
}

// SAFETY: the host presenter mutex owns and serializes the SDK handles.
unsafe impl Send for Presentation {}

/// Why the proxy is not presenting, and whether it may still own the window.
pub(crate) enum CreateFailure {
    /// Nothing of the proxy owns the window: present natively.
    Unavailable(String),
    /// Setup failed after the SDK may have taken the window. Its state must
    /// be retired (and its teardown retried) before a native chain replaces it.
    Retiring(Presentation, String),
}

impl std::fmt::Debug for CreateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(reason) => f.debug_tuple("Unavailable").field(reason).finish(),
            Self::Retiring(_, reason) => f.debug_tuple("Retiring").field(reason).finish(),
        }
    }
}

/// Whether another frame-generation tool already owns presentation. XeSS
/// never runs beside one, and never unloads or changes it.
fn external_presenter(external: bool, optiscaler: bool) -> bool {
    external || optiscaler
}

#[cfg(test)]
#[test]
fn xefg_rejects_other_latency_and_present_owners() {
    // An external injector or an installed OptiScaler (even with its own
    // generation off) prevents proxy creation; with none, XeSS may start.
    assert!(external_presenter(true, false));
    assert!(external_presenter(false, true));
    assert!(external_presenter(true, true));
    assert!(!external_presenter(false, false));
}

/// The swap-chain formats whose colour the proxy presents: SDR 8-bit and
/// HDR10's 10-bit (whose PQ colour space the host sets on the proxy too).
/// FP16/scRGB and other outputs present natively.
pub(crate) fn supported_format(format: DXGI_FORMAT) -> bool {
    matches!(
        format,
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R10G10B10A2_UNORM
    )
}

#[cfg(test)]
#[test]
fn xefg_starts_only_on_sdr_8bit_or_hdr10_swap_chains() {
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R10G10B10_XR_BIAS_A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    };
    assert!(supported_format(DXGI_FORMAT_R8G8B8A8_UNORM));
    assert!(supported_format(DXGI_FORMAT_B8G8R8A8_UNORM));
    assert!(supported_format(DXGI_FORMAT_R10G10B10A2_UNORM));
    for unsupported in [
        DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R10G10B10_XR_BIAS_A2_UNORM,
    ] {
        assert!(!supported_format(unsupported), "{unsupported:?}");
    }
}

impl Drop for Presentation {
    fn drop(&mut self) {
        // The host retires a live presenter explicitly. This also covers a context
        // dropped during setup, before a proxy reference is handed to the host.
        if self.shutdown(|| ()).is_none() {
            tracing::warn!("XeSS frame generation: keeping the unretired context and its queue until process exit");
            std::mem::forget((self.fence.clone(), self.xell.clone()));
        }
    }
}

impl Presentation {
    /// Binds the SDK's proxy to `hwnd`, after the adapter, external-tool and
    /// format checks that must fall back to native presentation.
    pub(crate) fn create(
        factory: &IDXGIFactory2,
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
        eligible: bool,
    ) -> Result<(IDXGISwapChain3, Self), CreateFailure> {
        let unavailable = |reason: String| {
            note_failure(reason.clone());
            INITIALIZATION_FAILED.store(true, Ordering::Release);
            tracing::warn!(reason, "XeSS frame generation: not presenting through its proxy");
            CreateFailure::Unavailable(reason)
        };
        if DISABLED.load(Ordering::Acquire) {
            return Err(CreateFailure::Unavailable(failure_reason()));
        }
        if !eligible {
            return Err(unavailable(
                "this adapter is not one XeSS Frame Generation supports".to_owned(),
            ));
        }
        // A tool that already owns frame generation is never combined with
        // this one, and is never unloaded or changed here.
        if external_presenter(crate::mfg::external_loaded(), crate::mfg::optiscaler().is_some()) {
            return Err(unavailable(
                "remove or disable the external frame-generation tool and restart".to_owned(),
            ));
        }
        if !supported_format(desc.Format) {
            return Err(unavailable(format!(
                "a swap chain of format {} is not one XeSS Frame Generation presents",
                desc.Format.0
            )));
        }
        let made = Self::create_proxy(factory, device, queue, hwnd, desc);
        if made.is_err() {
            // Never initialize a second time in this process: the runtime,
            // its context or the window state needs a restart.
            INITIALIZATION_FAILED.store(true, Ordering::Release);
            DISABLED.store(true, Ordering::Release);
        }
        made
    }

    fn create_proxy(
        factory: &IDXGIFactory2,
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
    ) -> Result<(IDXGISwapChain3, Self), CreateFailure> {
        let api = sdk().map_err(|error| {
            note_failure(error);
            tracing::warn!(%error, "XeSS frame generation: runtime unavailable; using native presentation");
            CreateFailure::Unavailable(error.to_owned())
        })?;
        // SAFETY: this fence is initialized on the same device as the XeSS queue.
        let fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.map_err(|error| {
            note_failure(error.to_string());
            tracing::warn!(%error, "XeSS frame generation: could not create a completion fence");
            CreateFailure::Unavailable(error.to_string())
        })?;
        let mut xell = null_mut();
        // SAFETY: live device; the SDK returns an owned XeLL context.
        let code = unsafe { (api.xell_create)(device.as_raw(), &mut xell) };
        if code < SUCCESS || xell.is_null() {
            let reason = format!("XeLL context creation failed ({code})");
            note_failure(reason.clone());
            tracing::warn!(
                code,
                "XeSS frame generation: XeLL context could not be created; using native presentation"
            );
            return Err(CreateFailure::Unavailable(reason));
        }
        let sleep = SleepParams {
            minimum_interval_us: 0,
            bits: 1,
        };
        let mut fg = null_mut();
        // SAFETY: the device and the XeLL context live through setup.
        let code = unsafe {
            let code = (api.xell_sleep_mode)(xell, &sleep);
            if code >= SUCCESS {
                (api.create)(device.as_raw(), &mut fg)
            } else {
                code
            }
        };
        if code < SUCCESS || fg.is_null() {
            let reason = format!("device or low latency initialization failed ({code})");
            note_failure(reason.clone());
            tracing::warn!(
                code,
                "XeSS frame generation: device or low latency initialization failed; using native presentation"
            );
            // SAFETY: owned by this function until transferred to Presentation.
            unsafe { (api.xell_destroy)(xell) };
            return Err(CreateFailure::Unavailable(reason));
        }
        let mut made = Self {
            api,
            fg,
            xell: std::sync::Arc::new(XellSession {
                api,
                xell,
                epoch: crate::reflex::next_xell_epoch(),
            }),
            fence,
            completion: Completion::default(),
            retirement: Retirement::default(),
            enabled: false,
            ui_composition: false,
            last_frame: None,
            last_present: None,
            logged_presents: false,
            logged_inputs: false,
            last_diagnostic: None,
        };
        let params = InitParams {
            application_swap_chain: null_mut(),
            init_flags: INIT_INVERTED_DEPTH,
            max_interpolated_frames: INTERPOLATED_FRAMES,
            creation_node_mask: 0,
            visible_node_mask: 0,
            temp_buffer_heap: null_mut(),
            buffer_heap_offset: 0,
            temp_texture_heap: null_mut(),
            texture_heap_offset: 0,
            pipeline_library: null_mut(),
            ui_mode: ui_mode(true),
        };
        let mut chain = null_mut();
        // SAFETY: the API is loaded and owns its proxy; inputs are live native objects.
        let code = unsafe {
            (api.set_logging)(fg, LOG_WARNING, log, null_mut());
            let code = (api.set_latency)(fg, xell);
            let code = if code >= SUCCESS {
                made.completion.work_added();
                (api.init_from_desc)(
                    fg,
                    hwnd,
                    desc,
                    null(),
                    queue.as_raw(),
                    factory.as_raw(),
                    &params,
                )
            } else {
                code
            };
            if code >= SUCCESS {
                (api.swap_chain_ptr)(fg, &IDXGISwapChain4::IID, &mut chain)
            } else {
                code
            }
        };
        if code < SUCCESS || chain.is_null() {
            if !chain.is_null() {
                // SAFETY: a non-null interface returned by the SDK is ours to release.
                drop(unsafe { IDXGISwapChain4::from_raw(chain) });
            }
            let reason = format!("proxy swap chain initialization failed ({code})");
            note_failure(reason.clone());
            tracing::warn!(
                code,
                "XeSS frame generation: proxy swap chain initialization failed; its state is kept until teardown"
            );
            // The SDK may already own the window: keep this context so the
            // host retires it before any native swap chain replaces it.
            return Err(CreateFailure::Retiring(made, reason));
        }
        // SAFETY: SDK returned an owned COM reference.
        let proxy = match unsafe { IDXGISwapChain4::from_raw(chain) }.cast() {
            Ok(proxy) => proxy,
            Err(error) => return Err(CreateFailure::Retiring(made, error.to_string())),
        };
        crate::reflex::publish_xell(made.xell.clone());
        // A recoverable refusal (an unsupported output, an ineligible
        // creation attempt) must not make a later successful proxy report
        // unavailable: ready wins once it is ready.
        INITIALIZATION_FAILED.store(false, Ordering::Release);
        READY.store(true, Ordering::Release);
        tracing::info!(
            max_multiplier = INTERPOLATED_FRAMES + 1,
            "XeSS frame generation: proxy swap chain initialized"
        );
        Ok((proxy, made))
    }

    fn enable(&mut self, on: bool) -> bool {
        if on == self.enabled {
            return true;
        }
        // SAFETY: initialized context under the presenter mutex.
        let code = unsafe { (self.api.set_enabled)(self.fg, u32::from(on)) };
        if code == SUCCESS {
            self.enabled = on;
        } else {
            self.diagnostic(if on { "enable" } else { "disable" }, code);
        }
        if !on {
            self.last_frame = None;
            GENERATED.store(0, Ordering::Relaxed);
        }
        code == SUCCESS
    }

    fn after_queue_completion<T>(&mut self, require_disable: bool, action: impl FnOnce() -> T) -> Option<T> {
        // A resize needs the SDK to have stopped interpolating; a terminal
        // retirement does not (teardown only needs no further enable/tag
        // calls and the submitted work to have run).
        if !self.enable(false) && require_disable {
            return None;
        }
        self.last_present = None;
        // The host serializes tagging, proxy Present, and this wait. Intel's sample
        // fences the initialization queue before proxy ResizeBuffers and before
        // releasing the proxy and destroying the context. On non-Intel GPUs the SDK
        // also schedules paced presents on its own queue. This fence covers the
        // application's resource-tagging lists and SDK work on the initialization queue.
        // The SDK owns the internal queue's resize and destruction work, with no
        // application fence for that queue. Release the proxy before destroying XeFG.
        // https://github.com/intel/xess/blob/v3.0.2/samples/basic_sample_frame_generation/basic_sample.cpp#L1391
        let fence = &self.fence;
        self.completion.after_wait(
            |value| {
                // Under the host's graphics queue lock: no concurrent
                // submission or Present races this signal.
                let signalled = crate::host::host_if_initialized()
                    .is_some_and(|host| host.signal_xefg_queue(fence, value));
                if !signalled {
                    tracing::debug!("XeSS frame generation: could not signal the completion fence");
                }
                signalled
            },
            |value| {
                // SAFETY: the fence is live and owned by this presenter.
                wait_for_fence(
                    value,
                    Instant::now() + Duration::from_millis(1000),
                    || unsafe { fence.GetCompletedValue() },
                )
            },
            action,
        )
    }

    pub(crate) fn resize<T>(&mut self, resize_proxy: impl FnOnce() -> T) -> Option<T> {
        let result = self.after_queue_completion(true, resize_proxy)?;
        // Resizing the proxy tags new buffers from the next frame on.
        self.completion.work_added();
        Some(result)
    }

    /// Whether the proxy was refused a disable (or a format it cannot
    /// present) and must be retired before a native chain replaces it.
    pub(crate) fn retiring(&self) -> bool {
        self.retirement.retiring()
    }

    pub(crate) fn shutdown(&mut self, release_proxy: impl FnOnce()) -> Option<()> {
        if self.fg.is_null() {
            return Some(());
        }
        // Stop every tag, marker and present id first: unpublishing makes
        // the frame clock present through, and the queue wait below covers
        // the tagging lists already sent.
        crate::reflex::unpublish_xell();
        self.after_queue_completion(false, release_proxy)?;
        // A cross-thread `xellSleep` may still hold a snapshot. Never destroy
        // the context under it: defer, keeping every owner alive.
        if !wait_exclusive(&self.xell, Duration::from_millis(1000)) {
            tracing::debug!("XeSS frame generation: a XeLL call is still outstanding; retirement deferred");
            return None;
        }
        // SAFETY: the queue wait is complete, the host has released its proxy, and
        // no XeLL call is outstanding; XeLL stays alive through successful XeFG destruction.
        let code = unsafe { (self.api.destroy)(self.fg) };
        if code != SUCCESS {
            tracing::debug!(code, "XeSS frame generation: the SDK did not destroy the context; its owners are kept");
            return None;
        }
        self.fg = null_mut();
        self.retirement.complete();
        READY.store(false, Ordering::Release);
        GENERATED.store(0, Ordering::Relaxed);
        // SAFETY: the XeFG context no longer uses this owned XeLL handle,
        // and this is the only snapshot left.
        unsafe { (self.api.xell_destroy)(self.xell.xell) };
        Some(())
    }

    /// Tags `frame`'s inputs onto `list` for the proxy present with `id`,
    /// the XeLL frame id the frame clock gave. Never fabricates simulation
    /// or submit markers: those stand at the tick and the submit thread's
    /// boundaries (`crate::reflex`); only the actual Present is bracketed
    /// here (`present_starting`, `presented`).
    pub(crate) fn before_present(
        &mut self,
        list: &windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList,
        frame: u64,
        id: u32,
        input: Option<Frame<'_>>,
    ) -> PresentGate {
        self.completion.work_added();
        if self.retirement.retiring() {
            return PresentGate::Retire;
        }
        let now = Instant::now();
        let interval = self
            .last_present
            .replace(now)
            .map(|last| now.duration_since(last));
        if let Some(input) = input {
            let frame_ms = interval.map_or(0.0, |elapsed| elapsed.as_secs_f32() * 1000.0);
            let tag = |kind, resource: &ID3D12Resource, size| ResourceData {
                kind,
                validity: RV_ONLY_NOW,
                base: [0, 0],
                size,
                resource: resource.as_raw(),
                incoming_state: D3D12_RESOURCE_STATE_COPY_SOURCE.0,
            };
            // RV_ONLY_NOW records a copy of the HUD-less texture on this list.
            let has_hudless = input.hudless.is_some_and(|(resource, size, _)| {
                // SAFETY: the caller transitioned and retained this texture for the list.
                let code = unsafe {
                    (self.api.tag_resource)(
                        self.fg,
                        list.as_raw(),
                        id,
                        &tag(RES_HUDLESS_COLOR, resource, size),
                    )
                };
                if code != SUCCESS {
                    self.diagnostic("HUD-less input", code);
                }
                code == SUCCESS
            });
            let ui_changed = update_ui_composition(&mut self.ui_composition, has_hudless, |on| {
                // SAFETY: the initialized SDK context is exclusively owned here.
                unsafe { (self.api.set_ui_composition)(self.fg, u32::from(on)) == SUCCESS }
            });
            let constants = FrameConstants {
                view: input.view,
                projection: input.projection,
                jitter: input.jitter,
                motion_scale: input.motion_scale,
                reset_history: u32::from(resets_history(
                    input.reset || ui_changed == Some(true),
                    self.last_frame,
                    frame,
                )),
                frame_render_time: frame_ms,
            };
            // SAFETY: both textures are in COPY_SOURCE state and the caller
            // holds a reference until this command list has executed.
            let code = unsafe {
                let mut code = (self.api.tag_resource)(
                    self.fg,
                    list.as_raw(),
                    id,
                    &tag(RES_DEPTH, input.depth, input.render),
                );
                if code >= SUCCESS {
                    code = (self.api.tag_resource)(
                        self.fg,
                        list.as_raw(),
                        id,
                        &tag(RES_MOTION_VECTOR, input.motion, input.render),
                    );
                }
                if code >= SUCCESS {
                    code = (self.api.tag_constants)(self.fg, id, &constants);
                }
                code
            };
            if code == SUCCESS && ui_changed.is_some() && self.enable(true) {
                if ui_changed == Some(true) {
                    let source = input.hudless.filter(|_| has_hudless).map(|(_, _, source)| source);
                    tracing::info!(
                        source = source.unwrap_or("composited back buffer"),
                        "XeSS frame generation: UI composition changed"
                    );
                }
                if !self.logged_inputs {
                    tracing::info!(render = ?input.render, "XeSS frame generation: frame inputs accepted");
                    self.logged_inputs = true;
                }
                self.last_frame = Some(frame);
            } else {
                if code != SUCCESS {
                    self.diagnostic("frame inputs", code);
                }
                if ui_changed.is_none() {
                    tracing::debug!(
                        "XeSS frame generation: UI composition toggle failed; retrying on the next frame"
                    );
                }
                return self.stop_generating();
            }
            PresentGate::Presenting
        } else {
            self.stop_generating()
        }
    }

    /// Stops interpolating. A refused disable means the next Present must
    /// not be made through the proxy: the proxy is retired first.
    fn stop_generating(&mut self) -> PresentGate {
        if self.enable(false) {
            PresentGate::Presenting
        } else {
            self.retirement.refuse();
            refuse_for_run("the XeSS runtime refused to disable frame generation");
            PresentGate::Retire
        }
    }

    fn diagnostic(&mut self, operation: &'static str, code: i32) {
        if self.last_diagnostic.is_none() {
            tracing::warn!(operation, code, "XeSS frame generation: SDK returned a non-success result");
            self.last_diagnostic = Some((operation, code));
        }
    }

    /// Names this frame to `xefgSwapChainSetPresentId` before the list is
    /// recorded, so a refused id can still retake the base frame.
    /// `PRESENT_START` is only emitted later (`present_starting`), after the
    /// id succeeded: a failed id never leaves an unmatched marker.
    pub(crate) fn name_present(&mut self, id: Option<u32>) -> PresentStart {
        let Some(id) = id else { return PresentStart::Present };
        if self.retirement.retiring() {
            return PresentStart::Retire;
        }
        // SAFETY: this context and the frame's id.
        let named = unsafe { (self.api.set_present_id)(self.fg, id) == SUCCESS };
        if named {
            return PresentStart::Present;
        }
        self.diagnostic("present id", -1);
        GENERATED.store(0, Ordering::Relaxed);
        match self.stop_generating() {
            PresentGate::Presenting => PresentStart::RetakeBase,
            PresentGate::Retire => PresentStart::Retire,
        }
    }

    /// `PRESENT_START`, immediately before the actual proxy Present. The
    /// frame was named already; a marker failure is recorded but does not
    /// cancel a named Present.
    pub(crate) fn present_starting(&mut self, id: Option<u32>) {
        let Some(id) = id else { return };
        if self.retirement.retiring() {
            return;
        }
        // SAFETY: this context and the frame's id; the next call is Present.
        if !self.xell.marker(id, XELL_PRESENT_START) {
            self.diagnostic("present start", -1);
        }
    }

    pub(crate) fn presented(&mut self, success: bool, id: Option<u32>) -> u32 {
        let mut status = PresentStatus::default();
        // SAFETY: the present attempt for this ID has returned.
        let code = unsafe {
            if let Some(id) = id {
                self.xell.marker(id, XELL_PRESENT_END);
            }
            (self.api.last_status)(self.fg, &mut status)
        };
        let generated = generated_frames(success, code, &status);
        GENERATED.store(generated, Ordering::Relaxed);
        if self.enabled && code == SUCCESS && status.frame_gen_result < SUCCESS {
            self.diagnostic("interpolation", status.frame_gen_result);
            self.enable(false);
        } else if self.enabled && code != SUCCESS {
            self.diagnostic("present status", code);
        }
        if generated > 0 && !self.logged_presents {
            tracing::info!(
                frames_presented = status.frames_presented,
                requested_multiplier = INTERPOLATED_FRAMES + 1,
                "XeSS frame generation: SDK reported presented frames"
            );
            self.logged_presents = true;
        }
        generated
    }
}
