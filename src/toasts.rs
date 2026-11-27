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
use crate::gfx::{Painter, TextStyle};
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

/// A pop-up is on screen (the bar's window then takes in the corner where they show).
pub fn active() -> bool {
    SHOT.lock().map(|g| g.as_ref().is_some_and(|s| s.life.k().is_some())).unwrap_or(false)
}

/// A pop-up is sliding or fading (the bar draws every frame until it stops).
pub fn moving() -> bool {
    SHOT.lock().map(|g| g.as_ref().is_some_and(|s| s.life.moving())).unwrap_or(false)
}

/// The part of the bar's window the pop-ups can use: the right end, down to here (dips).
pub fn zone(win_w: f32) -> Rect {
    Rect::new(win_w - 420.0, 0.0, 420.0, 400.0)
}

/// A click at (x, y) in the bar's window (dips): the thumbnail opens the screenshot. True when it was on it.
pub fn click(x: f32, y: f32) -> bool {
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
    let base = p.alpha;
    let y = bar_h + 8.0;
    let mut hit = Rect::default();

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
