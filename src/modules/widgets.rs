//! Small reusable UI pieces for the settings, Wi-Fi, Bluetooth, Gemini and
//! notes pages: a single-line text field, a switch, a segmented control, a
//! slider and a selectable chip. Everything is immediate mode, like `Ui`.

use super::Key;
use crate::gfx::{Painter, TextStyle};
use crate::sys::clip;
use crate::ui::{rect_key, Ui};
use crate::util::{palette, Color, Rect, SendHwnd};

// ---------------------------------------------------------------------------
// Text field
// ---------------------------------------------------------------------------

pub struct TextField {
    chars: Vec<char>,
    caret: usize,
    select_all: bool,
    max: usize,
    masked: bool,
    outline: bool,
}

impl TextField {
    pub fn new(max: usize) -> Self {
        Self { chars: Vec::new(), caret: 0, select_all: false, max, masked: false, outline: true }
    }

    /// Draw without the hairline border (a flat filled field).
    pub fn flat(mut self) -> Self {
        self.outline = false;
        self
    }

    /// Show bullets instead of the text (API keys, passwords).
    pub fn masked(mut self) -> Self {
        self.masked = true;
        self
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn set(&mut self, s: &str) {
        self.chars = s.chars().filter(|c| !c.is_control()).take(self.max).collect();
        self.caret = self.chars.len();
        self.select_all = false;
    }

    pub fn clear(&mut self) {
        self.chars.clear();
        self.caret = 0;
        self.select_all = false;
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    fn insert(&mut self, s: &str) {
        if self.select_all {
            self.clear();
        }
        for c in s.chars().map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c }).filter(|c| !c.is_control()) {
            if self.chars.len() < self.max {
                self.chars.insert(self.caret, c);
                self.caret += 1;
            }
        }
    }

    /// Feed a key press. Returns true when Enter was pressed.
    pub fn key(&mut self, key: Key, hwnd: SendHwnd) -> bool {
        match key {
            Key::Char(c) => {
                let mut b = [0u8; 4];
                self.insert(c.encode_utf8(&mut b));
            }
            Key::Backspace => {
                if self.select_all {
                    self.clear();
                } else if self.caret > 0 {
                    self.caret -= 1;
                    self.chars.remove(self.caret);
                }
            }
            Key::Delete => {
                if self.select_all {
                    self.clear();
                } else if self.caret < self.chars.len() {
                    self.chars.remove(self.caret);
                }
            }
            Key::Left => {
                self.select_all = false;
                self.caret = self.caret.saturating_sub(1);
            }
            Key::Right => {
                self.select_all = false;
                self.caret = (self.caret + 1).min(self.chars.len());
            }
            Key::Home => {
                self.select_all = false;
                self.caret = 0;
            }
            Key::End => {
                self.select_all = false;
                self.caret = self.chars.len();
            }
            Key::SelectAll => self.select_all = !self.chars.is_empty(),
            Key::Paste => {
                if let Some(t) = clip::get_text(hwnd.hwnd()) {
                    self.insert(&t);
                }
            }
            Key::Copy | Key::Cut => {
                if !self.masked && self.select_all && !self.chars.is_empty() {
                    clip::set_text(hwnd.hwnd(), &self.text());
                    if key == Key::Cut {
                        self.clear();
                    }
                }
            }
            Key::Enter { .. } => return true,
            Key::Up | Key::Down | Key::Tab | Key::Escape | Key::Menu => {}
        }
        false
    }

    /// Draw the field. Returns true when it was clicked (the caller then
    /// gives it focus and asks the shell for keyboard input).
    pub fn draw(&mut self, ui: &mut Ui, r: Rect, hint: &str, accent: Color, focused: bool) -> bool {
        self.draw_round(ui, r, hint, accent, focused, 10.0)
    }

    /// A field with no box: just the text (at `size`) and its caret. Returns true when clicked.
    pub fn draw_bare(&mut self, ui: &mut Ui, r: Rect, hint: &str, focused: bool, size: f32) -> bool {
        if ui.hovered(r) {
            ui.hot = true;
        }
        let clicked = ui.clicked(r);
        let st = TextStyle::new(size, palette::TEXT);
        let shown: String = if self.masked { "•".repeat(self.chars.len()) } else { self.text() };
        if shown.is_empty() {
            ui.p.text(hint, r, &st.color(palette::TEXT_FAINT));
        }
        let before: String =
            if self.masked { "•".repeat(self.caret) } else { self.chars[..self.caret].iter().collect() };
        let (cx, _) = ui.p.measure(&before, &st);
        let shift = (cx - r.w + 4.0).max(0.0);
        ui.p.push_clip(r);
        if !shown.is_empty() {
            let (tw, _) = ui.p.measure(&shown, &st);
            if self.select_all && focused {
                ui.p.fill_rounded(
                    Rect::new(r.x - shift, r.cy() - size * 0.65, tw, size * 1.3),
                    4.0,
                    Color::white(0.25),
                );
            }
            ui.p.text(&shown, Rect::new(r.x - shift, r.y, tw + 20.0, r.h), &st);
        }
        if focused {
            ui.p.fill_rect(Rect::new(r.x + cx - shift, r.cy() - size * 0.6, 1.6, size * 1.2), Color::white(0.95));
        }
        ui.p.pop_clip();
        clicked
    }

    /// Same, with a custom corner radius (pass half the height for a pill).
    pub fn draw_round(&mut self, ui: &mut Ui, r: Rect, hint: &str, _accent: Color, focused: bool, radius: f32) -> bool {
        ui.p.fill_rounded(r, radius, Color::white(0.08));
        if self.outline {
            ui.p.stroke_rounded(r.inset(0.5), radius, 1.0, Color::white(if focused { 0.35 } else { 0.10 }));
        }
        if ui.hovered(r) {
            ui.hot = true;
        }
        let clicked = ui.clicked(r);
        let tr = r.inset_xy((radius * 0.75).clamp(10.0, 18.0), 0.0);
        let st = TextStyle::new(13.0, palette::TEXT);
        let shown: String = if self.masked { "•".repeat(self.chars.len()) } else { self.text() };
        if shown.is_empty() {
            ui.p.text(hint, tr, &st.color(palette::TEXT_FAINT));
        }
        let before: String =
            if self.masked { "•".repeat(self.caret) } else { self.chars[..self.caret].iter().collect() };
        let (cx, _) = ui.p.measure(&before, &st);
        let shift = (cx - tr.w + 4.0).max(0.0);
        ui.p.push_clip(tr);
        if !shown.is_empty() {
            let (tw, _) = ui.p.measure(&shown, &st);
            if self.select_all && focused {
                ui.p.fill_rounded(Rect::new(tr.x - shift, r.cy() - 9.0, tw, 18.0), 4.0, Color::white(0.25));
            }
            ui.p.text(&shown, Rect::new(tr.x - shift, tr.y, tw + 20.0, tr.h), &st);
        }
        if focused {
            ui.p.fill_rect(Rect::new(tr.x + cx - shift, r.cy() - 8.0, 1.6, 16.0), Color::white(0.95));
        }
        ui.p.pop_clip();
        clicked
    }
}

// ---------------------------------------------------------------------------
// Switch, segmented control, slider, chip
// ---------------------------------------------------------------------------

/// The macOS 27 switch centered in `r`: a blue track when on and a white capsule knob (Alcove: black and white).
/// Returns true when `r` was clicked. The knob moves like Apple's Liquid Glass: it lifts into a glass lens while
/// it is held or moving, springs across (a touch past and back) and settles back into the white capsule.
pub fn switch(ui: &mut Ui, r: Rect, on: bool, _accent: Color) -> bool {
    // (the Wi-Fi menu's switch, everywhere: its shape, scaled down to fit the room it is given, so it is never cut off)
    let tw = r.w.clamp(30.0, 54.0);
    let k = tw / 54.0;
    let track = Rect::centered(r.cx(), r.cy(), tw, 26.0 * k);
    let trr = track.h * 0.5;
    if ui.hovered(r) {
        ui.hot = true;
    }
    let key = rect_key(r, "switch");
    let target = if on { 1.0 } else { 0.0 };
    // (a firm spring: it hardly runs past the end, so nothing flickers as it settles)
    let pos = ui.spring(key, target, 0.40, 0.86);
    let t = pos.clamp(0.0, 1.0);
    // the same blue as the top bar's switches
    let on_col = GLASS_BLUE;
    let off_col = Color::rgba(1.0, 1.0, 1.0, 0.20);
    ui.p.fill_rounded(track, trr, off_col.lerp(on_col, t));
    ui.glow(track, trr);
    if t < 0.98 {
        ui.p.stroke_rounded(track.inset(0.5), trr, 1.0, Color::white(0.08 * (1.0 - t)));
    }
    // the knob turns into glass while it is held and for a moment after each flip, then settles back into white
    let since = flip_age(key, on);
    if since < 0.7 {
        ui.animate();
    }
    let lift_to = if ui.pressed(r) || since < 0.32 { 1.0 } else { 0.0 };
    let lift = ui.spring(rect_key(r, "switch-lift"), lift_to, 0.22, 1.0);
    // the track as it looks under the glass (its colour over the dark panel)
    let under = Color::rgba(0.27, 0.27, 0.29, 1.0).lerp(on_col, t);
    glass_knob(ui.p, track, pos, lift, under, (32.0 * k, 21.0 * k), 2.5 * k, PANEL_BEHIND);
    ui.clicked(r)
}

thread_local! {
    /// Each switch: whether it was last on, and when it was flipped.
    static FLIPS: std::cell::RefCell<std::collections::HashMap<u64, (bool, Option<std::time::Instant>)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Seconds since the switch `key` was last flipped (a long time when it never was while showing).
fn flip_age(key: u64, on: bool) -> f32 {
    FLIPS.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() > 512 {
            m.clear();
        }
        let e = m.entry(key).or_insert((on, None));
        if e.0 != on {
            *e = (on, Some(std::time::Instant::now()));
        }
        e.1.map_or(9.0, |a| a.elapsed().as_secs_f32())
    })
}

/// Apple's Liquid Glass switch knob. At rest a solid white capsule; while `lift` (0 - 1) is up it grows and turns
/// into real glass: what lies under it (the track `tr`, its colour as it looks `under`) is seen through it like
/// through a lens. `pos` (0 off - 1 on; a little past either end while it springs) places it on the track; `base`
/// is its size at rest and `pad` its gap from the track's ends; `behind` is roughly what the panel behind the
/// switch looks like (the glass covers what is under it and shows it bent, so it needs to know).
#[allow(clippy::too_many_arguments)]
pub fn glass_knob(
    p: &mut Painter<'_>,
    tr: Rect,
    pos: f32,
    lift: f32,
    under: Color,
    base: (f32, f32),
    pad: f32,
    behind: Color,
) {
    let x0 = tr.x + pad + base.0 * 0.5;
    let x1 = tr.right() - pad - base.0 * 0.5;
    let sc = p.scale.max(0.5);
    let trr = tr.h * 0.5;
    let scene = |x: f32, y: f32| -> [f32; 4] {
        let c = (0.5 - rr_sdf(x, y, tr, trr) * sc).clamp(0.0, 1.0);
        [under.r * c, under.g * c, under.b * c, c]
    };
    knob_at(p, x0 + (x1 - x0) * pos, tr.cy(), base, lift, &SWITCH_GLASS, behind, under, &scene);
}

/// Apple's Liquid Glass slider: a thin track, filled with `fill` up to `frac` (0 - 1) and `empty` after it, and a
/// white capsule knob at the end of the fill that lifts into real glass while it is held (`lift` 0 - 1): the track
/// and its fill are seen through it, magnified and bent at its rim. `base` is the knob's size at rest; `behind` is
/// roughly what the panel behind the slider looks like.
#[allow(clippy::too_many_arguments)]
pub fn glass_slider(
    p: &mut Painter<'_>,
    track: Rect,
    frac: f32,
    lift: f32,
    fill: Color,
    empty: Color,
    base: (f32, f32),
    behind: Color,
) {
    let f = frac.clamp(0.0, 1.0);
    let th = track.h;
    let rr = th * 0.5;
    let filled = Rect::new(track.x, track.y, (track.w * f).max(th.min(track.w)), th);
    p.fill_rounded(track, rr, empty);
    p.fill_rounded(filled, rr, fill);
    let sc = p.scale.max(0.5);
    let scene = |x: f32, y: f32| -> [f32; 4] {
        let ce = (0.5 - rr_sdf(x, y, track, rr) * sc).clamp(0.0, 1.0) * empty.a;
        let cf = (0.5 - rr_sdf(x, y, filled, rr) * sc).clamp(0.0, 1.0) * fill.a;
        let k = 1.0 - cf;
        [fill.r * cf + empty.r * ce * k, fill.g * cf + empty.g * ce * k, fill.b * cf + empty.b * ce * k, cf + ce * k]
    };
    // (only while the pointer is over the slider or it is dragged: it grows in from a little smaller as it shows)
    let show = KNOB_SHOW.with(|k| k.replace(0.0)).max(lift).clamp(0.0, 1.0);
    if show < 0.01 {
        return;
    }
    let s = show * show * (3.0 - 2.0 * show);
    let a0 = p.alpha;
    p.alpha = a0 * s;
    let base = (base.0 * (0.6 + 0.4 * s), base.1 * (0.6 + 0.4 * s));
    // (jelly: stretched out while it moves forward, squeezed while it moves back, wobbling back after)
    let (jx, jy) = jelly(track, track.x + track.w * f, lift);
    let base = (base.0 * jx, base.1 * jy);
    knob_at(p, track.x + track.w * f, track.cy(), base, lift, &SLIDER_GLASS, behind, fill, &scene);
    p.alpha = a0;
}

thread_local! {
    /// Each slider's jelly: where its knob was, the stretch, how fast the stretch changes, when it was last drawn, its
    /// smoothed speed, which way it last moved (1 forward, -1 back) and when.
    #[allow(clippy::type_complexity)]
    static JELLY: std::cell::RefCell<Vec<(i64, f32, f32, f32, std::time::Instant, f32, f32, std::time::Instant)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A slider's knob is still stretched or wobbling (keep drawing).
pub fn jelly_moving() -> bool {
    JELLY.with(|j| {
        j.borrow().iter().any(|e| (e.2.abs() > 0.003 || e.3.abs() > 0.05) && e.4.elapsed().as_secs_f32() < 0.5)
    })
}

/// How far a knob being dragged forward stretches (1 = twice as wide), and how far one dragged back squeezes.
const JELLY_FWD: f32 = 0.5;
const JELLY_BACK: f32 = 0.5;
/// How long after the knob last moved it still counts as being dragged that way (the pointer's moves come in steps).
const JELLY_HOLD: f32 = 0.11;

/// How much the knob of the slider on `track` is stretched (across, down) now that it is at `x`, `lift` showing whether
/// it is held. While it is dragged forward it stays stretched out (up to twice as wide, more the faster it goes), while
/// it is dragged back it stays squeezed (down to half as wide); once it stops, or is let go, it springs back to its shape
/// and wobbles like jelly.
fn jelly(track: Rect, x: f32, lift: f32) -> (f32, f32) {
    let key = ((track.y * 4.0).round() as i64) * 1_000_000 + (track.x * 4.0).round() as i64;
    let now = std::time::Instant::now();
    let shape = |d: f32| (1.0 + d, 1.0 / (1.0 + d).max(0.4).sqrt());
    JELLY.with(|j| {
        let mut j = j.borrow_mut();
        j.retain(|e| e.4.elapsed().as_secs_f32() < 5.0);
        let Some(e) = j.iter_mut().find(|e| e.0 == key) else {
            j.push((key, x, 0.0, 0.0, now, 0.0, 0.0, now));
            return (1.0, 1.0);
        };
        let dt = now.duration_since(e.4).as_secs_f32();
        e.4 = now;
        if dt <= 0.0005 {
            return shape(e.2);
        }
        // (it was not drawn for a while (hidden): start again from here, without a jump)
        if dt > 0.12 {
            e.1 = x;
            e.2 = 0.0;
            e.3 = 0.0;
            e.5 = 0.0;
            return (1.0, 1.0);
        }
        let dt = dt.min(0.05);
        // how fast the knob moves (points a second, forward positive), smoothed over the pointer's steps
        let v = (x - e.1) / dt;
        let moved = (x - e.1).abs() > 0.05;
        e.1 = x;
        if moved {
            e.6 = v.signum();
            e.7 = now;
            e.5 += (v.abs() - e.5) * (dt / 0.06).min(1.0);
        }
        let held = lift > 0.5;
        let going = held && now.duration_since(e.7).as_secs_f32() < JELLY_HOLD;
        if !going {
            e.5 *= (1.0 - dt / 0.08).max(0.0);
        }
        // (held stretched while it is dragged: most of the stretch at once, the rest as it goes faster)
        let amount = if going { (0.55 + 0.45 * (e.5 / 900.0).min(1.0)).min(1.0) } else { 0.0 };
        let target = if e.6 >= 0.0 { JELLY_FWD * amount } else { -JELLY_BACK * amount };
        // (a soft spring, in small steps so it stays steady: quick to stretch, then it overshoots and wobbles back)
        let steps = (dt / 0.004).ceil().max(1.0) as i32;
        let h = dt / steps as f32;
        for _ in 0..steps {
            e.3 += ((target - e.2) * 420.0 - e.3 * 11.0) * h;
            e.2 += e.3 * h;
        }
        e.2 = e.2.clamp(-0.6, 1.3);
        shape(e.2)
    })
}

thread_local! {
    /// While a window with live glass draws (the menu bar): the lifted knobs (rectangle, corner radius, how far up), so
    /// it can put real glass under them. Their own drawing then leaves the stand-in panel colour out.
    static LIVE_KNOBS: std::cell::RefCell<Option<Vec<(Rect, f32, f32)>>> = const { std::cell::RefCell::new(None) };
}

/// The knobs drawn from now on get real glass under them; `live_knobs_take` hands them over.
pub fn live_knobs_begin() {
    LIVE_KNOBS.with(|k| *k.borrow_mut() = Some(Vec::new()));
}

/// The lifted knobs drawn since `live_knobs_begin` (and knobs are drawn the usual way again).
pub fn live_knobs_take() -> Vec<(Rect, f32, f32)> {
    LIVE_KNOBS.with(|k| k.borrow_mut().take().unwrap_or_default())
}

fn live_knob(k: Rect, rad: f32, e: f32) -> bool {
    LIVE_KNOBS.with(|l| match l.borrow_mut().as_mut() {
        Some(v) => {
            v.push((k, rad, e));
            true
        }
        None => false,
    })
}

thread_local! {
    /// How much the next slider's knob shows (0 - 1), set just before `glass_slider` (see `knob_show`).
    static KNOB_SHOW: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
}

/// How much the knob of the slider drawn next shows (0 hidden - 1 shown): the knob shows while the pointer is over
/// its slider or it is dragged, otherwise only the line shows (Apple's minimal look).
pub fn knob_show(v: f32) {
    KNOB_SHOW.with(|k| k.set(v));
}

/// Signed distance from a point to a rounded rectangle (below 0 inside), in the same units.
fn rr_sdf(x: f32, y: f32, r: Rect, rr: f32) -> f32 {
    let qx = (x - r.cx()).abs() - r.w * 0.5 + rr;
    let qy = (y - r.cy()).abs() - r.h * 0.5 + rr;
    let (ax, ay) = (qx.max(0.0), qy.max(0.0));
    (ax * ax + ay * ay).sqrt() + qx.max(qy).min(0.0) - rr
}

/// How a knob turns into glass: how much it grows (its height, and extra width in heights), how much smaller (above
/// 1) or bigger (below 1) what is under it looks through the middle, and how thick the rim that reflects the track
/// is along the straight sides (in heights; it thickens toward the rounded ends).
struct GlassLook {
    grow: f32,
    widen: f32,
    mag_y: f32,
    rim: f32,
}

/// The switches' knob: a round-ish knob that becomes a wide, clear lens; the track shows a little smaller inside.
const SWITCH_GLASS: GlassLook = GlassLook { grow: 0.28, widen: 0.32, mag_y: 1.6, rim: 0.075 };
/// The sliders' knob: it only swells a little; the line runs straight through its clear middle.
const SLIDER_GLASS: GlassLook = GlassLook { grow: 0.16, widen: 0.22, mag_y: 1.0, rim: 0.075 };

/// A knob centred at (`cx`, `cy`), `base` big at rest: a white capsule that grows (more so across) and turns into
/// glass as `lift` goes up, over what `scene` says lies under it (premultiplied colour at a point) on `behind`,
/// with a soft glow of `glow` (the track's colour) round it while it is lifted.
#[allow(clippy::too_many_arguments)]
fn knob_at(
    p: &mut Painter<'_>,
    cx: f32,
    cy: f32,
    base: (f32, f32),
    lift: f32,
    look: &GlassLook,
    behind: Color,
    glow: Color,
    scene: &dyn Fn(f32, f32) -> [f32; 4],
) {
    let l = lift.clamp(0.0, 1.0);
    let e = l * l * (3.0 - 2.0 * l);
    let (w, h) = (base.0 * (1.0 + look.grow * e) + base.1 * look.widen * e, base.1 * (1.0 + look.grow * e));
    let k = Rect::centered(cx, cy, w, h);
    let rad = h * 0.5;
    // a hairline shadow at rest; a soft one below it as it lifts
    if e < 0.99 {
        p.fill_rounded(k.inset(-0.6), rad + 0.6, Color::black(0.10 * (1.0 - e)));
    }
    if e > 0.01 {
        // the track's colour glows softly round the lifted glass (faint rings, wider and fainter outward)
        for i in 1..=5 {
            let s = 3.0 * i as f32;
            p.fill_rounded(k.inset(-s), rad + s, glow.with_a(0.03 * e * glow.a));
        }
        // (over real glass: clear, only the track, the rim and the light are drawn)
        let behind = if live_knob(k, rad, e) { Color::rgba(0.0, 0.0, 0.0, 0.0) } else { behind };
        lens(p, k, rad, e, look, behind, scene);
    }
    // the white knob melts into the glass as it lifts, and comes back as it settles
    if e < 0.99 {
        p.fill_rounded(k, rad, Color::white(0.99 * (1.0 - e)));
    }
}

/// The lifted knob as Apple's Liquid Glass, worked out per pixel. It is clear: what lies under it (`scene`, over the
/// panel `behind`) shows straight through its middle. Its rounded rim reflects the middle line up into itself: a
/// thin strip along the top and bottom edges shows the track's colour, and toward the rounded ends the strip
/// widens into a curved fill where the line comes in. The colours split where the strip ends (a cyan inner edge),
/// and a thin bright rim catches the light. A knob's worth of pixels, only while it is up.
fn lens(
    p: &mut Painter<'_>,
    k: Rect,
    rad: f32,
    e: f32,
    look: &GlassLook,
    behind: Color,
    scene: &dyn Fn(f32, f32) -> [f32; 4],
) {
    // where the strip ends, red reaches the middle line a little sooner and blue a little later: a cyan edge
    const SPREAD: [f32; 3] = [0.86, 1.0, 1.18];
    const CYAN: [f32; 3] = [0.55, 0.95, 1.0];
    let sc = p.scale.max(0.5);
    let (pw, ph) = (((k.w * sc).ceil() as usize + 2).min(400), ((k.h * sc).ceil() as usize + 2).min(400));
    let (ox, oy) = (k.x - 1.0 / sc, k.y - 1.0 / sc);
    let (cx, cy) = (k.cx(), k.cy());
    // the straight part of the capsule (each side of the middle), and the panel behind (premultiplied)
    let straight = (k.w * 0.5 - k.h * 0.5).max(0.0);
    let bk = [behind.r * behind.a, behind.g * behind.a, behind.b * behind.a, behind.a];
    // clear glass over a bright panel gets a 35% dark layer (Apple's), so the knob still reads
    let lum = 0.2126 * behind.r + 0.7152 * behind.g + 0.0722 * behind.b;
    let dim = 0.35 * ((lum - 0.55) / 0.25).clamp(0.0, 1.0);
    let mut px = vec![0u32; pw * ph];
    for j in 0..ph {
        let y = oy + (j as f32 + 0.5) / sc;
        for i in 0..pw {
            let x = ox + (i as f32 + 0.5) / sc;
            let d = rr_sdf(x, y, k, rad);
            let cover = (0.5 - d * sc).clamp(0.0, 1.0);
            if cover <= 0.0 {
                continue;
            }
            // how near the rounded ends (0 along the straight middle, 1 at the tip): the rim thickens there
            let capf = (((x - cx).abs() - straight) / (k.h * 0.5)).clamp(0.0, 1.0);
            let band = k.h * (look.rim + 0.30 * capf * capf.sqrt());
            // 0 at the rim (it looks all the way in to the middle line), 1 past the rim (it looks straight through)
            let keep = ((-d).max(0.0) / band).clamp(0.0, 1.0).powf(1.3);
            let mut rgb = [0f32; 3];
            let mut seen = [0f32; 3];
            for c in 0..3 {
                let q = scene(x, cy + (y - cy) * look.mag_y * (keep * SPREAD[c]).min(1.0));
                rgb[c] = q[c] + bk[c] * (1.0 - q[3]);
                seen[c] = q[3];
            }
            let mut alpha = seen[1] + bk[3] * (1.0 - seen[1]);
            let fringe = ((seen[0] - seen[2]).max(0.0) * 0.9).min(1.0);
            for (v, cy_) in rgb.iter_mut().zip(CYAN) {
                *v = *v * (1.0 - fringe) + cy_ * fringe;
            }
            alpha = alpha * (1.0 - fringe) + fringe;
            if dim > 0.0 {
                for v in rgb.iter_mut() {
                    *v *= 1.0 - dim;
                }
                alpha = alpha * (1.0 - dim) + dim;
            }
            // the thin bright rim
            let lit = (1.0 - (d.abs() * sc) / 1.3).clamp(0.0, 1.0) * 0.45;
            for v in rgb.iter_mut() {
                *v = *v * (1.0 - lit) + lit;
            }
            alpha = alpha * (1.0 - lit) + lit;
            let to8 = |v: f32| (v * cover * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
            px[j * pw + i] = (to8(alpha) << 24) | (to8(rgb[0]) << 16) | (to8(rgb[1]) << 8) | to8(rgb[2]);
        }
    }
    p.draw_pixels(Rect::new(ox, oy, pw as f32 / sc, ph as f32 / sc), pw, ph, &px, e);
    p.stroke_rounded(k.inset(-0.4), rad + 0.4, 0.8, Color::black(0.10 * e));
}

thread_local! {
    /// The value each slider was last set to, and when (see `held_value`).
    static HELD: std::cell::RefCell<std::collections::HashMap<u64, (f32, std::time::Instant)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// A slider was set to `v` (dragged or clicked): it keeps showing that value until the real one catches up.
pub fn hold_value(key: u64, v: f32) {
    HELD.with(|h| {
        h.borrow_mut().insert(key, (v, std::time::Instant::now()));
    });
}

/// What a slider shows when it is not held: the value it was last set to, for up to a second and a half while the
/// real value (the system's or the settings') still says something else, then the real value. So a slider that is let
/// go stays exactly there instead of jumping back first.
pub fn held_value(key: u64, real: f32) -> f32 {
    HELD.with(|h| {
        let mut h = h.borrow_mut();
        let cur = h.get(&key).copied();
        match cur {
            Some((v, at)) if at.elapsed().as_secs_f32() < 1.5 && (v - real).abs() > 0.004 => v,
            Some(_) => {
                h.remove(&key);
                real
            }
            None => real,
        }
    })
}

/// The grey of the sliders' line (the volume mixer, the Control Center, the big player).
pub const GLASS_GREY: Color = Color::rgba(0.84, 0.84, 0.86, 0.95);

/// The blue of the switches and sliders when on / filled.
pub const GLASS_BLUE: Color = Color::rgba(0.0, 0.43, 1.0, 1.0);
/// Roughly what the notch's and the settings' dark panels look like behind a switch or a slider.
pub const PANEL_BEHIND: Color = Color::rgba(0.07, 0.07, 0.08, 1.0);

/// Row of mutually exclusive options. Returns the index that was clicked.
pub fn segmented(ui: &mut Ui, r: Rect, labels: &[&str], selected: Option<usize>, _accent: Color) -> Option<usize> {
    ui.p.fill_rounded(r, r.h * 0.5, Color::white(0.06));
    let n = labels.len().max(1) as f32;
    let w = r.w / n;
    // the white highlight glides to the chosen option
    let pos = selected.map(|i| i as f32);
    let slide = ui.glide(rect_key(r, "segmented"), pos.unwrap_or(0.0));
    if pos.is_some() {
        ui.p.fill_rounded(Rect::new(r.x + slide * w, r.y, w, r.h).inset(2.0), (r.h - 4.0) * 0.5, Color::white(0.95));
    }
    let mut hit = None;
    for (i, label) in labels.iter().enumerate() {
        let seg = Rect::new(r.x + i as f32 * w, r.y, w, r.h);
        let hover = ui.hovered(seg);
        if hover {
            ui.hot = true;
        }
        let near = if pos.is_some() { (1.0 - (slide - i as f32).abs()).clamp(0.0, 1.0) } else { 0.0 };
        if hover && near < 0.5 {
            ui.p.fill_rounded(seg.inset(2.0), (r.h - 4.0) * 0.5, Color::white(0.08));
        }
        let fg = palette::TEXT_DIM.lerp(palette::INK, near);
        ui.p.text(label, seg, &TextStyle::new(12.0, fg).medium().center());
        if ui.clicked(seg) {
            hit = Some(i);
        }
    }
    hit
}

/// Apple's Liquid Glass slider across `r`: a thin track filled in blue up to the value and a white capsule knob
/// that lifts into a glass lens while it is dragged. While the button is held the knob follows the mouse; the new
/// value (0..1) is returned once, when the button is released, so callers can write it to the config without
/// spamming the file.
pub fn slider(ui: &mut Ui, r: Rect, frac: f32, _accent: Color) -> Option<f32> {
    let track = Rect::new(r.x + 14.0, r.cy() - 3.0, (r.w - 28.0).max(8.0), 6.0);
    let at = |mx: f32| ((mx - track.x) / track.w).clamp(0.0, 1.0);
    let mut shown = frac.clamp(0.0, 1.0);
    let held = ui.pressed(r);
    let hk = rect_key(r, "slider-hold");
    if held {
        if let Some((mx, _)) = ui.input.mouse {
            shown = at(mx);
        }
        hold_value(hk, shown);
        ui.animate();
    } else {
        // (let go, it stays there until the settings have the new value)
        shown = held_value(hk, shown);
    }
    if ui.hovered(r) {
        ui.hot = true;
    }
    let lift = ui.spring(rect_key(r, "slider-lift"), if held { 1.0 } else { 0.0 }, 0.22, 1.0);
    knob_show(ui.spring(rect_key(r, "slider-show"), if held || ui.hovered(r) { 1.0 } else { 0.0 }, 0.2, 1.0));
    glass_slider(ui.p, track, shown, lift, GLASS_BLUE, Color::white(0.15), (26.0, 18.0), PANEL_BEHIND);
    if ui.clicked(r) {
        let v = ui.input.click.map(|(_, (ux, _))| at(ux));
        if let Some(v) = v {
            hold_value(hk, v);
        }
        v
    } else {
        None
    }
}

/// Selectable chip: filled with the accent when `on`, with an optional
/// badge number (selection order). Returns true when clicked.
pub fn chip(ui: &mut Ui, r: Rect, label: &str, on: bool, badge: Option<usize>, _accent: Color) -> bool {
    let hover = ui.hovered(r);
    if hover {
        ui.hot = true;
    }
    let bg = if on {
        Color::white(if hover { 1.0 } else { 0.94 })
    } else if hover {
        Color::white(0.10)
    } else {
        Color::white(0.05)
    };
    ui.p.fill_rounded(r, 10.0, bg);
    let fg = if on { palette::INK } else { palette::TEXT_DIM };
    let tr = if badge.is_some() { Rect::new(r.x + 26.0, r.y, r.w - 32.0, r.h) } else { r.inset_xy(8.0, 0.0) };
    let st = TextStyle::new(12.0, fg).medium();
    ui.p.text(label, tr, &if badge.is_some() { st } else { st.center() });
    if let Some(n) = badge {
        let b = Rect::new(r.x + 7.0, r.cy() - 8.0, 16.0, 16.0);
        ui.p.fill_circle(b.cx(), b.cy(), 8.0, Color::black(0.14));
        ui.p.text(&n.to_string(), b, &TextStyle::new(10.5, palette::INK).semibold().center());
    }
    ui.clicked(r)
}

/// Apply the mouse wheel to a scroll offset for a list `area` whose content
/// is `content_h` tall.
pub fn scroll(ui: &Ui, area: Rect, off: &mut f32, content_h: f32) {
    let w = ui.wheel(area);
    if w != 0.0 {
        *off -= w * 36.0;
    }
    *off = off.clamp(0.0, (content_h - area.h).max(0.0));
}

/// Quote a string for the config file.
pub fn toml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::toml_str;

    #[test]
    fn quotes() {
        assert_eq!(toml_str("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }
}
