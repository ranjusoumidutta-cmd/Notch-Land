//! The AirPods Pro charging case as a small 3D model (rounded shell, lid on a hinge, the insert and
//! the two buds), ray-marched once on a background thread into the steps of one animation the first
//! time a device connects: the case tumbles in closed, settles facing us, then the lid swings open
//! over the buds. Connecting plays it forwards, leaving plays it backwards. Drawing is then just a
//! picture (two blended steps), so it costs nothing per frame. The steps take about 2.2 MB once made.

use crate::gfx::ImageData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

static VIEWS: OnceLock<Vec<ImageData>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);

/// The steps of the animation once they are made; the first call starts making them (None until then).
pub fn views() -> Option<&'static [ImageData]> {
    if let Some(v) = VIEWS.get() {
        return Some(v.as_slice());
    }
    if !STARTED.swap(true, Ordering::Relaxed) {
        let made = std::thread::Builder::new().name("pods3d".into()).spawn(|| {
            let v: Vec<ImageData> =
                (0..FRAMES).map(|k| ImageData::from_pbgra(W, H, render_view(k as f32 / (FRAMES - 1) as f32))).collect();
            let _ = VIEWS.set(v);
        });
        if made.is_err() {
            STARTED.store(false, Ordering::Relaxed);
        }
    }
    None
}

/// How many steps the case animation has (the drawing blends the two nearest).
pub const FRAMES: usize = 48;
/// Size of each view in px.
pub const W: u32 = 112;
pub const H: u32 = 100;
/// px per model unit (the case is 2.6 units wide).
pub const PPU: f32 = 23.0;

#[derive(Clone, Copy)]
struct V(f32, f32, f32);
impl std::ops::Add for V {
    type Output = V;
    fn add(self, o: V) -> V {
        V(self.0 + o.0, self.1 + o.1, self.2 + o.2)
    }
}
impl std::ops::Sub for V {
    type Output = V;
    fn sub(self, o: V) -> V {
        V(self.0 - o.0, self.1 - o.1, self.2 - o.2)
    }
}
impl std::ops::Mul<f32> for V {
    type Output = V;
    fn mul(self, k: f32) -> V {
        V(self.0 * k, self.1 * k, self.2 * k)
    }
}
impl V {
    fn dot(self, o: V) -> f32 {
        self.0 * o.0 + self.1 * o.1 + self.2 * o.2
    }
    fn len(self) -> f32 {
        self.dot(self).sqrt()
    }
    fn norm(self) -> V {
        self * (1.0 / self.len().max(1e-9))
    }
    fn div(self, o: V) -> V {
        V(self.0 / o.0, self.1 / o.1, self.2 / o.2)
    }
    fn abs(self) -> V {
        V(self.0.abs(), self.1.abs(), self.2.abs())
    }
}

fn smin(a: f32, b: f32, k: f32) -> f32 {
    let h = (0.5 + 0.5 * (b - a) / k).clamp(0.0, 1.0);
    b * (1.0 - h) + a * h - k * h * (1.0 - h)
}
fn ell(p: V, c: V, r: V) -> f32 {
    let q = (p - c).div(r);
    let k0 = q.len();
    let k1 = q.div(r).len();
    k0 * (k0 - 1.0) / k1.max(1e-6)
}
fn cap(p: V, a: V, b: V, r: f32) -> f32 {
    let (pa, ba) = (p - a, b - a);
    let h = (pa.dot(ba) / ba.dot(ba)).clamp(0.0, 1.0);
    (pa - ba * h).len() - r
}
fn rbox(p: V, b: V, r: f32) -> f32 {
    let q = p.abs() - b + V(r, r, r);
    V(q.0.max(0.0), q.1.max(0.0), q.2.max(0.0)).len() + q.0.max(q.1.max(q.2)).min(0.0) - r
}

/// One AirPods Pro bud (head, tip, stem) in its own units: the head is about 2 wide.
fn bud(p: V) -> f32 {
    let body = smin(
        ell(p, V(0.0, 0.0, 0.0), V(1.02, 0.84, 0.76)),
        cap(p, V(-0.42, -0.35, -0.05), V(-0.56, -1.75, -0.12), 0.30),
        0.35,
    );
    smin(body, ell(p, V(0.74, -0.20, 0.34), V(0.42, 0.44, 0.44)), 0.08)
}

/// The seam between the lid and the base, and the hinge line at the back of it.
const SEAM: f32 = 0.22;
const HINGE_Z: f32 = -0.50;
const HALF: V = V(1.30, 0.98, 0.52);

/// The case with its lid opened by `lid` radians: (distance, is a bud).
fn case(p: V, lid: f32) -> (f32, bool) {
    // a thin rounded shell, cut at the seam into the base and the lid
    let shell = |q: V| {
        let outer = rbox(q, HALF, 0.74);
        outer.max(-(outer + 0.07))
    };
    let base = shell(p).max(p.1 - (SEAM - 0.012));
    // the lid turns about the hinge along the back edge
    let (s, c) = lid.sin_cos();
    let h = p - V(0.0, SEAM, HINGE_Z);
    let q = V(h.0, c * h.1 - s * h.2, s * h.1 + c * h.2) + V(0.0, SEAM, HINGE_Z);
    let top = shell(q).max(-(q.1 - (SEAM + 0.012)));
    // the insert the buds sit in, and the two buds lying in it with their heads showing
    let insert = rbox(p - V(0.0, -0.52, 0.0), V(1.20, 0.52, 0.44), 0.5);
    let k = 0.40;
    let b1 = bud((p - V(-0.56, 0.02, 0.04)) * (1.0 / k)) * k;
    let pm = p - V(0.56, 0.02, 0.04);
    let b2 = bud(V(-pm.0, pm.1, pm.2) * (1.0 / k)) * k;
    let buds = b1.min(b2);
    let solid = base.min(top).min(insert);
    if buds < solid {
        (buds, true)
    } else {
        (solid, false)
    }
}

/// Where the case is at step `t` (0..1) of the connect animation: (yaw, pitch, roll, lid), in radians.
/// It tumbles in closed, settles facing us, then the lid swings open over the buds.
fn pose(t: f32) -> (f32, f32, f32, f32) {
    let ease = |x: f32| {
        let x = x.clamp(0.0, 1.0);
        x * x * (3.0 - 2.0 * x)
    };
    let a = ease(t / 0.6);
    let b = ease((t - 0.55) / 0.45);
    let deg = std::f32::consts::PI / 180.0;
    let yaw = (-230.0 * (1.0 - a) - 18.0 * b) * deg;
    let pitch = (55.0 * (1.0 - a) - 12.0 - 30.0 * b) * deg;
    let roll = (35.0 * (1.0 - a)) * deg;
    let lid = 108.0 * b * deg;
    (yaw, pitch, roll, lid)
}

/// One step `t` (0..1) of the animation as premultiplied BGRA, `W` x `H`.
pub fn render_view(t: f32) -> Vec<u8> {
    const SS: usize = 3;
    let (yaw, pitch, roll, lid) = pose(t);
    let (sy, cy) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    let (sr, cr) = roll.sin_cos();
    // world -> model: undo the roll (about z), then the pitch (about x), then the yaw (about y)
    let rot = |v: V| {
        let v = V(cr * v.0 + sr * v.1, -sr * v.0 + cr * v.1, v.2);
        let v = V(v.0, cp * v.1 - sp * v.2, sp * v.1 + cp * v.2);
        V(cy * v.0 - sy * v.2, v.1, sy * v.0 + cy * v.2)
    };
    let scene = |p: V| case(p, lid);
    let normal = |p: V| {
        let e = 1e-3;
        let d = |q: V| scene(q).0;
        V(
            d(p + V(e, 0.0, 0.0)) - d(p - V(e, 0.0, 0.0)),
            d(p + V(0.0, e, 0.0)) - d(p - V(0.0, e, 0.0)),
            d(p + V(0.0, 0.0, e)) - d(p - V(0.0, 0.0, e)),
        )
        .norm()
    };
    let rd = rot(V(0.0, 0.0, -1.0));
    let view = rd * -1.0;
    let key = rot(V(-0.75, 0.9, 0.45).norm());
    let fill = rot(V(0.8, 0.1, 0.6).norm());
    let rim = rot(V(0.3, 0.4, -1.0).norm());
    let half = (key + view).norm();
    let (w, h) = (W as usize, H as usize);
    let mut out = vec![0u8; w * h * 4];
    let unit = PPU * SS as f32;
    for py in 0..h {
        for px in 0..w {
            let (mut acc, mut cov) = (0.0f32, 0.0f32);
            for sy2 in 0..SS {
                for sx in 0..SS {
                    let x = ((px * SS + sx) as f32 + 0.5 - (w * SS) as f32 * 0.5) / unit;
                    let y = -((py * SS + sy2) as f32 + 0.5 - (h * SS) as f32 * 0.5) / unit;
                    if x * x + y * y > 2.3 * 2.3 {
                        continue;
                    }
                    let ro = rot(V(x, y, 5.0));
                    let mut t = 0.0f32;
                    let mut hit = false;
                    for _ in 0..96 {
                        let d = scene(ro + rd * t).0;
                        if d < 1e-3 {
                            hit = true;
                            break;
                        }
                        t += d * 0.9;
                        if t > 10.0 {
                            break;
                        }
                    }
                    if !hit {
                        continue;
                    }
                    let p = ro + rd * t;
                    let is_bud = scene(p).1;
                    let n = normal(p);
                    let mut ao = 1.0f32;
                    for k in 1..6 {
                        let hh = 0.06 * k as f32;
                        ao -= (hh - scene(p + n * hh).0) / (1u32 << k) as f32 * 2.2;
                    }
                    let ao = ao.clamp(0.0, 1.0);
                    let ndl = n.dot(key).max(0.0);
                    let ndf = n.dot(fill).max(0.0);
                    let ndr = n.dot(rim).max(0.0);
                    let alb = 1.0;
                    let spec = n.dot(half).max(0.0).powi(40) * 0.35;
                    let fres = (1.0 - n.dot(view).max(0.0)).powi(3);
                    let _ = is_bud;
                    let col = alb * (0.70 + 0.26 * ndl + 0.10 * ndf) * (0.66 + 0.34 * ao) + 0.12 * ndr * fres + spec;
                    acc += col.clamp(0.0, 1.0).powf(1.0 / 1.15);
                    cov += 1.0;
                }
            }
            let k = 1.0 / (SS * SS) as f32;
            let v = (acc * k * 255.0).round().clamp(0.0, 255.0) as u8;
            let a = (cov * k * 255.0).round().clamp(0.0, 255.0) as u8;
            let i = (py * w + px) * 4;
            out[i] = v;
            out[i + 1] = v;
            out[i + 2] = v;
            out[i + 3] = a;
        }
    }
    out
}
