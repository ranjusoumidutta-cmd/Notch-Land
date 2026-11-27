//! Weather icons in the look of Apple's macOS 26 / iOS 26 weather symbols: flat, layered shapes with soft
//! gradients (a yellow sun, a pale moon, white clouds, blue drops, a yellow bolt), no outlines or glints. Every
//! condition moves: the sun turns and breathes, clouds drift, rain and snow fall, fog slides, the bolt flashes.
//! The line-art set in `icons::sky` is still used when this look is switched off.

use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use super::icons::Sky;
use super::{Painter, PathBuilder};
use crate::util::{Color, Rect};

static GLASS: AtomicBool = AtomicBool::new(true);
static MOVING: AtomicBool = AtomicBool::new(true);
static START: OnceLock<Instant> = OnceLock::new();

/// Apply the two settings (the Apple look, and whether the icons move).
pub fn configure(glass: bool, moving: bool) {
    GLASS.store(glass, Ordering::Relaxed);
    MOVING.store(moving, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    GLASS.load(Ordering::Relaxed)
}

/// True while the icons want frames (callers ask for slow animation then).
pub fn animating() -> bool {
    enabled() && MOVING.load(Ordering::Relaxed)
}

fn secs() -> f32 {
    if !MOVING.load(Ordering::Relaxed) {
        return 0.0;
    }
    START.get_or_init(Instant::now).elapsed().as_secs_f32()
}

fn fract(x: f32) -> f32 {
    x - x.floor()
}

/// Where the 24-unit grid sits: unit size and the centre.
#[derive(Clone, Copy)]
struct G {
    u: f32,
    x: f32,
    y: f32,
}

impl G {
    fn px(&self, gx: f32) -> f32 {
        self.x + (gx - 12.0) * self.u
    }
    fn py(&self, gy: f32) -> f32 {
        self.y + (gy - 12.0) * self.u
    }
}

fn cloud_shape(b: &PathBuilder, g: G, ox: f32, oy: f32, k: f32) {
    let m = g.u * k;
    let (cx, cy) = (g.px(12.0 + ox), g.py(12.0 + oy));
    let at = |dx: f32, dy: f32| (cx + dx * m, cy + dy * m);
    let (lx, ly) = at(-8.6, 1.4);
    b.rounded_rect(Rect::new(lx, ly, 17.2 * m, 5.8 * m), 2.9 * m, true);
    let (x1, y1) = at(-3.8, 1.6);
    b.circle(x1, y1, 3.5 * m, true);
    let (x2, y2) = at(1.0, -0.6);
    b.circle(x2, y2, 4.9 * m, true);
    let (x3, y3) = at(5.4, 2.2);
    b.circle(x3, y3, 3.2 * m, true);
}

/// One flat cloud with a soft gradient; `shade`: 0 = white, 1 = heavy grey rain cloud.
fn cloud(p: &mut Painter, g: G, ox: f32, oy: f32, k: f32, shade: f32) {
    let top = g.py(12.0 + oy - 5.5 * k);
    let bot = g.py(12.0 + oy + 7.2 * k);
    let hi = Color::rgba(1.0, 1.0, 1.0, 1.0).lerp(Color::rgba(0.80, 0.84, 0.91, 1.0), shade);
    let lo = Color::rgba(0.84, 0.89, 0.96, 1.0).lerp(Color::rgba(0.52, 0.58, 0.69, 1.0), shade);
    if let Some(body) = p.path(|b| cloud_shape(b, g, ox, oy, k)) {
        p.fill_geometry_vgrad(&body, top, bot, &[(0.0, hi), (1.0, lo)]);
    }
}

fn sun(p: &mut Painter, g: G, cx: f32, cy: f32, r: f32, t: f32) {
    let (x, y) = (g.px(cx), g.py(cy));
    let breathe = 1.0 + 0.06 * (t * 2.0).sin();
    let rr = r * g.u * breathe;
    // a soft halo that swells and fades
    let halo = 0.5 + 0.5 * (t * 1.4).sin();
    p.fill_circle(x, y, rr * (1.9 + 0.25 * halo), Color::rgba(1.0, 0.80, 0.25, 0.10 + 0.07 * halo));
    p.fill_circle(x, y, rr * 1.45, Color::rgba(1.0, 0.80, 0.25, 0.16));
    // eight short rays that turn and stretch one after another
    let spin = t * 0.6;
    for i in 0..8 {
        let a = spin + i as f32 * PI * 0.25;
        let stretch = 0.5 + 0.5 * (t * 2.4 + i as f32 * 0.9).sin();
        let (r0, r1) = (rr * 1.3, rr * (1.5 + 0.28 * stretch));
        let (s, c) = a.sin_cos();
        p.line(x + c * r0, y + s * r0, x + c * r1, y + s * r1, g.u * 1.7, Color::rgba(1.0, 0.80, 0.22, 1.0));
    }
    if let Some(core) = p.path(|b| b.circle(x, y, rr, true)) {
        p.fill_geometry_vgrad(
            &core,
            y - rr,
            y + rr,
            &[(0.0, Color::rgba(1.0, 0.90, 0.35, 1.0)), (1.0, Color::rgba(1.0, 0.68, 0.14, 1.0))],
        );
    }
}

fn moon(p: &mut Painter, g: G, cx: f32, cy: f32, r: f32, t: f32, stars: bool) {
    let (x, y, rr) = (g.px(cx), g.py(cy), r * g.u);
    p.fill_circle(x, y, rr * 1.5, Color::rgba(0.78, 0.84, 1.0, 0.07 + 0.03 * (t * 1.2).sin()));
    // the crescent rocks gently: the bite taken out of it swings a little
    let a = -0.5 + 0.18 * (t * 0.9).sin();
    let (bx, by) = (x + a.cos() * rr * 0.62, y + a.sin() * rr * 0.62);
    let cut = |b: &PathBuilder| {
        b.circle(x, y, rr, true);
        b.circle(bx, by, rr * 0.84, false);
    };
    if let Some(body) = p.path(cut) {
        p.fill_geometry_vgrad(
            &body,
            y - rr,
            y + rr,
            &[(0.0, Color::rgba(1.0, 0.97, 0.84, 1.0)), (1.0, Color::rgba(0.90, 0.88, 0.78, 1.0))],
        );
    }
    if stars {
        for (i, (sx, sy, sz)) in
            [(18.6, 5.2, 0.8), (20.4, 10.0, 0.6), (15.4, 3.4, 0.6), (19.0, 15.4, 0.5)].into_iter().enumerate()
        {
            let tw = 0.5 + 0.5 * (t * 2.4 + i as f32 * 1.9).sin();
            p.fill_circle(g.px(sx), g.py(sy), g.u * sz * (0.7 + 0.5 * tw), Color::white(0.35 + 0.65 * tw));
        }
    }
}

const WATER: Color = Color::rgba(0.36, 0.72, 1.0, 1.0);

fn drops(p: &mut Painter, g: G, t: f32, n: usize, long: f32, speed: f32, y0: f32) {
    let span = 6.0;
    for i in 0..n {
        let gx = 7.6 + i as f32 * (8.4 / (n.max(2) - 1) as f32);
        let ph = fract(t * speed + i as f32 * 0.31);
        let fade = (ph * PI).sin().min(1.0);
        let (x, y) = (gx - ph * 1.4, y0 + ph * span);
        p.line(g.px(x), g.py(y), g.px(x - 0.3 * long), g.py(y + long), g.u * 1.7, WATER.alpha(fade));
    }
}

fn flakes(p: &mut Painter, g: G, t: f32, y0: f32) {
    for i in 0..4 {
        let ph = fract(t * 0.3 + i as f32 * 0.26);
        let fade = (ph * PI).sin().min(1.0);
        let sway = (t * 1.4 + i as f32 * 1.7).sin() * 0.9;
        let (x, y) = (g.px(7.6 + i as f32 * 2.9 + sway), g.py(y0 + ph * 6.0));
        let spin = t * 1.2 + i as f32;
        // a little six-armed snowflake
        for k in 0..3 {
            let a = spin + k as f32 * PI / 3.0;
            let (s, c) = a.sin_cos();
            let l = g.u * 1.15;
            p.line(x - c * l, y - s * l, x + c * l, y + s * l, g.u * 0.9, Color::white(fade));
        }
    }
}

fn fog_bars(p: &mut Painter, g: G, t: f32, y0: f32) {
    for (i, (w, a)) in [(14.0, 0.95), (11.0, 0.7), (13.0, 0.5)].into_iter().enumerate() {
        let slide = (t * 0.9 + i as f32 * 2.1).sin() * 2.6;
        let x = 12.0 - w * 0.5 + slide;
        let r = Rect::new(g.px(x), g.py(y0 + i as f32 * 2.8), w * g.u, g.u * 1.7);
        p.fill_rounded(r, g.u * 0.85, Color::white(a * (0.75 + 0.25 * (t * 1.3 + i as f32).sin())));
    }
}

fn bolt(p: &mut Painter, g: G, t: f32) -> f32 {
    // a double flash every few seconds, steady and bright in between
    let c = fract(t * 0.3);
    let flash = if c < 0.3 { ((c * 20.0).sin().max(0.0)).powi(2) } else { 0.0 };
    let pts = [(13.8, 14.2), (9.2, 19.6), (12.0, 19.6), (10.0, 24.0), (15.4, 17.8), (12.6, 17.8), (14.8, 14.2)];
    let poly: Vec<(f32, f32)> = pts.iter().map(|&(x, y)| (g.px(x), g.py(y))).collect();
    if let Some(s) = p.path(|b| b.rounded_poly(&poly, g.u * 0.5)) {
        p.fill_geometry_vgrad(
            &s,
            g.py(14.2),
            g.py(24.0),
            &[(0.0, Color::rgba(1.0, 0.95, 0.5, 1.0)), (1.0, Color::rgba(1.0, 0.68, 0.12, 1.0))],
        );
    }
    if flash > 0.02 {
        p.fill_circle(g.px(12.0), g.py(17.0), g.u * 8.0, Color::rgba(1.0, 0.95, 0.6, 0.20 * flash));
    }
    flash
}

/// Draw the icon for `kind` into `r`.
pub fn draw(p: &mut Painter, kind: Sky, r: Rect, night: bool) {
    let s = r.w.min(r.h);
    let g = G { u: s / 24.0, x: r.cx(), y: r.cy() };
    let t = secs();
    // clouds sway and bob; `ph` offsets one cloud from another
    let sway = |ph: f32, amp: f32| (t * 0.75 + ph).sin() * amp;
    let bob = |ph: f32| (t * 1.3 + ph).sin() * 0.45;
    match kind {
        Sky::Clear => {
            if night {
                moon(p, g, 11.4, 12.4, 6.6, t, true);
            } else {
                sun(p, g, 12.0, 12.0, 4.8, t);
            }
        }
        Sky::PartlyCloudy => {
            if night {
                moon(p, g, 8.6, 8.8, 4.8, t, false);
            } else {
                sun(p, g, 8.4, 8.4, 3.4, t);
            }
            // the cloud slides across the sun and back
            cloud(p, g, 1.8 + sway(0.0, 2.2), 2.8 + bob(0.0), 0.92, 0.0);
        }
        Sky::Cloudy => {
            cloud(p, g, -3.8 + sway(2.4, 2.4), -2.6 + bob(1.0), 0.7, 0.4);
            cloud(p, g, 1.6 + sway(0.0, 2.0), 2.4 + bob(0.0), 1.0, 0.05);
        }
        Sky::Fog => {
            cloud(p, g, sway(0.0, 1.4), -3.6 + bob(0.0), 0.92, 0.15);
            fog_bars(p, g, t, 15.4);
        }
        Sky::Drizzle => {
            cloud(p, g, sway(0.0, 0.9), -3.8 + bob(0.0), 0.96, 0.4);
            drops(p, g, t, 3, 1.5, 0.5, 15.4);
        }
        Sky::Rain => {
            cloud(p, g, sway(0.0, 0.9), -3.8 + bob(0.0), 0.96, 0.65);
            drops(p, g, t, 4, 2.8, 1.0, 15.2);
        }
        Sky::Snow => {
            cloud(p, g, sway(0.0, 0.9), -3.8 + bob(0.0), 0.96, 0.25);
            flakes(p, g, t, 15.4);
        }
        Sky::Storm => {
            // the cloud brightens with each flash; it is drawn first with the usual grey, then the bolt over it
            let c = fract(t * 0.3);
            let lit = if c < 0.3 { ((c * 20.0).sin().max(0.0)).powi(2) } else { 0.0 };
            cloud(p, g, sway(0.0, 0.5) + (t * 30.0).sin() * 0.12 * lit, -4.4 + bob(0.0), 0.96, 0.92 - 0.5 * lit);
            drops(p, g, t, 3, 2.4, 1.15, 15.0);
            bolt(p, g, t);
        }
    }
}
