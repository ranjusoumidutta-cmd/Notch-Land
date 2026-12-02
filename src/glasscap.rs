//! The live picture behind the glass, bent at the glass's rim: Windows' screen capture (the one screen recorders
//! use) of the main screen, without Notch-Land's own windows in it, all on the graphics card.
//!
//! How it stays smooth and light:
//! - Windows hands over a frame only when the screen changed; it is handled at once on Windows' own capture thread
//!   (no timer, nothing waits for the app's drawing), so a video behind the glass lags it by as little as it can.
//! - Only the area under each piece of glass is used, at a third of the screen's size, lightly blurred.
//! - The bend works like Apple's Liquid Glass: in a thin band at the rim the glass's rounded edge shows what lies
//!   just past it, squeezed tighter toward the very edge, with a faint rainbow where the colours split. It is one
//!   smooth displacement (no steps or lines), made once per shape, and fades into Windows' own blur toward the
//!   middle, which stays calm like Apple's.
//! - The capture runs only while bent glass is on screen and stops a second after the last piece goes.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::mem::ManuallyDrop;
use std::sync::Mutex;
use std::time::Instant;

use windows::core::{IInspectable, Interface, Result, BOOL};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, IDXGIDevice, IDXGIFactory2, IDXGISurface, IDXGISwapChain1, DXGI_CREATE_FACTORY_FLAGS,
    DXGI_PRESENT_DO_NOT_WAIT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::WinRT::Composition::ICompositorInterop;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GetWindowDisplayAffinity, GetWindowRect, IsWindowVisible, KillTimer, SetTimer,
    SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};
use windows::UI::Composition::{Compositor, ICompositionSurface};
use windows_numerics::Vector2;

/// The picture is this many times smaller than the screen (each way).
pub const DOWN: f32 = 2.0;
/// The light blur on the picture (in its small pixels), so it matches the soft glass and shows no stair-steps.
// (3.6 screen pixels, whatever the resolution)
const BLUR: f32 = 3.6 / DOWN;
/// The Siri orb is Apple's clear glass: hardly blurred at all, only bent.
#[allow(dead_code)]
const ORB_BLUR: f32 = 0.6;
/// The band at the rim that bends is at most this share of the piece's shorter side (its width is a setting).
const BAND_SHARE: f32 = 0.5;
/// Inside the glass the band is half as wide again (at most this share of the shorter side), so what moves toward
/// the edge has room to stretch out before it is gone.
const STRETCH_SHARE: f32 = 0.5;
/// How much farther blue reaches than red (green halfway), for the faint rainbow at the rim.
#[allow(dead_code)]
const SPLIT: f32 = 0.06;
/// How much stronger the rim bends than the settings' strength alone gives (the picture behind the glass is pulled
/// harder toward the edge).
const WARP_GAIN: f32 = 1.6;
/// How far the rim also turns the picture, as a share of the bend: along the top and the bottom the right half
/// turns to the right and the left half to the left, and down the sides the lower half turns down and the upper half
/// up; on every edge the turn thins out to nothing at its middle.
const WARP_SHEAR: f32 = 0.55;
/// How long the capture keeps running after the last bent glass went away (seconds).
const IDLE_S: f32 = 1.0;
/// How often the app checks whether the capture is still wanted (ms; a light check, not a frame).
const CHECK_MS: u32 = 250;

/// A bent piece of glass: its window, its shape in the window (x, y, w, h, corner radius; px) and strength.
struct Piece {
    hwnd: isize,
    shape: [f32; 6],
    /// How it bends: 0 the usual way (the "Apple's way" setting decides which), 2 like Apple's Control Center
    /// buttons (the top to the right, the bottom to the left, the sides inward).
    style: u8,
    maps: Option<Maps>,
    /// How far in it is (0 - 1): the refraction grows in with it (materialize).
    op: f32,
}

/// Made once for a shape (in small pixels): the picture under it with a margin, where each pixel takes its colour
/// from, and how much of the bent picture shows.
struct Maps {
    key: [i32; 6],
    /// When it was made (a resizing piece keeps its shape for a moment before it is made again).
    made: Instant,
    size: (f32, f32),
    crop: ID2D1Bitmap1,
    crop_img: ID2D1Image,
    /// How much the picture under it is blurred (its small pixels).
    blur: f32,
    /// How much richer its colours are made after the blur (1.3; 1.8 with the light blur).
    sat: f32,
    disp: ID2D1Image,
    mask: ID2D1Image,
    /// How much of the strong blur shows, top to bottom (all of it where the piece does not fade).
    grad: ID2D1Image,
    scale: f32,
}

struct Gpu {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    swapchain: IDXGISwapChain1,
    dc: ID2D1DeviceContext,
    blur: ID2D1Effect,
    /// The saturation boost after the blur (set for each piece).
    sat: ID2D1Effect,
    /// The results' blur fading down: a light blur of the same picture, and the strong blur faded by a top-to-bottom
    /// mask before it is laid over the light one (a piece that does not fade has a full mask: only the strong one).
    blur_light: ID2D1Effect,
    blur_fade: ID2D1Effect,
    /// One displacement per colour (red, green, blue), each reaching a little farther: the rainbow at the rim.
    bends: [ID2D1Effect; 3],
    fade: ID2D1Effect,
    /// Lighter mode's way through: the bent picture (all three bends, or the first alone) into the frost, and the frost's
    /// soft mask (full detail, or half), and which way is set up now.
    frosted: ID2D1Effect,
    fscale: ID2D1Effect,
    sum_img: ID2D1Image,
    bend0_img: ID2D1Image,
    frost_hi: ID2D1Image,
    frost_lo: ID2D1Image,
    lite: Cell<bool>,
    /// The frost where the screen behind has detail: the sharp picture against the blurred one (both ways), its
    /// brightness as a white mask (set for each piece: none for glass without the clear look).
    hp_a: ID2D1Effect,
    hp_b: ID2D1Effect,
    lum: ID2D1Effect,
    out: ID2D1Image,
    origin: (i32, i32),
    /// The live picture's buffer as Direct2D draws into it (made once: buffer 0 is always the one to draw into).
    target: ID2D1Bitmap1,
    /// The frame's picture as Direct2D reads it, with the buffer it wraps: Windows keeps handing over the same
    /// buffer (the pool holds one), so it is made once instead of every frame.
    shot: RefCell<Option<(usize, ID2D1Bitmap1)>>,
    /// The piece the effects were last set up for (its maps), so one piece on screen is not set up every frame.
    last: Cell<usize>,
    /// The picture of the screen without the widgets, for their own glass while they are in the picture; whether they
    /// are; and when they left it (the still picture is let go a moment later).
    still: RefCell<Option<ID2D1Bitmap1>>,
    widgets_in: Cell<bool>,
    out_at: Cell<Option<Instant>>,
}

#[derive(Default)]
struct Shared {
    gpu: Option<Gpu>,
    pieces: HashMap<(usize, usize), Piece>,
}

// The graphics objects are only used while the lock is held, on a device and a Direct2D factory made for use from
// more than one thread.
unsafe impl Send for Shared {}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    let mut g = SHARED.lock().unwrap_or_else(|p| p.into_inner());
    let s = g.get_or_insert_with(Shared::default);
    apply_pending(s);
    f(s)
}

thread_local! {
    static SURFACE: RefCell<Option<ICompositionSurface>> = const { RefCell::new(None) };
    static TIMER: Cell<usize> = const { Cell::new(0) };
    static UNUSED: Cell<Option<Instant>> = const { Cell::new(None) };
    static FAILED: Cell<bool> = const { Cell::new(false) };
    static ORIGIN: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    /// Each window with glass (by its root visual): its window.
    static ROOTS: RefCell<HashMap<usize, isize>> = RefCell::new(HashMap::new());
    /// The windows already left out of screen captures.
    static HIDDEN: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
}

/// Which way the rim bends: true = it shows what lies just past the edge, squeezed in (Apple's way); false = it
/// shows what is inside the glass, stretched out toward the edge (the "Glass edge: Apple's way" setting).
static OUTWARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The launcher's own blur (the "Launcher blur" setting, 0 - 1; 0 = Windows' blur): the live picture then covers
/// the whole of the launcher's glass, blurred this much by Notch-Land, so the rest of the system keeps its own blur.
static LAUNCHER_BLUR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// The window whose glass is looked at for how bright the screen behind it is (its biggest piece), and the answer:
/// 0 black to 1 white, below 0 while nothing has been looked at yet.
static PROBE_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static LUMA: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0xBF80_0000); // -1

/// Look at how bright the screen is behind this window's glass (the launcher asks for its results and card).
pub fn set_probe(hwnd: isize) {
    if PROBE_HWND.swap(hwnd, std::sync::atomic::Ordering::Relaxed) != hwnd {
        LUMA.store(0xBF80_0000, std::sync::atomic::Ordering::Relaxed);
    }
}

/// How bright the screen is behind the looked-at glass (0 black - 1 white), once it has been looked at.
pub fn behind_luma() -> Option<f32> {
    let v = f32::from_bits(LUMA.load(std::sync::atomic::Ordering::Relaxed));
    (v >= 0.0).then_some(v)
}

thread_local! {
    /// The tiny picture the brightness is read from (4 x 4: one to draw into, one the processor can read), for
    /// the drawing device it was made on, and when it was last read.
    static PROBE: RefCell<Option<(usize, ID2D1Bitmap1, ID2D1Bitmap1)>> = const { RefCell::new(None) };
    static PROBE_AT: Cell<Option<Instant>> = const { Cell::new(None) };
}
/// The "Glass rim width" setting: how wide the band at the rim that bends is (screen pixels), and the "Glass bend
/// depth" setting: how far past the rim the very edge looks, in bands, with the bend slider at its end.
static GLASS_BAND: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x41C0_0000); // 24
static GLASS_PULL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3F80_0000); // 1.0

/// Settings: how wide the glass's bending rim is (screen pixels) and how deep it bends.
pub fn set_glass_shape(band: f32, pull: f32) {
    let band = if band.is_finite() { band.clamp(8.0, 160.0) } else { 24.0 };
    let pull = if pull.is_finite() { pull.clamp(0.3, 4.0) } else { 1.0 };
    GLASS_BAND.store(band.to_bits(), std::sync::atomic::Ordering::Relaxed);
    GLASS_PULL.store(pull.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

fn glass_band() -> f32 {
    f32::from_bits(GLASS_BAND.load(std::sync::atomic::Ordering::Relaxed))
}

fn glass_pull() -> f32 {
    f32::from_bits(GLASS_PULL.load(std::sync::atomic::Ordering::Relaxed))
}

/// How much harder the Control Center's glass bends at its corners (0 as usual; more while its white rims are off, to
/// make up for them).
static CORNER_EXTRA: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Sets how much harder the Control Center's glass bends at its corners (the shapes are made again when it changes).
pub fn set_corner_extra(v: f32) {
    let v = if v.is_finite() { v.clamp(0.0, 3.0) } else { 0.0 };
    CORNER_EXTRA.store(v.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

fn corner_extra() -> f32 {
    f32::from_bits(CORNER_EXTRA.load(std::sync::atomic::Ordering::Relaxed))
}

/// The live glass bends the way real glass does: how far a ray is shifted at each depth of the rim (Snell's law, the
/// table from the Glass settings), and a counter that moves when it changes (the shapes are made again).
static SNELL: Mutex<Option<[f32; 65]>> = Mutex::new(None);
static SNELL_GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Settings -> Glass: the glass's index of refraction, its edge thickness and roundness (Snell's law).
pub fn set_snell(ior: f32, thick: f32, round: f32) {
    let ok = |v: f32, lo: f32, hi: f32, d: f32| if v.is_finite() { v.clamp(lo, hi) } else { d };
    let lut = crate::refract::snell_lut(ok(ior, 1.05, 2.4, 1.5), ok(thick, 0.3, 4.0, 1.0), ok(round, 2.0, 6.0, 2.0));
    let mut g = SNELL.lock().unwrap_or_else(|p| p.into_inner());
    if g.as_ref() != Some(&lut) {
        *g = Some(lut);
        SNELL_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// How much the Control Center's glass blurs (screen pixels; the clear look blurs more gently).
static CC_BLUR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x4100_0000); // 8.0

/// Sets how much the Control Center's glass blurs (its shapes are made again when it changes).
pub fn set_cc_blur(px: f32) {
    let px = if px.is_finite() { px.clamp(1.0, 20.0) } else { 8.0 };
    if CC_BLUR.swap(px.to_bits(), std::sync::atomic::Ordering::Relaxed) != px.to_bits() {
        SNELL_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The clear look's refraction (Wacos's): an 18 px band that squeezes what is behind it hard toward the edge, no turn.
static CLEAR_BEND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// How much the clear look's corners spread what is behind them along the rim (the best match to the screenshot).
const CLEAR_SPREAD: f32 = 0.0;

/// The clear look's bend: Snell's law through a squircle bevel (glass 1.5) comes out as about (1 - depth)^3.5.
const CLEAR_EXP: f32 = 3.5;

/// The clear look's pull right at the rim, as a share of its strip (the Wacos recording: 28 px over 30 px).
const CLEAR_RIM: f32 = 0.93;

/// The clear look's band at most (screen pixels): a fifth of a Control Center button.
static CLEAR_BAND: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x41BB_3333); // 23.4

/// Sets the clear look's widest band (screen pixels; the shapes are made again when it changes).
pub fn set_clear_band(px: f32) {
    let px = if px.is_finite() { px.clamp(4.0, 80.0) } else { 23.4 };
    if CLEAR_BAND.swap(px.to_bits(), std::sync::atomic::Ordering::Relaxed) != px.to_bits() {
        SNELL_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Turns the clear look's refraction on or off (the shapes are made again when it changes).
pub fn set_clear_bend(on: bool) {
    if CLEAR_BEND.swap(on, std::sync::atomic::Ordering::Relaxed) != on {
        SNELL_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Thick glass: the clear look's bend grows with the piece's size, like thicker glass (Apple's way).
static THICK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turns the thick look on or off (the shapes are made again when it changes).
pub fn set_thick_glass(on: bool) {
    if THICK.swap(on, std::sync::atomic::Ordering::Relaxed) != on {
        SNELL_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Lighter mode: what moves behind the glass is redrawn about 60 times a second, one bend instead of three (no colour
/// fringe), and the frost worked out at half the detail.
static LITE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// A picture was left undrawn: the catch-up redraw waits a little longer, so it only draws when no new picture follows.
static TAIL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turns lighter mode on or off.
pub fn set_lite(on: bool) {
    if LITE.swap(on, std::sync::atomic::Ordering::Relaxed) != on {
        REDO.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn snell_gen() -> i32 {
    (SNELL_GEN.load(std::sync::atomic::Ordering::Relaxed) % 256) as i32
}

/// A colour matrix that makes colours `s` times as saturated (as Direct2D wants it: 20 numbers, as bytes).
#[allow(dead_code)]
fn sat_bytes(s: f32) -> Vec<u8> {
    let (lr, lg, lb) = (0.2126f32, 0.7152f32, 0.0722f32);
    let mx: [f32; 20] = [
        lr * (1.0 - s) + s,
        lr * (1.0 - s),
        lr * (1.0 - s),
        0.0,
        lg * (1.0 - s),
        lg * (1.0 - s) + s,
        lg * (1.0 - s),
        0.0,
        lb * (1.0 - s),
        lb * (1.0 - s),
        lb * (1.0 - s) + s,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
        0.0,
        0.0,
        0.0,
        0.0,
    ];
    mx.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// Settings: how much the launcher's bottom edge stretches what leaves (0 = it refracts like the other edges, 1 = full)
/// and how much colour fringe (rainbow) the live glass has at its edges (0 = none, 1 = strong).
static STRETCH_K: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3F80_0000); // 1.0
static FRINGE_K: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3EB3_3333); // 0.35

/// Settings -> the launcher's bottom stretch (0 - 1) and the live glass's colour fringe (0 - 1).
pub fn set_stretch_fringe(stretch: f32, fringe: f32) {
    let ok = |v: f32, d: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { d };
    STRETCH_K.store(ok(stretch, 1.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
    FRINGE_K.store(ok(fringe, 0.35).to_bits(), std::sync::atomic::Ordering::Relaxed);
}

/// The bottom stretch in twentieths (it is part of the shape's key, so a change makes the shapes again).
fn stretch_q() -> i32 {
    (f32::from_bits(STRETCH_K.load(std::sync::atomic::Ordering::Relaxed)) * 20.0).round() as i32
}

/// How far apart the three colours bend (0.08 at the strongest setting).
fn split() -> f32 {
    0.08 * f32::from_bits(FRINGE_K.load(std::sync::atomic::Ordering::Relaxed))
}

/// Settings (Apple's Liquid Glass): how much the live glass blurs (x the usual), the tint's hue (degrees) and strength (0 =
/// clear glass), whether the refraction grows in as glass appears, how much glass swells when pressed (the jelly), and whether
/// the highlights take their light from the pointer.
static BLUR_K: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3F80_0000); // 1.0
static TINT_HUE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x4352_0000); // 210
static TINT_K: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static JELLY_K: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3F80_0000); // 1.0
static MATERIALIZE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static LIGHT_FOLLOW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Settings -> the Liquid Glass settings (see the statics above).
pub fn set_liquid(blur_k: f32, tint_hue: f32, tint: f32, jelly: f32, follow: bool, materialize: bool) {
    let ok = |v: f32, lo: f32, hi: f32, d: f32| if v.is_finite() { v.clamp(lo, hi) } else { d };
    use std::sync::atomic::Ordering::Relaxed;
    BLUR_K.store(ok(blur_k, 0.25, 1.5, 1.0).to_bits(), Relaxed);
    TINT_HUE.store(ok(tint_hue, 0.0, 360.0, 210.0).to_bits(), Relaxed);
    TINT_K.store(ok(tint, 0.0, 1.0, 0.0).to_bits(), Relaxed);
    JELLY_K.store(ok(jelly, 0.0, 2.0, 1.0).to_bits(), Relaxed);
    LIGHT_FOLLOW.store(follow, Relaxed);
    MATERIALIZE.store(materialize, Relaxed);
}

/// How much glass swells when it is pressed (1 = as designed, 0 = not at all).
pub fn jelly() -> f32 {
    f32::from_bits(JELLY_K.load(std::sync::atomic::Ordering::Relaxed))
}

/// The highlights on the glass take their light from the pointer.
pub fn light_follow() -> bool {
    LIGHT_FOLLOW.load(std::sync::atomic::Ordering::Relaxed)
}

fn blur_k() -> f32 {
    f32::from_bits(BLUR_K.load(std::sync::atomic::Ordering::Relaxed))
}

/// How much of the refraction shows for a piece that is `op` of the way in (materialize: it grows in as the glass appears).
fn mat_factor(op: f32) -> f32 {
    if MATERIALIZE.load(std::sync::atomic::Ordering::Relaxed) {
        op.clamp(0.0, 1.0).powf(0.6)
    } else {
        1.0
    }
}

/// The colour matrix after the blur: colours `s` times as saturated, then tinted (Apple's tinted glass: the tint takes its
/// brightness from what is behind the glass, so it stays alive), as Direct2D wants it (20 numbers, as bytes).
/// The clear look's frost at its fullest (where the screen behind is busy), and how softly it fades (small pixels).
const FROST: f32 = 0.085;
const FROST_SOFT: f32 = 8.0;
/// How much detail is only grain (a plain wallpaper's, a video's): below it, no frost at all.
const FROST_FLOOR: f32 = 0.10;

/// Whether a piece gets the frost: the clear look's glass (the Control Center, the dock, the widgets, the pop-ups).
fn frost_on(style: u8) -> bool {
    matches!(style & 15, 8 | 9) && CLEAR_BEND.load(std::sync::atomic::Ordering::Relaxed)
}

/// The colour matrix turning the detail (|sharp - blurred|) into a white mask: strong enough that a little detail
/// already gives full frost; none at all for glass without the frost.
fn frost_bytes(on: bool) -> Vec<u8> {
    let g = if on { 7.0 / 3.0 } else { 0.0 };
    let mut mx = [0f32; 20];
    for row in 0..3 {
        for col in 0..4 {
            mx[row * 4 + col] = g;
        }
    }
    // (grain is not detail: a little is taken off before anything shows)
    if on {
        for col in 0..4 {
            mx[16 + col] = -FROST_FLOOR;
        }
    }
    mx.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn look_bytes(s: f32) -> Vec<u8> {
    use std::sync::atomic::Ordering::Relaxed;
    let (lr, lg, lb) = (0.2126f32, 0.7152f32, 0.0722f32);
    let k = f32::from_bits(TINT_K.load(Relaxed)).clamp(0.0, 1.0);
    let hue = f32::from_bits(TINT_HUE.load(Relaxed));
    // the tint (a vivid colour of that hue) and how much brighter it must be to keep the brightness behind it
    let h6 = (hue.rem_euclid(360.0)) / 60.0;
    let x = 1.0 - (h6 % 2.0 - 1.0).abs();
    let (r1, g1, b1) = match h6 as i32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    let (tr, tg, tb) = (0.15 + 0.85 * r1, 0.15 + 0.85 * g1, 0.15 + 0.85 * b1);
    let gain = 1.0 / (lr * tr + lg * tg + lb * tb).max(0.35);
    let sat = |row: f32, col_is_row: bool| row * (1.0 - s) + if col_is_row { s } else { 0.0 };
    let t = [tr * gain, tg * gain, tb * gain];
    let l = [lr, lg, lb];
    let mut mx = [0f32; 20];
    for (i, li) in l.iter().enumerate() {
        for c in 0..3 {
            mx[i * 4 + c] = (1.0 - k) * sat(*li, i == c) + k * li * t[c];
        }
    }
    mx[15] = 1.0;
    mx.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// Sets the launcher's own blur (from the settings).
pub fn set_launcher_blur(v: f32) {
    LAUNCHER_BLUR.store(v.clamp(0.0, 1.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
}

/// The launcher's own blur (0 = it uses Windows' blur).
pub fn launcher_blur() -> f32 {
    f32::from_bits(LAUNCHER_BLUR.load(std::sync::atomic::Ordering::Relaxed))
}

/// Sets which way the rim bends (from the settings); the shapes are made again the next frame.
pub fn set_outward(on: bool) {
    OUTWARD.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// A window with glass (its root visual and its window).
pub fn register(root: usize, hwnd: HWND) {
    ROOTS.with(|r| {
        r.borrow_mut().insert(root, hwnd.0 as isize);
    });
}

/// Piece `idx` of the window of `root` is bent with this shape ([x, y, w, h, corner radius, strength]; px in the
/// window), or no longer bent (`None`).
/// A piece of glass changed (moved, grew, shrank, came or went) since the live picture was last made.
static DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// When the last picture of the screen came in (ms on `clock_ms`, 0 = never), so a catch-up redraw that a new picture
/// has already made is skipped.
static LAST_FRAME: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The catch-up redraw is wanted (and the wake-up for its thread).
static WAKE: Mutex<bool> = Mutex::new(false);
static WAKE_CV: std::sync::Condvar = std::sync::Condvar::new();

fn clock_ms() -> u64 {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// Called once the pieces have been placed for a frame: when one of them changed, the live picture is made again from the
/// last picture of the screen (no new one comes while the screen stands still), so no piece keeps showing the picture of
/// where it was a moment ago. The redraw runs on its own thread, so the windows' own animations never wait for it.
pub fn flush() {
    if !DIRTY.swap(false, std::sync::atomic::Ordering::Relaxed) || !running() {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("glass-redraw".into()).spawn(glass_redraw);
    });
    let mut w = WAKE.lock().unwrap_or_else(|p| p.into_inner());
    *w = true;
    WAKE_CV.notify_one();
}

/// A shape was kept while it resized: draw again soon, so the exact one follows.
static REDO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn glass_redraw() {
    loop {
        {
            let mut w = WAKE.lock().unwrap_or_else(|p| p.into_inner());
            while !*w && !REDO.load(std::sync::atomic::Ordering::Relaxed) {
                w = match WAKE_CV.wait_timeout(w, std::time::Duration::from_millis(50)) {
                    Ok(r) => r.0,
                    Err(p) => p.into_inner().0,
                };
            }
            *w = false;
        }
        REDO.store(false, std::sync::atomic::Ordering::Relaxed);
        let asked = clock_ms();
        // (the changes of several windows in the same moment make one redraw; a picture left undrawn waits a little
        // longer, so it is only drawn if no newer one comes)
        let tail = TAIL.swap(false, std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(if tail { 20 } else { 4 }));
        // a new picture of the screen came in after the change: it has drawn the pieces where they are now
        if LAST_FRAME.load(std::sync::atomic::Ordering::Relaxed) >= asked {
            continue;
        }
        let mut g = SHARED.lock().unwrap_or_else(|p| p.into_inner());
        let s = g.get_or_insert_with(Shared::default);
        apply_pending(s);
        let Shared { gpu, pieces } = s;
        let Some(gpu) = gpu.as_ref() else { continue };
        let _ = draw(gpu, pieces, None);
    }
}

/// A window with glass moved (a widget being dragged): the glass is drawn again where it is now.
pub fn moved() {
    DIRTY.store(true, std::sync::atomic::Ordering::Relaxed);
    flush();
}

pub fn place(root: usize, idx: usize, shape: Option<[f32; 6]>, style: u8, op: f32) {
    DIRTY.store(true, std::sync::atomic::Ordering::Relaxed);
    let Some(hwnd) = ROOTS.with(|r| r.borrow().get(&root).copied()) else {
        return;
    };
    if shape.is_some() {
        hide_from_capture(HWND(hwnd as *mut _));
    }
    // (only noted: the drawing thread may hold the lock for a while, and the windows must never wait for it)
    let mut q = PENDING.lock().unwrap_or_else(|p| p.into_inner());
    match q.iter_mut().find(|e| e.0 == root && e.1 == idx) {
        Some(e) => *e = (root, idx, hwnd, shape, style, op),
        None => q.push((root, idx, hwnd, shape, style, op)),
    }
}

/// Pieces moved, made or taken away since the drawing thread last looked: (root, piece, window, shape, style). The app's
/// windows only note their changes here, so they never wait while the glass is being drawn.
type Pend = (usize, usize, isize, Option<[f32; 6]>, u8, f32);
static PENDING: Mutex<Vec<Pend>> = Mutex::new(Vec::new());

/// Takes the noted changes into the pieces (with the drawing lock held).
fn apply_pending(s: &mut Shared) {
    let list = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|p| p.into_inner()));
    for (root, idx, hwnd, shape, style, op) in list {
        match shape {
            Some(sh) => {
                let p = s.pieces.entry((root, idx)).or_insert(Piece { hwnd, shape: sh, style, maps: None, op });
                p.op = op;
                p.hwnd = hwnd;
                p.style = style;
                p.shape = sh;
            }
            None => {
                s.pieces.remove(&(root, idx));
            }
        }
    }
}

/// A window that is made (or shows glass) while the capture runs is left out of the live picture at once, not at the
/// next check a quarter of a second later (long enough for the glass to see its own window).
pub fn hide_from_capture(hwnd: HWND) {
    if !running() {
        return;
    }
    unsafe {
        let mut aff = 0u32;
        if GetWindowDisplayAffinity(hwnd, &mut aff).is_ok() && aff == WDA_NONE.0 {
            HIDDEN.with(|s| s.borrow_mut().insert(hwnd.0 as isize));
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }
    }
}

/// The capture is running.
pub fn running() -> bool {
    SURFACE.with(|s| s.borrow().is_some())
}

/// How far the picture must be moved to lie under the window of `root` (the screen's corner from the window's).
pub fn offset(root: usize) -> Option<(f32, f32)> {
    if !running() {
        return None;
    }
    let hwnd = ROOTS.with(|r| r.borrow().get(&root).copied())?;
    let origin = ORIGIN.with(|o| o.get());
    let mut wr = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut wr) }.ok()?;
    Some(((origin.0 - wr.left) as f32, (origin.1 - wr.top) as f32))
}

/// The live picture (it starts the capture if it is not running); None when this PC cannot capture.
pub fn source(c: &Compositor) -> Option<ICompositionSurface> {
    if FAILED.with(|f| f.get()) {
        return None;
    }
    if let Some(s) = SURFACE.with(|x| x.borrow().clone()) {
        return Some(s);
    }
    match start(c) {
        Ok(s) => {
            SURFACE.with(|x| *x.borrow_mut() = Some(s.clone()));
            crate::log!("glass bend: live picture started");
            Some(s)
        }
        Err(e) => {
            crate::log!("glass bend: the screen cannot be captured ({e}); the plain glass stays");
            FAILED.with(|f| f.set(true));
            None
        }
    }
}

/// "Something went wrong" (E_FAIL), for a missing piece.
pub fn fail() -> windows::core::Error {
    windows::core::Error::from_hresult(windows::core::HRESULT(0x8000_4005_u32 as i32))
}

fn props(alpha: D2D1_ALPHA_MODE, opts: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: alpha },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: opts,
        colorContext: ManuallyDrop::new(None),
    }
}

const CLEAR: D2D1_COLOR_F = D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };

/// The 4 x 4 picture to draw the screen behind the glass into (made once per drawing device).
fn probe_target(dc: &ID2D1DeviceContext) -> Option<ID2D1Bitmap1> {
    let id = dc.as_raw() as usize;
    PROBE.with(|p| {
        let mut p = p.borrow_mut();
        if p.as_ref().map_or(true, |x| x.0 != id) {
            *p = None;
            unsafe {
                let size = D2D_SIZE_U { width: 4, height: 4 };
                let t = dc
                    .CreateBitmap(size, None, 0, &props(D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BITMAP_OPTIONS_TARGET))
                    .ok()?;
                let read = D2D1_BITMAP_OPTIONS(D2D1_BITMAP_OPTIONS_CPU_READ.0 | D2D1_BITMAP_OPTIONS_CANNOT_DRAW.0);
                let c = dc.CreateBitmap(size, None, 0, &props(D2D1_ALPHA_MODE_PREMULTIPLIED, read)).ok()?;
                *p = Some((id, t, c));
            }
        }
        p.as_ref().map(|x| x.1.clone())
    })
}

/// Read how bright the 4 x 4 picture is (after it was drawn) and keep it for the launcher.
fn read_probe(small: &ID2D1Bitmap1) {
    PROBE_AT.with(|t| t.set(Some(Instant::now())));
    let Some(cpu) = PROBE.with(|p| p.borrow().as_ref().map(|x| x.2.clone())) else { return };
    unsafe {
        if cpu.CopyFromBitmap(None, small, None).is_err() {
            return;
        }
        let Ok(map) = cpu.Map(D2D1_MAP_OPTIONS_READ) else { return };
        let mut sum = 0.0f32;
        for y in 0..4usize {
            let row = map.bits.add(y * map.pitch as usize);
            for x in 0..4usize {
                let px = row.add(x * 4);
                sum += 0.0722 * f32::from(*px) + 0.7152 * f32::from(*px.add(1)) + 0.2126 * f32::from(*px.add(2));
            }
        }
        let _ = cpu.Unmap();
        LUMA.store((sum / (16.0 * 255.0)).clamp(0.0, 1.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
    }
}

fn set_f32(e: &ID2D1Effect, index: u32, v: f32) -> Result<()> {
    unsafe { e.SetValue(index, D2D1_PROPERTY_TYPE_FLOAT, &v.to_le_bytes()) }
}

fn set_enum(e: &ID2D1Effect, index: u32, v: u32) -> Result<()> {
    unsafe { e.SetValue(index, D2D1_PROPERTY_TYPE_ENUM, &v.to_le_bytes()) }
}

fn output(e: &ID2D1Effect) -> Result<ID2D1Image> {
    unsafe { e.GetOutput() }
}

/// A graphics device of its own, so the capture thread never waits for (or holds up) the app's drawing.
unsafe fn make_device() -> Result<ID3D11Device> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
    let mut dev = None;
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        Some(&levels),
        D3D11_SDK_VERSION,
        Some(&mut dev),
        None,
        None,
    )?;
    let dev: ID3D11Device = dev.ok_or_else(fail)?;
    if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
        let _ = mt.SetMultithreadProtected(true);
    }
    Ok(dev)
}

fn start(c: &Compositor) -> Result<ICompositionSurface> {
    unsafe {
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(fail());
        }
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let m = mi.rcMonitor;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = interop.CreateForMonitor(mon)?;
        let d3d = make_device()?;
        let dxgi: IDXGIDevice = d3d.cast()?;
        let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
        // one frame is enough (it is let go at once); frames arrive on Windows' capture thread
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            1,
            item.Size()?,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        // (the new pictures also say which parts of the screen changed, so glass with nothing new behind it is left as it is)
        DIRTY_OK.store(
            session.SetDirtyRegionMode(windows::Graphics::Capture::GraphicsCaptureDirtyRegionMode::ReportOnly).is_ok(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let small =
            (((m.right - m.left) as f32 / DOWN).ceil().max(1.0), ((m.bottom - m.top) as f32 / DOWN).ceil().max(1.0));
        let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: small.0 as u32,
            Height: small.1 as u32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: 0,
        };
        let swapchain = factory.CreateSwapChainForComposition(&d3d, &desc, None)?;
        let ci: ICompositorInterop = c.cast()?;
        let surface: ICompositionSurface = ci.CreateCompositionSurfaceForSwapChain(&swapchain)?;
        let opts = D2D1_FACTORY_OPTIONS { debugLevel: D2D1_DEBUG_LEVEL_NONE };
        let d2d: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, Some(&opts))?;
        let dc = d2d.CreateDevice(&dxgi)?.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        // blur (0 = how much, 1 = optimisation: speed, 2 = border: hard) -> a displacement per colour (0 = scale,
        // 1 / 2 = the channels for x / y: red / green) -> a colour matrix keeping that colour (0 = the matrix,
        // 1 = alpha mode: straight, so it works on the premultiplied colours as they are) -> added together
        // (composite, 0 = mode: plus) -> alpha mask (input 1 = the mask)
        let blur = dc.CreateEffect(&CLSID_D2D1GaussianBlur)?;
        set_f32(&blur, 0, BLUR)?;
        set_enum(&blur, 1, 0)?;
        set_enum(&blur, 2, 1)?;
        // the strong blur, faded by the piece's top-to-bottom mask, over a light blur of the same picture
        let blur_light = dc.CreateEffect(&CLSID_D2D1GaussianBlur)?;
        set_f32(&blur_light, 0, BLUR)?;
        set_enum(&blur_light, 1, 0)?;
        set_enum(&blur_light, 2, 1)?;
        let blur_fade = dc.CreateEffect(&CLSID_D2D1AlphaMask)?;
        blur_fade.SetInput(0, &output(&blur)?, true);
        let mixed = dc.CreateEffect(&CLSID_D2D1Composite)?;
        mixed.SetInputCount(2)?;
        mixed.SetInput(0, &output(&blur_light)?, true);
        mixed.SetInput(1, &output(&blur_fade)?, true);
        let blurred = output(&mixed)?;

        // the frost where the screen behind has detail: |sharp - blurred| (arithmetic composite both ways, clamped,
        // added), its brightness as a white mask (colour matrix), blurred a lot so it fades in and out smoothly, at
        // the frost's strength; laid over the bent picture before the shape's mask
        let hp_a = dc.CreateEffect(&CLSID_D2D1ArithmeticComposite)?;
        let hp_b = dc.CreateEffect(&CLSID_D2D1ArithmeticComposite)?;
        for (e, c) in [(&hp_a, [0.0f32, 1.0, -1.0, 0.0]), (&hp_b, [0.0f32, -1.0, 1.0, 0.0])] {
            let bytes: Vec<u8> = c.iter().flat_map(|v| v.to_le_bytes()).collect();
            e.SetValue(0, D2D1_PROPERTY_TYPE_VECTOR4, &bytes)?;
            e.SetValue(1, D2D1_PROPERTY_TYPE_BOOL, &1u32.to_le_bytes())?;
            e.SetInput(1, &blurred, true);
        }
        let hp = dc.CreateEffect(&CLSID_D2D1Composite)?;
        hp.SetInputCount(2)?;
        set_enum(&hp, 0, 9)?;
        hp.SetInput(0, &output(&hp_a)?, true);
        hp.SetInput(1, &output(&hp_b)?, true);
        let lum = dc.CreateEffect(&CLSID_D2D1ColorMatrix)?;
        lum.SetValue(0, D2D1_PROPERTY_TYPE_MATRIX_5X4, &frost_bytes(false))?;
        set_enum(&lum, 1, 1)?;
        lum.SetValue(2, D2D1_PROPERTY_TYPE_BOOL, &1u32.to_le_bytes())?;
        lum.SetInput(0, &output(&hp)?, true);
        let dblur = dc.CreateEffect(&CLSID_D2D1GaussianBlur)?;
        set_f32(&dblur, 0, FROST_SOFT)?;
        set_enum(&dblur, 1, 0)?;
        set_enum(&dblur, 2, 1)?;
        dblur.SetInput(0, &output(&lum)?, true);
        let fscale = dc.CreateEffect(&CLSID_D2D1ColorMatrix)?;
        {
            let mut mx = [0f32; 20];
            for i in 0..4 {
                mx[i * 4 + i] = FROST;
            }
            let bytes: Vec<u8> = mx.iter().flat_map(|v| v.to_le_bytes()).collect();
            fscale.SetValue(0, D2D1_PROPERTY_TYPE_MATRIX_5X4, &bytes)?;
        }
        set_enum(&fscale, 1, 1)?;
        fscale.SetInput(0, &output(&dblur)?, true);
        // (lighter mode: the frost's soft mask at half the detail, then brought back to size)
        let half: Vec<u8> = [0.5f32, 0.5].iter().flat_map(|v| v.to_le_bytes()).collect();
        let fdown = dc.CreateEffect(&CLSID_D2D1Scale)?;
        fdown.SetValue(0, D2D1_PROPERTY_TYPE_VECTOR2, &half)?;
        set_enum(&fdown, 2, 3)?;
        set_enum(&fdown, 3, 1)?;
        fdown.SetInput(0, &output(&lum)?, true);
        let dblur_lo = dc.CreateEffect(&CLSID_D2D1GaussianBlur)?;
        set_f32(&dblur_lo, 0, FROST_SOFT * 0.5)?;
        set_enum(&dblur_lo, 1, 0)?;
        set_enum(&dblur_lo, 2, 1)?;
        dblur_lo.SetInput(0, &output(&fdown)?, true);
        let two: Vec<u8> = [2.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let fup = dc.CreateEffect(&CLSID_D2D1Scale)?;
        fup.SetValue(0, D2D1_PROPERTY_TYPE_VECTOR2, &two)?;
        set_enum(&fup, 2, 1)?;
        set_enum(&fup, 3, 1)?;
        fup.SetInput(0, &output(&dblur_lo)?, true);
        let (frost_hi, frost_lo) = (output(&dblur)?, output(&fup)?);
        let frost_img = output(&fscale)?;

        // Apple's Liquid Glass: the blurred picture is made richer in colour (saturation x1.3) before it is bent
        let sat = dc.CreateEffect(&CLSID_D2D1ColorMatrix)?;
        {
            let (s, lr, lg, lb) = (1.3f32, 0.2126f32, 0.7152f32, 0.0722f32);
            let mx: [f32; 20] = [
                lr * (1.0 - s) + s,
                lr * (1.0 - s),
                lr * (1.0 - s),
                0.0,
                lg * (1.0 - s),
                lg * (1.0 - s) + s,
                lg * (1.0 - s),
                0.0,
                lb * (1.0 - s),
                lb * (1.0 - s),
                lb * (1.0 - s) + s,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
            ];
            let bytes: Vec<u8> = mx.iter().flat_map(|v| v.to_le_bytes()).collect();
            sat.SetValue(0, D2D1_PROPERTY_TYPE_MATRIX_5X4, &bytes)?;
        }
        set_enum(&sat, 1, 2)?;
        sat.SetInput(0, &blurred, true);
        let blurred = output(&sat)?;
        let sum = dc.CreateEffect(&CLSID_D2D1Composite)?;
        sum.SetInputCount(3)?;
        set_enum(&sum, 0, 9)?;
        let mut bends: Vec<ID2D1Effect> = Vec::with_capacity(3);
        for ch in 0..3usize {
            let b = dc.CreateEffect(&CLSID_D2D1DisplacementMap)?;
            set_enum(&b, 1, 0)?;
            set_enum(&b, 2, 1)?;
            b.SetInput(0, &blurred, true);
            // rows are what comes in (red, green, blue, alpha, a constant), columns what goes out
            let mut mx = [0f32; 20];
            mx[ch * 4 + ch] = 1.0;
            mx[3 * 4 + 3] = 1.0 / 3.0;
            let bytes: Vec<u8> = mx.iter().flat_map(|v| v.to_le_bytes()).collect();
            let pick = dc.CreateEffect(&CLSID_D2D1ColorMatrix)?;
            pick.SetValue(0, D2D1_PROPERTY_TYPE_MATRIX_5X4, &bytes)?;
            set_enum(&pick, 1, 2)?;
            pick.SetInput(0, &output(&b)?, true);
            sum.SetInput(ch as u32, &output(&pick)?, true);
            bends.push(b);
        }
        let bends: [ID2D1Effect; 3] = bends.try_into().map_err(|_| fail())?;
        // (lighter mode: the first bend alone, all three colours together)
        let (sum_img, bend0_img) = (output(&sum)?, output(&bends[0])?);
        let fade = dc.CreateEffect(&CLSID_D2D1AlphaMask)?;
        let frosted = dc.CreateEffect(&CLSID_D2D1Composite)?;
        frosted.SetInputCount(2)?;
        frosted.SetInput(0, &output(&sum)?, true);
        frosted.SetInput(1, &frost_img, true);
        fade.SetInput(0, &output(&frosted)?, true);
        let out = output(&fade)?;
        // an empty first frame, so nothing old shows before the first capture
        let buf: IDXGISurface = swapchain.GetBuffer(0)?;
        let target = dc.CreateBitmapFromDxgiSurface(
            &buf,
            Some(&props(D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)),
        )?;
        dc.SetTarget(&target);
        dc.BeginDraw();
        dc.Clear(Some(&CLEAR));
        let drawn = dc.EndDraw(None, None);
        dc.SetTarget(None);
        drawn?;
        let _ = swapchain.Present(0, DXGI_PRESENT_DO_NOT_WAIT);
        with(|s| {
            s.gpu = Some(Gpu {
                _item: item,
                pool: pool.clone(),
                session: session.clone(),
                swapchain,
                dc,
                blur,
                sat: sat.clone(),
                blur_light,
                blur_fade,
                bends,
                fade,
                frosted,
                fscale,
                sum_img,
                bend0_img,
                frost_hi,
                frost_lo,
                lite: Cell::new(false),
                hp_a,
                hp_b,
                lum,
                out,
                origin: (m.left, m.top),
                target,
                shot: RefCell::new(None),
                last: Cell::new(0),
                still: RefCell::new(None),
                widgets_in: Cell::new(false),
                out_at: Cell::new(None),
            })
        });
        let began = (|| -> Result<()> {
            pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(|_, _| {
                on_frame();
                Ok(())
            }))?;
            // Notch-Land's own windows are left out of the picture (else the glass would see itself)
            exclude_own(true);
            session.StartCapture()
        })();
        if let Err(e) = began {
            let _ = with(|s| s.gpu.take());
            let _ = session.Close();
            let _ = pool.Close();
            exclude_own(false);
            return Err(e);
        }
        ORIGIN.with(|o| o.set((m.left, m.top)));
        UNUSED.with(|u| u.set(None));
        TIMER.with(|t| t.set(SetTimer(None, 0, CHECK_MS, Some(check))));
        Ok(surface)
    }
}

/// Windows reports which parts of the screen changed in each new picture (Windows 11 24H2 and later).
static DIRTY_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The parts of the screen the glass was last drawn from (full pixels of the picture: left, top, right, bottom).
static AREAS: Mutex<Vec<(f32, f32, f32, f32)>> = Mutex::new(Vec::new());

/// Nothing behind any piece of glass changed in this picture, so drawing it again would come out exactly the same.
/// Anything unsure (no report, an empty report, no glass drawn yet) counts as changed.
fn nothing_behind(frame: &Direct3D11CaptureFrame) -> bool {
    if !DIRTY_OK.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    let Ok(list) = frame.DirtyRegions() else { return false };
    let n = list.Size().unwrap_or(0);
    if n == 0 {
        return false;
    }
    let areas = AREAS.lock().unwrap_or_else(|p| p.into_inner());
    if areas.is_empty() {
        return false;
    }
    for i in 0..n {
        let Ok(d) = list.GetAt(i) else { return false };
        // (a few pixels to spare all round)
        let (l, t) = (d.X as f32 - 4.0, d.Y as f32 - 4.0);
        let (r, b) = ((d.X + d.Width) as f32 + 4.0, (d.Y + d.Height) as f32 + 4.0);
        if areas.iter().any(|a| l < a.2 && r > a.0 && t < a.3 && b > a.1) {
            return false;
        }
    }
    true
}

/// A new frame (on Windows' capture thread): the picture under each piece of glass, bent, into the live picture.
fn on_frame() {
    let mut g = SHARED.lock().unwrap_or_else(|p| p.into_inner());
    let Some(s) = g.as_mut() else { return };
    // (glass that changed since it was last drawn is always drawn again)
    let changed = !PENDING.lock().unwrap_or_else(|p| p.into_inner()).is_empty()
        || DIRTY.load(std::sync::atomic::Ordering::Relaxed)
        || REDO.load(std::sync::atomic::Ordering::Relaxed);
    apply_pending(s);
    let Shared { gpu, pieces } = s;
    let Some(gpu) = gpu.as_ref() else { return };
    let Ok(frame) = gpu.pool.TryGetNextFrame() else { return };
    // (nothing new behind the glass: it stays as it is; the picture is kept for the next redraw)
    if !changed && nothing_behind(&frame) {
        keep_frame(gpu, &frame);
        let _ = frame.Close();
        return;
    }
    // (with many pieces of glass, such as the Control Center open, a new picture of the screen is used at most 40 times a
    // second: what is behind them rarely changes that fast, and drawing every piece for each picture kept the graphics
    // card busy while the launcher, the notch or the dock moved; glass that moves is still drawn at once)
    let since = clock_ms().saturating_sub(LAST_FRAME.load(std::sync::atomic::Ordering::Relaxed));
    let busy = pieces.len() > 8 && since < 25;
    // (lighter mode: what moves behind the glass is redrawn about 60 times a second, not at the screen's full rate)
    let capped = LITE.load(std::sync::atomic::Ordering::Relaxed) && !changed && since < 12;
    if busy || capped {
        // (the picture is kept, and drawn a moment later if no newer one comes, so the glass never lags behind)
        keep_frame(gpu, &frame);
        TAIL.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut w = WAKE.lock().unwrap_or_else(|p| p.into_inner());
        *w = true;
        WAKE_CV.notify_one();
    } else {
        let _ = draw(gpu, pieces, Some(&frame));
        LAST_FRAME.store(clock_ms(), std::sync::atomic::Ordering::Relaxed);
    }
    let _ = frame.Close();
}

/// Where a window is on the screen, if it shows.
fn win_pos(hwnd: isize) -> Option<(i32, i32)> {
    let h = HWND(hwnd as *mut _);
    unsafe {
        if !IsWindowVisible(h).as_bool() {
            return None;
        }
        let mut wr = RECT::default();
        GetWindowRect(h, &mut wr).ok()?;
        Some((wr.left, wr.top))
    }
}

/// How much a button's lens blurs (hundredths, like the launcher's own blur): only a breath of it.
const BTN_BLUR: i32 = 6;

/// The size a shape's maps are made for (small pixels, and the strength in 50ths), so a growing piece only makes
/// new ones each time it grows by a whole small pixel.
fn map_key(sh: &[f32; 6], style: u8) -> [i32; 6] {
    // (the Glass edge setting: off = only what is under the glass, stretched out to its edges; on = Apple's way, what lies
    // just past the edge, drawn in)
    let out = i32::from(OUTWARD.load(std::sync::atomic::Ordering::Relaxed));
    let fade = 16 * i32::from((style >> 4) & 3);
    // (0x40: the bottom edge stretches what leaves; 0x80: a light blur with a big saturation boost)
    let flags = (if style & 0x40 != 0 { 1 << 21 } else { 0 }) + (if style & 0x80 != 0 { 1 << 22 } else { 0 });
    let style = style & 15;
    [
        (sh[2] / DOWN).round() as i32,
        (sh[3] / DOWN).round() as i32,
        (sh[4] / DOWN).round() as i32,
        (sh[5] * 50.0).round() as i32,
        // 0 / 1 the usual way (inside / Apple's), 2 Control Center, 3 the orb, 4 / 5 the launcher's own blur;
        // above that, 16 / 32 the results fading down (gently / to a light blur)
        flags
            + (if flags & (1 << 21) != 0 { stretch_q() << 23 } else { 0 })
            + 4096 * (snell_gen() % 256)
            + fade
            + match style {
                // (the Control Center: and how much harder its corners bend, in tenths)
                // (with the setting off it refracts only what is under it, like the rest)
                2 if out == 0 => 0,
                2 => 2 + if flags & (1 << 22) != 0 { 64 * ((corner_extra() * 10.0).round() as i32).min(63) } else { 0 },
                3 => 3,
                4 => 4 + out,
                // a button's lens: its own blur, bent inside the edge
                6 => 6,
                // the launcher's own blur, bent like the Control Center (its results and Siri's card)
                7 if out == 0 => 4,
                7 => 7,
                // the Control Center's frosted glass (8: only what is under it; 9: Apple's way)
                8 => 8 + out,
                _ => out,
            },
        // how much the launcher's own blur blurs (in hundredths)
        // (and, above that, the glass's rim width and bend depth: a change makes the maps again)
        (if style == 4 || style == 7 {
            (launcher_blur() * 100.0).round() as i32
        } else if style == 6 {
            BTN_BLUR
        } else {
            0
        }) + 10_000 * (glass_band().round() as i32)
            + 10_000_000 * ((glass_pull() * 10.0).round() as i32),
    ]
}

/// The glass holds still (Ctrl+Alt+G is taking a picture of the screen with it).
static SHOT_PAUSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ctrl+Alt+G: a picture of the whole screen with Notch-Land's glass in it, saved to the Pictures folder (its windows are
/// normally left out of screen pictures, so the glass never sees itself). The glass holds still while it is taken, and the
/// windows are let back into screen pictures for that moment only. Returns where it was saved.
pub fn glass_shot() -> Option<std::path::PathBuf> {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::UI::WindowsAndMessaging::WINDOW_DISPLAY_AFFINITY;
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let v = &mut *(lp.0 as *mut Vec<(isize, u32)>);
        let mut aff = 0u32;
        if GetWindowDisplayAffinity(h, &mut aff).is_ok() && aff != WDA_NONE.0 {
            v.push((h.0 as isize, aff));
        }
        BOOL(1)
    }
    SHOT_PAUSE.store(true, Relaxed);
    let mut hidden: Vec<(isize, u32)> = Vec::new();
    unsafe {
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(each), LPARAM(&mut hidden as *mut _ as isize));
        for &(h, _) in &hidden {
            let _ = SetWindowDisplayAffinity(HWND(h as *mut _), WDA_NONE);
        }
        // (a moment for the screen to show them)
        std::thread::sleep(std::time::Duration::from_millis(150));
        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
    }
    let pic = unsafe { screen_bgra() };
    unsafe {
        for &(h, aff) in &hidden {
            let _ = SetWindowDisplayAffinity(HWND(h as *mut _), WINDOW_DISPLAY_AFFINITY(aff));
        }
    }
    SHOT_PAUSE.store(false, Relaxed);
    REDO.store(true, Relaxed);
    let (w, h, px) = pic?;
    let dir = std::env::var_os("USERPROFILE")
        .map(|p| std::path::PathBuf::from(p).join("Pictures"))
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let path = dir.join(format!("Dynamic Notch glass {secs}.png"));
    unsafe { crate::snip::png_write(w, h, &px, &path).ok()? };
    crate::log!("glass picture saved: {}", path.display());
    Some(path)
}

/// The whole screen (every monitor) as BGRA pixels.
unsafe fn screen_bgra() -> Option<(u32, u32, Vec<u8>)> {
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };
    let (x, y) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
    let (w, h) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
    if w < 8 || h < 8 {
        return None;
    }
    let screen = GetDC(None);
    if screen.is_invalid() {
        return None;
    }
    let hdc = CreateCompatibleDC(Some(screen));
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut out = None;
    if let Ok(bmp) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        if !bits.is_null() {
            let old = SelectObject(hdc, HGDIOBJ(bmp.0));
            if BitBlt(hdc, 0, 0, w, h, Some(screen), x, y, ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0)).is_ok() {
                let len = w as usize * h as usize * 4;
                let mut px = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
                // (a screen copy has no alpha)
                for q in px.chunks_exact_mut(4) {
                    q[3] = 255;
                }
                out = Some((w as u32, h as u32, px));
            }
            SelectObject(hdc, old);
        }
        let _ = DeleteObject(HGDIOBJ(bmp.0));
    }
    let _ = DeleteDC(hdc);
    ReleaseDC(None, screen);
    out
}

/// The menu bar has a panel or a pop-up open: the desktop widgets are let into the screen's picture, so its glass shows
/// them (their own glass keeps a picture taken just before, so it never sees itself).
static SEE_WIDGETS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The menu bar's panels are open (true) or closed: the widgets come into the glass's picture of the screen, or leave it.
pub fn see_widgets(on: bool) {
    if SEE_WIDGETS.swap(on, std::sync::atomic::Ordering::Relaxed) != on {
        REDO.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Settings -> "Liquid glass": off, only the desktop widgets keep their live glass.
static GLASS_ALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turns the live glass on or off for everything but the desktop widgets.
pub fn set_glass_all(on: bool) {
    if GLASS_ALL.swap(on, std::sync::atomic::Ordering::Relaxed) != on {
        REDO.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The window of `root` may have live glass (everything when "Liquid glass" is on, else only the desktop widgets).
pub fn glass_allowed(root: usize) -> bool {
    GLASS_ALL.load(std::sync::atomic::Ordering::Relaxed)
        || ROOTS.with(|r| r.borrow().get(&root).copied()).is_some_and(is_widget)
}

/// Whether a window is one of the desktop widgets.
fn is_widget(hwnd: isize) -> bool {
    let mut name = [0u16; 40];
    let n = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(HWND(hwnd as *mut _), &mut name) }.max(0)
        as usize;
    String::from_utf16_lossy(&name[..n]) == "DynamicNotch.Desk"
}

/// The desktop widgets out of the screen's picture (true) or in it.
fn widget_affinity(exclude: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    };
    let class = windows::core::w!("DynamicNotch.Desk");
    unsafe {
        let mut h = FindWindowExW(None, None, class, windows::core::PCWSTR::null()).ok();
        while let Some(w) = h {
            let _ = SetWindowDisplayAffinity(w, if exclude { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
            h = FindWindowExW(None, Some(w), class, windows::core::PCWSTR::null()).ok();
        }
    }
}

/// Keeps the newest picture of the screen for the next redraw (without drawing).
fn keep_frame(gpu: &Gpu, frame: &Direct3D11CaptureFrame) {
    let Ok(surface) = frame.Surface() else { return };
    let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() else { return };
    let Ok(shot) = (unsafe { access.GetInterface::<IDXGISurface>() }) else { return };
    let id = shot.as_raw() as usize;
    let mut kept = gpu.shot.borrow_mut();
    if kept.as_ref().map_or(true, |k| k.0 != id) {
        if let Ok(b) = unsafe {
            gpu.dc.CreateBitmapFromDxgiSurface(&shot, Some(&props(D2D1_ALPHA_MODE_IGNORE, D2D1_BITMAP_OPTIONS_NONE)))
        } {
            *kept = Some((id, b));
        }
    }
}

fn draw(gpu: &Gpu, pieces: &mut HashMap<(usize, usize), Piece>, frame: Option<&Direct3D11CaptureFrame>) -> Result<()> {
    // (Ctrl+Alt+G is taking a picture: the glass holds still)
    if SHOT_PAUSE.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let dc = &gpu.dc;
    unsafe {
        let mut kept = gpu.shot.borrow_mut();
        // (no frame: the last picture of the screen is used again, for glass that changed while the screen stood still)
        if let Some(frame) = frame {
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let shot: IDXGISurface = access.GetInterface()?;
            let id = shot.as_raw() as usize;
            if kept.as_ref().map_or(true, |k| k.0 != id) {
                let b = dc.CreateBitmapFromDxgiSurface(
                    &shot,
                    Some(&props(D2D1_ALPHA_MODE_IGNORE, D2D1_BITMAP_OPTIONS_NONE)),
                )?;
                *kept = Some((id, b));
            }
        }
        let Some((_, src)) = kept.as_ref() else { return Ok(()) };
        // the menu bar's panels open: a picture without the widgets first (for their own glass), then they come in
        let want = SEE_WIDGETS.load(std::sync::atomic::Ordering::Relaxed);
        if want && !gpu.widgets_in.get() {
            let size = src.GetPixelSize();
            if let Ok(copy) = dc.CreateBitmap(size, None, 0, &props(D2D1_ALPHA_MODE_IGNORE, D2D1_BITMAP_OPTIONS_NONE)) {
                if copy.CopyFromBitmap(None, src, None).is_ok() {
                    *gpu.still.borrow_mut() = Some(copy);
                    widget_affinity(false);
                    gpu.widgets_in.set(true);
                    gpu.out_at.set(None);
                }
            }
        } else if !want && gpu.widgets_in.get() {
            widget_affinity(true);
            gpu.widgets_in.set(false);
            gpu.out_at.set(Some(Instant::now()));
        }
        if !gpu.widgets_in.get() && gpu.out_at.get().is_some_and(|t| t.elapsed().as_millis() > 400) {
            *gpu.still.borrow_mut() = None;
            gpu.out_at.set(None);
        }
        let still: Option<ID2D1Bitmap1> = gpu.still.borrow().clone();
        let full = src.GetPixelSize();
        let (fw, fh) = (full.width as f32, full.height as f32);
        // the biggest piece of the looked-at window: the part of the screen it covers
        let probe_hwnd = PROBE_HWND.load(std::sync::atomic::Ordering::Relaxed);
        let mut probe_from: Option<(f32, D2D_RECT_F)> = None;
        // where each window is (looked up once per window; there are only a few)
        let mut wins: Vec<(isize, Option<(i32, i32)>)> = Vec::with_capacity(4);
        let mut jobs: Vec<((usize, usize), Vector2, usize, [f32; 5])> = Vec::with_capacity(pieces.len());
        let mut began = false;
        // (where each piece looks, for the next picture's check; and one edge brush per picture, not one per piece)
        let mut areas: Vec<(f32, f32, f32, f32)> = Vec::with_capacity(pieces.len());
        let mut edge: Option<(usize, ID2D1BitmapBrush1)> = None;
        for (pk, p) in pieces.iter_mut() {
            let at = match wins.iter().find(|w| w.0 == p.hwnd) {
                Some(w) => w.1,
                None => {
                    let a = win_pos(p.hwnd);
                    wins.push((p.hwnd, a));
                    a
                }
            };
            let Some((wl, wt)) = at else { continue };
            let key = map_key(&p.shape, p.style);
            // (while it resizes, the shape is kept for 45 ms before it is made again: only the size differs, and making it
            // is costly; the exact shape follows a moment after it settles)
            let recent = p.maps.as_ref().is_some_and(|m| {
                m.key != key && m.key[3..] == key[3..] && m.made.elapsed() < std::time::Duration::from_millis(45)
            });
            if recent {
                REDO.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if !recent && p.maps.as_ref().map_or(true, |m| m.key != key) {
                p.maps = None;
                match build_maps(dc, key) {
                    Ok(m) => p.maps = Some(m),
                    Err(e) => {
                        // a pass that has begun is closed first, so the next frame can draw
                        if began {
                            let _ = dc.EndDraw(None, None);
                            dc.SetTarget(None);
                        }
                        return Err(e);
                    }
                }
            }
            let Some(m) = p.maps.as_ref() else { continue };
            // the maps' corner in the small picture, centred on the piece
            let cx = (wl as f32 + p.shape[0] + p.shape[2] * 0.5 - gpu.origin.0 as f32) / DOWN;
            let cy = (wt as f32 + p.shape[1] + p.shape[3] * 0.5 - gpu.origin.1 as f32) / DOWN;
            let (x, y) = (cx - m.size.0 * 0.5, cy - m.size.1 * 0.5);
            // the part of the screen it covers, kept inside the frame (what lies past the screen's edge stays clear)
            let s0 = (x * DOWN, y * DOWN, (x + m.size.0) * DOWN, (y + m.size.1) * DOWN);
            let s1 = (s0.0.max(0.0), s0.1.max(0.0), s0.2.min(fw), s0.3.min(fh));
            if s1.2 <= s1.0 || s1.3 <= s1.1 {
                continue;
            }
            areas.push(s1);
            let from = D2D_RECT_F { left: s1.0, top: s1.1, right: s1.2, bottom: s1.3 };
            let to = D2D_RECT_F {
                left: (s1.0 - s0.0) / DOWN,
                top: (s1.1 - s0.1) / DOWN,
                right: (s1.2 - s0.0) / DOWN,
                bottom: (s1.3 - s0.1) / DOWN,
            };
            // everything in one drawing pass (the target can change while drawing): one hand-over to the
            // graphics card per frame instead of one per piece
            if !began {
                dc.BeginDraw();
                began = true;
            }
            // (a widget's own glass looks at the picture without the widgets)
            let src: &ID2D1Bitmap1 = match &still {
                Some(s) if is_widget(p.hwnd) => s,
                _ => src,
            };
            dc.SetTarget(&m.crop);
            dc.Clear(Some(&CLEAR));
            // (past the screen's edge the edge's own pixels carry on: nothing empty is bent in or frosted)
            if s1 != s0 {
                let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
                    extendModeX: D2D1_EXTEND_MODE_CLAMP,
                    extendModeY: D2D1_EXTEND_MODE_CLAMP,
                    interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
                };
                let sid = src.as_raw() as usize;
                if edge.as_ref().map_or(true, |e| e.0 != sid) {
                    edge = dc.CreateBitmapBrush(src, Some(&props), None).ok().map(|b| (sid, b));
                }
                if let Some((_, brush)) = edge.clone() {
                    brush.SetTransform(&windows_numerics::Matrix3x2 {
                        M11: 1.0 / DOWN,
                        M12: 0.0,
                        M21: 0.0,
                        M22: 1.0 / DOWN,
                        M31: -s0.0 / DOWN,
                        M32: -s0.1 / DOWN,
                    });
                    dc.FillRectangle(&D2D_RECT_F { left: 0.0, top: 0.0, right: m.size.0, bottom: m.size.1 }, &brush);
                }
            }
            dc.DrawBitmap(src, Some(&to), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, Some(&from), None);
            let frost = f32::from(u8::from(frost_on(p.style)));
            jobs.push((*pk, Vector2 { X: x, Y: y }, m.crop.as_raw() as usize, [m.blur, m.sat, m.scale, p.op, frost]));
            if p.hwnd == probe_hwnd {
                let area = (s1.2 - s1.0) * (s1.3 - s1.1);
                if probe_from.map_or(true, |f| area > f.0) {
                    probe_from = Some((area, from));
                }
            }
        }
        if !began {
            return Ok(());
        }
        // twice a second: the screen behind the looked-at glass, shrunk to 4 x 4 (read after this frame)
        let due = PROBE_AT.with(|t| t.get().map_or(true, |a| a.elapsed().as_millis() >= 500));
        let probed = match probe_from {
            Some((_, from)) if due => probe_target(dc).inspect(|small| {
                dc.SetTarget(small);
                dc.Clear(Some(&CLEAR));
                let to = D2D_RECT_F { left: 0.0, top: 0.0, right: 4.0, bottom: 4.0 };
                dc.DrawBitmap(src, Some(&to), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, Some(&from), None);
            }),
            _ => None,
        };
        dc.SetTarget(&gpu.target);
        dc.Clear(Some(&CLEAR));
        jobs.sort_by_key(|j| j.0);
        let lite = LITE.load(std::sync::atomic::Ordering::Relaxed);
        if gpu.lite.get() != lite {
            gpu.frosted.SetInput(0, if lite { &gpu.bend0_img } else { &gpu.sum_img }, true);
            gpu.fscale.SetInput(0, if lite { &gpu.frost_lo } else { &gpu.frost_hi }, true);
            gpu.lite.set(lite);
        }
        let single = jobs.len() == 1;
        for (_, at, id, nums) in &jobs {
            let [m_blur, m_sat, m_scale, m_op, m_frost] = *nums;
            let _ = gpu.lum.SetValue(0, D2D1_PROPERTY_TYPE_MATRIX_5X4, &frost_bytes(m_frost > 0.5));
            let _ = set_f32(&gpu.blur, 0, m_blur * blur_k());
            // (the light blur under a fading piece is never stronger than the piece's own)
            let _ = set_f32(&gpu.blur_light, 0, (m_blur * blur_k() * 0.35).min(BLUR));
            let _ = gpu.sat.SetValue(0, D2D1_PROPERTY_TYPE_MATRIX_5X4, &look_bytes(m_sat));
            let mk = mat_factor(m_op);
            for (ch, b) in gpu.bends.iter().enumerate() {
                // (lighter mode: the one bend takes the middle colour's strength)
                let k = if lite && ch == 0 { 1.0 } else { ch as f32 };
                let _ = set_f32(b, 0, m_scale * mk * (1.0 + split() * k));
            } // the same single piece as last frame: the effects are already set up for it
            if !(single && gpu.last.get() == *id) {
                let Some(m) = pieces.values().filter_map(|p| p.maps.as_ref()).find(|m| m.crop.as_raw() as usize == *id)
                else {
                    continue;
                };
                gpu.blur.SetInput(0, &m.crop_img, true);
                gpu.blur_light.SetInput(0, &m.crop_img, true);
                gpu.hp_a.SetInput(0, &m.crop_img, true);
                gpu.hp_b.SetInput(0, &m.crop_img, true);
                gpu.blur_fade.SetInput(1, &m.grad, true);
                for b in gpu.bends.iter() {
                    b.SetInput(1, &m.disp, true);
                }
                gpu.fade.SetInput(1, &m.mask, true);
                gpu.last.set(if single { *id } else { 0 });
            }
            dc.DrawImage(&gpu.out, Some(at), None, D2D1_INTERPOLATION_MODE_LINEAR, D2D1_COMPOSITE_MODE_SOURCE_OVER);
        }
        let drawn = dc.EndDraw(None, None);
        dc.SetTarget(None);
        drawn?;
        *AREAS.lock().unwrap_or_else(|p| p.into_inner()) = areas;
        let _ = gpu.swapchain.Present(0, DXGI_PRESENT_DO_NOT_WAIT);
        if let Some(small) = probed {
            read_probe(&small);
        }
        Ok(())
    }
}

/// The maps for a shape: for each small pixel, how far past the rim it looks for its colour, and how much of the
/// bent picture shows (all of it at the rim, fading to none where the band ends, so it melts into Windows' own
/// blur). The edge is shaped like a rounded glass rim seen from above: flat (no bend) where the band starts, curving
/// ever faster toward the edge, so what lies past the rim is squeezed into a thin sliver right at it.
fn build_maps(dc: &ID2D1DeviceContext, key: [i32; 6]) -> Result<Maps> {
    // the results fading down (1 gently, 2 to a light blur), and the style under it
    let fade = (key[4] / 16) % 4;
    let extra = ((key[4] / 64) % 64) as f32 / 10.0;
    let bottom = (key[4] >> 21) & 1 == 1;
    // (how much the bottom stretches: 0 = it refracts like the other edges)
    let sk = ((key[4] >> 23) & 31) as f32 / 20.0;
    let light = (key[4] >> 22) & 1 == 1;
    let k4 = key[4] % 16;
    let f_end = if fade >= 2 { 0.0 } else { 0.30 };
    // past the edge (Apple's way) or inside the glass
    let way = if k4 == 0 || k4 == 4 || k4 == 8 { -1.0 } else { 1.0 };
    // the launcher's own blur: the live picture covers the whole piece (its rim still bends as usual)
    // (the light glass brings the app's own blur with it, whatever the piece)
    let cover = k4 >= 4 || light;
    // like Apple's Control Center buttons: the rim turns what it shows round (the top to the right, the bottom to
    // the left) and pulls in what lies past the sides. That is not the same in all four quarters, so it is worked out
    // for every pixel; the other ways are mirrored from one quarter.
    let twist = k4 == 2 || k4 == 7 || k4 == 9;
    // (the Control Center's frosted glass: a medium blur, and only a thin, gentle band at the edge bends)
    let cc = k4 == 8 || k4 == 9;
    // (the clear look: Wacos's refraction on the Control Center's glass)
    // (the clear look: the launcher too, its own blur and bottom stretch kept)
    let clear = (cc || k4 == 4 || k4 == 5 || k4 == 7) && CLEAR_BEND.load(std::sync::atomic::Ordering::Relaxed);
    // (the clear look: what lies inside is squeezed in toward the edge, the bend following the glass's curve, so lines lean
    // toward the nearest corner; no twist)
    let way = if clear { -1.0 } else { way };
    let twist = twist && !clear;
    // the Siri orb: a glass ball; the whole disc shows what is behind it upside down
    let orb = k4 == 3;
    // (the rim's curve: Snell's law, from the Glass settings; the old rounded curve until they have been read)
    let lut = *SNELL.lock().unwrap_or_else(|p| p.into_inner());
    let bend = |k: f32| match &lut {
        Some(l) => {
            let x = k.clamp(0.0, 1.0) * 64.0;
            let i = (x as usize).min(63);
            l[i] + (l[i + 1] - l[i]) * (x - i as f32)
        }
        None => 0.5 * k * k + 0.5 * rim(k),
    };
    // (a piece that fades down is not the same top and bottom)
    let mirror = false;
    let (w, h) = (key[0].max(1) as f32, key[1].max(1) as f32);
    let rad = (key[2].max(0) as f32).min(w.min(h) * 0.5);
    let amt = key[3].max(0) as f32 / 50.0;
    // the rim's width (screen pixels) and bend depth, from the settings
    let band_px = ((key[5] / 10_000) % 1000).max(1) as f32;
    let pull_k = (key[5] / 10_000_000).max(1) as f32 / 10.0;
    let band = if way > 0.0 {
        ((w.min(h) * DOWN * BAND_SHARE).min(band_px) / DOWN).max(1.0)
    } else {
        ((w.min(h) * DOWN * STRETCH_SHARE).min(band_px * 1.5) / DOWN).max(1.0)
    };
    // (the launcher: only a thin band at the edge bends, about 10 screen pixels, as in macOS 27)
    let band = if bottom || cc { band.min(22.0 / DOWN).max(1.0) } else { band };
    // (the clear look: an 18 px band, or a quarter of a small piece)
    let band = if clear {
        // (a fifth of the piece, at most a fifth of a Control Center button)
        let cap = f32::from_bits(CLEAR_BAND.load(std::sync::atomic::Ordering::Relaxed)) / DOWN;
        // (thick glass: the band grows with the piece's size, as thicker glass bends deeper: a small button (about
        // 80 dips) keeps about the old band, a card about 1.4 times it, a big panel up to 1.9 times; a long thin piece
        // counts as up to four times as long as it is tall)
        let cap = if THICK.load(std::sync::atomic::Ordering::Relaxed) {
            let (lo, hi) = (w.min(h), w.max(h));
            let size = (lo * hi.min(4.0 * lo)).sqrt();
            cap * (size / (cap * 2.667).max(1.0)).powf(0.6).clamp(0.55, 1.9)
        } else {
            cap
        };
        cap.min(w.min(h) * 0.40).max(1.0)
    } else {
        band
    };
    // how much the inside bend stretches (1 = none); the rim then shows what lies (1 - 1/q) of the band inside
    let q = 1.0 + 3.0 * amt * (pull_k / 1.6);
    let q = if bottom || cc { 1.0 + (q - 1.0) * 1.1 } else { q };
    // (the clear look: squeezed hard toward the edge, so lines curve until they run along it)
    let q = if clear { q.max(4.0).min(4.0) } else { q };
    let reach = if orb {
        (w.min(h) * 0.5 * 1.9).max(0.5)
    } else if way > 0.0 {
        (amt * band * pull_k).max(0.5)
    } else {
        (band * (1.0 - 1.0 / q)).max(0.5)
    };
    // (and gently: half the bend)
    let reach = if bottom || cc { reach * 1.2 } else { reach };
    // (the clear look: room for the squeeze and its turn)
    // (the clear look: room for the squeeze, its lean and the corners' spread, so none of it is cut off)
    let reach = if clear { band * 1.3 } else { reach };
    // (the clear look: a plain squeeze, no turn)
    let shear_on = !orb && !twist;
    let gain = if shear_on { WARP_GAIN } else { 1.0 };
    // the range the displacements are stored in (a stronger bend and its turn reach farther than `reach`)
    let rng = if shear_on {
        reach * gain * 1.35
    } else if twist {
        reach * (2.4 + 0.9 * extra)
    } else {
        reach
    };
    // (Apple's Liquid Glass blur by place, in screen pixels: menus, bars and the dock 10, the Control Center 12, the orb
    // and the buttons 8, the launcher's own blur 8 to 15 along its slider)
    let blur_px = if light {
        2.0
    } else if cc {
        f32::from_bits(CC_BLUR.load(std::sync::atomic::Ordering::Relaxed))
    } else if orb || k4 == 6 {
        8.0
    } else if cover {
        // (the launcher's glass blurs strongly and smoothly, as in macOS 27)
        let lb = ((key[5] % 10_000) as f32 / 100.0).clamp(0.0, 1.0);
        if bottom {
            14.0 + 10.0 * lb
        } else {
            8.0 + 7.0 * lb
        }
    } else if twist {
        12.0
    } else {
        10.0
    };
    let blur_small = blur_px / DOWN;
    // (the bottom edge's stretch: the inside way's band)
    let sband = ((w.min(h) * DOWN * STRETCH_SHARE).min(band_px * 1.5) / DOWN).max(1.0);
    let rng = if bottom { rng.max(sband) } else { rng };
    let margin = (rng * (1.0 + 2.0 * 0.08) + 2.0).ceil();
    // a strong blur needs picture round the piece too, or its edges would fade
    let margin = margin.max((4.5 * blur_small + 2.0).ceil());
    let (cw, ch) = ((w + 2.0 * margin).ceil() as u32, (h + 2.0 * margin).ceil() as u32);
    let n = (cw * ch * 4) as usize;
    // where each pixel looks, in full precision (an 8-bit map would show steps when the pull is strong)
    let mut dispf = vec![0f32; n];
    let mut mask = vec![0u8; n];
    let mut grad = vec![255u8; n];
    let (hx, hy) = (w * 0.5, h * 0.5);
    let enc = |v: f32| -> f32 { (0.5 + v / (2.0 * rng)).clamp(0.0, 1.0) };
    // the shape is the same in all four quarters: one quarter is worked out and mirrored into the others (the
    // map is exactly the piece plus the same margin all round, so the mirrored pixels line up)
    let (rows, cols) = if mirror { (ch.div_ceil(2), cw.div_ceil(2)) } else { (ch, cw) };
    for j in 0..rows {
        let py = j as f32 + 0.5 - margin - hy;
        for i in 0..cols {
            let px = i as f32 + 0.5 - margin - hx;
            // signed distance to the rounded rectangle (below 0 inside) and the way out of it
            let (qx, qy) = (px.abs() - hx + rad, py.abs() - hy + rad);
            let (ox, oy) = (qx.max(0.0), qy.max(0.0));
            let outer = (ox * ox + oy * oy).sqrt();
            let d = outer + qx.max(qy).min(0.0) - rad;
            let (nx, ny) = if qx > 0.0 && qy > 0.0 {
                (ox / outer.max(1e-4), oy / outer.max(1e-4))
            } else if qx > qy {
                (1.0, 0.0)
            } else {
                (0.0, 1.0)
            };
            let (nx, ny) = (nx * px.signum(), ny * py.signum());
            // (which side this pixel is on: top / bottom, or left / right, and in between at the corners)
            let (rnx, rny) = (nx, ny);
            // LENS_CURVE: inside the glass the bend follows the glass's curve like a lens: it points away from the middle
            // along an ellipse the shape of the piece, so the sides curve too (words and lines bow as they near the ends),
            // not only straight out from the nearest edge
            // (the clear look: straight in from the nearest edge, so it fans round the corners by itself)
            let (nx, ny) = if way < 0.0 && !clear {
                let (ex, ey) = (px / (hx * hx), py / (hy * hy));
                let l = (ex * ex + ey * ey).sqrt().max(1e-6);
                (ex / l, ey / l)
            } else {
                (nx, ny)
            };
            // (the clear look: the bend turns smoothly round each corner, round a curve at least 1.5 bands across, instead
            // of flipping along the corner's diagonal)
            let (nx, ny) = if clear {
                let rr = rad.max(band * 1.5).min(hx.min(hy));
                let (sx, sy) = ((px.abs() - hx + rr).max(0.0), (py.abs() - hy + rr).max(0.0));
                let l = (sx * sx + sy * sy).sqrt();
                if l > 1e-4 {
                    (sx / l * px.signum(), sy / l * py.signum())
                } else {
                    (nx, ny)
                }
            } else {
                (nx, ny)
            };
            // 1 at the rim, 0 where the band ends
            let k = 1.0 - (-d / band).clamp(0.0, 1.0);
            // half a quarter circle (the rim's rounding, steep at the edge), half a gentle curve (so the bend
            // starts softly well inside the band, like Apple's)
            let pull = if way > 0.0 {
                reach * bend(k)
            } else {
                // inside the glass: what is shown at depth u (0 at the rim, 1 where the band ends) comes from
                // band * (1 - 1/q + u^q / q) inside the rim. It always moves the same way as the screen (nothing
                // folds over or mirrors), joins the flat middle smoothly, and stretches ever more toward the edge,
                // so words moving down stretch out and hang on at the rim before they are gone.
                let u = 1.0 - k;
                if clear {
                    // (the clear look: Snell's law through a squircle bevel, about (1 - depth)^3.5, scaled to just short of
                    // folding over, so it never creases; the pull is made 1.6 times stronger further on, hence / gain)
                    // (the thick look: a gentler curve that reaches further in, as a rounder lens)
                    let cexp = if THICK.load(std::sync::atomic::Ordering::Relaxed) { 2.8 } else { CLEAR_EXP };
                    band * CLEAR_RIM * (1.0 - u).powf(cexp) / gain
                } else {
                    band * ((1.0 - 1.0 / q) + u.powf(q) / q - u)
                }
            };
            let a = if orb || cover {
                (0.5 - d).clamp(0.0, 1.0)
            } else {
                k * k * (3.0 - 2.0 * k) * (0.5 - d).clamp(0.0, 1.0)
            };
            // fading down: with Notch-Land's own blur the strong blur thins toward the bottom (over a light one); with
            // Windows' blur the light live picture shows more and more toward the bottom
            let (a, g8) = if fade > 0 {
                let t = ((py + hy) / h).clamp(0.0, 1.0);
                let s = ((t - 0.1) / 0.9).clamp(0.0, 1.0);
                let strong = 1.0 - (1.0 - f_end) * s * s * (3.0 - 2.0 * s);
                if cover {
                    (a, (strong * 255.0 + 0.5) as u8)
                } else {
                    // (with Windows' blur too: the strong blur fades out toward the bottom, so the light one shows)
                    (a.max((1.0 - strong) * (0.5 - d).clamp(0.0, 1.0)), (strong * 255.0 + 0.5) as u8)
                }
            } else {
                (a, 255)
            };
            let a8 = (a * 255.0 + 0.5) as u8;
            let (vx, vy) = if orb {
                // a glass ball turns what is behind it upside down: each point looks through the middle to the
                // other side, nearer the middle in the centre and farther out toward the rim
                let big_r = hx.min(hy).max(1.0);
                let u = ((px * px + py * py).sqrt() / big_r).min(1.0);
                let m = 0.55 + 0.30 * u * u;
                (-px * (1.0 + m), -py * (1.0 + m))
            } else if twist {
                // straight in from past the edge all the way round, and hardest at the corners (where the normal points
                // out at 45 degrees), so what lies beyond a corner is drawn into it and stretched round the curve
                let corner = 2.0 * nx.abs() * ny.abs();
                // (the launcher's corners a little gentler than the Control Center's)
                let boost = 1.0 + (if bottom { 0.75 } else { 1.25 + extra }) * corner;
                (pull * nx * boost, pull * ny * boost)
            } else {
                {
                    // stronger, and turned as well: the picture behind the rim moves away from the middle of each
                    // edge (right on the right half of the top and the bottom, left on the left half, down on the lower
                    // half of each side, up on the upper half), the turn fading to nothing at the middle of the edge
                    // (so it joins smoothly)
                    let pull = pull * gain;
                    // (the clear look: no turn, only the fold)
                    let shear = if clear { 0.0 } else { pull * WARP_SHEAR };
                    let mid = {
                        // (the clear look: the full lean over the outer half of each edge)
                        let t = (py.abs() / (if clear { hy * 0.5 } else { hy }).max(1.0)).clamp(0.0, 1.0);
                        t * t * (3.0 - 2.0 * t)
                    };
                    {
                        // (across the top and the bottom: the right half turns right, the left half turns left)
                        let midx = {
                            let t = (px.abs() / (if clear { hx * 0.5 } else { hx }).max(1.0)).clamp(0.0, 1.0);
                            t * t * (3.0 - 2.0 * t)
                        };
                        let (bx, by) = (
                            way * nx * pull - shear * rny.abs() * px.signum() * midx,
                            way * ny * pull - shear * rnx.abs() * py.signum() * mid,
                        );
                        if clear {
                            // (the clear look: on the corner curves what is behind also spreads away from the middle of the
                            // corner, so a line running straight into a corner fans out along the rim instead of staying
                            // straight; nothing changes on the straight edges)
                            let cw = (2.0 * rnx.abs() * rny.abs() * 1.6).clamp(0.0, 1.0);
                            let arc = cw * cw * (3.0 - 2.0 * cw);
                            let (tx, ty) = (-rny, rnx);
                            let mt = (px.signum() * tx + py.signum() * ty) * std::f32::consts::FRAC_1_SQRT_2;
                            let s = CLEAR_SPREAD * pull * arc * mt * 2.0;
                            (bx + s * tx, by + s * ty)
                        } else {
                            (bx, by)
                        }
                    }
                }
            };
            // the bottom edge (0x40): what is inside stretches toward the edge as it leaves, so the words and their mirror
            // stretch and hang on before they part (the top and the sides keep Apple's way). The bottom left leans to the
            // left and the bottom right to the right, less and less toward the middle; how much a pixel belongs to the
            // bottom rather than a side is eased across the corner, so there is no seam
            let (vx, vy, a8) = if bottom && !orb && py > 0.0 {
                let side_t = (0.5 + (qy - qx) / (2.0 * sband.max(1.0))).clamp(0.0, 1.0);
                let wb = side_t * side_t * (3.0 - 2.0 * side_t) * sk.clamp(0.0, 1.0);
                if wb <= 0.0 {
                    (vx, vy, a8)
                } else {
                    let ks = 1.0 - (-d / sband).clamp(0.0, 1.0);
                    let u = 1.0 - ks;
                    let sp = sband * ((1.0 - 1.0 / q) + u.powf(q) / q - u);
                    let sa = if cover {
                        (0.5 - d).clamp(0.0, 1.0)
                    } else {
                        ks * ks * (3.0 - 2.0 * ks) * (0.5 - d).clamp(0.0, 1.0)
                    };
                    let fan = -(px / hx.max(1.0)).clamp(-1.0, 1.0) * 0.6;
                    let a2 = a8 as f32 / 255.0 * (1.0 - wb) + sa * wb;
                    (vx * (1.0 - wb) + sp * fan * wb, vy * (1.0 - wb) - sp * wb, (a2 * 255.0 + 0.5) as u8)
                }
            } else {
                (vx, vy, a8)
            };
            let copies = if mirror { 2 } else { 1 };
            for &(jj, fy) in [(j, 1.0), (ch - 1 - j, -1.0)].iter().take(copies) {
                for &(ii, fx) in [(i, 1.0), (cw - 1 - i, -1.0)].iter().take(copies) {
                    let o = ((jj * cw + ii) * 4) as usize;
                    dispf[o] = enc(fx * vx);
                    dispf[o + 1] = enc(fy * vy);
                    dispf[o + 2] = 0.0;
                    dispf[o + 3] = 1.0;
                    mask[o..o + 4].copy_from_slice(&[a8; 4]);
                    grad[o..o + 4].copy_from_slice(&[g8; 4]);
                }
            }
        }
    }
    unsafe {
        let size = D2D_SIZE_U { width: cw, height: ch };
        let plain = props(D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BITMAP_OPTIONS_NONE);
        let mut fprops = props(D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BITMAP_OPTIONS_NONE);
        fprops.pixelFormat.format = DXGI_FORMAT_R32G32B32A32_FLOAT;
        let disp_b = match dc.CreateBitmap(size, Some(dispf.as_ptr() as *const _), cw * 16, &fprops) {
            Ok(b) => b,
            Err(_) => {
                // this graphics card cannot take it: the same map in 8 bits (blue, green, red, alpha)
                let mut d8 = vec![0u8; n];
                for (px, f) in d8.chunks_exact_mut(4).zip(dispf.chunks_exact(4)) {
                    px.copy_from_slice(&[0, (f[1] * 255.0).round() as u8, (f[0] * 255.0).round() as u8, 255]);
                }
                dc.CreateBitmap(size, Some(d8.as_ptr() as *const _), cw * 4, &plain)?
            }
        };
        let mask_b = dc.CreateBitmap(size, Some(mask.as_ptr() as *const _), cw * 4, &plain)?;
        let grad_b = dc.CreateBitmap(size, Some(grad.as_ptr() as *const _), cw * 4, &plain)?;
        let crop = dc.CreateBitmap(size, None, 0, &props(D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BITMAP_OPTIONS_TARGET))?;
        Ok(Maps {
            key,
            made: Instant::now(),
            size: (cw as f32, ch as f32),
            crop_img: crop.cast()?,
            blur: blur_small,
            // (the clear look: the rich colour of the recording)
            sat: if light || clear { 1.8 } else { 1.3 },
            crop,
            disp: disp_b.cast()?,
            mask: mask_b.cast()?,
            grad: grad_b.cast()?,
            scale: 2.0 * rng,
        })
    }
}

/// The rim's curve, 0 where the band starts to 1 at the edge: the drop of a quarter circle, eased just short of the
/// vertical at the very edge so the last pixel does not shimmer.
fn rim(k: f32) -> f32 {
    const EDGE: f32 = 0.97;
    let top = 1.0 - (1.0 - EDGE * EDGE).sqrt();
    let x = (k * EDGE).min(EDGE);
    (1.0 - (1.0 - x * x).max(0.0).sqrt()) / top
}

/// Still wanted? (a window that shows has bent glass) It stops a second after it is not.
unsafe extern "system" fn check(_h: HWND, _m: u32, _id: usize, _t: u32) {
    let mut g = match SHARED.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        // (busy drawing: the glass is in use; look again next time)
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    let s = g.get_or_insert_with(Shared::default);
    apply_pending(s);
    let wanted = s.pieces.values().any(|p| IsWindowVisible(HWND(p.hwnd as *mut _)).as_bool());
    drop(g);
    if wanted {
        UNUSED.with(|u| u.set(None));
        // a window made since the start is left out of the picture too
        exclude_own(true);
        return;
    }
    let since = UNUSED.with(|u| u.get()).unwrap_or_else(Instant::now);
    UNUSED.with(|u| u.set(Some(since)));
    if since.elapsed().as_secs_f32() > IDLE_S {
        stop_capture();
    }
}

/// Stops the capture and gives its memory back (Notch-Land's windows show in screen captures again).
fn stop_capture() {
    let t = TIMER.with(|t| t.replace(0));
    if t != 0 {
        unsafe {
            let _ = KillTimer(None, t);
        }
    }
    SURFACE.with(|s| *s.borrow_mut() = None);
    UNUSED.with(|u| u.set(None));
    let gpu = with(|s| {
        // the maps belong to the device that goes away
        for p in s.pieces.values_mut() {
            p.maps = None;
        }
        s.gpu.take()
    });
    if let Some(g) = gpu {
        let _ = g.session.Close();
        let _ = g.pool.Close();
        drop(g);
        exclude_own(false);
        crate::log!("glass bend: live picture stopped");
    }
}

/// Notch-Land's windows left out of screen captures (`true`) or back in them (`false`). Only the windows this
/// left out are let back in: a window that was already out (the desktop widgets keep themselves out so their glass
/// sees only the wallpaper; "hide from screen capture" in the settings) is never touched.
fn exclude_own(on: bool) {
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let on = lp.0 != 0;
        if on && !HIDDEN.with(|s| s.borrow().contains(&(h.0 as isize))) {
            let mut aff = 0u32;
            if GetWindowDisplayAffinity(h, &mut aff).is_ok() && aff != WDA_NONE.0 {
                return BOOL(1);
            }
        }
        let changed = HIDDEN.with(|s| {
            let mut s = s.borrow_mut();
            if on {
                s.insert(h.0 as isize)
            } else {
                s.remove(&(h.0 as isize))
            }
        });
        if changed {
            let _ = SetWindowDisplayAffinity(h, if on { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
        } else if on {
            // already on the list, but if something put it back into captures (the launcher did, closing), it is
            // left out again
            let mut aff = 0u32;
            if GetWindowDisplayAffinity(h, &mut aff).is_ok() && aff == WDA_NONE.0 {
                let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
            }
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(each), LPARAM(on as isize));
    }
    if !on {
        HIDDEN.with(|s| s.borrow_mut().clear());
    }
}
