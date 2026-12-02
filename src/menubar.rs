//! The top bar: a menu bar across the top of the screen in the style of the macOS one, with the panels that
//! open from it (the logo menu, the app menus, Wi-Fi, battery, the control center with its Focus list, and the
//! clock with the calendar and clock cards).
//!
//! Every size in this file is in "reference pixels", measured from the reference recording (1 reference pixel =
//! 0.75 of a logical pixel, so the bar is 28.5 logical pixels tall). The window is scaled by `K`, so all of it
//! grows and shrinks with the screen's scale like the rest of the app.
//!
//! The bar can slide away until the pointer touches the top edge. The middle of the bar (where the notch is)
//! lets the pointer through to the notch. Frames are drawn only when something changes.
//!
//! The logo is a plain mark. To show your own, put a `menubar-logo.png` in `%APPDATA%\DynamicNotch`.

use std::collections::HashMap;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI8, AtomicIsize, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{s, w, BOOL, PCWSTR};
use windows::Devices::Radios::RadioKind;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Win32::Foundation::{FILETIME, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmFlush, DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_EXCLUDED_FROM_PEEK, DWMWA_USE_HOSTBACKDROPBRUSH,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, GetDC, GetMonitorInfoW, GetPixel, ReleaseDC, SetWindowRgn, HMONITOR, MONITORINFO,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::SystemInformation::{
    GetLocalTime, GetSystemTime, GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Compositor;

use crate::anim::Spring;
use crate::config::MenubarCfg;
use crate::gfx::image::decode;
use crate::gfx::{Gfx, Icon, ImageData, Painter, Res, RimPic, TextStyle};
use crate::host::Host;
use crate::procs::Proc;
use crate::util::{app_dir, Color, Rect, SendHwnd};

const CLASS: PCWSTR = w!("DynamicNotch.MenuBar");
const MOUSELEAVE: u32 = 0x02A3;
const T_TICK: usize = 2;
const T_POLL: usize = 4;
const T_SAMPLE: usize = 5;
const T_REVEAL: usize = 6;
/// How long the pointer must rest on the top edge before a hidden bar comes back.
const REVEAL_SECS: f32 = 0.6;
/// Posted when another window came to the front.
const WM_FRONT: u32 = WM_APP + 9;
/// Posted by the worker that read Wi-Fi, Bluetooth and the music.
const WM_DATA: u32 = WM_APP + 10;
/// Posted once per screen refresh while something moves.
const WM_FRAME: u32 = WM_APP + 11;
/// Posted by the worker that copied the screen behind the tiles.
const WM_RIMS: u32 = WM_APP + 12;
/// Seconds the pointer may stay away from the bar (and its panel) before the bar slides away.
const AWAY_SECS: f32 = 0.7;
/// Posted by the sampler that looks at the running programs (while the CPU or RAM panel is open).
const WM_PROCS: u32 = WM_APP + 13;
/// Posted by the worker that blurs the screen behind the cards of an open panel.
const WM_BLUR: u32 = WM_APP + 14;
/// Which live blur is the current one (it ends when this changes).
static BLUR_GEN: AtomicU64 = AtomicU64::new(0);
/// How dark the fill of the cards is (0 = clear glass, 1 = nearly solid), from Settings; set at every draw.
static CARD_A: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3E4C_CCCD);
fn card_a() -> f32 {
    // the glass over the live blur is the same everywhere: 17%
    let _ = CARD_A.load(Ordering::Relaxed);
    GLASS_A
}
/// How dark the glass over the live blur is (menus, the control center, its widgets).
const GLASS_A: f32 = 0.17;
/// No lit rims round the glass (a clean Apple edge).
const NO_RIMS: bool = true;
/// Processor and memory use of the whole computer, in percent (read once a second).
static CPU_PCT: AtomicI32 = AtomicI32::new(0);
static RAM_PCT: AtomicI32 = AtomicI32::new(0);
/// A row of the top-programs list: name, what it uses, picture.
type TopRow = (String, String, Option<ImageData>);
/// Which frame loop is the current one (a loop ends when this changes), and whether a frame is already posted.
static FRAME_GEN: AtomicU64 = AtomicU64::new(0);
static FRAME_PENDING: AtomicBool = AtomicBool::new(false);
type WaitClockFn = unsafe extern "system" fn(u32, *const HANDLE, u32) -> u32;

/// The compositor clock the notch is paced with (Windows 11); None on older systems (DwmFlush is used then).
fn load_wait_clock() -> Option<WaitClockFn> {
    static CLOCK: std::sync::OnceLock<Option<WaitClockFn>> = std::sync::OnceLock::new();
    *CLOCK.get_or_init(|| unsafe {
        let lib = LoadLibraryW(w!("dcomp.dll")).ok()?;
        let f = GetProcAddress(lib, s!("DCompositionWaitForCompositorClock"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, WaitClockFn>(f))
    })
}
/// What the worker returns: tile, its place in window pixels, and the glass edge made for it.
type RimJob = Vec<(Rect, i32, i32, Option<crate::refract::Rim>)>;
/// What the live blur returns: one small picture of the blurred screen behind all the cards (at screen pixels).
type BlurJob = crate::refract::Rim;
static BAR_HWND: AtomicIsize = AtomicIsize::new(0);
/// The notch's window (the app sets it): the bar keeps itself right under it, so the bar's blur can run on
/// under the notch without ever blurring the notch.
pub static NOTCH_HWND: AtomicIsize = AtomicIsize::new(0);
/// The bar and its panels use Windows' live blur only: no copies of the screen, no bending glass edge.
const BAR_LIVE_ONLY: bool = true;
/// Wi-Fi and Bluetooth switches: 1 on, 0 off, -1 not known.
static WIFI_ON: AtomicI8 = AtomicI8::new(-1);
static BT_ON: AtomicI8 = AtomicI8::new(-1);
static SSID: Mutex<String> = Mutex::new(String::new());
/// The Wi-Fi networks in range: (read yet, [(name, saved on this PC)]).
static NETS: Mutex<(bool, Vec<(String, bool)>)> = Mutex::new((false, Vec::new()));
/// The Wi-Fi menu shows the networks that are not known (Other Networks is open).
static WIFI_MORE: AtomicBool = AtomicBool::new(false);
const WIFI_MORE_CMD: &str = "notchland:wifi-more";
/// Joining a network that is not saved yet: its name, the password typed so far and a note under it ("" none).
static WIFI_PW: Mutex<Option<(String, String, String)>> = Mutex::new(None);
/// How the networks in range are secured: (name, authentication, cipher), as `netsh` says.
static NET_SEC: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());
/// The rows of the Wi-Fi list that join a new network, and the password field, its Join and its Cancel.
const WIFI_JOIN_CMD: &str = "notchland:wifi-join:";
const WIFI_PW_CMD: &str = "notchland:wifi-pw";
const WIFI_GO_CMD: &str = "notchland:wifi-go";
const WIFI_STOP_CMD: &str = "notchland:wifi-stop";
/// The switches of the Wi-Fi and Bluetooth menus slide: when each was flipped and to which side ([0] Wi-Fi).
static RADIO_FLIP: Mutex<[Option<(Instant, bool)>; 2]> = Mutex::new([None, None]);
/// How long a flip shows (the glide across, then the glass settling back into a white knob).
const FLIP_S: f32 = 0.46;
/// How long the knob takes to get across (it runs a touch past and back in that time).
const MOVE_S: f32 = 0.34;
/// When the rows of the Wi-Fi or Bluetooth menu last changed in number (they come in one after another then).
static LIST_AT: Mutex<Option<(usize, Instant)>> = Mutex::new(None);
/// How solid the blur behind the bar stays before it fades out (a part of its height).
const BAR_SOLID: f32 = 0.35;

/// A switch was flipped: its knob starts sliding to the other side.
fn radio_flip(wifi: bool) {
    let on = if wifi { WIFI_ON.load(Ordering::Relaxed) != 0 } else { BT_ON.load(Ordering::Relaxed) != 0 };
    if let Ok(mut g) = RADIO_FLIP.lock() {
        g[usize::from(!wifi)] = Some((Instant::now(), !on));
    }
}

/// Where a switch's knob is (0 off - 1 on). It slides to where it was flipped, and stays there while Windows
/// catches up; if Windows never does, it shows the real state again after a few seconds.
fn radio_pos(wifi: bool, on_now: bool) -> f32 {
    let real = if on_now { 1.0 } else { 0.0 };
    let Some((at, to)) = RADIO_FLIP.lock().ok().and_then(|g| g[usize::from(!wifi)]) else { return real };
    let el = at.elapsed().as_secs_f32();
    if el > 4.0 || (el > FLIP_S && on_now == to) {
        return real;
    }
    let t = (el / MOVE_S).min(1.0);
    // a spring: quick at first, a touch past the end and back (Liquid Glass)
    const C: f32 = 1.2;
    let e = 1.0 + (C + 1.0) * (t - 1.0).powi(3) + C * (t - 1.0).powi(2);
    let from = if to { 0.0 } else { 1.0 };
    from + ((1.0 - from) - from) * e
}

/// Roughly what an open menu's glass looks like behind a switch, and a Control Center tile behind a slider.
const MENU_BEHIND: Color = Color::rgba(0.15, 0.15, 0.16, 0.92);
const TILE_BEHIND: Color = Color::rgba(0.20, 0.20, 0.21, 0.92);

/// The Control Center's white rims are on (the setting); set as the bar draws.
static CC_RIMS: AtomicBool = AtomicBool::new(false);

/// The left button is down in the bar (for the menus' interactive light).
static PRESS_DOWN: AtomicBool = AtomicBool::new(false);

/// "Always show": the bar's strip at the top of the screen is reserved (as the taskbar's is at the bottom), and how tall it is
/// (device pixels, 0 when nothing is reserved), so the notch can stay at the very top.
static APPBAR_ON: AtomicBool = AtomicBool::new(false);
static RESERVED_PX: AtomicI32 = AtomicI32::new(0);

/// How much of the top of the screen the bar has reserved (device pixels).
pub fn reserved_px() -> i32 {
    RESERVED_PX.load(Ordering::Relaxed)
}

/// The Control Center slider being dragged (1 Sound, 2 Display, 0 none), set as the panel is drawn.
static CC_DRAG: AtomicI8 = AtomicI8::new(0);
/// How far each Control Center slider's knob is lifted into glass ([0] Sound, [1] Display), and when it was eased.
static CC_LIFT: Mutex<[(f32, Option<Instant>); 3]> = Mutex::new([(0.0, None), (0.0, None), (0.0, None)]);

/// A Control Center slider's knob: up into glass while it is dragged, back down after (Liquid Glass).
fn cc_lift(h: Hit) -> f32 {
    let (i, id) = match h {
        Hit::Sound => (0, 1),
        Hit::Seek => (2, 3),
        _ => (1, 2),
    };
    let held = CC_DRAG.load(Ordering::Relaxed) == id;
    let Ok(mut g) = CC_LIFT.lock() else { return 0.0 };
    let (v, at) = &mut g[i];
    let now = Instant::now();
    let dt = at.map_or(0.0, |a| now.saturating_duration_since(a).as_secs_f32()).min(0.05);
    *at = Some(now);
    let to = if held { 1.0 } else { 0.0 };
    *v += (to - *v) * (1.0 - (-dt / 0.07).exp());
    if (to - *v).abs() < 0.01 {
        *v = to;
    }
    *v
}

/// How much each Control Center slider's knob shows ([0] Sound, [1] Display, [2] the song's time), and when it was eased.
static CC_SHOW: Mutex<[(f32, Option<Instant>); 3]> = Mutex::new([(0.0, None), (0.0, None), (0.0, None)]);

/// A Control Center slider's knob shows while the pointer is over it (`on`) or it is dragged, and fades away after.
fn cc_show(h: Hit, on: bool) -> f32 {
    let i = match h {
        Hit::Sound => 0,
        Hit::Seek => 2,
        _ => 1,
    };
    let Ok(mut g) = CC_SHOW.lock() else { return 1.0 };
    let (v, at) = &mut g[i];
    let now = Instant::now();
    let dt = at.map_or(0.0, |a| now.saturating_duration_since(a).as_secs_f32()).min(0.05);
    *at = Some(now);
    let to = if on { 1.0 } else { 0.0 };
    *v += (to - *v) * (1.0 - (-dt / 0.06).exp());
    if (to - *v).abs() < 0.01 {
        *v = to;
    }
    *v
}

fn cc_show_moving() -> bool {
    CC_SHOW.lock().map(|g| g.iter().any(|(v, _)| *v > 0.0 && *v < 1.0)).unwrap_or(false)
}

/// A Control Center slider's knob is still rising or settling.
fn cc_lift_moving() -> bool {
    CC_LIFT.lock().map(|g| g.iter().any(|(v, _)| *v > 0.0 && *v < 1.0)).unwrap_or(false)
}

/// The Control Center's spring as it is (past 1 while it overshoots on opening), for its jelly stretch.
static PAN_RAW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// The button held down in the Control Center (Liquid Glass: it swells while held and wobbles back after).
static CC_PRESS: Mutex<Option<Hit>> = Mutex::new(None);
/// The tiles that are swollen or still wobbling back: (tile, size, speed, last step, size it is going to).
static CC_JELLY: Mutex<Vec<(usize, f32, f32, Instant, f32)>> = Mutex::new(Vec::new());
/// The tiles drawn swollen this frame (their lit rims swell with them): rectangle and size.
static CC_BULGE: Mutex<Vec<(Rect, f32)>> = Mutex::new(Vec::new());
/// The same, from the frame before (the blur under the tiles is drawn before the tiles say how swollen they are).
static CC_BULGE_LAST: Mutex<Vec<(Rect, f32)>> = Mutex::new(Vec::new());
/// How far the open panel has come in (0 - 1), for the Focus rows dropping in one after another.
static FOCUS_T: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Where the last press in the bar's window was (dips) and when: a panel it opens grows out of that spot.
static PRESS_AT: Mutex<Option<(f32, f32, std::time::Instant)>> = Mutex::new(None);
/// Where the panel on show grows out of and shrinks back into (iOS 27's liquid morph), when a press opened it.
static MORPH_O: Mutex<Option<(f32, f32)>> = Mutex::new(None);

/// The panel's transform while it morphs: grown `zs` about (zx, zy), pulled `w` taller and narrower (a drop drawn out
/// of the button), moved down by `dy`. With `w` = 0 this is just the zoom.
fn morph_local(p: &mut Painter, zs: f32, zx: f32, zy: f32, dy: f32, w: f32) {
    p.set_local(zs, zx, zy, 0.0, dy);
    if w > 0.001 {
        let _ = p.push_scale(1.0 - w, zx, zy);
        let _ = p.push_scale_y((1.0 + w) / (1.0 - w), zy);
    }
}

fn pan_raw() -> f32 {
    f32::from_bits(PAN_RAW.load(Ordering::Relaxed))
}

/// A jelly ease (0 - 1 in): a quick rise, a small overshoot, settled at 1.
fn jelly_t(t: f32) -> f32 {
    if t >= 1.0 {
        return 1.0;
    }
    let t = t.max(0.0);
    // a smooth start, one small overshoot, settled exactly at 1
    let x = 1.0 - (-3.6 * t).exp() * ((5.0 * t).cos() + 0.72 * (5.0 * t).sin());
    let s = ((t - 0.75) / 0.25).clamp(0.0, 1.0);
    let s = s * s * (3.0 - 2.0 * s);
    x + (1.0 - x) * s
}

/// How big a Control Center tile is drawn: it swells to `goal` while held and wobbles back to 1 when let go (a
/// spring, stepped by the time since its last frame; tiles at rest cost nothing).
fn cc_jelly(i: usize, goal: f32) -> f32 {
    // (the jelly setting: how much it swells)
    let goal = 1.0 + (goal - 1.0) * crate::glasscap::jelly();
    let Ok(mut g) = CC_JELLY.lock() else { return 1.0 };
    let now = Instant::now();
    let k = match g.iter().position(|e| e.0 == i) {
        Some(k) => k,
        None if goal > 1.0 => {
            g.push((i, 1.0, 0.0, now, goal));
            g.len() - 1
        }
        None => return 1.0,
    };
    let (_, v, vel, at, to) = &mut g[k];
    *to = goal;
    let mut left = now.saturating_duration_since(*at).as_secs_f32().min(0.05);
    *at = now;
    while left > 0.0 {
        let h = left.min(0.004);
        left -= h;
        // soft and a little bouncy: it settles in about half a second
        let acc = 190.0 * (goal - *v) - 15.5 * *vel;
        *vel += acc * h;
        *v += *vel * h;
    }
    let (out, speed) = (*v, *vel);
    if goal <= 1.0 && (out - 1.0).abs() < 0.0015 && speed.abs() < 0.02 {
        g.remove(k);
        return 1.0;
    }
    out
}

/// A tile is still swelling or wobbling (one that is held and has swollen is still).
fn cc_jelly_moving() -> bool {
    CC_JELLY.lock().map(|g| g.iter().any(|e| (e.1 - e.4).abs() > 0.001 || e.2.abs() > 0.02)).unwrap_or(false)
}

/// iOS 27's Control Center glass over the blur: a light dark tint for the words, and a milky sheen a little
/// brighter at the top (the glass catching the light).
fn milk(p: &Painter, r: Rect, rad: f32) {
    p.fill_rounded(r, rad, Color::rgba(0.0, 0.0, 0.0, card_a() * 0.75));
    if let Some(g) = p.path(|b| b.smooth_rounded_rect(r, rad)) {
        p.fill_geometry_vgrad(
            &g,
            r.y,
            r.bottom(),
            &[(0.0, Color::white(0.10)), (0.5, Color::white(0.06)), (1.0, Color::white(0.04))],
        );
    }
}

/// The clear Liquid Glass of the Control Center's tiles (iOS 27): only a breath of dark, so the words stay readable on
/// any wallpaper, and a bright frost toward the top.
/// How light the screen behind the Control Center is (0 dark - 1 light, eased) and where it is easing to: over a dark
/// screen its frost is less white, so the glass does not look milky there.
static CC_LIGHT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3F80_0000);
static CC_LIGHT_TO: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3F80_0000);
/// When the Control Center began looking at the screen behind it (it keeps drawing a moment, so the first look lands).
static CC_LOOK_AT: Mutex<Option<Instant>> = Mutex::new(None);

fn cc_light() -> f32 {
    f32::from_bits(CC_LIGHT.load(Ordering::Relaxed))
}

fn cc_light_moving() -> bool {
    let Some(at) = CC_LOOK_AT.lock().ok().and_then(|g| *g) else { return false };
    at.elapsed().as_secs_f32() < 1.2 || (f32::from_bits(CC_LIGHT_TO.load(Ordering::Relaxed)) - cc_light()).abs() > 0.01
}

/// Each frame the menu bar's glass is placed: while the Control Center is open, look at the screen behind it and ease
/// its frost toward that.
fn cc_light_follow(hwnd: isize, open: bool) {
    let mut at = CC_LOOK_AT.lock().unwrap_or_else(|p| p.into_inner());
    if !open {
        *at = None;
        CC_LIGHT.store(CC_LIGHT_TO.load(Ordering::Relaxed), Ordering::Relaxed);
        return;
    }
    if at.is_none() {
        *at = Some(Instant::now());
    }
    drop(at);
    crate::glasscap::set_probe(hwnd);
    if let Some(l) = crate::glasscap::behind_luma() {
        let t = ((l - 0.22) / 0.40).clamp(0.0, 1.0);
        CC_LIGHT_TO.store((t * t * (3.0 - 2.0 * t)).to_bits(), Ordering::Relaxed);
    }
    let to = f32::from_bits(CC_LIGHT_TO.load(Ordering::Relaxed));
    let cur = cc_light();
    let next = if (to - cur).abs() < 0.01 { to } else { cur + (to - cur) * 0.15 };
    CC_LIGHT.store(next.to_bits(), Ordering::Relaxed);
}

/// Settings → "Glass: clear look": the Control Center, the volume pop-up and the Sound mixer as clear glass.
static CLEAR_GLASS: AtomicBool = AtomicBool::new(true);

/// The clear look is on.
pub(crate) fn clear_glass() -> bool {
    CLEAR_GLASS.load(Ordering::Relaxed)
}

/// Settings → "Glass: thick look": bright rims and a soft shadow (off: the thin, dim edge).
static THICK_GLASS: AtomicBool = AtomicBool::new(true);

/// The thick look is on.
pub(crate) fn thick_glass() -> bool {
    THICK_GLASS.load(Ordering::Relaxed)
}

/// The video's rim, top to bottom: bright along the top, gone down the sides, bright again along the bottom.
const THICK_TOPBOT: [(f32, Color); 6] = [
    (0.00, Color::rgba(1.0, 1.0, 1.0, 0.50)),
    (0.14, Color::rgba(1.0, 1.0, 1.0, 0.30)),
    (0.34, Color::rgba(1.0, 1.0, 1.0, 0.0)),
    (0.66, Color::rgba(1.0, 1.0, 1.0, 0.0)),
    (0.86, Color::rgba(1.0, 1.0, 1.0, 0.32)),
    (1.00, Color::rgba(1.0, 1.0, 1.0, 0.52)),
];

/// The video's sides: a thin dark line where the light is gone (none at the very top and bottom).
const THICK_SIDE: [(f32, Color); 4] = [
    (0.00, Color::rgba(0.0, 0.0, 0.0, 0.0)),
    (0.26, Color::rgba(0.0, 0.0, 0.0, 0.17)),
    (0.74, Color::rgba(0.0, 0.0, 0.0, 0.17)),
    (1.00, Color::rgba(0.0, 0.0, 0.0, 0.0)),
];

/// The thick look's edge, as in the video: lit from above, so a bright line along the top and the bottom fading down
/// the sides, a thin dark line along the sides, and only a breath of shadow outside.
pub(crate) fn thick_rim(p: &Painter, r: Rect, rad: f32) {
    for (d, a) in [(1.0f32, 0.06f32), (2.2, 0.03)] {
        p.stroke_rounded(r.expand(d - 0.5).translate(0.0, d * 0.35), rad + d - 0.5, 1.4, Color::black(a));
    }
    // (the light comes straight from above, so the gradients run from the top edge to the bottom edge)
    let (lx, ly) = (r.cx(), r.y - 100_000.0);
    p.stroke_rounded_lit_from(r.inset(1.0), (rad - 1.0).max(0.0), 2.0, &THICK_SIDE, lx, ly);
    let half: Vec<(f32, Color)> = THICK_TOPBOT.iter().map(|(t, c)| (*t, c.alpha(0.45))).collect();
    p.stroke_rounded_lit_from(r.inset(1.9), (rad - 1.9).max(0.0), 1.0, &half, lx, ly);
    p.stroke_rounded_lit_from(r.inset(0.75), (rad - 0.75).max(0.0), 1.5, &THICK_TOPBOT, lx, ly);
}

/// A Control Center tile being held swells: its rim is drawn swollen with it (by the rims), not here.
fn swollen(r: Rect) -> bool {
    CC_BULGE.lock().ok().and_then(|g| g.iter().find(|(q, _)| *q == r).map(|(_, k)| (*k - 1.0).abs() > 0.0005))
        == Some(true)
}

/// The hairline edge of clear glass: a little brighter at the top left.
const HAIR: [(f32, Color); 3] = [
    (0.0, Color::rgba(1.0, 1.0, 1.0, 0.16)),
    (0.5, Color::rgba(1.0, 1.0, 1.0, 0.0)),
    (1.0, Color::rgba(1.0, 1.0, 1.0, 0.06)),
];

/// A piece of clear glass's own look over its live glass: what is behind lifted a touch brighter (most at the top), a little
/// dark only over a bright screen (so white words still read), and a fine hairline edge.
pub(crate) fn glass_skin(p: &Painter, r: Rect, rad: f32) {
    skin(p, r, rad, true);
}

/// The clear look's glass without its thin edge (the menu bar's lists, the Control Center, the bar's widgets).
pub(crate) fn glass_skin_bare(p: &Painter, r: Rect, rad: f32) {
    skin(p, r, rad, false);
}

fn skin(p: &Painter, r: Rect, rad: f32, edge: bool) {
    let k = cc_light();
    if k > 0.01 {
        p.fill_rounded(r, rad, Color::black(0.16 * k));
    }
    // (with the live glass running, the frost is made in the glass, only where the screen behind has detail)
    if !crate::glasscap::running() {
        if let Some(g) = p.path(|b| b.smooth_rounded_rect(r, rad)) {
            p.fill_geometry_vgrad(
                &g,
                r.y,
                r.bottom(),
                &[(0.0, Color::white(0.10)), (0.5, Color::white(0.055)), (1.0, Color::white(0.045))],
            );
        }
    }
    // (the thick look: its own rim instead of the thin edge)
    if thick_glass() {
        if !swollen(r) {
            thick_rim(p, r, rad);
        }
        return;
    }
    let e = r.inset(0.5);
    let er = (rad - 0.5).max(0.0);
    if edge {
        p.stroke_rounded(e, er, 1.0, Color::white(0.13));
        p.stroke_rounded_lit_corners(e, er, 1.0, &HAIR);
    } else {
        // (a thin, sharp, very dim edge)
        p.stroke_rounded(e, er, 1.0, Color::white(0.07));
    }
}

fn milk_clear(p: &Painter, r: Rect, rad: f32) {
    // (the clear look: clear glass instead of the frost)
    if clear_glass() {
        glass_skin_bare(p, r, rad);
        return;
    } // (as in the screenshot: a lighter, whiter frost, only a breath of dark so the words still read)
      // (over a dark screen: a little more dark and less white, so it reads as clear glass, not milk)
    let k = cc_light();
    let w = 0.40 + 0.60 * k;
    p.fill_rounded(r, rad, Color::rgba(0.0, 0.0, 0.0, card_a() * (0.22 + 0.55 * (1.0 - k))));
    if let Some(g) = p.path(|b| b.smooth_rounded_rect(r, rad)) {
        p.fill_geometry_vgrad(
            &g,
            r.y,
            r.bottom(),
            &[(0.0, Color::white(0.24 * w)), (0.45, Color::white(0.13 * w)), (1.0, Color::white(0.10 * w))],
        );
    }
    // a soft band of light just inside the rim (top left and bottom right), so it reads as thick glass
    if thick_glass() {
        if !swollen(r) {
            thick_rim(p, r, rad);
        }
    } else if CC_RIMS.load(Ordering::Relaxed) {
        lit_edge(p, r.inset(2.5), (rad - 2.5).max(0.0), 3.5, &LIT_SOFT);
    }
}

/// The soft light just inside a tile's rim.
const LIT_SOFT: [(f32, Color); 6] = [
    (0.00, Color::rgba(1.0, 1.0, 1.0, 0.13)),
    (0.16, Color::rgba(1.0, 1.0, 1.0, 0.05)),
    (0.36, Color::rgba(1.0, 1.0, 1.0, 0.0)),
    (0.64, Color::rgba(1.0, 1.0, 1.0, 0.0)),
    (0.84, Color::rgba(1.0, 1.0, 1.0, 0.045)),
    (1.00, Color::rgba(1.0, 1.0, 1.0, 0.11)),
];

/// How far a switch's knob is lifted into glass (0 - 1): up at once when flipped, down once it has arrived.
fn radio_lift(wifi: bool) -> f32 {
    let Some((at, _)) = RADIO_FLIP.lock().ok().and_then(|g| g[usize::from(!wifi)]) else { return 0.0 };
    let el = at.elapsed().as_secs_f32();
    if el >= FLIP_S {
        return 0.0;
    }
    let s = |x: f32| {
        let x = x.clamp(0.0, 1.0);
        x * x * (3.0 - 2.0 * x)
    };
    s(el / 0.09) * (1.0 - s((el - MOVE_S + 0.04) / (FLIP_S - MOVE_S + 0.04)))
}

/// How long ago the rows of a switch menu changed in number (`n` is how many there are now).
fn list_age(n: usize) -> f32 {
    let Ok(mut g) = LIST_AT.lock() else { return 9.0 };
    match *g {
        Some((k, at)) if k == n => at.elapsed().as_secs_f32(),
        old => {
            *g = Some((n, Instant::now()));
            if old.is_none() {
                9.0
            } else {
                0.0
            }
        }
    }
}

/// Something in the switch menus is still moving.
/// NAME_SWAP: the app name that was there before, and when it changed (it rises away while the new one comes up).
static NAME_SWAP: Mutex<Option<(String, std::time::Instant)>> = Mutex::new(None);
const NAME_S: f32 = 0.28;

fn name_swap(old: &str) {
    if let Ok(mut g) = NAME_SWAP.lock() {
        *g = Some((old.to_string(), std::time::Instant::now()));
    }
}

/// The name that is leaving and how far the change has got (0 - 1, eased), while it changes.
fn name_swap_now() -> Option<(String, f32)> {
    let g = NAME_SWAP.lock().ok()?;
    let (old, at) = g.as_ref()?;
    let t = at.elapsed().as_secs_f32() / NAME_S;
    if t >= 1.0 {
        return None;
    }
    Some((old.clone(), t * t * (3.0 - 2.0 * t)))
}

fn name_moving() -> bool {
    NAME_SWAP
        .lock()
        .map(|g| g.as_ref().is_some_and(|(_, at)| at.elapsed().as_secs_f32() < NAME_S + 0.05))
        .unwrap_or(false)
}

/// Adds the region `add` to `dst` (and frees `add`).
unsafe fn region_or(dst: windows::Win32::Graphics::Gdi::HRGN, add: windows::Win32::Graphics::Gdi::HRGN) {
    #[link(name = "gdi32")]
    extern "system" {
        #[link_name = "CombineRgn"]
        fn combine_rgn(
            dst: *mut core::ffi::c_void,
            a: *mut core::ffi::c_void,
            b: *mut core::ffi::c_void,
            mode: i32,
        ) -> i32;
        #[link_name = "DeleteObject"]
        fn delete_object(h: *mut core::ffi::c_void) -> i32;
    }
    // RGN_OR
    combine_rgn(dst.0 as _, dst.0 as _, add.0 as _, 2);
    delete_object(add.0 as _);
}

fn menus_moving() -> bool {
    let flip = RADIO_FLIP
        .lock()
        .map(|g| g.iter().flatten().any(|(at, _)| at.elapsed().as_secs_f32() < FLIP_S + 0.05))
        .unwrap_or(false);
    let rows = LIST_AT.lock().map(|g| g.is_some_and(|(_, at)| at.elapsed().as_secs_f32() < 0.6)).unwrap_or(false);
    flip || rows
        || name_moving()
        || crate::toasts::moving()
        || cc_lift_moving()
        || crate::modules::widgets::jelly_moving()
        || cc_show_moving()
        || cc_jelly_moving()
        || PLAYER_ON.load(Ordering::Relaxed)
        || cc_light_moving()
}
/// The song's place and length for the big player: (seconds played, length in seconds, when that was read).
static MEDIA_TL: Mutex<(f32, f32, Option<Instant>)> = Mutex::new((0.0, 0.0, None));
/// The big player shows a song that plays (the panel draws every frame then, for the time line), and when what is
/// playing was last read for it.
static PLAYER_ON: AtomicBool = AtomicBool::new(false);
static PLAYER_PROBE: Mutex<Option<Instant>> = Mutex::new(None);
/// How tall the Control Center was last drawn (the big player is as tall).
static CC_H: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Only what is playing (for the big player), nothing else.
const P_MEDIA: u8 = 64;

/// The big player (a click on the media control): the cover large, the song, how far it has played, and back, play or
/// pause and next, the size of the Control Center.
fn draw_player(p: &mut Painter, win_w: f32, hot: Option<Hit>, lay: &mut Lay, seek: Option<f32>) {
    let (x0, w) = (win_w - 380.0, 362.5);
    let h = f32::from_bits(CC_H.load(Ordering::Relaxed)).clamp(460.0, 760.0);
    let r = Rect::new(x0, CC_TOP, w, h);
    tile(p, lay, r, 38.0, false);
    let (mt, ma, playing) = MEDIA.lock().map(|m| m.clone()).unwrap_or_default();
    let (pos0, dur, at) = MEDIA_TL.lock().map(|g| *g).unwrap_or((0.0, 0.0, None));
    let pos = if playing { pos0 + at.map_or(0.0, |a| a.elapsed().as_secs_f32()) } else { pos0 };
    let pos = if dur > 0.0 { pos.min(dur) } else { pos };
    PLAYER_ON.store(playing, Ordering::Relaxed);
    let white = Color::white(0.97);
    // the cover, as big as the panel allows
    let a = (w - 56.0).min(h - 236.0).max(120.0);
    let art = Rect::new(r.cx() - a * 0.5, r.y + 28.0, a, a);
    art_box(p, art, 22.0, a * 0.3);
    // back to the Control Center: a small glass circle on the cover's corner
    let back = Rect::centered(art.x + 24.0, art.y + 24.0, 32.0, 32.0);
    p.fill_circle(
        back.cx(),
        back.cy(),
        16.0,
        Color::rgba(0.0, 0.0, 0.0, if hot == Some(Hit::CcBack) { 0.55 } else { 0.40 }),
    );
    p.stroke_circle(back.cx(), back.cy(), 15.5, 1.0, Color::white(0.25));
    p.line(back.cx() + 2.5, back.cy() - 6.0, back.cx() - 3.0, back.cy(), 2.2, white);
    p.line(back.cx() - 3.0, back.cy(), back.cx() + 2.5, back.cy() + 6.0, 2.2, white);
    lay.hits.push((back.expand(4.0), Hit::CcBack));
    let name = if mt.is_empty() { "Not Playing".to_string() } else { mt };
    let ty = art.bottom() + 18.0;
    p.text(&name, Rect::new(r.x + 28.0, ty, r.w - 56.0, 26.0), &TextStyle::new(19.0, white).semibold());
    p.text(&ma, Rect::new(r.x + 28.0, ty + 26.0, r.w - 56.0, 22.0), &TextStyle::new(15.0, Color::white(0.6)).medium());
    // how far it has played: a Liquid Glass slider (drag it to go to another part of the song)
    let tr = Rect::new(r.x + 28.0, ty + 64.0, r.w - 56.0, 6.0);
    let f = if dur > 0.5 { (pos / dur).clamp(0.0, 1.0) } else { 0.0 };
    let f = seek.unwrap_or(f);
    let pos = if seek.is_some() { f * dur } else { pos };
    crate::modules::widgets::knob_show(cc_show(
        Hit::Seek,
        hot == Some(Hit::Seek) || CC_DRAG.load(Ordering::Relaxed) == 3,
    ));
    crate::modules::widgets::glass_slider(
        p,
        tr,
        f,
        cc_lift(Hit::Seek),
        crate::modules::widgets::GLASS_GREY,
        Color::white(0.22),
        (28.0, 20.0),
        TILE_BEHIND,
    );
    if dur > 0.5 {
        lay.tracks.push((tr.inset_xy(0.0, -10.0), Hit::Seek));
        lay.hits.push((tr.inset_xy(0.0, -14.0), Hit::Seek));
    }
    let mmss = |s: f32| {
        let s = s.max(0.0) as u32;
        format!("{}:{:02}", s / 60, s % 60)
    };
    p.text(
        &mmss(pos),
        Rect::new(tr.x, tr.bottom() + 6.0, 80.0, 16.0),
        &TextStyle::new(12.0, Color::white(0.55)).medium(),
    );
    if dur > 0.5 {
        p.text(
            &format!("-{}", mmss(dur - pos)),
            Rect::new(tr.right() - 80.0, tr.bottom() + 6.0, 80.0, 16.0),
            &TextStyle::new(12.0, Color::white(0.55)).medium().right(),
        );
    }
    // back a song, play or pause, next song
    let by = (tr.bottom() + 58.0).min(r.bottom() - 40.0);
    let play_icon = if playing { Icon::Pause } else { Icon::Play };
    for (bx, icon, size, hh) in [
        (r.cx() - 92.0, Icon::Prev, 34.0, Hit::Prev),
        (r.cx(), play_icon, 46.0, Hit::Play),
        (r.cx() + 92.0, Icon::Next, 34.0, Hit::Next),
    ] {
        let b = Rect::centered(bx, by, size + 22.0, size + 16.0);
        if hot == Some(hh) {
            p.fill_rounded(b, b.h * 0.5, Color::white(0.10));
        }
        p.icon(icon, Rect::centered(bx, by, size, size), white);
        lay.hits.push((b, hh));
    }
    lay.panel = r;
}

/// Go to `secs` in the song that is playing (the big player's time line), on a thread of its own.
fn seek_to(secs: f32) {
    let _ = std::thread::Builder::new().name("player-seek".into()).spawn(move || {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        if let Ok(mgr) = Manager::RequestAsync().and_then(|op| op.join()) {
            if let Ok(s) = mgr.GetCurrentSession() {
                let _ = s.TryChangePlaybackPositionAsync((secs.max(0.0) as f64 * 1e7) as i64).and_then(|op| op.join());
            }
        }
    });
}

/// The control whose size menu is open (a right click on it), and where that control is drawn (the menu is drawn over
/// everything, after the glass edges).
static SIZE_MENU: Mutex<Option<usize>> = Mutex::new(None);
static SIZE_MENU_AT: Mutex<Option<(Rect, Ctl, Sz)>> = Mutex::new(None);
/// The kind of control the gallery shows (its side bar).
static GAL_KIND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The kinds of control in the gallery's side bar.
const GAL_KINDS: [(&str, Icon); 5] = [
    ("All Controls", Icon::Grid),
    ("Connections", Icon::Wifi),
    ("Display & Sound", Icon::Volume),
    ("Media & Capture", Icon::Music),
    ("Tools", Icon::Settings),
];

/// Which kind (in `GAL_KINDS`) a control is.
fn ctl_kind(c: Ctl) -> usize {
    match c {
        Ctl::Wifi | Ctl::Bluetooth | Ctl::AirDrop | Ctl::Cast | Ctl::Project => 1,
        Ctl::Display | Ctl::Sound | Ctl::Dark | Ctl::Audio => 2,
        Ctl::Media | Ctl::Shot | Ctl::Record => 3,
        _ => 4,
    }
}

/// A control's size menu (a right click on it): "Size", then Small, Medium and Large (the ones it has), the one it is
/// now ticked.
fn draw_size_menu(p: &mut Painter, lay: &mut Lay, tr: Rect, c: Ctl, cur: Sz, hot: Option<Hit>) {
    let opts = ctl_sizes(c);
    let all = [(Sz::S, "Small"), (Sz::M, "Medium"), (Sz::L, "Large")];
    let row_h = 26.0;
    let n = all.iter().filter(|(s, _)| opts.contains(s)).count() as f32;
    let (w, h) = (132.0, 32.0 + row_h * n + 6.0);
    let r = Rect::new(tr.cx() - w * 0.5, tr.cy() - 6.0, w, h);
    p.fill_rounded(r, 12.0, Color::rgba(0.16, 0.16, 0.18, 0.97));
    p.stroke_rounded(r.inset(0.5), 11.5, 1.0, Color::white(0.14));
    p.text(
        "Size",
        Rect::new(r.x + 14.0, r.y + 7.0, r.w - 20.0, 20.0),
        &TextStyle::new(12.0, Color::white(0.45)).semibold(),
    );
    let mut y = r.y + 30.0;
    for (k, (sz, name)) in all.iter().enumerate() {
        if !opts.contains(sz) {
            continue;
        }
        let row = Rect::new(r.x + 6.0, y, r.w - 12.0, row_h);
        let hk = Hit::SizePick(k);
        if hot == Some(hk) {
            p.fill_rounded(row, 7.0, BLUE);
        }
        if *sz == cur {
            p.icon(Icon::Check, Rect::centered(row.x + 13.0, row.cy(), 12.0, 12.0), Color::white(0.95));
        }
        p.text(name, Rect::new(row.x + 28.0, row.y, row.w - 32.0, row.h), &TextStyle::new(13.5, Color::white(0.95)));
        lay.hits.push((row, hk));
        y += row_h;
    }
}

/// The gallery of controls (Edit Controls -> Add Control), laid out like macOS 27's: a glass window beside the Control
/// Center with the kinds of controls down the left and the controls of the chosen kind as round buttons with their
/// names; a click adds one. "Done" goes back to the Control Center. Returns where the window is.
fn draw_gallery(
    p: &mut Painter,
    win_w: f32,
    hot: Option<Hit>,
    missing: &[Ctl],
    battery: Option<(u8, bool)>,
    lay: &mut Lay,
) -> Rect {
    let white = Color::white(0.96);
    let kind = GAL_KIND.load(Ordering::Relaxed).min(GAL_KINDS.len() - 1);
    let (w, h) = (640.0, 440.0);
    let x = (win_w - 380.0 - w - 36.0).max(16.0);
    let r = Rect::new(x, 110.0, w, h);
    tile(p, lay, r, 28.0, false);
    // the side bar
    let side = Rect::new(r.x + 10.0, r.y + 10.0, 178.0, r.h - 20.0);
    p.fill_rounded(side, 19.0, Color::white(0.05));
    for (i, (name, icon)) in GAL_KINDS.iter().enumerate() {
        let row = Rect::new(side.x + 6.0, side.y + 10.0 + i as f32 * 36.0, side.w - 12.0, 32.0);
        let hk = Hit::GalKind(i);
        if i == kind {
            p.fill_rounded(row, 10.0, Color::white(0.16));
        } else if hot == Some(hk) {
            p.fill_rounded(row, 10.0, Color::white(0.07));
        }
        p.icon(*icon, Rect::centered(row.x + 17.0, row.cy(), 15.0, 15.0), Color::white(0.85));
        p.text(name, Rect::new(row.x + 34.0, row.y, row.w - 38.0, row.h), &TextStyle::new(13.0, white).medium());
        lay.hits.push((row, hk));
    }
    // the controls of that kind (only the ones not yet in the Control Center)
    let area = Rect::new(side.right() + 18.0, r.y + 18.0, r.right() - side.right() - 36.0, r.h - 18.0 - 64.0);
    p.text(GAL_KINDS[kind].0, Rect::new(area.x, area.y, area.w, 22.0), &TextStyle::new(15.0, white).semibold());
    let shown: Vec<(usize, Ctl)> =
        missing.iter().copied().enumerate().filter(|(_, c)| kind == 0 || ctl_kind(*c) == kind).collect();
    if shown.is_empty() {
        p.text(
            "Everything here is already in Control Center",
            Rect::new(area.x, area.y + 40.0, area.w, 20.0),
            &TextStyle::new(13.0, Color::white(0.5)),
        );
    }
    let cols = 4usize;
    let cw = area.w / cols as f32;
    for (n, (i, c)) in shown.iter().enumerate() {
        let (col, row) = (n % cols, n / cols);
        let top = area.y + 36.0 + row as f32 * 92.0;
        if top + 84.0 > area.bottom() {
            break;
        }
        let (cx, cy) = (area.x + cw * (col as f32 + 0.5), top + 28.0);
        let (icon, name, _, _) = ctl_info(*c, battery);
        let hk = Hit::Row(2 + *i);
        p.fill_circle(cx, cy, 26.0, Color::white(if hot == Some(hk) { 0.24 } else { 0.14 }));
        p.stroke_circle(cx, cy, 25.5, 1.0, Color::white(0.18));
        match icon {
            Some(ic) => p.icon(ic, Rect::centered(cx, cy, 24.0, 24.0), white),
            None => dark_glyph(p, cx, cy, 0.7, white),
        }
        p.text(name, Rect::new(cx - cw * 0.5, cy + 32.0, cw, 18.0), &TextStyle::new(11.5, Color::white(0.85)).center());
        lay.hits.push((Rect::centered(cx, cy + 12.0, cw - 6.0, 84.0), hk));
    }
    // the bottom: what to do, and Done
    let foot = r.bottom() - 48.0;
    p.fill_rounded(Rect::new(area.x, foot - 8.0, area.w, 1.0), 0.5, Color::white(0.10));
    p.text(
        "Click a control to add it to Control Center",
        Rect::new(area.x, foot, area.w - 100.0, 32.0),
        &TextStyle::new(12.0, Color::white(0.55)),
    );
    let done = Rect::new(r.right() - 18.0 - 86.0, foot + 1.0, 86.0, 30.0);
    p.fill_rounded(done, 15.0, if hot == Some(Hit::DoneC) { Color::rgba(0.25, 0.60, 1.0, 1.0) } else { BLUE });
    p.text("Done", done, &TextStyle::new(13.5, white).semibold().center());
    lay.hits.push((done, Hit::DoneC));
    r
}

/// Which kind of widget the widget gallery shows (an index into `WGAL_KINDS`).
static WGAL_KIND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The kinds of widget in the widget gallery's side bar (as the Control Center's gallery).
const WGAL_KINDS: [(&str, Icon); 4] = [
    ("All Widgets", Icon::Grid),
    ("Clock & Calendar", Icon::Timer),
    ("System", Icon::Cpu),
    ("Media & Timers", Icon::Music),
];

/// Which kind (in `WGAL_KINDS`) a widget is.
fn wid_kind(w: Wid) -> usize {
    match w {
        Wid::Calendar | Wid::Clock | Wid::World | Wid::Month | Wid::Year => 1,
        Wid::Battery | Wid::Processor | Wid::Memory | Wid::Uptime | Wid::Network => 2,
        Wid::Playing | Wid::Timer => 3,
    }
}

/// A widget's symbol in the gallery.
fn wid_icon(w: Wid) -> Icon {
    match w {
        Wid::Calendar | Wid::Month => Icon::Grid,
        Wid::Clock | Wid::Timer => Icon::Timer,
        Wid::Battery => Icon::Bolt,
        Wid::Processor => Icon::Cpu,
        Wid::Memory => Icon::Ram,
        Wid::Playing => Icon::Music,
        Wid::World => Icon::Globe,
        Wid::Year => Icon::Pulse,
        Wid::Uptime => Icon::Refresh,
        Wid::Network => Icon::Wifi,
    }
}

/// The gallery of widgets (Edit Widgets → Add Widget), the same window as the Control Center's gallery of controls: a
/// glass window beside the notification center with the kinds of widgets down the left and the widgets of the chosen kind
/// as round buttons with their names; a click adds one. "Done" goes back to the widgets. Returns where the window is.
fn draw_wid_gallery(p: &mut Painter, win_w: f32, hot: Option<Hit>, missing: &[Wid], lay: &mut Lay) -> Rect {
    let white = Color::white(0.96);
    let kind = WGAL_KIND.load(Ordering::Relaxed).min(WGAL_KINDS.len() - 1);
    let (w, h) = (640.0, 440.0);
    let x = (win_w - 447.4 - w - 24.0).max(16.0);
    let r = Rect::new(x, 110.0, w, h);
    tile(p, lay, r, 28.0, false);
    // the side bar
    let side = Rect::new(r.x + 10.0, r.y + 10.0, 178.0, r.h - 20.0);
    p.fill_rounded(side, 19.0, Color::white(0.05));
    for (i, (name, icon)) in WGAL_KINDS.iter().enumerate() {
        let row = Rect::new(side.x + 6.0, side.y + 10.0 + i as f32 * 36.0, side.w - 12.0, 32.0);
        // (the widget gallery's kinds are told apart from the controls' by 100 and up)
        let hk = Hit::GalKind(100 + i);
        if i == kind {
            p.fill_rounded(row, 10.0, Color::white(0.16));
        } else if hot == Some(hk) {
            p.fill_rounded(row, 10.0, Color::white(0.07));
        }
        p.icon(*icon, Rect::centered(row.x + 17.0, row.cy(), 15.0, 15.0), Color::white(0.85));
        p.text(name, Rect::new(row.x + 34.0, row.y, row.w - 38.0, row.h), &TextStyle::new(13.0, white).medium());
        lay.hits.push((row, hk));
    }
    // the widgets of that kind (only the ones not yet shown)
    let area = Rect::new(side.right() + 18.0, r.y + 18.0, r.right() - side.right() - 36.0, r.h - 18.0 - 64.0);
    p.text(WGAL_KINDS[kind].0, Rect::new(area.x, area.y, area.w, 22.0), &TextStyle::new(15.0, white).semibold());
    let shown: Vec<(usize, Wid)> =
        missing.iter().copied().enumerate().filter(|(_, w)| kind == 0 || wid_kind(*w) == kind).collect();
    if shown.is_empty() {
        p.text(
            "Everything here is already in your widgets",
            Rect::new(area.x, area.y + 40.0, area.w, 20.0),
            &TextStyle::new(13.0, Color::white(0.5)),
        );
    }
    let cols = 4usize;
    let cw = area.w / cols as f32;
    for (n, (i, wd)) in shown.iter().enumerate() {
        let (col, row) = (n % cols, n / cols);
        let top = area.y + 36.0 + row as f32 * 92.0;
        if top + 84.0 > area.bottom() {
            break;
        }
        let (cx, cy) = (area.x + cw * (col as f32 + 0.5), top + 28.0);
        let hk = Hit::Row(2 + i);
        p.fill_circle(cx, cy, 26.0, Color::white(if hot == Some(hk) { 0.24 } else { 0.14 }));
        p.stroke_circle(cx, cy, 25.5, 1.0, Color::white(0.18));
        p.icon(wid_icon(*wd), Rect::centered(cx, cy, 24.0, 24.0), white);
        p.text(
            wid_label(*wd),
            Rect::new(cx - cw * 0.5, cy + 32.0, cw, 18.0),
            &TextStyle::new(11.5, Color::white(0.85)).center(),
        );
        lay.hits.push((Rect::centered(cx, cy + 12.0, cw - 6.0, 84.0), hk));
    }
    // the bottom: what to do, and Done (the gallery's "Close" row: back to the widgets, still editing)
    let foot = r.bottom() - 48.0;
    p.fill_rounded(Rect::new(area.x, foot - 8.0, area.w, 1.0), 0.5, Color::white(0.10));
    p.text(
        "Click a widget to add it",
        Rect::new(area.x, foot, area.w - 100.0, 32.0),
        &TextStyle::new(12.0, Color::white(0.55)),
    );
    let done = Rect::new(r.right() - 18.0 - 86.0, foot + 1.0, 86.0, 30.0);
    let close = Hit::Row(2 + missing.len().max(1) + 1);
    p.fill_rounded(done, 15.0, if hot == Some(close) { Color::rgba(0.25, 0.60, 1.0, 1.0) } else { BLUE });
    p.text("Done", done, &TextStyle::new(13.5, white).semibold().center());
    lay.hits.push((done, close));
    r
}

/// The widgets' one accent (monochrome, as macOS 27's widgets in that look).
const MONO: Color = Color::rgba(1.0, 1.0, 1.0, 0.86);

/// The facts shown by About This PC: (label, value).
static ABOUT: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// Dark mode: 1 on, 0 off, -1 not known.
static DARK_ON: AtomicI8 = AtomicI8::new(-1);
/// The icons that live in the tray: (name, program).
static TRAY: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// Battery health: (read yet, percent of the original capacity (0 = unknown), charge cycles (0 = unknown)).
static BATT: Mutex<(bool, u8, u32)> = Mutex::new((false, 0, 0));
/// Minutes left as the battery itself says (0 = it does not know).
static RUN_MINS: AtomicI32 = AtomicI32::new(0);
/// Where the charge was when this stretch on battery began (since when, percent), to work out the time left.
static DROP: Mutex<Option<(Instant, u8)>> = Mutex::new(None);

/// Remember where a stretch on battery began (a charger, or a higher charge, starts it again).
fn track_batt(pct: u8, ac: bool) {
    if let Ok(mut g) = DROP.lock() {
        if ac {
            *g = None;
        } else if g.map_or(true, |(_, p)| pct > p) {
            *g = Some((Instant::now(), pct));
        }
    }
}

/// Seconds left on battery, from how fast the charge has fallen (needs a few minutes and a lost percent).
fn est_secs(pct: u8) -> Option<u32> {
    let g = DROP.lock().ok()?;
    let (since, start) = (*g)?;
    let lost = start.checked_sub(pct).filter(|l| *l > 0)?;
    let spent = since.elapsed().as_secs_f32();
    if spent < 120.0 {
        return None;
    }
    Some((spent / lost as f32 * pct as f32) as u32)
}
/// What a read of the system is for (see `MenuBar::probe`).
const P_RADIO: u8 = 1;
const P_NET: u8 = 2;
const P_TRAY: u8 = 4;
const P_BATT: u8 = 8;
const P_ABOUT: u8 = 16;
const P_WLAN: u8 = 32;
/// The cover of the music playing: the song it was read for (title and artist) and the picture.
static ART: Mutex<(String, Option<ImageData>)> = Mutex::new((String::new(), None));
/// Title, artist, playing.
static MEDIA: Mutex<(String, String, bool)> = Mutex::new((String::new(), String::new(), false));

unsafe extern "system" fn on_foreground(_h: HWINEVENTHOOK, _e: u32, _w: HWND, _o: i32, _c: i32, _t: u32, _ms: u32) {
    let h = BAR_HWND.load(Ordering::Relaxed);
    if h != 0 {
        let _ = PostMessageW(Some(HWND(h as *mut _)), WM_FRONT, WPARAM(0), LPARAM(0));
    }
}

// ---- measurements (reference pixels) ---------------------------------------------------------------------------

/// Logical pixels per reference pixel.
const K: f32 = 0.75;
const BAR_H: f32 = 38.0;
/// The capsule behind an open title.
const CAP_H: f32 = 33.0;
const CAP_Y: f32 = 2.5;
const FONT: f32 = 17.9;
/// Space between the capsule edge and a title.
const CAP_PAD: f32 = 12.5;
/// Space between two titles (text edge to text edge).
const TITLE_GAP: f32 = 28.0;
const ROW_H: f32 = 37.0;
const SEP_H: f32 = 17.0;
const PANEL_PAD: f32 = 5.0;
const PANEL_TOP: f32 = 41.0;
const PANEL_R: f32 = 18.0;
/// The menus: one panel of dark frosted glass with these corners (the macOS 27 look, in dark).
const MAC_MENUS: bool = true;
const MENU_R: f32 = 26.0;
const MENU_W: f32 = 280.0;
/// The window is this tall, so a panel has room to open.
const WIN_H: f32 = 840.0;
/// The strip of the screen edge (device pixels) that wakes a hidden bar.
const STRIP_PX: f32 = 4.0;

#[derive(Clone, Debug, PartialEq)]
enum Act {
    None,
    /// A program, link or settings page.
    Run(String),
    /// A key combination sent to the app in front.
    Keys {
        ctrl: bool,
        shift: bool,
        alt: bool,
        vk: u16,
    },
    /// The Windows key with another key.
    WinKey(u16),
    Minimize,
    Zoom,
    Close,
    Exit,
    /// Switch Wi-Fi (true) or Bluetooth (false); the panel stays open.
    Radio(bool),
    /// Bring a program forward, or start it.
    App(String),
    /// A key combination with any of the modifier keys (the Windows key too).
    Chord {
        ctrl: bool,
        shift: bool,
        alt: bool,
        win: bool,
        vk: u16,
    },
    /// Back to the control center from the menu of one of its controls.
    Back,
    /// Light (false) or dark (true) mode; the panel stays open.
    Dark(bool),
    /// Volume (true) or brightness (false) to a level in percent; the panel stays open.
    Level(bool, u8),
    /// Start a timer for this many seconds (0 stops it); the panel stays open.
    Timer(u32),
    /// A power mode: 0 balanced, 1 best performance, 2 battery saver; the panel stays open.
    Power(u8),
    /// Turn the screens off.
    DisplayOff,
    /// Open the About This PC panel.
    About,
    /// Join a saved Wi-Fi network; the panel stays open.
    Join(String),
    /// Leave the Wi-Fi network; the panel stays open.
    Leave,
    /// Close a tray program (by its program file).
    Quit(String),
    /// Close a tray program and start it again.
    Restart(String),
}

#[derive(Clone)]
struct It {
    label: String,
    hint: String,
    act: Act,
    sep: bool,
    /// Needs a second click (restart, shut down, log out).
    confirm: bool,
    chevron: bool,
    /// Greyed out and not clickable.
    dim: bool,
    /// A check mark in front (Some) and whether it is ticked.
    check: Option<bool>,
    /// A picture in front.
    img: Option<ImageData>,
    /// 0 a plain row; the macOS 27 rows: 1 a bold title with a switch, 2 a small heading, 3 a network, 4 a bold
    /// row with a chevron, 6 a password being typed (the letters are in `label`).
    style: u8,
}

fn it(label: &str, hint: &str, act: Act) -> It {
    It {
        label: label.to_string(),
        hint: hint.to_string(),
        act,
        sep: false,
        confirm: false,
        chevron: false,
        dim: false,
        check: None,
        img: None,
        style: 0,
    }
}
fn dim(label: &str) -> It {
    It { dim: true, ..it(label, "", Act::None) }
}
fn sure(label: &str, act: Act) -> It {
    It { confirm: true, ..it(label, "", act) }
}
fn sep() -> It {
    It { sep: true, ..it("", "", Act::None) }
}
fn run(cmd: &str) -> Act {
    Act::Run(cmd.to_string())
}
fn keys(ctrl: bool, shift: bool, alt: bool, vk: u16) -> Act {
    Act::Keys { ctrl, shift, alt, vk }
}
fn ctrl(vk: u8) -> Act {
    keys(true, false, false, vk as u16)
}

const VK_COMMA: u16 = 0xBC;
const VK_PLUS: u16 = 0xBB;
const VK_MINUS: u16 = 0xBD;

/// The menus an app shows after its name: `kind` 1 is a browser.
fn menu_names(kind: u8, exe: &str) -> Vec<&'static str> {
    if kind == 1 {
        let marks = if exe.contains("krypton") || exe.contains("msedge") { "Favorites" } else { "Bookmarks" };
        vec!["File", "Edit", "View", "History", marks, "Tab", "Window", "Help"]
    } else {
        vec!["File", "Edit", "Window", "Help"]
    }
}

/// What a menu holds. 0 = the logo menu, 1 = the app menu, then the named menus.
fn menu_items(i: usize, name: &str, app: &str, user: &str) -> Vec<It> {
    match (i, name) {
        (0, _) => vec![
            it("About This PC", "", Act::About),
            sep(),
            it("System Settings\u{2026}", "", run("ms-settings:")),
            it("Microsoft Store\u{2026}", "", run("ms-windows-store:")),
            sep(),
            It { chevron: true, ..it("Recent Items", "", run("shell:recent")) },
            sep(),
            it("Force Quit\u{2026}", "", run("taskmgr.exe")),
            sep(),
            it("Sleep", "", run("rundll32.exe powrprof.dll,SetSuspendState 0,1,0")),
            sure("Restart\u{2026}", run("shutdown /r /t 0")),
            sure("Shut Down\u{2026}", run("shutdown /s /t 0")),
            sep(),
            it("Lock Screen", "", run("rundll32.exe user32.dll,LockWorkStation")),
            sure(&format!("Log Out {user}\u{2026}"), run("shutdown /l")),
            sep(),
            it("Quit Notch (back to the Windows taskbar)", "", Act::Exit),
        ],
        (1, _) => vec![
            it(&format!("About {app}"), "", Act::None),
            sep(),
            it("Settings\u{2026}", "Ctrl+,", keys(true, false, false, VK_COMMA)),
            sep(),
            it(&format!("Hide {app}"), "", Act::Minimize),
            it("Hide Others", "", Act::WinKey(0x24)),
            it("Show All", "", Act::None),
            sep(),
            it(&format!("Quit {app}"), "Ctrl+Q", Act::Close),
        ],
        (_, "File") => vec![
            it("New Window", "Ctrl+N", ctrl(b'N')),
            it("New Tab", "Ctrl+T", ctrl(b'T')),
            sep(),
            it("Open\u{2026}", "Ctrl+O", ctrl(b'O')),
            it("Save", "Ctrl+S", ctrl(b'S')),
            sep(),
            it("Print\u{2026}", "Ctrl+P", ctrl(b'P')),
            sep(),
            it("Close Window", "Alt+F4", Act::Close),
        ],
        (_, "Edit") => vec![
            it("Undo", "Ctrl+Z", ctrl(b'Z')),
            it("Redo", "Ctrl+Y", ctrl(b'Y')),
            sep(),
            it("Cut", "Ctrl+X", ctrl(b'X')),
            it("Copy", "Ctrl+C", ctrl(b'C')),
            it("Paste", "Ctrl+V", ctrl(b'V')),
            it("Select All", "Ctrl+A", ctrl(b'A')),
            sep(),
            it("Find\u{2026}", "Ctrl+F", ctrl(b'F')),
        ],
        (_, "View") => vec![
            it("Reload", "Ctrl+R", ctrl(b'R')),
            sep(),
            it("Zoom In", "Ctrl++", keys(true, false, false, VK_PLUS)),
            it("Zoom Out", "Ctrl+-", keys(true, false, false, VK_MINUS)),
            it("Actual Size", "Ctrl+0", ctrl(b'0')),
            sep(),
            it("Enter Full Screen", "F11", keys(false, false, false, 0x7A)),
        ],
        (_, "History") => vec![
            it("Back", "Alt+Left", keys(false, false, true, 0x25)),
            it("Forward", "Alt+Right", keys(false, false, true, 0x27)),
            sep(),
            it("Show All History", "Ctrl+H", ctrl(b'H')),
        ],
        (_, "Bookmarks") | (_, "Favorites") => vec![
            it("Bookmark This Tab", "Ctrl+D", ctrl(b'D')),
            sep(),
            it("Show All Bookmarks", "Ctrl+Shift+O", keys(true, true, false, b'O' as u16)),
        ],
        (_, "Tab") => vec![
            it("New Tab", "Ctrl+T", ctrl(b'T')),
            it("Close Tab", "Ctrl+W", ctrl(b'W')),
            it("Reopen Closed Tab", "Ctrl+Shift+T", keys(true, true, false, b'T' as u16)),
            sep(),
            it("Next Tab", "Ctrl+Tab", keys(true, false, false, 0x09)),
            it("Previous Tab", "Ctrl+Shift+Tab", keys(true, true, false, 0x09)),
        ],
        (_, "Window") => vec![
            it("Minimize", "", Act::Minimize),
            it("Zoom", "", Act::Zoom),
            sep(),
            it("Close Window", "", Act::Close),
        ],
        _ => vec![it("Help", "F1", keys(false, false, false, 0x70))],
    }
}

const FOCUS: [&str; 4] = ["Do Not Disturb", "Work", "Sleep", "Reduce Interruptions"];

// -- the control center and the widgets: what is in them, how big, and where ------------------------------------

/// How big a control or a widget is: a small button, a wide one, a big square.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sz {
    S,
    M,
    L,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ctl {
    Wifi,
    Bluetooth,
    AirDrop,
    Media,
    Tasks,
    Cast,
    Dark,
    Shot,
    Focus,
    Display,
    Sound,
    Battery,
    Timer,
    Lock,
    Project,
    Record,
    Apps,
    Access,
    Clipboard,
    Tile,
    Audio,
}

const ALL_CTL: [Ctl; 21] = [
    Ctl::Wifi,
    Ctl::Bluetooth,
    Ctl::AirDrop,
    Ctl::Media,
    Ctl::Tasks,
    Ctl::Cast,
    Ctl::Dark,
    Ctl::Shot,
    Ctl::Focus,
    Ctl::Display,
    Ctl::Sound,
    Ctl::Battery,
    Ctl::Timer,
    Ctl::Lock,
    Ctl::Project,
    Ctl::Record,
    Ctl::Apps,
    Ctl::Access,
    Ctl::Clipboard,
    Ctl::Tile,
    Ctl::Audio,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wid {
    Calendar,
    Clock,
    Battery,
    Processor,
    Memory,
    Playing,
    Timer,
    World,
    Month,
    Year,
    Uptime,
    Network,
}

const ALL_WID: [Wid; 12] = [
    Wid::Calendar,
    Wid::Clock,
    Wid::Battery,
    Wid::Processor,
    Wid::Memory,
    Wid::Playing,
    Wid::Timer,
    Wid::World,
    Wid::Month,
    Wid::Year,
    Wid::Uptime,
    Wid::Network,
];

fn ctl_label(c: Ctl) -> &'static str {
    match c {
        Ctl::Wifi => "Wi-Fi",
        Ctl::Bluetooth => "Bluetooth",
        Ctl::AirDrop => "AirDrop",
        Ctl::Media => "Now Playing",
        Ctl::Tasks => "Task View",
        Ctl::Cast => "Screen Mirroring",
        Ctl::Dark => "Dark Mode",
        Ctl::Shot => "Screenshot",
        Ctl::Focus => "Focus",
        Ctl::Display => "Display",
        Ctl::Sound => "Sound",
        Ctl::Battery => "Battery",
        Ctl::Timer => "Timer",
        Ctl::Lock => "Lock Screen",
        Ctl::Project => "Project to Screen",
        Ctl::Record => "Screen Recording",
        Ctl::Apps => "Quick Apps",
        Ctl::Access => "Accessibility",
        Ctl::Clipboard => "Clipboard",
        Ctl::Tile => "Tile Windows",
        Ctl::Audio => "Mute",
    }
}

fn wid_label(w: Wid) -> &'static str {
    match w {
        Wid::Calendar => "Calendar",
        Wid::Clock => "Clock",
        Wid::Battery => "Battery",
        Wid::Processor => "Processor",
        Wid::Memory => "Memory",
        Wid::Playing => "Now Playing",
        Wid::Timer => "Timer",
        Wid::World => "World Clock",
        Wid::Month => "Month",
        Wid::Year => "Year Progress",
        Wid::Uptime => "Uptime",
        Wid::Network => "Network",
    }
}

/// The sizes a control can have.
fn ctl_sizes(c: Ctl) -> &'static [Sz] {
    match c {
        Ctl::Display | Ctl::Sound => &[Sz::S, Sz::M, Sz::L],
        Ctl::Media => &[Sz::M, Sz::L],
        _ => &[Sz::S, Sz::M, Sz::L],
    }
}

/// Columns and rows of the grid a control covers (the control center has four columns).
fn ctl_dims(c: Ctl, s: Sz) -> (usize, usize) {
    match (c, s) {
        (Ctl::Display | Ctl::Sound, Sz::S) => (2, 1),
        (Ctl::Display | Ctl::Sound, Sz::L) => (1, 2),
        (Ctl::Display | Ctl::Sound, _) => (4, 1),
        (Ctl::Media, Sz::L) => (2, 2),
        (Ctl::Media, _) => (4, 1),
        (_, Sz::S) => (1, 1),
        (_, Sz::M) => (2, 1),
        (_, Sz::L) => (2, 2),
    }
}

/// Columns and rows of a widget (the widget column has two columns).
fn wid_dims(s: Sz) -> (usize, usize) {
    match s {
        Sz::S => (1, 1),
        Sz::M => (2, 1),
        Sz::L => (2, 2),
    }
}

const CC_ROWS: usize = 7;
const WD_ROWS: usize = 3;
const CC_TOP: f32 = 53.5;
const CC_COLW: f32 = 77.5;
const CC_COLG: f32 = 17.5;
const CC_ROWH: f32 = 78.0;
const CC_ROWG: f32 = 17.0;
const BLUE: Color = Color::rgba(0.04, 0.52, 1.0, 1.0);

/// Where each thing goes: the first free spot, reading left to right and top to bottom (None: no room).
fn pack(sizes: &[(usize, usize)], cols: usize, rows: usize) -> Vec<Option<(usize, usize)>> {
    let mut used = vec![false; cols * rows];
    let mut out = Vec::with_capacity(sizes.len());
    for &(w, h) in sizes {
        let mut at = None;
        if w >= 1 && h >= 1 && w <= cols && h <= rows {
            'scan: for r in 0..=(rows - h) {
                for c in 0..=(cols - w) {
                    let free = (0..h).all(|dy| (0..w).all(|dx| !used[(r + dy) * cols + c + dx]));
                    if free {
                        at = Some((c, r));
                        break 'scan;
                    }
                }
            }
        }
        if let Some((c, r)) = at {
            for dy in 0..h {
                for dx in 0..w {
                    used[(r + dy) * cols + c + dx] = true;
                }
            }
        }
        out.push(at);
    }
    out
}

fn fits_ctl(v: &[(Ctl, Sz)]) -> bool {
    let sizes: Vec<(usize, usize)> = v.iter().map(|&(c, s)| ctl_dims(c, s)).collect();
    pack(&sizes, 4, CC_ROWS).iter().all(|s| s.is_some())
}

fn fits_wid(v: &[(Wid, Sz)]) -> bool {
    let sizes: Vec<(usize, usize)> = v.iter().map(|&(_, s)| wid_dims(s)).collect();
    pack(&sizes, 2, WD_ROWS).iter().all(|s| s.is_some())
}

fn default_ctls() -> Vec<(Ctl, Sz)> {
    // iOS 27's layout: the switches and Now Playing at the top, the tall Display and Sound sliders beside two
    // small buttons, Focus under them, then two rows of round buttons
    vec![
        (Ctl::Wifi, Sz::M),
        (Ctl::Media, Sz::L),
        (Ctl::Bluetooth, Sz::M),
        (Ctl::Lock, Sz::S),
        (Ctl::Audio, Sz::S),
        (Ctl::Display, Sz::L),
        (Ctl::Sound, Sz::L),
        (Ctl::Focus, Sz::M),
        (Ctl::Timer, Sz::S),
        (Ctl::Shot, Sz::S),
        (Ctl::Tasks, Sz::S),
        (Ctl::Record, Sz::S),
        (Ctl::Dark, Sz::S),
        (Ctl::Cast, Sz::S),
        (Ctl::AirDrop, Sz::S),
        (Ctl::Clipboard, Sz::S),
    ]
}

fn default_wids() -> Vec<(Wid, Sz)> {
    vec![(Wid::Calendar, Sz::S), (Wid::Clock, Sz::S)]
}

fn layout_file() -> std::path::PathBuf {
    app_dir().join("controlcenter.txt")
}

fn write_layout(ctls: &[(Ctl, Sz)], wids: &[(Wid, Sz)]) {
    let mut s = String::from("v layout 2\n");
    for (c, z) in ctls {
        s.push_str(&format!("c {c:?} {z:?}\n"));
    }
    for (w, z) in wids {
        s.push_str(&format!("w {w:?} {z:?}\n"));
    }
    let _ = std::fs::write(layout_file(), s);
}

/// What the person chose last time (the standard layout when there is nothing saved or the file makes no sense).
fn read_layout() -> (Vec<(Ctl, Sz)>, Vec<(Wid, Sz)>) {
    let Ok(text) = std::fs::read_to_string(layout_file()) else {
        return (default_ctls(), default_wids());
    };
    let (mut cv, mut wv): (Vec<(Ctl, Sz)>, Vec<(Wid, Sz)>) = (Vec::new(), Vec::new());
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(kind), Some(name), Some(size)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let sz = match size {
            "S" => Sz::S,
            "M" => Sz::M,
            "L" => Sz::L,
            _ => continue,
        };
        if kind == "c" {
            if let Some(c) = ALL_CTL.iter().copied().find(|c| format!("{c:?}") == name) {
                if ctl_sizes(c).contains(&sz) && !cv.iter().any(|(k, _)| *k == c) {
                    cv.push((c, sz));
                }
            }
        } else if kind == "w" {
            if let Some(w) = ALL_WID.iter().copied().find(|w| format!("{w:?}") == name) {
                if !wv.iter().any(|(k, _)| *k == w) {
                    wv.push((w, sz));
                }
            }
        }
    }
    // once: the Display and Sound sliders become iOS 27's tall ones (Edit Controls can make them wide again)
    if !text.lines().any(|l| l.trim() == "v layout 2") {
        for (c, z) in cv.iter_mut() {
            if matches!(*c, Ctl::Display | Ctl::Sound) {
                *z = Sz::L;
            }
        }
        if !fits_ctl(&cv) {
            cv = default_ctls();
        }
        if fits_wid(&wv) {
            write_layout(&cv, &wv);
        }
    }
    if !fits_ctl(&cv) || !fits_wid(&wv) {
        return (default_ctls(), default_wids());
    }
    (cv, wv)
}

/// The timer: when it ends and how long it was set for.
static TIMER: Mutex<Option<(Instant, u32)>> = Mutex::new(None);

/// Seconds left and the length it was set for (None: no timer is running).
fn timer_state() -> Option<(f32, u32)> {
    let g = TIMER.lock().ok()?;
    let (end, total) = (*g)?;
    Some((end.saturating_duration_since(Instant::now()).as_secs_f32(), total))
}

/// Once a second: ring when the timer is up. True while a timer is running (or has just ended).
fn timer_tick() -> bool {
    match timer_state() {
        Some((left, _)) if left <= 0.0 => {
            if let Ok(mut g) = TIMER.lock() {
                *g = None;
            }
            let _ = std::thread::Builder::new().name("bar-timer".into()).spawn(|| {
                // the system's own "ding", three times (PowerShell plays it without a window)
                let _ = hidden_out(
                    "powershell",
                    &[
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "1..3 | ForEach-Object { [System.Media.SystemSounds]::Asterisk.Play(); Start-Sleep -Milliseconds 700 }",
                    ],
                );
            });
            true
        }
        Some(_) => true,
        None => false,
    }
}

fn mmss(secs: f32) -> String {
    let s = secs.max(0.0).ceil() as u32;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The picture (None: the half-filled circle of dark mode), a short title, the second line and whether it is on.
fn ctl_info(c: Ctl, battery: Option<(u8, bool)>) -> (Option<Icon>, &'static str, String, bool) {
    let onoff = |on: bool| String::from(if on { "On" } else { "Off" });
    match c {
        Ctl::Wifi => {
            let on = WIFI_ON.load(Ordering::Relaxed) == 1;
            let ssid = SSID.lock().map(|s| s.clone()).unwrap_or_default();
            let sub = if !on {
                String::from("Off")
            } else if ssid.is_empty() {
                String::from("On")
            } else {
                ssid
            };
            (Some(Icon::Wifi), "Wi-Fi", sub, on)
        }
        Ctl::Bluetooth => {
            let on = BT_ON.load(Ordering::Relaxed) == 1;
            (Some(Icon::Bluetooth), "Bluetooth", onoff(on), on)
        }
        Ctl::AirDrop => (Some(Icon::Phone), "AirDrop", String::from("Off"), false),
        Ctl::Tasks => (Some(Icon::Grid), "Tasks", String::new(), false),
        Ctl::Cast => (Some(Icon::Control), "Mirror", String::new(), false),
        Ctl::Dark => {
            let on = DARK_ON.load(Ordering::Relaxed) == 1;
            (None, "Dark Mode", onoff(on), on)
        }
        Ctl::Shot => (Some(Icon::Camera), "Capture", String::new(), false),
        Ctl::Focus => (Some(Icon::Moon), "Focus", String::new(), false),
        Ctl::Battery => {
            let sub = battery.map(|(p, _)| format!("{p}%")).unwrap_or_else(|| String::from("None"));
            (Some(Icon::Bolt), "Battery", sub, false)
        }
        Ctl::Timer => {
            let left = timer_state();
            (Some(Icon::Timer), "Timer", left.map(|(l, _)| mmss(l)).unwrap_or_default(), left.is_some())
        }
        Ctl::Lock => (Some(Icon::Lock), "Lock", String::new(), false),
        Ctl::Project => (Some(Icon::Image), "Project", String::new(), false),
        Ctl::Record => (Some(Icon::Pulse), "Record", String::new(), false),
        Ctl::Apps => (Some(Icon::Package), "Apps", String::new(), false),
        Ctl::Access => (Some(Icon::Mouse), "Access", String::new(), false),
        Ctl::Clipboard => (Some(Icon::Clipboard), "Clipboard", String::new(), false),
        Ctl::Tile => (Some(Icon::Copy), "Tile", String::new(), false),
        Ctl::Audio => (Some(Icon::Mute), "Mute", String::new(), false),
        Ctl::Media | Ctl::Display | Ctl::Sound => (None, "", String::new(), false),
    }
}

/// The part of a control that has its own action (the round picture of a switch, which turns it on or off).
fn own_hit(c: Ctl) -> Option<Hit> {
    match c {
        Ctl::Wifi => Some(Hit::Wifi),
        Ctl::Bluetooth => Some(Hit::Bluetooth),
        Ctl::Dark => Some(Hit::Dark),
        Ctl::Audio => Some(Hit::Mute),
        _ => None,
    }
}

// -- dates for the widgets ----------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Now {
    y: i32,
    mo: i32,
    dow: i32,
    d: i32,
    h: i32,
    mi: i32,
    s: i32,
}

fn now_local() -> Now {
    let t = unsafe { GetLocalTime() };
    Now {
        y: t.wYear as i32,
        mo: (t.wMonth as i32).clamp(1, 12),
        dow: (t.wDayOfWeek as i32).clamp(0, 6),
        d: t.wDay as i32,
        h: t.wHour as i32,
        mi: t.wMinute as i32,
        s: t.wSecond as i32,
    }
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn month_days(y: i32, m: i32) -> i32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
    }
}

fn year_day(n: &Now) -> i32 {
    (1..n.mo).map(|m| month_days(n.y, m)).sum::<i32>() + n.d
}

const DAYS: [&str; 7] = ["SUNDAY", "MONDAY", "TUESDAY", "WEDNESDAY", "THURSDAY", "FRIDAY", "SATURDAY"];
const MONTHS: [&str; 12] = [
    "JANUARY",
    "FEBRUARY",
    "MARCH",
    "APRIL",
    "MAY",
    "JUNE",
    "JULY",
    "AUGUST",
    "SEPTEMBER",
    "OCTOBER",
    "NOVEMBER",
    "DECEMBER",
];

fn time12(n: &Now) -> String {
    format!("{}:{:02}", if n.h % 12 == 0 { 12 } else { n.h % 12 }, n.mi)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Side {
    More,
    Cpu,
    Ram,
    Battery,
    Bluetooth,
    Wifi,
    Input,
    Siri,
    Control,
    Clock,
}

/// A title or status item on the bar.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Bar {
    /// 0 = the logo, 1 = the app name, then the app's menus.
    Menu(usize),
    Side(Side),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Panel {
    Menu(usize),
    Wifi,
    Bluetooth,
    Battery,
    Tray,
    /// The menu of one tray program (the one in `tray_sel`).
    TrayMenu,
    /// About This PC, under the logo.
    About,
    Cpu,
    Ram,
    Control,
    Focus,
    Clock,
    ClockEdit,
    /// The menu of one control of the control center.
    Ctl(Ctl),
    /// The gallery that adds a control.
    AddCtl,
}

impl Panel {
    /// Panels that are a plain list of rows.
    fn is_dropdown(self) -> bool {
        matches!(
            self,
            Panel::Menu(_)
                | Panel::Wifi
                | Panel::Bluetooth
                | Panel::Battery
                | Panel::Tray
                | Panel::TrayMenu
                | Panel::About
                | Panel::Cpu
                | Panel::Ram
                | Panel::ClockEdit
                | Panel::Ctl(_)
                | Panel::AddCtl
        )
    }

    fn bar(self) -> Bar {
        match self {
            Panel::Menu(i) => Bar::Menu(i),
            Panel::About => Bar::Menu(0),
            Panel::Wifi => Bar::Side(Side::Wifi),
            Panel::Bluetooth => Bar::Side(Side::Bluetooth),
            Panel::Battery => Bar::Side(Side::Battery),
            Panel::Tray | Panel::TrayMenu => Bar::Side(Side::More),
            Panel::Cpu => Bar::Side(Side::Cpu),
            Panel::Ram => Bar::Side(Side::Ram),
            Panel::Control | Panel::Focus | Panel::Ctl(_) | Panel::AddCtl => Bar::Side(Side::Control),
            Panel::Clock | Panel::ClockEdit => Bar::Side(Side::Clock),
        }
    }
}

/// Something in an open panel that answers the pointer.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Row(usize),
    Wifi,
    Bluetooth,
    Prev,
    Play,
    Next,
    Dark,
    Mute,
    Display,
    Sound,
    /// A control of the control center (its place in the list).
    Tile(usize),
    /// The badge that removes a control while editing.
    Remove(usize),
    EditControls,
    DoneC,
    AddCtl,
    Focus(usize),
    FocusSettings,
    /// A widget, and the badge that removes it.
    WTile(usize),
    WRemove(usize),
    EditWidgets,
    DoneW,
    AddWid,
    /// Back to the Control Center (from the big player).
    CcBack,
    /// The big player's time line.
    Seek,
    /// A size in a control's size menu (Small, Medium, Large).
    SizePick(usize),
    /// A kind of control in the gallery's side bar.
    GalKind(usize),
    Gear,
}

#[derive(Default, Clone)]
struct Lay {
    items: Vec<(Rect, Bar)>,
    panel: Rect,
    hits: Vec<(Rect, Hit)>,
    /// The track of a slider (the thing dragged).
    tracks: Vec<(Rect, Hit)>,
    /// Pieces of blur behind the panel: rectangle, corner radius, opacity.
    glass: Vec<(Rect, f32, f32)>,
    /// Tiles and cards that get the bending glass edge: rectangle and corner radius.
    rims: Vec<(Rect, f32)>,
    /// Menus of clear liquid glass (the clear look): rectangle and corner radius.
    menus: Vec<(Rect, f32)>,
    /// The "Add" button while editing (the gallery opens under it).
    add: Rect,
}

/// What the app should do for the bar.
pub enum BarCmd {
    Quit,
    /// The Siri icon was clicked: the screen pixel it sits at (centre x) and the bar's bottom edge.
    Siri(i32, i32),
    Volume(f32),
    /// The volume pop-up's speaker icon was clicked: the next output.
    NextOutput,
    Brightness(u8),
}

pub struct MenuBar {
    hwnd: HWND,
    host: Host,
    res: Res,
    cfg: MenubarCfg,
    keep_top: bool,
    /// Half the width of the strip in the middle where the pointer goes through to the notch.
    notch_half: f32,
    mon: HMONITOR,
    ui_scale: f32,
    scale: f32,
    win_w: f32,
    win_px: (i32, i32, i32, i32),
    region: Option<u8>,
    shown: bool,
    hook: Option<HWINEVENTHOOK>,
    // what the bar shows
    app_name: String,
    exe: String,
    kind: u8,
    target: isize,
    user: String,
    clock: String,
    battery: Option<(u8, bool)>,
    lang: String,
    logo: Option<ImageData>,
    // the panels
    lay: Lay,
    open: Option<Panel>,
    /// The panel being drawn: `open`, or the one that is closing.
    pan: Option<Panel>,
    pan_t: f32,
    /// The panel that comes next, once the one on show has gone (moving between the Control Center and a control's
    /// menu: no jump).
    pan_next: Option<Panel>,
    pan_to: f32,
    /// Dark words (the bar is over something light) on the left and the right.
    dark_l: bool,
    dark_r: bool,
    ticks: u32,
    tray: Vec<(String, String, Option<ImageData>)>,
    hot: Option<Hit>,
    armed: Option<usize>,
    pressed: Option<Hit>,
    drag: Option<(Hit, Rect)>,
    drag_value: f32,
    volume: f32,
    brightness: f32,
    cmds: Vec<BarCmd>,
    // the slide
    hide_t: f32,
    hide_to: f32,
    /// The springs that move `pan_t` and `hide_t` (the same kind of spring the notch uses).
    pan_s: Spring,
    hide_s: Spring,
    /// Since when the pointer has been away from the bar.
    away: Option<Instant>,
    /// Since when the pointer has rested on the top edge of a hidden bar.
    reveal: Option<Instant>,
    /// The tray program whose menu is open.
    tray_sel: usize,
    /// How many rows the open dropdown was drawn with.
    menu_rows: usize,
    poll_on: bool,
    anim_on: bool,
    last_tick: Instant,
    tracking: bool,
    // the glass edge of the tiles
    rims: Vec<(Rect, RimPic)>,
    /// The screen behind each tile, blurred by us (the system's own blur smears and cannot be tuned).
    blurs: Vec<(Rect, RimPic)>,
    rims_for: Option<Panel>,
    rim_busy: bool,
    rim_a: f32,
    excl: bool,
    tune: crate::refract::Tune,
    rim_tx: mpsc::Sender<RimJob>,
    rim_rx: mpsc::Receiver<RimJob>,
    blur_tx: mpsc::Sender<BlurJob>,
    blur_rx: mpsc::Receiver<BlurJob>,
    /// The blur behind the cards is being made again and again (while a panel with cards is open).
    live: bool,
    /// How far the blur has faded in (0 - 1), and the system blur out.
    blur_a: f32,
    // the load readouts and the list of top programs
    cpu_prev: (u64, u64),
    procs_slot: crate::procs::Slot,
    procs_keep: Option<Arc<AtomicBool>>,
    snaps: u32,
    top_cpu: Vec<TopRow>,
    top_ram: Vec<TopRow>,
    ram_sum: (u64, u64),
    icons: HashMap<String, Option<ImageData>>,
    // what the control center and the widget column hold, and whether they are being edited
    ctls: Vec<(Ctl, Sz)>,
    wids: Vec<(Wid, Sz)>,
    cedit: bool,
    wedit: bool,
    /// The power mode last picked here (the system has no quick way to ask).
    power: u8,
}

impl MenuBar {
    pub fn new(gfx: &Gfx, compositor: Compositor) -> windows::core::Result<Self> {
        let hwnd = create_window()?;
        let mut host = Host::new_shared(hwnd, gfx, 64, 64, compositor)?;
        host.prewarm_glass(16);
        let res = Res::new(gfx)?;
        BAR_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
        let hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(on_foreground),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        let logo = std::fs::read(app_dir().join("menubar-logo.png")).ok().and_then(|b| decode(&b, 96));
        let (rim_tx, rim_rx) = mpsc::channel();
        let (blur_tx, blur_rx) = mpsc::channel();
        let (ctls, wids) = read_layout();
        Ok(Self {
            hwnd,
            host,
            res,
            cfg: MenubarCfg::default(),
            keep_top: true,
            notch_half: 140.0,
            mon: HMONITOR::default(),
            ui_scale: 1.0,
            scale: 1.0,
            win_w: 0.0,
            win_px: (0, 0, 0, 0),
            region: None,
            shown: false,
            hook: Some(hook),
            app_name: "Finder".to_string(),
            exe: String::new(),
            kind: 0,
            target: 0,
            user: std::env::var("USERNAME").unwrap_or_default(),
            clock: String::new(),
            battery: None,
            lang: "A".to_string(),
            logo,
            lay: Lay::default(),
            open: None,
            pan: None,
            pan_t: 0.0,
            pan_next: None,
            pan_to: 0.0,
            dark_l: false,
            dark_r: false,
            ticks: 0,
            tray: Vec::new(),
            hot: None,
            armed: None,
            pressed: None,
            drag: None,
            drag_value: 0.0,
            volume: 0.5,
            brightness: 0.5,
            cmds: Vec::new(),
            hide_t: 0.0,
            hide_to: 0.0,
            pan_s: Spring::unit(0.0, 0.2, 1.0),
            hide_s: Spring::unit(0.0, 0.3, 1.0),
            away: None,
            reveal: None,
            tray_sel: 0,
            menu_rows: 0,
            poll_on: false,
            anim_on: false,
            last_tick: Instant::now(),
            tracking: false,
            rims: Vec::new(),
            blurs: Vec::new(),
            rims_for: None,
            rim_busy: false,
            rim_a: 0.0,
            excl: false,
            tune: {
                // the lit edges are drawn by `rim()` (top left and bottom right, fading out), not by the glass
                let mut t = crate::refract::Tune::from(&crate::config::GlassCfg::default());
                t.edge_light = 0.0;
                t.width = 10.0;
                t.pull = 7.0;
                t
            },
            rim_tx,
            rim_rx,
            blur_tx,
            blur_rx,
            live: false,
            blur_a: 0.0,
            cpu_prev: (0, 0),
            procs_slot: Arc::new(Mutex::new(None)),
            procs_keep: None,
            snaps: 0,
            top_cpu: Vec::new(),
            top_ram: Vec::new(),
            ram_sum: (0, 0),
            icons: HashMap::new(),
            ctls,
            wids,
            cedit: false,
            wedit: false,
            power: 0,
        })
    }

    /// New settings (or a first start).
    pub fn configure(
        &mut self,
        gfx: &Gfx,
        cfg: &MenubarCfg,
        keep_top: bool,
        notch_w: f32,
        mon: HMONITOR,
        ui_scale: f32,
    ) {
        let old_hide = self.cfg.auto_hide;
        self.cfg = cfg.clone();
        self.keep_top = keep_top;
        self.notch_half = (notch_w * 0.5 + 10.0) / K;
        self.mon = mon;
        self.ui_scale = ui_scale;
        if old_hide != cfg.auto_hide || !self.shown {
            self.region = None;
            self.hide_t = 1.0;
            self.hide_to = self.hide_t;
            self.stop_poll();
        }
        self.place();
        self.refresh();
        self.probe(P_RADIO);
        unsafe {
            SetTimer(Some(self.hwnd), T_TICK, 1000, None);
            SetTimer(Some(self.hwnd), T_SAMPLE, 500, None);
        }
        self.draw(gfx);
    }

    pub fn relocate(&mut self, gfx: &Gfx, mon: HMONITOR, ui_scale: f32) {
        self.mon = mon;
        self.ui_scale = ui_scale;
        self.place();
        self.draw(gfx);
    }

    pub fn recover(&mut self, gfx: &Gfx) {
        let _ = self.host.set_rendering_device(gfx);
        if let Ok(r) = Res::new(gfx) {
            self.res = r;
        }
        self.draw(gfx);
    }

    /// Things for the app to do (quit, volume, brightness), to be run once the message is handled.
    pub fn take_cmds(&mut self) -> Vec<BarCmd> {
        std::mem::take(&mut self.cmds)
    }

    // -- geometry ------------------------------------------------------------------------------

    /// What the pop-ups asked for (a volume, a brightness, the next output) goes to the app.
    fn take_toast_cmds(&mut self) {
        if let Some(v) = crate::toasts::take_volume() {
            self.cmds.push(BarCmd::Volume(v));
        }
        if let Some(b) = crate::toasts::take_brightness() {
            self.cmds.push(BarCmd::Brightness(b));
        }
        if crate::toasts::take_next_output() {
            self.cmds.push(BarCmd::NextOutput);
        }
        if crate::toasts::take_quit() {
            self.cmds.push(BarCmd::Quit);
        }
    }

    /// "Always show" reserves the bar's strip at the top of the screen (as the taskbar does at the bottom), so windows that
    /// fill the screen start below it; otherwise the reservation is given back.
    fn appbar(&self, on: bool) {
        use windows::Win32::UI::Shell::{SHAppBarMessage, APPBARDATA};
        let was = APPBAR_ON.swap(on, Ordering::Relaxed);
        unsafe {
            let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, ..Default::default() };
            if !on {
                if was {
                    SHAppBarMessage(1, &mut abd); // ABM_REMOVE
                }
                RESERVED_PX.store(0, Ordering::Relaxed);
                return;
            }
            if !was {
                SHAppBarMessage(0, &mut abd); // ABM_NEW
            }
            let (x, y, w, _) = self.win_px;
            let h = (BAR_H * self.scale).ceil() as i32;
            abd.uEdge = 1; // ABE_TOP
            abd.rc = windows::Win32::Foundation::RECT { left: x, top: y, right: x + w, bottom: y + h };
            SHAppBarMessage(2, &mut abd); // ABM_QUERYPOS
            abd.rc.bottom = abd.rc.top + h;
            SHAppBarMessage(3, &mut abd); // ABM_SETPOS
            RESERVED_PX.store(h, Ordering::Relaxed);
        }
    }

    fn place(&mut self) {
        if self.mon.is_invalid() {
            return;
        }
        unsafe {
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(self.mon, &mut mi).as_bool() {
                return;
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(self.mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let scale = dx as f32 / 96.0 * self.ui_scale * K;
            let m = mi.rcMonitor;
            let wpx = m.right - m.left;
            let hpx = (WIN_H * scale).ceil() as i32;
            let geom = (m.left, m.top, wpx, hpx);
            if geom != self.win_px || (scale - self.scale).abs() > 0.0001 {
                self.scale = scale;
                self.win_w = wpx as f32 / scale;
                self.win_px = geom;
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), geom.0, geom.1, wpx, hpx, SWP_NOACTIVATE);
                let _ = self.host.resize(wpx, hpx);
                self.region = None;
            }
            if !self.shown {
                self.shown = true;
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
        // (always show: the bar's strip is reserved; auto-hide: it is given back)
        self.appbar(!self.cfg.auto_hide);
        self.set_region();
        self.raise();
    }

    fn raise(&self) {
        unsafe {
            // right under the notch when the notch is a topmost window (then the bar's blur goes under it),
            // otherwise on top as before
            let n = NOTCH_HWND.load(Ordering::Relaxed);
            let notch = HWND(n as *mut _);
            let under = BAR_LIVE_ONLY
                && n != 0
                && notch != self.hwnd
                && IsWindowVisible(notch).as_bool()
                && (GetWindowLongPtrW(notch, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0) != 0;
            let after = if under { notch } else { HWND_TOPMOST };
            let _ = SetWindowPos(self.hwnd, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    /// Whether the notch's window is in front of the bar (then the bar's blur runs on under it).
    fn notch_over(&self) -> bool {
        let n = NOTCH_HWND.load(Ordering::Relaxed);
        if n == 0 {
            return false;
        }
        let notch = HWND(n as *mut _);
        unsafe {
            if !IsWindowVisible(notch).as_bool() {
                return false;
            }
            let mut h = self.hwnd;
            for _ in 0..64 {
                match GetWindow(h, GW_HWNDPREV) {
                    Ok(p) if !p.is_invalid() => {
                        if p == notch {
                            return true;
                        }
                        h = p;
                    }
                    _ => return false,
                }
            }
        }
        false
    }

    fn hidden(&self) -> bool {
        self.hide_t > 0.99 && self.hide_to > 0.5 && self.open.is_none() && self.pan.is_none()
    }

    /// Clicks land on the bar (and on an open panel); a hidden bar only keeps a thin strip at the top edge.
    fn set_region(&mut self) {
        let mode = if self.open.is_some() || self.pan.is_some() {
            1u8
        } else if crate::toasts::active() {
            3
        } else if self.hidden() {
            2
        } else {
            0
        };
        if self.region == Some(mode) || self.win_px.2 == 0 {
            return;
        }
        self.region = Some(mode);
        let (wpx, hpx) = (self.win_px.2, self.win_px.3);
        let bottom = match mode {
            1 => hpx,
            // (auto-hide: a thin strip at the edge wakes it; always show: its whole black strip)
            2 if self.cfg.auto_hide => STRIP_PX.ceil() as i32,
            2 => (BAR_H * self.scale).ceil() as i32,
            _ => ((BAR_H + 2.0) * self.scale).ceil() as i32,
        };
        unsafe {
            let rgn = CreateRectRgn(0, 0, wpx, bottom.min(hpx));
            if mode == 3 {
                // the bar and the corner where the pop-ups show (the rest of the window lets clicks through)
                let z = crate::toasts::zone(self.win_w);
                let s = self.scale;
                let zr = CreateRectRgn((z.x * s).floor() as i32, 0, wpx, (z.bottom() * s).ceil() as i32);
                region_or(rgn, zr);
            }
            SetWindowRgn(self.hwnd, Some(rgn), false);
        }
    }

    // -- what the bar shows ----------------------------------------------------------------------

    /// Read the clock, the battery, the app in front and the input language. True when something changed.
    fn refresh(&mut self) -> bool {
        let mut changed = false;
        let clock = clock_text(self.cfg.clock_24h);
        if clock != self.clock {
            self.clock = clock;
            changed = true;
        }
        let bat = battery();
        if let Some((p, ac)) = bat {
            track_batt(p, ac);
        }
        if bat != self.battery {
            self.battery = bat;
            changed = true;
        }
        if let Some((name, exe, kind, target, lang)) = front_app() {
            if name != self.app_name || target != self.target || lang != self.lang || exe != self.exe {
                if name != self.app_name || exe != self.exe {
                    // the menus belong to the app: an open one would show another app's items
                    if matches!(self.open, Some(Panel::Menu(i)) if i > 0) {
                        self.open_panel(None);
                    }
                }
                if name != self.app_name {
                    name_swap(&self.app_name);
                }
                self.app_name = name;
                self.exe = exe;
                self.kind = kind;
                self.target = target;
                self.lang = lang;
                changed = true;
            }
        }
        changed
    }

    /// Read things from the system on a worker thread (`what` is P_RADIO for the switches and the theme, P_NET for
    /// the network name and the music, P_TRAY for the tray icons, P_BATT for the battery health). It posts WM_DATA
    /// when done.
    fn probe(&self, what: u8) {
        let h = self.hwnd.0 as isize;
        let _ = std::thread::Builder::new().name("bar-probe".into()).spawn(move || {
            unsafe {
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
            }
            if what & P_RADIO != 0 {
                let f = |on: Option<bool>| match on {
                    Some(true) => 1,
                    Some(false) => 0,
                    None => -1,
                };
                WIFI_ON.store(f(crate::sys::radio::is_on(RadioKind::WiFi)), Ordering::Relaxed);
                BT_ON.store(f(crate::sys::radio::is_on(RadioKind::Bluetooth)), Ordering::Relaxed);
                let theme = hidden_out(
                    "reg",
                    &["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize", "/v", "AppsUseLightTheme"],
                );
                if let Some(t) = theme {
                    if let Some(l) = t.lines().find(|l| l.contains("AppsUseLightTheme")) {
                        DARK_ON.store(l.trim_end().ends_with("0x0") as i8, Ordering::Relaxed);
                    }
                }
            }
            if what & (P_NET | P_MEDIA) != 0 {
                if what & P_NET != 0 {
                    let ssid = read_ssid();
                    if let Ok(mut g) = SSID.lock() {
                        *g = ssid;
                    }
                }
                let mut media = (String::new(), String::new(), false);
                let mut cover = false;
                if let Ok(mgr) = Manager::RequestAsync().and_then(|op| op.join()) {
                    if let Ok(s) = mgr.GetCurrentSession() {
                        if let Ok(props) = s.TryGetMediaPropertiesAsync().and_then(|o| o.join()) {
                            media.0 = props.Title().map(|t| t.to_string()).unwrap_or_default();
                            media.1 = props.Artist().map(|t| t.to_string()).unwrap_or_default();
                            // the picture is read once per song (the notch reads it the same way)
                            let key = format!("{}\u{1}{}", media.0, media.1);
                            if !media.0.is_empty() && ART.lock().map(|g| g.0 != key).unwrap_or(false) {
                                let img = props.Thumbnail().ok().and_then(|t| crate::modules::media::load_thumbnail(&t));
                                // (a cover that is not there yet is looked for again next time)
                                if img.is_some() {
                                    if let Ok(mut g) = ART.lock() {
                                        *g = (key, img);
                                    }
                                }
                            }
                            cover = !media.0.is_empty();
                        }
                        if let Ok(info) = s.GetPlaybackInfo() {
                            media.2 = info.PlaybackStatus().map(|st| st == Status::Playing).unwrap_or(false);
                        }
                        // the song's length and where it is (for the big player), worked out to now
                        let mut tl_now = (0.0f32, 0.0f32);
                        if let Ok(tl) = s.GetTimelineProperties() {
                            let st = tl.StartTime().map(|t| t.Duration).unwrap_or(0);
                            let end = tl.EndTime().map(|t| t.Duration).unwrap_or(0);
                            let pos = tl.Position().map(|t| t.Duration).unwrap_or(0);
                            let mut at = (pos - st) as f64 / 1e7;
                            if media.2 {
                                if let Ok(updated) = tl.LastUpdatedTime() {
                                    let now = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
                                    let now = ((now.dwHighDateTime as i64) << 32) | now.dwLowDateTime as i64;
                                    let dt = (now - updated.UniversalTime) as f64 / 1e7;
                                    if (0.0..3600.0).contains(&dt) {
                                        at += dt;
                                    }
                                }
                            }
                            tl_now = (at.max(0.0) as f32, (((end - st) as f64) / 1e7).max(0.0) as f32);
                        }
                        if let Ok(mut g) = MEDIA_TL.lock() {
                            *g = (tl_now.0, tl_now.1, Some(Instant::now()));
                        }
                    }
                }
                if !cover {
                    // nothing is playing: no picture
                    if let Ok(mut g) = ART.lock() {
                        *g = (String::new(), None);
                    }
                }
                if let Ok(mut g) = MEDIA.lock() {
                    *g = media;
                }
            }
            if what & P_WLAN != 0 {
                read_nets();
            }
            if what & P_ABOUT != 0 {
                let script = "$o=Get-CimInstance Win32_OperatingSystem;$c=Get-CimInstance Win32_Processor|Select-Object -First 1;\
                              $s=Get-CimInstance Win32_ComputerSystem;$g=Get-CimInstance Win32_VideoController|Select-Object -First 1;\
                              'Name='+$s.Name;'Model='+$s.Manufacturer+' '+$s.Model;'Windows='+$o.Caption+' ('+$o.OSArchitecture+')';\
                              'Build='+$o.Version;'Processor='+$c.Name.Trim();'Graphics='+$g.Name;\
                              'Memory='+[math]::Round($s.TotalPhysicalMemory/1GB)+' GB'";
                let t = hidden_out("powershell", &["-NoProfile", "-NonInteractive", "-Command", script]).unwrap_or_default();
                let list: Vec<(String, String)> = t
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                    .collect();
                if let Ok(mut g) = ABOUT.lock() {
                    *g = list;
                }
            }
            if what & P_TRAY != 0 {
                let t = hidden_out("reg", &["query", r"HKCU\Control Panel\NotifyIconSettings", "/s"]).unwrap_or_default();
                if let Ok(mut g) = TRAY.lock() {
                    *g = parse_tray(&t);
                }
            }
            if what & P_BATT != 0 {
                // the minutes left, as the battery says (71582788 means it does not know)
                let run = hidden_out(
                    "powershell",
                    &["-NoProfile", "-NonInteractive", "-Command", "(Get-CimInstance Win32_Battery | Select-Object -First 1).EstimatedRunTime"],
                )
                .and_then(|t| t.trim().parse::<i32>().ok())
                .filter(|m| *m > 0 && *m < 100_000)
                .unwrap_or(0);
                RUN_MINS.store(run, Ordering::Relaxed);
                // health and cycles do not change from one look to the next: they are read until they are known
                if !BATT.lock().map(|b| b.0 && b.1 > 0).unwrap_or(false) {
                    let script = "$f=(Get-CimInstance -Namespace root\\wmi -ClassName BatteryFullChargedCapacity -EA 0 | Select -First 1).FullChargedCapacity; \
                                  $d=(Get-CimInstance -Namespace root\\wmi -ClassName BatteryStaticData -EA 0 | Select -First 1).DesignedCapacity; \
                                  $c=(Get-CimInstance -Namespace root\\wmi -ClassName BatteryCycleCount -EA 0 | Select -First 1).CycleCount; \
                                  \"$f,$d,$c\"";
                    let out = hidden_out("powershell", &["-NoProfile", "-NonInteractive", "-Command", script]).unwrap_or_default();
                    let n: Vec<u32> = out.trim().split(',').map(|v| v.trim().parse().unwrap_or(0)).collect();
                    let (mut full, mut design, mut cycles) =
                        (n.first().copied().unwrap_or(0), n.get(1).copied().unwrap_or(0), n.get(2).copied().unwrap_or(0));
                    if full == 0 || design == 0 {
                        // (those need more rights on many PCs; the battery report of Windows does not)
                        let (f2, d2, c2) = battery_report();
                        (full, design) = (f2, d2);
                        if cycles == 0 {
                            cycles = c2;
                        }
                    }
                    let health = if full > 0 && design > 0 { (full as u64 * 100 / design as u64).min(100) as u8 } else { 0 };
                    if let Ok(mut g) = BATT.lock() {
                        *g = (true, health, cycles);
                    }
                } else if let Ok(mut g) = BATT.lock() {
                    g.0 = true;
                }
            }
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_DATA, WPARAM(0), LPARAM(0));
            }
        });
    }

    // -- drawing -------------------------------------------------------------------------------

    fn draw(&mut self, gfx: &Gfx) {
        if !self.shown || self.win_px.2 == 0 {
            return;
        }
        let under = BAR_LIVE_ONLY && self.notch_over();
        // copies, so the painter (which borrows the resources) does not hold up reading the rest
        let (sc, win_w) = (self.scale, self.win_w);
        // (always show: it never slides; it fades in and out over its black strip)
        let reserve = !self.cfg.auto_hide;
        let ht = self.hide_t.clamp(0.0, 1.0);
        let dy = if reserve { 0.0 } else { -self.hide_t * (BAR_H + 2.0) };
        let (pan, hot, armed) = (self.pan, self.hot, self.armed);
        // the spring already eases; the words and fills come in a little faster than the panel grows
        let e = self.pan_t.clamp(0.0, 1.0);
        // (only a Control Center button's menu morphs: everything else opens the way it always did)
        let morphing =
            matches!(self.pan, Some(Panel::Ctl(_) | Panel::Focus)) && MORPH_O.lock().ok().and_then(|g| *g).is_some();
        // (while it morphs, the contents come in once the shape has nearly formed)
        let fa = if morphing {
            let u = ((e - 0.10) / 0.55).clamp(0.0, 1.0);
            u * u * (3.0 - 2.0 * u)
        } else {
            (e * 1.5).min(1.0)
        };
        let rim_a = self.rim_a;
        let blur_a = self.blur_a;
        let cards = self.lay.rims.clone();
        CARD_A.store(self.cfg.glass_blur.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        CC_RIMS.store(self.cfg.cc_rims, Ordering::Relaxed);
        CLEAR_GLASS.store(self.cfg.clear_glass, Ordering::Relaxed);
        THICK_GLASS.store(self.cfg.thick_glass, Ordering::Relaxed);
        crate::glasscap::set_glass_all(self.cfg.liquid_glass);
        crate::glasscap::set_thick_glass(self.cfg.thick_glass);
        crate::glasscap::set_lite(self.cfg.glass_lite);
        // (a panel or a pop-up open: its glass shows the desktop widgets)
        crate::glasscap::see_widgets(self.pan.is_some() || crate::toasts::active());
        // (clear glass blurs more gently: 5 px instead of 8)
        crate::glasscap::set_cc_blur(if self.cfg.clear_glass { 8.0 } else { 8.0 });
        crate::glasscap::set_clear_bend(self.cfg.clear_glass);
        // (a fifth of a Control Center button, 78 dips)
        crate::glasscap::set_clear_band(30.0 * self.scale);
        crate::glasscap::set_corner_extra(if self.cfg.cc_rims { 0.0 } else { 0.8 });
        // (where the pointer is, for the highlights and the press glow)
        {
            let mut pt = POINT::default();
            let ok = unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt).is_ok()
                    && windows::Win32::Graphics::Gdi::ScreenToClient(self.hwnd, &mut pt).as_bool()
            };
            let s = self.scale.max(0.1);
            crate::gfx::set_pointer(ok.then(|| (pt.x as f32 / s, pt.y as f32 / s)));
        }
        let (app, exe, kind) = (self.app_name.clone(), self.exe.clone(), self.kind);
        let (clock, battery, lang) = (self.clock.clone(), self.battery, self.lang.clone());
        let (notch_half, opacity) = (self.notch_half, self.cfg.opacity);
        let gmenus = self.cfg.glass_menus;
        let (cpu_pct, ram_pct) = (CPU_PCT.load(Ordering::Relaxed), RAM_PCT.load(Ordering::Relaxed));
        let (dark_l, dark_r) = (self.dark_l, self.dark_r);
        CC_DRAG.store(
            match self.drag {
                Some((Hit::Sound, _)) => 1,
                Some((Hit::Display, _)) => 2,
                Some((Hit::Seek, _)) => 3,
                _ => 0,
            },
            Ordering::Relaxed,
        );
        // what the Control Center's jelly needs this frame: the held button, how far the panel is in
        if let Ok(mut g) = CC_PRESS.lock() {
            *g = self.pressed;
        }
        if let Ok(mut g) = CC_BULGE.lock() {
            if let Ok(mut l) = CC_BULGE_LAST.lock() {
                *l = g.clone();
            }
            g.clear();
        }
        // iOS 27's Control Center: it comes in from a little larger and settles to its size as it fades in, and goes the
        // same way as it closes (its middle stays where it is): (scale, middle x, middle y)
        PLAYER_ON.store(false, Ordering::Relaxed);
        // (the size menu belongs to the open Control Center)
        if self.pan != Some(Panel::Control) {
            if let Ok(mut g) = SIZE_MENU.lock() {
                *g = None;
            }
        }
        // iOS 27's liquid morph: grown out of the press's spot from a small drop (the spring's overshoot is the jelly)
        let morph: Option<(f32, f32, f32)> = if morphing {
            MORPH_O.lock().ok().and_then(|g| *g).map(|(ox, oy)| (0.86 + 0.14 * pan_raw().max(0.0), ox, oy))
        } else {
            None
        };
        // (the drop is drawn out of the button: taller and narrower halfway through, round again at both ends)
        let mw = match morph {
            Some((zs, _, _)) => {
                let b = ((zs - 0.86) / 0.14).clamp(0.0, 1.0);
                0.03 * (std::f32::consts::PI * b).sin()
            }
            None => 0.0,
        };
        let cc_zoom = if morph.is_some() {
            morph
        } else if matches!(self.pan, Some(Panel::Control | Panel::Clock | Panel::Ctl(Ctl::Media)))
            || self.pan.is_some_and(|k| k.is_dropdown() && !matches!(k, Panel::AddCtl | Panel::ClockEdit))
        {
            let lp = self.lay.panel;
            let (zx, zy) = if lp.w > 1.0 { (lp.cx(), lp.cy()) } else { (self.win_w - 199.0, 300.0) };
            Some((1.0 + 0.06 * (1.0 - e), zx, zy))
        } else {
            None
        };
        FOCUS_T.store(e.to_bits(), Ordering::Relaxed);
        let seek_now = match self.drag {
            Some((Hit::Seek, _)) => Some(self.drag_value),
            _ => None,
        };
        let (volume, brightness) = match self.drag {
            Some((Hit::Sound, _)) => (self.drag_value, self.brightness),
            Some((Hit::Display, _)) => (self.volume, self.drag_value),
            _ => (self.volume, self.brightness),
        };
        let (ctls, wids) = (self.ctls.clone(), self.wids.clone());
        let (cedit, wedit, ram_sum) = (self.cedit, self.wedit, self.ram_sum);
        // what a dropdown holds, read before the painter takes the resources
        let list = pan.filter(|k| k.is_dropdown()).map(|k| self.items(k));
        let gal: Vec<Ctl> = if pan == Some(Panel::AddCtl) { self.missing_ctls() } else { Vec::new() };
        let wgal: Vec<Wid> = if pan == Some(Panel::ClockEdit) { self.missing_wids() } else { Vec::new() };
        let (dc, _) = match self.host.begin_draw() {
            Ok(v) => v,
            Err(err) => {
                crate::log!("menubar: begin_draw failed: {err}");
                return;
            }
        };
        let mut lay = Lay::default();
        // the pieces of live blur of the pop-ups under the bar (volume, banners, the screenshot thumbnail)
        let toast_glass: Vec<(Rect, f32, f32)>;
        {
            crate::modules::widgets::live_knobs_begin();
            let mut p = Painter::new(dc, gfx, &mut self.res, sc, 0.0, 0.0);
            // the menus, their lists and Control Center get Apple's smooth corners
            p.smooth = true;
            p.clear();
            p.set_local(1.0, 0.0, 0.0, 0.0, dy);
            // (always show: the strip is black like the bezel while the pointer is away, and the bar fades in over it)
            if reserve && ht > 0.001 {
                p.fill_rect(Rect::new(0.0, 0.0, win_w, BAR_H + 1.0), Color::black(ht));
            }
            if reserve {
                p.alpha *= 1.0 - ht;
            }
            // dark words over something light, white words over something dark (each half on its own)
            let (ink_l, ink_r) = (ink(dark_l), ink(dark_r));
            let inv_r = ink(!dark_r);
            let text_l = TextStyle::new(FONT, ink_l).medium();
            let bold_l = TextStyle::new(FONT, if dark_l { ink_l } else { Color::white(1.0) }).semibold();
            let text_r = TextStyle::new(FONT, ink_r).medium();
            // a faint wash so the words read on any wallpaper (the slider in Settings; 0 = clear like the reference)
            if opacity > 0.004 {
                let wash = Color::rgba(0.0, 0.0, 0.0, opacity);
                let gap = if under { 0.0 } else { (notch_half - 10.0 / K).max(0.0) };
                let (l, r) = (win_w * 0.5 - gap, win_w * 0.5 + gap);
                p.fill_rounded(Rect::new(0.0, 0.0, l.max(0.0), BAR_H), 0.0, wash);
                p.fill_rounded(Rect::new(r, 0.0, (win_w - r).max(0.0), BAR_H), 0.0, wash);
            }
            let cy = BAR_H * 0.5;
            let capsule = |p: &Painter, r: Rect, dark: bool| {
                let (fill, edge) = if dark {
                    (Color::black(0.13), Color::black(0.08))
                } else {
                    (Color::white(0.23), Color::white(0.14))
                };
                p.fill_rounded(r, r.h * 0.5, fill);
                p.stroke_rounded(r.inset(0.5), r.h * 0.5 - 0.5, 1.0, edge);
            };

            // -- the titles on the left: logo, app name, the app's menus
            let names = menu_names(kind, &exe);
            let logo_cap = Rect::new(12.0, CAP_Y, 40.0, CAP_H);
            lay.items.push((logo_cap, Bar::Menu(0)));
            let mut x = 66.0;
            let mut titles: Vec<String> = vec![app.clone()];
            titles.extend(names.iter().map(|n| n.to_string()));
            let mut title_x: Vec<(f32, f32)> = Vec::new();
            for (k, label) in titles.iter().enumerate() {
                let st = if k == 0 { &bold_l } else { &text_l };
                let tw = p.measure(label, st).0.ceil();
                lay.items.push((Rect::new(x - CAP_PAD, CAP_Y, tw + 2.0 * CAP_PAD, CAP_H), Bar::Menu(k + 1)));
                title_x.push((x, tw));
                x += tw + TITLE_GAP;
            }
            // the right side, from the clock inward
            let clock_w = p.measure(&clock, &text_r).0.ceil();
            let clock_cap = Rect::new(win_w - 13.0 - (clock_w + 18.0), CAP_Y, clock_w + 18.0, CAP_H);
            lay.items.push((clock_cap, Bar::Side(Side::Clock)));
            let load_st = TextStyle::new(13.5, ink_r).medium();
            let load_w = p.measure("100%", &load_st).0.ceil() + 42.0;
            let mut right = clock_cap.x - 4.0;
            let mut put = |side: Side, w: f32, gap: f32, lay: &mut Lay| {
                let r = Rect::new(right - w, CAP_Y, w, CAP_H);
                lay.items.push((r, Bar::Side(side)));
                right = r.x - gap;
                r
            };
            let has_bt = BT_ON.load(Ordering::Relaxed) >= 0;
            let cc = put(Side::Control, 39.0, 1.5, &mut lay);
            let input = put(Side::Input, 39.0, 1.5, &mut lay);
            let wifi = put(Side::Wifi, 39.0, if has_bt { 1.5 } else { 3.9 }, &mut lay);
            let bt = if has_bt { Some(put(Side::Bluetooth, 39.0, 3.9, &mut lay)) } else { None };
            let bat = battery.map(|_| put(Side::Battery, 52.0, 1.5, &mut lay));
            let ramr = put(Side::Ram, load_w, 1.5, &mut lay);
            let cpur = put(Side::Cpu, load_w, 1.5, &mut lay);
            let more = put(Side::More, 39.0, 0.0, &mut lay);

            // the capsule of the open item
            if let Some(pn) = pan {
                if let Some((r, _)) = lay.items.iter().find(|(_, b)| *b == pn.bar()) {
                    capsule(&p, *r, if r.cx() < win_w * 0.5 { dark_l } else { dark_r });
                }
            }
            // logo: your own picture, or a plain mark
            match &self.logo {
                Some(img) => p.image(img, Rect::centered(31.0, cy, 15.0, 17.0), 0.0, 1.0),
                None => {
                    p.stroke_circle(31.0, cy, 5.6, 2.0, ink_l);
                    p.fill_circle(31.0, cy, 2.3, ink_l);
                }
            }
            for (k, label) in titles.iter().enumerate() {
                let (tx, tw) = title_x[k];
                let st = if k == 0 { &bold_l } else { &text_l };
                if k == 0 {
                    if let Some((old, e)) = name_swap_now() {
                        let base = p.alpha;
                        p.alpha = base * (1.0 - e);
                        p.text(&old, Rect::new(tx, -5.0 * e, 260.0, BAR_H), st);
                        p.alpha = base * e;
                        p.text(label, Rect::new(tx, 5.0 * (1.0 - e), tw + 6.0, BAR_H), st);
                        p.alpha = base;
                        continue;
                    }
                }
                p.text(label, Rect::new(tx, 0.0, tw + 6.0, BAR_H), st);
            }
            p.text(&clock, Rect::new(clock_cap.x + 9.0, 0.0, clock_w + 8.0, BAR_H), &text_r);

            // » (the hidden icons)
            for k in 0..2 {
                let x0 = more.cx() - 6.3 + k as f32 * 5.6;
                p.line(x0, cy - 6.0, x0 + 5.0, cy, 2.0, ink_r);
                p.line(x0 + 5.0, cy, x0, cy + 6.0, 2.0, ink_r);
            }
            // the battery: a pill with the percentage in it
            if let (Some(r), Some((pct, charging))) = (bat, battery) {
                let pill = Rect::new(r.cx() - 2.6 - 15.65, cy - 7.8, 31.3, 15.6);
                let low = !charging && pct < 20;
                let (fill, num) = if low {
                    (Color::rgba(1.0, 0.31, 0.27, 1.0), Color::white(1.0))
                } else if dark_r {
                    (Color::rgba(0.10, 0.10, 0.12, 0.92), Color::white(0.98))
                } else {
                    (Color::white(0.97), Color::rgba(0.2, 0.2, 0.22, 1.0))
                };
                p.fill_rounded(pill, 5.2, fill);
                p.fill_rounded(Rect::new(pill.right() + 1.1, cy - 3.0, 2.5, 6.0), 1.2, ink_r.alpha(0.55));
                p.text(&pct.to_string(), pill, &TextStyle::new(11.0, num).semibold().center());
            }
            // processor and memory: icon and percentage
            for (r, icon, pct) in [(cpur, Icon::Cpu, cpu_pct), (ramr, Icon::Ram, ram_pct)] {
                p.icon(icon, Rect::centered(r.x + 19.0, cy, 21.0, 21.0), ink_r);
                p.text(&format!("{pct}%"), Rect::new(r.x + 32.0, 0.0, r.w - 32.0, BAR_H), &load_st);
            }
            // Bluetooth
            if let Some(r) = bt {
                let c = if BT_ON.load(Ordering::Relaxed) == 0 { ink_r.alpha(0.45) } else { ink_r };
                p.icon(Icon::Bluetooth, Rect::centered(r.cx(), cy, 19.0, 19.0), c);
            }
            // Wi-Fi
            {
                let c = if WIFI_ON.load(Ordering::Relaxed) == 0 { ink_r.alpha(0.45) } else { ink_r };
                let (wx, ay) = (wifi.cx(), cy + 9.0);
                fan(&mut p, wx, ay, 0.0, 5.2, 0.80, c);
                fan(&mut p, wx, ay, 8.0, 11.2, 0.80, c);
                fan(&mut p, wx, ay, 14.6, 17.8, 0.80, c);
            }
            // the input language
            let box_r = Rect::centered(input.cx(), cy, 18.5, 18.0);
            p.fill_rounded(box_r, 4.7, ink_r.alpha(0.93));
            p.text(&lang, box_r, &TextStyle::new(13.5, inv_r).semibold().center());
            // the control center: two switches
            {
                let x = cc.cx();
                let top = Rect::new(x - 8.5, cy - 8.4, 17.0, 7.4);
                p.stroke_rounded(top.inset(0.8), 2.9, 1.6, ink_r);
                p.fill_circle(top.x + 3.9, top.cy(), 1.9, ink_r);
                let bot = Rect::new(x - 8.5, cy + 1.0, 17.0, 7.4);
                p.fill_rounded(bot, 3.7, ink_r);
                p.fill_circle(bot.right() - 3.9, bot.cy(), 1.9, inv_r);
            }

            // -- the open panel
            if let Some(pn) = pan {
                let capr = lay.items.iter().find(|(_, b)| *b == pn.bar()).map(|(r, _)| *r).unwrap_or_default();
                // it grows from the top and settles
                let s = 0.90 + 0.10 * e;
                let off = dy + (1.0 - e) * -10.0;
                if pn == Panel::Ctl(Ctl::Media) {
                    // the big player: the size of the Control Center, in its place, with the same zoom
                    match cc_zoom {
                        Some((zs, zx, zy)) => morph_local(&mut p, zs, zx, zy, dy, mw),
                        None => p.set_local(s, win_w - 199.0, 54.0, 0.0, off),
                    }
                    p.alpha = fa;
                    draw_blurs(&mut p, &self.blurs, &cards, blur_a);
                    draw_player(&mut p, win_w, hot, &mut lay, seek_now);
                } else if let Some(items) = &list {
                    if matches!(pn, Panel::AddCtl | Panel::ClockEdit) {
                        // the panel stays behind, and the gallery opens under its Add button
                        let (ox, oy) =
                            if pn == Panel::ClockEdit { (win_w - 335.0, 56.0) } else { (win_w - 199.0, 54.0) };
                        p.set_local(s, ox, oy, 0.0, off);
                        p.alpha = fa;
                        draw_blurs(&mut p, &self.blurs, &cards, blur_a);
                        if pn == Panel::ClockEdit {
                            draw_clock_panel(&mut p, win_w, None, &wids, true, battery, ram_sum, &mut lay);
                        } else {
                            draw_control(&mut p, win_w, None, volume, brightness, &ctls, true, battery, &mut lay);
                        }
                        let behind = lay.panel;
                        lay.hits.clear();
                        lay.tracks.clear();
                        if pn == Panel::AddCtl {
                            // the gallery: a glass window beside the Control Center (it fades in)
                            p.set_local(1.0, 0.0, 0.0, 0.0, dy);
                            p.alpha = fa;
                            let gr = draw_gallery(&mut p, win_w, hot, &gal, battery, &mut lay);
                            lay.panel = behind.union(&gr);
                        } else {
                            // (the widget gallery: the same glass window as the Control Center's, beside the widgets)
                            p.set_local(1.0, 0.0, 0.0, 0.0, dy);
                            p.alpha = fa;
                            let gr = draw_wid_gallery(&mut p, win_w, hot, &wgal, &mut lay);
                            lay.panel = behind.union(&gr);
                        }
                    } else {
                        let (x, w, top) = drop_geom(pn, capr, win_w);
                        // (as the Control Center: in from a little larger, settling as it fades in)
                        match cc_zoom {
                            Some((zs, zx, zy)) => morph_local(&mut p, zs, zx, zy, dy, mw),
                            None => p.set_local(s, x + w * 0.5, top, 0.0, off),
                        }
                        p.alpha = fa;
                        draw_blurs(&mut p, &self.blurs, &cards, blur_a);
                        let (panel, rows) = menu_list(&mut p, &mut lay, gmenus, x, top, w, items, hot, armed);
                        for (r, k) in rows {
                            lay.hits.push((r, Hit::Row(k)));
                        }
                        lay.panel = panel;
                    }
                } else {
                    let (ox, oy) = if pn == Panel::Clock { (win_w - 335.0, 56.0) } else { (win_w - 199.0, 54.0) };
                    match cc_zoom {
                        Some((zs, zx, zy)) => morph_local(&mut p, zs, zx, zy, dy, mw),
                        None => p.set_local(s, ox, oy, 0.0, off),
                    }
                    p.alpha = fa;
                    draw_blurs(&mut p, &self.blurs, &cards, blur_a);
                    // Control Center and Focus: Liquid Glass jelly. While the spring overshoots on opening, the
                    // panel stretches a little taller from its top and wobbles back
                    if matches!(pn, Panel::Focus) {
                        let over = (pan_raw() - 1.0).max(0.0);
                        if over > 0.0005 {
                            let _ = p.push_scale_y(1.0 + 0.85 * over, oy);
                            let _ = p.push_scale(1.0 + 0.12 * over, ox, oy);
                        }
                    }
                    match pn {
                        Panel::Control => {
                            draw_control(&mut p, win_w, hot, volume, brightness, &ctls, cedit, battery, &mut lay)
                        }
                        Panel::Focus => draw_focus(&mut p, win_w, hot, &mut lay),
                        _ => draw_clock_panel(&mut p, win_w, hot, &wids, wedit, battery, ram_sum, &mut lay),
                    }
                }
                draw_rims(&mut p, &lay, &self.rims, rim_a);
                if pn == Panel::Control {
                    if let Some((tr, c, cur)) = SIZE_MENU_AT.lock().ok().and_then(|g| *g) {
                        draw_size_menu(&mut p, &mut lay, tr, c, cur, hot);
                    }
                }
            }
            // the pop-ups under the bar: over everything, and still while the bar slides away
            p.set_local(1.0, 0.0, 0.0, 0.0, 0.0);
            p.alpha = 1.0;
            toast_glass = crate::toasts::draw(&mut p, win_w, BAR_H);
        }
        // the lifted knobs of the sliders and switches get real glass (a lens: bent and lightly blurred), over the tiles
        let knob_from = lay.glass.len();
        lay.glass.extend(crate::modules::widgets::live_knobs_take().into_iter().filter(|k| k.2 > 0.02));
        if let Err(err) = self.host.end_draw() {
            crate::log!("menubar: end_draw failed: {err}");
        }
        self.res.end_frame();
        // the blur pieces keep their final shape and only fade: moving the shape of many of them is the costly part
        let eg = (self.pan_t * 1.6).min(1.0);
        let has_blur = !self.blurs.is_empty();
        let shapes: Vec<(Rect, f32, f32)> = lay
            .glass
            .iter()
            .map(|(r, rad, op)| {
                // a card with a blur of ours loses the system blur as ours fades in
                let own = has_blur;
                let keep = if own { 1.0 - blur_a } else { 1.0 };
                // (a held tile's glass swells with it, and the Control Center's glass zooms with the panel)
                let k =
                    CC_BULGE.lock().ok().and_then(|g| g.iter().find(|(q, _)| q == r).map(|(_, k)| *k)).unwrap_or(1.0);
                let r = if (k - 1.0).abs() > 0.0005 { Rect::centered(r.cx(), r.cy(), r.w * k, r.h * k) } else { *r };
                let (r, rad) = match cc_zoom {
                    Some((zs, zx, zy)) => {
                        (Rect::new(zx + (r.x - zx) * zs, zy + (r.y - zy) * zs, r.w * zs, r.h * zs), *rad * k * zs)
                    }
                    None => (r, *rad * k),
                };
                // (while it morphs the glass is rounder: a drop growing into the panel's shape)
                let rad = match morph {
                    Some((zs, _, _)) if zs < 0.999 => {
                        let b = ((zs - 0.86) / 0.14).clamp(0.0, 1.0);
                        let b = b * b * (3.0 - 2.0 * b);
                        let round = rad + (r.w.min(r.h) * 0.5 - rad) * 0.35;
                        round + (rad - round) * b
                    }
                    _ => rad,
                };
                // (and stretched like the panel)
                let (r, rad) = match morph {
                    Some((_, zx, zy)) if mw > 0.001 => {
                        let (sx, sy) = (1.0 - mw, 1.0 + mw);
                        (Rect::new(zx + (r.x - zx) * sx, zy + (r.y - zy) * sy, r.w * sx, r.h * sy), rad * sx)
                    }
                    _ => (r, rad),
                };
                (Rect::new(r.x * sc, (r.y + dy) * sc, r.w * sc, r.h * sc), rad * sc, op * eg * keep)
            })
            .collect();
        let mut shapes = shapes;
        shapes.extend(
            toast_glass.iter().map(|(r, rad, op)| (Rect::new(r.x * sc, r.y * sc, r.w * sc, r.h * sc), rad * sc, *op)),
        );
        // the bar itself: Windows' live blur behind the whole strip. It runs on under the notch when the notch is
        // in front of the bar, and otherwise stops right at the notch's edges, so the notch is never blurred.
        // the blur behind the bar is solid at the top and fades out toward its lower edge, so there is no line where it
        // stops; it runs on under the notch when the notch is in front, otherwise it stops right at the notch's edges
        if BAR_LIVE_ONLY {
            let (by, bh) = (dy * sc, BAR_H * sc);
            let bar_op = if reserve {
                1.0 - ht
            } else if self.hide_t >= 0.99 {
                0.0
            } else {
                1.0
            };
            let strips: Vec<Rect> = if under {
                vec![Rect::new(0.0, by, win_w * sc, bh)]
            } else {
                let gap = (notch_half - 10.0 / K).max(0.0);
                let (l, r) = (win_w * 0.5 - gap, win_w * 0.5 + gap);
                vec![Rect::new(0.0, by, l * sc, bh), Rect::new(r * sc, by, (win_w - r) * sc, bh)]
            };
            self.host.set_blur_fade(&strips, BAR_SOLID, bar_op);
        }
        // the Control Center's buttons and cards bend like Apple's (the top to the right, the bottom to the left, the
        // sides inward); every other piece bends the usual way
        let styles: Vec<u8> = lay
            .glass
            .iter()
            .enumerate()
            .map(|(i, (r, rad, _))| {
                if i >= knob_from {
                    6
                } else if lay.rims.iter().any(|(q, qr)| q == r && qr == rad)
                    || lay.menus.iter().any(|(q, qr)| q == r && qr == rad)
                {
                    // (clearer than Windows' blur: the app's own light blur, with rich colour)
                    8
                } else {
                    0
                }
            })
            .collect();
        cc_light_follow(self.hwnd.0 as isize, styles.iter().any(|s| s & 15 == 8));
        // (the pop-ups' glass: the volume and brightness pop-up has the Control Center's frosted glass)
        let styles: Vec<u8> = styles.into_iter().chain(crate::toasts::glass_styles()).collect();
        self.host.set_glass_styles(&styles);
        self.host.set_glass(&shapes);
        crate::toasts::set_bar(self.hwnd);
        self.set_region();
        if menus_moving() {
            self.start_anim();
        }
        self.menu_rows = list.as_ref().map_or(0, |l| l.len());
        self.lay = lay;
    }

    /// Draw now, unless an animation is running: it draws every frame itself, and a second draw in between
    /// would make the frames uneven.
    fn redraw(&mut self, gfx: &Gfx) {
        // (an animation that has stopped delivering frames does not hold back drawing)
        if !self.anim_on || self.last_tick.elapsed() > Duration::from_millis(100) {
            self.draw(gfx);
        }
    }

    // -- input -----------------------------------------------------------------------------------

    fn point(&self, lp: LPARAM) -> (f32, f32) {
        let x = (lp.0 & 0xFFFF) as u16 as i16 as f32 / self.scale;
        let y = ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as f32 / self.scale;
        (x, y)
    }

    fn bar_at(&self, x: f32, y: f32) -> Option<Bar> {
        if !(0.0..=BAR_H + 1.0).contains(&y) {
            return None;
        }
        self.lay.items.iter().find(|(r, _)| x >= r.x && x < r.right()).map(|(_, b)| *b)
    }

    fn hit_at(&self, x: f32, y: f32) -> Option<Hit> {
        self.lay.hits.iter().rev().find(|(r, _)| r.contains(x, y)).map(|(_, h)| *h)
    }

    fn in_panel(&self, x: f32, y: f32) -> bool {
        self.lay.panel.w > 0.0 && self.lay.panel.contains(x, y) || self.hit_at(x, y).is_some()
    }

    /// The panel a bar item opens (None for items that only do something when clicked).
    fn panel_of(b: Bar) -> Option<Panel> {
        match b {
            Bar::Menu(i) => Some(Panel::Menu(i)),
            Bar::Side(Side::Wifi) => Some(Panel::Wifi),
            Bar::Side(Side::Bluetooth) => Some(Panel::Bluetooth),
            Bar::Side(Side::Battery) => Some(Panel::Battery),
            Bar::Side(Side::More) => Some(Panel::Tray),
            Bar::Side(Side::Cpu) => Some(Panel::Cpu),
            Bar::Side(Side::Ram) => Some(Panel::Ram),
            Bar::Side(Side::Control) => Some(Panel::Control),
            Bar::Side(Side::Clock) => Some(Panel::Clock),
            _ => None,
        }
    }

    fn open_panel(&mut self, pn: Option<Panel>) {
        if self.open == pn {
            return;
        }
        let was = self.open.is_some();
        let prev = self.pan;
        self.open = pn;
        self.hot = None;
        self.armed = None;
        if pn != Some(Panel::Wifi) && WIFI_PW.lock().map(|g| g.is_some()).unwrap_or(false) {
            if let Ok(mut g) = WIFI_PW.lock() {
                *g = None;
            }
            self.pw_focus(false);
        }
        // another panel ends the editing (a closing panel keeps its look until it is gone)
        if pn.is_some() && !matches!(pn, Some(Panel::Control | Panel::AddCtl)) {
            self.cedit = false;
        }
        if pn.is_some() && !matches!(pn, Some(Panel::Clock | Panel::ClockEdit)) {
            self.wedit = false;
        }
        unsafe {
            if pn.is_some() && !was {
                let _ = SetCapture(self.hwnd);
            } else if pn.is_none() {
                let _ = ReleaseCapture();
            }
        }
        match pn {
            Some(k) => {
                if prev != Some(k) {
                    crate::haptic::tick();
                    // (opened by a press just now: it grows out of where the press was)
                    let at = PRESS_AT
                        .lock()
                        .ok()
                        .and_then(|g| *g)
                        .filter(|p| p.2.elapsed().as_secs_f32() < 0.6)
                        .map(|p| (p.0, p.1));
                    // (back from a control's menu: it all goes back through the button that opened the menu)
                    let back = k == Panel::Control && prev.is_some_and(|q| matches!(q, Panel::Ctl(_) | Panel::Focus));
                    if !back {
                        if let Ok(mut g) = MORPH_O.lock() {
                            *g = at;
                        }
                    }
                }
                // moving between the Control Center and a control's menu (or the big player): the old panel goes first,
                // then the new one comes in, so nothing jumps
                let fam = |q: Panel| matches!(q, Panel::Control | Panel::Ctl(_) | Panel::Focus);
                let swap = was && prev.is_some_and(|q| q != k && fam(q) && fam(k));
                if swap {
                    self.pan_next = Some(k);
                    self.pan_to = 0.0;
                } else {
                    self.pan = Some(k);
                    self.pan_next = None;
                    self.pan_to = 1.0;
                }
                if prev != Some(k) {
                    self.rims.clear();
                    self.blurs.clear();
                    self.stop_live();
                    self.rims_for = None;
                    self.rim_a = 0.0;
                }
                if prev.is_none() {
                    self.pan_t = 0.0;
                } else if was && prev != Some(k) && !swap {
                    // moving to the next panel: a short pop again
                    self.pan_t = self.pan_t.min(0.5);
                }
                let what = match k {
                    Panel::Control | Panel::Focus => P_RADIO | P_NET,
                    Panel::Wifi => P_RADIO | P_NET | P_WLAN,
                    Panel::Menu(0) | Panel::About if ABOUT.lock().map(|g| g.is_empty()).unwrap_or(true) => P_ABOUT,
                    Panel::Bluetooth => P_RADIO,
                    Panel::Tray => P_TRAY,
                    Panel::Battery => P_BATT,
                    Panel::Ctl(Ctl::Media) => P_MEDIA,
                    _ => 0,
                };
                if what != 0 {
                    self.probe(what);
                }
                if matches!(k, Panel::Control | Panel::Focus) {
                    self.volume = crate::modules::osd::volume_now().unwrap_or(self.volume);
                    self.brightness = crate::modules::osd::brightness_now().unwrap_or(self.brightness);
                }
                // an open panel keeps the bar in view
                self.hide_to = 0.0;
                self.start_poll();
            }
            None => {
                self.pan_to = 0.0;
                self.pan_next = None;
            }
        }
        if matches!(pn, Some(Panel::Cpu | Panel::Ram)) {
            self.procs_on();
        } else {
            self.procs_off();
        }
        if self.hide_t != self.hide_to || self.pan_t != self.pan_to {
            self.start_anim();
        }
        self.region = None;
        self.set_region();
        if pn.is_none() {
            self.start_poll();
        }
    }

    /// Frames come from a small thread that waits for the screen's refresh (so every frame lands on a vsync) and
    /// posts a message; the thread ends when the animation is done. A timer would only fire every 15 ms or so and
    /// is the last message to be served, which is what made the old animation jump.
    fn start_anim(&mut self) {
        if self.anim_on {
            return;
        }
        self.anim_on = true;
        self.last_tick = Instant::now();
        let gen = FRAME_GEN.fetch_add(1, Ordering::Relaxed) + 1;
        let hwnd = self.hwnd.0 as isize;
        std::thread::spawn(move || {
            let wait_clock = load_wait_clock();
            let mut last = Instant::now();
            let mut posted = Instant::now();
            while FRAME_GEN.load(Ordering::Relaxed) == gen {
                match wait_clock {
                    Some(f) => unsafe {
                        f(0, std::ptr::null(), 50);
                    },
                    None => unsafe {
                        let _ = DwmFlush();
                    },
                }
                // a wait that returns at once (no composition running) must not turn into a busy loop
                let el = last.elapsed();
                if el < Duration::from_millis(4) {
                    std::thread::sleep(Duration::from_millis(4) - el);
                }
                last = Instant::now();
                if FRAME_GEN.load(Ordering::Relaxed) != gen {
                    break;
                }
                // (a frame message that arrives while the app is busy inside itself is dropped, and would
                // otherwise leave the animation standing still half way)
                let stale = posted.elapsed() > Duration::from_millis(100);
                if !FRAME_PENDING.swap(true, Ordering::Relaxed) || stale {
                    posted = Instant::now();
                    unsafe {
                        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_FRAME, WPARAM(0), LPARAM(0));
                    }
                }
            }
        });
        // draw the first frame at once, instead of waiting for the worker to start and for the next refresh
        if !FRAME_PENDING.swap(true, Ordering::Relaxed) {
            unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_FRAME, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn stop_anim(&mut self) {
        if self.anim_on {
            self.anim_on = false;
            FRAME_GEN.fetch_add(1, Ordering::Relaxed);
            FRAME_PENDING.store(false, Ordering::Relaxed);
        }
    }

    /// Watch the pointer (every 50 ms) to slide the bar away once it has been gone for `AWAY_SECS`.
    fn start_poll(&mut self) {
        self.away = None;
        if !self.poll_on {
            self.poll_on = true;
            unsafe {
                SetTimer(Some(self.hwnd), T_POLL, 50, None);
            }
        }
    }

    fn stop_poll(&mut self) {
        self.away = None;
        if self.poll_on {
            self.poll_on = false;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_POLL);
            }
        }
    }

    fn step(&mut self, gfx: &Gfx) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32().clamp(0.0, 0.05);
        self.last_tick = now;
        // springs, like the notch: the speed is the same at any refresh rate and there is no sudden stop
        if self.hide_s.value != self.hide_t {
            self.hide_s.value = self.hide_t;
            self.hide_s.velocity = 0.0;
        }
        if self.hide_s.target != self.hide_to {
            self.hide_s.set_params(if self.hide_to > self.hide_t { 0.30 } else { 0.22 }, 1.0);
            self.hide_s.set_target(self.hide_to);
        }
        self.hide_s.step(dt);
        self.hide_t = self.hide_s.value.clamp(0.0, 1.0);
        self.hide_s.value = self.hide_t;
        // (past 1 is the spring overshooting as the Control Center opens: it is still "open")
        if self.pan_s.value.min(1.0) != self.pan_t {
            self.pan_s.value = self.pan_t;
            self.pan_s.velocity = 0.0;
        }
        if self.pan_s.target != self.pan_to {
            // the Control Center and Focus open with a jelly spring (a small overshoot that settles, Liquid
            // Glass); the menus, and closing, glide without a wobble
            let jelly = self.pan_to > self.pan_t && matches!(self.pan, Some(Panel::Focus));
            let cc_in =
                self.pan_to > self.pan_t && matches!(self.pan, Some(Panel::Control | Panel::Clock | Panel::Ctl(_)));
            if jelly {
                self.pan_s.set_params(0.52, 0.74);
            } else if cc_in {
                // (iOS 27: a soft settle, no wobble)
                self.pan_s.set_params(0.34, 0.9);
            } else if self.pan_next.is_some() {
                // (on the way to another panel: the old one goes softly first)
                self.pan_s.set_params(0.22, 1.0);
            } else {
                self.pan_s.set_params(if self.pan_to > self.pan_t { 0.20 } else { 0.15 }, 1.0);
            }
            self.pan_s.set_target(self.pan_to);
        }
        self.pan_s.step(dt);
        self.pan_s.value = self.pan_s.value.max(0.0);
        self.pan_t = self.pan_s.value.min(1.0);
        PAN_RAW.store(self.pan_s.value.to_bits(), Ordering::Relaxed);
        // the old panel has gone: the next one comes in
        if let Some(k) = self.pan_next {
            if self.pan_t <= 0.02 {
                self.pan_next = None;
                self.pan = Some(k);
                self.pan_t = 0.0;
                self.pan_s.value = 0.0;
                self.pan_s.velocity = 0.0;
                self.pan_to = 1.0;
            }
        }
        // the big player reads what is playing again every two seconds
        if self.pan == Some(Panel::Ctl(Ctl::Media)) && self.pan_to > 0.5 {
            let due = PLAYER_PROBE.lock().map(|g| g.map_or(true, |t| t.elapsed().as_secs_f32() > 2.0)).unwrap_or(false);
            if due {
                if let Ok(mut g) = PLAYER_PROBE.lock() {
                    *g = Some(Instant::now());
                }
                self.probe(P_MEDIA);
            }
        }
        if self.pan_t <= 0.0 && self.pan_to <= 0.0 && self.pan_next.is_none() {
            self.pan = None;
            self.cedit = false;
            self.wedit = false;
            self.region = None;
            self.rims.clear();
            self.blurs.clear();
            self.stop_live();
            if !self.rim_busy {
                self.set_excl(false);
            }
            self.rims_for = None;
            self.rim_a = 0.0;
        }
        if !self.rims.is_empty() && self.rim_a < 1.0 {
            self.rim_a = (self.rim_a + dt / 0.2).min(1.0);
        }
        if !self.blurs.is_empty() && self.blur_a < 1.0 {
            self.blur_a = (self.blur_a + dt / 0.2).min(1.0);
        }
        self.draw(gfx);
        self.rim_start();
        if self.hide_t == self.hide_to
            && self.pan_t == self.pan_to
            && self.pan_s.value == self.pan_to
            && (self.rims.is_empty() || self.rim_a >= 1.0)
            && (self.blurs.is_empty() || self.blur_a >= 1.0)
            && !menus_moving()
            && self.drag.is_none()
        {
            self.stop_anim();
            self.set_region();
            if self.hide_to < 0.5 && !self.poll_on {
                self.start_poll();
            }
        }
    }

    /// Hide the bar from screen copies (or show it again): the glass edge copies the screen behind a tile, and the
    /// copy must not show the bar itself. Needs Windows 10 version 2004 or newer; when that fails there is no edge.
    fn set_excl(&mut self, on: bool) {
        if self.excl == on {
            return;
        }
        let how = if on { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        if unsafe { SetWindowDisplayAffinity(self.hwnd, how) }.is_ok() {
            self.excl = on;
        } else if on {
            crate::log!("menubar: cannot hide the bar from screen copies here; the tiles get no bending edge");
        }
    }

    /// Once a panel with tiles has settled, copy the screen behind each tile (on a thread of its own) and make the
    /// bending glass edge for it. Done once per panel; the bar is out of screen copies only while this runs.
    fn rim_start(&mut self) {
        let Some(pn) = self.pan else { return };
        if BAR_LIVE_ONLY {
            // live blur only: no screen copy, no bending edge (and the bar stays in screen copies)
            if self.rims_for != Some(pn) {
                self.rims_for = Some(pn);
                self.set_excl(false);
            }
            return;
        }
        if self.rim_busy
            || self.rims_for == Some(pn)
            || self.pan_to < 1.0
            || self.pan_t < 0.6
            || self.hide_t > 0.02
            || self.win_px.2 == 0
        {
            return;
        }
        self.rims_for = Some(pn);
        if self.lay.rims.is_empty() {
            self.set_excl(false);
            return;
        }
        let sc = self.scale;
        let (ox, oy) = (self.win_px.0, self.win_px.1);
        let jobs: Vec<(Rect, i32, i32, i32, i32, f32)> = self
            .lay
            .rims
            .iter()
            .map(|(r, rad)| {
                (
                    *r,
                    (r.x * sc).round() as i32,
                    (r.y * sc).round() as i32,
                    (r.w * sc).round() as i32,
                    (r.h * sc).round() as i32,
                    rad * sc,
                )
            })
            .collect();
        let (tune, tx, hwnd) = (self.tune, self.rim_tx.clone(), self.hwnd.0 as isize);
        self.set_excl(true);
        self.rim_busy = true;
        std::thread::spawn(move || {
            // the bar needs a moment to leave screen copies
            std::thread::sleep(Duration::from_millis(80));
            let out: RimJob = jobs
                .into_iter()
                .map(|(r, wx, wy, bw, bh, rad)| {
                    let rim = crate::refract::bar_rim(ox + wx, oy + wy, bw, bh, rad, sc, tune, 0).and_then(|b| b.rim);
                    (r, wx, wy, rim)
                })
                .collect();
            let _ = tx.send(out);
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_RIMS, WPARAM(0), LPARAM(0));
            }
        });
    }

    /// Whether there are glass edges or blurred backgrounds to show.
    fn has_pics(&self) -> bool {
        !self.rims.is_empty() || !self.blurs.is_empty()
    }

    /// The glass edges are made: upload them and fade them in.
    fn rim_take(&mut self) {
        self.rim_busy = false;
        let mut got = false;
        while let Ok(job) = self.rim_rx.try_recv() {
            if self.pan.is_none() || self.rims_for != self.pan {
                continue;
            }
            self.rims.clear();
            self.blurs.clear();
            self.stop_live();
            for (r, wx, wy, rim) in job {
                let Some(rim) = rim else { continue };
                if let Some(pic) =
                    self.res.rim_pic(wx + rim.x0, wy + rim.y0, rim.w, rim.h, rim.step, &rim.px, self.scale)
                {
                    self.rims.push((r, pic));
                }
            }
            got = self.has_pics();
        }
        if got {
            self.rim_a = 0.0;
        }
        if got || (self.pan.is_some() && self.rims_for != self.pan) {
            self.start_anim();
        }
        if self.pan.is_some() && self.rims_for == self.pan && !self.lay.rims.is_empty() {
            self.start_live();
        } else {
            self.set_excl(false);
        }
    }

    /// Make the blur behind the cards of the open panel: one picture of the screen under them, taken once (a worker
    /// does it; the bar is out of screen copies only for that moment).
    fn start_live(&mut self) {
        self.stop_live();
        if self.pan_to < 1.0 || self.lay.rims.is_empty() || self.win_px.2 == 0 {
            self.set_excl(false);
            return;
        }
        self.set_excl(true);
        self.live = true;
        let gen = BLUR_GEN.fetch_add(1, Ordering::Relaxed) + 1;
        let sc = self.scale;
        let (ox, oy) = (self.win_px.0, self.win_px.1);
        let boxes: Vec<(i32, i32, i32, i32, f32)> = self
            .lay
            .rims
            .iter()
            .map(|(r, rad)| {
                (
                    ox + (r.x * sc).round() as i32,
                    oy + (r.y * sc).round() as i32,
                    (r.w * sc).round() as i32,
                    (r.h * sc).round() as i32,
                    rad * sc,
                )
            })
            .collect();
        let (tx, hwnd) = (self.blur_tx.clone(), self.hwnd.0 as isize);
        std::thread::spawn(move || {
            // the bar needs a moment to leave screen copies
            std::thread::sleep(Duration::from_millis(100));
            let mut prev = 0u64;
            if BLUR_GEN.load(Ordering::Relaxed) != gen {
                return;
            }
            if let Some(pic) = crate::refract::live_blur(&boxes, sc, &mut prev) {
                if tx.send(pic).is_ok() {
                    unsafe {
                        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_BLUR, WPARAM(0), LPARAM(0));
                    }
                }
            }
        });
    }

    /// End the live blur (the bar goes back into screen copies once the panel is gone or has new glass edges).
    fn stop_live(&mut self) {
        BLUR_GEN.fetch_add(1, Ordering::Relaxed);
        self.live = false;
        self.blur_a = 0.0;
    }

    /// A new blur is there: upload it (the newest one) and show it.
    fn blur_take(&mut self, gfx: &Gfx) {
        let mut latest = None;
        while let Ok(job) = self.blur_rx.try_recv() {
            latest = Some(job);
        }
        let Some(job) = latest else { return };
        if !self.live || self.pan.is_none() || self.rims_for != self.pan {
            return;
        }
        let first = self.blurs.is_empty();
        // the one picture is made: the bar may be in screen copies again
        self.set_excl(false);
        let (ox, oy) = (self.win_px.0, self.win_px.1);
        let pic = self.res.rim_pic(job.x0 - ox, job.y0 - oy, job.w, job.h, job.step, &job.px, self.scale);
        self.blurs = pic.map(|p| (p.rect, p)).into_iter().collect();
        if first && !self.blurs.is_empty() {
            self.blur_a = 0.0;
            self.start_anim();
        } else {
            self.redraw(gfx);
        }
    }

    /// Start looking at the running programs (a worker takes the first look, so opening the panel does not wait).
    fn procs_on(&mut self) {
        if self.procs_keep.is_some() {
            return;
        }
        let keep = Arc::new(AtomicBool::new(true));
        self.procs_keep = Some(keep.clone());
        let (slot, h) = (self.procs_slot.clone(), SendHwnd::new(self.hwnd));
        std::thread::spawn(move || {
            let (sampler, first) = crate::procs::start(slot.clone(), h, WM_PROCS);
            if let Ok(mut g) = slot.lock() {
                if g.is_none() {
                    *g = Some(first);
                }
            }
            unsafe {
                let _ = PostMessageW(Some(h.hwnd()), WM_PROCS, WPARAM(0), LPARAM(0));
            }
            // the sampler looks again every second for as long as it is kept
            while keep.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
            drop(sampler);
        });
    }

    fn procs_off(&mut self) {
        if let Some(k) = self.procs_keep.take() {
            k.store(false, Ordering::Relaxed);
            self.snaps = 0;
            self.top_cpu.clear();
            self.top_ram.clear();
            if let Ok(mut g) = self.procs_slot.lock() {
                *g = None;
            }
        }
    }

    /// A new look at the programs: the five that use the most memory and the five that use the most processor.
    fn take_procs(&mut self) {
        let Some(snap) = self.procs_slot.lock().ok().and_then(|g| g.clone()) else { return };
        self.snaps += 1;
        self.ram_sum = (snap.ram_used, snap.ram_total);
        let mut all: Vec<&Proc> = snap.procs.iter().filter(|p| !p.name.to_ascii_lowercase().contains("idle")).collect();
        all.sort_by(|a, b| b.mem.cmp(&a.mem));
        self.top_ram = self.proc_rows(&all, false);
        // the processor use of a program needs two looks
        if self.snaps >= 2 {
            all.sort_by(|a, b| b.cpu.partial_cmp(&a.cpu).unwrap_or(std::cmp::Ordering::Equal));
            self.top_cpu = self.proc_rows(&all, true);
        }
    }

    fn proc_rows(&mut self, list: &[&Proc], by_cpu: bool) -> Vec<TopRow> {
        if self.icons.len() > 40 {
            self.icons.clear();
        }
        list.iter()
            .take(5)
            .map(|p| {
                let name = crate::procs::title(&p.name);
                let key = if p.path.is_empty() { p.name.clone() } else { p.path.clone() };
                let img = self.icons.entry(key).or_insert_with(|| crate::dock::icon_for_path(&p.path, &name)).clone();
                let hint = if by_cpu { crate::procs::cpu_text(p.cpu) } else { crate::procs::mem_text(p.mem) };
                (name, hint, img)
            })
            .collect()
    }

    /// Look at what is under the bar and pick dark or white words for each half. True when one changed.
    fn sample_ink(&mut self) -> bool {
        if self.win_px.2 == 0 {
            return false;
        }
        let (l, r) = unsafe { sample_luma(self.win_px, self.scale, self.win_w, self.notch_half) };
        let wash = 1.0 - self.cfg.opacity;
        // a little hysteresis, so a middling background does not flicker
        let pick = |cur: bool, lum: Option<f32>| match lum {
            Some(v) => {
                let v = v * wash;
                if cur {
                    v > 0.42
                } else {
                    v > 0.58
                }
            }
            None => cur,
        };
        let (nl, nr) = (pick(self.dark_l, l), pick(self.dark_r, r));
        let changed = nl != self.dark_l || nr != self.dark_r;
        self.dark_l = nl;
        self.dark_r = nr;
        changed
    }

    /// The pointer is over the bar's own strip of the screen, or over the panel that hangs from it.
    fn pointer_near(&self) -> bool {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return true;
        }
        let (x, y) = ((pt.x - self.win_px.0) as f32 / self.scale, (pt.y - self.win_px.1) as f32 / self.scale);
        if (self.open.is_some() || self.pan.is_some())
            && self.lay.panel.w > 0.0
            && self.lay.panel.expand(8.0).contains(x, y)
        {
            return true;
        }
        if !(0.0..=BAR_H + 4.0).contains(&y) || x < 0.0 || x > self.win_w {
            return false;
        }
        // over the notch counts as away: the notch is where the pointer goes
        (x - self.win_w * 0.5).abs() >= self.notch_half
    }

    /// Do what a row or a status item asks for.
    fn perform(&mut self, act: &Act) {
        let target = HWND(self.target as *mut _);
        match act {
            Act::None => {}
            Act::Run(c) => {
                if c == "dn:mixer" {
                    // (the app's own floating mixer, not Windows')
                    crate::toasts::open_mixer();
                } else if c.contains(' ') {
                    crate::sys::shell_run(c);
                } else {
                    crate::sys::shell_open(c);
                }
            }
            Act::Keys { ctrl, shift, alt, vk } => send_keys(*ctrl, *shift, *alt, false, *vk),
            Act::WinKey(vk) => send_keys(false, false, false, true, *vk),
            Act::Minimize => unsafe {
                let _ = PostMessageW(Some(target), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
            },
            Act::Zoom => unsafe {
                let cmd = if IsZoomed(target).as_bool() { SC_RESTORE } else { SC_MAXIMIZE };
                let _ = PostMessageW(Some(target), WM_SYSCOMMAND, WPARAM(cmd as usize), LPARAM(0));
            },
            Act::Close => unsafe {
                let _ = PostMessageW(Some(target), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            Act::Exit => self.cmds.push(BarCmd::Quit),
            Act::Radio(wifi) => self.toggle_radio(*wifi),
            Act::App(path) => focus_or_launch(path),
            Act::Chord { ctrl, shift, alt, win, vk } => send_keys(*ctrl, *shift, *alt, *win, *vk),
            Act::Back => self.open_panel(Some(Panel::Control)),
            Act::Dark(d) => self.set_dark(*d),
            Act::Level(vol, pct) => {
                let f = *pct as f32 / 100.0;
                if *vol {
                    self.volume = f;
                    self.cmds.push(BarCmd::Volume(f));
                } else {
                    self.brightness = f;
                    self.cmds.push(BarCmd::Brightness(*pct));
                }
            }
            Act::Timer(secs) => {
                if let Ok(mut g) = TIMER.lock() {
                    *g = if *secs == 0 {
                        None
                    } else {
                        Some((Instant::now() + Duration::from_secs(*secs as u64), *secs))
                    };
                }
            }
            Act::Power(k) => {
                self.power = *k;
                let guid = match *k {
                    1 => "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c",
                    2 => "a1841308-3541-4fab-bc81-f71556f20b4a",
                    _ => "381b4222-f694-41f0-9685-ff5bb260df2e",
                };
                let _ = std::thread::Builder::new().name("bar-power".into()).spawn(move || {
                    let _ = hidden_out("powercfg", &["/setactive", guid]);
                });
            }
            Act::DisplayOff => unsafe {
                // everything on the desktop gets the "monitor off" request (2 = off)
                let _ = PostMessageW(Some(HWND(0xFFFF as *mut _)), WM_SYSCOMMAND, WPARAM(0xF170), LPARAM(2));
            },
            Act::About => self.open_panel(Some(Panel::About)),
            Act::Join(name) => self.wifi_to(Some(name.clone())),
            Act::Leave => self.wifi_to(None),
            Act::Quit(path) => stop_program(path, false),
            Act::Restart(path) => stop_program(path, true),
        }
    }

    /// After the rows of the open list changed: its glass is made again to fit.
    fn rows_changed(&mut self) {
        if let Some(pn) = self.open.filter(|k| k.is_dropdown()) {
            if self.cfg.glass_menus && self.items(pn).len() != self.menu_rows {
                self.relayout();
            }
        }
    }

    /// A network that is not saved yet: an open one is joined at once; a work or school one (it needs a user name
    /// too) opens Windows' Wi-Fi page; any other asks for its password right in the list.
    fn wifi_new(&mut self, name: String) {
        match net_auth(&name).0 {
            "open" => self.wifi_join_new(name, String::new()),
            "enterprise" => {
                self.open_panel(None);
                self.perform(&run("ms-settings:network-wifi"));
            }
            _ => {
                if let Ok(mut g) = WIFI_PW.lock() {
                    *g = Some((name, String::new(), String::new()));
                }
                self.rows_changed();
                self.pw_focus(true);
            }
        }
    }

    /// While a password is typed the bar takes the keyboard (it never does otherwise); after, it gives it back.
    fn pw_focus(&mut self, on: bool) {
        unsafe {
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let na = WS_EX_NOACTIVATE.0 as isize;
            if !on {
                if ex & na == 0 {
                    let _ = SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex | na);
                }
                return;
            }
            let _ = SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex & !na);
            if !SetForegroundWindow(self.hwnd).as_bool() || GetForegroundWindow() != self.hwnd {
                // Windows lets only the app used last come to the front: a tap of Alt counts as that
                let tap = [key_input(VK_MENU.0, false), key_input(VK_MENU.0, true)];
                SendInput(&tap, size_of::<INPUT>() as i32);
                let _ = SetForegroundWindow(self.hwnd);
            }
            let _ = SetFocus(Some(self.hwnd));
        }
    }

    /// Stop typing a password (Cancel, Esc, or the list closing).
    fn pw_cancel(&mut self) {
        if let Ok(mut g) = WIFI_PW.lock() {
            *g = None;
        }
        self.pw_focus(false);
        self.rows_changed();
    }

    /// Join with the password typed (Join or Enter).
    fn pw_join(&mut self) {
        let Some((name, pw, _)) = WIFI_PW.lock().ok().and_then(|g| g.clone()) else { return };
        let short = if net_auth(&name).0 == "wep" { pw.chars().count() < 5 } else { pw.chars().count() < 8 };
        if let Ok(mut g) = WIFI_PW.lock() {
            if let Some(p) = g.as_mut() {
                p.2 = if short { "The password is too short".into() } else { "Joining\u{2026}".into() };
            }
        }
        self.rows_changed();
        if !short {
            self.wifi_join_new(name, pw);
        }
    }

    /// Save a profile for a new network and join it, on a worker thread; a wrong password asks again.
    fn wifi_join_new(&mut self, name: String, pw: String) {
        let h = self.hwnd.0 as isize;
        let _ = std::thread::Builder::new().name("bar-wifi-join".into()).spawn(move || {
            let ok = join_new_network(&name, &pw);
            if let Ok(mut g) = WIFI_PW.lock() {
                if ok {
                    *g = None;
                } else if let Some(p) = g.as_mut().filter(|p| p.0 == name) {
                    p.1.clear();
                    p.2 = "Couldn't join. Check the password".into();
                }
            }
            read_nets();
            let now = read_ssid();
            if let Ok(mut g) = SSID.lock() {
                *g = now;
            }
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_DATA, WPARAM(0), LPARAM(0));
            }
        });
    }

    /// Join a saved Wi-Fi network (Some) or leave the current one (None), on a worker thread.
    fn wifi_to(&mut self, name: Option<String>) {
        if let Ok(mut g) = SSID.lock() {
            *g = name.clone().unwrap_or_default();
        }
        let h = self.hwnd.0 as isize;
        let _ = std::thread::Builder::new().name("bar-wifi".into()).spawn(move || {
            match &name {
                Some(n) => {
                    let _ = hidden_out("netsh", &["wlan", "connect", &format!("name={n}")]);
                    std::thread::sleep(Duration::from_millis(2200));
                }
                None => {
                    let _ = hidden_out("netsh", &["wlan", "disconnect"]);
                    std::thread::sleep(Duration::from_millis(900));
                }
            }
            let now = read_ssid();
            if let Ok(mut g) = SSID.lock() {
                *g = now;
            }
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_DATA, WPARAM(0), LPARAM(0));
            }
        });
    }

    /// Switch Wi-Fi or Bluetooth on or off (on a worker thread: Windows takes a moment).
    fn toggle_radio(&mut self, wifi: bool) {
        let (kind, cell) = if wifi { (RadioKind::WiFi, &WIFI_ON) } else { (RadioKind::Bluetooth, &BT_ON) };
        let on = cell.load(Ordering::Relaxed) != 1;
        cell.store(on as i8, Ordering::Relaxed);
        let h = self.hwnd.0 as isize;
        let _ = std::thread::Builder::new().name("bar-radio".into()).spawn(move || {
            let _ = crate::sys::radio::set_on(kind, on);
            if wifi && on {
                // the networks take a moment to show up
                std::thread::sleep(Duration::from_millis(2500));
                read_nets();
            }
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_DATA, WPARAM(0), LPARAM(0));
            }
        });
    }

    /// A click on something inside a panel.
    fn activate(&mut self, h: Hit) {
        // any click puts the size menu away (a pick in it first sets the size)
        let size_menu = SIZE_MENU.lock().ok().and_then(|mut g| g.take());
        match h {
            Hit::SizePick(n) => {
                let sz = [Sz::S, Sz::M, Sz::L][n.min(2)];
                if let Some(i) = size_menu.filter(|&i| i < self.ctls.len()) {
                    let mut v = self.ctls.clone();
                    v[i].1 = sz;
                    if fits_ctl(&v) {
                        self.ctls = v;
                        self.save_layout();
                        self.relayout();
                    }
                }
            }
            Hit::GalKind(k) if k >= 100 => WGAL_KIND.store(k - 100, Ordering::Relaxed),
            Hit::GalKind(k) => GAL_KIND.store(k, Ordering::Relaxed),
            Hit::Seek => {}
            Hit::Wifi => self.toggle_radio(true),
            Hit::Bluetooth => self.toggle_radio(false),
            Hit::Mute => send_keys(false, false, false, false, 0xAD),
            Hit::Prev => send_keys(false, false, false, false, 0xB1),
            Hit::Play => {
                send_keys(false, false, false, false, 0xB3);
                // (the big player shows the change at once; where the song is stays right)
                if let (Ok(mut m), Ok(mut t)) = (MEDIA.lock(), MEDIA_TL.lock()) {
                    if m.2 {
                        if let Some(at) = t.2 {
                            t.0 = (t.0 + at.elapsed().as_secs_f32()).min(t.1.max(t.0));
                        }
                    }
                    t.2 = Some(Instant::now());
                    m.2 = !m.2;
                }
            }
            Hit::CcBack => self.open_panel(Some(Panel::Control)),
            Hit::Next => send_keys(false, false, false, false, 0xB0),
            Hit::Dark => {
                let dark = DARK_ON.load(Ordering::Relaxed) != 1;
                self.set_dark(dark);
            }
            Hit::Tile(i) => {
                if self.cedit {
                    self.cycle_ctl(i);
                } else {
                    self.primary(i);
                }
            }
            Hit::Remove(i) => {
                if i < self.ctls.len() {
                    self.ctls.remove(i);
                    self.save_layout();
                    self.relayout();
                }
            }
            Hit::EditControls => {
                self.cedit = true;
                self.relayout();
            }
            Hit::DoneC => {
                if self.open == Some(Panel::AddCtl) {
                    // (the gallery's Done: back to the Control Center, still editing)
                    self.go_to(Panel::Control, false);
                } else {
                    self.cedit = false;
                    self.relayout();
                }
            }
            Hit::AddCtl => self.go_to(Panel::AddCtl, false),
            Hit::WTile(i) => self.cycle_wid(i),
            Hit::WRemove(i) => {
                if i < self.wids.len() {
                    self.wids.remove(i);
                    self.save_layout();
                    self.relayout();
                }
            }
            Hit::EditWidgets => {
                self.wedit = true;
                self.relayout();
            }
            Hit::DoneW => {
                self.wedit = false;
                self.relayout();
            }
            Hit::AddWid => self.go_to(Panel::ClockEdit, false),
            Hit::Focus(_) | Hit::FocusSettings => {
                self.open_panel(None);
                crate::sys::shell_open("ms-settings:quietmomentshome");
            }
            Hit::Gear => {
                self.open_panel(None);
                crate::sys::shell_open("ms-settings:notifications");
            }
            Hit::Display | Hit::Sound | Hit::Row(_) => {}
        }
    }

    fn slider_value(&self, track: Rect, x: f32, y: f32) -> f32 {
        if track.h > track.w * 1.5 {
            // the tall iOS slider: from the bottom up
            ((track.bottom() - y) / track.h.max(1.0)).clamp(0.0, 1.0)
        } else {
            ((x - track.x) / track.w.max(1.0)).clamp(0.0, 1.0)
        }
    }

    pub fn handle(&mut self, gfx: &Gfx, fs_hidden: bool, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_NCHITTEST => {
                // the middle of the bar belongs to the notch
                let sx = (lp.0 & 0xFFFF) as u16 as i16 as i32;
                let x = (sx - self.win_px.0) as f32 / self.scale;
                if self.open.is_none() && (x - self.win_w * 0.5).abs() < self.notch_half {
                    return Some(LRESULT(-1));
                }
                None
            }
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_CHAR if WIFI_PW.lock().map(|g| g.is_some()).unwrap_or(false) => {
                let ch = wp.0 as u32;
                let paste = if ch == 0x16 { crate::sys::clip::get_text(self.hwnd) } else { None };
                // Backspace takes a letter off; Ctrl+V pastes; anything else that prints is added (63 at most)
                let back = ch == 0x08;
                let add: String = match ch {
                    0x16 => paste.unwrap_or_default(),
                    c if c >= 0x20 => char::from_u32(c).map(String::from).unwrap_or_default(),
                    _ => String::new(),
                };
                let mut changed = false;
                if let Ok(mut g) = WIFI_PW.lock() {
                    if let Some(p) = g.as_mut() {
                        if back {
                            changed = p.1.pop().is_some();
                        }
                        for c in add.chars().filter(|c| !c.is_control()) {
                            if p.1.chars().count() < 63 {
                                p.1.push(c);
                                changed = true;
                            }
                        }
                        if changed {
                            p.2.clear();
                        }
                    }
                }
                if changed {
                    self.rows_changed();
                    self.redraw(gfx);
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN if WIFI_PW.lock().map(|g| g.is_some()).unwrap_or(false) => {
                let vk = wp.0 as u16;
                if vk == VK_RETURN.0 {
                    self.pw_join();
                } else if vk == VK_ESCAPE.0 {
                    self.pw_cancel();
                } else {
                    return None;
                }
                self.redraw(gfx);
                Some(LRESULT(0))
            }
            WM_FRONT => {
                if self.shown && self.keep_top {
                    self.raise();
                }
                if self.refresh() {
                    self.redraw(gfx);
                }
                Some(LRESULT(0))
            }
            WM_DATA => {
                if WIFI_PW.lock().map(|g| g.is_none()).unwrap_or(true) {
                    self.pw_focus(false);
                }
                // pictures for the tray list (loaded here: the icon helper belongs to this thread)
                let list = TRAY.lock().map(|g| g.clone()).unwrap_or_default();
                if list.len() != self.tray.len() || list.iter().zip(&self.tray).any(|(a, b)| a.1 != b.1) {
                    self.tray = list
                        .into_iter()
                        .map(|(n, p)| {
                            let img = crate::dock::icon_for_path(&tray_path(&p), &n);
                            (n, p, img)
                        })
                        .collect();
                }
                // a list that grew or shrank (networks found, facts read) needs its glass edges made again
                if self.cfg.glass_menus {
                    if let Some(pn) = self.open.filter(|k| k.is_dropdown()) {
                        if self.items(pn).len() != self.menu_rows {
                            self.relayout();
                        }
                    }
                }
                self.redraw(gfx);
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                // (the wheel or the trackpad over the volume or brightness pop-up steps its level)
                let delta = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as f32;
                let sx = (lp.0 & 0xFFFF) as u16 as i16 as i32;
                let sy = ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                let (x, y) = ((sx - self.win_px.0) as f32 / self.scale, (sy - self.win_px.1) as f32 / self.scale);
                if crate::toasts::wheel(x, y, delta) {
                    self.take_toast_cmds();
                    self.start_anim();
                    return Some(LRESULT(0));
                }
                None
            }
            WM_MOUSEMOVE => {
                let (x, y) = self.point(lp);
                // (a slider of the pop-ups being dragged follows; over the pop-ups their knobs show)
                if crate::toasts::drag_to(x, y) {
                    self.take_toast_cmds();
                    self.start_anim();
                    return Some(LRESULT(0));
                }
                if crate::toasts::active() && crate::toasts::zone(self.win_w).contains(x, y) {
                    self.start_anim();
                }
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    self.tracking = true;
                }
                // a hidden bar comes back when the pointer rests on the top edge for a moment (so that
                // passing over it to a window's close button does nothing)
                if self.hide_to > 0.5 && self.reveal.is_none() {
                    self.reveal = Some(Instant::now());
                    unsafe {
                        SetTimer(Some(self.hwnd), T_REVEAL, 50, None);
                    }
                }
                if self.pointer_near() {
                    self.away = None;
                }
                if let Some((h, track)) = self.drag {
                    let v = self.slider_value(track, x, y);
                    self.drag_value = v;
                    if h == Hit::Sound && (v - self.volume).abs() > 0.002 {
                        self.volume = v;
                        self.cmds.push(BarCmd::Volume(v));
                    }
                    // (drawn at the screen's pace while it is dragged, never once per mouse move, so it never falls behind)
                    self.start_anim();
                    return Some(LRESULT(0));
                }
                if let Some(cur) = self.open {
                    let mut redraw = false;
                    // moving along the bar opens the next panel
                    if y <= BAR_H + 1.0 {
                        if let Some(pn) = self.bar_at(x, y).and_then(Self::panel_of) {
                            if pn.bar() != cur.bar() {
                                self.open_panel(Some(pn));
                                redraw = true;
                            }
                        }
                    }
                    let hot = self.hit_at(x, y).filter(|h| match h {
                        Hit::Row(k) => self.row_enabled(*k),
                        _ => true,
                    });
                    if hot != self.hot {
                        self.hot = hot;
                        self.armed = None;
                        redraw = true;
                    }
                    if redraw {
                        self.redraw(gfx);
                    } else if crate::glasscap::light_follow() && self.in_panel(x, y) {
                        // (the highlights follow the pointer: one frame per screen refresh)
                        self.start_anim();
                    }
                }
                Some(LRESULT(0))
            }
            MOUSELEAVE => {
                self.tracking = false;
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let (x, y) = self.point(lp);
                if let Ok(mut g) = PRESS_AT.lock() {
                    *g = Some((x, y, std::time::Instant::now()));
                }
                PRESS_DOWN.store(true, Ordering::Relaxed);
                if self.open.is_none() && crate::toasts::click(x, y) {
                    self.take_toast_cmds();
                    // (a slider being dragged keeps the mouse, even off the pop-up)
                    if crate::toasts::dragging() {
                        unsafe {
                            let _ = SetCapture(self.hwnd);
                        }
                    }
                    return Some(LRESULT(0));
                }
                if self.bar_at(x, y) == Some(Bar::Side(Side::Siri)) {
                    self.open_panel(None);
                    if let Some((r, _)) = self.lay.items.iter().find(|(_, b)| *b == Bar::Side(Side::Siri)) {
                        let mut wr = windows::Win32::Foundation::RECT::default();
                        unsafe {
                            let _ = GetWindowRect(self.hwnd, &mut wr);
                        }
                        self.cmds.push(BarCmd::Siri(
                            wr.left + (r.cx() * self.scale) as i32,
                            wr.top + (BAR_H * self.scale) as i32,
                        ));
                    }
                    self.redraw(gfx);
                    return Some(LRESULT(0));
                }
                if self.open.is_some() {
                    if let Some(h) = self.hit_at(x, y) {
                        self.pressed = Some(h);
                        if self.open == Some(Panel::Control) {
                            self.redraw(gfx);
                        }
                        if matches!(h, Hit::Display | Hit::Sound | Hit::Seek) {
                            if let Some((track, _)) = self.lay.tracks.iter().find(|(_, t)| *t == h).copied() {
                                self.drag = Some((h, track));
                                self.drag_value = self.slider_value(track, x, y);
                                if h == Hit::Sound {
                                    self.volume = self.drag_value;
                                    self.cmds.push(BarCmd::Volume(self.drag_value));
                                }
                                self.redraw(gfx);
                            }
                        }
                        return Some(LRESULT(0));
                    }
                    if self.in_panel(x, y) {
                        return Some(LRESULT(0));
                    }
                    match self.bar_at(x, y) {
                        Some(b) => match Self::panel_of(b) {
                            // a second click on the open item closes it
                            Some(pn) if Some(pn.bar()) != self.open.map(|k| k.bar()) => self.open_panel(Some(pn)),
                            _ => self.open_panel(None),
                        },
                        None => self.open_panel(None),
                    }
                } else if let Some(b) = self.bar_at(x, y) {
                    match Self::panel_of(b) {
                        Some(pn) => self.open_panel(Some(pn)),
                        None => match b {
                            Bar::Side(Side::Input) => send_keys(false, false, false, true, 0x20),
                            _ => {}
                        },
                    }
                }
                self.redraw(gfx);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = self.point(lp);
                PRESS_DOWN.store(false, Ordering::Relaxed);
                let was_drag = crate::toasts::dragging();
                crate::toasts::release();
                self.take_toast_cmds();
                if was_drag && self.open.is_none() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
                let down = self.pressed.take();
                if let Some((h, _)) = self.drag.take() {
                    if h == Hit::Seek {
                        // the song goes to where the time line was let go (and the player shows it there at once)
                        let dur = MEDIA_TL.lock().map(|g| g.1).unwrap_or(0.0);
                        let at = self.drag_value * dur;
                        if let Ok(mut g) = MEDIA_TL.lock() {
                            *g = (at, dur, Some(Instant::now()));
                        }
                        seek_to(at);
                    }
                    if h == Hit::Display {
                        self.brightness = self.drag_value;
                        self.cmds.push(BarCmd::Brightness((self.drag_value * 100.0).round() as u8));
                    }
                    self.redraw(gfx);
                    return Some(LRESULT(0));
                }
                if let (Some(h), Some(_)) = (down, self.open) {
                    let up = self.hit_at(x, y);
                    if up == Some(h) {
                        match h {
                            Hit::Row(k) => self.activate_row(k),
                            _ => self.activate(h),
                        }
                        self.redraw(gfx);
                    } else if let (Hit::Tile(a), Some(Hit::Tile(b))) = (h, up) {
                        // while editing, a control dropped on another takes its place
                        self.move_ctl(a, b);
                        self.redraw(gfx);
                    } else if let (Hit::WTile(a), Some(Hit::WTile(b))) = (h, up) {
                        self.move_wid(a, b);
                        self.redraw(gfx);
                    }
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => {
                // a right click on a control shows its menu
                let (x, y) = self.point(lp);
                if self.open == Some(Panel::Tray) {
                    // a right click on a tray program shows its own menu (rows 0 and 1 are the title and a line)
                    if let Some(Hit::Row(k)) = self.hit_at(x, y) {
                        if k >= 2 && k - 2 < self.tray.len() {
                            self.tray_sel = k - 2;
                            self.open_panel(Some(Panel::TrayMenu));
                            self.redraw(gfx);
                        }
                    }
                } else if self.open.is_some() && !self.cedit && !self.wedit {
                    if let Some(c) = self.hit_at(x, y).and_then(|h| self.ctl_of_hit(h)) {
                        // in the Control Center a right click offers the control's sizes (as macOS 27 does); its menu is a
                        // left click away
                        let i = self.ctls.iter().position(|(k, _)| *k == c);
                        if self.open == Some(Panel::Control) && i.is_some() && ctl_sizes(c).len() > 1 {
                            if let Ok(mut g) = SIZE_MENU.lock() {
                                *g = i;
                            }
                        } else {
                            self.open_ctl_menu(c);
                        }
                        self.redraw(gfx);
                    }
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN => Some(LRESULT(0)),
            x if x == crate::toasts::WM_TOAST => {
                self.redraw(gfx);
                Some(LRESULT(0))
            }
            WM_FRAME => {
                FRAME_PENDING.store(false, Ordering::Relaxed);
                if self.anim_on {
                    self.step(gfx);
                }
                Some(LRESULT(0))
            }
            WM_RIMS => {
                self.rim_take();
                Some(LRESULT(0))
            }
            WM_BLUR => {
                self.blur_take(gfx);
                Some(LRESULT(0))
            }
            WM_PROCS => {
                if matches!(self.open, Some(Panel::Cpu | Panel::Ram)) {
                    self.take_procs();
                    self.redraw(gfx);
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_REVEAL => {
                let mut pt = POINT::default();
                let (wx, wy, ww, _) = self.win_px;
                let at_edge = unsafe { GetCursorPos(&mut pt) }.is_ok()
                    && pt.x >= wx
                    && pt.x < wx + ww
                    && pt.y >= wy
                    && pt.y <= wy + if self.cfg.auto_hide { STRIP_PX as i32 + 2 } else { (BAR_H * self.scale) as i32 };
                if self.hide_to <= 0.5 || !at_edge {
                    self.reveal = None;
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_REVEAL);
                    }
                } else if self
                    .reveal
                    .is_some_and(|t| t.elapsed().as_secs_f32() >= if self.cfg.auto_hide { REVEAL_SECS } else { 0.12 })
                {
                    self.reveal = None;
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_REVEAL);
                    }
                    self.hide_to = 0.0;
                    self.region = None;
                    self.set_region();
                    self.start_anim();
                    self.start_poll();
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_POLL => {
                if self.hide_to > 0.5 {
                    self.stop_poll();
                } else if self.drag.is_some() || self.pointer_near() {
                    self.away = None;
                } else {
                    let since = *self.away.get_or_insert_with(Instant::now);
                    if since.elapsed().as_secs_f32() >= AWAY_SECS {
                        // away from the bar and its panel: close the panel and slide the bar away together
                        if self.open.is_some() {
                            self.open_panel(None);
                        }
                        self.stop_poll();
                        self.hide_to = 1.0;
                        self.region = None;
                        self.set_region();
                        self.start_anim();
                    }
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_SAMPLE => {
                if self.shown && !self.anim_on && self.hide_t < 0.5 && self.sample_ink() {
                    self.redraw(gfx);
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_TICK => {
                self.ticks = self.ticks.wrapping_add(1);
                // (every minute: each look starts a worker, and the theme is read by a small program)
                if self.ticks % 60 == 0 && !self.anim_on {
                    self.probe(P_RADIO);
                }
                // (nothing is read from the system while the bar moves: it could stall a frame)
                let changed = !self.anim_on && self.refresh();
                let load_changed = !self.anim_on && self.ticks % 2 == 0 && {
                    let (c, r) = read_load(&mut self.cpu_prev);
                    let (old_c, old_r) = (CPU_PCT.swap(c, Ordering::Relaxed), RAM_PCT.swap(r, Ordering::Relaxed));
                    c != old_c || r != old_r
                };
                if self.shown && self.keep_top {
                    self.raise();
                }
                if fs_hidden == self.shown {
                    self.shown = !fs_hidden;
                    unsafe {
                        let _ = ShowWindow(self.hwnd, if fs_hidden { SW_HIDE } else { SW_SHOWNOACTIVATE });
                    }
                }
                // the clock card shows the seconds; the timer counts down in the control center
                let timer = timer_tick();
                let timer_shown = timer && matches!(self.open, Some(Panel::Control | Panel::Ctl(Ctl::Timer)));
                if changed || load_changed || timer_shown || self.open == Some(Panel::Clock) {
                    self.redraw(gfx);
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    /// Whether a dropdown row answers the pointer (greyed rows and separators do not).
    fn row_enabled(&self, k: usize) -> bool {
        let Some(pn) = self.open else { return false };
        self.items(pn).get(k).is_some_and(|m| !m.dim && !m.sep)
    }

    fn activate_row(&mut self, k: usize) {
        let Some(pn) = self.open else { return };
        let items = self.items(pn);
        let Some(m) = items.get(k) else { return };
        if m.dim || m.sep {
            return;
        }
        if matches!(pn, Panel::AddCtl | Panel::ClockEdit) {
            self.gallery_pick(pn, k);
            return;
        }
        if m.confirm && self.armed != Some(k) {
            self.armed = Some(k);
            self.hot = Some(Hit::Row(k));
            return;
        }
        let act = m.act.clone();
        match act {
            Act::Run(ref c) if c.starts_with(WIFI_JOIN_CMD) => {
                let name = c[WIFI_JOIN_CMD.len()..].to_string();
                self.hot = None;
                self.wifi_new(name);
                return;
            }
            Act::Run(ref c) if c == WIFI_PW_CMD => {
                self.pw_focus(true);
                return;
            }
            Act::Run(ref c) if c == WIFI_GO_CMD => {
                self.pw_join();
                return;
            }
            Act::Run(ref c) if c == WIFI_STOP_CMD => {
                self.hot = None;
                self.pw_cancel();
                return;
            }
            Act::Run(ref c) if c == WIFI_MORE_CMD => {
                WIFI_MORE.fetch_xor(true, Ordering::Relaxed);
                self.hot = None;
                return;
            }
            Act::Back => {
                self.open_panel(Some(Panel::Control));
                return;
            }
            // these keep the panel open
            Act::About => {
                self.open_panel(Some(Panel::About));
                return;
            }
            Act::Radio(_)
            | Act::Dark(_)
            | Act::Level(..)
            | Act::Power(_)
            | Act::Timer(_)
            | Act::Join(_)
            | Act::Leave => {
                if let Act::Radio(w) = &act {
                    radio_flip(*w);
                    self.start_anim();
                }
                self.perform(&act);
                return;
            }
            Act::Keys { vk, .. } if matches!(pn, Panel::Ctl(_)) && (0xAD..=0xB3).contains(&vk) => {
                self.perform(&act);
                return;
            }
            Act::None if matches!(pn, Panel::Cpu | Panel::Ram | Panel::About) => return,
            _ => {}
        }
        self.open_panel(None);
        self.perform(&act);
    }

    /// The rows of a dropdown.
    fn items(&self, pn: Panel) -> Vec<It> {
        match pn {
            Panel::Menu(i) => {
                let names = menu_names(self.kind, &self.exe);
                let name = if i >= 2 { names.get(i - 2).copied().unwrap_or("") } else { "" };
                menu_items(i, name, &self.app_name, &self.user)
            }
            Panel::Wifi => {
                // the macOS 27 Wi-Fi menu: the switch, the known networks, the others behind a chevron, settings
                let on = WIFI_ON.load(Ordering::Relaxed) != 0;
                let ssid = SSID.lock().map(|s| s.clone()).unwrap_or_default();
                let more = WIFI_MORE.load(Ordering::Relaxed);
                let mut v = vec![It { style: 1, check: Some(on), ..it("Wi-Fi", "", Act::Radio(true)) }];
                if on {
                    let (read, nets) = NETS.lock().map(|g| g.clone()).unwrap_or_default();
                    let is_here = |n: &String| !ssid.is_empty() && *n == ssid;
                    let mut known: Vec<&(String, bool)> =
                        nets.iter().filter(|(n, saved)| *saved || is_here(n)).collect();
                    let others: Vec<&(String, bool)> =
                        nets.iter().filter(|(n, saved)| !*saved && !is_here(n)).collect();
                    // the network in use comes first
                    known.sort_by_key(|(n, _)| !is_here(n));
                    v.push(sep());
                    v.push(It { style: 2, ..dim(if known.len() == 1 { "Known Network" } else { "Known Networks" }) });
                    if !read {
                        v.push(dim("Looking for networks\u{2026}"));
                    } else if known.is_empty() {
                        v.push(dim("None nearby"));
                    }
                    for (name, _) in known.iter().take(6) {
                        let here = is_here(name);
                        let act = if here { Act::Leave } else { Act::Join(name.clone()) };
                        v.push(It { style: 3, check: Some(here), ..it(&clip(name, 24), "lock", act) });
                    }
                    v.push(sep());
                    v.push(It { style: 4, check: Some(more), ..it("Other Networks", "", run(WIFI_MORE_CMD)) });
                    if more {
                        if read && others.is_empty() {
                            v.push(dim("No other networks"));
                        }
                        let pw = WIFI_PW.lock().ok().and_then(|g| g.clone());
                        for (name, _) in others.iter().take(8) {
                            let lock = if net_auth(name).0 == "open" { "" } else { "lock" };
                            v.push(It {
                                style: 3,
                                check: Some(false),
                                ..it(&clip(name, 24), lock, run(&format!("{WIFI_JOIN_CMD}{name}")))
                            });
                            // its password, typed right here (Enter joins, Esc cancels)
                            if let Some((_, typed, note)) = pw.as_ref().filter(|p| p.0.as_str() == name.as_str()) {
                                v.push(It { style: 6, ..it(typed, "", run(WIFI_PW_CMD)) });
                                if !note.is_empty() {
                                    v.push(dim(note));
                                }
                                v.push(it("Join", "", run(WIFI_GO_CMD)));
                                v.push(it("Cancel", "", run(WIFI_STOP_CMD)));
                            }
                        }
                    }
                }
                v.push(sep());
                v.push(it("Network Settings\u{2026}", "", run("ms-settings:network")));
                v.push(it("Wi-Fi Settings\u{2026}", "", run("ms-settings:network-wifi")));
                v
            }
            Panel::Bluetooth => {
                let on = BT_ON.load(Ordering::Relaxed) != 0;
                let mut v = vec![It { style: 1, check: Some(on), ..it("Bluetooth", "", Act::Radio(false)) }];
                if on {
                    // the devices: the connected ones first, in blue
                    let devs = crate::modules::bluetooth::DEVICES.lock().ok().and_then(|g| g.clone());
                    if let Some(mut devs) = devs {
                        devs.sort_by_key(|(_, c)| !*c);
                        v.push(sep());
                        v.push(It { style: 2, ..dim("Devices") });
                        if devs.is_empty() {
                            v.push(dim("No devices"));
                        }
                        for (name, connected) in devs.iter().take(8) {
                            v.push(It {
                                style: 5,
                                check: Some(*connected),
                                ..it(&clip(name, 24), "", run("ms-settings:bluetooth"))
                            });
                        }
                    }
                }
                v.push(sep());
                v.push(it("Connect a Device\u{2026}", "", run("ms-settings:connecteddevices")));
                v.push(it("Bluetooth Settings\u{2026}", "", run("ms-settings:bluetooth")));
                v
            }
            Panel::Battery => {
                let (pct, ac) = self.battery.unwrap_or((0, false));
                let (charging, secs) = power_extra();
                let status = if charging {
                    if pct >= 100 {
                        "Status: Fully Charged".to_string()
                    } else {
                        "Status: Charging".to_string()
                    }
                } else if ac {
                    "Status: Plugged In".to_string()
                } else {
                    let run = RUN_MINS.load(Ordering::Relaxed);
                    let left = secs.or(if run > 0 { Some(run as u32 * 60) } else { None }).or_else(|| est_secs(pct));
                    match left {
                        Some(s) => format!("Time Remaining: {}:{:02}", s / 3600, s % 3600 / 60),
                        None => "Time Remaining: Estimating\u{2026}".to_string(),
                    }
                };
                let (done, health, cycles) = BATT.lock().map(|b| *b).unwrap_or((true, 0, 0));
                let hl = if !done {
                    "Battery Health: Checking\u{2026}".to_string()
                } else if health == 0 {
                    "Battery Health: Unavailable".to_string()
                } else {
                    format!("Battery Health: {health}% ({})", if health >= 80 { "Normal" } else { "Worn" })
                };
                // (as macOS 27's battery menu: the name with the charge, where the power comes from, then the energy mode)
                let info = |s: &str| It { style: 8, ..dim(s) };
                let mut v = vec![
                    It { style: 7, hint: format!("{pct}%"), ..dim("Battery") },
                    info(&format!("Power Source: {}", if ac { "Power Adapter" } else { "Battery" })),
                    info(&status),
                    info(&hl),
                ];
                if cycles > 0 {
                    v.push(info(&format!("Charge Cycles: {cycles}")));
                }
                v.push(sep());
                v.push(It { style: 2, ..dim("Energy Mode") });
                v.push(It { style: 9, ..it("Energy Saver", "", run("ms-settings:batterysaver")) });
                v.push(sep());
                v.push(it("Battery Settings\u{2026}", "", run("ms-settings:batterysaver")));
                v
            }
            Panel::Tray => {
                let mut v = vec![dim("Hidden Icons \u{b7} right-click for options"), sep()];
                if self.tray.is_empty() {
                    v.push(dim("No hidden icons found"));
                } else {
                    for (name, path, img) in &self.tray {
                        v.push(It { img: img.clone(), ..it(name, "", Act::App(path.clone())) });
                    }
                }
                v.push(sep());
                v.push(it("Taskbar Settings\u{2026}", "", run("ms-settings:taskbar")));
                v
            }
            Panel::Cpu => {
                let mut v = vec![dim(&format!("Processor \u{b7} {}% in use", CPU_PCT.load(Ordering::Relaxed))), sep()];
                if self.top_cpu.is_empty() {
                    v.push(dim("Reading\u{2026}"));
                }
                for (name, hint, img) in &self.top_cpu {
                    v.push(It { img: img.clone(), ..it(name, hint, Act::None) });
                }
                v.push(sep());
                v.push(it("Open Task Manager", "", run("taskmgr.exe")));
                v
            }
            Panel::Ram => {
                let head = if self.ram_sum.1 > 0 {
                    format!(
                        "Memory \u{b7} {} of {}",
                        crate::procs::mem_text(self.ram_sum.0),
                        crate::procs::mem_text(self.ram_sum.1)
                    )
                } else {
                    format!("Memory \u{b7} {}% in use", RAM_PCT.load(Ordering::Relaxed))
                };
                let mut v = vec![dim(&head), sep()];
                if self.top_ram.is_empty() {
                    v.push(dim("Reading\u{2026}"));
                }
                for (name, hint, img) in &self.top_ram {
                    v.push(It { img: img.clone(), ..it(name, hint, Act::None) });
                }
                v.push(sep());
                v.push(it("Open Task Manager", "", run("taskmgr.exe")));
                v
            }
            Panel::About => {
                let a = ABOUT.lock().map(|g| g.clone()).unwrap_or_default();
                let mut v = vec![dim("About This PC"), sep()];
                if a.is_empty() {
                    v.push(dim("Reading\u{2026}"));
                }
                for (k, val) in &a {
                    v.push(it(&format!("{k}: {}", clip(val, 38)), "", Act::None));
                }
                v.push(sep());
                v.push(it("More Info\u{2026}", "", run("ms-settings:about")));
                v
            }
            Panel::TrayMenu => {
                let (name, path) =
                    self.tray.get(self.tray_sel).map(|t| (t.0.clone(), tray_path(&t.1))).unwrap_or_default();
                vec![
                    dim(&clip(&name, 30)),
                    sep(),
                    sure("Quit App", Act::Quit(path.clone())),
                    it("Restart App", "", Act::Restart(path)),
                    sep(),
                    it("Open in Tray Icon Settings\u{2026}", "", run("ms-settings:taskbar")),
                ]
            }
            Panel::Ctl(c) => self.ctl_items(c),
            Panel::AddCtl | Panel::ClockEdit => self.gallery_items(pn),
            _ => Vec::new(),
        }
    }
}

impl MenuBar {
    /// The tiles moved or changed size: make their glass edges again and draw.
    fn relayout(&mut self) {
        self.rims.clear();
        self.blurs.clear();
        self.stop_live();
        self.rims_for = None;
        self.rim_a = 0.0;
        self.start_anim();
    }

    /// Show another panel without the pop (for the gallery over the control center and back). `redo`: the
    /// tiles changed, so their glass edges are made again.
    fn go_to(&mut self, pn: Panel, redo: bool) {
        self.open = Some(pn);
        self.pan = Some(pn);
        self.hot = None;
        self.armed = None;
        if redo {
            self.relayout();
        }
    }

    fn save_layout(&self) {
        write_layout(&self.ctls, &self.wids);
    }

    fn missing_ctls(&self) -> Vec<Ctl> {
        ALL_CTL.iter().copied().filter(|c| !self.ctls.iter().any(|(k, _)| k == c)).collect()
    }

    fn missing_wids(&self) -> Vec<Wid> {
        ALL_WID.iter().copied().filter(|w| !self.wids.iter().any(|(k, _)| k == w)).collect()
    }

    /// Click on a control in edit mode: the next size that fits.
    fn cycle_ctl(&mut self, i: usize) {
        let Some(&(c, sz)) = self.ctls.get(i) else { return };
        let opts = ctl_sizes(c);
        let at = opts.iter().position(|&s| s == sz).unwrap_or(0);
        for step in 1..=opts.len() {
            let mut v = self.ctls.clone();
            v[i].1 = opts[(at + step) % opts.len()];
            if fits_ctl(&v) {
                self.ctls = v;
                self.save_layout();
                self.relayout();
                return;
            }
        }
    }

    fn cycle_wid(&mut self, i: usize) {
        let Some(&(_, sz)) = self.wids.get(i) else { return };
        let all = [Sz::S, Sz::M, Sz::L];
        let at = all.iter().position(|&s| s == sz).unwrap_or(0);
        for step in 1..=all.len() {
            let mut v = self.wids.clone();
            v[i].1 = all[(at + step) % all.len()];
            if fits_wid(&v) {
                self.wids = v;
                self.save_layout();
                self.relayout();
                return;
            }
        }
    }

    /// Drag one control onto another: it takes that place.
    fn move_ctl(&mut self, a: usize, b: usize) {
        if !self.cedit || a == b || a >= self.ctls.len() || b >= self.ctls.len() {
            return;
        }
        let mut v = self.ctls.clone();
        let item = v.remove(a);
        v.insert(b, item);
        if fits_ctl(&v) {
            self.ctls = v;
            self.save_layout();
            self.relayout();
        }
    }

    fn move_wid(&mut self, a: usize, b: usize) {
        if !self.wedit || a == b || a >= self.wids.len() || b >= self.wids.len() {
            return;
        }
        let mut v = self.wids.clone();
        let item = v.remove(a);
        v.insert(b, item);
        if fits_wid(&v) {
            self.wids = v;
            self.save_layout();
            self.relayout();
        }
    }

    /// A pick in the gallery of controls or widgets (row 0 and 1 are the heading, then the things that can be added).
    fn gallery_pick(&mut self, pn: Panel, k: usize) {
        if pn == Panel::AddCtl {
            let missing = self.missing_ctls();
            if k >= 2 && k < 2 + missing.len() {
                let c = missing[k - 2];
                let mut v = self.ctls.clone();
                v.push((c, ctl_sizes(c)[0]));
                if fits_ctl(&v) {
                    self.ctls = v;
                    self.save_layout();
                    self.go_to(Panel::Control, true);
                    return;
                }
            }
            self.go_to(Panel::Control, false);
        } else {
            let missing = self.missing_wids();
            if k >= 2 && k < 2 + missing.len() {
                let w = missing[k - 2];
                let mut v = self.wids.clone();
                v.push((w, Sz::S));
                if fits_wid(&v) {
                    self.wids = v;
                    self.save_layout();
                    self.go_to(Panel::Clock, true);
                    return;
                }
            }
            self.go_to(Panel::Clock, false);
        }
    }

    /// The control a part of the panel belongs to (for the right click).
    fn ctl_of_hit(&self, h: Hit) -> Option<Ctl> {
        match h {
            Hit::Tile(i) => self.ctls.get(i).map(|x| x.0),
            Hit::Wifi => Some(Ctl::Wifi),
            Hit::Bluetooth => Some(Ctl::Bluetooth),
            Hit::Dark => Some(Ctl::Dark),
            Hit::Mute => Some(Ctl::Audio),
            Hit::Prev | Hit::Play | Hit::Next => Some(Ctl::Media),
            Hit::Display => Some(Ctl::Display),
            Hit::Sound => Some(Ctl::Sound),
            _ => None,
        }
    }

    /// The menu of a control (Focus has its own panel).
    fn open_ctl_menu(&mut self, c: Ctl) {
        if c == Ctl::Focus {
            self.open_panel(Some(Panel::Focus));
        } else {
            self.open_panel(Some(Panel::Ctl(c)));
        }
    }

    /// A click on the body of a control: switches (on a small button) flip, everything else shows its menu.
    fn primary(&mut self, i: usize) {
        let Some(&(c, sz)) = self.ctls.get(i) else { return };
        match c {
            Ctl::Wifi if sz == Sz::S => self.toggle_radio(true),
            Ctl::Bluetooth if sz == Sz::S => self.toggle_radio(false),
            Ctl::Dark if sz == Sz::S => self.activate(Hit::Dark),
            Ctl::Audio if sz == Sz::S => send_keys(false, false, false, false, 0xAD),
            _ => self.open_ctl_menu(c),
        }
    }

    /// Light or dark: the registry is written on a thread of its own (PowerShell takes a moment).
    fn set_dark(&mut self, dark: bool) {
        DARK_ON.store(dark as i8, Ordering::Relaxed);
        let light = if dark { 0 } else { 1 };
        let _ = std::thread::Builder::new().name("bar-theme".into()).spawn(move || {
            let script = format!(
                "$p='HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize'; \
                 Set-ItemProperty $p AppsUseLightTheme {light}; Set-ItemProperty $p SystemUsesLightTheme {light}"
            );
            let _ = std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", script.as_str()])
                .creation_flags(0x0800_0000)
                .status();
        });
    }

    /// The rows of the menu a control opens.
    fn ctl_items(&self, c: Ctl) -> Vec<It> {
        let mut v = vec![it("\u{2039}  Control Center", "", Act::Back), sep()];
        let chord = |win: bool, ctrl: bool, shift: bool, alt: bool, vk: u16| Act::Chord { ctrl, shift, alt, win, vk };
        match c {
            Ctl::Wifi => {
                let on = WIFI_ON.load(Ordering::Relaxed);
                let ssid = SSID.lock().map(|s| s.clone()).unwrap_or_default();
                let head = if on == 0 {
                    "Wi-Fi: Off".to_string()
                } else if ssid.is_empty() {
                    "Wi-Fi: Not Connected".to_string()
                } else {
                    format!("Wi-Fi: {}", clip(&ssid, 24))
                };
                v.push(dim(&head));
                v.push(sep());
                v.push(it(if on == 0 { "Turn Wi-Fi On" } else { "Turn Wi-Fi Off" }, "", Act::Radio(true)));
                v.push(it("Network Connections", "", run("ncpa.cpl")));
            }
            Ctl::Bluetooth => {
                let on = BT_ON.load(Ordering::Relaxed);
                v.push(dim(if on == 0 { "Bluetooth: Off" } else { "Bluetooth: On" }));
                v.push(sep());
                v.push(it(if on == 0 { "Turn Bluetooth On" } else { "Turn Bluetooth Off" }, "", Act::Radio(false)));
                v.push(it("Bluetooth Devices", "", run("control.exe bthprops.cpl")));
            }
            Ctl::AirDrop => {
                v.push(dim("Share with nearby devices"));
                v.push(sep());
                v.push(it("Nearby Sharing Options\u{2026}", "", run("ms-settings:crossdevice")));
            }
            Ctl::Media => {
                let (mt, ma, playing) = MEDIA.lock().map(|m| m.clone()).unwrap_or_default();
                v.push(dim(&if mt.is_empty() { "Not Playing".to_string() } else { clip(&mt, 30) }));
                if !ma.is_empty() {
                    v.push(dim(&clip(&ma, 30)));
                }
                v.push(sep());
                v.push(it(if playing { "Pause" } else { "Play" }, "", keys(false, false, false, 0xB3)));
                v.push(it("Next Track", "", keys(false, false, false, 0xB0)));
                v.push(it("Previous Track", "", keys(false, false, false, 0xB1)));
            }
            Ctl::Tasks => {
                v.push(it("Task View", "", Act::WinKey(0x09)));
                v.push(it("Show Desktop", "", Act::WinKey(0x44)));
                v.push(it("Notifications", "", Act::WinKey(0x4E)));
                v.push(it("Quick Settings", "", Act::WinKey(0x41)));
                v.push(it("Widgets", "", Act::WinKey(0x57)));
            }
            Ctl::Cast => {
                v.push(it("Connect to a Wireless Display", "", Act::WinKey(0x4B)));
                v.push(it("Project to a Screen", "", Act::WinKey(0x50)));
            }
            Ctl::Dark => {
                let dark = DARK_ON.load(Ordering::Relaxed) == 1;
                v.push(It { check: Some(!dark), ..it("Light", "", Act::Dark(false)) });
                v.push(It { check: Some(dark), ..it("Dark", "", Act::Dark(true)) });
            }
            Ctl::Shot => {
                v.push(it("Capture a Region", "", chord(true, false, true, false, 0x53)));
                v.push(it("Capture the Screen", "", keys(false, false, false, 0x2C)));
                v.push(it("Capture the Window", "", keys(false, false, true, 0x2C)));
                v.push(sep());
                v.push(it("Snipping Tool", "", run("snippingtool.exe")));
            }
            Ctl::Focus => {}
            Ctl::Display => {
                let now = (self.brightness * 100.0).round() as i32;
                v.push(dim(&format!("Brightness: {now}%")));
                v.push(sep());
                let near = [10, 25, 50, 75, 100].into_iter().min_by_key(|l: &i32| (l - now).abs()).unwrap_or(100);
                for l in [10u8, 25, 50, 75, 100] {
                    v.push(It { check: Some(l as i32 == near), ..it(&format!("{l}%"), "", Act::Level(false, l)) });
                }
            }
            Ctl::Sound => {
                let now = (self.volume * 100.0).round() as i32;
                v.push(dim(&format!("Volume: {now}%")));
                v.push(sep());
                let near = [0, 25, 50, 75, 100].into_iter().min_by_key(|l: &i32| (l - now).abs()).unwrap_or(100);
                for l in [0u8, 25, 50, 75, 100] {
                    v.push(It { check: Some(l as i32 == near), ..it(&format!("{l}%"), "", Act::Level(true, l)) });
                }
                v.push(sep());
                v.push(it("Mute", "", keys(false, false, false, 0xAD)));
                v.push(it("Volume Mixer", "", run("dn:mixer")));
            }
            Ctl::Battery => {
                match self.battery {
                    Some((pct, ac)) => {
                        v.push(dim(&format!("Battery: {pct}%")));
                        v.push(dim(&format!("Power Source: {}", if ac { "Power Adapter" } else { "Battery" })));
                    }
                    None => v.push(dim("No battery found")),
                }
                v.push(sep());
                v.push(dim("Power Mode"));
                for (k, name) in ["Balanced", "Best Performance", "Battery Saver"].iter().enumerate() {
                    v.push(It { check: Some(self.power as usize == k), ..it(name, "", Act::Power(k as u8)) });
                }
            }
            Ctl::Timer => {
                if let Some((left, _)) = timer_state() {
                    v.push(dim(&format!("{} left", mmss(left))));
                    v.push(sep());
                }
                for (name, secs) in [
                    ("1 Minute", 60u32),
                    ("5 Minutes", 300),
                    ("10 Minutes", 600),
                    ("15 Minutes", 900),
                    ("30 Minutes", 1800),
                    ("1 Hour", 3600),
                ] {
                    v.push(it(name, "", Act::Timer(secs)));
                }
                if timer_state().is_some() {
                    v.push(sep());
                    v.push(it("Stop Timer", "", Act::Timer(0)));
                }
            }
            Ctl::Lock => {
                v.push(it("Lock Screen", "", run("rundll32.exe user32.dll,LockWorkStation")));
                v.push(it("Turn Display Off", "", Act::DisplayOff));
                v.push(it("Sleep", "", run("rundll32.exe powrprof.dll,SetSuspendState 0,1,0")));
                v.push(sep());
                v.push(sure(&format!("Log Out {}\u{2026}", self.user), run("shutdown /l")));
            }
            Ctl::Project => {
                v.push(it("Duplicate", "", run("displayswitch.exe /clone")));
                v.push(it("Extend", "", run("displayswitch.exe /extend")));
                v.push(it("This Screen Only", "", run("displayswitch.exe /internal")));
                v.push(it("Second Screen Only", "", run("displayswitch.exe /external")));
            }
            Ctl::Record => {
                v.push(it("Start or Stop Recording", "", chord(true, false, false, true, 0x52)));
                v.push(it("Record the Last 30 Seconds", "", chord(true, false, false, true, 0x47)));
                v.push(it("Open Game Bar", "", Act::WinKey(0x47)));
            }
            Ctl::Apps => {
                v.push(it("Calculator", "", run("calc.exe")));
                v.push(it("Notepad", "", run("notepad.exe")));
                v.push(it("Paint", "", run("mspaint.exe")));
                v.push(it("Command Prompt", "", run("cmd.exe")));
                v.push(it("File Explorer", "", Act::WinKey(0x45)));
                v.push(it("Task Manager", "", run("taskmgr.exe")));
            }
            Ctl::Access => {
                v.push(it("Magnifier", "", run("magnify.exe")));
                v.push(it("Narrator", "", run("narrator.exe")));
                v.push(it("On-Screen Keyboard", "", run("osk.exe")));
                v.push(it("Voice Typing", "", Act::WinKey(0x48)));
                v.push(it("Color Filters", "", chord(true, true, false, false, 0x43)));
            }
            Ctl::Clipboard => {
                v.push(it("Clipboard History", "", Act::WinKey(0x56)));
                v.push(it("Emoji and Symbols", "", Act::WinKey(0xBE)));
            }
            Ctl::Tile => {
                v.push(it("Snap Left", "", Act::WinKey(0x25)));
                v.push(it("Snap Right", "", Act::WinKey(0x27)));
                v.push(it("Maximize", "", Act::WinKey(0x26)));
                v.push(it("Minimize", "", Act::WinKey(0x28)));
                v.push(sep());
                v.push(it("Snap Layouts", "", Act::WinKey(0x5A)));
            }
            Ctl::Audio => {
                v.push(it("Mute or Unmute", "", keys(false, false, false, 0xAD)));
                v.push(it("Volume Up", "", keys(false, false, false, 0xAF)));
                v.push(it("Volume Down", "", keys(false, false, false, 0xAE)));
                v.push(sep());
                v.push(it("Volume Mixer", "", run("dn:mixer")));
            }
        }
        v
    }

    /// The rows of the gallery that adds a control or a widget.
    fn gallery_items(&self, pn: Panel) -> Vec<It> {
        let (head, names): (&str, Vec<&'static str>) = if pn == Panel::AddCtl {
            ("Add a Control", self.missing_ctls().into_iter().map(ctl_label).collect())
        } else {
            ("Add a Widget", self.missing_wids().into_iter().map(wid_label).collect())
        };
        let mut v = vec![dim(head), sep()];
        if names.is_empty() {
            v.push(dim("Everything is already here"));
        }
        for n in names {
            v.push(it(n, "Add", Act::None));
        }
        v.push(sep());
        v.push(it("Close", "", Act::None));
        v
    }
}

impl Drop for MenuBar {
    fn drop(&mut self) {
        self.appbar(false);
        unsafe {
            FRAME_GEN.fetch_add(1, Ordering::Relaxed);
            if let Some(k) = self.procs_keep.take() {
                k.store(false, Ordering::Relaxed);
            }
            let _ = KillTimer(Some(self.hwnd), T_TICK);
            let _ = KillTimer(Some(self.hwnd), T_POLL);
            let _ = KillTimer(Some(self.hwnd), T_SAMPLE);
            if self.open.is_some() {
                let _ = ReleaseCapture();
            }
            if let Some(h) = self.hook.take() {
                let _ = UnhookWinEvent(h);
            }
            BAR_HWND.store(0, Ordering::Relaxed);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

// -- panels -----------------------------------------------------------------------------------------

const FILL: Color = Color::rgba(0.14, 0.13, 0.15, 0.40);
const TILE: Color = Color::rgba(0.20, 0.19, 0.21, 0.26);

/// The bending glass edges, where they have been made for the tiles of the open panel.
/// The blurred screen behind the cards, under everything else the panel draws.
fn draw_blurs(p: &mut Painter, blurs: &[(Rect, RimPic)], cards: &[(Rect, f32)], a: f32) {
    let Some((_, pic)) = blurs.first() else { return };
    let swollen = CC_BULGE_LAST.lock().map(|g| g.clone()).unwrap_or_default();
    for (r, rad) in cards {
        // (a held tile's blur swells with it)
        let k = swollen.iter().find(|(q, _)| q == r).map_or(1.0, |(_, k)| *k);
        if (k - 1.0).abs() > 0.0005 {
            let prev = p.push_scale(k, r.cx(), r.cy());
            p.fill_rim_rounded(pic, *r, *rad, a);
            p.pop_local(prev);
        } else {
            p.fill_rim_rounded(pic, *r, *rad, a);
        }
    }
}

fn draw_rims(p: &mut Painter, lay: &Lay, rims: &[(Rect, RimPic)], a: f32) {
    for (r, rad) in &lay.rims {
        if a > 0.002 {
            let same = |k: &Rect| (k.x - r.x).abs() < 0.6 && (k.y - r.y).abs() < 0.6 && (k.w - r.w).abs() < 0.6;
            if let Some((_, pic)) = rims.iter().find(|(k, _)| same(k)) {
                // (a held tile's bending edge swells with it: no line left where its edge was)
                let k =
                    CC_BULGE.lock().ok().and_then(|g| g.iter().find(|(q, _)| q == r).map(|(_, k)| *k)).unwrap_or(1.0);
                if (k - 1.0).abs() > 0.0005 {
                    let prev = p.push_scale(k, r.cx(), r.cy());
                    p.draw_rim_to(pic, pic.rect, a);
                    p.pop_local(prev);
                } else {
                    p.draw_rim_to(pic, pic.rect, a);
                }
            }
        }
        // the light goes over the glass edge, so that it always shows
        // (rims on the control center and its widgets; the menus and lists have none)
        // a held tile's rim swells with it
        // (only with the white rims on; off, the glass bends harder at the corners instead)
        // (the thick look: the tiles' rims are drawn with their glass, and here only while one swells)
        let thick = thick_glass();
        if !CC_RIMS.load(Ordering::Relaxed) && !thick {
            continue;
        }
        let k = CC_BULGE.lock().ok().and_then(|g| g.iter().find(|(q, _)| q == r).map(|(_, k)| *k)).unwrap_or(1.0);
        if (k - 1.0).abs() > 0.0005 {
            let prev = p.push_scale(k, r.cx(), r.cy());
            if thick {
                thick_rim(p, *r, *rad);
            } else {
                lit_edge(p, r.inset(0.5), (rad - 0.5).max(0.0), 1.5, &LIT);
            }
            p.pop_local(prev);
        } else if !thick {
            lit_edge(p, r.inset(0.5), (rad - 0.5).max(0.0), 1.5, &LIT);
        }
    }
}

/// The light on the edge of a button, along the diagonal from its top left to its bottom right: bright in
/// those two corners, fading out toward the middle.
// (iOS 27: the light runs a little further round, and a faint line of it stays along the whole edge)
const LIT: [(f32, Color); 6] = [
    (0.00, Color::rgba(1.0, 1.0, 1.0, 0.54)),
    (0.14, Color::rgba(1.0, 1.0, 1.0, 0.27)),
    (0.34, Color::rgba(1.0, 1.0, 1.0, 0.07)),
    (0.66, Color::rgba(1.0, 1.0, 1.0, 0.07)),
    (0.86, Color::rgba(1.0, 1.0, 1.0, 0.25)),
    (1.00, Color::rgba(1.0, 1.0, 1.0, 0.48)),
];

fn rim(p: &Painter, r: Rect, rad: f32) {
    if NO_RIMS {
        return;
    }
    lit_edge(p, r.inset(0.5), (rad - 0.5).max(0.0), 1.5, &LIT);
}

/// A glass edge's light: from the pointer (the setting), else at the top left and the bottom right corners.
fn lit_edge(p: &Painter, r: Rect, rad: f32, w: f32, stops: &[(f32, Color)]) {
    match crate::gfx::pointer().filter(|_| crate::glasscap::light_follow()) {
        Some((lx, ly)) => {
            // (bright on the side facing the light, its reflection on the far side fainter, as in Apple's glass)
            let s: Vec<(f32, Color)> =
                stops.iter().map(|(t, c)| (*t, if *t > 0.5 { c.alpha(1.0 - 0.9 * (t - 0.5)) } else { *c })).collect();
            p.stroke_rounded_lit_from(r, rad, w, &s, lx, ly)
        }
        None => p.stroke_rounded_lit_corners(r, rad, w, stops),
    }
}

/// The color of the words and icons: dark over something light, white over something dark.
fn ink(dark: bool) -> Color {
    if dark {
        Color::rgba(0.07, 0.07, 0.09, 0.90)
    } else {
        Color::white(0.96)
    }
}

/// A piece of blur behind part of a panel.
fn glass(lay: &mut Lay, r: Rect, rad: f32) {
    // the blur is solid: nothing of the unblurred screen shows through it
    lay.glass.push((r, rad, 1.0));
}

/// The blur behind one button or card (strong, so the words on it read on any wallpaper).
fn bglass(lay: &mut Lay, r: Rect, rad: f32) {
    // the blur is solid: nothing of the unblurred screen shows through it
    lay.glass.push((r, rad, 1.0));
}

/// Where a dropdown sits: left edge, width and top.
fn drop_geom(pn: Panel, capr: Rect, win_w: f32) -> (f32, f32, f32) {
    let (x, w, top) = match pn {
        Panel::Menu(i) => (capr.x + 8.0, if i == 0 { 478.0 } else { MENU_W }, PANEL_TOP),
        Panel::Wifi | Panel::Bluetooth => (capr.x + 8.0, 372.0, PANEL_TOP),
        Panel::About => (capr.x + 8.0, 420.0, PANEL_TOP),
        Panel::Battery => (capr.x + 8.0, 372.0, PANEL_TOP),
        Panel::Tray | Panel::TrayMenu | Panel::Cpu | Panel::Ram => (capr.x + 8.0, 340.0, PANEL_TOP),
        Panel::Ctl(_) => (win_w - 18.0 - 290.0, 290.0, CC_TOP),
        _ => (capr.x + 8.0, MENU_W, PANEL_TOP),
    };
    (x.min(win_w - w - 6.0).max(4.0), w, top)
}

/// Wi-Fi is drawn from pieces around the bottom point: a ring segment pointing up, `half` radians each side.
fn fan(p: &mut Painter, cx: f32, base_y: f32, r_in: f32, r_out: f32, half: f32, c: Color) {
    let g = p.path(|pb| {
        let n = 14;
        for s in 0..=n {
            let t = -half + 2.0 * half * s as f32 / n as f32;
            let (x, y) = (cx + r_out * t.sin(), base_y - r_out * t.cos());
            if s == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        if r_in <= 0.1 {
            pb.line_to(cx, base_y);
        } else {
            for s in (0..=n).rev() {
                let t = -half + 2.0 * half * s as f32 / n as f32;
                pb.line_to(cx + r_in * t.sin(), base_y - r_in * t.cos());
            }
        }
        pb.close();
    });
    if let Some(g) = g {
        p.fill_geometry(&g, c);
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n.saturating_sub(1)).collect();
        format!("{t}\u{2026}")
    }
}

/// The three kinds of words in a menu row.
struct RowSt {
    item: TextStyle,
    dim: TextStyle,
    hint: TextStyle,
}

fn row_styles() -> RowSt {
    RowSt {
        item: TextStyle::new(FONT, Color::white(0.96)).medium(),
        dim: TextStyle::new(FONT, Color::white(0.40)).medium(),
        hint: TextStyle::new(FONT, Color::white(0.45)).medium(),
    }
}

/// One row of a menu inside the panel or card that starts at `x`: its highlight, picture or check, words, hint
/// and arrow. `lit` is the color of the highlight under the pointer (it turns red while a click is awaited).
#[allow(clippy::too_many_arguments)]
fn menu_row(
    p: &mut Painter,
    st: &RowSt,
    x: f32,
    r: Rect,
    m: &It,
    k: usize,
    on: bool,
    armed: Option<usize>,
    lit: Color,
    rad: f32,
) {
    if m.style != 0 {
        styled_row(p, st, x, r, m, on, lit, rad);
        return;
    }
    if on && !m.dim {
        p.fill_rounded(r, rad, if armed == Some(k) { Color::rgba(0.80, 0.20, 0.20, 1.0) } else { lit });
    }
    let label = if armed == Some(k) { "Click again to confirm".to_string() } else { m.label.clone() };
    let words = if m.dim { &st.dim } else { &st.item };
    let tx = if m.img.is_some() {
        x + 52.0
    } else if m.check.is_some() {
        x + 37.0
    } else {
        x + 19.0
    };
    if let Some(img) = &m.img {
        p.image(img, Rect::centered(x + 30.0, r.cy(), 22.0, 22.0), 5.0, 1.0);
    }
    p.text(&label, Rect::new(tx, r.y - 4.0, r.w - (tx - x) - 8.0, r.h + 8.0), words);
    if m.check == Some(true) {
        p.icon(Icon::Check, Rect::centered(x + 25.0, r.cy(), 15.0, 15.0), Color::white(0.96));
    }
    if !m.hint.is_empty() {
        let hs = if on { TextStyle::new(FONT, Color::white(0.85)).medium() } else { st.hint };
        p.text(&m.hint, Rect::new(r.x, r.y - 4.0, r.w - 10.0, r.h + 8.0), &hs.right());
    }
    if m.chevron {
        let (cx, cy) = (r.right() - 18.0, r.cy());
        p.line(cx - 3.0, cy - 5.0, cx + 2.0, cy, 2.0, Color::white(0.85));
        p.line(cx + 2.0, cy, cx - 3.0, cy + 5.0, 2.0, Color::white(0.85));
    }
}

/// How tall a row of a menu is (the network rows are taller, for their round icon).
fn item_h(m: &It) -> f32 {
    if m.sep {
        SEP_H
    } else if m.style == 3 || m.style == 5 || m.style == 6 || m.style == 9 {
        48.0
    } else if m.style == 1 || m.style == 7 {
        ROW_H + 8.0
    } else {
        ROW_H
    }
}

/// The macOS 27 rows: 1 a bold title with an on/off switch (on: `check`), 2 a small heading, 3 a network (a round
/// icon, blue while connected: `check`; a lock when `hint` is "lock"), 4 a bold row with a chevron that points down
/// while it is open (`check`).
#[allow(clippy::too_many_arguments)]
fn styled_row(p: &mut Painter, st: &RowSt, x: f32, r: Rect, m: &It, on: bool, lit: Color, rad: f32) {
    let bold = TextStyle::new(FONT, Color::white(0.96)).semibold();
    if on && !m.dim && m.style != 1 && m.style != 6 {
        p.fill_rounded(r, rad, lit);
    }
    let tx = x + 19.0;
    match m.style {
        1 => {
            p.text(&m.label, Rect::new(tx, r.y - 4.0, r.w - 90.0, r.h + 8.0), &bold);
            let onv = m.check == Some(true);
            // the macOS 27 switch: a long track (blue while on) and a white capsule knob, not a round one
            // it slides: the knob glides across and the track turns from grey to blue with it
            let wifi = m.act == Act::Radio(true);
            let kpos = radio_pos(wifi, onv);
            let kc = kpos.clamp(0.0, 1.0);
            let tr = Rect::new(r.right() - 12.0 - 54.0, r.cy() - 13.0, 54.0, 26.0);
            let mix = |a: f32, b: f32| a + (b - a) * kc;
            p.fill_rounded(tr, 13.0, Color::rgba(mix(1.0, 0.0), mix(1.0, 0.43), 1.0, mix(0.20, 1.0)));
            // Liquid Glass: the knob lifts into a glass lens as it springs across, then settles back
            let under = Color::rgba(0.27, 0.27, 0.29, 1.0).lerp(Color::rgba(0.0, 0.43, 1.0, 1.0), kc);
            crate::modules::widgets::glass_knob(p, tr, kpos, radio_lift(wifi), under, (32.0, 21.0), 2.5, MENU_BEHIND);
        }
        2 => {
            p.text(
                &m.label,
                Rect::new(tx, r.y - 4.0, r.w - 30.0, r.h + 8.0),
                &TextStyle::new(FONT * 0.86, Color::white(0.52)).semibold(),
            );
        }
        3 | 5 => {
            let (cx, cy) = (x + 35.0, r.cy());
            let here = m.check == Some(true);
            // (the one in use: a white circle with a blue symbol, so it stands out)
            p.fill_circle(cx, cy, 17.0, if here { Color::white(0.97) } else { Color::white(0.16) });
            p.icon_keep(
                if m.style == 5 { Icon::Bluetooth } else { Icon::Wifi },
                Rect::centered(cx, cy, 19.0, 19.0),
                if here { BLUE } else { Color::white(0.97) },
            );
            p.text(&m.label, Rect::new(x + 64.0, r.y - 4.0, r.w - 64.0 - 40.0, r.h + 8.0), &st.item);
            if m.hint == "lock" {
                p.icon(Icon::Lock, Rect::centered(r.right() - 20.0, cy, 15.0, 15.0), Color::white(0.62));
            }
        }
        6 => {
            // the password being typed: a field with a dot for each letter and the caret after them
            let f = Rect::new(r.x + 10.0, r.y + 5.0, r.w - 16.0, r.h - 10.0);
            p.fill_rounded(f, 8.0, Color::white(0.10));
            p.stroke_rounded(f.inset(0.75), 7.25, 1.5, BLUE);
            let n = m.label.chars().count();
            let dots = "\u{2022}".repeat(n.min(32));
            let tr = Rect::new(f.x + 12.0, f.y - 4.0, f.w - 24.0, f.h + 8.0);
            if n == 0 {
                p.text("Password", tr, &st.dim);
            } else {
                p.text(&dots, tr, &st.item);
            }
            let w = if n == 0 { 0.0 } else { p.measure(&dots, &st.item).0 };
            let cx = (f.x + 12.0 + w + 1.0).min(f.right() - 10.0);
            p.fill_rounded(Rect::new(cx, f.cy() - 8.0, 1.6, 16.0), 0.8, BLUE);
        }
        7 => {
            // a title with its value at the right (the battery and its charge)
            p.text(&m.label, Rect::new(tx, r.y - 4.0, r.w - 30.0, r.h + 8.0), &bold);
            p.text(
                &m.hint,
                Rect::new(r.x, r.y - 4.0, r.w - 12.0, r.h + 8.0),
                &TextStyle::new(FONT, Color::white(0.80)).medium().right(),
            );
        }
        8 => {
            // a line of information
            p.text(
                &m.label,
                Rect::new(tx, r.y - 4.0, r.w - 30.0, r.h + 8.0),
                &TextStyle::new(FONT * 0.94, Color::white(0.78)).medium(),
            );
        }
        9 => {
            // the energy mode: a round grey icon with a battery in it
            let (cx, cy) = (x + 35.0, r.cy());
            p.fill_circle(cx, cy, 17.0, Color::white(0.16));
            crate::gfx::icons::battery(p, Rect::centered(cx, cy, 20.0, 10.0), 0.3, false, Color::white(0.92));
            p.text(&m.label, Rect::new(x + 64.0, r.y - 4.0, r.w - 74.0, r.h + 8.0), &st.item);
        }
        _ => {
            p.text(&m.label, Rect::new(tx, r.y - 4.0, r.w - 50.0, r.h + 8.0), &bold);
            let (cx, cy) = (r.right() - 18.0, r.cy());
            let c = Color::white(0.80);
            if m.check == Some(true) {
                p.line(cx - 5.0, cy - 2.5, cx, cy + 2.5, 2.0, c);
                p.line(cx, cy + 2.5, cx + 5.0, cy - 2.5, 2.0, c);
            } else {
                p.line(cx - 2.5, cy - 5.0, cx + 2.5, cy, 2.0, c);
                p.line(cx + 2.5, cy, cx - 2.5, cy + 5.0, 2.0, c);
            }
        }
    }
}

/// A dropdown: panel, then rows. Returns the panel and the rows that can be clicked (rect, index).
fn dropdown(
    p: &mut Painter,
    x: f32,
    top: f32,
    w: f32,
    items: &[It],
    hot: Option<Hit>,
    armed: Option<usize>,
) -> (Rect, Vec<(Rect, usize)>) {
    let mut h = 2.0 * PANEL_PAD;
    for m in items {
        h += item_h(m);
    }
    let panel = Rect::new(x, top, w, h);
    if clear_glass() {
        // (the clear look: clear liquid glass, a light dark tint so the words read, more over something light)
        p.fill_rounded(panel, MENU_R, Color::black(0.12 + 0.22 * cc_light()));
        glass_skin_bare(p, panel, MENU_R);
    } else {
        p.fill_rounded(panel.inset(-1.5), MENU_R + 1.5, Color::rgba(0.0, 0.0, 0.0, 0.16));
        // (macOS 27 in dark mode: a dark, fairly solid frosted glass)
        p.fill_rounded(panel, MENU_R, Color::rgba(0.09, 0.09, 0.10, 0.55));
        // (the thick look's rim on the frosted lists too)
        if thick_glass() {
            thick_rim(p, panel, MENU_R);
        }
        rim(p, panel, MENU_R);
    }
    // (Apple's interactive light: a soft glow under the pointer across the menu, brighter while it is pressed)
    if let Some((lx, ly)) = crate::gfx::pointer() {
        if lx > panel.x && lx < panel.right() && ly > panel.y && ly < panel.bottom() {
            let k = if PRESS_DOWN.load(Ordering::Relaxed) { 0.26 } else { 0.12 };
            p.glow_rounded(panel, MENU_R, lx, ly, 150.0, &[(0.0, Color::white(k)), (1.0, Color::white(0.0))]);
        }
    }
    let st = row_styles();
    let mut y = top + PANEL_PAD;
    let mut rows = Vec::new();
    // in the Wi-Fi and Bluetooth menus the rows under the switch come in one after another when they change
    let fade_age = items.first().filter(|m| m.style == 1).map(|_| list_age(items.len()));
    let base_a = p.alpha;
    for (k, m) in items.iter().enumerate() {
        p.alpha = base_a;
        if let Some(age) = fade_age.filter(|_| k > 0) {
            let t = ((age - 0.035 * k as f32) / 0.26).clamp(0.0, 1.0);
            p.alpha = base_a * (1.0 - (1.0 - t) * (1.0 - t));
        }
        if m.sep {
            p.fill_rounded(Rect::new(x + 16.0, y + SEP_H * 0.5 - 0.5, w - 32.0, 1.0), 0.5, Color::white(0.10));
            y += SEP_H;
            continue;
        }
        let r = Rect::new(x + 6.0, y, w - 12.0, item_h(m));
        y += r.h;
        menu_row(p, &st, x, r, m, k, hot == Some(Hit::Row(k)), armed, Color::rgba(0.03, 0.39, 0.85, 1.0), 10.0);
        if !m.dim {
            rows.push((r, k));
        }
    }
    p.alpha = base_a;
    (panel, rows)
}

/// A dropdown in the look of the control center: every group of rows (between the lines) is a glass card of its
/// own, with the blur behind it and the bending glass edge. Returns what `dropdown` does.
#[allow(clippy::too_many_arguments)]
fn dropdown_glass(
    p: &mut Painter,
    lay: &mut Lay,
    x: f32,
    top: f32,
    w: f32,
    items: &[It],
    hot: Option<Hit>,
    armed: Option<usize>,
) -> (Rect, Vec<(Rect, usize)>) {
    const GAP: f32 = 8.0;
    const PAD: f32 = 5.0;
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut fresh = true;
    for (k, m) in items.iter().enumerate() {
        if m.sep {
            fresh = true;
            continue;
        }
        if fresh {
            groups.push(Vec::new());
            fresh = false;
        }
        if let Some(g) = groups.last_mut() {
            g.push(k);
        }
    }
    let st = row_styles();
    let mut rows = Vec::new();
    let mut y = top;
    let mut panel = Rect::new(x, top, w, 0.0);
    for g in &groups {
        let card = Rect::new(x, y, w, g.len() as f32 * ROW_H + 2.0 * PAD);
        tile(p, lay, card, 20.0, false);
        let mut ry = y + PAD;
        for &k in g {
            let r = Rect::new(x + 6.0, ry, w - 12.0, ROW_H);
            ry += ROW_H;
            let m = &items[k];
            menu_row(p, &st, x, r, m, k, hot == Some(Hit::Row(k)), armed, Color::white(0.20), ROW_H * 0.5);
            if !m.dim {
                rows.push((r, k));
            }
        }
        panel = panel.union(&card);
        y += card.h + GAP;
    }
    (panel, rows)
}

/// A dropdown in the style that is chosen (glass cards, or the one plain panel with its own blur).
#[allow(clippy::too_many_arguments)]
fn menu_list(
    p: &mut Painter,
    lay: &mut Lay,
    cards: bool,
    x: f32,
    top: f32,
    w: f32,
    items: &[It],
    hot: Option<Hit>,
    armed: Option<usize>,
) -> (Rect, Vec<(Rect, usize)>) {
    if cards && !MAC_MENUS {
        dropdown_glass(p, lay, x, top, w, items, hot, armed)
    } else {
        let out = dropdown(p, x, top, w, items, hot, armed);
        glass(lay, out.0, MENU_R);
        if clear_glass() {
            lay.menus.push((out.0, MENU_R));
        }
        out
    }
}

/// The square for the cover of the music playing: the picture when there is one (as on the notch), otherwise a
/// note on a grey square.
fn art_box(p: &mut Painter, r: Rect, rad: f32, note: f32) {
    let cover = ART.lock().ok().and_then(|g| g.1.clone());
    match cover {
        Some(img) => p.image(&img, r, rad, 1.0),
        None => {
            p.fill_rounded(r, rad, Color::white(0.14));
            p.icon(Icon::Music, r.center_square(note), Color::white(0.7));
        }
    }
}

/// A glass tile of the control center.
fn tile(p: &Painter, lay: &mut Lay, r: Rect, rad: f32, lit: bool) {
    bglass(lay, r, rad);
    lay.rims.push((r, rad));
    milk_clear(p, r, rad);
    if lit {
        p.fill_rounded(r, rad, Color::white(0.07));
    }
}

fn circle_icon(p: &mut Painter, c: (f32, f32), d: f32, fill: Color, icon: Icon, ink: Color) {
    p.fill_circle(c.0, c.1, d * 0.5, fill);
    p.icon(icon, Rect::centered(c.0, c.1, d * 0.52, d * 0.52), ink);
}

fn cc_rect(x0: f32, col: usize, row: usize, w: usize, h: usize) -> Rect {
    Rect::new(
        x0 + col as f32 * (CC_COLW + CC_COLG),
        CC_TOP + row as f32 * (CC_ROWH + CC_ROWG),
        w as f32 * CC_COLW + (w - 1) as f32 * CC_COLG,
        h as f32 * CC_ROWH + (h - 1) as f32 * CC_ROWG,
    )
}

/// The half-filled circle of dark mode, `k` times the size it has on a small button.
fn dark_glyph(p: &mut Painter, cx: f32, cy: f32, k: f32, c: Color) {
    p.stroke_circle(cx, cy, 13.0 * k, 2.6 * k, c);
    let half = p.path(|pb| {
        pb.move_to(cx, cy - 8.2 * k);
        for s in 0..=24 {
            let a = -std::f32::consts::FRAC_PI_2 - std::f32::consts::PI * s as f32 / 24.0;
            pb.line_to(cx + 8.2 * k * a.cos(), cy + 8.2 * k * a.sin());
        }
        pb.close();
    });
    if let Some(g) = half {
        p.fill_geometry(&g, c);
    }
}

/// A round picture on a tile: white with a colored symbol while on, grey with a white symbol while off.
fn ctl_circle(p: &mut Painter, c: (f32, f32), d: f32, on: bool, icon: Option<Icon>, blue_ink: bool) {
    let white = Color::white(0.97);
    // (as in the screenshot: on is a white circle with the symbol in colour)
    let (fill, ink) = if on {
        if blue_ink {
            (white, BLUE)
        } else {
            (white, Color::rgba(0.10, 0.10, 0.12, 1.0))
        }
    } else {
        (Color::white(0.22), white)
    };
    match icon {
        // (the blue symbol keeps its blue, even in the monochrome look)
        Some(ic) if on && blue_ink => {
            p.fill_circle(c.0, c.1, d * 0.5, fill);
            p.icon_keep(ic, Rect::centered(c.0, c.1, d * 0.52, d * 0.52), ink);
        }
        Some(ic) => circle_icon(p, c, d, fill, ic, ink),
        None => {
            p.fill_circle(c.0, c.1, d * 0.5, fill);
            dark_glyph(p, c.0, c.1, d / 62.0, ink);
        }
    }
}

/// What a tile looks like while the controls are being edited: a remove badge in its corner.
fn edit_chrome(p: &mut Painter, lay: &mut Lay, r: Rect, rad: f32, remove: Hit) {
    p.fill_rounded(r, rad, Color::white(0.05));
    let off = r.w.min(r.h) * 0.146 + 1.0;
    let (bx, by) = (r.x + off, r.y + off);
    p.fill_circle(bx, by, 11.0, Color::rgba(0.12, 0.12, 0.14, 0.96));
    p.stroke_circle(bx, by, 10.5, 1.0, Color::white(0.35));
    p.line(bx - 5.0, by, bx + 5.0, by, 2.2, Color::white(0.95));
    lay.hits.push((Rect::centered(bx, by, 28.0, 28.0), remove));
}

/// A glass button (Edit Controls, Done, Add Widget).
fn pill(p: &mut Painter, lay: &mut Lay, r: Rect, label: &str, lit: bool, h: Hit) {
    let rad = r.h * 0.5;
    bglass(lay, r, rad);
    lay.rims.push((r, rad));
    milk_clear(p, r, rad);
    if lit {
        p.fill_rounded(r, rad, Color::white(0.08));
    }
    p.text(label, r, &TextStyle::new(15.0, Color::white(0.97)).semibold().center());
    lay.hits.push((r, h));
}

/// iOS 27's tall slider: the tile is the track, white fills it from the bottom, and the symbol sits at the
/// bottom (a yellow sun, a blue speaker, while the white is under them).
#[allow(clippy::too_many_arguments)]
fn ios_slider(p: &mut Painter, lay: &mut Lay, r: Rect, rad: f32, v: f32, sound: bool, h: Hit, edit: bool) {
    let v = v.clamp(0.0, 1.0);
    if v > 0.001 {
        if let Some(g) = p.path(|b| b.smooth_rounded_rect(r, rad)) {
            let f = 1.0 - v;
            let (clear, white) = (Color::white(0.0), Color::white(0.96));
            p.fill_geometry_vgrad(
                &g,
                r.y,
                r.bottom(),
                &[(0.0, clear), (f, clear), ((f + 0.002).min(1.0), white), (1.0, white)],
            );
        }
    }
    let ic = Rect::centered(r.cx(), r.bottom() - 30.0, 26.0, 26.0);
    let covered = v * r.h > 30.0 + 6.0;
    let (icon, on) = if sound {
        (if v <= 0.01 { Icon::Mute } else { Icon::Volume }, Color::rgba(0.20, 0.67, 0.86, 1.0))
    } else {
        (Icon::Brightness, Color::rgba(1.0, 0.78, 0.0, 1.0))
    };
    p.icon(icon, ic, if covered { on } else { Color::white(0.85) });
    if !edit {
        lay.tracks.push((r, h));
        lay.hits.push((r, h));
    }
}

/// One control, in its place and size.
#[allow(clippy::too_many_arguments)]
fn draw_ctl(
    p: &mut Painter,
    lay: &mut Lay,
    hot: Option<Hit>,
    i: usize,
    c: Ctl,
    sz: Sz,
    r: Rect,
    volume: f32,
    brightness: f32,
    battery: Option<(u8, bool)>,
    edit: bool,
) {
    let white = Color::white(0.97);
    let title = TextStyle::new(17.5, white).semibold();
    let subst = TextStyle::new(14.5, Color::white(0.55)).medium();
    let own = own_hit(c);
    let hov = !edit && hot.is_some() && (hot == Some(Hit::Tile(i)) || hot == own);
    // (Sound and Display as wide cards: Apple's gentler corners, not a capsule)
    let rad = if matches!(c, Ctl::Sound | Ctl::Display) && sz != Sz::L {
        (r.h * 0.35).clamp(14.0, 28.0)
    } else {
        (r.w.min(r.h) * 0.5).min(40.0)
    };
    // Liquid Glass: a held button swells and wobbles back when let go; a dragged slider swells a little
    let press = CC_PRESS.lock().ok().and_then(|g| *g);
    let drag = matches!((c, CC_DRAG.load(Ordering::Relaxed)), (Ctl::Sound, 1) | (Ctl::Display, 2));
    let held = !edit && (drag || (press.is_some() && (press == Some(Hit::Tile(i)) || press == own)));
    let jk = cc_jelly(
        i,
        if !held {
            1.0
        } else if drag {
            1.06
        } else {
            1.13
        },
    );
    let jprev = if (jk - 1.0).abs() > 0.0005 {
        if let Ok(mut g) = CC_BULGE.lock() {
            g.push((r, jk));
        }
        Some(p.push_scale(jk, r.cx(), r.cy()))
    } else {
        None
    };
    tile(p, lay, r, rad, hov);
    // (Apple's interactive light on a tile under the pointer)
    if hov {
        if let Some((lx, ly)) = crate::gfx::pointer() {
            p.glow_rounded(
                r,
                rad,
                lx.clamp(r.x, r.right()),
                ly.clamp(r.y, r.bottom()),
                r.w.max(r.h) * 0.9,
                &[(0.0, Color::white(0.14)), (1.0, Color::white(0.0))],
            );
        }
    }
    // iOS 27: the symbols and words come in one row after another as the panel opens (the glass comes with the panel)
    {
        let e_in = f32::from_bits(FOCUS_T.load(Ordering::Relaxed));
        let row = ((r.y - CC_TOP) / (CC_ROWH + CC_ROWG)).max(0.0);
        let t = ((e_in - 0.07 * row) / 0.55).clamp(0.0, 1.0);
        p.alpha *= t * t * (3.0 - 2.0 * t);
    }
    if jk > 1.0 || held {
        // and it glows while it is held
        let jl = crate::glasscap::jelly();
        let k = if jl > 0.05 {
            ((jk - 1.0) / (0.13 * jl)).min(1.0)
        } else if held {
            1.0
        } else {
            0.0
        };
        // (light from where it is pressed, spreading out over the glass)
        match crate::gfx::pointer() {
            Some((lx, ly)) => p.glow_rounded(
                r,
                rad,
                lx.clamp(r.x, r.right()),
                ly.clamp(r.y, r.bottom()),
                r.w.max(r.h) * 1.15,
                &[
                    (0.0, Color::white(0.62 * k)),
                    (0.35, Color::white(0.34 * k)),
                    (0.75, Color::white(0.10 * k)),
                    (1.0, Color::white(0.0)),
                ],
            ),
            None => p.fill_rounded(r, rad, Color::white(k * 0.10)),
        }
    }
    lay.hits.push((r, Hit::Tile(i)));
    match c {
        Ctl::Display | Ctl::Sound => {
            let (name, v, small, big, left, right, h) = if c == Ctl::Display {
                ("Display", brightness, Icon::Brightness, Icon::Brightness, 44.0f32, 51.5f32, Hit::Display)
            } else {
                ("Sound", volume, Icon::Mute, Icon::Volume, 44.0, 92.5, Hit::Sound)
            };
            let track_bg = Color::rgba(0.05, 0.05, 0.06, 0.65);
            if sz == Sz::L {
                ios_slider(p, lay, r, rad, v, c == Ctl::Sound, h, edit);
            } else if sz == Sz::M {
                p.text(name, Rect::new(r.x + 19.0, r.y + 4.0, 200.0, 30.0), &title);
                let track = Rect::new(r.x + left, r.y + 45.0, r.w - left - right, 8.0);
                // Apple's Liquid Glass slider: the knob lifts into a glass lens while it is dragged
                let fill = crate::modules::widgets::GLASS_GREY;
                crate::modules::widgets::knob_show(cc_show(h, hov || hot == Some(h) || drag));
                crate::modules::widgets::glass_slider(
                    p,
                    track,
                    v,
                    cc_lift(h),
                    fill,
                    track_bg,
                    (28.0, 20.0),
                    TILE_BEHIND,
                );
                p.icon(small, Rect::centered(r.x + 25.0, track.cy(), 17.0, 17.0), Color::white(0.8));
                p.icon(big, Rect::centered(track.right() + 22.0, track.cy(), 22.0, 22.0), Color::white(0.8));
                if c == Ctl::Sound {
                    let out = Rect::centered(r.right() - 29.0, r.y + 52.0, 35.0, 35.0);
                    p.fill_circle(out.cx(), out.cy(), 17.5, Color::white(0.22));
                    p.icon(Icon::Headphones, out.center_square(20.0), white);
                }
                if !edit {
                    lay.tracks.push((track.inset_xy(0.0, -10.0), h));
                    lay.hits.push((Rect::new(r.x, r.y + 28.0, r.w, r.h - 28.0), h));
                }
            } else {
                let track = Rect::new(r.x + 54.0, r.cy() - 4.0, r.w - 54.0 - 24.0, 8.0);
                // Apple's Liquid Glass slider: the knob lifts into a glass lens while it is dragged
                let fill = crate::modules::widgets::GLASS_GREY;
                crate::modules::widgets::knob_show(cc_show(h, hov || hot == Some(h) || drag));
                crate::modules::widgets::glass_slider(
                    p,
                    track,
                    v,
                    cc_lift(h),
                    fill,
                    track_bg,
                    (28.0, 20.0),
                    TILE_BEHIND,
                );
                p.icon(
                    if c == Ctl::Sound {
                        if v <= 0.01 {
                            Icon::Mute
                        } else {
                            Icon::Volume
                        }
                    } else {
                        small
                    },
                    Rect::centered(r.x + 29.0, r.cy(), 20.0, 20.0),
                    Color::white(0.85),
                );
                if !edit {
                    lay.tracks.push((track.inset_xy(0.0, -14.0), h));
                    lay.hits.push((r, h));
                }
            }
        }
        Ctl::Media => {
            let (mt, ma, playing) = MEDIA.lock().map(|m| m.clone()).unwrap_or_default();
            let name = if mt.is_empty() { "Not Playing".to_string() } else { mt };
            let play_icon = if playing { Icon::Pause } else { Icon::Play };
            let buttons: [(f32, f32, Icon, Hit); 3] = if sz == Sz::L {
                let cy = r.y + 147.0;
                [
                    (r.x + 40.0, cy, Icon::Prev, Hit::Prev),
                    (r.x + 85.0, cy, play_icon, Hit::Play),
                    (r.x + 131.0, cy, Icon::Next, Hit::Next),
                ]
            } else {
                [
                    (r.right() - 120.0, r.cy(), Icon::Prev, Hit::Prev),
                    (r.right() - 80.0, r.cy(), play_icon, Hit::Play),
                    (r.right() - 38.0, r.cy(), Icon::Next, Hit::Next),
                ]
            };
            if sz == Sz::L {
                let art = Rect::new(r.x + 19.0, r.y + 16.5, 58.5, 58.5);
                art_box(p, art, 11.0, 28.0);
                p.text(&name, Rect::new(r.x + 19.0, r.y + 81.0, r.w - 30.0, 30.0), &title);
                p.text(&ma, Rect::new(r.x + 19.0, r.y + 101.0, r.w - 30.0, 30.0), &subst);
            } else {
                let art = Rect::new(r.x + 11.0, r.cy() - 29.25, 58.5, 58.5);
                art_box(p, art, 11.0, 28.0);
                p.text(&name, Rect::new(r.x + 80.0, r.cy() - 25.0, r.w - 220.0, 30.0), &title);
                p.text(&ma, Rect::new(r.x + 80.0, r.cy() - 4.0, r.w - 220.0, 30.0), &subst);
            }
            for (bx, by, icon, h) in buttons {
                let b = Rect::centered(bx, by, 34.0, 28.0);
                p.icon(
                    icon,
                    Rect::centered(b.cx(), b.cy(), 24.0, 24.0),
                    if hot == Some(h) { Color::white(1.0) } else { white },
                );
                if !edit {
                    lay.hits.push((b, h));
                }
            }
        }
        _ => {
            let (icon, name, subtitle, on) = ctl_info(c, battery);
            let blue_ink = matches!(c, Ctl::Wifi | Ctl::Bluetooth);
            match sz {
                Sz::S => {
                    let ink = match (on, blue_ink) {
                        (true, true) => BLUE,
                        (true, false) => Color::rgba(0.10, 0.10, 0.12, 1.0),
                        _ => white,
                    };
                    if on {
                        p.fill_circle(r.cx(), r.cy(), r.w * 0.5, white);
                    }
                    match icon {
                        Some(ic) if on && blue_ink => p.icon_keep(ic, r.center_square(28.0), ink),
                        Some(ic) => p.icon(ic, r.center_square(28.0), ink),
                        None => dark_glyph(p, r.cx(), r.cy(), 1.0, ink),
                    }
                }
                Sz::M => {
                    let cc = (r.x + 13.0 + 26.25, r.cy());
                    ctl_circle(p, cc, 52.5, on, icon, blue_ink);
                    let tw = r.w - 80.0;
                    if subtitle.is_empty() {
                        p.text(name, Rect::new(r.x + 74.0, r.y, tw, r.h), &title);
                    } else {
                        p.text(name, Rect::new(r.x + 74.0, r.cy() - 25.0, tw, 30.0), &title);
                        p.text(&subtitle, Rect::new(r.x + 74.0, r.cy() - 4.0, tw, 30.0), &subst);
                    }
                    if let (false, Some(h)) = (edit, own) {
                        lay.hits.push((Rect::centered(cc.0, cc.1, 52.5, 52.5), h));
                    }
                }
                Sz::L => {
                    let cc = (r.x + 19.0 + 29.0, r.y + 19.0 + 29.0);
                    ctl_circle(p, cc, 58.0, on, icon, blue_ink);
                    p.text(name, Rect::new(r.x + 19.0, r.bottom() - 66.0, r.w - 30.0, 30.0), &title);
                    if !subtitle.is_empty() {
                        p.text(&subtitle, Rect::new(r.x + 19.0, r.bottom() - 44.0, r.w - 30.0, 30.0), &subst);
                    }
                    if let (false, Some(h)) = (edit, own) {
                        lay.hits.push((Rect::centered(cc.0, cc.1, 58.0, 58.0), h));
                    }
                }
            }
        }
    }
    if edit {
        edit_chrome(p, lay, r, rad, Hit::Remove(i));
    }
    if let Some(prev) = jprev {
        p.pop_local(prev);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_control(
    p: &mut Painter,
    win_w: f32,
    hot: Option<Hit>,
    volume: f32,
    brightness: f32,
    ctls: &[(Ctl, Sz)],
    edit: bool,
    battery: Option<(u8, bool)>,
    lay: &mut Lay,
) {
    let x0 = win_w - 380.0;
    let sizes: Vec<(usize, usize)> = ctls.iter().map(|&(c, s)| ctl_dims(c, s)).collect();
    let spots = pack(&sizes, 4, CC_ROWS);
    let mut bottom = CC_TOP - 17.5;
    for (i, spot) in spots.iter().enumerate() {
        let Some((col, row)) = *spot else { continue };
        let (w, h) = sizes[i];
        let r = cc_rect(x0, col, row, w, h);
        bottom = bottom.max(r.bottom());
        let a0 = p.alpha;
        draw_ctl(p, lay, hot, i, ctls[i].0, ctls[i].1, r, volume, brightness, battery, edit);
        p.alpha = a0;
    }
    let y = bottom + 17.5;
    let lit = |h: Hit| hot == Some(h);
    let end;
    if edit {
        let add = Rect::new(x0 + 25.0, y, 150.0, 28.5);
        let done = Rect::new(x0 + 190.0, y, 147.5, 28.5);
        pill(p, lay, add, "Add Control", lit(Hit::AddCtl), Hit::AddCtl);
        pill(p, lay, done, "Done", lit(Hit::DoneC), Hit::DoneC);
        lay.add = add;
        p.text(
            "Click to resize \u{b7} Drag to move",
            Rect::new(x0, y + 34.0, 362.5, 24.0),
            &TextStyle::new(14.0, Color::white(0.5)).medium().center(),
        );
        end = y + 58.0;
    } else {
        pill(p, lay, Rect::new(x0 + 112.5, y, 137.5, 28.5), "Edit Controls", lit(Hit::EditControls), Hit::EditControls);
        end = y + 28.5;
    }
    // (the size menu of a control: where it is drawn, over everything)
    let menu_at = if edit { None } else { SIZE_MENU.lock().ok().and_then(|g| *g) }.and_then(|i| {
        let (col, row) = spots.get(i).copied().flatten()?;
        let &(c, cur) = ctls.get(i)?;
        let (w, h) = sizes[i];
        Some((cc_rect(x0, col, row, w, h), c, cur))
    });
    if let Ok(mut g) = SIZE_MENU_AT.lock() {
        *g = menu_at;
    }
    lay.panel = Rect::new(x0, CC_TOP, 362.5, end - CC_TOP);
    CC_H.store((end - CC_TOP).to_bits(), Ordering::Relaxed);
}

fn draw_focus(p: &mut Painter, win_w: f32, hot: Option<Hit>, lay: &mut Lay) {
    // iOS 27: every Focus is a glass pill of its own (its symbol, its name, "..."), and they drop in one after
    // another with a small jelly settle
    let (x, w) = (win_w - 380.0, 362.5);
    let (row_h, gap) = (52.0, 10.0);
    let e = f32::from_bits(FOCUS_T.load(Ordering::Relaxed));
    let white = Color::white(0.97);
    let icons = [Icon::Moon, Icon::Package, Icon::Moon, Icon::Mouse];
    let subs = ["Silence all notifications", "", "", "Only important notifications"];
    let base = p.alpha;
    let n = FOCUS.len() + 1;
    for k in 0..n {
        let r = Rect::new(x, 54.0 + k as f32 * (row_h + gap), w, row_h);
        let rad = row_h * 0.5;
        let hit = if k < FOCUS.len() { Hit::Focus(k) } else { Hit::FocusSettings };
        bglass(lay, r, rad);
        lay.rims.push((r, rad));
        lay.hits.push((r, hit));
        let t = ((e - 0.07 * k as f32) / 0.62).clamp(0.0, 1.0);
        p.alpha = base * t;
        let prev = p.push_scale(0.86 + 0.14 * jelly_t(t), r.cx(), r.cy() - 24.0);
        milk(p, r, rad);
        if hot == Some(hit) {
            p.fill_rounded(r, rad, Color::white(0.08));
        }
        if k < FOCUS.len() {
            p.fill_circle(r.x + 30.0, r.cy(), 17.0, Color::white(0.20));
            p.icon(icons[k], Rect::centered(r.x + 30.0, r.cy(), 18.0, 18.0), white);
            let tr = Rect::new(r.x + 56.0, r.y, r.w - 112.0, r.h);
            if subs[k].is_empty() {
                p.text(FOCUS[k], tr, &TextStyle::new(16.0, white).semibold().center());
            } else {
                p.text(
                    FOCUS[k],
                    Rect::new(tr.x, r.y + 6.0, tr.w, 24.0),
                    &TextStyle::new(16.0, white).semibold().center(),
                );
                p.text(
                    subs[k],
                    Rect::new(tr.x, r.y + 26.0, tr.w, 18.0),
                    &TextStyle::new(11.5, Color::white(0.55)).center(),
                );
            }
            for d in 0..3 {
                p.fill_circle(r.right() - 36.0 + d as f32 * 7.0, r.cy(), 1.9, Color::white(0.85));
            }
        } else {
            p.text("Focus Settings\u{2026}", r, &TextStyle::new(15.5, white).semibold().center());
        }
        p.pop_local(prev);
    }
    p.alpha = base;
    lay.panel = Rect::new(x, 54.0, w, n as f32 * (row_h + gap) - gap);
}

/// A ring that fills clockwise from the top.
#[allow(clippy::too_many_arguments)]
fn ring(p: &mut Painter, cx: f32, cy: f32, r_in: f32, r_out: f32, frac: f32, c: Color, track: Color) {
    let mid = (r_in + r_out) * 0.5;
    let wd = r_out - r_in;
    p.stroke_circle(cx, cy, mid, wd, track);
    let f = frac.clamp(0.0, 1.0);
    if f > 0.004 {
        p.arc(cx, cy, mid, -std::f32::consts::FRAC_PI_2, f * std::f32::consts::TAU, wd, c);
    }
}

/// The month as a grid of days with today marked.
fn month_grid(p: &mut Painter, r: Rect, n: &Now) {
    let (cw, ch) = (r.w / 7.0, r.h / 7.0);
    let fs = (ch * 0.52).min(cw * 0.52).clamp(9.0, 22.0);
    let head = TextStyle::new(fs, Color::white(0.45)).semibold().center();
    let num = TextStyle::new(fs, Color::white(0.97)).medium().center();
    for (k, l) in ["S", "M", "T", "W", "T", "F", "S"].iter().enumerate() {
        p.text(l, Rect::new(r.x + k as f32 * cw, r.y, cw, ch), &head);
    }
    let first = (n.dow - (n.d - 1)).rem_euclid(7);
    for day in 1..=month_days(n.y, n.mo) {
        let slot = first + day - 1;
        let cell = Rect::new(r.x + (slot % 7) as f32 * cw, r.y + (slot / 7 + 1) as f32 * ch, cw, ch);
        if day == n.d {
            p.fill_circle(cell.cx(), cell.cy(), cw.min(ch) * 0.46, Color::white(0.30));
        }
        p.text(&day.to_string(), cell, &num);
    }
}

/// The round clock face with three hands, `rad` big (the small card has 87.7).
fn analog(p: &mut Painter, cx: f32, cy: f32, rad: f32, n: &Now) {
    let k = rad / 87.7;
    let white = Color::white(0.97);
    p.fill_circle(cx, cy, rad, Color::rgba(0.055, 0.055, 0.065, 1.0));
    let num = TextStyle::new(17.5 * k, white).semibold().center();
    for h in 1..=12 {
        let a = h as f32 * std::f32::consts::PI / 6.0 - std::f32::consts::FRAC_PI_2;
        let (nx, ny) = (cx + 68.0 * k * a.cos(), cy + 68.0 * k * a.sin());
        p.text(&h.to_string(), Rect::centered(nx, ny, 40.0 * k, 30.0 * k), &num);
    }
    let (h, m, s) = ((n.h % 12) as f32, n.mi as f32, n.s as f32);
    let hand = |p: &Painter, ang: f32, len: f32, tail: f32, w: f32, c: Color| {
        let (sn, cs) = (ang.sin(), ang.cos());
        p.line(cx - tail * k * sn, cy + tail * k * cs, cx + len * k * sn, cy - len * k * cs, w * k, c);
    };
    let tau = std::f32::consts::TAU;
    hand(p, (h + m / 60.0) / 12.0 * tau, 47.0, 0.0, 5.2, white);
    hand(p, (m + s / 60.0) / 60.0 * tau, 70.0, 0.0, 4.0, white);
    let orange = MONO;
    hand(p, s / 60.0 * tau, 78.0, 18.0, 2.0, orange);
    p.fill_circle(cx, cy, 4.2 * k, orange);
}

/// The day card: the weekday in red, the number, and what is on.
fn calendar_day(p: &mut Painter, r: Rect, n: &Now) {
    let white = Color::white(0.97);
    p.text(
        DAYS[n.dow as usize],
        Rect::new(r.x + 19.3, r.y + 6.0, r.w - 30.0, 40.0),
        &TextStyle::new(16.0, MONO).semibold(),
    );
    p.text(
        &n.d.to_string(),
        Rect::new(r.x + 17.0, r.y + 38.0, r.w - 30.0, 80.0),
        &TextStyle::new(66.0, white).weight(300),
    );
    p.text(
        "No events today",
        Rect::new(r.x + 19.3, r.y + 150.0, r.w - 30.0, 40.0),
        &TextStyle::new(17.0, Color::white(0.55)).medium(),
    );
}

/// A card with a ring, a big number and a few lines.
#[allow(clippy::too_many_arguments)]
fn gauge_card(p: &mut Painter, r: Rect, sz: Sz, title: &str, accent: Color, frac: f32, big: &str, lines: &[String]) {
    let white = Color::white(0.97);
    let sub = Color::white(0.55);
    let track = Color::white(0.12);
    p.text(title, Rect::new(r.x + 19.3, r.y + 6.0, r.w - 30.0, 40.0), &TextStyle::new(16.0, accent).semibold());
    match sz {
        Sz::S => {
            let (cx, cy) = (r.cx(), r.y + 104.0);
            ring(p, cx, cy, 38.0, 50.0, frac, accent, track);
            p.text(big, Rect::centered(cx, cy, 80.0, 40.0), &TextStyle::new(27.0, white).semibold().center());
            if let Some(l) = lines.first() {
                p.text(
                    &clip(l, 22),
                    Rect::new(r.x, r.bottom() - 34.0, r.w, 28.0),
                    &TextStyle::new(14.5, sub).medium().center(),
                );
            }
        }
        Sz::M => {
            let (cx, cy) = (r.x + 112.0, r.cy() + 10.0);
            ring(p, cx, cy, 52.0, 66.0, frac, accent, track);
            p.text(big, Rect::centered(cx, cy, 100.0, 50.0), &TextStyle::new(34.0, white).semibold().center());
            for (k, l) in lines.iter().take(4).enumerate() {
                let c = if k == 0 { white } else { sub };
                p.text(
                    l,
                    Rect::new(r.x + 215.0, r.y + 70.0 + k as f32 * 30.0, r.w - 230.0, 30.0),
                    &TextStyle::new(17.0, c).medium(),
                );
            }
        }
        Sz::L => {
            let (cx, cy) = (r.cx(), r.y + 175.0);
            ring(p, cx, cy, 78.0, 98.0, frac, accent, track);
            p.text(big, Rect::centered(cx, cy, 150.0, 70.0), &TextStyle::new(52.0, white).semibold().center());
            for (k, l) in lines.iter().take(4).enumerate() {
                let c = if k == 0 { white } else { sub };
                p.text(
                    l,
                    Rect::new(r.x + 24.0, r.y + 300.0 + k as f32 * 30.0, r.w - 48.0, 30.0),
                    &TextStyle::new(18.0, c).medium().center(),
                );
            }
        }
    }
}

/// A card with a big word and a few lines.
fn text_card(p: &mut Painter, r: Rect, sz: Sz, title: &str, accent: Color, big: &str, lines: &[String]) {
    let white = Color::white(0.97);
    let sub = Color::white(0.55);
    p.text(title, Rect::new(r.x + 19.3, r.y + 6.0, r.w - 30.0, 40.0), &TextStyle::new(16.0, accent).semibold());
    let fs = match sz {
        Sz::S => 26.0,
        Sz::M => 46.0,
        Sz::L => 64.0,
    };
    let top = r.y + r.h * 0.30;
    let text = if sz == Sz::S { clip(big, 11) } else { clip(big, 22) };
    p.text(&text, Rect::new(r.x + 19.3, top, r.w - 30.0, fs * 1.6), &TextStyle::new(fs, white).semibold());
    let max = if sz == Sz::S { 2 } else { 4 };
    for (k, l) in lines.iter().take(max).enumerate() {
        let shown = if sz == Sz::S { clip(l, 17) } else { clip(l, 40) };
        p.text(
            &shown,
            Rect::new(r.x + 19.3, top + fs * 1.6 + 4.0 + k as f32 * 26.0, r.w - 30.0, 28.0),
            &TextStyle::new(16.0, sub).medium(),
        );
    }
}

/// One widget, in its place and size.
#[allow(clippy::too_many_arguments)]
fn draw_wid(
    p: &mut Painter,
    lay: &mut Lay,
    i: usize,
    w: Wid,
    sz: Sz,
    r: Rect,
    edit: bool,
    n: &Now,
    battery: Option<(u8, bool)>,
    ram_sum: (u64, u64),
) {
    let white = Color::white(0.97);
    let sub = Color::white(0.55);
    // (monochrome: every accent in white)
    let red = MONO;
    let orange = MONO;
    let green = MONO;
    bglass(lay, r, 36.0);
    lay.rims.push((r, 36.0));
    p.fill_rounded(r, 36.0, Color::rgba(0.0, 0.0, 0.0, card_a()));
    // (a smooth light toward the top, with no step halfway down)
    if let Some(g) = p.path(|b| b.smooth_rounded_rect(r, 36.0)) {
        p.fill_geometry_vgrad(
            &g,
            r.y,
            r.bottom(),
            &[(0.0, Color::white(0.05)), (0.55, Color::white(0.012)), (1.0, Color::white(0.0))],
        );
    }
    // (the thick look's rim on the notification center's widgets)
    if thick_glass() && !swollen(r) {
        thick_rim(p, r, 36.0);
    }
    match w {
        Wid::Calendar => match sz {
            Sz::S => calendar_day(p, r, n),
            Sz::M => {
                calendar_day(p, Rect::new(r.x, r.y, 202.7, r.h), n);
                month_grid(p, Rect::new(r.x + 214.0, r.y + 24.0, r.w - 214.0 - 24.0, r.h - 48.0), n);
            }
            Sz::L => {
                p.text(
                    &format!("{} {}", MONTHS[(n.mo - 1) as usize], n.y),
                    Rect::new(r.x + 24.0, r.y + 14.0, r.w - 48.0, 40.0),
                    &TextStyle::new(18.0, red).semibold(),
                );
                month_grid(p, Rect::new(r.x + 24.0, r.y + 62.0, r.w - 48.0, r.h - 120.0), n);
                p.text(
                    "No events today",
                    Rect::new(r.x + 24.0, r.bottom() - 50.0, r.w - 48.0, 34.0),
                    &TextStyle::new(17.0, sub).medium(),
                );
            }
        },
        Wid::Clock => match sz {
            Sz::S => analog(p, r.cx(), r.cy(), 87.7, n),
            Sz::M => {
                analog(p, r.x + 101.4, r.cy(), 87.7, n);
                p.text(
                    &time12(n),
                    Rect::new(r.x + 210.0, r.y + 50.0, r.w - 224.0, 80.0),
                    &TextStyle::new(54.0, white).weight(300),
                );
                let date = format!("{} {} {}", &DAYS[n.dow as usize][..3], n.d, &MONTHS[(n.mo - 1) as usize][..3]);
                p.text(
                    &date,
                    Rect::new(r.x + 212.0, r.y + 124.0, r.w - 224.0, 34.0),
                    &TextStyle::new(18.0, sub).medium(),
                );
            }
            Sz::L => {
                analog(p, r.cx(), r.y + 195.0, 160.0, n);
                p.text(
                    &time12(n),
                    Rect::new(r.x, r.y + 362.0, r.w, 56.0),
                    &TextStyle::new(42.0, white).weight(300).center(),
                );
            }
        },
        Wid::Battery => {
            let (frac, big, line) = match battery {
                Some((pct, ac)) => {
                    (pct as f32 / 100.0, format!("{pct}%"), String::from(if ac { "Plugged in" } else { "On battery" }))
                }
                None => (0.0, String::from("\u{2013}"), String::from("No battery found")),
            };
            let low = matches!(battery, Some((pct, false)) if pct < 20);
            gauge_card(p, r, sz, "BATTERY", if low { red } else { green }, frac, &big, &[line]);
        }
        Wid::Processor => {
            let v = CPU_PCT.load(Ordering::Relaxed);
            gauge_card(p, r, sz, "PROCESSOR", MONO, v as f32 / 100.0, &format!("{v}%"), &[String::from("In use")]);
        }
        Wid::Memory => {
            let v = RAM_PCT.load(Ordering::Relaxed);
            let mut lines = Vec::new();
            if ram_sum.1 > 0 {
                lines.push(format!("{} of {}", crate::procs::mem_text(ram_sum.0), crate::procs::mem_text(ram_sum.1)));
            }
            lines.push(String::from("In use"));
            gauge_card(p, r, sz, "MEMORY", MONO, v as f32 / 100.0, &format!("{v}%"), &lines);
        }
        Wid::Playing => {
            let (mt, ma, playing) = MEDIA.lock().map(|m| m.clone()).unwrap_or_default();
            let name = if mt.is_empty() { String::from("Not Playing") } else { mt };
            let art_s = match sz {
                Sz::S => 64.0,
                Sz::M => 110.0,
                Sz::L => 220.0,
            };
            let art = match sz {
                Sz::S => Rect::new(r.x + 19.3, r.y + 24.0, art_s, art_s),
                Sz::M => Rect::new(r.x + 24.0, r.cy() - art_s * 0.5, art_s, art_s),
                Sz::L => Rect::new(r.cx() - art_s * 0.5, r.y + 28.0, art_s, art_s),
            };
            art_box(p, art, art_s * 0.18, art_s * 0.45);
            let icon = if playing { Icon::Pause } else { Icon::Play };
            match sz {
                Sz::S => {
                    p.icon(icon, Rect::centered(r.right() - 44.0, art.cy(), 30.0, 30.0), white);
                    p.text(
                        &clip(&name, 14),
                        Rect::new(r.x + 19.3, r.y + 104.0, r.w - 30.0, 34.0),
                        &TextStyle::new(17.0, white).semibold(),
                    );
                    p.text(
                        &clip(&ma, 18),
                        Rect::new(r.x + 19.3, r.y + 136.0, r.w - 30.0, 30.0),
                        &TextStyle::new(15.0, sub).medium(),
                    );
                }
                Sz::M => {
                    p.text(
                        &clip(&name, 22),
                        Rect::new(r.x + 156.0, r.cy() - 38.0, r.w - 176.0, 34.0),
                        &TextStyle::new(20.0, white).semibold(),
                    );
                    p.text(
                        &clip(&ma, 26),
                        Rect::new(r.x + 156.0, r.cy() - 8.0, r.w - 176.0, 30.0),
                        &TextStyle::new(16.0, sub).medium(),
                    );
                    p.icon(icon, Rect::centered(r.x + 170.0, r.cy() + 40.0, 28.0, 28.0), white);
                }
                Sz::L => {
                    p.text(
                        &clip(&name, 26),
                        Rect::new(r.x + 24.0, r.y + 266.0, r.w - 48.0, 40.0),
                        &TextStyle::new(24.0, white).semibold().center(),
                    );
                    p.text(
                        &clip(&ma, 34),
                        Rect::new(r.x + 24.0, r.y + 304.0, r.w - 48.0, 32.0),
                        &TextStyle::new(18.0, sub).medium().center(),
                    );
                    p.icon(icon, Rect::centered(r.cx(), r.y + 372.0, 40.0, 40.0), white);
                }
            }
        }
        Wid::Timer => {
            let (frac, big, lines) = match timer_state() {
                Some((left, total)) => (left / total.max(1) as f32, mmss(left), vec![String::from("Remaining")]),
                None => (
                    0.0,
                    String::from("\u{2013}"),
                    vec![String::from("No timer running"), String::from("Start one in Control Center")],
                ),
            };
            gauge_card(p, r, sz, "TIMER", orange, frac, &big, &lines);
        }
        Wid::World => {
            p.text(
                "WORLD CLOCK",
                Rect::new(r.x + 19.3, r.y + 6.0, r.w - 30.0, 40.0),
                &TextStyle::new(16.0, orange).semibold(),
            );
            let u = unsafe { GetSystemTime() };
            let um = u.wHour as i32 * 60 + u.wMinute as i32;
            let cities = [("UTC", 0), ("Mumbai", 330), ("Singapore", 480), ("Tokyo", 540)];
            let rowh = (r.h - 62.0) / 4.0;
            let fs = match sz {
                Sz::S => 16.0,
                Sz::M => 19.0,
                Sz::L => 24.0,
            };
            for (k, (name, off)) in cities.iter().enumerate() {
                let m = (um + off).rem_euclid(1440);
                let row = Rect::new(r.x + 22.0, r.y + 52.0 + k as f32 * rowh, r.w - 44.0, rowh);
                if k > 0 {
                    p.fill_rounded(Rect::new(row.x, row.y, row.w, 1.0), 0.5, Color::white(0.10));
                }
                p.text(name, row, &TextStyle::new(fs, white).medium());
                p.text(&format!("{:02}:{:02}", m / 60, m % 60), row, &TextStyle::new(fs, white).semibold().right());
            }
        }
        Wid::Month => {
            p.text(
                &format!("{} {}", MONTHS[(n.mo - 1) as usize], n.y),
                Rect::new(r.x + 19.3, r.y + 6.0, r.w - 30.0, 40.0),
                &TextStyle::new(16.0, red).semibold(),
            );
            month_grid(p, Rect::new(r.x + 16.0, r.y + 48.0, r.w - 32.0, r.h - 62.0), n);
        }
        Wid::Year => {
            let total = if is_leap(n.y) { 366 } else { 365 };
            let yd = year_day(n);
            let frac = yd as f32 / total as f32;
            gauge_card(
                p,
                r,
                sz,
                &format!("{}", n.y),
                red,
                frac,
                &format!("{}%", (frac * 100.0) as i32),
                &[format!("Day {yd} of {total}"), format!("{} days left", total - yd)],
            );
        }
        Wid::Uptime => {
            let secs = unsafe { GetTickCount64() } / 1000;
            let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
            let big = if d > 0 {
                format!("{d}d {h}h")
            } else if h > 0 {
                format!("{h}h {m}m")
            } else {
                format!("{m} min")
            };
            text_card(p, r, sz, "UPTIME", green, &big, &[String::from("Since the last restart")]);
        }
        Wid::Network => {
            let on = WIFI_ON.load(Ordering::Relaxed);
            let ssid = SSID.lock().map(|s| s.clone()).unwrap_or_default();
            let (big, line) = if on == 0 {
                (String::from("Wi-Fi Off"), String::from("Turned off"))
            } else if ssid.is_empty() {
                (String::from("Not Connected"), String::from("Wi-Fi"))
            } else {
                (ssid, String::from("Wi-Fi \u{b7} Connected"))
            };
            text_card(p, r, sz, "NETWORK", MONO, &big, &[line]);
        }
    }
    if edit {
        lay.hits.push((r, Hit::WTile(i)));
        edit_chrome(p, lay, r, 36.0, Hit::WRemove(i));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_clock_panel(
    p: &mut Painter,
    win_w: f32,
    hot: Option<Hit>,
    wids: &[(Wid, Sz)],
    edit: bool,
    battery: Option<(u8, bool)>,
    ram_sum: (u64, u64),
    lay: &mut Lay,
) {
    let white = Color::white(0.97);
    let gx = win_w - 447.4;
    // the notifications (grouped by app, dark cards), then the widgets under them
    let wy = 56.0 + crate::toasts::draw_center(p, gx, 56.0, 427.4) + 20.7;
    let n = now_local();
    let sizes: Vec<(usize, usize)> = wids.iter().map(|&(_, s)| wid_dims(s)).collect();
    let spots = pack(&sizes, 2, WD_ROWS);
    let mut bottom: f32 = wy - 20.0;
    for (i, spot) in spots.iter().enumerate() {
        let Some((col, row)) = *spot else { continue };
        let (w, h) = sizes[i];
        let r = Rect::new(
            gx + col as f32 * 224.7,
            wy + row as f32 * 224.0,
            w as f32 * 202.7 + (w - 1) as f32 * 22.0,
            h as f32 * 202.0 + (h - 1) as f32 * 22.0,
        );
        bottom = bottom.max(r.bottom());
        draw_wid(p, lay, i, wids[i].0, wids[i].1, r, edit, &n, battery, ram_sum);
    }
    let y = bottom + 20.0;
    let lit = |h: Hit| hot == Some(h);
    let end;
    if edit {
        let add = Rect::new(gx + 45.0, y, 160.0, 28.7);
        let done = Rect::new(gx + 222.7, y, 160.0, 28.7);
        pill(p, lay, add, "Add Widget", lit(Hit::AddWid), Hit::AddWid);
        pill(p, lay, done, "Done", lit(Hit::DoneW), Hit::DoneW);
        lay.add = add;
        p.text(
            "Click to resize \u{b7} Drag to move",
            Rect::new(gx, y + 34.0, 427.4, 24.0),
            &TextStyle::new(14.0, Color::white(0.5)).medium().center(),
        );
        end = y + 58.0;
    } else {
        pill(
            p,
            lay,
            Rect::new(win_w - 321.3, y, 136.0, 28.7),
            "Edit Widgets\u{2026}",
            lit(Hit::EditWidgets),
            Hit::EditWidgets,
        );
        let gear = Rect::new(win_w - 174.7, y, 29.3, 29.3);
        p.fill_circle(gear.cx(), gear.cy(), 14.65, Color::rgba(0.0, 0.0, 0.0, 0.30));
        rim(p, gear, 14.65);
        p.icon(Icon::Settings, gear.center_square(17.0), white);
        lay.hits.push((gear, Hit::Gear));
        end = y + 29.3;
    }
    lay.panel = Rect::new(gx, 56.0, 427.4, end - 56.0);
}

// -- data ------------------------------------------------------------------------------------------

/// Design capacity, full charge capacity (both in mWh) and charge cycles from the battery report of Windows
/// (0 for what it does not say). It is made into a file in the temp folder, read and removed.
fn battery_report() -> (u32, u32, u32) {
    let file = std::env::temp_dir().join("dynamic-notch-battery.html");
    let path = file.to_string_lossy().to_string();
    let _ = hidden_out("powercfg", &["/batteryreport", "/output", &path, "/duration", "1"]);
    let bytes = std::fs::read(&file).unwrap_or_default();
    let _ = std::fs::remove_file(&file);
    // (the report is UTF-8 on most versions and UTF-16 on some)
    let html = if bytes.len() > 2 && bytes[1] == 0 {
        let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&bytes).to_string()
    };
    let html = html.to_ascii_uppercase();
    // the first number after a label, with the tags skipped and the thousands commas dropped
    let after = |label: &str| -> u32 {
        let Some(i) = html.find(label) else { return 0 };
        let mut digits = String::new();
        let mut in_tag = false;
        for ch in html[i + label.len()..].chars().take(400) {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if in_tag => {}
                '0'..='9' => digits.push(ch),
                ',' if !digits.is_empty() => {}
                _ if !digits.is_empty() => break,
                _ => {}
            }
        }
        digits.parse().unwrap_or(0)
    };
    (after("FULL CHARGE CAPACITY"), after("DESIGN CAPACITY"), after("CYCLE COUNT"))
}

/// Run a program without a window and return what it printed.
fn hidden_out(prog: &str, args: &[&str]) -> Option<String> {
    std::process::Command::new(prog)
        .args(args)
        .creation_flags(0x0800_0000)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
}

/// The name of the Wi-Fi network this PC is joined to ("" when none; reads the English `netsh` output).
fn read_ssid() -> String {
    hidden_out("netsh", &["wlan", "show", "interfaces"])
        .and_then(|t| {
            t.lines()
                .map(str::trim)
                .find(|l| l.starts_with("SSID") && !l.starts_with("BSSID"))
                .map(|l| l.splitn(2, ':').nth(1).unwrap_or("").trim().to_string())
        })
        .unwrap_or_default()
}

/// The Wi-Fi networks in range, saved ones first (the saved ones are the ones that can be joined without a password).
fn read_nets() {
    let saved: Vec<String> = hidden_out("netsh", &["wlan", "show", "profiles"])
        .map(|t| {
            t.lines()
                .filter(|l| l.contains("User Profile"))
                .filter_map(|l| l.splitn(2, ':').nth(1))
                .map(|n| n.trim().to_string())
                .collect()
        })
        .unwrap_or_default();
    let mut nets: Vec<(String, bool)> = Vec::new();
    // and how each is secured (the lines under its name)
    let mut sec: Vec<(String, String, String)> = Vec::new();
    if let Some(t) = hidden_out("netsh", &["wlan", "show", "networks"]) {
        for l in t.lines().map(str::trim) {
            let val = || l.splitn(2, ':').nth(1).unwrap_or("").trim().to_string();
            if l.starts_with("SSID ") {
                let n = val();
                if !n.is_empty() && !nets.iter().any(|x| x.0 == n) {
                    let known = saved.contains(&n);
                    nets.push((n.clone(), known));
                    sec.push((n, String::new(), String::new()));
                }
            } else if l.starts_with("Authentication") {
                if let Some(s) = sec.last_mut().filter(|s| s.1.is_empty()) {
                    s.1 = val();
                }
            } else if l.starts_with("Encryption") {
                if let Some(s) = sec.last_mut().filter(|s| s.2.is_empty()) {
                    s.2 = val();
                }
            }
        }
    }
    if let Ok(mut g) = NET_SEC.lock() {
        *g = sec;
    }
    nets.sort_by_key(|n| !n.1);
    if let Ok(mut g) = NETS.lock() {
        *g = (true, nets);
    }
}

/// How a network in range is secured: "open", "wep", "wpa", "wpa2", "wpa3" or "enterprise" (from what `netsh`
/// said; "wpa2" when it did not say), and the cipher its profile needs.
fn net_auth(name: &str) -> (&'static str, &'static str) {
    let (a, e) = NET_SEC
        .lock()
        .ok()
        .and_then(|g| g.iter().find(|s| s.0 == name).map(|s| (s.1.to_ascii_lowercase(), s.2.to_ascii_lowercase())))
        .unwrap_or_default();
    let kind = if a.contains("enterprise") || a.contains("802.1x") {
        "enterprise"
    } else if a.contains("wpa3") {
        "wpa3"
    } else if a.contains("wpa2") {
        "wpa2"
    } else if a.starts_with("wpa") {
        "wpa"
    } else if a.contains("shared") || e.contains("wep") {
        "wep"
    } else if a.contains("open") {
        "open"
    } else {
        "wpa2"
    };
    let cipher = if e.contains("tkip") && !e.contains("ccmp") { "TKIP" } else { "AES" };
    (kind, cipher)
}

/// Saves a profile for a network that is not saved yet (with the password typed, when it has one) and joins it;
/// true once this PC is on it. A profile that does not get it joined (a wrong password) is taken away again.
fn join_new_network(name: &str, pw: &str) -> bool {
    let (kind, cipher) = net_auth(name);
    let esc = |s: &str| {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
    };
    let (auth, enc) = match kind {
        "open" => ("open", "none"),
        "wpa3" => ("WPA3SAE", "AES"),
        "wpa" => ("WPAPSK", cipher),
        "wep" => ("open", "WEP"),
        _ => ("WPA2PSK", cipher),
    };
    let key = if kind == "open" {
        String::new()
    } else {
        format!(
            "<sharedKey><keyType>{}</keyType><protected>false</protected><keyMaterial>{}</keyMaterial></sharedKey>",
            if kind == "wep" { "networkKey" } else { "passPhrase" },
            esc(pw)
        )
    };
    let xml = format!(
        "<?xml version=\"1.0\"?>\n<WLANProfile xmlns=\"http://www.microsoft.com/networking/WLAN/profile/v1\"><name>{n}</name><SSIDConfig><SSID><name>{n}</name></SSID></SSIDConfig><connectionType>ESS</connectionType><connectionMode>auto</connectionMode><MSM><security><authEncryption><authentication>{auth}</authentication><encryption>{enc}</encryption><useOneX>false</useOneX></authEncryption>{key}</security></MSM></WLANProfile>",
        n = esc(name)
    );
    // the profile goes through a file for a moment (netsh reads it from the folder it runs in, so a user name with
    // spaces does not matter); it is deleted right after
    let dir = std::env::temp_dir();
    let file = format!("dn_wifi_{}.xml", std::process::id());
    if std::fs::write(dir.join(&file), xml).is_err() {
        return false;
    }
    let added = std::process::Command::new("netsh")
        .args(["wlan", "add", "profile", &format!("filename={file}"), "user=current"])
        .current_dir(&dir)
        .creation_flags(0x0800_0000)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let _ = std::fs::remove_file(dir.join(&file));
    if !added {
        return false;
    }
    let _ = hidden_out("netsh", &["wlan", "connect", &format!("name={name}")]);
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(500));
        if read_ssid() == name {
            return true;
        }
    }
    let _ = hidden_out("netsh", &["wlan", "delete", "profile", &format!("name={name}")]);
    false
}

/// Close a program by its file name, and start it again when asked (on a worker thread).
fn stop_program(path: &str, again: bool) {
    let path = path.to_string();
    let _ = std::thread::Builder::new().name("bar-stop".into()).spawn(move || {
        let file = path.rsplit(['\\', '/']).next().unwrap_or("").to_string();
        if !file.to_ascii_lowercase().ends_with(".exe") {
            return;
        }
        let _ = hidden_out("taskkill", &["/IM", &file, "/F"]);
        if again {
            std::thread::sleep(Duration::from_millis(900));
            crate::sys::shell_open(&path);
        }
    });
}

/// The tray icons from `reg query ... NotifyIconSettings /s`: the hidden ones (all of them when none is hidden),
/// one per program, by name. Each is (name, program).
fn parse_tray(t: &str) -> Vec<(String, String)> {
    let mut all: Vec<(String, String, bool)> = Vec::new();
    let (mut path, mut tip, mut promoted) = (String::new(), String::new(), false);
    let mut flush = |path: &mut String, tip: &mut String, promoted: &mut bool| {
        if !path.is_empty() {
            all.push((std::mem::take(tip), std::mem::take(path), *promoted));
        }
        path.clear();
        tip.clear();
        *promoted = false;
    };
    let value = |l: &str| l.splitn(2, "REG_SZ").nth(1).map(|v| v.trim().to_string()).unwrap_or_default();
    for line in t.lines() {
        let l = line.trim();
        if l.starts_with("HKEY_") {
            flush(&mut path, &mut tip, &mut promoted);
        } else if l.starts_with("ExecutablePath") {
            path = value(l);
        } else if l.starts_with("InitialTooltip") {
            tip = value(l);
        } else if l.starts_with("IsPromoted") {
            promoted = l.ends_with("0x1");
        }
    }
    flush(&mut path, &mut tip, &mut promoted);
    let hidden: Vec<_> = all.iter().filter(|a| !a.2).cloned().collect();
    let pool = if hidden.is_empty() { all } else { hidden };
    let mut out: Vec<(String, String)> = Vec::new();
    for (tip, path, _) in pool {
        let file = path.rsplit(['\\', '/']).next().unwrap_or("").to_ascii_lowercase();
        if file.is_empty()
            || out.iter().any(|o| o.1.rsplit(['\\', '/']).next().unwrap_or("").eq_ignore_ascii_case(&file))
        {
            continue;
        }
        let stem = file.trim_end_matches(".exe");
        let name = if !tip.is_empty() && tip.chars().count() <= 40 { tip } else { pretty(stem) };
        out.push((name, path));
    }
    out.sort_by_key(|o| o.0.to_ascii_lowercase());
    out.truncate(14);
    out
}

/// A program path from the tray list with its folder written as a name between braces turned into the folder.
fn tray_path(p: &str) -> String {
    let p = p.trim();
    if let Some((guid, tail)) = p.strip_prefix('{').and_then(|r| r.split_once('}')) {
        let base = match guid.to_ascii_uppercase().as_str() {
            "7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E" => "C:\\Program Files (x86)".to_string(),
            "6D809377-6AF0-444B-8957-A3773F02200E" | "905E63B6-C1BF-494E-B29C-65B732D3D21A" => {
                "C:\\Program Files".to_string()
            }
            "1AC14E77-02E7-4E5D-B744-2EB1AE5198B7" => "C:\\Windows\\System32".to_string(),
            "F38BF404-1D43-42F2-9305-67DE0B28FC23" => "C:\\Windows".to_string(),
            "F1B32785-6FBA-4FCF-9D55-7B8E7F157091" => std::env::var("LOCALAPPDATA").unwrap_or_default(),
            "3EB685DB-65F9-4CF6-A03A-E3EF65729F3D" => std::env::var("APPDATA").unwrap_or_default(),
            _ => return p.to_string(),
        };
        return format!("{base}{tail}");
    }
    p.to_string()
}

/// Bring a program's window forward; when it has none, start it.
fn focus_or_launch(path: &str) {
    unsafe extern "system" fn cb(h: HWND, lp: LPARAM) -> BOOL {
        let st = &mut *(lp.0 as *mut (String, isize));
        let tool = (GetWindowLongPtrW(h, GWL_EXSTYLE) as u32) & WS_EX_TOOLWINDOW.0 != 0;
        if IsWindowVisible(h).as_bool() && !tool && GetWindowTextLengthW(h) > 0 {
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            let exe = crate::dock::exe_of(pid).to_ascii_lowercase();
            if exe.rsplit('\\').next() == Some(st.0.as_str()) {
                st.1 = h.0 as isize;
                return false.into();
            }
        }
        true.into()
    }
    let full = tray_path(path);
    let want = full.rsplit(['\\', '/']).next().unwrap_or("").to_ascii_lowercase();
    let mut st = (want, 0isize);
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut st as *mut _ as isize));
        if st.1 != 0 {
            let h = HWND(st.1 as *mut _);
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
            let _ = SetForegroundWindow(h);
            return;
        }
    }
    if std::path::Path::new(&full).exists() {
        crate::sys::shell_open(&full);
    }
}

/// How bright the screen is under each half of the bar (0 dark .. 1 light), from a row of points just inside the
/// top edge. The middle is left out: that is the notch.
unsafe fn sample_luma(px: (i32, i32, i32, i32), scale: f32, win_w: f32, notch_half: f32) -> (Option<f32>, Option<f32>) {
    let dc = GetDC(None);
    if dc.is_invalid() {
        return (None, None);
    }
    let mid = win_w * 0.5;
    let mut out = [None, None];
    for (side, slot) in out.iter_mut().enumerate() {
        let (a, b) = if side == 0 { (win_w * 0.03, mid - notch_half) } else { (mid + notch_half, win_w * 0.97) };
        if b <= a {
            continue;
        }
        let (mut sum, mut n) = (0.0f32, 0u32);
        for i in 0..8 {
            let x = px.0 + ((a + (b - a) * (i as f32 + 0.5) / 8.0) * scale) as i32;
            let c = GetPixel(dc, x, px.1 + 1).0;
            if c == 0xFFFF_FFFF {
                continue;
            }
            let (r, g, bl) = ((c & 0xFF) as f32, ((c >> 8) & 0xFF) as f32, ((c >> 16) & 0xFF) as f32);
            sum += (0.2126 * r + 0.7152 * g + 0.0722 * bl) / 255.0;
            n += 1;
        }
        if n > 0 {
            *slot = Some(sum / n as f32);
        }
    }
    ReleaseDC(None, dc);
    (out[0], out[1])
}

/// Processor and memory use of the whole computer in percent. The processor figure needs two looks, so it
/// keeps its old value on the first.
fn read_load(prev: &mut (u64, u64)) -> (i32, i32) {
    let mut cpu = CPU_PCT.load(Ordering::Relaxed);
    let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    if unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.is_ok() {
        let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        let (i, t) = (ft(idle), ft(kernel) + ft(user));
        let dt = t.saturating_sub(prev.1);
        if prev.1 > 0 && dt > 0 {
            cpu = ((1.0 - i.saturating_sub(prev.0) as f64 / dt as f64) * 100.0).round().clamp(0.0, 100.0) as i32;
        }
        *prev = (i, t);
    }
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let ram = if unsafe { GlobalMemoryStatusEx(&mut m) }.is_ok() {
        m.dwMemoryLoad as i32
    } else {
        RAM_PCT.load(Ordering::Relaxed)
    };
    (cpu, ram)
}

/// Whether the battery is charging, and the seconds it should last (None when Windows does not know).
fn power_extra() -> (bool, Option<u32>) {
    let mut s = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut s) }.is_err() {
        return (false, None);
    }
    let secs = if s.BatteryLifeTime == u32::MAX { None } else { Some(s.BatteryLifeTime) };
    (s.BatteryFlag & 8 != 0, secs)
}

/// "Sun Nov 22  18:42"
fn clock_text(h24: bool) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = unsafe { GetLocalTime() };
    let day = DAYS[(t.wDayOfWeek as usize).min(6)];
    let month = MONTHS[(t.wMonth as usize).clamp(1, 12) - 1];
    if h24 {
        format!("{day} {month} {}  {:02}:{:02}", t.wDay, t.wHour, t.wMinute)
    } else {
        let h = if t.wHour % 12 == 0 { 12 } else { t.wHour % 12 };
        format!("{day} {month} {}  {h}:{:02} {}", t.wDay, t.wMinute, if t.wHour < 12 { "AM" } else { "PM" })
    }
}

/// Percent and whether it is charging; None on a PC without a battery.
fn battery() -> Option<(u8, bool)> {
    let mut s = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut s) }.is_err() {
        return None;
    }
    if s.BatteryFlag == 128 || s.BatteryFlag == 255 || s.BatteryLifePercent > 100 {
        return None;
    }
    Some((s.BatteryLifePercent, s.ACLineStatus == 1))
}

/// The app in front: its name as the bar shows it, its program (lower case), what kind of app (1 = browser),
/// its window, and the letter for its input language. None while one of our own windows has the focus (the bar
/// keeps what it showed).
/// The program file of a process, asked for again only when the app in front is another process.
fn exe_cached(pid: u32) -> String {
    static LAST: Mutex<(u32, String)> = Mutex::new((0, String::new()));
    if let Ok(mut g) = LAST.lock() {
        if g.0 != pid || g.1.is_empty() {
            *g = (pid, crate::dock::exe_of(pid));
        }
        return g.1.clone();
    }
    crate::dock::exe_of(pid)
}

fn front_app() -> Option<(String, String, u8, isize, String)> {
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        let tid = GetWindowThreadProcessId(h, Some(&mut pid));
        if pid == std::process::id() {
            return None;
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(h, &mut cls).max(0) as usize;
        let class = String::from_utf16_lossy(&cls[..n.min(64)]);
        let desktop = matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd");
        let exe = exe_cached(pid);
        let stem = std::path::Path::new(&exe).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let low = stem.to_ascii_lowercase();
        let name = if desktop {
            "Finder".to_string()
        } else {
            match low.as_str() {
                "" => String::new(),
                "explorer" => "Finder".to_string(),
                "chrome" => "Google Chrome".to_string(),
                "msedge" => "Microsoft Edge".to_string(),
                "code" => "Visual Studio Code".to_string(),
                "applicationframehost" | "textinputhost" | "systemsettings" => title_of(h),
                _ => pretty(&stem),
            }
        };
        let name = if name.is_empty() { title_of(h) } else { name };
        if name.is_empty() {
            return None;
        }
        let browser =
            ["chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "krypton", "zephium", "arc", "thorium"]
                .iter()
                .any(|b| low.contains(b));
        let hkl = GetKeyboardLayout(tid);
        let lang = match hkl.0 as usize & 0x3FF {
            0x11 => "\u{3042}",
            0x04 => "\u{4E2D}",
            0x12 => "\u{D55C}",
            0x19 => "\u{042F}",
            _ => "A",
        };
        Some((name, low, browser as u8, h.0 as isize, lang.to_string()))
    }
}

fn title_of(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetWindowTextW(h, &mut buf) }.max(0) as usize;
    let t = String::from_utf16_lossy(&buf[..n.min(128)]);
    // long titles ("page - Browser") would push the menus away: keep the last part, which is the app
    match t.rsplit_once(" - ") {
        Some((_, last)) if !last.trim().is_empty() => last.trim().to_string(),
        _ => t.chars().take(24).collect(),
    }
}

/// "snipping-tool" -> "Snipping Tool"
fn pretty(stem: &str) -> String {
    stem.split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn key_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Press a key with its modifiers, then let them all go.
fn send_keys(ctrl: bool, shift: bool, alt: bool, win: bool, vk: u16) {
    let mut mods: Vec<u16> = Vec::new();
    if ctrl {
        mods.push(VK_CONTROL.0);
    }
    if shift {
        mods.push(VK_SHIFT.0);
    }
    if alt {
        mods.push(VK_MENU.0);
    }
    if win {
        mods.push(VK_LWIN.0);
    }
    let mut seq: Vec<INPUT> = mods.iter().map(|m| key_input(*m, false)).collect();
    seq.push(key_input(vk, false));
    seq.push(key_input(vk, true));
    seq.extend(mods.iter().rev().map(|m| key_input(*m, true)));
    unsafe {
        SendInput(&seq, size_of::<INPUT>() as i32);
    }
}

// -- the window ------------------------------------------------------------------------------------

fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(bar_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            CLASS,
            w!("Dynamic Notch Top Bar"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hinst.into()),
            None,
        )?;
        let no_round = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &no_round as *const _ as _,
            std::mem::size_of_val(&no_round) as u32,
        );
        let on = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_HOSTBACKDROPBRUSH, &on as *const _ as _, 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_EXCLUDED_FROM_PEEK, &on as *const _ as _, 4);
        let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &none as *const _ as _, 4);
        Ok(hwnd)
    }
}

extern "system" fn bar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(|| crate::window::with_app(|a| a.menubar_message(msg, wp, lp)).flatten());
    match r {
        Ok(Some(v)) => v,
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
