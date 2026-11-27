//! The genie effect, as on a Mac: a window that is minimized pours down into its icon in the dock, narrowing
//! toward it like sand in an hourglass; clicking the icon pours it back out (the window is put back when it has
//! arrived, so the real window takes over from the picture without a jump).
//!
//! How, and why it costs next to nothing: Windows' own picture of the window (the one the taskbar previews use)
//! is shown in 24 thin horizontal slices on a see-through window over the screen; each frame only moves and sizes
//! those slices, and Windows' compositor draws them on the graphics card. Nothing is copied or painted here, and
//! nothing runs between minimizes.
//!
//! While it is on, Windows' own minimize animation is switched off for this session (only for as long as Notch-Land
//! runs: it is put back when Notch-Land quits or the effect is turned off, and Windows forgets the change at sign
//! out anyway).

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};
use std::time::Instant;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetSystemMetrics, GetWindowLongW, GetWindowPlacement, GetWindowThreadProcessId,
    IsIconic, KillTimer, RegisterClassExW, SetTimer, SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_TOPMOST,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SW_HIDE, SW_RESTORE, WINDOWPLACEMENT, WINEVENT_OUTOFCONTEXT, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

/// How long the window takes to pour into the dock (seconds), and in how many slices.
const DUR: f32 = 0.55;
/// The window is cut into slices about this many pixels tall (so the curve of its sides is smooth, not steps),
/// at least and at most this many.
const SLICE_PX: i32 = 10;
const SLICES_MIN: usize = 32;
const SLICES_MAX: usize = 96;
const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x0016;

static ON: AtomicBool = AtomicBool::new(false);
/// Windows' own minimize animation before Notch-Land changed it (-1: not changed).
static ORIG_ANIM: AtomicI32 = AtomicI32::new(-1);

// Windows' compositor (DWM) and the system settings, declared here with exactly the types Windows uses.
#[repr(C)]
#[allow(dead_code)]
#[derive(Clone, Copy, Default)]
struct WinRect {
    l: i32,
    t: i32,
    r: i32,
    b: i32,
}

#[repr(C)]
#[allow(dead_code)]
#[derive(Clone, Copy, Default)]
struct ThumbProps {
    flags: u32,
    dest: WinRect,
    src: WinRect,
    opacity: u8,
    visible: i32,
    client_only: i32,
}

#[repr(C)]
#[allow(dead_code)]
#[derive(Clone, Copy, Default)]
struct Size {
    cx: i32,
    cy: i32,
}

#[repr(C)]
#[allow(dead_code)]
struct AnimInfo {
    size: u32,
    min_animate: i32,
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmRegisterThumbnail(dest: *mut c_void, src: *mut c_void, id: *mut isize) -> i32;
    fn DwmUnregisterThumbnail(id: isize) -> i32;
    fn DwmUpdateThumbnailProperties(id: isize, props: *const ThumbProps) -> i32;
    fn DwmQueryThumbnailSourceSize(id: isize, size: *mut Size) -> i32;
}

#[link(name = "user32")]
extern "system" {
    #[link_name = "SystemParametersInfoW"]
    fn spi(action: u32, param: u32, pv: *mut c_void, ini: u32) -> i32;
}

const TNP_DEST: u32 = 0x1;
const TNP_SRC: u32 = 0x2;
const TNP_OPACITY: u32 = 0x4;
const TNP_VISIBLE: u32 = 0x8;
const SPI_GETANIMATION: u32 = 0x0048;
const SPI_SETANIMATION: u32 = 0x0049;

struct Run {
    thumbs: Vec<isize>,
    start: Instant,
    /// The window where it was (pixels, relative to the overlay), Windows' picture's size, where it goes and the
    /// icon's size there.
    from: (f32, f32, f32, f32),
    src: (i32, i32),
    to: (f32, f32, f32),
    /// Pouring back out of the dock (the window is put back at the end), and when it was put back.
    reverse: Option<(HWND, Option<Instant>)>,
}

thread_local! {
    static OVERLAY: Cell<isize> = const { Cell::new(0) };
    static ORIGIN: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    static RUN: RefCell<Option<Run>> = const { RefCell::new(None) };
    static HOOK: Cell<isize> = const { Cell::new(0) };
}

/// Turns the effect on or off (from the settings; called on the app's thread at start and when settings change).
pub fn configure(on: bool) {
    ON.store(on, Relaxed);
    if on {
        if HOOK.with(|h| h.get()) == 0 {
            let hook = unsafe {
                SetWinEventHook(
                    EVENT_SYSTEM_MINIMIZESTART,
                    EVENT_SYSTEM_MINIMIZESTART,
                    None,
                    Some(on_minimize),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            HOOK.with(|h| h.set(hook.0 as isize));
        }
        set_windows_anim(false);
    } else {
        set_windows_anim(true);
    }
}

/// Puts Windows' own minimize animation back (when Notch-Land quits).
pub fn shutdown() {
    finish();
    set_windows_anim(true);
}

/// Windows' minimize animation off (`false`, the old setting kept) or back as it was (`true`). Only for this
/// session: nothing is written to the user's settings.
fn set_windows_anim(restore: bool) {
    unsafe {
        let mut ai = AnimInfo { size: std::mem::size_of::<AnimInfo>() as u32, min_animate: 0 };
        if restore {
            let orig = ORIG_ANIM.swap(-1, Relaxed);
            if orig >= 0 {
                ai.min_animate = orig;
                spi(SPI_SETANIMATION, ai.size, &mut ai as *mut _ as *mut c_void, 0);
            }
        } else {
            if ORIG_ANIM.load(Relaxed) < 0 && spi(SPI_GETANIMATION, ai.size, &mut ai as *mut _ as *mut c_void, 0) != 0 {
                ORIG_ANIM.store(ai.min_animate, Relaxed);
            }
            ai.min_animate = 0;
            spi(SPI_SETANIMATION, ai.size, &mut ai as *mut _ as *mut c_void, 0);
        }
    }
}

unsafe extern "system" fn on_minimize(_h: HWINEVENTHOOK, _e: u32, hwnd: HWND, obj: i32, _c: i32, _t: u32, _ms: u32) {
    // only whole windows (OBJID_WINDOW), never Notch-Land's own, never tool windows
    if obj != 0 || hwnd.0.is_null() || !ON.load(Relaxed) {
        return;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == std::process::id() || (GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0) != 0 {
        return;
    }
    start(hwnd, pid, false);
}

/// The dock was clicked for a minimized window: it pours back out of its icon and is put back when it arrives.
/// False when there is nothing to do (the effect is off, or the window is not minimized): the caller brings the
/// window up itself then.
pub fn restore(win: isize) -> bool {
    if win == 0 || !ON.load(Relaxed) {
        return false;
    }
    let hwnd = HWND(win as *mut c_void);
    unsafe {
        if !IsIconic(hwnd).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        start(hwnd, pid, true)
    }
}

/// The see-through window over all the screens that the slices are shown on (made once).
fn overlay() -> Option<HWND> {
    let have = OVERLAY.with(|o| o.get());
    if have != 0 {
        return Some(HWND(have as *mut c_void));
    }
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(overlay_proc),
            hInstance: hinst.into(),
            lpszClassName: w!("DynamicNotchGenie"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            w!("DynamicNotchGenie"),
            w!("Dynamic Notch Genie"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        OVERLAY.with(|o| o.set(hwnd.0 as isize));
        Some(hwnd)
    }
}

extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Where the window was before it was minimized (screen pixels).
fn window_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let _ = GetWindowPlacement(hwnd, &mut wp);
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return None;
        }
        // a maximized window filled the work area; a normal one is where its placement says (those numbers are
        // counted from the work area's corner)
        if wp.flags.0 & 0x2 != 0 {
            return Some(mi.rcWork);
        }
        let (dx, dy) = (mi.rcWork.left - mi.rcMonitor.left, mi.rcWork.top - mi.rcMonitor.top);
        let r = wp.rcNormalPosition;
        let r = RECT { left: r.left + dx, top: r.top + dy, right: r.right + dx, bottom: r.bottom + dy };
        (r.right - r.left > 40 && r.bottom - r.top > 40).then_some(r)
    }
}

/// Starts the effect for the window (`reverse`: out of the dock instead of into it). False when it cannot run.
fn start(hwnd: HWND, pid: u32, reverse: bool) -> bool {
    finish();
    let Some(ov) = overlay() else { return false };
    let Some(wr) = window_rect(hwnd) else { return false };
    unsafe {
        let (vx, vy) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
        let (vw, vh) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
        ORIGIN.with(|o| o.set((vx, vy)));
        // where it goes: its icon in the dock, or the bottom middle of its screen
        let exe = crate::dock::exe_of(pid);
        let to = crate::dock::spot_for(&exe).map(|(x, y, s)| (x - vx as f32, y - vy as f32, s)).unwrap_or_else(|| {
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(mon, &mut mi);
            let m = mi.rcMonitor;
            (((m.left + m.right) / 2 - vx) as f32, (m.bottom - vy) as f32 - 30.0, 48.0)
        });
        let n = (((wr.bottom - wr.top) / SLICE_PX).max(0) as usize).clamp(SLICES_MIN, SLICES_MAX);
        let mut thumbs = Vec::with_capacity(n);
        for _ in 0..n {
            let mut id = 0isize;
            if DwmRegisterThumbnail(ov.0, hwnd.0, &mut id) < 0 || id == 0 {
                break;
            }
            thumbs.push(id);
        }
        if thumbs.len() < n {
            for id in thumbs {
                DwmUnregisterThumbnail(id);
            }
            return false;
        }
        let mut sz = Size::default();
        DwmQueryThumbnailSourceSize(thumbs[0], &mut sz);
        if sz.cx <= 0 || sz.cy <= 0 {
            for id in thumbs {
                DwmUnregisterThumbnail(id);
            }
            return false;
        }
        let from =
            ((wr.left - vx) as f32, (wr.top - vy) as f32, (wr.right - wr.left) as f32, (wr.bottom - wr.top) as f32);
        let run = Run {
            thumbs,
            start: Instant::now(),
            from,
            src: (sz.cx, sz.cy),
            to,
            reverse: reverse.then_some((hwnd, None)),
        };
        place(&run, if reverse { 1.0 } else { 0.0 });
        RUN.with(|r| *r.borrow_mut() = Some(run));
        let _ = SetWindowPos(ov, Some(HWND_TOPMOST), vx, vy, vw, vh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        SetTimer(Some(ov), 1, 8, Some(tick));
    }
    true
}

/// How long the picture stays over the window after it is put back (so the real window has been drawn by then).
const HANDOVER: f32 = 0.06;

unsafe extern "system" fn tick(_h: HWND, _m: u32, _id: usize, _t: u32) {
    let done = RUN.with(|r| match r.borrow_mut().as_mut() {
        Some(run) => {
            let t = (run.start.elapsed().as_secs_f32() / DUR).min(1.0);
            let Some((hwnd, put_back)) = run.reverse else {
                place(run, t);
                return t >= 1.0;
            };
            match put_back {
                None if t >= 1.0 => {
                    // arrived: the real window comes back under the picture, which goes a moment later
                    place(run, 0.0);
                    bring_back(hwnd);
                    run.reverse = Some((hwnd, Some(Instant::now())));
                    false
                }
                None => {
                    place(run, 1.0 - t);
                    false
                }
                Some(at) => at.elapsed().as_secs_f32() >= HANDOVER,
            }
        }
        None => true,
    });
    if done {
        finish();
    }
}

/// Puts a minimized window back and brings it to the front.
fn bring_back(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
    }
    crate::sys::activate_window(hwnd.0 as isize);
}

/// The slices for a moment of the effect (`t` 0 - 1: the whole window to all in the icon).
fn place(run: &Run, t: f32) {
    let p = if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 };
    let (sx, sy, sw, sh) = run.from;
    let (tx, ty, ts) = run.to;
    let smooth = |x: f32| {
        let x = x.clamp(0.0, 1.0);
        x * x * (3.0 - 2.0 * x)
    };
    // each edge between slices: the lower ones leave first; the sides narrow toward the icon a little ahead
    let edge = |v: f32| -> (f32, f32, f32) {
        let s = (p * 1.6 - (1.0 - v) * 0.6).clamp(0.0, 1.0);
        let e = smooth(s);
        let n = smooth(s * 1.4);
        let y0 = sy + v * sh;
        (y0 + (ty - y0) * e, sx + sw * 0.5 + (tx - (sx + sw * 0.5)) * n, sw + (ts - sw) * n)
    };
    let fade = 1.0 - ((p - 0.85) / 0.15).clamp(0.0, 1.0);
    let (srw, srh) = run.src;
    let n = run.thumbs.len().max(1) as f32;
    for (k, &id) in run.thumbs.iter().enumerate() {
        let (v0, v1) = (k as f32 / n, (k + 1) as f32 / n);
        let (ya, ca, wa) = edge(v0);
        let (yb, cb, wb) = edge(v1);
        let (cx, w) = ((ca + cb) * 0.5, (wa + wb) * 0.5);
        let visible = yb - ya >= 0.5 && w >= 1.0 && fade > 0.0;
        let props = ThumbProps {
            flags: TNP_DEST | TNP_SRC | TNP_OPACITY | TNP_VISIBLE,
            dest: WinRect {
                l: (cx - w * 0.5).round() as i32,
                t: ya.round() as i32,
                r: (cx + w * 0.5).round() as i32,
                b: yb.round().max(ya.round() + 1.0) as i32,
            },
            src: WinRect { l: 0, t: (v0 * srh as f32).round() as i32, r: srw, b: (v1 * srh as f32).round() as i32 },
            opacity: (fade * 255.0) as u8,
            visible: visible as i32,
            client_only: 0,
        };
        unsafe {
            DwmUpdateThumbnailProperties(id, &props);
        }
    }
}

/// Ends the effect at once: the slices go away and the overlay hides.
fn finish() {
    let run = RUN.with(|r| r.borrow_mut().take());
    let ov = OVERLAY.with(|o| o.get());
    if ov != 0 {
        unsafe {
            let _ = KillTimer(Some(HWND(ov as *mut c_void)), 1);
        }
    }
    if let Some(run) = run {
        // stopped before it arrived: the window still comes back
        if let Some((hwnd, None)) = run.reverse {
            bring_back(hwnd);
        }
        unsafe {
            for id in run.thumbs {
                DwmUnregisterThumbnail(id);
            }
            if ov != 0 {
                let _ = ShowWindow(HWND(ov as *mut c_void), SW_HIDE);
            }
        }
    }
}
