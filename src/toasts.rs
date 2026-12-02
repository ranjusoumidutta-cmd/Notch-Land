//! The macOS-style pop-ups under the top bar, drawn in the top bar's own window (so they get Windows' live blur and
//! cost no extra window):
//!
//! * the screenshot thumbnail: a new screenshot in Pictures\Screenshots slides in as a small card (click to open it).
//!
//! Nothing runs while nothing shows: frames are drawn only while a pop-up slides or fades, and a sleeping thread
//! wakes the bar once when a pop-up's time is up.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::gfx::image::{decode, ImageData};

use crate::gfx::{Icon, Painter, TextStyle};
use crate::util::{Color, Rect};

/// Posted to the top bar when a pop-up starts or its time is up: it draws again (and animates while needed).
pub const WM_TOAST: u32 = WM_APP + 0x3C2;

/// Slide or fade in, and out (seconds).
const IN: f32 = 0.30;
const OUT: f32 = 0.30;
/// How long the thumbnail stays (seconds).
const SHOT_HOLD: f32 = 5.0;

static BAR: AtomicIsize = AtomicIsize::new(0);
static SHOTS: Once = Once::new();

/// One pop-up's time line: when it came, and when it starts to go.
#[derive(Clone, Copy)]
struct Life {
    born: Instant,
    leave: Instant,
}

impl Life {
    fn new(hold: f32) -> Self {
        let born = Instant::now();
        Self { born, leave: born + Duration::from_secs_f32(IN + hold) }
    }
    /// 0 - 1: how much it is there (eased in and out); None once it is gone.
    fn k(&self) -> Option<f32> {
        let now = Instant::now();
        let t_in = now.duration_since(self.born).as_secs_f32() / IN;
        let t_out = if now > self.leave { now.duration_since(self.leave).as_secs_f32() / OUT } else { 0.0 };
        if t_out >= 1.0 {
            return None;
        }
        let a = ease(t_in.min(1.0));
        let b = 1.0 - ease(t_out);
        Some(a.min(b))
    }
    /// Sliding or fading right now (frames are needed).
    fn moving(&self) -> bool {
        let now = Instant::now();
        let since = now.duration_since(self.born).as_secs_f32();
        let after = if now > self.leave { now.duration_since(self.leave).as_secs_f32() } else { -1.0 };
        since < IN + 0.05 || (0.0..OUT + 0.05).contains(&after)
    }
}

fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

struct Shot {
    path: PathBuf,
    img: ImageData,
    life: Life,
}

static SHOT: Mutex<Option<Shot>> = Mutex::new(None);
/// Where the thumbnail was drawn last (for clicks), in dips.
static HITS: Mutex<Rect> = Mutex::new(Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 });

/// The top bar's window (it draws the pop-ups); the screenshot watcher starts with the first call.
pub fn set_bar(hwnd: HWND) {
    BAR.store(hwnd.0 as isize, Relaxed);
    SHOTS.call_once(|| {
        let _ = std::thread::Builder::new().name("screenshot-watch".into()).spawn(watch_shots);
    });
}

fn kick() {
    let h = BAR.load(Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_TOAST, WPARAM(0), LPARAM(0));
        }
    }
}

/// When the bar has to be woken again (a pop-up's time is up), and whether the small timer thread runs.
static WAKES: Mutex<Vec<Instant>> = Mutex::new(Vec::new());
static TIMER_ON: AtomicBool = AtomicBool::new(false);

/// Wakes the bar once more when a pop-up's time is up (so nothing has to draw while it just stays). One small
/// thread serves all of them and ends when nothing is waiting.
fn kick_at(when: Instant) {
    if let Ok(mut w) = WAKES.lock() {
        w.push(when);
    }
    if TIMER_ON.swap(true, Relaxed) {
        return;
    }
    let started = std::thread::Builder::new().name("toast-timer".into()).spawn(|| loop {
        std::thread::sleep(Duration::from_millis(50));
        let now = Instant::now();
        let (due, left) = match WAKES.lock() {
            Ok(mut w) => {
                let before = w.len();
                w.retain(|t| *t > now);
                (w.len() < before, !w.is_empty())
            }
            Err(_) => (false, false),
        };
        if due {
            kick();
        }
        if !left {
            TIMER_ON.store(false, Relaxed);
            // a wake added in this very moment keeps the thread
            let more = WAKES.lock().map(|w| !w.is_empty()).unwrap_or(false);
            if more && !TIMER_ON.swap(true, Relaxed) {
                continue;
            }
            break;
        }
    });
    if started.is_err() {
        TIMER_ON.store(false, Relaxed);
    }
}

/// The macOS 27 volume (0) / brightness (1) pop-up: the level it goes to, the level it shows (it fills in and out smoothly),
/// muted, its time line, and when it was last drawn.
struct Hud {
    kind: u8,
    /// The output device's name (the capsule shows no title; kept for the mixer).
    #[allow(dead_code)]
    title: String,
    target: f32,
    shown: f32,
    muted: bool,
    life: Life,
    tick: Instant,
    /// How much the slider's glass knob shows (it grows in and out) and where it is going; how much the mute slash shows.
    knob: f32,
    knob_to: f32,
    slash: f32,
    /// How far the knob has melted into glass (only while it is dragged).
    lift: f32,
}

static HUD: Mutex<Option<Hud>> = Mutex::new(None);
/// Where it was drawn last (for clicks), in dips, and whether a click on it asked for the mixer.
static HUD_HIT: Mutex<Rect> = Mutex::new(Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 });
/// The glass style of each piece `draw` returned (the pop-up has the Control Center's frosted glass).
static STYLES: Mutex<Vec<u8>> = Mutex::new(Vec::new());
/// How long the pop-up stays after the last change (seconds).
const HUD_HOLD: f32 = 1.6;

/// The volume (`kind` 0) or the brightness (1) changed: the macOS pop-up shows it (or, already showing, follows it).
pub fn hud(kind: u8, frac: f32, muted: bool, title: &str) {
    let frac = if frac.is_finite() { frac.clamp(0.0, 1.0) } else { 0.0 };
    let now = Instant::now();
    let leave;
    {
        let Ok(mut g) = HUD.lock() else { return };
        match g.as_mut() {
            Some(h) if h.kind == kind && h.life.k().is_some() => {
                // (while its slider is dragged, the drag sets the level)
                if !HUD_DRAG.load(Relaxed) {
                    h.target = frac;
                    h.muted = muted;
                }
                if !title.is_empty() {
                    h.title = title.to_string();
                }
                // (still on screen: it stays longer; while it was going, it comes back)
                if now > h.life.leave {
                    h.life = Life::new(HUD_HOLD);
                } else {
                    h.life.leave = now + Duration::from_secs_f32(HUD_HOLD);
                }
            }
            _ => {
                *g = Some(Hud {
                    kind,
                    title: if title.is_empty() { "Volume".to_string() } else { title.to_string() },
                    target: frac,
                    shown: frac,
                    muted,
                    life: Life::new(HUD_HOLD),
                    tick: now,
                    knob: 0.0,
                    knob_to: 0.0,
                    lift: 0.0,
                    slash: if muted || frac < 0.005 { 1.0 } else { 0.0 },
                });
            }
        }
        leave = g.as_ref().map(|h| h.life.leave).unwrap_or(now);
    }
    kick();
    kick_at(leave);
    kick_at(leave + Duration::from_secs_f32(OUT + 0.02));
}

/// The glass style of each piece the last `draw` returned.
pub fn glass_styles() -> Vec<u8> {
    STYLES.lock().map(|g| g.clone()).unwrap_or_default()
}

fn hud_alive() -> bool {
    HUD.lock().map(|g| g.as_ref().is_some_and(|h| h.life.k().is_some())).unwrap_or(false)
}

fn hud_moving() -> bool {
    HUD.lock()
        .map(|g| {
            g.as_ref().is_some_and(|h| {
                h.life.moving()
                    || (h.target - h.shown).abs() > 0.002
                    || (h.knob - h.knob_to).abs() > 0.004
                    || (h.lift - if HUD_DRAG.load(Relaxed) { 1.0 } else { 0.0 }).abs() > 0.004
                    || (h.slash - if h.muted || h.shown < 0.005 { 1.0 } else { 0.0 }).abs() > 0.004
            })
        })
        .unwrap_or(false)
}

/// Draws the pop-up (right under the bar, at its right end) and adds its piece of glass: the Control Center's liquid glass
/// (only its edge warps, no drawn rim), the icon on the left (its waves follow the level) and one bar that fills along. Over
/// it the bar's glass knob grows in (drag it, or scroll).
fn draw_hud(p: &mut Painter, win_w: f32, y: f32, glass: &mut Vec<(Rect, f32, f32)>, styles: &mut Vec<u8>) -> Rect {
    let Ok(mut g) = HUD.lock() else { return Rect::default() };
    let Some(h) = g.as_mut() else { return Rect::default() };
    let now = Instant::now();
    let (w, hh) = (430.0, 90.0);
    let full = Rect::new(win_w - 16.0 - w, y, w, hh);
    // (over it, being dragged, or with the mixer open: it stays)
    let over = crate::gfx::pointer().is_some_and(|(px, py)| full.contains(px, py));
    let dragging = HUD_DRAG.load(Relaxed);
    if (over || dragging || mixer_alive()) && now < h.life.leave + Duration::from_secs_f32(OUT * 0.5) {
        h.life.leave = h.life.leave.max(now + Duration::from_secs_f32(0.8));
        kick_at(h.life.leave + Duration::from_secs_f32(OUT + 0.02));
    }
    let Some(k) = h.life.k() else {
        *g = None;
        return Rect::default();
    };
    // the bar fills along, the knob grows in and out, and the slash fades, all smoothly
    let dt = now.duration_since(h.tick).as_secs_f32().min(0.05);
    h.tick = now;
    h.shown += (h.target - h.shown) * (1.0 - (-dt / 0.07).exp());
    if (h.target - h.shown).abs() < 0.002 {
        h.shown = h.target;
    }
    h.knob_to = if over || dragging { 1.0 } else { 0.0 };
    h.knob = ease_to(h.knob, h.knob_to, dt, 0.09);
    let slash_to = if h.muted || h.shown < 0.005 { 1.0 } else { 0.0 };
    h.slash = ease_to(h.slash, slash_to, dt, 0.08);
    h.lift = ease_to(h.lift, if dragging { 1.0 } else { 0.0 }, dt, 0.10);
    // (it hardly grows: the glass forms in place, its warp growing as it comes and fading as it goes)
    let s = 0.96 + 0.04 * k;
    let r = Rect::centered(full.cx(), full.cy(), w * s, hh * s);
    let rad = r.h * 0.5;
    glass.push((r, rad, k));
    // the Control Center's liquid glass: its edge warp, with the light, clear blur and rich colour
    styles.push(8 | 0x80);
    let base = p.alpha;
    p.alpha = base * k;
    // (the clear look: the glass lifts what is behind a touch, with a hairline edge)
    if crate::menubar::clear_glass() {
        crate::menubar::glass_skin(p, r, rad);
    } else if crate::menubar::thick_glass() {
        // (the thick look's rim with the clear look off too)
        crate::menubar::thick_rim(p, r, rad);
    }
    // the icon on the left: its waves (or the sun's rays) follow the level
    let cy = r.cy();
    let level = if h.muted { 0.0 } else { h.shown };
    let ir = Rect::centered(r.x + 52.0 * s, cy, 38.0 * s, 38.0 * s);
    for (dy, c) in [(1.2, Color::black(0.22)), (0.0, Color::white(0.97))] {
        let ir = ir.translate(0.0, dy);
        if h.kind == 1 {
            sun_glyph(p, ir, level, c);
        } else {
            speaker_glyph(p, ir, level, h.slash, c);
        }
    }
    // one bar that fills along
    let x0 = r.x + 98.0 * s;
    let track = Rect::new(x0, cy - 4.5 * s, r.right() - 40.0 * s - x0, 9.0 * s);
    p.fill_rounded(track.expand(1.0), track.h * 0.5 + 1.0, Color::black(0.14));
    crate::modules::widgets::knob_show(h.knob);
    crate::modules::widgets::glass_slider(
        p,
        track,
        level,
        h.lift,
        Color::white(0.97),
        Color::white(0.30),
        (40.0 * s, 28.0 * s),
        Color::rgba(0.20, 0.20, 0.21, 0.92),
    );
    p.alpha = base;
    if let Ok(mut z) = HUD_ZONES.lock() {
        *z = (r, track.inset_xy(-6.0, -18.0), if h.kind == 0 { vec![ir.expand(8.0)] } else { Vec::new() }, h.kind);
    }
    r
}

/// `v` moved toward `to` over `dt` seconds (time constant `tau`), landing on it once close.
fn ease_to(v: f32, to: f32, dt: f32, tau: f32) -> f32 {
    let n = v + (to - v) * (1.0 - (-dt / tau).exp());
    if (to - n).abs() < 0.004 {
        to
    } else {
        n
    }
}

/// `c` with its opacity times `a`.
fn faded(c: Color, a: f32) -> Color {
    Color::rgba(c.r, c.g, c.b, c.a * a.clamp(0.0, 1.0))
}

/// 0 → 1 smoothly as `x` goes from `a` to `b`.
fn smooth(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// A filled speaker whose three waves grow and fade in with `level` (0 - 1), and a slash that fades in with `slash`.
fn speaker_glyph(p: &mut Painter, r: Rect, level: f32, slash: f32, c: Color) {
    let u = r.w.min(r.h) / 24.0;
    let (ox, oy) = (r.cx() - 12.0 * u, r.cy() - 12.0 * u);
    let at = |x: f32, y: f32| (ox + x * u, oy + y * u);
    let pts = [at(2.0, 9.0), at(6.5, 9.0), at(11.5, 4.8), at(11.5, 19.2), at(6.5, 15.0), at(2.0, 15.0)];
    if let Some(g) = p.path(|b| b.rounded_poly(&pts, 1.4 * u)) {
        p.fill_geometry(&g, faded(c, p.alpha));
    }
    let (cx, cy) = at(12.0, 12.0);
    let quiet = 1.0 - slash;
    for (i, (rr, from)) in [(4.2f32, 0.0f32), (7.4, 0.33), (10.6, 0.66)].iter().enumerate() {
        let wv = if i == 0 { smooth(0.0, 0.06, level) } else { smooth(*from, from + 0.12, level) } * quiet;
        if wv < 0.01 {
            continue;
        }
        let rad = rr * u * (0.88 + 0.12 * wv);
        p.arc(cx, cy, rad, std::f32::consts::FRAC_PI_2 - 0.8, 1.6, 1.9 * u, faded(c, wv));
    }
    if slash > 0.01 {
        let (x0, y0) = at(3.0, 3.5);
        let (x1, y1) = at(3.0 + 18.0 * slash, 3.5 + 17.0 * slash);
        p.line(x0, y0, x1, y1, 2.0 * u, faded(c, slash));
    }
}

/// A sun whose disc and rays grow with `level` (0 - 1).
fn sun_glyph(p: &mut Painter, r: Rect, level: f32, c: Color) {
    let u = r.w.min(r.h) / 24.0;
    let (cx, cy) = (r.cx(), r.cy());
    p.fill_circle(cx, cy, (3.6 + 0.9 * level) * u, c);
    let r0 = (6.2 + 0.6 * level) * u;
    let r1 = r0 + (1.4 + 2.4 * level) * u;
    let rc = faded(c, 0.55 + 0.45 * level);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::FRAC_PI_4;
        let (sx, sy) = (a.sin(), -a.cos());
        p.line(cx + sx * r0, cy + sy * r0, cx + sx * r1, cy + sy * r1, 1.9 * u, rc);
    }
}

/// Where the pop-up is: the card, its slider's track, its speaker icons (volume only), and its kind.
static HUD_ZONES: Mutex<(Rect, Rect, Vec<Rect>, u8)> =
    Mutex::new((Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 }, Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 }, Vec::new(), 0));
/// The pop-up's slider is being dragged.
static HUD_DRAG: AtomicBool = AtomicBool::new(false);
/// What the pop-ups asked the app for: a volume, a brightness (percent), the next output.
static WANT_VOLUME: Mutex<Option<f32>> = Mutex::new(None);
static WANT_BRIGHT: Mutex<Option<u8>> = Mutex::new(None);
static WANT_NEXT: AtomicBool = AtomicBool::new(false);

/// A volume the pop-ups asked for (once).
pub fn take_volume() -> Option<f32> {
    WANT_VOLUME.lock().ok().and_then(|mut g| g.take())
}

/// A brightness (percent) the pop-ups asked for (once).
pub fn take_brightness() -> Option<u8> {
    WANT_BRIGHT.lock().ok().and_then(|mut g| g.take())
}

/// The pop-up's speaker icon asked for the next output (once).
pub fn take_next_output() -> bool {
    WANT_NEXT.swap(false, Relaxed)
}

/// The pop-up's slider was set to `v`: it shows it at once, and the app is asked for it (the brightness only when let go).
fn hud_set(v: f32, send_brightness: bool) {
    let v = v.clamp(0.0, 1.0);
    let kind = if let Ok(mut g) = HUD.lock() {
        match g.as_mut() {
            Some(h) => {
                h.target = v;
                h.shown = v;
                h.muted = false;
                h.kind
            }
            None => return,
        }
    } else {
        return;
    };
    if kind == 0 {
        if let Ok(mut g) = WANT_VOLUME.lock() {
            *g = Some(v);
        }
    } else if send_brightness {
        if let Ok(mut g) = WANT_BRIGHT.lock() {
            *g = Some((v * 100.0).round() as u8);
        }
    }
    kick();
}

/// The left button went down at (x, y) (dips) over the pop-ups: on the slider it starts dragging, on a speaker icon it asks for
/// the next output, on the floating mixer it does what that row does, elsewhere on the pop-up it opens (or closes) the floating
/// mixer. True when it was over a pop-up.
fn press(x: f32, y: f32) -> bool {
    if mixer_press(x, y) {
        return true;
    }
    let (card, track, icons, _) = HUD_ZONES.lock().map(|g| g.clone()).unwrap_or_default();
    if !hud_alive() || card.w <= 0.0 || !card.contains(x, y) {
        return false;
    }
    if icons.iter().any(|r| r.contains(x, y)) {
        WANT_NEXT.store(true, Relaxed);
        return true;
    }
    if track.contains(x, y) {
        HUD_DRAG.store(true, Relaxed);
        hud_set((x - track.x - 6.0) / (track.w - 12.0).max(1.0), false);
        return true;
    }
    toggle_mixer();
    true
}

/// The pointer moved to (x, y) with the button down: a dragged slider follows. True while something is dragged.
pub fn drag_to(x: f32, _y: f32) -> bool {
    if HUD_DRAG.load(Relaxed) {
        let (_, track, _, _) = HUD_ZONES.lock().map(|g| g.clone()).unwrap_or_default();
        hud_set((x - track.x - 6.0) / (track.w - 12.0).max(1.0), false);
        return true;
    }
    mixer_drag(x)
}

/// Something on the pop-ups is being dragged (the bar keeps the mouse until it is let go).
pub fn dragging() -> bool {
    HUD_DRAG.load(Relaxed) || MIX_DRAG.load(Relaxed) != 0
}

/// The left button came up: a dragged slider is let go (the brightness is set now).
pub fn release() {
    if HUD_DRAG.swap(false, Relaxed) {
        let v = HUD.lock().ok().and_then(|g| g.as_ref().map(|h| h.target)).unwrap_or(0.0);
        hud_set(v, true);
    }
    mixer_release();
}

/// The wheel (or the trackpad) turned by `delta` at (x, y) over the pop-up: its level steps. True when it was over it.
pub fn wheel(x: f32, y: f32, delta: f32) -> bool {
    let (card, ..) = HUD_ZONES.lock().map(|g| g.clone()).unwrap_or_default();
    if !hud_alive() || !card.contains(x, y) {
        return false;
    }
    let v = HUD.lock().ok().and_then(|g| g.as_ref().map(|h| h.target)).unwrap_or(0.0);
    hud_set(v + delta / 120.0 * 0.02, true);
    true
}

// -- the floating Sound mixer ----------------------------------------------------------------------------------------------------

/// The floating mixer: the outputs (id, name, the default), the programs (key, name, level, muted, picture), its time line,
/// and when the pointer left it.
struct MixerCard {
    outputs: Vec<(String, String, bool, f32)>,
    apps: Vec<(String, String, f32, bool, Option<ImageData>)>,
    life: Life,
    away: Option<Instant>,
    /// How much each slider's glass knob shows (0 the master, then the apps), where each is going, and the last frame.
    knob: [f32; 10],
    knob_to: [f32; 10],
    tick: Instant,
}

static MIXER: Mutex<Option<MixerCard>> = Mutex::new(None);
static MIX_THREAD: AtomicBool = AtomicBool::new(false);
/// What can be clicked on it (drawn last): the card, the master slider's track, the outputs' rows, the programs' tracks.
static MIX_ZONES: Mutex<(Rect, Rect, Vec<Rect>, Vec<Rect>)> = Mutex::new((
    Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 },
    Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 },
    Vec::new(),
    Vec::new(),
));
/// What is being dragged on it: 0 nothing, 1 the master volume, 2 + n the program n.
static MIX_DRAG: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// A program's volume waiting to be set (the setter thread takes the newest), and whether that thread runs.
static MIX_SET: Mutex<Option<(String, f32)>> = Mutex::new(None);
static SETTER_ON: AtomicBool = AtomicBool::new(false);

fn mixer_alive() -> bool {
    MIXER.lock().map(|g| g.as_ref().is_some_and(|m| m.life.k().is_some())).unwrap_or(false)
}

fn mixer_moving() -> bool {
    MIXER
        .lock()
        .map(|g| {
            g.as_ref().is_some_and(|m| {
                m.life.moving() || m.knob.iter().zip(m.knob_to.iter()).any(|(a, b)| (a - b).abs() > 0.004)
            })
        })
        .unwrap_or(false)
}

/// Opens the floating mixer (an open one stays open).
pub fn open_mixer() {
    let open = MIXER
        .lock()
        .map(|g| g.as_ref().is_some_and(|m| m.life.k().is_some() && Instant::now() < m.life.leave))
        .unwrap_or(false);
    if !open {
        toggle_mixer();
    }
}

/// Opens the floating mixer (or, open, closes it). A thread reads the outputs and the programs while it is open.
fn toggle_mixer() {
    if let Ok(mut g) = MIXER.lock() {
        match g.as_mut() {
            Some(m) if m.life.k().is_some() && Instant::now() < m.life.leave => {
                m.life.leave = Instant::now();
                kick_at(Instant::now() + Duration::from_secs_f32(OUT + 0.02));
                kick();
                return;
            }
            _ => {
                *g = Some(MixerCard {
                    outputs: Vec::new(),
                    apps: Vec::new(),
                    life: Life::new(3600.0),
                    away: None,
                    knob: [0.0; 10],
                    knob_to: [0.0; 10],
                    tick: Instant::now(),
                })
            }
        }
    }
    kick();
    if MIX_THREAD.swap(true, Relaxed) {
        return;
    }
    let started = std::thread::Builder::new().name("sound-mixer".into()).spawn(|| loop {
        if !mixer_alive() {
            MIX_THREAD.store(false, Relaxed);
            break;
        }
        let outs = crate::modules::osd::outputs();
        let apps = crate::modules::mixer::snapshot();
        if let Ok(mut g) = MIXER.lock() {
            if let Some(m) = g.as_mut() {
                // (an output being dragged keeps the level it is being dragged to)
                let dd = MIX_DRAG.load(Relaxed);
                let held_dev = if dd >= 100 { m.outputs.get(dd - 100).map(|o| (o.0.clone(), o.3)) } else { None };
                m.outputs = outs;
                if let Some((id, v)) = held_dev {
                    if let Some(o) = m.outputs.iter_mut().find(|o| o.0 == id) {
                        o.3 = v;
                    }
                }
                // (a program being dragged keeps the level it is being dragged to)
                let d = MIX_DRAG.load(Relaxed);
                let held: Option<(String, f32)> =
                    if d >= 2 { m.apps.get(d - 2).map(|a| (a.0.clone(), a.2)) } else { None };
                m.apps = apps;
                if let Some((key, v)) = held {
                    if let Some(a) = m.apps.iter_mut().find(|a| a.0 == key) {
                        a.2 = v;
                    }
                }
            }
        }
        kick();
        std::thread::sleep(Duration::from_millis(1500));
    });
    if started.is_err() {
        MIX_THREAD.store(false, Relaxed);
    }
}

/// A program's volume is set (by the setter thread, the newest value only).
fn set_app(key: String, v: f32) {
    if let Ok(mut g) = MIX_SET.lock() {
        *g = Some((key, v));
    }
    if SETTER_ON.swap(true, Relaxed) {
        return;
    }
    let started = std::thread::Builder::new().name("sound-mixer-set".into()).spawn(|| loop {
        let job = MIX_SET.lock().ok().and_then(|mut g| g.take());
        match job {
            Some((key, v)) => match key.strip_prefix("dev:") {
                Some(id) => crate::modules::osd::set_output_volume(id, v),
                None => crate::modules::mixer::set_app_level(&key, v),
            },
            None => {
                SETTER_ON.store(false, Relaxed);
                break;
            }
        }
    });
    if started.is_err() {
        SETTER_ON.store(false, Relaxed);
    }
}

fn mixer_press(x: f32, y: f32) -> bool {
    if !mixer_alive() {
        return false;
    }
    let (card, _, outs, apps) = MIX_ZONES.lock().map(|g| g.clone()).unwrap_or_default();
    if card.w <= 0.0 || !card.contains(x, y) {
        return false;
    }
    if MIX_SETTINGS.lock().map(|r| r.contains(x, y)).unwrap_or(false) {
        crate::sys::shell_open("ms-settings:sound");
        return true;
    }
    if MIX_QUIT.lock().map(|r| r.contains(x, y)).unwrap_or(false) {
        WANT_QUIT.store(true, Relaxed);
        return true;
    }
    // an output's circle: it is used
    if let Some(i) = outs.iter().position(|r| r.contains(x, y)) {
        let id = MIXER.lock().ok().and_then(|mut g| {
            g.as_mut().and_then(|m| {
                let id = m.outputs.get(i).map(|o| o.0.clone());
                if id.is_some() {
                    for (n, o) in m.outputs.iter_mut().enumerate() {
                        o.2 = n == i;
                    }
                }
                id
            })
        });
        if let Some(id) = id {
            crate::modules::osd::use_output(id);
            kick();
        }
        return true;
    }
    // an output's slider, an app's slider: dragging starts
    let devs = MIX_DEVS.lock().map(|g| g.clone()).unwrap_or_default();
    if let Some(i) = devs.iter().position(|r| r.contains(x, y)) {
        MIX_DRAG.store(100 + i, Relaxed);
        mixer_drag(x);
        return true;
    }
    if let Some(i) = apps.iter().position(|r| r.contains(x, y)) {
        MIX_DRAG.store(2 + i, Relaxed);
        mixer_drag(x);
        return true;
    }
    // an output's name: it is used
    if let Some(i) = outs.iter().position(|r| r.contains(x, y)) {
        let id = MIXER.lock().ok().and_then(|mut g| {
            g.as_mut().and_then(|m| {
                let id = m.outputs.get(i).map(|o| o.0.clone());
                if id.is_some() {
                    for (n, o) in m.outputs.iter_mut().enumerate() {
                        o.2 = n == i;
                    }
                }
                id
            })
        });
        if let Some(id) = id {
            crate::modules::osd::use_output(id);
            kick();
        }
    }
    true
}

fn mixer_drag(x: f32) -> bool {
    let d = MIX_DRAG.load(Relaxed);
    if d < 2 {
        return false;
    }
    // (2 + n: the app n; 100 + n: the output n)
    let track = if d >= 100 {
        MIX_DEVS.lock().ok().and_then(|g| g.get(d - 100).copied())
    } else {
        MIX_ZONES.lock().ok().and_then(|g| g.3.get(d - 2).copied())
    }
    .unwrap_or_default();
    let v = ((x - track.x - 6.0) / (track.w - 12.0).max(1.0)).clamp(0.0, 1.0);
    let key = MIXER.lock().ok().and_then(|mut g| {
        g.as_mut().and_then(|m| {
            if d >= 100 {
                m.outputs.get_mut(d - 100).map(|o| {
                    o.3 = v;
                    format!("dev:{}", o.0)
                })
            } else {
                m.apps.get_mut(d - 2).map(|a| {
                    a.2 = v;
                    a.3 = false;
                    a.0.clone()
                })
            }
        })
    });
    if let Some(key) = key {
        set_app(key, v);
    }
    kick();
    true
}

fn mixer_release() {
    MIX_DRAG.store(0, Relaxed);
}

/// Draws the floating mixer (under the pop-up, at the bar's right end) and adds its piece of glass: a heading with how many
/// apps play sound, each app with its own slider, the outputs (each with its own volume, a tick on the one in use; click one to
/// use it), "Sound Settings…" and "Quit".
fn draw_mixer(p: &mut Painter, win_w: f32, y: f32, glass: &mut Vec<(Rect, f32, f32)>, styles: &mut Vec<u8>) -> Rect {
    let Ok(mut g) = MIXER.lock() else { return Rect::default() };
    let Some(m) = g.as_mut() else { return Rect::default() };
    let Some(k) = m.life.k() else {
        *g = None;
        return Rect::default();
    };
    // macOS's per-app mixer: a big pill for each app (the pill is its slider: a grey fill up to its level, its icon, its
    // name and its level on top), the same for the outputs, on clear liquid glass
    let w = 430.0;
    let (pill_h, gap) = (50.0, 8.0);
    let row = pill_h + gap;
    let apps_n = m.apps.len().min(5);
    let devs_n = m.outputs.len().min(4);
    let apps_h = if apps_n == 0 { 40.0 } else { row * apps_n as f32 };
    let devs_h = if devs_n == 0 { 40.0 } else { row * devs_n as f32 };
    let h = 62.0 + apps_h + 36.0 + devs_h + 6.0 + 32.0 + 32.0 + 10.0;
    let full = Rect::new(win_w - 16.0 - w, y, w, h);
    // it closes a moment after the pointer leaves it
    let now = Instant::now();
    let over = crate::gfx::pointer().is_some_and(|(px, py)| full.expand(10.0).contains(px, py));
    if over || MIX_DRAG.load(Relaxed) != 0 {
        m.away = None;
    } else {
        let since = *m.away.get_or_insert(now);
        if now.duration_since(since).as_secs_f32() > 1.5 && now < m.life.leave {
            m.life.leave = now;
            kick_at(now + Duration::from_secs_f32(OUT + 0.02));
        }
    }
    m.tick = now;
    // (like the pop-up, it hardly grows: its glass forms in place)
    let s = 0.97 + 0.03 * k;
    let r = Rect::new(full.cx() - w * s * 0.5, y, w * s, h * s);
    let rad = 24.0 * s;
    glass.push((r, rad, k));
    styles.push(8);
    let base = p.alpha;
    p.alpha = base * k;
    if crate::menubar::clear_glass() {
        crate::menubar::glass_skin(p, r, rad);
    } else {
        p.fill_rounded(r, rad, Color::rgba(0.0, 0.0, 0.0, 0.22));
        // (the thick look's rim with the clear look off too)
        if crate::menubar::thick_glass() {
            crate::menubar::thick_rim(p, r, rad);
        }
    }
    let x = r.x + 14.0 * s;
    let iw = r.w - 28.0 * s;
    let title = TextStyle::new(18.0 * s, Color::white(0.98)).semibold();
    let sub = TextStyle::new(13.0 * s, Color::white(0.55)).medium();
    let name_st = TextStyle::new(17.0 * s, Color::white(0.97)).semibold();
    let pct_st = TextStyle::new(15.0 * s, Color::white(0.80)).semibold().right();
    let grey = TextStyle::new(13.0 * s, Color::white(0.55)).medium().right();
    let item = TextStyle::new(15.0 * s, Color::white(0.94)).medium();
    let faint = TextStyle::new(14.0 * s, Color::white(0.50)).medium();
    let pt = crate::gfx::pointer();
    let hot = |t: Rect| pt.is_some_and(|(px, py)| t.contains(px, py));
    // one pill: a dark track, a grey fill from the left up to the level (straight at its end), and what it is on top
    let pill = |p: &mut Painter, t: Rect, level: f32| {
        let pr = t.h * 0.5;
        p.fill_rounded(t, pr, Color::black(0.42));
        if level > 0.004 {
            let fw = 6.0 * s + level.clamp(0.0, 1.0) * (t.w - 12.0 * s);
            // (full fills the whole pill, its round end too)
            let fw = if level >= 0.995 { t.w } else { fw };
            p.push_clip(Rect::new(t.x, t.y, fw, t.h));
            p.fill_rounded(t, pr, Color::white(0.24));
            p.pop_clip();
        }
    };
    p.text("Sound", Rect::new(x, r.y + 12.0 * s, iw, 24.0 * s), &title);
    let n = m.apps.len();
    let playing = match n {
        0 => "No apps playing audio".to_string(),
        1 => "1 app playing audio".to_string(),
        _ => format!("{n} apps playing audio"),
    };
    p.text(&playing, Rect::new(x, r.y + 36.0 * s, iw, 18.0 * s), &sub);
    let mut cy = r.y + 62.0 * s;
    let mut app_zones = Vec::new();
    if m.apps.is_empty() {
        p.text("No apps are playing sound", Rect::new(x, cy, iw, 40.0 * s), &faint);
        cy += 40.0 * s;
    }
    for (_, name, level, muted, img) in m.apps.iter().take(5) {
        let t = Rect::new(x, cy, iw, pill_h * s);
        let lv = if *muted { 0.0 } else { *level };
        pill(p, t, lv);
        let ir = Rect::new(t.x + 13.0 * s, t.cy() - 14.0 * s, 28.0 * s, 28.0 * s);
        match img {
            // (the dock's own picture for the app when it has one, otherwise the launcher's clear glass icon)
            Some(im) if crate::dock::is_plain_icon(im.id) => clear_app(p, ir, im),
            Some(im) => p.image(im, ir, 7.0 * s, 1.0),
            None => {
                p.fill_rounded(ir, 7.0 * s, Color::white(0.14));
                p.icon(Icon::Volume, ir.inset(6.0 * s), Color::white(0.9));
            }
        }
        p.text(name, Rect::new(ir.right() + 12.0 * s, t.y, t.w - 130.0 * s, t.h), &name_st);
        p.text(&format!("{:.0}%", lv * 100.0), Rect::new(t.right() - 90.0 * s, t.y, 74.0 * s, t.h), &pct_st);
        app_zones.push(t);
        cy += row * s;
    }
    // the outputs: "Output" and the one in use, then a pill for each (the circle at its end uses it)
    p.text("Output", Rect::new(x, cy + 4.0 * s, iw * 0.4, 24.0 * s), &item);
    let cur = m.outputs.iter().find(|o| o.2).map(|o| format!("Default: {}", o.1)).unwrap_or_default();
    p.text(&cur, Rect::new(x + iw * 0.35, cy + 5.0 * s, iw * 0.65, 22.0 * s), &grey);
    cy += 36.0 * s;
    let mut name_rows = Vec::new();
    let mut dev_zones = Vec::new();
    if m.outputs.is_empty() {
        p.text("Looking for outputs…", Rect::new(x, cy, iw, 40.0 * s), &faint);
        cy += 40.0 * s;
    }
    for (_, name, on, level) in m.outputs.iter().take(4) {
        let t = Rect::new(x, cy, iw, pill_h * s);
        pill(p, t, *level);
        let lname = name.to_lowercase();
        let ic = if lname.contains("head") || lname.contains("buds") || lname.contains("airpods") {
            Icon::Headphones
        } else {
            Icon::Volume
        };
        let ir = Rect::new(t.x + 13.0 * s, t.cy() - 14.0 * s, 28.0 * s, 28.0 * s);
        p.fill_rounded(ir, 7.0 * s, Color::white(0.14));
        p.icon(ic, ir.inset(6.0 * s), Color::white(0.92));
        p.text(name, Rect::new(ir.right() + 12.0 * s, t.y, t.w - 170.0 * s, t.h), &name_st);
        let use_r = Rect::centered(t.right() - 26.0 * s, t.cy(), 24.0 * s, 24.0 * s);
        p.text(&format!("{:.0}%", level * 100.0), Rect::new(use_r.x - 78.0 * s, t.y, 70.0 * s, t.h), &pct_st);
        if *on {
            p.fill_circle(use_r.cx(), use_r.cy(), 11.0 * s, Color::white(0.95));
            p.icon(Icon::Check, use_r.inset(6.0 * s), Color::black(0.85));
        } else {
            p.stroke_circle(
                use_r.cx(),
                use_r.cy(),
                10.0 * s,
                1.5 * s,
                Color::white(if hot(use_r) { 0.85 } else { 0.5 }),
            );
        }
        name_rows.push(use_r.expand(4.0 * s));
        dev_zones.push(t);
        cy += row * s;
    }
    cy += 6.0 * s;
    // "Sound Settings…" (Windows' sound settings) and "Quit"
    let set_row = Rect::new(r.x + 6.0 * s, cy, r.w - 12.0 * s, 32.0 * s);
    let quit_row = Rect::new(r.x + 6.0 * s, cy + 32.0 * s, r.w - 12.0 * s, 32.0 * s);
    for (row, label) in [(set_row, "Sound Settings…"), (quit_row, "Quit Dynamic Notch")] {
        if hot(row) {
            p.fill_rounded(row, 9.0 * s, Color::white(0.10));
        }
        p.text(label, Rect::new(x, row.y, iw, row.h), &item);
    }
    p.alpha = base;
    if let Ok(mut z) = MIX_ZONES.lock() {
        *z = (r, Rect::default(), name_rows, app_zones);
    }
    if let Ok(mut z) = MIX_DEVS.lock() {
        *z = dev_zones;
    }
    if let Ok(mut z) = MIX_SETTINGS.lock() {
        *z = set_row;
    }
    if let Ok(mut z) = MIX_QUIT.lock() {
        *z = quit_row;
    }
    r
}

/// An app with no picture of its own (only Windows' icon), as the launcher shows it: a squircle of dark clear glass with
/// a light rim, the icon on it as frosted clear glass.
fn clear_app(p: &mut Painter, r: Rect, img: &ImageData) {
    let rad = r.w * 0.24;
    if let Some(g) = p.path(|b| b.smooth_rounded_rect(r, rad)) {
        p.fill_geometry_vgrad(
            &g,
            r.y,
            r.bottom(),
            &[(0.0, Color::rgba(0.17, 0.17, 0.19, 0.62)), (1.0, Color::rgba(0.07, 0.07, 0.08, 0.72))],
        );
    }
    p.stroke_rounded_lit_corners(r.inset(0.6), (rad - 0.6).max(0.0), 1.2, &CLEAR_RIM);
    p.image(&crate::dock::clear_icon(img), r.inset(r.w * 0.17), 0.0, 0.95);
}

/// The light rim of a clear app icon (as the launcher's).
const CLEAR_RIM: [(f32, Color); 5] = [
    (0.0, Color::rgba(1.0, 1.0, 1.0, 0.70)),
    (0.22, Color::rgba(1.0, 1.0, 1.0, 0.32)),
    (0.5, Color::rgba(1.0, 1.0, 1.0, 0.16)),
    (0.78, Color::rgba(1.0, 1.0, 1.0, 0.30)),
    (1.0, Color::rgba(1.0, 1.0, 1.0, 0.62)),
];

/// Where each output's slider is on the floating mixer, and where "Quit" is.
static MIX_DEVS: Mutex<Vec<Rect>> = Mutex::new(Vec::new());
static MIX_QUIT: Mutex<Rect> = Mutex::new(Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 });
/// "Quit" was clicked on the floating mixer.
static WANT_QUIT: AtomicBool = AtomicBool::new(false);

/// "Quit" was clicked on the floating mixer (once).
pub fn take_quit() -> bool {
    WANT_QUIT.swap(false, Relaxed)
}

/// Where "Sound Settings…" is on the floating mixer.
static MIX_SETTINGS: Mutex<Rect> = Mutex::new(Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 });

/// A pop-up is on screen (the bar's window then takes in the corner where they show).
pub fn active() -> bool {
    SHOT.lock().map(|g| g.as_ref().is_some_and(|s| s.life.k().is_some())).unwrap_or(false)
        || hud_alive()
        || mixer_alive()
}

/// A pop-up is sliding or fading (the bar draws every frame until it stops).
pub fn moving() -> bool {
    SHOT.lock().map(|g| g.as_ref().is_some_and(|s| s.life.moving())).unwrap_or(false) || hud_moving() || mixer_moving()
}

/// The part of the bar's window the pop-ups can use: the right end, down to here (dips).
pub fn zone(win_w: f32) -> Rect {
    Rect::new(win_w - 480.0, 0.0, 480.0, 900.0)
}

/// A click at (x, y) in the bar's window (dips): the thumbnail opens the screenshot. True when it was on it.
pub fn click(x: f32, y: f32) -> bool {
    // (the volume or brightness pop-up and the floating mixer)
    if press(x, y) {
        return true;
    }
    let shot = HITS.lock().map(|g| *g).unwrap_or_default();
    if shot.w > 0.0 && shot.contains(x, y) {
        if let Ok(mut g) = SHOT.lock() {
            if let Some(s) = g.take() {
                crate::sys::shell_open(&s.path.to_string_lossy());
            }
        }
        kick();
        return true;
    }
    false
}

/// Draws the thumbnail (dips, under a bar `bar_h` tall) and returns the pieces of live blur they need: rectangle,
/// corner radius, opacity.
pub fn draw(p: &mut Painter, win_w: f32, bar_h: f32) -> Vec<(Rect, f32, f32)> {
    let mut glass = Vec::new();
    let mut styles: Vec<u8> = Vec::new();
    let base = p.alpha;
    let y = bar_h + 8.0;
    let mut hit = Rect::default();
    // -- the volume / brightness pop-up (the screenshot thumbnail goes under it while it shows)
    let hud_r = draw_hud(p, win_w, y, &mut glass, &mut styles);
    if let Ok(mut g) = HUD_HIT.lock() {
        *g = hud_r;
    }
    let y = if hud_r.h > 0.0 { hud_r.bottom() + 10.0 } else { y };
    let mix_r = draw_mixer(p, win_w, y, &mut glass, &mut styles);
    let y = if mix_r.h > 0.0 { mix_r.bottom() + 10.0 } else { y };
    // -- the screenshot thumbnail ------------------------------------------------------------------
    if let Ok(g) = SHOT.lock() {
        if let Some(s) = g.as_ref() {
            if let Some(k) = s.life.k() {
                let iw = s.img.width.max(1) as f32;
                let ih = s.img.height.max(1) as f32;
                let w = 220.0;
                let h = (w * ih / iw).clamp(90.0, 180.0);
                let r = Rect::new(win_w - w - 14.0 + 60.0 * (1.0 - k), y, w, h);
                glass.push((r, 12.0, k));
                styles.push(0);
                p.alpha = base * k;
                p.fill_rounded(r, 12.0, Color::rgba(0.0, 0.0, 0.0, 0.35));
                // the picture, fitted inside (its whole width), with a thin white edge
                let fit = if ih / iw > h / w {
                    let fw = h * iw / ih;
                    Rect::new(r.cx() - fw * 0.5, r.y, fw, h)
                } else {
                    let fh = w * ih / iw;
                    Rect::new(r.x, r.cy() - fh * 0.5, w, fh)
                };
                p.push_clip(r);
                p.image(&s.img, fit, 12.0, 1.0);
                p.pop_clip();
                p.stroke_rounded(r.inset(0.5), 11.5, 1.0, Color::white(0.55));
                hit = r;
            }
        }
    }
    p.alpha = base;
    if let Ok(mut g) = HITS.lock() {
        *g = hit;
    }
    if let Ok(mut g) = STYLES.lock() {
        *g = styles;
    }
    glass
}

/// The top of the panel under the clock: notifications show in the notch, so it only says there are none here
/// (as before). Returns the height used (dips).
pub fn draw_center(p: &mut Painter, x: f32, y: f32, w: f32) -> f32 {
    p.text("No Notifications", Rect::new(x, y, w, 40.0), &TextStyle::new(18.0, Color::white(0.97)).semibold().center());
    40.0
}

// -- the screenshot watcher -------------------------------------------------------------------------

/// The folders Windows saves screenshots in (Win+Print Screen and the Snipping Tool): Pictures\Screenshots, also
/// the OneDrive one.
fn shot_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    for var in ["USERPROFILE", "OneDrive"] {
        if let Some(base) = std::env::var_os(var) {
            let d = PathBuf::from(base).join("Pictures").join("Screenshots");
            if d.is_dir() && !v.contains(&d) {
                v.push(d);
            }
        }
    }
    v
}

/// Every 1.5 s: did a screenshot folder change? Then the newest picture (from the last few seconds) is shown.
fn watch_shots() {
    let dirs = shot_dirs();
    if dirs.is_empty() {
        return;
    }
    let stamp = |d: &PathBuf| std::fs::metadata(d).and_then(|m| m.modified()).ok();
    let mut last: Vec<Option<SystemTime>> = dirs.iter().map(stamp).collect();
    let mut shown: Option<PathBuf> = None;
    loop {
        std::thread::sleep(Duration::from_millis(1500));
        for (k, d) in dirs.iter().enumerate() {
            let now = stamp(d);
            if now == last[k] {
                continue;
            }
            last[k] = now;
            let Some(path) = newest_picture(d) else { continue };
            if shown.as_ref() == Some(&path) {
                continue;
            }
            // a picture that is still being written may not open yet: a few tries
            for _ in 0..5 {
                if let Some(img) = std::fs::read(&path).ok().and_then(|b| decode(&b, 480)) {
                    if let Ok(mut g) = SHOT.lock() {
                        let life = Life::new(SHOT_HOLD);
                        kick_at(life.leave);
                        *g = Some(Shot { path: path.clone(), img, life });
                    }
                    kick();
                    break;
                }
                std::thread::sleep(Duration::from_millis(300));
            }
            shown = Some(path);
        }
    }
}

/// The newest .png or .jpg in the folder, if it was made in the last 15 seconds.
fn newest_picture(dir: &PathBuf) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        if !matches!(ext.as_str(), "png" | "jpg" | "jpeg") {
            continue;
        }
        let Ok(t) = e.metadata().and_then(|m| m.modified()) else { continue };
        if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
            best = Some((t, p));
        }
    }
    let (t, p) = best?;
    let fresh = SystemTime::now().duration_since(t).map(|d| d.as_secs() < 15).unwrap_or(true);
    fresh.then_some(p)
}
