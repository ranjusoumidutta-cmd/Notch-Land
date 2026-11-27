//! A month calendar. Today is marked in red, a click selects a day and tells how far away it is.
//! It shows dates only: it does not read appointments from any calendar account.

use std::time::Instant;

use windows::Win32::System::SystemInformation::GetLocalTime;

use super::{Cx, Module, ModuleId};
use crate::gfx::{Icon, TextStyle};
use crate::ui::{gkey, ButtonStyle, Ui};
use crate::util::{palette, Color, Rect, WEEKDAY_NAMES};

const ID: ModuleId = "calendar";
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

type Ymd = (i32, u32, u32);

fn today() -> Ymd {
    let st = unsafe { GetLocalTime() };
    (st.wYear as i32, st.wMonth as u32, st.wDay as u32)
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(y) => 29,
        _ => 28,
    }
}

/// Days since 1970-01-01 (proleptic Gregorian).
fn day_number((y, m, d): Ymd) -> i64 {
    let y = y as i64 - (m <= 2) as i64;
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// 0 = Monday ... 6 = Sunday.
fn weekday(date: Ymd) -> usize {
    // 1970-01-01 was a Thursday
    (day_number(date) + 3).rem_euclid(7) as usize
}

pub struct Calendar {
    view: Option<(i32, u32)>,
    sel: Option<Ymd>,
    /// The day the big number shows, and the one that rolled out of it (with the direction and when).
    shown: Option<Ymd>,
    roll: Option<(Ymd, f32, Instant)>,
    /// The month shown while stepping: (from, to, started).
    mt: Option<(f32, f32, Instant)>,
}

impl Calendar {
    pub fn new() -> Self {
        Self { view: None, sel: None, shown: None, roll: None, mt: None }
    }

    fn step(&mut self, dir: i32) {
        let (y, m) = self.view.unwrap_or_else(|| {
            let t = today();
            (t.0, t.1)
        });
        let idx = y * 12 + (m as i32 - 1) + dir;
        self.view = Some((idx.div_euclid(12), idx.rem_euclid(12) as u32 + 1));
    }
}

fn relative(sel: Ymd, now: Ymd) -> String {
    let d = day_number(sel) - day_number(now);
    match d {
        0 => "Today".to_string(),
        1 => "Tomorrow".to_string(),
        -1 => "Yesterday".to_string(),
        d if d > 0 => format!("In {d} days"),
        d => format!("{} days ago", -d),
    }
}

/// Text with a soft blur: drawn on a ring around its place at low opacity (`sig` = blur in px).
fn soft_text(ui: &mut Ui, s: &str, r: Rect, st: &TextStyle, sig: f32) {
    if sig < 0.5 {
        ui.p.text(s, r, st);
        return;
    }
    if ui.p.true_blur() {
        ui.p.text_blurred(s, r, st, sig * 0.6);
        return;
    }
    let base = ui.p.alpha;
    let rad = (sig * 0.45).min(4.5);
    ui.p.alpha = base * 0.3;
    for k in 0..8 {
        let a = k as f32 * std::f32::consts::FRAC_PI_4;
        ui.p.text(s, r.translate(rad * a.cos(), rad * a.sin()), st);
    }
    ui.p.alpha = base * 0.35;
    ui.p.text(s, r, st);
    ui.p.alpha = base;
}

/// The left side of the page: the weekday, the big day number and the date, faded by `alpha` and blurred by `sig`.
fn left_block(ui: &mut Ui, r: Rect, left_w: f32, sel: Ymd, now: Ymd, alpha: f32, sig: f32) {
    let red = palette::RED;
    let base = ui.p.alpha;
    ui.p.alpha = base * alpha;
    let wd = weekday(sel);
    let name = WEEKDAY_NAMES[(wd + 1) % 7].to_uppercase();
    soft_text(ui, &name, Rect::new(r.x, r.y + 4.0, left_w, 22.0), &TextStyle::new(15.0, red).semibold(), sig);
    soft_text(
        ui,
        &format!("{}", sel.2),
        Rect::new(r.x - 2.0, r.y + 24.0, left_w, 84.0),
        &TextStyle::new(76.0, Color::white(1.0)).weight(200),
        sig,
    );
    soft_text(
        ui,
        &format!("{} {}", MONTHS[(sel.1 - 1) as usize], sel.0),
        Rect::new(r.x, r.y + 112.0, left_w, 22.0),
        &TextStyle::new(14.5, Color::white(0.9)).semibold(),
        sig,
    );
    soft_text(
        ui,
        &relative(sel, now),
        Rect::new(r.x, r.y + 134.0, left_w, 20.0),
        &TextStyle::new(13.0, palette::TEXT_DIM),
        sig,
    );
    ui.p.alpha = base;
}

/// One month's name and day grid, `dx` px to the side and faded by `alpha`: months slide past each other
/// with a little spring when you step. Only the settled month (`live`) reacts to the pointer.
/// Returns the day that was clicked.
#[allow(clippy::too_many_arguments)]
fn draw_month(
    ui: &mut Ui,
    g: Rect,
    (vy, vm): (i32, u32),
    sel: Ymd,
    now: Ymd,
    dx: f32,
    alpha: f32,
    live: bool,
) -> Option<Ymd> {
    let red = palette::RED;
    let base = ui.p.alpha;
    ui.p.alpha = base * alpha;
    let gx = g.x + dx;
    ui.p.text(
        &MONTHS[(vm - 1) as usize].to_uppercase(),
        Rect::new(gx, g.y, 160.0, 24.0),
        &TextStyle::new(14.5, red).semibold(),
    );
    let cw = g.w / 7.0;
    let rows_y = g.y + 30.0 + 22.0;
    let rh = ((g.bottom() - rows_y) / 6.0).min(28.0);
    let first = weekday((vy, vm, 1));
    let mut picked = None;
    for d in 1..=days_in(vy, vm) {
        let idx = first + d as usize - 1;
        let (col, row) = (idx % 7, idx / 7);
        let cell = Rect::new(gx + cw * col as f32, rows_y + rh * row as f32, cw, rh);
        let date = (vy, vm, d);
        let is_today = date == now;
        let is_sel = date == sel;
        let hover = live && ui.hovered(cell);
        if hover {
            ui.hot = true;
        }
        // the round highlight eases in (and out)
        let k =
            ui.glide(gkey("cal-sel", (vy * 400 + vm as i32 * 31 + d as i32) as usize), if is_sel { 1.0 } else { 0.0 });
        let kc = k.clamp(0.0, 1.0);
        let rad = rh.min(cw) * 0.5 - 1.0;
        if k > 0.01 {
            ui.p.fill_circle(cell.cx(), cell.cy(), (rad * (0.6 + 0.4 * k)).max(0.0), Color::white(0.95 * kc));
        } else if hover {
            ui.p.fill_circle(cell.cx(), cell.cy(), rad, Color::white(0.08));
        }
        let base_c = if col >= 5 { 0.4 } else { 0.9 };
        let c0 = if is_today { red } else { Color::white(base_c) };
        let c = c0.lerp(palette::INK, kc);
        let st = TextStyle::new(13.5, c);
        ui.p.text(&d.to_string(), cell, &if is_today || is_sel { st.semibold().center() } else { st.center() });
        if live && ui.clicked(cell) {
            picked = Some(date);
        }
    }
    ui.p.alpha = base;
    picked
}

impl Module for Calendar {
    fn id(&self) -> ModuleId {
        ID
    }
    fn title(&self) -> &str {
        "Calendar"
    }
    fn icon(&self) -> Icon {
        Icon::Grid
    }
    fn start(&mut self, _cx: &mut Cx) {}

    fn has_page(&self) -> bool {
        true
    }
    fn page_height(&self, _width: f32) -> f32 {
        210.0
    }

    fn draw_page(&mut self, ui: &mut Ui, r: Rect) {
        let now = today();
        let (vy, vm) = *self.view.get_or_insert((now.0, now.1));
        let sel = *self.sel.get_or_insert(now);

        // a new day: the old number rolls out and the new one rolls in and settles with a little spring
        match self.shown {
            Some(prev) if prev != sel => {
                let dir = if day_number(sel) >= day_number(prev) { 1.0 } else { -1.0 };
                self.roll = Some((prev, dir, ui.now));
                self.shown = Some(sel);
            }
            None => self.shown = Some(sel),
            _ => {}
        }
        let left_w = (r.w * 0.36).min(230.0);
        let roll = self.roll.map(|(old, dir, at)| (old, dir, ui.now.saturating_duration_since(at).as_secs_f32()));
        match roll {
            Some((old, _dir, t)) if t < 0.6 => {
                ui.animate();
                // the old day blurs and fades away fast, the new one clears from a blur (like the page switch)
                let u = (t / 0.22).min(1.0);
                if u < 1.0 {
                    left_block(ui, r, left_w, old, now, 1.0 - u, 12.0 * u);
                }
                let k = (t / 0.5).min(1.0);
                let e = 1.0 - (1.0 - k) * (1.0 - k);
                let a = if t <= 0.0 { 0.0 } else { 0.45 + 0.55 * e };
                left_block(ui, r, left_w, sel, now, a, 16.0 * (1.0 - k) * (1.0 - k));
            }
            _ => {
                self.roll = None;
                left_block(ui, r, left_w, sel, now, 1.0, 0.0);
            }
        }
        if sel != now {
            let b = Rect::new(r.x, r.y + 164.0, 88.0, 28.0);
            if ui.pill_button(b, "Today", None, ButtonStyle::default().scale(0.9)) {
                self.sel = Some(now);
                self.view = Some((now.0, now.1));
            }
        }

        // right: the month
        let g = Rect::new(r.x + left_w + 24.0, r.y, r.w - left_w - 24.0, r.h);
        for (dir, dx) in [(-1, 56.0), (1, 28.0)] {
            let b = Rect::new(g.right() - dx - 12.0, g.y - 2.0, 28.0, 28.0);
            let hover = ui.hovered(b);
            if hover {
                ui.hot = true;
            }
            let c = Color::white(if hover { 0.95 } else { 0.55 });
            let (px, py) = (b.cx(), b.cy());
            let d = dir as f32;
            ui.p.line(px - d * 2.5, py - 5.5, px + d * 2.5, py, 1.9, c);
            ui.p.line(px + d * 2.5, py, px - d * 2.5, py + 5.5, 1.9, c);
            if ui.clicked(b) {
                self.step(dir);
            }
        }
        let cw = g.w / 7.0;
        let head_y = g.y + 30.0;
        let letters = ["M", "T", "W", "T", "F", "S", "S"];
        for (i, l) in letters.iter().enumerate() {
            let dim = if i >= 5 { 0.3 } else { 0.5 };
            ui.p.text(
                l,
                Rect::new(g.x + cw * i as f32, head_y, cw, 18.0),
                &TextStyle::new(12.0, Color::white(dim)).semibold().center(),
            );
        }
        // the months slide past each other with an ease-out, so stepping is a motion
        let mi = (vy * 12 + vm as i32 - 1) as f32;
        let (mut m_from, mut m_to, mut m_at) = self.mt.unwrap_or((mi, mi, ui.now));
        let ease = |u: f32| 1.0 - (1.0 - u) * (1.0 - u);
        let prog = |at: Instant, now: Instant| (now.saturating_duration_since(at).as_secs_f32() / 0.34).clamp(0.0, 1.0);
        if m_to != mi {
            m_from += (m_to - m_from) * ease(prog(m_at, ui.now));
            m_to = mi;
            m_at = ui.now;
        }
        let mu = prog(m_at, ui.now);
        let mv = if mu >= 1.0 { m_to } else { m_from + (m_to - m_from) * ease(mu) };
        self.mt = Some((m_from, m_to, m_at));
        if mu < 1.0 {
            ui.animate();
        }
        ui.p.push_clip(Rect::new(g.x - 6.0, g.y - 6.0, g.w + 12.0, g.h + 12.0));
        let lo = mv.floor() as i32;
        let mut picked = None;
        for m in [lo, lo + 1] {
            let d = m as f32 - mv;
            let a = ((1.0 - d.abs()) * 1.4 - 0.2).clamp(0.0, 1.0);
            if a <= 0.01 {
                continue;
            }
            let live = m as f32 == mi && (mv - mi).abs() < 0.04;
            let ym = (m.div_euclid(12), m.rem_euclid(12) as u32 + 1);
            if let Some(date) = draw_month(ui, g, ym, sel, now, d * g.w * 0.3, a, live) {
                picked = Some(date);
            }
        }
        ui.p.pop_clip();
        if let Some(date) = picked {
            self.sel = Some(date);
        }
    }
}
