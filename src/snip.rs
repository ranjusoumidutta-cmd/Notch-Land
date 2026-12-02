//! Win+S: the screen freezes under a dim veil and a crosshair follows the pointer. Drag over what Siri should
//! look at (Enter takes the whole screen, Esc or the right button leaves). The chosen area goes to the launcher
//! as a PNG, where the Siri pill opens with a thumbnail of it and waits for the question.
//!
//! Cost: nothing exists until the first use. Nothing is drawn or timed while it is closed; while it is open it
//! draws only when the pointer moves.

use std::mem::size_of;
use std::path::PathBuf;

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_EXCLUDED_FROM_PEEK, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_DONOTROUND,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Compositor;

use crate::gfx::{Gfx, ImageData, Painter, Res, TextStyle};
use crate::host::Host;
use crate::util::{Color, Rect};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};

const CLASS: PCWSTR = w!("DynamicNotch.Snip");
/// The smallest area that counts as chosen (dips).
const MIN_SIDE: f32 = 6.0;
/// The timer that checks whether Siri is still open while the area is held.
const HOLD_TIMER: usize = 7;

pub struct Snip {
    hwnd: HWND,
    host: Host,
    res: Res,
    open: bool,
    /// Pixels per dip, and the screen taken: left, top, width, height (pixels).
    scale: f32,
    win_px: (i32, i32, i32, i32),
    /// The frozen screen: as a picture for drawing and as it was taken (B, G, R, unused).
    img: Option<ImageData>,
    shot: Vec<u32>,
    /// Where the button went down, where the pointer is (dips), and whether the button is down.
    from: (f32, f32),
    at: (f32, f32),
    down: bool,
    /// The finished PNG, until the app takes it.
    result: Option<Vec<u8>>,
    /// After the area is chosen it stays on screen (the rest blurred) until Siri is put away: whether it is held,
    /// the window just above it (Siri), the blurred screen, and the area's picture with where it goes (dips).
    held: bool,
    above: isize,
    held_blur: Option<ImageData>,
    held_pic: Option<(Rect, ImageData)>,
    /// The windows on the frozen screen that a click picks (dips, the one in front first), and the one under the
    /// pointer.
    wins: Vec<Rect>,
    hover: Option<Rect>,
}

impl Snip {
    pub fn new(gfx: &Gfx, compositor: Compositor) -> windows::core::Result<Self> {
        let hwnd = create_window()?;
        let host = Host::new_shared(hwnd, gfx, 64, 64, compositor)?;
        let res = Res::new(gfx)?;
        Ok(Self {
            hwnd,
            host,
            res,
            open: false,
            scale: 1.0,
            win_px: (0, 0, 0, 0),
            img: None,
            shot: Vec::new(),
            from: (0.0, 0.0),
            at: (0.0, 0.0),
            down: false,
            result: None,
            held: false,
            above: 0,
            held_blur: None,
            held_pic: None,
            wins: Vec::new(),
            hover: None,
        })
    }

    pub fn recover(&mut self, gfx: &Gfx) {
        let _ = self.host.set_rendering_device(gfx);
        if let Ok(r) = Res::new(gfx) {
            self.res = r;
        }
        self.draw(gfx);
    }

    /// The finished PNG, once (None while nothing was chosen).
    pub fn take_result(&mut self) -> Option<Vec<u8>> {
        self.result.take()
    }

    pub fn toggle(&mut self, gfx: &Gfx) {
        if self.open {
            self.close();
        } else {
            self.show(gfx);
        }
    }

    /// Freeze the screen the pointer is on and put the veil over it.
    fn show(&mut self, gfx: &Gfx) {
        unsafe {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(mon, &mut mi).as_bool() {
                return;
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let m = mi.rcMonitor;
            let (wpx, hpx) = (m.right - m.left, m.bottom - m.top);
            // the copy is taken before the veil exists, so the veil is not in it
            let Some(shot) = crate::refract::grab(m.left, m.top, wpx, hpx) else {
                crate::log!("snip: the screen could not be copied ({wpx}x{hpx})");
                return;
            };
            let mut bytes = Vec::with_capacity(shot.px.len() * 4);
            for p in &shot.px {
                bytes.extend_from_slice(&(p | 0xFF00_0000).to_le_bytes());
            }
            if let Some(old) = self.img.take() {
                self.res.forget(old.id);
            }
            self.img = Some(ImageData::from_pbgra(shot.w as u32, shot.h as u32, bytes));
            self.shot = shot.px;
            let resized = (wpx, hpx) != (self.win_px.2, self.win_px.3);
            self.scale = (dx as f32 / 96.0).max(0.5);
            self.win_px = (m.left, m.top, wpx, hpx);
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), m.left, m.top, wpx, hpx, SWP_NOACTIVATE);
            if resized {
                let _ = self.host.resize(wpx, hpx);
            }
            self.at = ((pt.x - m.left) as f32 / self.scale, (pt.y - m.top) as f32 / self.scale);
            self.wins = pickable_windows(m.left, m.top, wpx, hpx, self.scale);
            self.hover = self.wins.iter().find(|r| r.contains(self.at.0, self.at.1)).copied();
            self.down = false;
            self.open = true;
            self.result = None;
            self.draw(gfx);
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            if !SetForegroundWindow(self.hwnd).as_bool() || GetForegroundWindow() != self.hwnd {
                // Windows only lets the window in front take the focus: a harmless key tap unlocks it
                let inputs = [key_input(VK_MENU, false), key_input(VK_MENU, true)];
                SendInput(&inputs, size_of::<INPUT>() as i32);
                let _ = SetForegroundWindow(self.hwnd);
            }
            let _ = SetFocus(Some(self.hwnd));
        }
    }

    fn close(&mut self) {
        if !self.open {
            return;
        }
        self.open = false;
        self.down = false;
        self.held = false;
        self.above = 0;
        for img in [self.held_blur.take(), self.held_pic.take().map(|p| p.1)].into_iter().flatten() {
            self.res.forget(img.id);
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), HOLD_TIMER);
        }
        self.shot = Vec::new();
        if let Some(old) = self.img.take() {
            self.res.forget(old.id);
        }
        unsafe {
            let _ = ReleaseCapture();
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    /// The chosen area, in dips (None: nothing is chosen yet).
    fn sel(&self) -> Option<Rect> {
        if !self.down {
            return None;
        }
        let (x0, x1) = (self.from.0.min(self.at.0), self.from.0.max(self.at.0));
        let (y0, y1) = (self.from.1.min(self.at.1), self.from.1.max(self.at.1));
        Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
    }

    /// Cut `area` (pixels of the screen copy) out as a PNG and hand it over.
    fn finish(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let (sw, sh) = (self.win_px.2.max(0) as usize, self.win_px.3.max(0) as usize);
        let (x, y) = (x.min(sw), y.min(sh));
        let (w, h) = (w.min(sw - x), h.min(sh - y));
        if w < 4 || h < 4 || self.shot.len() < sw * sh {
            self.close();
            return;
        }
        let mut px = Vec::with_capacity(w * h * 4);
        for row in y..y + h {
            for p in &self.shot[row * sw + x..row * sw + x + w] {
                px.extend_from_slice(&(p | 0xFF00_0000).to_le_bytes());
            }
        }
        self.result = png_encode(w as u32, h as u32, &px);
        // the area stays on screen while Siri looks at it (not the whole screen: there is nothing round it)
        if self.result.is_some() && (w, h) != (sw, sh) {
            self.hold(x, y, w, h);
        } else {
            self.close();
        }
    }

    /// Keep the chosen area on screen where it was: sharp, a rounded card whose rim is bent and softened like
    /// Apple's glass (it shows what lies a little further in, each colour bent a touch differently, with a fine
    /// line of light round it), over the rest of the frozen screen, blurred. It stays until Siri is put away.
    fn hold(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let (sw, sh) = (self.win_px.2.max(0) as usize, self.win_px.3.max(0) as usize);
        if w < 4 || h < 4 || sw == 0 || sh == 0 || self.shot.len() < sw * sh {
            return;
        }
        let k = self.scale.max(0.5);
        // the whole screen, lightly blurred (half size, stretched back up)
        const SMALL: usize = 2;
        let (small, bw, bh) = shrink_blur(&self.shot, sw, sh, SMALL, 1);
        let shot = &self.shot;
        let chan = |p: u32, c: usize| ((p >> (8 * c)) & 255) as f32;
        // the frozen screen at a point (screen pixels), smoothly between pixels
        let sharp = |fx: f32, fy: f32, c: usize| -> f32 {
            let (fx, fy) = (fx.clamp(0.0, sw as f32 - 1.001), fy.clamp(0.0, sh as f32 - 1.001));
            let (x0, y0) = (fx as usize, fy as usize);
            let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
            let at = |xx: usize, yy: usize| chan(shot[yy.min(sh - 1) * sw + xx.min(sw - 1)], c);
            let top = at(x0, y0) * (1.0 - tx) + at(x0 + 1, y0) * tx;
            let bot = at(x0, y0 + 1) * (1.0 - tx) + at(x0 + 1, y0 + 1) * tx;
            top * (1.0 - ty) + bot * ty
        };
        // the blurred screen at a point (screen pixels)
        let soft = |fx: f32, fy: f32, c: usize| -> f32 {
            let (fx, fy) = (
                (fx / SMALL as f32 - 0.5).clamp(0.0, bw as f32 - 1.001),
                (fy / SMALL as f32 - 0.5).clamp(0.0, bh as f32 - 1.001),
            );
            let (x0, y0) = (fx as usize, fy as usize);
            let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
            let at = |xx: usize, yy: usize| small[(yy.min(bh - 1) * bw + xx.min(bw - 1)) * 4 + c] as f32;
            let top = at(x0, y0) * (1.0 - tx) + at(x0 + 1, y0) * tx;
            let bot = at(x0, y0 + 1) * (1.0 - tx) + at(x0 + 1, y0 + 1) * tx;
            top * (1.0 - ty) + bot * ty
        };
        let (hw, hh) = (w as f32 * 0.5, h as f32 * 0.5);
        let rad = (18.0 * k).min(hw.min(hh));
        let band = (30.0 * k).min(hw.min(hh) * 0.6).max(1.0);
        let line = 1.5 * k;
        let mut pic = vec![0u8; w * h * 4];
        for j in 0..h {
            let py = j as f32 + 0.5 - hh;
            for i in 0..w {
                let px = i as f32 + 0.5 - hw;
                // how far inside the rounded card (pixels) and the way out of it
                let (qx, qy) = (px.abs() - hw + rad, py.abs() - hh + rad);
                let (d, nx, ny) = if qx > 0.0 && qy > 0.0 {
                    let l = (qx * qx + qy * qy).sqrt().max(1e-4);
                    (rad - l, qx / l * px.signum(), qy / l * py.signum())
                } else if qx > qy {
                    (hw - px.abs(), px.signum(), 0.0)
                } else {
                    (hh - py.abs(), 0.0, py.signum())
                };
                let a = (d + 0.5).clamp(0.0, 1.0);
                if a <= 0.0 {
                    continue;
                }
                let (sx, sy) = ((x + i) as f32 + 0.5, (y + j) as f32 + 0.5);
                // 1 at the rim, 0 where the band ends
                let t = (1.0 - d / band).clamp(0.0, 1.0);
                let o = (j * w + i) * 4;
                let mut rgb = [0f32; 3];
                if t <= 0.0 {
                    let p = shot[(y + j).min(sh - 1) * sw + (x + i).min(sw - 1)];
                    for (c, v) in rgb.iter_mut().enumerate() {
                        *v = chan(p, c);
                    }
                } else {
                    // the rim shows what is further in (pulled toward the edge, more right at the rim), blurring as
                    // it goes; blue is pulled a little more than red, so a faint rainbow runs round the edge
                    let pull = band * 0.9 * t * t;
                    let mix = 0.8 * t.powf(1.6);
                    for (c, v) in rgb.iter_mut().enumerate() {
                        let off = pull * (1.0 + (1.0 - c as f32) * 0.08);
                        let (fx, fy) = (sx - nx * off - 0.5, sy - ny * off - 0.5);
                        *v = sharp(fx, fy, c) * (1.0 - mix) + soft(fx, fy, c) * mix;
                    }
                    // a soft glow inside the rim and a fine line of light at it, brightest where the light falls
                    // (from the top left)
                    let lit = (-(nx * 0.55 + ny * 0.83)).max(0.0);
                    let edge = (1.0 - d / line).clamp(0.0, 1.0);
                    let glow = 0.10 * t * t * t + edge * (0.22 + 0.45 * lit);
                    for v in rgb.iter_mut() {
                        *v += (255.0 - *v) * glow;
                    }
                }
                for c in 0..3 {
                    pic[o + c] = (rgb[c] * a).round().clamp(0.0, 255.0) as u8;
                }
                pic[o + 3] = (a * 255.0).round() as u8;
            }
        }
        for img in [self.held_blur.take(), self.held_pic.take().map(|p| p.1)].into_iter().flatten() {
            self.res.forget(img.id);
        }
        self.held_blur = Some(ImageData::from_pbgra(bw as u32, bh as u32, small));
        let r = Rect::new(x as f32 / k, y as f32 / k, w as f32 / k, h as f32 / k);
        self.held_pic = Some((r, ImageData::from_pbgra(w as u32, h as u32, pic)));
        self.held = true;
        self.down = false;
    }

    /// Siri is on the screen: the held area goes just under it, and is put away once Siri is.
    pub fn hold_under(&mut self, over: HWND) {
        if !self.held {
            return;
        }
        self.above = over.0 as isize;
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(over), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            SetTimer(Some(self.hwnd), HOLD_TIMER, 200, None);
        }
    }

    /// Put the held area away now (Siri could not open).
    pub fn release(&mut self) {
        self.close();
    }

    pub fn handle(&mut self, gfx: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let pos = |s: &Self| {
            let (x, y) = (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32);
            (x as f32 / s.scale.max(0.1), y as f32 / s.scale.max(0.1))
        };
        match msg {
            WM_ACTIVATE => {
                // it is a pop-up: another window in front puts it away
                if (wp.0 & 0xFFFF) == 0 && self.open && !self.held {
                    self.close();
                }
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_SETCURSOR => {
                unsafe {
                    if let Ok(c) = LoadCursorW(None, if self.held { IDC_ARROW } else { IDC_CROSS }) {
                        SetCursor(Some(c));
                    }
                }
                Some(LRESULT(1))
            }
            // while the area is held: a click or Esc puts it away (it also goes when Siri does)
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_LBUTTONDOWN | WM_RBUTTONDOWN if self.held => {
                if (msg != WM_KEYDOWN && msg != WM_SYSKEYDOWN) || VIRTUAL_KEY(wp.0 as u16) == VK_ESCAPE {
                    self.close();
                }
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE | WM_LBUTTONUP if self.held => Some(LRESULT(0)),
            WM_TIMER if self.held => {
                let gone = self.above == 0 || unsafe { !IsWindowVisible(HWND(self.above as *mut _)).as_bool() };
                if gone {
                    self.close();
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN if self.open => {
                match VIRTUAL_KEY(wp.0 as u16) {
                    VK_ESCAPE => self.close(),
                    VK_RETURN => {
                        // no area: the whole screen
                        let (w, h) = (self.win_px.2.max(0) as usize, self.win_px.3.max(0) as usize);
                        self.finish(0, 0, w, h);
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN if self.open => {
                self.from = pos(self);
                self.at = self.from;
                self.down = true;
                unsafe {
                    SetCapture(self.hwnd);
                }
                self.draw(gfx);
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE if self.open => {
                self.at = pos(self);
                if !self.down {
                    self.hover = self.wins.iter().find(|r| r.contains(self.at.0, self.at.1)).copied();
                }
                self.draw(gfx);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP if self.open => {
                self.at = pos(self);
                let sel = self.sel();
                self.down = false;
                unsafe {
                    let _ = ReleaseCapture();
                }
                match sel {
                    Some(r) if r.w >= MIN_SIDE && r.h >= MIN_SIDE => {
                        let k = self.scale;
                        self.finish(
                            (r.x * k).round().max(0.0) as usize,
                            (r.y * k).round().max(0.0) as usize,
                            (r.w * k).round() as usize,
                            (r.h * k).round() as usize,
                        );
                        if self.held {
                            self.draw(gfx);
                        }
                    }
                    // a click without a drag: the window under the pointer (or aim again when there is none)
                    _ => match self.hover {
                        Some(r) => {
                            let k = self.scale;
                            self.finish(
                                (r.x * k).round().max(0.0) as usize,
                                (r.y * k).round().max(0.0) as usize,
                                (r.w * k).round() as usize,
                                (r.h * k).round() as usize,
                            );
                            if self.held {
                                self.draw(gfx);
                            }
                        }
                        None => self.draw(gfx),
                    },
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN if self.open => {
                self.close();
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn draw(&mut self, gfx: &Gfx) {
        if !self.open || self.win_px.2 == 0 {
            return;
        }
        let Some(img) = self.img.clone() else { return };
        let (dc, _) = match self.host.begin_draw() {
            Ok(v) => v,
            Err(err) => {
                crate::log!("snip: begin_draw failed: {err}");
                return;
            }
        };
        let (sw, sh) = (self.win_px.2 as f32 / self.scale, self.win_px.3 as f32 / self.scale);
        let sel = self.sel();
        let (mx, my) = self.at;
        let held = if self.held { Some((self.held_blur.clone(), self.held_pic.clone())) } else { None };
        let hover = self.hover;
        {
            let mut p = Painter::new(dc, gfx, &mut self.res, self.scale, 0.0, 0.0);
            p.clear();
            let screen = Rect::new(0.0, 0.0, sw, sh);
            if let Some((b, pic)) = held.as_ref() {
                draw_held(&mut p, b.as_ref(), pic.as_ref(), sw, sh);
            } else {
                p.image(&img, screen, 0.0, 1.0);
                let veil = Color::rgba(0.0, 0.0, 0.02, 0.46);
                match sel {
                    Some(r) if r.w > 0.5 && r.h > 0.5 => {
                        // the veil in four pieces around the chosen area, which stays bright
                        p.fill_rounded(Rect::new(0.0, 0.0, sw, r.y), 0.0, veil);
                        p.fill_rounded(Rect::new(0.0, r.bottom(), sw, (sh - r.bottom()).max(0.0)), 0.0, veil);
                        p.fill_rounded(Rect::new(0.0, r.y, r.x, r.h), 0.0, veil);
                        p.fill_rounded(Rect::new(r.right(), r.y, (sw - r.right()).max(0.0), r.h), 0.0, veil);
                        p.stroke_rounded(r.expand(0.5), 0.0, 1.6, Color::white(0.96));
                        for (cx, cy) in [(r.x, r.y), (r.right(), r.y), (r.x, r.bottom()), (r.right(), r.bottom())] {
                            p.fill_circle(cx, cy, 4.5, Color::white(0.98));
                        }
                        // the size, under the area (or above it at the bottom of the screen)
                        let label = format!(
                            "{} \u{d7} {}",
                            (r.w * self.scale).round() as i32,
                            (r.h * self.scale).round() as i32
                        );
                        let st = TextStyle::new(12.0, Color::white(0.96)).semibold().center();
                        let (tw, _) = p.measure(&label, &st);
                        let cap = Rect::new(r.cx() - (tw + 22.0) * 0.5, 0.0, tw + 22.0, 24.0);
                        let cy = if r.bottom() + 40.0 < sh { r.bottom() + 12.0 } else { (r.y - 36.0).max(8.0) };
                        let cap = Rect::new(cap.x.clamp(8.0, (sw - cap.w - 8.0).max(8.0)), cy, cap.w, cap.h);
                        p.fill_rounded(cap, 12.0, Color::rgba(0.07, 0.07, 0.09, 0.88));
                        p.stroke_rounded(cap, 12.0, 0.8, Color::white(0.18));
                        p.text(&label, cap, &st);
                    }
                    _ => {
                        match hover {
                            // the window under the pointer stays bright, ringed in white; the rest is veiled
                            Some(r) => {
                                p.fill_rounded(Rect::new(0.0, 0.0, sw, r.y), 0.0, veil);
                                p.fill_rounded(Rect::new(0.0, r.bottom(), sw, (sh - r.bottom()).max(0.0)), 0.0, veil);
                                p.fill_rounded(Rect::new(0.0, r.y, r.x, r.h), 0.0, veil);
                                p.fill_rounded(Rect::new(r.right(), r.y, (sw - r.right()).max(0.0), r.h), 0.0, veil);
                                p.stroke_rounded(r.inset(1.0), 9.0, 2.0, Color::white(0.92));
                            }
                            None => p.fill_rounded(screen, 0.0, veil),
                        }
                        // a hint, at the top of the screen
                        let st = TextStyle::new(13.0, Color::white(0.94)).center();
                        let hint = "Click a window or drag over what Siri should look at   \u{b7}   Enter takes the whole screen   \u{b7}   Esc cancels";
                        let (tw, _) = p.measure(hint, &st);
                        let cap = Rect::new((sw - tw - 40.0) * 0.5, 36.0, tw + 40.0, 36.0);
                        p.fill_rounded(cap, 18.0, Color::rgba(0.07, 0.07, 0.09, 0.90));
                        p.stroke_rounded(cap, 18.0, 0.8, Color::white(0.18));
                        p.text(hint, cap, &st);
                    }
                }
                // the crosshair: two fine lines through the pointer, with a gap round it
                let line = Color::white(0.62);
                let gap = 7.0;
                p.line(0.0, my, (mx - gap).max(0.0), my, 1.0, line);
                p.line(mx + gap, my, sw, my, 1.0, line);
                p.line(mx, 0.0, mx, (my - gap).max(0.0), 1.0, line);
                p.line(mx, my + gap, mx, sh, 1.0, line);
                p.stroke_circle(mx, my, 2.0, 1.2, Color::white(0.95));
            }
        }
        if let Err(err) = self.host.end_draw() {
            crate::log!("snip: end_draw failed: {err}");
        }
        self.res.end_frame();
    }
}

/// The held area, drawn: the blurred screen, a light shade over it, and the chosen area sharp on top with a soft
/// shadow round it.
fn draw_held(p: &mut Painter, blur: Option<&ImageData>, pic: Option<&(Rect, ImageData)>, sw: f32, sh: f32) {
    let screen = Rect::new(0.0, 0.0, sw, sh);
    if let Some(b) = blur {
        p.image(b, screen, 0.0, 1.0);
    }
    p.fill_rounded(screen, 0.0, Color::rgba(0.0, 0.0, 0.02, 0.06));
    if let Some((r, img)) = pic {
        let rad = 18.0f32.min(r.w.min(r.h) * 0.5);
        for i in 0..6 {
            let f = i as f32 / 6.0;
            let al = 0.07 * (1.0 - f);
            p.stroke_rounded(r.expand(1.0 + f * 10.0), rad + 1.0 + f * 10.0, 2.0, Color::rgba(0.0, 0.0, 0.0, al));
        }
        p.image(img, *r, 0.0, 1.0);
    }
}

/// A screen copy (`w` x `h`, BGRA) shrunk `k` times by averaging and blurred with three box passes of radius `r`:
/// opaque premultiplied BGRA bytes, and the new size.
fn shrink_blur(src: &[u32], w: usize, h: usize, k: usize, r: usize) -> (Vec<u8>, usize, usize) {
    let k = k.max(1);
    let (w2, h2) = (w.div_ceil(k).max(1), h.div_ceil(k).max(1));
    let mut a = vec![255u8; w2 * h2 * 4];
    if src.len() >= w * h {
        for y in 0..h2 {
            for x in 0..w2 {
                let mut s = [0u32; 3];
                let mut n = 0u32;
                for yy in (y * k)..((y + 1) * k).min(h) {
                    for xx in (x * k)..((x + 1) * k).min(w) {
                        let p = src[yy * w + xx];
                        s[0] += p & 255;
                        s[1] += (p >> 8) & 255;
                        s[2] += (p >> 16) & 255;
                        n += 1;
                    }
                }
                let n = n.max(1);
                let o = (y * w2 + x) * 4;
                for c in 0..3 {
                    a[o + c] = (s[c] / n) as u8;
                }
            }
        }
    }
    // one box pass along a row or a column (`step` bytes apart), for the three colours
    let pass = |src: &[u8], dst: &mut [u8], start: usize, step: usize, len: usize| {
        let rr = r as isize;
        let n = (2 * r + 1) as u32;
        for c in 0..3 {
            let at = |i: isize| src[start + (i.clamp(0, len as isize - 1) as usize) * step + c] as u32;
            let mut sum: u32 = (-rr..=rr).map(at).sum();
            for i in 0..len {
                dst[start + i * step + c] = ((sum + n / 2) / n) as u8;
                sum = sum + at(i as isize + rr + 1) - at(i as isize - rr);
            }
        }
    };
    if r > 0 {
        let mut b = a.clone();
        for _ in 0..3 {
            for y in 0..h2 {
                pass(&a, &mut b, y * w2 * 4, 4, w2);
            }
            for x in 0..w2 {
                pass(&b, &mut a, x * 4, w2 * 4, h2);
            }
        }
    }
    (a, w2, h2)
}

/// A PNG of BGRA pixels, by way of a file in the temp folder (the encoder wants a place to write).
fn png_encode(w: u32, h: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    let path: PathBuf = std::env::temp_dir().join(format!(
        "notch_snip_{}.png",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
    ));
    let ok = unsafe { png_write(w, h, bgra, &path).is_ok() };
    let bytes = if ok { std::fs::read(&path).ok() } else { None };
    let _ = std::fs::remove_file(&path);
    bytes
}

pub(crate) unsafe fn png_write(w: u32, h: u32, bgra: &[u8], out: &std::path::Path) -> windows::core::Result<()> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::StructuredStorage::IPropertyBag2;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    let fail = || windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL);
    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let wide: Vec<u16> = out.to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let file = wic.CreateStream()?;
    file.InitializeFromFilename(PCWSTR(wide.as_ptr()), 0x4000_0000)?;
    let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
    enc.Initialize(&file, WICBitmapEncoderNoCache)?;
    let mut fr: Option<IWICBitmapFrameEncode> = None;
    let mut opts: Option<IPropertyBag2> = None;
    enc.CreateNewFrame(&mut fr, &mut opts)?;
    let fr = fr.ok_or_else(fail)?;
    fr.Initialize(opts.as_ref())?;
    fr.SetSize(w, h)?;
    let want = GUID_WICPixelFormat32bppBGRA;
    let mut got = want;
    fr.SetPixelFormat(&mut got)?;
    if got != want {
        return Err(fail());
    }
    fr.WritePixels(h, w * 4, bgra)?;
    fr.Commit()?;
    enc.Commit()?;
    Ok(())
}

fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(snip_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_CROSS)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            CLASS,
            w!("Dynamic Notch Snip"),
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
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_EXCLUDED_FROM_PEEK, &on as *const _ as _, 4);
        let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &none as *const _ as _, 4);
        Ok(hwnd)
    }
}

extern "system" fn snip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::window::with_app(|a| a.snip_message(msg, wp, lp)).flatten()
    }));
    match r {
        Ok(Some(v)) => v,
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn key_input(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(hwnd: *mut std::ffi::c_void, hdc: *mut std::ffi::c_void, flags: u32) -> i32;
}

/// One window's own pixels (whatever covers it does not matter) as a PNG, shrunk to fit about 2000 pixels.
pub fn window_png(h: isize) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::*;
    let hw = HWND(h as *mut std::ffi::c_void);
    unsafe {
        if !IsWindow(Some(hw)).as_bool() || IsIconic(hw).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(hw, &mut r).ok()?;
        let (w, ht) = (r.right - r.left, r.bottom - r.top);
        if !(16..=8192).contains(&w) || !(16..=8192).contains(&ht) {
            return None;
        }
        let screen = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let dc = CreateCompatibleDC(Some(screen));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -ht,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let out = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bmp) => {
                let mut png = None;
                if !bits.is_null() {
                    let old = SelectObject(dc, HGDIOBJ(bmp.0));
                    // 2 = PW_RENDERFULLCONTENT: windows drawn by the graphics card show up too
                    if PrintWindow(hw.0, dc.0, 2) != 0 {
                        let src = std::slice::from_raw_parts(bits as *const u8, w as usize * ht as usize * 4);
                        let k = (w.max(ht) as usize).div_ceil(2000).max(1);
                        png = shrink_png(src, w as usize, ht as usize, k);
                    }
                    SelectObject(dc, old);
                }
                let _ = DeleteObject(HGDIOBJ(bmp.0));
                png
            }
            Err(_) => None,
        };
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        out
    }
}

/// The picture made `k` times smaller (each new pixel is the average of a `k` x `k` block), opaque, as a PNG.
fn shrink_png(src: &[u8], w: usize, h: usize, k: usize) -> Option<Vec<u8>> {
    let (ow, oh) = (w / k, h / k);
    if ow == 0 || oh == 0 {
        return None;
    }
    let mut out = vec![255u8; ow * oh * 4];
    let n = (k * k) as u32;
    for y in 0..oh {
        for x in 0..ow {
            let mut acc = [0u32; 3];
            for dy in 0..k {
                let row = ((y * k + dy) * w + x * k) * 4;
                for dx in 0..k {
                    let i = row + dx * 4;
                    acc[0] += src[i] as u32;
                    acc[1] += src[i + 1] as u32;
                    acc[2] += src[i + 2] as u32;
                }
            }
            let o = (y * ow + x) * 4;
            out[o] = (acc[0] / n) as u8;
            out[o + 1] = (acc[1] / n) as u8;
            out[o + 2] = (acc[2] / n) as u8;
        }
    }
    png_encode(ow as u32, oh as u32, &out)
}

/// The windows on this screen that a click can pick (the one in front first), in dips on the frozen screen: shown,
/// not minimised or hidden away, not tool windows, the desktop or the taskbar, and not Notch-Land's own.
fn pickable_windows(left: i32, top: i32, w: i32, h: i32, scale: f32) -> Vec<Rect> {
    unsafe extern "system" fn add(hwnd: HWND, lp: LPARAM) -> BOOL {
        let list = &mut *(lp.0 as *mut Vec<HWND>);
        list.push(hwnd);
        BOOL(1)
    }
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(add), LPARAM(&mut all as *mut Vec<HWND> as isize));
    }
    let me = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
    let (sw, sh) = (w as f32 / scale, h as f32 / scale);
    let mut out = Vec::new();
    for hwnd in all {
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() || GetWindowTextLengthW(hwnd) == 0 {
                continue;
            }
            if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
                continue;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == me {
                continue;
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
            if cloaked != 0 {
                continue;
            }
            let mut cls = [0u16; 64];
            let n = (GetClassNameW(hwnd, &mut cls).max(0) as usize).min(cls.len());
            let cls = String::from_utf16_lossy(&cls[..n]);
            if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
                continue;
            }
            let mut rc = RECT::default();
            let size = size_of::<RECT>() as u32;
            if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut rc as *mut RECT as *mut _, size).is_err()
                && GetWindowRect(hwnd, &mut rc).is_err()
            {
                continue;
            }
            // only the part on this screen
            let x0 = ((rc.left - left) as f32 / scale).max(0.0);
            let y0 = ((rc.top - top) as f32 / scale).max(0.0);
            let x1 = ((rc.right - left) as f32 / scale).min(sw);
            let y1 = ((rc.bottom - top) as f32 / scale).min(sh);
            if x1 - x0 >= 40.0 && y1 - y0 >= 30.0 {
                out.push(Rect::new(x0, y0, x1 - x0, y1 - y0));
            }
        }
    }
    out
}
