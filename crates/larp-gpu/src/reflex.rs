//! Reflex (NVIDIA's low latency mode): the driver holds the title's update
//! thread at the start of a game tick until the card can take the frame that
//! tick makes, so the frame's input is read as late as it can be and no
//! frame waits in the queue behind another.
//!
//! The driver needs two things from an application: a call in which it may
//! sleep, just before a frame's simulation reads its input, and markers that
//! say where a frame's simulation, its submission and its present begin and
//! end, each with the frame's number. The title has neither (a console has
//! no such driver), so the layer gives both from what it knows of the
//! title's frame:
//!
//! - The sleep and the simulation's markers stand around the title's
//!   in-game tick (`larp_game::hooks::Hooks::ingame_tick`), on its update
//!   thread: the tick runs the job graph that reads the pads, updates the
//!   game, then waits for the render thread and builds the frame's draws.
//! - The submission begins where the title's submit thread begins a frame
//!   (the origin event, [`crate::frame`]) and ends at its present; the
//!   present's markers stand around the layer's present of it. With frame
//!   generation that is where the frame is handed over: the driver puts the
//!   number on the swap chain's next present, whichever picture that shows.
//!
//! A frame's number is given at its tick and has to stand on its present,
//! which another thread makes a tick or two later. It goes there with the
//! frame, by the three places where the title hands a frame on:
//!
//! - The update thread flips the frame heaps once in the tick, when the
//!   render thread has finished the frame before and before it is let into
//!   this one ([`frame_built`]): the tick's number waits there for the
//!   render thread. A number still waiting from an earlier flip is of a
//!   frame the render thread never began.
//! - The render thread begins a frame by posting its token item to the
//!   submit thread ([`frame_posted`], `Hooks::post_frame_token`): the
//!   number joins a queue in the items' order, or with no number waiting
//!   (a frame no tick built: the loading screen) a new one does.
//! - The submit thread runs that item as the origin event and takes the
//!   queue's oldest number; the present that follows carries it.
//!
//! A tick that builds no frame (a change of the game's state) marks a
//! simulation whose number no present takes.
//!
//! The calls are NVAPI's (`nvapi64.dll`): the driver's own on Windows, and
//! under Proton dxvk-nvapi's, which hands them to vkd3d-proton's low latency
//! device (`VK_NV_low_latency2`). dxvk-nvapi numbers the frames anew in the
//! order it first sees each; vkd3d-proton takes the number 0 as none,
//! expects the presents' numbers to rise, and gives each submission the
//! lowest number of a simulation start above the last present's end. Numbers
//! from one counter, first marked at their ticks and presented in the ticks'
//! order, meet all of it; where frames of ticks and frames of none mix (into
//! and out of the loading screen) a present can come out of order, and
//! vkd3d-proton then leaves it without a number.
//!
//! With explicit XeSS Frame Generation (`crate::dlssfg::xefg_requested`) the
//! same frame clock drives the SDK's XeLL instead: one `xellSleep` per tick,
//! the same frame numbers on the simulation, submit and present markers, and
//! that number as `xefgSwapChainSetPresentId`. NVAPI and Streamline are not
//! called then. The token (`XellFrame`) travels with the frame so only the
//! inputs of the frame being presented are tagged.
//!
//! The mode is asked for ([`set`]: off, on, or on with boost, which also
//! holds the card at its highest clock whatever the load) by the layer's
//! settings, at the start and from its menu while the title runs. What is
//! asked for is given to the driver by the title's thread that next comes
//! to a tick, an origin event or a present, so NVAPI is first called where
//! the host device is sure to be there, and is not loaded at all while the
//! mode stays off.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use crate::xefg::XellSession;

use windows::core::Interface;

/// NVAPI's functions, by their numbers for `nvapi_QueryInterface`.
const INITIALIZE: u32 = 0x0150_E828;
const SET_SLEEP_MODE: u32 = 0xAC1C_A9E0;
const SLEEP: u32 = 0x852C_D1D2;
const SET_LATENCY_MARKER: u32 = 0xD998_4C05;

/// `NV_SET_SLEEP_MODE_PARAMS_V1`.
#[repr(C)]
struct SleepMode {
    version: u32,
    low_latency: u8,
    boost: u8,
    /// The shortest frame the driver's sleep allows, 0 for no limit.
    minimum_interval_us: u32,
    use_markers: u8,
    use_min_queue_time: u8,
    reserved: [u8; 30],
}

/// `NV_LATENCY_MARKER_PARAMS_V1`.
#[repr(C)]
struct Marker {
    version: u32,
    frame: u64,
    kind: u32,
    reserved0: u64,
    reserved: [u8; 56],
}

const _: () = assert!(size_of::<SleepMode>() == 44 && size_of::<Marker>() == 88);

/// A structure's version word: its size, and version 1 above it.
const fn version<T>() -> u32 {
    size_of::<T>() as u32 | 1 << 16
}

/// `NV_LATENCY_MARKER_TYPE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Kind {
    SimulationStart = 0,
    SimulationEnd = 1,
    SubmitStart = 2,
    SubmitEnd = 3,
    PresentStart = 4,
    PresentEnd = 5,
}

struct Api {
    /// Through Streamline (`crate::slfg`, whose frame generation needs its
    /// Reflex): the NVAPI fields are not used.
    streamline: bool,
    /// The host device (it lives as long as the process), as NVAPI takes it.
    device: usize,
    set_sleep_mode: unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32,
    sleep: unsafe extern "C" fn(*mut c_void) -> i32,
    marker: unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32,
}

/// What the driver's low latency mode is asked to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Mode {
    Off = 0,
    On = 1,
    /// On, and the card held at its highest clock.
    Boost = 2,
}

/// NVAPI's calls, or why there are none; looked for when the mode is first
/// asked to be on.
static API: OnceLock<Result<Api, String>> = OnceLock::new();
/// The mode asked for, the one last given to the driver (`NONE` before the
/// first), and whether the driver has the mode on.
static WANTED: AtomicU8 = AtomicU8::new(Mode::On as u8);
static GIVEN: AtomicU8 = AtomicU8::new(NONE);
static ACTIVE: AtomicBool = AtomicBool::new(false);
const NONE: u8 = u8::MAX;

/// Asks for `mode`, from any thread at any time.
pub fn set(mode: Mode) {
    WANTED.store(mode as u8, Relaxed);
}

/// For the settings menu: how the mode stands now.
pub fn status() -> String {
    let wanted = wanted_now();
    if GIVEN.load(Relaxed) != wanted {
        return larp_core::i18n::text("status.reflex_next_frame").to_owned();
    }
    match API.get() {
        Some(Err(why)) if wanted != Mode::Off as u8 => larp_core::i18n::format("status.not_there", &[why]),
        _ if wanted != Mode::Off as u8 && !ACTIVE.load(Relaxed) => {
            larp_core::i18n::text("status.reflex_refused").to_owned()
        }
        _ => String::new(),
    }
}

/// The calls while the mode is on. A change of what is asked for is given
/// to the driver first.
/// The mode asked for; at least on while Streamline generates frames,
/// which needs Reflex.
fn wanted_now() -> u8 {
    let wanted = WANTED.load(Relaxed);
    if wanted == Mode::Off as u8 && crate::slfg::live() && crate::dlssfg::streamline_requested_count() != 0 { Mode::On as u8 } else { wanted }
}

fn api() -> Option<&'static Api> {
    let wanted = wanted_now();
    if GIVEN.load(Relaxed) != wanted {
        give(wanted);
    }
    if ACTIVE.load(Relaxed) { API.get()?.as_ref().ok() } else { None }
}

/// Gives the mode asked for to the driver: one thread at a time.
#[cold]
fn give(wanted: u8) {
    static GIVING: Mutex<()> = Mutex::new(());
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    if GIVEN.load(Relaxed) == wanted {
        return;
    }
    let on = wanted != Mode::Off as u8;
    // Off with NVAPI never loaded: nothing to tell the driver.
    let api = if on { Some(API.get_or_init(load)) } else { API.get() };
    let active = match api {
        None => false,
        Some(Err(why)) => {
            if on {
                tracing::info!("Reflex: not available: {why}");
            }
            false
        }
        Some(Ok(api)) => {
            let boost = wanted == Mode::Boost as u8;
            let mut mode = SleepMode {
                version: version::<SleepMode>(),
                low_latency: u8::from(on),
                boost: u8::from(boost),
                minimum_interval_us: 0,
                use_markers: 1,
                use_min_queue_time: 0,
                reserved: [0; 30],
            };
            // SAFETY: the host device and a structure of the version it
            // names. The mode is the device's: a swap chain made later
            // takes it.
            let status = if api.streamline {
                crate::slfg::reflex_set(u32::from(on) + u32::from(boost))
            } else {
                unsafe { (api.set_sleep_mode)(api.device as *mut c_void, &mut mode) }
            };
            if status != 0 {
                tracing::warn!(status, "Reflex: NvAPI_D3D_SetSleepMode refused the low latency mode (status -3: the driver has none)");
                false
            } else if on {
                tracing::info!(
                    boost,
                    "Reflex: low latency mode on; the update thread sleeps before each game tick for as long as the driver says"
                );
                true
            } else {
                tracing::info!("Reflex: low latency mode off");
                false
            }
        }
    };
    ACTIVE.store(active, Relaxed);
    GIVEN.store(wanted, Relaxed);
}

fn load() -> Result<Api, String> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let host = crate::host::host().ok_or("no host device")?;
    if crate::slfg::reflex_ready() {
        unsafe extern "C" fn unused_mode(_: *mut c_void, _: *mut SleepMode) -> i32 {
            -1
        }
        unsafe extern "C" fn unused_sleep(_: *mut c_void) -> i32 {
            -1
        }
        unsafe extern "C" fn unused_marker(_: *mut c_void, _: *mut Marker) -> i32 {
            -1
        }
        tracing::info!("Reflex: through Streamline (its frame generation needs Streamline's Reflex and PCL markers)");
        return Ok(Api { streamline: true, device: 0, set_sleep_mode: unused_mode, sleep: unused_sleep, marker: unused_marker });
    }
    let name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
    // SAFETY: a terminated name.
    let module = unsafe { LoadLibraryW(name.as_ptr()) };
    if module.is_null() {
        return Err("no nvapi64.dll: the card's driver is not NVIDIA's".into());
    }
    // SAFETY: a loaded module and a terminated name.
    let query = unsafe { GetProcAddress(module, c"nvapi_QueryInterface".as_ptr().cast()) }
        .ok_or("nvapi64.dll has no nvapi_QueryInterface")?;
    // SAFETY: NVAPI's one export, which takes a function's number and
    // returns the function or null.
    let query: unsafe extern "C" fn(u32) -> *mut c_void = unsafe { std::mem::transmute(query) };
    let find = |id: u32, name: &str| {
        // SAFETY: as above.
        let f = unsafe { query(id) };
        if f.is_null() { Err(format!("NVAPI has no {name}")) } else { Ok(f) }
    };
    // SAFETY: each is NVAPI's function of that number, with its signature
    // from NVAPI's header.
    let (initialize, set_sleep_mode, sleep, marker) = unsafe {
        (
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(find(INITIALIZE, "NvAPI_Initialize")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32>(find(
                SET_SLEEP_MODE,
                "NvAPI_D3D_SetSleepMode",
            )?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> i32>(find(SLEEP, "NvAPI_D3D_Sleep")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32>(find(
                SET_LATENCY_MARKER,
                "NvAPI_D3D_SetLatencyMarker",
            )?),
        )
    };
    // SAFETY: NVAPI's initialisation, which takes nothing.
    let status = unsafe { initialize() };
    if status != 0 {
        return Err(format!("NvAPI_Initialize: status {status}"));
    }
    Ok(Api { streamline: false, device: host.device.as_raw() as usize, set_sleep_mode, sleep, marker })
}

/// The counter the frames' numbers come from (the first is 1).
static LAST: AtomicU64 = AtomicU64::new(0);

fn number() -> u64 {
    LAST.fetch_add(1, Relaxed) + 1
}

/// The frame of the tick being run (only the update thread ticks), and the
/// last one whose heaps flipped.
static TICK: AtomicU64 = AtomicU64::new(0);
static FLIPPED: AtomicU64 = AtomicU64::new(0);

// Keep the non-XeSS path's atomic handoff. XeLL publishes the complete
// frame so a later tick cannot change the built frame's eligibility.
static REFLEX_BUILT: AtomicU64 = AtomicU64::new(0);
static BUILT: Mutex<Option<Frame>> = Mutex::new(None);

/// A frame's number, whether a tick gave it, and whether XeLL may time it:
/// the tick's sleep and its submit-start marker both succeeded.
#[derive(Clone, Copy, Default)]
struct Frame {
    number: u64,
    ticked: bool,
    xell: bool,
    /// The epoch of the session whose `xellSleep` timed this tick, 0 for
    /// none. A token from a replaced session never matches.
    xell_epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameEvent {
    Sleep(u32),
    Marker(u32, Kind),
}

impl Frame {
    fn tick(number: u64) -> Self {
        Self { number, ticked: true, ..Self::default() }
    }

    fn begin_xell(number: u64, epoch: u64, mut effect: impl FnMut(FrameEvent) -> bool) -> Self {
        let mut frame = Self::tick(number);
        let id = number as u32;
        if id != 0 && effect(FrameEvent::Sleep(id)) && effect(FrameEvent::Marker(id, Kind::SimulationStart)) {
            frame.xell = true;
            frame.xell_epoch = epoch;
        }
        frame
    }

    fn end_xell(self, epoch: u64, effect: impl FnOnce(FrameEvent) -> bool) {
        if let Some(token) = xell_token(self, Some(epoch)) {
            token.mark(Kind::SimulationEnd, effect);
        }
    }
}

/// A XeLL frame token: the session that gave it and the frame's id. A token
/// from a replaced session (another `epoch`) never matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct XellFrame {
    epoch: u64,
    id: u32,
}

impl XellFrame {
    /// A token of `id` from the session of `epoch`.
    pub(crate) fn new(epoch: u64, id: u32) -> Self {
        Self { epoch, id }
    }

    /// The frame id, as passed to `xellSleep`, the markers and
    /// `xefgSwapChainSetPresentId`.
    pub(crate) fn id(self) -> u32 {
        self.id
    }

    pub(crate) fn epoch(self) -> u64 {
        self.epoch
    }

    pub(crate) fn mark(self, kind: Kind, effect: impl FnOnce(FrameEvent) -> bool) -> bool {
        effect(FrameEvent::Marker(self.id, kind))
    }

    pub(crate) fn submit_end(self, effect: impl FnOnce(FrameEvent) -> bool) {
        self.mark(Kind::SubmitEnd, effect);
    }
}

/// Bracket only an actual proxy Present, and only when the SDK took its id.
pub(crate) fn around_xell_present<T>(
    token: Option<XellFrame>,
    mut effect: impl FnMut(FrameEvent),
    present: impl FnOnce() -> T,
) -> T {
    if let Some(token) = token {
        effect(FrameEvent::Marker(token.id(), Kind::PresentStart));
    }
    let result = present();
    if let Some(token) = token {
        effect(FrameEvent::Marker(token.id(), Kind::PresentEnd));
    }
    result
}

/// The XeSS session's XeLL context, while one is published: a snapshot the
/// tick, submit and present threads share. Never held across a call that
/// takes the presenter lock.
static XELL: Mutex<Option<Arc<XellSession>>> = Mutex::new(None);
/// Bumped whenever a XeLL session is created (a replaced proxy's tokens are
/// stale from then on).
static XELL_EPOCH: AtomicU64 = AtomicU64::new(0);
thread_local! {
    // Only the update thread begins, builds and ends ticks.
    static XELL_TICK: std::cell::Cell<Frame> = std::cell::Cell::default();
}

/// The epoch a new XeLL session takes: never one an earlier session had.
pub(crate) fn next_xell_epoch() -> u64 {
    XELL_EPOCH.fetch_add(1, Relaxed) + 1
}

/// Publishes the session the frame clock calls, replacing any earlier one.
pub(crate) fn publish_xell(session: Arc<XellSession>) {
    *XELL.lock().unwrap_or_else(PoisonError::into_inner) = Some(session);
}

/// Stops timing through XeLL. Called before the context is destroyed; a
/// caller already inside a call keeps its own `Arc`.
pub(crate) fn unpublish_xell() {
    *XELL.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

fn xell_session() -> Option<Arc<XellSession>> {
    XELL.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Whether XeLL, not NVAPI or Streamline, times this process's frames.
fn xell_timing() -> bool {
    crate::dlssfg::xefg_requested()
}

/// The XeLL token of the frame the submit thread has in hand, for the frame
/// generation inputs it publishes. `None` when the frame was not given by a
/// tick whose sleep and submit-start marker succeeded, when no session is
/// published, or when the explicit selection is off.
pub(crate) fn xefg_submitting() -> Option<XellFrame> {
    if !xell_timing() {
        return None;
    }
    let frame = {
        let submitting = submitting();
        submitting.current?
    };
    xell_token(frame, xell_epoch())
}

fn xell_epoch() -> Option<u64> {
    XELL.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|session| session.epoch())
}

/// Consume the submit token before the first check that might skip a present.
pub(crate) fn take_xefg_present() -> Option<XellFrame> {
    if !xell_timing() {
        return None;
    }
    let epoch = xell_epoch();
    submitting().take_xell(epoch)
}

fn discard_present(state: &Mutex<Submitting>, discard_inputs: impl FnOnce()) {
    state.lock().unwrap_or_else(PoisonError::into_inner).current = None;
    // Don't nest locks: publishing inputs reads the current submit token.
    discard_inputs();
}

pub(crate) fn present_skipped() {
    if xell_timing() {
        discard_present(submit_state(), crate::dlssfg::discard_xefg_inputs);
    }
}

/// The token a frame gives, only while the session that slept it is still
/// the published one. `epoch` is the published session's epoch: a frame
/// straddling a proxy replacement gives none.
fn xell_token(frame: Frame, epoch: Option<u64>) -> Option<XellFrame> {
    if !frame.xell || !frame.ticked || frame.number == 0 || frame.xell_epoch == 0 {
        return None;
    }
    if epoch != Some(frame.xell_epoch) {
        return None;
    }
    let id = frame.number as u32;
    (id != 0).then_some(XellFrame::new(frame.xell_epoch, id))
}

/// Frames whose token item the render thread has posted and the submit
/// thread has not run, oldest first, and the frame the submit thread is in.
#[derive(Default)]
struct Submitting {
    posted: VecDeque<Frame>,
    current: Option<Frame>,
}

impl Submitting {
    fn post(&mut self, frame: Frame) {
        self.posted.push_back(frame);
        if self.posted.len() > POSTED {
            self.posted.pop_front();
            NOT_RUN.fetch_add(1, Relaxed);
        }
    }

    fn begin_xell(&mut self, epoch: Option<u64>, effect: impl FnOnce(FrameEvent) -> bool) {
        self.current = self.posted.pop_front().map(|mut frame| {
            frame.xell = xell_token(frame, epoch).is_some_and(|token| token.mark(Kind::SubmitStart, effect));
            frame
        });
    }

    fn take_xell(&mut self, epoch: Option<u64>) -> Option<XellFrame> {
        xell_token(self.current.take()?, epoch)
    }
}

/// The render thread ends a frame only when the submit thread has made the
/// present before last (one present is in flight), so more posted frames
/// than this are of items that did not come to the origin event.
const POSTED: usize = 4;

fn submit_state() -> &'static Mutex<Submitting> {
    static SUBMITTING: Mutex<Submitting> = Mutex::new(Submitting { posted: VecDeque::new(), current: None });
    &SUBMITTING
}

fn submitting() -> std::sync::MutexGuard<'static, Submitting> {
    submit_state().lock().unwrap_or_else(PoisonError::into_inner)
}

/// Since the last line: sleeps, their microseconds and the longest; presents
/// that carried a tick's number and those that carried their own; built
/// frames the render thread did not begin and posted ones the submit thread
/// did not; calls NVAPI refused.
static SLEEPS: AtomicU64 = AtomicU64::new(0);
static SLEPT_US: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
static OF_A_TICK: AtomicU64 = AtomicU64::new(0);
static OF_THEIR_OWN: AtomicU64 = AtomicU64::new(0);
static NOT_BEGUN: AtomicU64 = AtomicU64::new(0);
static NOT_RUN: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

fn mark(api: &Api, frame: u64, kind: Kind) {
    if api.streamline {
        if crate::slfg::pcl_marker(frame, kind as u32) != 0 {
            REFUSED.fetch_add(1, Relaxed);
        }
        return;
    }
    let mut marker = Marker { version: version::<Marker>(), frame, kind: kind as u32, reserved0: 0, reserved: [0; 56] };
    // SAFETY: the host device and a structure of the version it names.
    if unsafe { (api.marker)(api.device as *mut c_void, &mut marker) } != 0 {
        REFUSED.fetch_add(1, Relaxed);
    }
}

fn parse_sleep_enabled(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Whether [`tick_begin`] invokes the driver's pre-tick sleep (`LARP_REFLEX_SLEEP`,
/// default `1`). Setting `LARP_REFLEX_SLEEP=0` keeps Reflex initialized and all
/// Streamline PCL frame markers active (required by DLSS Frame Generation) while
/// allowing one queued frame ahead so copy-queue work can overlap with graphics
/// work instead of waiting behind the pre-tick sleep.
fn sleep_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_sleep_enabled(std::env::var("LARP_REFLEX_SLEEP").ok().as_deref());
        if !on {
            tracing::info!(
                "Reflex: pre-tick CPU sleep disabled (LARP_REFLEX_SLEEP=0); Streamline Reflex & PCL markers remain active for frame generation"
            );
        }
        on
    })
}

/// The title's update thread is about to run a game tick: the driver's
/// sleep, then the simulation of a new frame begins.
pub fn tick_begin() {
    if xell_timing() {
        // XeLL owns the frame clock: one sleep here, before the tick reads
        // its input, and no NVAPI or Streamline call at all.
        let number = number();
        let frame = if let Some(session) = xell_session() {
            Frame::begin_xell(number, session.epoch(), |event| {
                if let FrameEvent::Sleep(_) = event {
                    let _zone = larp_tracy::zone!("XeLL: the sleep before the game tick");
                    let before = Instant::now();
                    let ok = session.event(event);
                    slept(before.elapsed().as_micros() as u64);
                    if !ok {
                        REFUSED.fetch_add(1, Relaxed);
                    }
                    ok
                } else {
                    session.event(event)
                }
            })
        } else {
            Frame::tick(number)
        };
        XELL_TICK.set(frame);
        return;
    }
    let Some(api) = api() else { return };
    let frame = number();
    if sleep_enabled() {
        let _zone = larp_tracy::zone!("Reflex: the driver's sleep before the game tick");
        let before = Instant::now();
        let refused = if api.streamline {
            crate::slfg::reflex_sleep(frame) != 0
        } else {
            // SAFETY: the host device.
            unsafe { (api.sleep)(api.device as *mut c_void) != 0 }
        };
        if refused {
            REFUSED.fetch_add(1, Relaxed);
        }
        slept(before.elapsed().as_micros() as u64);
    }
    TICK.store(frame, Relaxed);
    mark(api, frame, Kind::SimulationStart);
}

/// Counts a sleep before a game tick of `us` microseconds, for [`line`].
fn slept(us: u64) {
    SLEEPS.fetch_add(1, Relaxed);
    SLEPT_US.fetch_add(us, Relaxed);
    LONGEST_US.fetch_max(us, Relaxed);
}

/// The game tick [`tick_begin`] opened has returned.
pub fn tick_end() {
    if xell_timing() {
        let frame = XELL_TICK.take();
        if frame.xell && let Some(session) = xell_session() {
            frame.end_xell(session.epoch(), |event| session.event(event));
        }
        return;
    }
    let frame = TICK.swap(0, Relaxed);
    if frame == 0 {
        return;
    }
    if let Some(api) = api() {
        mark(api, frame, Kind::SimulationEnd);
    }
}

/// The update thread flips the frame heaps: the tick it is in has a frame
/// for the render thread. Outside a tick (the title's start and end) and at
/// a tick's second flip, nothing.
pub fn frame_built() {
    if xell_timing() {
        let tick = XELL_TICK.get();
        if tick.number != 0 && FLIPPED.swap(tick.number, Relaxed) != tick.number
            && publish_built(&BUILT, tick)
        {
            NOT_BEGUN.fetch_add(1, Relaxed);
        }
        return;
    }
    let frame = TICK.load(Relaxed);
    if frame != 0 && FLIPPED.swap(frame, Relaxed) != frame && REFLEX_BUILT.swap(frame, Relaxed) != 0 {
        NOT_BEGUN.fetch_add(1, Relaxed);
    }
}

fn publish_built(built: &Mutex<Option<Frame>>, tick: Frame) -> bool {
    built.lock().unwrap_or_else(PoisonError::into_inner).replace(tick).is_some()
}

fn take_built(built: &Mutex<Option<Frame>>) -> Option<Frame> {
    built.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// The render thread posts a frame's token item, with the token the frame's
/// record has: 0 for a new frame, whose item the submit thread runs as the
/// origin event. A record that has its token is shown again with no origin
/// event; its present takes a number of its own.
pub fn frame_posted(token: u64) {
    let xell = xell_timing();
    let built = if xell {
        take_built(&BUILT)
    } else {
        let built = REFLEX_BUILT.swap(0, Relaxed);
        (built != 0).then(|| Frame::tick(built))
    };
    if token != 0 {
        NOT_BEGUN.fetch_add(u64::from(built.is_some()), Relaxed);
        return;
    }
    if xell || ACTIVE.load(Relaxed) {
        let frame = built.unwrap_or_else(|| Frame { number: number(), ..Frame::default() });
        submitting().post(frame);
    }
}

/// The title's submit thread begins a frame at the origin event: the oldest
/// posted one, or with none posted one of its own.
pub(crate) fn submit_begin() {
    if xell_timing() {
        let session = xell_session();
        let epoch = session.as_ref().map(|session| session.epoch());
        submitting().begin_xell(epoch, |event| {
            let ok = session.as_ref().is_some_and(|session| session.event(event));
            if !ok {
                REFUSED.fetch_add(1, Relaxed);
            }
            ok
        });
        return;
    }
    let Some(api) = api() else { return };
    let frame = {
        let mut submitting = submitting();
        let frame = submitting.posted.pop_front().unwrap_or_else(|| Frame { number: number(), ..Frame::default() });
        submitting.current = Some(frame);
        frame.number
    };
    mark(api, frame, Kind::SubmitStart);
}

/// The title presents: the frame its submission ends with, for
/// [`present_end`]; 0 without the mode. XeLL uses the token taken earlier by
/// [`take_xefg_present`] and marks the real proxy Present inside the host.
pub(crate) fn present_begin() -> u64 {
    if xell_timing() {
        return 0;
    }
    let Some(api) = api() else { return 0 };
    let frame = submitting().current.take().unwrap_or_else(|| Frame { number: number(), ..Frame::default() });
    if frame.number == 0 {
        return 0;
    }
    if frame.ticked { &OF_A_TICK } else { &OF_THEIR_OWN }.fetch_add(1, Relaxed);
    mark(api, frame.number, Kind::SubmitEnd);
    mark(api, frame.number, Kind::PresentStart);
    PRESENTING.store(frame.number, Relaxed);
    frame.number
}

/// The number of the frame being presented (0: none, Reflex inactive), for
/// Streamline's tags of it (`crate::slfg`).
static PRESENTING: AtomicU64 = AtomicU64::new(0);

pub(crate) fn presenting() -> u64 {
    if ACTIVE.load(Relaxed) { PRESENTING.load(Relaxed) } else { 0 }
}

/// The present [`present_begin`] opened has been made. With XeLL the proxy
/// brackets its own Present (`crate::xefg::Presentation::presented`), so
/// nothing is marked here.
pub(crate) fn present_end(frame: u64) {
    if frame == 0 || xell_timing() {
        return;
    }
    if let Some(api) = api() {
        mark(api, frame, Kind::PresentEnd);
    }
}

/// The log's lines of what was counted since the last, while the mode is
/// on, right after the frame line (`crate::host`'s meter): the sleeps for a
/// release build too, indented as that line's continuation, where there
/// were any (none with `LARP_REFLEX_SLEEP=0` or without a game tick).
pub(crate) fn line() {
    // Taken while the mode is off too: sleeps from before it went off are
    // not of the time since the last line once it is on again.
    let sleeps = SLEEPS.swap(0, Relaxed);
    let slept = SLEPT_US.swap(0, Relaxed);
    let longest = LONGEST_US.swap(0, Relaxed);
    if !ACTIVE.load(Relaxed) {
        return;
    }
    if sleeps != 0 {
        tracing::info!(
            "  Reflex: {} sleeps before a game tick since the last line, {:.1} ms on average, the longest {:.1} ms",
            sleeps,
            slept as f64 / 1e3 / sleeps as f64,
            longest as f64 / 1e3,
        );
    }
    tracing::debug!(
        "Reflex since the last line: {} sleeps before a game tick, {:.1} ms on average, the longest {:.1} ms; presents with a tick's frame number {} and with one of their own {}; built frames the render thread did not begin {} and posted ones the submit thread did not {}; calls refused {}",
        sleeps,
        slept as f64 / 1e3 / sleeps.max(1) as f64,
        longest as f64 / 1e3,
        OF_A_TICK.swap(0, Relaxed),
        OF_THEIR_OWN.swap(0, Relaxed),
        NOT_BEGUN.swap(0, Relaxed),
        NOT_RUN.swap(0, Relaxed),
        REFUSED.swap(0, Relaxed),
    );
}

/// For tests of [`line`] through the frame meter (`crate::host`'s
/// `meter_tests`, under their lock: the mode and the counts are
/// process-wide).
#[cfg(test)]
pub(crate) mod testing {
    use super::{ACTIVE, LONGEST_US, Relaxed, SLEEPS, SLEPT_US};

    /// The mode on, as if the driver had taken it, until dropped; then off
    /// with no sleeps counted.
    pub(crate) struct On;

    impl On {
        pub(crate) fn new() -> Self {
            ACTIVE.store(true, Relaxed);
            On
        }
    }

    impl Drop for On {
        fn drop(&mut self) {
            ACTIVE.store(false, Relaxed);
            for count in [&SLEEPS, &SLEPT_US, &LONGEST_US] {
                count.store(0, Relaxed);
            }
        }
    }

    /// A sleep before a game tick of `us` microseconds, counted as
    /// `tick_begin` counts the driver's.
    pub(crate) fn slept(us: u64) {
        super::slept(us);
    }
}

#[cfg(test)]
mod tests {
    use super::{Frame, Kind, XellFrame, parse_sleep_enabled, xell_token};

    #[test]
    fn xell_frame_ids_flow_from_one_sleep_to_the_present() {
        use super::{FrameEvent, Submitting};
        use std::cell::RefCell;
        #[derive(Debug, PartialEq, Eq)]
        enum Event {
            Timing(FrameEvent),
            Present(u32),
        }
        let events = RefCell::new(Vec::new());
        let mut effect = |event| { events.borrow_mut().push(Event::Timing(event)); true };
        let tick = Frame::begin_xell(7, 11, &mut effect);
        let built = std::sync::Mutex::new(None);
        super::publish_built(&built, tick);
        tick.end_xell(11, &mut effect);
        // The next update tick is running by the time the render thread
        // posts the previous tick's frame.
        let _next_tick = Frame::begin_xell(8, 11, &mut effect);
        let mut submitting = Submitting::default();
        submitting.post(super::take_built(&built).unwrap());
        submitting.begin_xell(Some(11), &mut effect);
        let token = submitting.take_xell(Some(11)).expect("posted tick is still eligible");
        assert_eq!(token, XellFrame::new(11, 7));
        token.submit_end(&mut effect);
        super::around_xell_present(Some(token), |event| { effect(event); }, || {
            events.borrow_mut().push(Event::Present(token.id()));
        });
        use FrameEvent::{Marker, Sleep};
        use Kind::*;
        use Event::{Present, Timing};
        assert_eq!(events.into_inner(), [
            Timing(Sleep(7)), Timing(Marker(7, SimulationStart)), Timing(Marker(7, SimulationEnd)),
            Timing(Sleep(8)), Timing(Marker(8, SimulationStart)), Timing(Marker(7, SubmitStart)),
            Timing(Marker(7, SubmitEnd)), Timing(Marker(7, PresentStart)), Present(7), Timing(Marker(7, PresentEnd)),
        ]);
    }

    #[test]
    fn xell_only_starts_submission_for_an_eligible_tick() {
        use super::Submitting;
        let eligible = Frame { number: 7, ticked: true, xell: true, xell_epoch: 11 };
        for (frame, live) in [
            (Frame { ticked: false, ..eligible }, Some(11)),
            (Frame { xell: false, ..eligible }, Some(11)),
            (eligible, Some(12)),
            (eligible, None),
        ] {
            let mut submitting = Submitting::default();
            submitting.post(frame);
            submitting.begin_xell(live, |_| panic!("ineligible frames cannot call SubmitStart"));
            assert_eq!(submitting.take_xell(live), None);
        }
        let mut submitting = Submitting::default();
        submitting.post(eligible);
        submitting.begin_xell(Some(11), |_| false);
        assert_eq!(submitting.take_xell(Some(11)), None);
    }

    #[test]
    fn xell_skip_cannot_tag_on_a_repeated_present() {
        use super::{Submitting, discard_present};
        let state = std::sync::Mutex::new(Submitting::default());
        let frame = Frame::begin_xell(7, 11, |_| true);
        let mut published = Some(XellFrame::new(11, 7));
        {
            let mut submitting = state.lock().unwrap();
            submitting.post(frame);
            submitting.begin_xell(Some(11), |_| true);
            assert_eq!(submitting.take_xell(Some(11)), published);
            assert_eq!(submitting.take_xell(Some(11)), None);
            // Clear any current submit record as well as the published GPU inputs.
            submitting.post(frame);
            submitting.begin_xell(Some(11), |_| true);
        }
        discard_present(&state, || { published.take(); });
        assert_eq!(state.into_inner().unwrap().take_xell(Some(11)), None);
        assert_eq!(published, None);
    }

    #[test]
    fn a_frame_without_a_tick_sleep_or_with_a_replaced_session_is_not_timed() {
        // A loading/menu frame, a failed sleep and a missing session give no
        // token, so no inputs are stamped and the proxy presents through.
        let slept = Frame {
            number: 7,
            ticked: true,
            xell: true,
            xell_epoch: 1,
        };
        assert_eq!(
            xell_token(Frame { ticked: false, ..slept }, Some(1)),
            None
        );
        assert_eq!(
            xell_token(Frame { xell: false, ..slept }, Some(1)),
            None
        );
        assert_eq!(
            xell_token(Frame { number: 0, ..slept }, Some(1)),
            None
        );
        assert_eq!(xell_token(slept, None), None);
        // A frame whose sleep used epoch 1 but whose present sees epoch 2
        // (the proxy was replaced between them) is not timed: it must not
        // tag onto a session that never slept it.
        assert_eq!(xell_token(slept, Some(2)), None);
        let token = xell_token(slept, Some(1)).expect("same sleeping session");
        assert_eq!(token, XellFrame::new(1, 7));
        // In any case a token from one session never equals another's, even
        // for the same frame number.
        assert_ne!(XellFrame::new(1, 7), XellFrame::new(2, 7));
        assert_ne!(token.id(), 0);
    }

    #[test]
    fn reflex_sleep_defaults_on_and_honors_disable_values() {
        assert!(parse_sleep_enabled(None));
        assert!(parse_sleep_enabled(Some("")));
        assert!(parse_sleep_enabled(Some("1")));
        assert!(parse_sleep_enabled(Some("true")));
        assert!(!parse_sleep_enabled(Some("0")));
        assert!(!parse_sleep_enabled(Some("off")));
        assert!(!parse_sleep_enabled(Some("FALSE")));
        assert!(!parse_sleep_enabled(Some(" no ")));
    }
}
