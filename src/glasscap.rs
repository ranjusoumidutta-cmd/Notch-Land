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
pub const DOWN: f32 = 3.0;
/// The light blur on the picture (in its small pixels), so it matches the soft glass and shows no stair-steps.
const BLUR: f32 = 1.2;
/// The Siri orb is Apple's clear glass: hardly blurred at all, only bent.
const ORB_BLUR: f32 = 0.6;
/// The band at the rim that bends is at most this share of the piece's shorter side (its width is a setting).
const BAND_SHARE: f32 = 0.5;
/// Inside the glass the band is half as wide again (at most this share of the shorter side), so what moves toward
/// the edge has room to stretch out before it is gone.
const STRETCH_SHARE: f32 = 0.5;
/// How much farther blue reaches than red (green halfway), for the faint rainbow at the rim.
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
}

/// Made once for a shape (in small pixels): the picture under it with a margin, where each pixel takes its colour
/// from, and how much of the bent picture shows.
struct Maps {
    key: [i32; 6],
    size: (f32, f32),
    crop: ID2D1Bitmap1,
    crop_img: ID2D1Image,
    /// How much the picture under it is blurred (its small pixels).
    blur: f32,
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
    /// The results' blur fading down: a light blur of the same picture, and the strong blur faded by a top-to-bottom
    /// mask before it is laid over the light one (a piece that does not fade has a full mask: only the strong one).
    blur_light: ID2D1Effect,
    blur_fade: ID2D1Effect,
    /// One displacement per colour (red, green, blue), each reaching a little farther: the rainbow at the rim.
    bends: [ID2D1Effect; 3],
    fade: ID2D1Effect,
    out: ID2D1Image,
    origin: (i32, i32),
    /// The live picture's buffer as Direct2D draws into it (made once: buffer 0 is always the one to draw into).
    target: ID2D1Bitmap1,
    /// The frame's picture as Direct2D reads it, with the buffer it wraps: Windows keeps handing over the same
    /// buffer (the pool holds one), so it is made once instead of every frame.
    shot: RefCell<Option<(usize, ID2D1Bitmap1)>>,
    /// The piece the effects were last set up for (its maps), so one piece on screen is not set up every frame.
    last: Cell<usize>,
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
    f(g.get_or_insert_with(Shared::default))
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
    PROBE_HWND.store(hwnd, std::sync::atomic::Ordering::Relaxed);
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

/// Called once the pieces have been placed for a frame: when one of them changed, the live picture is made again from the
/// last picture of the screen (no new one comes while the screen stands still), so no piece keeps showing the picture of
/// where it was a moment ago.
pub fn flush() {
    if !DIRTY.swap(false, std::sync::atomic::Ordering::Relaxed) || !running() {
        return;
    }
    let mut g = SHARED.lock().unwrap_or_else(|p| p.into_inner());
    let Some(s) = g.as_mut() else { return };
    let Shared { gpu, pieces } = s;
    let Some(gpu) = gpu.as_ref() else { return };
    let _ = draw(gpu, pieces, None);
}

pub fn place(root: usize, idx: usize, shape: Option<[f32; 6]>, style: u8) {
    DIRTY.store(true, std::sync::atomic::Ordering::Relaxed);
    let Some(hwnd) = ROOTS.with(|r| r.borrow().get(&root).copied()) else {
        return;
    };
    if shape.is_some() {
        hide_from_capture(HWND(hwnd as *mut _));
    }
    with(|s| match shape {
        Some(sh) => {
            let p = s.pieces.entry((root, idx)).or_insert(Piece { hwnd, shape: sh, style, maps: None });
            p.hwnd = hwnd;
            p.style = style;
            p.shape = sh;
        }
        None => {
            s.pieces.remove(&(root, idx));
        }
    });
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
        let fade = dc.CreateEffect(&CLSID_D2D1AlphaMask)?;
        fade.SetInput(0, &output(&sum)?, true);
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
                blur_light,
                blur_fade,
                bends,
                fade,
                out,
                origin: (m.left, m.top),
                target,
                shot: RefCell::new(None),
                last: Cell::new(0),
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

/// A new frame (on Windows' capture thread): the picture under each piece of glass, bent, into the live picture.
fn on_frame() {
    let mut g = SHARED.lock().unwrap_or_else(|p| p.into_inner());
    let Some(s) = g.as_mut() else { return };
    let Shared { gpu, pieces } = s;
    let Some(gpu) = gpu.as_ref() else { return };
    let Ok(frame) = gpu.pool.TryGetNextFrame() else { return };
    let _ = draw(gpu, pieces, Some(&frame));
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
    let out = i32::from(OUTWARD.load(std::sync::atomic::Ordering::Relaxed));
    let fade = 16 * i32::from(style >> 4);
    let style = style & 15;
    [
        (sh[2] / DOWN).round() as i32,
        (sh[3] / DOWN).round() as i32,
        (sh[4] / DOWN).round() as i32,
        (sh[5] * 50.0).round() as i32,
        // 0 / 1 the usual way (inside / Apple's), 2 Control Center, 3 the orb, 4 / 5 the launcher's own blur;
        // above that, 16 / 32 the results fading down (gently / to a light blur)
        fade + match style {
            2 | 3 => i32::from(style),
            4 => 4 + out,
            // a button's lens: its own blur, bent inside the edge
            6 => 6,
            _ => out,
        },
        // how much the launcher's own blur blurs (in hundredths)
        // (and, above that, the glass's rim width and bend depth: a change makes the maps again)
        (if style == 4 {
            (launcher_blur() * 100.0).round() as i32
        } else if style == 6 {
            BTN_BLUR
        } else {
            0
        }) + 10_000 * (glass_band().round() as i32)
            + 10_000_000 * ((glass_pull() * 10.0).round() as i32),
    ]
}

fn draw(gpu: &Gpu, pieces: &mut HashMap<(usize, usize), Piece>, frame: Option<&Direct3D11CaptureFrame>) -> Result<()> {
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
        let full = src.GetPixelSize();
        let (fw, fh) = (full.width as f32, full.height as f32);
        // the biggest piece of the looked-at window: the part of the screen it covers
        let probe_hwnd = PROBE_HWND.load(std::sync::atomic::Ordering::Relaxed);
        let mut probe_from: Option<(f32, D2D_RECT_F)> = None;
        // where each window is (looked up once per window; there are only a few)
        let mut wins: Vec<(isize, Option<(i32, i32)>)> = Vec::with_capacity(4);
        let mut jobs: Vec<(Vector2, usize)> = Vec::with_capacity(pieces.len());
        let mut began = false;
        for p in pieces.values_mut() {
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
            if p.maps.as_ref().map_or(true, |m| m.key != key) {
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
            dc.SetTarget(&m.crop);
            dc.Clear(Some(&CLEAR));
            dc.DrawBitmap(src, Some(&to), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, Some(&from), None);
            jobs.push((Vector2 { X: x, Y: y }, m.crop.as_raw() as usize));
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
        let single = jobs.len() == 1;
        for (at, id) in &jobs {
            // the same single piece as last frame: the effects are already set up for it
            if !(single && gpu.last.get() == *id) {
                let Some(m) = pieces.values().filter_map(|p| p.maps.as_ref()).find(|m| m.crop.as_raw() as usize == *id)
                else {
                    continue;
                };
                let _ = set_f32(&gpu.blur, 0, m.blur);
                gpu.blur.SetInput(0, &m.crop_img, true);
                gpu.blur_light.SetInput(0, &m.crop_img, true);
                gpu.blur_fade.SetInput(1, &m.grad, true);
                for (ch, b) in gpu.bends.iter().enumerate() {
                    let _ = set_f32(b, 0, m.scale * (1.0 + SPLIT * ch as f32));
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
    let fade = key[4] / 16;
    let k4 = key[4] % 16;
    let f_end = if fade >= 2 { 0.12 } else { 0.55 };
    // past the edge (Apple's way) or inside the glass
    let way = if k4 == 0 || k4 == 4 { -1.0 } else { 1.0 };
    // the launcher's own blur: the live picture covers the whole piece (its rim still bends as usual)
    let cover = k4 >= 4;
    // like Apple's Control Center buttons: the rim turns what it shows round (the top to the right, the bottom to
    // the left) and pulls in what lies past the sides. That is not the same in all four quarters, so it is worked out
    // for every pixel; the other ways are mirrored from one quarter.
    let twist = k4 == 2;
    // the Siri orb: a glass ball; the whole disc shows what is behind it upside down
    let orb = k4 == 3;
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
    // how much the inside bend stretches (1 = none); the rim then shows what lies (1 - 1/q) of the band inside
    let q = 1.0 + 3.0 * amt * (pull_k / 1.6);
    let reach = if orb {
        (w.min(h) * 0.5 * 1.9).max(0.5)
    } else if way > 0.0 {
        (amt * band * pull_k).max(0.5)
    } else {
        (band * (1.0 - 1.0 / q)).max(0.5)
    };
    let shear_on = !orb && !twist;
    let gain = if shear_on { WARP_GAIN } else { 1.0 };
    // the range the displacements are stored in (a stronger bend and its turn reach farther than `reach`)
    let rng = if shear_on { reach * gain * 1.35 } else { reach };
    let margin = (rng * (1.0 + 2.0 * SPLIT) + 2.0).ceil();
    // a strong blur needs picture round the piece too, or its edges would fade
    let margin =
        if cover { margin.max((2.0 * (0.3 + 12.0 * (key[5] % 10_000) as f32 / 100.0) + 2.0).ceil()) } else { margin };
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
            let (nx, ny) = if way < 0.0 {
                let (ex, ey) = (px / (hx * hx), py / (hy * hy));
                let l = (ex * ex + ey * ey).sqrt().max(1e-6);
                (ex / l, ey / l)
            } else {
                (nx, ny)
            };
            // 1 at the rim, 0 where the band ends
            let k = 1.0 - (-d / band).clamp(0.0, 1.0);
            // half a quarter circle (the rim's rounding, steep at the edge), half a gentle curve (so the bend
            // starts softly well inside the band, like Apple's)
            let pull = if way > 0.0 {
                reach * (0.5 * k * k + 0.5 * rim(k))
            } else {
                // inside the glass: what is shown at depth u (0 at the rim, 1 where the band ends) comes from
                // band * (1 - 1/q + u^q / q) inside the rim. It always moves the same way as the screen (nothing
                // folds over or mirrors), joins the flat middle smoothly, and stretches ever more toward the edge,
                // so words moving down stretch out and hang on at the rim before they are gone.
                let u = 1.0 - k;
                band * ((1.0 - 1.0 / q) + u.powf(q) / q - u)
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
                    (a.max((1.0 - strong) * (0.5 - d).clamp(0.0, 1.0)), 255)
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
                // along the rim (clockwise) at the top and bottom, straight out at the sides
                let (ax, ay) = (nx.abs(), ny.abs());
                (pull * (nx * ax + ny * ay), pull * (ny * ax - nx * ay))
            } else {
                {
                    // stronger, and turned as well: the picture behind the rim moves away from the middle of each
                    // edge (right on the right half of the top and the bottom, left on the left half, down on the lower
                    // half of each side, up on the upper half), the turn fading to nothing at the middle of the edge
                    // (so it joins smoothly)
                    let pull = pull * gain;
                    let shear = pull * WARP_SHEAR;
                    let mid = {
                        let t = (py.abs() / hy.max(1.0)).clamp(0.0, 1.0);
                        t * t * (3.0 - 2.0 * t)
                    };
                    {
                        // (across the top and the bottom: the right half turns right, the left half turns left)
                        let midx = {
                            let t = (px.abs() / hx.max(1.0)).clamp(0.0, 1.0);
                            t * t * (3.0 - 2.0 * t)
                        };
                        (
                            way * nx * pull - shear * rny.abs() * px.signum() * midx,
                            way * ny * pull - shear * rnx.abs() * py.signum() * mid,
                        )
                    }
                }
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
            size: (cw as f32, ch as f32),
            crop_img: crop.cast()?,
            blur: if orb {
                ORB_BLUR
            } else if cover {
                // from a light frost to as blurred as Windows' strongest (in small pixels)
                0.3 + 12.0 * (key[5] % 10_000) as f32 / 100.0
            } else {
                BLUR
            },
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
    let wanted = with(|s| s.pieces.values().any(|p| IsWindowVisible(HWND(p.hwnd as *mut _)).as_bool()));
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
