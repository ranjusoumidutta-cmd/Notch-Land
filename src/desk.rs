//! Desktop widgets: small glass cards on the desktop (clock, calendar, weather, now playing, battery and
//! more). Each one is a window of its own that sits behind your programs; drag it anywhere and it stays
//! there. Switch them on and pick their size (small, medium, large) in Settings → Widgets.
//!
//! They are saved as `[desk] items = ["clock|m|120|80", ...]`: the widget, its size (s, m or l) and where
//! it is on the screen (left out: the next free place along the right edge).
//!
//! Cost: nothing exists until a widget is switched on. Each widget has one slow timer (a clock second, a
//! few seconds for the load, a minute for the calendar) and draws only on it.

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_EXCLUDED_FROM_PEEK, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_DONOTROUND,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Compositor;

use crate::gfx::{Gfx, Icon, Painter, Res, RimPic, TextStyle};
use crate::host::Host;
use crate::util::{Color, Rect};

const CLASS: PCWSTR = w!("DynamicNotch.Desk");
const T_TICK: usize = 1;
const T_GLASS: usize = 2;
const T_SNAP: usize = 3;
const WM_EXITSIZEMOVE: u32 = 0x0232;

/// The widgets: (id, name, icon for Settings).
pub const CHOICES: [(&str, &str, Icon); 13] = [
    ("clock", "Analog clock", Icon::Timer),
    ("digital", "Digital clock", Icon::Info),
    ("calendar", "Up next", Icon::Grid),
    ("month", "Month", Icon::Grid),
    ("progress", "Day, month and year", Icon::Pulse),
    ("weather", "Weather", Icon::Cloud),
    ("music", "Now playing", Icon::Music),
    ("battery", "Batteries", Icon::Bolt),
    ("screentime", "Screen Time", Icon::Timer),
    ("siri", "Ask Siri", Icon::Sparkle),
    ("cpu", "Processor", Icon::Cpu),
    ("memory", "Memory", Icon::Ram),
    ("disk", "Disk space", Icon::Folder),
];

/// The three sizes in dips (small, medium, large).
pub fn dims(size: u8) -> (f32, f32) {
    match size {
        0 => (158.0, 158.0),
        1 => (334.0, 158.0),
        _ => (334.0, 334.0),
    }
}

pub const AUTO: i32 = i32::MIN;

/// Pure helpers (no Windows in here, so they can be tested anywhere).
pub mod logic {
    use super::{AUTO, CHOICES};

    #[derive(Clone, PartialEq, Eq, Debug)]
    pub struct Spec {
        pub id: String,
        pub size: u8,
        pub x: i32,
        pub y: i32,
    }

    /// "clock|m|120|80" as a widget (unknown names, and a widget listed twice, are dropped).
    pub fn parse_items(items: &[String]) -> Vec<Spec> {
        let mut out: Vec<Spec> = Vec::new();
        for it in items {
            let mut p = it.split('|').map(str::trim);
            let id = p.next().unwrap_or("");
            if !CHOICES.iter().any(|c| c.0 == id) || out.iter().any(|s| s.id == id) {
                continue;
            }
            let size = match p.next().unwrap_or("m") {
                "s" => 0,
                "l" => 2,
                _ => 1,
            };
            let x = p.next().and_then(|v| v.parse().ok()).unwrap_or(AUTO);
            let y = p.next().and_then(|v| v.parse().ok()).unwrap_or(AUTO);
            out.push(Spec { id: id.to_string(), size, x, y });
        }
        out
    }

    pub fn encode(s: &Spec) -> String {
        let z = ['s', 'm', 'l'][s.size.min(2) as usize];
        if s.x == AUTO || s.y == AUTO {
            format!("{}|{}", s.id, z)
        } else {
            format!("{}|{}|{}|{}", s.id, z, s.x, s.y)
        }
    }

    /// The TOML array the settings file holds.
    pub fn list_value(specs: &[Spec]) -> String {
        format!("[{}]", specs.iter().map(|s| format!("\"{}\"", encode(s))).collect::<Vec<_>>().join(", "))
    }

    /// Places for widgets that have none: down the right edge of a `w` x `h` area, then the next column
    /// to the left. `sizes` are the widgets' pixel sizes.
    pub fn auto_slots(sizes: &[(i32, i32)], w: i32, h: i32, margin: i32) -> Vec<(i32, i32)> {
        let (mut x, mut y, mut col_w) = (w - margin, margin, 0);
        let mut out = Vec::new();
        for &(sw, sh) in sizes {
            if y + sh > h - margin && y > margin {
                x -= col_w + margin;
                y = margin;
                col_w = 0;
            }
            col_w = col_w.max(sw);
            out.push((x - sw, y));
            y += sh + margin;
        }
        out
    }

    pub fn days_in_month(y: i32, m: i32) -> i32 {
        match m {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            _ => {
                if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                    29
                } else {
                    28
                }
            }
        }
    }

    /// 0 = Sunday.
    pub fn weekday(y: i32, m: i32, d: i32) -> i32 {
        const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
        let y = if m < 3 { y - 1 } else { y };
        (y + y / 4 - y / 100 + y / 400 + T[(m - 1).clamp(0, 11) as usize] + d) % 7
    }

    pub fn day_of_year(y: i32, m: i32, d: i32) -> i32 {
        (1..m).map(|k| days_in_month(y, k)).sum::<i32>() + d
    }

    pub fn clock12(h: i32) -> i32 {
        match h % 12 {
            0 => 12,
            n => n,
        }
    }

    pub fn gb(bytes: u64) -> String {
        let g = bytes as f64 / (1u64 << 30) as f64;
        if g >= 100.0 {
            format!("{g:.0} GB")
        } else {
            format!("{g:.1} GB")
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn items_round_trip() {
            let v = parse_items(&["clock|l|10|20".into(), "weather|s".into(), "nope|m".into(), "clock|s".into()]);
            assert_eq!(v.len(), 2);
            assert_eq!((v[0].size, v[0].x, v[0].y), (2, 10, 20));
            assert_eq!(v[1].x, AUTO);
            assert_eq!(encode(&v[0]), "clock|l|10|20");
            assert_eq!(encode(&v[1]), "weather|s");
            assert_eq!(list_value(&v), "[\"clock|l|10|20\", \"weather|s\"]");
        }

        #[test]
        fn calendar_maths() {
            assert_eq!(days_in_month(2024, 2), 29);
            assert_eq!(days_in_month(2026, 2), 28);
            // 2026-11-23 is a Monday, 2000-01-01 a Saturday
            assert_eq!(weekday(2026, 11, 23), 1);
            assert_eq!(weekday(2000, 1, 1), 6);
            assert_eq!(day_of_year(2026, 3, 1), 60);
        }

        #[test]
        fn slots_wrap_to_a_new_column() {
            let s = auto_slots(&[(300, 300), (300, 300), (300, 300)], 1000, 800, 20);
            assert_eq!(s[0], (680, 20));
            assert_eq!(s[1], (680, 340));
            assert_eq!(s[2].1, 20);
            assert!(s[2].0 < 680);
        }
    }
}

pub use logic::*;

// -- the windows ------------------------------------------------------------------------------------------

struct Wd {
    spec: Spec,
    hwnd: HWND,
    host: Host,
    res: Res,
    scale: f32,
    px: (i32, i32),
    /// The blurred wallpaper behind the card and the bending glass edge, once they are made.
    blur: Option<RimPic>,
    rim: Option<RimPic>,
    /// Fingerprints of the last screen copies (0 = make them again), whether new ones are wanted, and a count
    /// of the glass timer's beats.
    blur_sum: u64,
    rim_sum: u64,
    need: bool,
    beat: u32,
    /// Gliding into its spot: from, to (screen pixels), and since when.
    glide: Option<(f32, f32, f32, f32, std::time::Instant)>,
}

pub struct Desk {
    ws: Vec<Wd>,
    /// While a widget is dragged: the outline of where it will land, the spot (the widget's window and its
    /// top left), and the compositor the outline's window is made with.
    ghost: Option<Ghost>,
    target: Option<(isize, i32, i32)>,
    comp: Option<Compositor>,
}

/// The outline of the spot a dragged widget will land in.
struct Ghost {
    hwnd: HWND,
    host: Host,
    res: Res,
    px: (i32, i32),
    scale: f32,
}

impl Drop for Ghost {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl Desk {
    pub fn new() -> Self {
        usage_start();
        Self { ws: Vec::new(), ghost: None, target: None, comp: None }
    }

    pub fn is_empty(&self) -> bool {
        self.ws.is_empty()
    }

    /// Make the windows match `specs`: new ones appear, switched-off ones go, the size and place follow.
    pub fn sync(&mut self, gfx: &Gfx, comp: &Compositor, specs: Vec<Spec>, ui_scale: f32) {
        self.comp = Some(comp.clone());
        self.ws.retain(|w| specs.iter().any(|s| s.id == w.spec.id));
        let (sw, sh, left, top, dpi) = work_area();
        let scale = dpi * ui_scale;
        // places for the ones that have none, in the order they were switched on
        let blank: Vec<&Spec> = specs.iter().filter(|s| s.x == AUTO || s.y == AUTO).collect();
        let sizes: Vec<(i32, i32)> = blank
            .iter()
            .map(|s| {
                let d = dims(s.size);
                ((d.0 * scale).round() as i32, (d.1 * scale).round() as i32)
            })
            .collect();
        let slots = auto_slots(&sizes, sw, sh, (24.0 * scale) as i32);
        for spec in &specs {
            let d = dims(spec.size);
            let px = ((d.0 * scale).round() as i32, (d.1 * scale).round() as i32);
            let (x, y) = if spec.x == AUTO || spec.y == AUTO {
                let i = blank.iter().position(|b| b.id == spec.id).unwrap_or(0);
                let (ax, ay) = slots.get(i).copied().unwrap_or((24, 24));
                (left + ax, top + ay)
            } else {
                (spec.x, spec.y)
            };
            if let Some(w) = self.ws.iter_mut().find(|w| w.spec.id == spec.id) {
                let moved = spec.x != AUTO && spec.y != AUTO && {
                    let mut r = RECT::default();
                    unsafe {
                        GetWindowRect(w.hwnd, &mut r).is_ok() && ((r.left - x).abs() > 1 || (r.top - y).abs() > 1)
                    }
                };
                let resized = px != w.px || (scale - w.scale).abs() > 0.001 || spec.size != w.spec.size;
                w.spec = spec.clone();
                if moved || resized {
                    w.scale = scale;
                    w.place(x, y, px);
                    w.draw(gfx);
                }
                continue;
            }
            let Ok(hwnd) = create_window() else { continue };
            let Ok(host) = Host::new_shared(hwnd, gfx, px.0.max(8), px.1.max(8), comp.clone()) else {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                continue;
            };
            let Ok(res) = Res::new(gfx) else { continue };
            let mut w = Wd {
                spec: spec.clone(),
                hwnd,
                host,
                res,
                scale,
                px: (0, 0),
                blur: None,
                rim: None,
                blur_sum: 0,
                rim_sum: 0,
                need: true,
                beat: 0,
                glide: None,
            };
            w.place(x, y, px);
            unsafe {
                SetTimer(Some(hwnd), T_TICK, interval(&w.spec.id), None);
                SetTimer(Some(hwnd), T_GLASS, GLASS_MS, None);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            w.draw(gfx);
            self.ws.push(w);
        }
        // keep the order of the list
        self.ws.sort_by_key(|w| specs.iter().position(|s| s.id == w.spec.id).unwrap_or(usize::MAX));
    }

    pub fn recover(&mut self, gfx: &Gfx) {
        for w in &mut self.ws {
            let _ = w.host.set_rendering_device(gfx);
            if let Ok(r) = Res::new(gfx) {
                w.res = r;
            }
            w.blur = None;
            w.rim = None;
            w.invalidate();
            w.draw(gfx);
        }
    }

    pub fn handle(&mut self, gfx: &Gfx, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let i = self.ws.iter().position(|w| w.hwnd == hwnd)?;
        match msg {
            // the whole card is a handle: Windows moves the window itself
            // (but what can be clicked is clicked)
            WM_NCHITTEST => {
                let w = &self.ws[i];
                let (sx, sy) = ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetWindowRect(hwnd, &mut wr);
                }
                let hot = zone_at(&w.spec, (sx - wr.left as f32) / w.scale, (sy - wr.top as f32) / w.scale).is_some();
                Some(LRESULT(if hot { 1 } else { 2 }))
            }
            WM_SETCURSOR if (lp.0 & 0xFFFF) == 1 => {
                unsafe {
                    if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                        SetCursor(Some(c));
                    }
                }
                Some(LRESULT(1))
            }
            WM_LBUTTONUP => {
                let s = self.ws[i].scale;
                let (cx, cy) = ((lp.0 & 0xFFFF) as i16 as f32 / s, ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s);
                match zone_at(&self.ws[i].spec, cx, cy) {
                    Some(a @ (10 | 11)) => {
                        MONTH_OFF.fetch_add(if a == 10 { -1 } else { 1 }, Ordering::Relaxed);
                        self.ws[i].draw(gfx);
                    }
                    Some(a) => {
                        let mut wr = RECT::default();
                        unsafe {
                            let _ = GetWindowRect(hwnd, &mut wr);
                        }
                        if let Ok(mut g) = ACTION.lock() {
                            *g = Some((a, (wr.left + wr.right) / 2, wr.bottom));
                        }
                    }
                    None => {}
                }
                Some(LRESULT(0))
            }
            WM_MOUSEACTIVATE => Some(LRESULT(3)),
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_TIMER if wp.0 == T_GLASS => {
                self.ws[i].glass_tick(gfx);
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_TICK => {
                // (no drag going on: an outline left over goes)
                let down = unsafe {
                    windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(
                        windows::Win32::UI::Input::KeyboardAndMouse::VK_LBUTTON.0 as i32,
                    ) as u16
                        & 0x8000
                        != 0
                };
                if !down {
                    self.target = None;
                    self.ghost_hide();
                }
                self.ws[i].draw(gfx);
                Some(LRESULT(0))
            }
            // being dragged: the glass follows at once
            WM_MOVE => {
                self.ws[i].host.glass_follow();
                None
            }
            WM_MOVING => {
                let prop = unsafe { *(lp.0 as *const RECT) };
                match self.snap_spot(i, &prop) {
                    Some((tx, ty)) => {
                        self.target = Some((hwnd.0 as isize, tx, ty));
                        let s = self.ws[i].scale;
                        self.ghost_show(gfx, hwnd, tx, ty, prop.right - prop.left, prop.bottom - prop.top, s);
                    }
                    None => {
                        self.target = None;
                        self.ghost_hide();
                    }
                }
                None
            }
            WM_TIMER if wp.0 == T_SNAP => {
                if self.ws[i].glide_step() {
                    let all: Vec<Spec> = self.ws.iter().map(|w| w.spec.clone()).collect();
                    crate::config::set_value("desk", "items", &list_value(&all));
                }
                Some(LRESULT(0))
            }
            WM_ENTERSIZEMOVE => {
                self.target = None;
                None
            }
            WM_EXITSIZEMOVE if self.target.is_some() => {
                let (_, tx, ty) = self.target.take().unwrap_or_default();
                self.ghost_hide();
                let mut r = RECT::default();
                unsafe {
                    let _ = GetWindowRect(hwnd, &mut r);
                    let _ = SetWindowPos(hwnd, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
                let w = &mut self.ws[i];
                w.spec.x = tx;
                w.spec.y = ty;
                w.invalidate();
                w.glide = Some((r.left as f32, r.top as f32, tx as f32, ty as f32, std::time::Instant::now()));
                unsafe {
                    SetTimer(Some(hwnd), T_SNAP, 10, None);
                }
                Some(LRESULT(0))
            }
            WM_EXITSIZEMOVE => {
                self.ghost_hide();
                let mut r = RECT::default();
                unsafe {
                    let _ = GetWindowRect(hwnd, &mut r);
                    let _ = SetWindowPos(hwnd, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
                self.ws[i].spec.x = r.left;
                self.ws[i].spec.y = r.top;
                self.ws[i].invalidate();
                let all: Vec<Spec> = self.ws.iter().map(|w| w.spec.clone()).collect();
                crate::config::set_value("desk", "items", &list_value(&all));
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

impl Desk {
    /// The spot of the grid nearest to where widget `i` is being dragged (`prop`, screen pixels), preferring one
    /// that no other widget covers. None off the main screen (no grid there).
    fn snap_spot(&self, i: usize, prop: &RECT) -> Option<(i32, i32)> {
        let (sw, sh, left, top, _) = work_area();
        let (mx, my) = ((prop.left + prop.right) / 2, (prop.top + prop.bottom) / 2);
        if mx < left || mx > left + sw || my < top || my > top + sh {
            return None;
        }
        let s = self.ws[i].scale;
        let (pw, ph) = (prop.right - prop.left, prop.bottom - prop.top);
        // (8 dips from the screen's edges at most; widgets line up in a grid from either side, and with each other)
        let (pitch, m, gap) = (176.0 * s, (8.0 * s).round() as i32, (18.0 * s).round() as i32);
        let (x_min, x_max, y_min, y_max) = (left + m, left + sw - m - pw, top + m, top + sh - m - ph);
        let others: Vec<RECT> = self
            .ws
            .iter()
            .enumerate()
            .filter(|(k, _)| *k != i)
            .filter_map(|(_, w)| {
                let mut r = RECT::default();
                unsafe { GetWindowRect(w.hwnd, &mut r).ok()? };
                Some(r)
            })
            .collect();
        let mut xs: Vec<i32> = Vec::new();
        let mut ys: Vec<i32> = Vec::new();
        for c in 0..((sw as f32 / pitch) as i32 + 1) {
            let d = (c as f32 * pitch).round() as i32;
            xs.push(x_max - d);
            xs.push(x_min + d);
        }
        for r in 0..((sh as f32 / pitch) as i32 + 1) {
            let d = (r as f32 * pitch).round() as i32;
            ys.push(y_min + d);
            ys.push(y_max - d);
        }
        for o in &others {
            xs.extend([o.left, o.right - pw, o.right + gap, o.left - gap - pw]);
            ys.extend([o.top, o.bottom - ph, o.bottom + gap, o.top - gap - ph]);
        }
        xs.retain(|x| (x_min..=x_max).contains(x));
        ys.retain(|y| (y_min..=y_max).contains(y));
        xs.push(prop.left.clamp(x_min, x_max.max(x_min)));
        ys.push(prop.top.clamp(y_min, y_max.max(y_min)));
        let near = (2.0 * pitch).powi(2);
        let mut best: Option<(f32, i32, i32, bool)> = None;
        for &x in &xs {
            for &y in &ys {
                // (the free-hand spot is only a last resort: it is not lined up with anything)
                let loose = x == *xs.last().unwrap_or(&x) && !xs[..xs.len() - 1].contains(&x)
                    || y == *ys.last().unwrap_or(&y) && !ys[..ys.len() - 1].contains(&y);
                let free = !others
                    .iter()
                    .any(|o| x < o.right - 2 && x + pw > o.left + 2 && y < o.bottom - 2 && y + ph > o.top + 2);
                let d = ((x - prop.left) as f32).powi(2)
                    + ((y - prop.top) as f32).powi(2)
                    + if loose { 1.0e9 } else { 0.0 };
                let ok = free && d < near;
                let better = match best {
                    None => true,
                    Some((bd, _, _, bok)) => (ok && !bok) || (ok == bok && d < bd),
                };
                if better {
                    best = Some((d, x, y, ok));
                }
            }
        }
        best.map(|b| (b.1, b.2))
    }

    /// The outline at the spot (just under the dragged widget `over`), `w` x `h` pixels.
    #[allow(clippy::too_many_arguments)]
    fn ghost_show(&mut self, gfx: &Gfx, over: HWND, x: i32, y: i32, w: i32, h: i32, scale: f32) {
        if self.ghost.is_none() {
            let Some(comp) = self.comp.clone() else { return };
            let Ok(hwnd) = create_window() else { return };
            let Ok(host) = Host::new_shared(hwnd, gfx, w.max(8), h.max(8), comp) else {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return;
            };
            let Ok(res) = Res::new(gfx) else {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return;
            };
            self.ghost = Some(Ghost { hwnd, host, res, px: (0, 0), scale });
        }
        let Some(g) = self.ghost.as_mut() else { return };
        unsafe {
            let _ = SetWindowPos(g.hwnd, Some(over), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        if (w, h) == g.px && (scale - g.scale).abs() < 0.001 {
            return;
        }
        g.px = (w, h);
        g.scale = scale;
        let _ = g.host.resize(w, h);
        if let Ok((dc, _)) = g.host.begin_draw() {
            {
                let mut p = Painter::new(dc, gfx, &mut g.res, scale, 0.0, 0.0);
                p.smooth = true;
                p.clear();
                let r = Rect::new(0.0, 0.0, w as f32 / scale, h as f32 / scale);
                p.fill_rounded(r.inset(1.0), CORNER, Color::white(0.07));
                p.stroke_rounded(r.inset(1.0), CORNER, 1.0, Color::white(0.30));
            }
            let _ = g.host.end_draw();
            g.res.end_frame();
        }
    }

    fn ghost_hide(&mut self) {
        if let Some(g) = self.ghost.as_ref() {
            unsafe {
                let _ = ShowWindow(g.hwnd, SW_HIDE);
            }
        }
    }
}

impl Wd {
    fn place(&mut self, x: i32, y: i32, px: (i32, i32)) {
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_BOTTOM), x, y, px.0, px.1, SWP_NOACTIVATE);
        }
        if px != self.px {
            let _ = self.host.resize(px.0, px.1);
            // the old pictures are the wrong shape now
            self.blur = None;
            self.rim = None;
        }
        self.px = px;
        self.invalidate();
    }

    /// Make the glass again the next time the card has a clear view of the desktop.
    /// One step of the glide into the spot (true once it has arrived).
    fn glide_step(&mut self) -> bool {
        let Some((x0, y0, x1, y1, t0)) = self.glide else {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_SNAP);
            }
            return false;
        };
        let f = (t0.elapsed().as_secs_f32() / 0.22).min(1.0);
        let e = 1.0 - (1.0 - f).powi(3);
        let (x, y) = ((x0 + (x1 - x0) * e).round() as i32, (y0 + (y1 - y0) * e).round() as i32);
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        // (the move message comes back while the app is busy here: the glass is told directly)
        self.host.glass_follow();
        if f >= 1.0 {
            self.glide = None;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_SNAP);
            }
            return true;
        }
        false
    }

    fn invalidate(&mut self) {
        self.need = true;
        self.blur_sum = 0;
        self.rim_sum = 0;
    }

    /// The glass timer: copy the wallpaper behind the card (blurred, and bent along the rim) when it is wanted and
    /// nothing covers the card, so a window on top never ends up in the blur. Wanted: after a move, a resize, and
    /// every so often (the wallpaper may change). A copy that looks like the last one costs nothing more.
    fn glass_tick(&mut self, gfx: &Gfx) {
        self.beat = self.beat.wrapping_add(1);
        // KEEP_OUT: the card must stay out of screen copies (else its glass copies itself and the cards next to it,
        // which goes dark and messy); if something let it back in, it goes out again and the glass is made afresh
        let mut aff = 0u32;
        let ok =
            unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowDisplayAffinity(self.hwnd, &mut aff) }.is_ok();
        if ok && aff != WDA_EXCLUDEFROMCAPTURE.0 {
            let _ = unsafe { SetWindowDisplayAffinity(self.hwnd, WDA_EXCLUDEFROMCAPTURE) };
            self.invalidate();
        }
        // (the clear look's glass is live: no copies of the wallpaper are needed)
        if crate::menubar::clear_glass() {
            return;
        }
        if self.beat % 90 == 0 {
            self.need = true;
        }
        if !self.need || self.px.0 == 0 {
            return;
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut r) }.is_err() || !uncovered(self.hwnd, &r) {
            return;
        }
        self.need = false;
        let (x, y, w, h) = (r.left, r.top, r.right - r.left, r.bottom - r.top);
        let sc = self.scale;
        let rad = CORNER * sc;
        let Some(b) = crate::refract::bar_rim(x, y, w, h, rad, sc, glass_tune(), self.rim_sum) else { return };
        self.rim_sum = b.sum;
        let mut changed = false;
        if let Some(rim) = b.rim {
            self.rim = self.res.rim_pic(rim.x0, rim.y0, rim.w, rim.h, rim.step, &rim.px, sc);
            changed = true;
        }
        if let Some(pic) = crate::refract::live_blur(&[(x, y, w, h, rad)], sc, &mut self.blur_sum) {
            self.blur = self.res.rim_pic(pic.x0 - x, pic.y0 - y, pic.w, pic.h, pic.step, &pic.px, sc);
            changed = true;
        }
        if changed {
            self.draw(gfx);
        }
    }

    fn draw(&mut self, gfx: &Gfx) {
        if self.px.0 == 0 {
            return;
        }
        if matches!(self.spec.id.as_str(), "music") {
            music_refresh();
        }
        // (the clear look: the card is live liquid glass, like the Control Center's)
        let clear = crate::menubar::clear_glass();
        {
            let sc = self.scale;
            let (dw, dh) = dims(self.spec.size);
            if clear {
                self.host.set_glass_styles(&[8]);
                self.host.set_glass_bend(crate::host::bend_level());
                self.host.set_glass(&[(Rect::new(sc, sc, (dw - 2.0) * sc, (dh - 2.0) * sc), CORNER * sc, 1.0)]);
            } else {
                self.host.set_glass(&[]);
            }
        }
        let (dc, _) = match self.host.begin_draw() {
            Ok(v) => v,
            Err(err) => {
                crate::log!("desk: begin_draw failed: {err}");
                return;
            }
        };
        let (dw, dh) = dims(self.spec.size);
        {
            let Self { res, spec, scale, blur, rim, .. } = &mut *self;
            let mut p = Painter::new(dc, gfx, res, *scale, 0.0, 0.0);
            // Apple's smooth corners (the corners ease in instead of being plain quarter circles)
            p.smooth = true;
            p.clear();
            let r = Rect::new(0.0, 0.0, dw, dh);
            if clear {
                crate::menubar::glass_skin(&p, r.inset(1.0), CORNER);
            } else {
                match blur.as_ref() {
                    // the wallpaper, blurred, under a light dark tint (the words stay readable on any picture)
                    // (macOS 27's widgets: a clearer glass, only lightly darkened, with a bright frost toward the top)
                    Some(b) => {
                        p.fill_rim_rounded(b, r.inset(1.0), CORNER, 1.0);
                        p.fill_rounded(r.inset(1.0), CORNER, Color::rgba(0.05, 0.06, 0.09, 0.20));
                        if let Some(g) = p.path(|pb| pb.smooth_rounded_rect(r.inset(1.0), CORNER)) {
                            p.fill_geometry_vgrad(
                                &g,
                                r.y,
                                r.bottom(),
                                &[(0.0, Color::white(0.14)), (0.5, Color::white(0.07)), (1.0, Color::white(0.04))],
                            );
                        }
                    }
                    None => p.fill_rounded(r.inset(1.0), CORNER, Color::rgba(0.06, 0.07, 0.10, 0.88)),
                }
            }
            // the wide bending edge, then the thin light along it
            // (the clear look has its own hairline edge; otherwise the wide bending edge, then the thin light along it)
            if !clear {
                if let Some(g) = rim.as_ref() {
                    p.draw_rim_to(g, g.rect, 1.0);
                }
                // (the thick look's rim, or the old thin light)
                if crate::menubar::thick_glass() {
                    crate::menubar::thick_rim(&p, r.inset(1.0), CORNER);
                } else {
                    p.stroke_rounded_lit(r.inset(0.75), CORNER - 0.75, 1.6, &LIT);
                }
            }
            paint(&mut p, &spec.id, spec.size, r);
        }
        if let Err(err) = self.host.end_draw() {
            crate::log!("desk: end_draw failed: {err}");
        }
        self.res.end_frame();
    }
}

impl Drop for Wd {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_TICK);
            let _ = KillTimer(Some(self.hwnd), T_GLASS);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// The white light along the edge of a card, as on the buttons of the control center: bright in the top left and
/// bottom right corners, fading out toward the middle.
const LIT: [(f32, Color); 6] = [
    (0.00, Color::rgba(1.0, 1.0, 1.0, 0.85)),
    (0.14, Color::rgba(1.0, 1.0, 1.0, 0.42)),
    (0.34, Color::rgba(1.0, 1.0, 1.0, 0.08)),
    (0.66, Color::rgba(1.0, 1.0, 1.0, 0.08)),
    (0.86, Color::rgba(1.0, 1.0, 1.0, 0.38)),
    (1.00, Color::rgba(1.0, 1.0, 1.0, 0.75)),
];

/// The corner radius of every card (dips), how often the glass timer looks (ms).
const CORNER: f32 = 22.0;
const GLASS_MS: u32 = 500;

/// The look of the glass edge: a wide band (about a quarter of a small card) that pulls the wallpaper in strongly
/// toward the edge, with a little colour fringing and no hard highlight (the thin light is drawn separately).
fn glass_tune() -> crate::refract::Tune {
    let mut t = crate::refract::Tune::from(&crate::config::GlassCfg::default());
    t.edge_light = 0.0;
    t.width = 40.0;
    t.pull = 26.0;
    t.strength = 0.9;
    t.corner = 0.6;
    t
}

/// Whether nothing but the desktop (or another widget) lies over the card, tested at five points: only then is a
/// screen copy of what is behind it really the wallpaper.
fn uncovered(me: HWND, r: &RECT) -> bool {
    let (w, h) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
    [(0.5, 0.5), (0.15, 0.15), (0.85, 0.15), (0.15, 0.85), (0.85, 0.85)].iter().all(|&(fx, fy)| unsafe {
        let top = WindowFromPoint(POINT { x: r.left + (w * fx) as i32, y: r.top + (h * fy) as i32 });
        if top.0.is_null() || top == me {
            return true;
        }
        let root = GetAncestor(top, GA_ROOT);
        let mut name = [0u16; 40];
        let n = GetClassNameW(root, &mut name).max(0) as usize;
        matches!(String::from_utf16_lossy(&name[..n]).as_str(), "Progman" | "WorkerW" | "DynamicNotch.Desk")
    })
}

/// How often a widget redraws (ms).
fn interval(id: &str) -> u32 {
    match id {
        "clock" | "digital" => 1000,
        "cpu" => 2000,
        "music" => 2500,
        "memory" => 3000,
        "battery" => 15_000,
        "progress" | "weather" | "screentime" => 30_000,
        "siri" => 600_000,
        _ => 60_000,
    }
}

/// The main screen's work area: width, height, left, top, and its scale.
fn work_area() -> (i32, i32, i32, i32, f32) {
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let r = mi.rcWork;
            return (r.right - r.left, r.bottom - r.top, r.left, r.top, dx as f32 / 96.0);
        }
        (1280, 720, 0, 0, dx as f32 / 96.0)
    }
}

/// The pixel size of one dip for widgets (the screen's scale times the look's size).
pub fn scale_for(ui_scale: f32) -> f32 {
    work_area().4 * ui_scale
}

/// Settings: an icon was pressed. When the mouse button is let go somewhere else, that widget appears
/// there (switched on at its size, or moved if it was already on). The wait is on a thread of its own.
pub fn drag_from_icon(items: Vec<String>, id: String, ui_scale: f32) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    let _ = std::thread::Builder::new().name("desk-drag".into()).spawn(move || unsafe {
        let (mut a, mut b) = (POINT::default(), POINT::default());
        let _ = GetCursorPos(&mut a);
        let t0 = std::time::Instant::now();
        while GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000 != 0 && t0.elapsed().as_secs() < 30 {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let _ = GetCursorPos(&mut b);
        if (a.x - b.x).abs() + (a.y - b.y).abs() < 40 {
            return;
        }
        let mut specs = parse_items(&items);
        let size = specs.iter().find(|s| s.id == id).map(|s| s.size).unwrap_or(1);
        let (w, h) = dims(size);
        let s = scale_for(ui_scale);
        let (x, y) = (b.x - (w * s / 2.0) as i32, b.y - (h * s / 2.0) as i32);
        match specs.iter_mut().find(|s| s.id == id) {
            Some(sp) => {
                sp.x = x;
                sp.y = y;
            }
            None => specs.push(Spec { id, size, x, y }),
        }
        crate::config::set_value("desk", "items", &list_value(&specs));
    });
}

// -- what is shown ----------------------------------------------------------------------------------------

const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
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

struct Tm {
    y: i32,
    mo: i32,
    d: i32,
    dow: i32,
    h: i32,
    mi: i32,
    s: i32,
}

fn now() -> Tm {
    let t = unsafe { GetLocalTime() };
    Tm {
        y: t.wYear as i32,
        mo: t.wMonth as i32,
        d: t.wDay as i32,
        dow: t.wDayOfWeek as i32,
        h: t.wHour as i32,
        mi: t.wMinute as i32,
        s: t.wSecond as i32,
    }
}

fn txt(p: &mut Painter, s: &str, r: Rect, size: f32, a: f32, bold: bool, center: bool) {
    let mut st = TextStyle::new(size, Color::white(a));
    if bold {
        st = st.semibold();
    }
    if center {
        st = st.center();
    }
    p.text(s, r, &st);
}

fn paint(p: &mut Painter, id: &str, size: u8, r: Rect) {
    match id {
        "clock" => clock(p, size, r),
        "digital" => digital(p, size, r),
        "calendar" => calendar(p, size, r),
        "progress" => progress(p, size, r),
        "weather" => weather(p, size, r),
        "music" => music(p, size, r),
        "battery" => battery(p, size, r),
        "month" => month(p, size, r),
        "screentime" => screentime(p, size, r),
        "siri" => siri(p, size, r),
        "cpu" => {
            let cpu = crate::modules::stats::cpu_percent();
            let ram = ram_status().map(|m| m.0);
            let sub = match ram {
                Some(r) => format!("Memory {r}%"),
                None => String::new(),
            };
            let (f, m) = match cpu {
                Some(c) => (Some(c as f32 / 100.0), format!("{c}%")),
                None => (None, "\u{2014}".to_string()),
            };
            gauge(p, size, r, "Processor", f, &m, "Load right now", &sub, Color::rgba(0.40, 0.72, 1.0, 1.0));
        }
        "memory" => match ram_status() {
            Some((pct, total, avail)) => {
                let used = total.saturating_sub(avail);
                gauge(
                    p,
                    size,
                    r,
                    "Memory",
                    Some(pct as f32 / 100.0),
                    &format!("{pct}%"),
                    &format!("{} of {} used", gb(used), gb(total)),
                    &format!("{} free", gb(avail)),
                    Color::rgba(0.70, 0.52, 1.0, 1.0),
                );
            }
            None => gauge(p, size, r, "Memory", None, "\u{2014}", "", "", Color::white(0.5)),
        },
        "disk" => match disk_status() {
            Some((free, total)) => {
                let used = total.saturating_sub(free);
                let pct = if total > 0 { (used as f64 / total as f64 * 100.0).round() as u32 } else { 0 };
                gauge(
                    p,
                    size,
                    r,
                    "Disk (C:)",
                    Some(pct as f32 / 100.0),
                    &format!("{pct}%"),
                    &format!("{} free of {}", gb(free), gb(total)),
                    &format!("{} used", gb(used)),
                    Color::rgba(1.0, 0.65, 0.30, 1.0),
                );
            }
            None => gauge(p, size, r, "Disk", None, "\u{2014}", "", "", Color::white(0.5)),
        },
        _ => {}
    }
}

/// A ring that fills up (`frac` 0..1), with `main` inside it.
fn ring(p: &mut Painter, cx: f32, cy: f32, rad: f32, width: f32, frac: Option<f32>, _col: Color) {
    p.stroke_circle(cx, cy, rad, width, Color::white(0.14));
    if let Some(f) = frac {
        let f = f.clamp(0.0, 1.0);
        if f > 0.004 {
            p.arc(cx, cy, rad, 0.0, f * std::f32::consts::TAU, width, Color::white(0.95));
        }
    }
}

/// The common face of the load widgets: a ring and words, laid out for each size.
#[allow(clippy::too_many_arguments)]
fn gauge(
    p: &mut Painter,
    size: u8,
    r: Rect,
    title: &str,
    frac: Option<f32>,
    main: &str,
    sub1: &str,
    sub2: &str,
    col: Color,
) {
    match size {
        0 => {
            let rad = r.w.min(r.h) * 0.5 - 26.0;
            let (cx, cy) = (r.cx(), r.y + 14.0 + rad + 6.0);
            ring(p, cx, cy, rad, 9.0, frac, col);
            txt(p, main, Rect::centered(cx, cy, rad * 1.7, 34.0), 24.0, 1.0, true, true);
            txt(p, title, Rect::new(r.x, r.bottom() - 30.0, r.w, 20.0), 12.5, 0.60, false, true);
        }
        1 => {
            let rad = r.h * 0.5 - 22.0;
            let (cx, cy) = (r.x + 18.0 + rad, r.cy());
            ring(p, cx, cy, rad, 10.0, frac, col);
            txt(p, main, Rect::centered(cx, cy, rad * 1.7, 34.0), 24.0, 1.0, true, true);
            let x = cx + rad + 24.0;
            let w = r.right() - x - 14.0;
            txt(p, title, Rect::new(x, r.y + 26.0, w, 22.0), 14.0, 0.62, false, false);
            txt(p, main, Rect::new(x, r.y + 50.0, w, 40.0), 32.0, 1.0, true, false);
            txt(p, sub1, Rect::new(x, r.y + 94.0, w, 18.0), 12.0, 0.62, false, false);
            txt(p, sub2, Rect::new(x, r.y + 114.0, w, 18.0), 12.0, 0.45, false, false);
        }
        _ => {
            let rad = 98.0;
            let (cx, cy) = (r.cx(), r.y + 26.0 + rad);
            ring(p, cx, cy, rad, 15.0, frac, col);
            txt(p, main, Rect::centered(cx, cy, rad * 1.6, 56.0), 44.0, 1.0, true, true);
            txt(p, title, Rect::new(r.x, cy + rad + 14.0, r.w, 24.0), 17.0, 0.95, true, true);
            txt(p, sub1, Rect::new(r.x + 10.0, cy + rad + 40.0, r.w - 20.0, 20.0), 13.0, 0.62, false, true);
            txt(p, sub2, Rect::new(r.x + 10.0, cy + rad + 60.0, r.w - 20.0, 20.0), 13.0, 0.45, false, true);
        }
    }
}

fn digital(p: &mut Painter, size: u8, r: Rect) {
    let t = now();
    let time = format!("{}:{:02}", clock12(t.h), t.mi);
    let ampm = if t.h >= 12 { "PM" } else { "AM" };
    let date = format!("{}, {} {}", DAYS[t.dow as usize], MONTHS[(t.mo - 1) as usize], t.d);
    match size {
        0 => {
            txt(p, &time, Rect::new(r.x, r.y + 30.0, r.w, 56.0), 46.0, 1.0, true, true);
            txt(p, ampm, Rect::new(r.x, r.y + 86.0, r.w, 20.0), 13.0, 0.55, true, true);
            txt(
                p,
                &format!("{} {}", &DAYS[t.dow as usize][..3], t.d),
                Rect::new(r.x, r.bottom() - 36.0, r.w, 20.0),
                13.0,
                0.65,
                false,
                true,
            );
        }
        1 => {
            txt(p, &time, Rect::new(r.x + 22.0, r.y + 28.0, r.w - 44.0, 76.0), 68.0, 1.0, true, false);
            txt(p, ampm, Rect::new(r.right() - 70.0, r.y + 46.0, 50.0, 22.0), 15.0, 0.55, true, false);
            txt(p, &date, Rect::new(r.x + 24.0, r.bottom() - 40.0, r.w - 48.0, 22.0), 15.0, 0.70, false, false);
        }
        _ => {
            txt(p, &time, Rect::new(r.x, r.y + 40.0, r.w, 110.0), 96.0, 1.0, true, true);
            txt(
                p,
                &format!("{ampm}  \u{b7}  {:02} s", t.s),
                Rect::new(r.x, r.y + 150.0, r.w, 24.0),
                15.0,
                0.55,
                true,
                true,
            );
            txt(p, &date, Rect::new(r.x, r.y + 196.0, r.w, 26.0), 18.0, 0.85, true, true);
            let doy = day_of_year(t.y, t.mo, t.d);
            txt(
                p,
                &format!("Day {doy} of {}", if days_in_month(t.y, 2) == 29 { 366 } else { 365 }),
                Rect::new(r.x, r.y + 226.0, r.w, 22.0),
                13.0,
                0.5,
                false,
                true,
            );
        }
    }
}

fn progress(p: &mut Painter, size: u8, r: Rect) {
    let t = now();
    let day = (t.h * 3600 + t.mi * 60 + t.s) as f32 / 86400.0;
    let dim = days_in_month(t.y, t.mo) as f32;
    let month = ((t.d - 1) as f32 + day) / dim;
    let ylen = if days_in_month(t.y, 2) == 29 { 366.0 } else { 365.0 };
    let year = ((day_of_year(t.y, t.mo, t.d) - 1) as f32 + day) / ylen;
    let pct = |f: f32| format!("{}%", (f * 100.0).floor() as i32);
    let rows = [
        ("Day", day, Color::rgba(1.0, 0.45, 0.35, 1.0)),
        ("Month", month, Color::rgba(0.40, 0.80, 0.55, 1.0)),
        ("Year", year, Color::rgba(0.45, 0.65, 1.0, 1.0)),
    ];
    match size {
        0 => gauge(p, 0, r, "Today", Some(day), &pct(day), "", "", rows[0].2),
        1 => {
            let rad = 34.0;
            for (i, (name, f, c)) in rows.iter().enumerate() {
                let cx = r.x + r.w / 6.0 + i as f32 * r.w / 3.0;
                let cy = r.y + 62.0;
                ring(p, cx, cy, rad, 8.0, Some(*f), *c);
                txt(p, &pct(*f), Rect::centered(cx, cy, rad * 1.6, 24.0), 16.0, 1.0, true, true);
                txt(p, name, Rect::new(cx - 50.0, cy + rad + 14.0, 100.0, 20.0), 13.0, 0.62, false, true);
            }
        }
        _ => {
            let rad = 44.0;
            for (i, (name, f, c)) in rows.iter().enumerate() {
                let cx = r.x + r.w / 6.0 + i as f32 * r.w / 3.0;
                let cy = r.y + 70.0;
                ring(p, cx, cy, rad, 10.0, Some(*f), *c);
                txt(p, &pct(*f), Rect::centered(cx, cy, rad * 1.6, 28.0), 19.0, 1.0, true, true);
                txt(p, name, Rect::new(cx - 50.0, cy + rad + 12.0, 100.0, 20.0), 13.0, 0.62, false, true);
            }
            let lines = [
                format!("{} of {} hours left today", 24 - t.h - i32::from(t.mi > 0 || t.s > 0), 24),
                format!("Day {} of {}", t.d, days_in_month(t.y, t.mo)),
                format!("Day {} of {}", day_of_year(t.y, t.mo, t.d), ylen as i32),
            ];
            for (i, l) in lines.iter().enumerate() {
                let y = r.y + 196.0 + i as f32 * 36.0;
                p.fill_circle(r.x + 30.0, y + 12.0, 5.0, Color::white(0.9));
                txt(p, rows[i].0, Rect::new(r.x + 46.0, y, 80.0, 24.0), 14.0, 0.95, true, false);
                txt(p, l, Rect::new(r.x + 120.0, y, r.w - 134.0, 24.0), 13.0, 0.62, false, false);
            }
        }
    }
}

fn ram_status() -> Option<(u32, u64, u64)> {
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe { GlobalMemoryStatusEx(&mut m).ok()? };
    Some((m.dwMemoryLoad, m.ullTotalPhys, m.ullAvailPhys))
}

fn disk_status() -> Option<(u64, u64)> {
    let (mut free, mut total) = (0u64, 0u64);
    unsafe { GetDiskFreeSpaceExW(w!("C:\\"), Some(&mut free as *mut u64), Some(&mut total as *mut u64), None).ok()? };
    Some((free, total))
}

/// "Up for 3 d 4 h" (the time since the computer started).
#[allow(dead_code)]
fn uptime_text() -> String {
    let s = unsafe { GetTickCount64() } / 1000;
    format!("{} d {} h", s / 86400, s % 86400 / 3600)
}

// -- 513: the widgets drawn after macOS's own, in white only (the glass under them stays ours) -------------

/// White at `a` (the widgets are monochrome).
fn wa(a: f32) -> Color {
    Color::white(a)
}

/// A line of text whose capitals are centred on `cy`: starting at `x` (`al` 0), centred on it (1) or ending at it (2);
/// `w` is the weight (400 regular, 600 semibold).
#[allow(clippy::too_many_arguments)]
fn tl(p: &mut Painter, s: &str, x: f32, cy: f32, size: f32, a: f32, w: u16, al: u8) {
    let bw = 420.0;
    // (a line's box is centred on the whole line; capitals sit a little above that)
    let y = cy + size * 0.09 - size;
    let mut st = TextStyle::new(size, wa(a)).weight(w);
    let r = match al {
        1 => {
            st = st.center();
            Rect::new(x - bw * 0.5, y, bw, size * 2.0)
        }
        2 => {
            st = st.right();
            Rect::new(x - bw, y, bw, size * 2.0)
        }
        _ => Rect::new(x, y, bw, size * 2.0),
    };
    p.text(s, r, &st);
}

/// "12°" (never "-0°").
fn deg(v: f32) -> String {
    let n = v.round() as i32;
    format!("{}\u{b0}", if n == 0 { 0 } else { n })
}

/// "3h 52m", "24m".
fn dur(secs: u32) -> String {
    let m = secs / 60;
    if m >= 60 {
        format!("{}h {}m", m / 60, m % 60)
    } else {
        format!("{m}m")
    }
}

/// What can be clicked on a widget (dips inside the card) and what it does: 1 the Siri pill, 2 Siri listening,
/// 3 a part of the screen to Siri, 10 / 11 the month before / after. The rest of a card is a handle to drag it by.
fn zones(id: &str, size: u8, r: Rect) -> Vec<(Rect, u8)> {
    match id {
        "siri" => siri_parts(size, r).into_iter().map(|(z, a, _)| (z, a)).collect(),
        "month" => {
            let f = month_face_rect(size, r);
            let k = f.w / 158.0;
            vec![
                (Rect::centered(f.x + 18.6 * k, f.y + 19.2 * k, 26.0 * k, 26.0 * k), 10),
                (Rect::centered(f.x + 138.4 * k, f.y + 19.2 * k, 26.0 * k, 26.0 * k), 11),
            ]
        }
        _ => Vec::new(),
    }
}

fn zone_at(spec: &Spec, x: f32, y: f32) -> Option<u8> {
    let (dw, dh) = dims(spec.size);
    zones(&spec.id, spec.size, Rect::new(0.0, 0.0, dw, dh)).into_iter().find(|z| z.0.contains(x, y)).map(|z| z.1)
}

/// The month shown, as months away from this one (the arrows on the Month widget).
static MONTH_OFF: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// A click the app has to answer (Siri lives in the app): what, and the card's bottom centre on the screen.
static ACTION: Mutex<Option<(u8, i32, i32)>> = Mutex::new(None);

/// A widget asked for Siri: 1 the pill, 2 listening, 3 a part of the screen (with the card's bottom centre).
pub fn take_action() -> Option<(u8, i32, i32)> {
    ACTION.lock().ok().and_then(|mut a| a.take())
}

// -- the weather's symbols (drawn like Apple's, filled white) ---------------------------------------------

/// A cloud `s` wide around (cx, cy), as one shape (so nothing shows twice where its parts overlap).
fn cloud(p: &Painter, cx: f32, cy: f32, s: f32, c: Color) {
    let (cx, cy) = (cx - 0.025 * s, cy + 0.075 * s);
    if let Some(g) = p.path(|b| {
        b.circle(cx - 0.20 * s, cy + 0.02 * s, 0.19 * s, true);
        b.circle(cx + 0.03 * s, cy - 0.10 * s, 0.26 * s, true);
        b.circle(cx + 0.27 * s, cy + 0.05 * s, 0.17 * s, true);
        b.rounded_rect(Rect::new(cx - 0.39 * s, cy, 0.83 * s, 0.215 * s), 0.105 * s, true);
    }) {
        p.fill_geometry(&g, c);
    }
}

fn sun(p: &Painter, cx: f32, cy: f32, s: f32, c: Color) {
    p.fill_circle(cx, cy, 0.19 * s, c);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::FRAC_PI_4;
        let (dx, dy) = (a.cos(), a.sin());
        p.line(cx + dx * 0.31 * s, cy + dy * 0.31 * s, cx + dx * 0.44 * s, cy + dy * 0.44 * s, 0.075 * s, c);
    }
}

/// A crescent moon of radius `r`, its bite toward the top right.
fn crescent(p: &Painter, cx: f32, cy: f32, r: f32, c: Color) {
    let (ox, oy, r2) = (0.46 * r, -0.46 * r, 0.80 * r);
    let d = (ox * ox + oy * oy).sqrt();
    let phi = oy.atan2(ox);
    let d0 = ((r * r + d * d - r2 * r2) / (2.0 * r * d)).clamp(-1.0, 1.0).acos();
    let p0 = ((r2 * r2 + d * d - r * r) / (2.0 * r2 * d)).clamp(-1.0, 1.0).acos();
    let n = 40;
    let mut pts: Vec<(f32, f32)> = Vec::with_capacity(2 * n + 2);
    for i in 0..=n {
        let a = phi + d0 + (std::f32::consts::TAU - 2.0 * d0) * i as f32 / n as f32;
        pts.push((cx + r * a.cos(), cy + r * a.sin()));
    }
    // back along the bite (the part of the second circle inside the first)
    let back = phi + std::f32::consts::PI;
    for i in 0..=n {
        let a = back + p0 - 2.0 * p0 * i as f32 / n as f32;
        pts.push((cx + ox + r2 * a.cos(), cy + oy + r2 * a.sin()));
    }
    if let Some(g) = p.path(|b| {
        b.move_to(pts[0].0, pts[0].1);
        for q in &pts[1..] {
            b.line_to(q.0, q.1);
        }
        b.close();
    }) {
        p.fill_geometry(&g, c);
    }
}

/// A four-pointed sparkle.
fn sparkle(p: &Painter, cx: f32, cy: f32, r: f32, c: Color) {
    if let Some(g) = p.path(|b| {
        b.move_to(cx, cy - r);
        b.quad_to(cx + r * 0.12, cy - r * 0.12, cx + r, cy);
        b.quad_to(cx + r * 0.12, cy + r * 0.12, cx, cy + r);
        b.quad_to(cx - r * 0.12, cy + r * 0.12, cx - r, cy);
        b.quad_to(cx - r * 0.12, cy - r * 0.12, cx, cy - r);
        b.close();
    }) {
        p.fill_geometry(&g, c);
    }
}

fn moon_stars(p: &Painter, cx: f32, cy: f32, s: f32, c: Color) {
    crescent(p, cx - 0.06 * s, cy + 0.06 * s, 0.31 * s, c);
    sparkle(p, cx + 0.23 * s, cy - 0.27 * s, 0.13 * s, c);
    sparkle(p, cx + 0.36 * s, cy - 0.06 * s, 0.075 * s, c);
}

fn drops(p: &Painter, cx: f32, top: f32, s: f32, c: Color, n: usize, len: f32) {
    for i in 0..n {
        let x = cx + (i as f32 - (n as f32 - 1.0) * 0.5) * 0.17 * s;
        p.line(x + 0.03 * s, top, x - 0.03 * s, top + len * s, 0.06 * s, c);
    }
}

fn bolt(p: &Painter, cx: f32, top: f32, s: f32, c: Color) {
    let pts = [(0.05, 0.0), (-0.09, 0.17), (-0.01, 0.17), (-0.05, 0.31), (0.10, 0.12), (0.02, 0.12), (0.07, 0.0)];
    if let Some(g) = p.path(|b| {
        b.move_to(cx + pts[0].0 * s, top + pts[0].1 * s);
        for q in &pts[1..] {
            b.line_to(cx + q.0 * s, top + q.1 * s);
        }
        b.close();
    }) {
        p.fill_geometry(&g, c);
    }
}

/// The sun going down (`up` false) or coming up over the horizon.
fn sun_edge(p: &Painter, cx: f32, cy: f32, s: f32, up: bool, c: Color) {
    let hy = cy + 0.20 * s;
    p.line(cx - 0.42 * s, hy, cx + 0.42 * s, hy, 0.06 * s, c);
    if let Some(g) = p.path(|b| {
        b.move_to(cx - 0.19 * s, hy - 0.04 * s);
        b.arc_to(cx + 0.19 * s, hy - 0.04 * s, 0.19 * s, true);
        b.close();
    }) {
        p.fill_geometry(&g, c);
    }
    for a in [-160.0f32, -125.0, -55.0, -20.0] {
        let a = a.to_radians();
        let (dx, dy) = (a.cos(), a.sin());
        let (x0, y0) = (cx + dx * 0.27 * s, hy - 0.04 * s + dy * 0.27 * s);
        p.line(x0, y0, x0 + dx * 0.10 * s, y0 + dy * 0.10 * s, 0.06 * s, c);
    }
    // the arrow
    let (t, b) = (cy - 0.44 * s, cy - 0.16 * s);
    p.line(cx, t, cx, b, 0.06 * s, c);
    let (tip, wing) = if up { (t, t + 0.10 * s) } else { (b, b - 0.10 * s) };
    p.line(cx, tip, cx - 0.09 * s, wing, 0.06 * s, c);
    p.line(cx, tip, cx + 0.09 * s, wing, 0.06 * s, c);
}

/// A weather symbol in `r`: 0 clear, 1 partly cloudy, 2 cloudy, 3 fog, 4 drizzle, 5 rain, 6 snow, 7 storm, 8 sunset,
/// 9 sunrise.
fn sym(p: &Painter, kind: u8, night: bool, r: Rect, a: f32) {
    let (cx, cy, s) = (r.cx(), r.cy(), r.w.min(r.h));
    let c = wa(a);
    match kind {
        0 if night => moon_stars(p, cx, cy, s, c),
        0 => sun(p, cx, cy, s, c),
        1 => {
            if night {
                crescent(p, cx - 0.16 * s, cy - 0.18 * s, 0.20 * s, wa(a * 0.6));
            } else {
                sun(p, cx - 0.17 * s, cy - 0.17 * s, 0.62 * s, wa(a * 0.6));
            }
            cloud(p, cx + 0.07 * s, cy + 0.08 * s, 0.84 * s, c);
        }
        2 => cloud(p, cx, cy, s, c),
        3 => {
            cloud(p, cx, cy - 0.12 * s, 0.86 * s, c);
            p.line(cx - 0.36 * s, cy + 0.26 * s, cx + 0.30 * s, cy + 0.26 * s, 0.06 * s, c);
            p.line(cx - 0.26 * s, cy + 0.40 * s, cx + 0.38 * s, cy + 0.40 * s, 0.06 * s, c);
        }
        4 | 5 => {
            cloud(p, cx, cy - 0.14 * s, 0.86 * s, c);
            drops(p, cx, cy + 0.22 * s, s, c, 3, if kind == 4 { 0.08 } else { 0.14 });
        }
        6 => {
            cloud(p, cx, cy - 0.14 * s, 0.86 * s, c);
            for i in 0..3 {
                let x = cx + (i as f32 - 1.0) * 0.18 * s;
                p.fill_circle(x, cy + 0.27 * s + (i % 2) as f32 * 0.09 * s, 0.045 * s, c);
            }
        }
        7 => {
            cloud(p, cx, cy - 0.14 * s, 0.86 * s, c);
            bolt(p, cx, cy + 0.14 * s, s, c);
            p.line(cx - 0.20 * s, cy + 0.24 * s, cx - 0.24 * s, cy + 0.33 * s, 0.06 * s, c);
            p.line(cx + 0.22 * s, cy + 0.24 * s, cx + 0.18 * s, cy + 0.33 * s, 0.06 * s, c);
        }
        8 | 9 => sun_edge(p, cx, cy, s, kind == 9, c),
        _ => cloud(p, cx, cy, s, c),
    }
}

/// The place, then the small location arrow after it.
fn place_line(p: &mut Painter, place: &str, x: f32, cy: f32, size: f32) {
    let st = TextStyle::new(size, wa(1.0)).weight(600);
    let (w, _) = p.measure(place, &st);
    let w = w.min(190.0);
    tl(p, place, x, cy, size, 1.0, 600, 0);
    let (ax, ay, s) = (x + w + size * 0.62, cy, size * 0.66);
    let pts = [(0.45, -0.45), (-0.45, -0.06), (-0.04, 0.04), (0.06, 0.45)];
    if let Some(g) = p.path(|b| {
        b.move_to(ax + pts[0].0 * s, ay + pts[0].1 * s);
        for q in &pts[1..] {
            b.line_to(ax + q.0 * s, ay + q.1 * s);
        }
        b.close();
    }) {
        p.fill_geometry(&g, wa(1.0));
    }
}

/// "8PM", "12AM", "8:23PM".
fn ampm(h: u32, m: Option<u32>) -> String {
    let h12 = match h % 12 {
        0 => 12,
        n => n,
    };
    let half = if h % 24 >= 12 { "PM" } else { "AM" };
    match m {
        Some(m) => format!("{h12}:{m:02}{half}"),
        None => format!("{h12}{half}"),
    }
}

fn weather(p: &mut Painter, size: u8, r: Rect) {
    let Some(b) = crate::modules::weather::brief() else {
        sym(p, 2, false, Rect::centered(r.cx(), r.cy() - 16.0, 40.0, 40.0), 0.55);
        tl(p, "Weather shows up here once", r.cx(), r.cy() + 21.0, 12.0, 0.62, 400, 1);
        tl(p, "the forecast has loaded", r.cx(), r.cy() + 39.0, 12.0, 0.62, 400, 1);
        return;
    };
    let (lo, hi) = b.days.first().map(|d| (d.lo, d.hi)).unwrap_or((b.temp, b.temp));
    let (x, y) = (r.x, r.y);
    let (kind, night) = b.sym();
    if size == 0 {
        place_line(p, &b.place, x + 17.1, y + 22.7, 14.6);
        tl(p, &deg(b.temp), x + 15.6, y + 55.2, 42.0, 1.0, 400, 0);
        sym(p, kind, night, Rect::centered(x + 25.4, y + 102.6, 17.5, 17.5), 1.0);
        tl(p, b.label, x + 17.0, y + 120.0, 13.5, 1.0, 600, 0);
        tl(p, &format!("L:{} H:{}", deg(lo), deg(hi)), x + 17.0, y + 135.9, 13.5, 1.0, 600, 0);
        return;
    }
    // the top: the place and the temperature; the sky, its name and today's highs and lows on the right
    place_line(p, &b.place, x + 15.5, y + 22.3, 14.6);
    tl(p, &deg(b.temp), x + 14.2, y + 52.7, 35.5, 1.0, 400, 0);
    sym(p, kind, night, Rect::centered(r.right() - 25.5, y + 22.3, 18.0, 18.0), 1.0);
    tl(p, b.label, r.right() - 17.1, y + 45.0, 13.3, 1.0, 600, 2);
    tl(p, &format!("H:{} L:{}", deg(hi), deg(lo)), r.right() - 17.1, y + 59.8, 13.3, 1.0, 600, 2);
    p.fill_rect(Rect::new(x + 15.5, y + 79.2, r.w - 31.0, 1.0), wa(0.25));
    // the coming hours, with the sunset (or sunrise) among them
    let mut cols: Vec<(String, u8, bool, String)> = Vec::new();
    for (i, h) in b.hours.iter().enumerate() {
        let (k, n) = h.sym();
        cols.push((ampm(h.hour, None), k, n, deg(h.temp)));
        let next = b.hours.get(i + 1).map(|n| n.temp).unwrap_or(h.temp);
        for (edge, up) in [(b.sun.1, false), (b.sun.0, true)] {
            if let Some((eh, em)) = edge {
                if eh == h.hour && em > 0 {
                    cols.push((ampm(eh, Some(em)), if up { 9 } else { 8 }, false, deg((h.temp + next) * 0.5)));
                }
            }
        }
    }
    cols.truncate(6);
    let step = (r.w - 56.0) / 5.0;
    for (i, (t, k, n, temp)) in cols.iter().enumerate() {
        let cx = x + 28.0 + i as f32 * step;
        tl(p, t, cx, y + 95.5, 10.7, 1.0, 600, 1);
        sym(p, *k, *n, Rect::centered(cx, y + 118.8, 18.6, 18.6), 1.0);
        tl(p, temp, cx, y + 143.3, 13.3, 1.0, 600, 1);
    }
    if size < 2 {
        return;
    }
    // the coming days: the day, its sky, its low, a bar from low to high (on one scale for all), its high
    p.fill_rect(Rect::new(x + 15.5, y + 157.7, r.w - 31.0, 1.0), wa(0.18));
    let days = &b.days[..b.days.len().min(5)];
    let lo_all = days.iter().map(|d| d.lo).fold(f32::MAX, f32::min);
    let hi_all = days.iter().map(|d| d.hi).fold(f32::MIN, f32::max);
    let span = (hi_all - lo_all).max(1.0);
    let today = now().dow as usize;
    let (bx0, bx1) = (x + 161.9, r.right() - 54.0);
    for (i, d) in days.iter().enumerate() {
        let ry = y + 185.1 + i as f32 * 29.55;
        tl(p, &DAYS[(today + i) % 7][..3], x + 15.5, ry, 13.3, 1.0, 600, 0);
        sym(p, d.sym(), false, Rect::centered(x + 75.0, ry, 18.6, 18.6), 1.0);
        tl(p, &deg(d.lo), x + 152.0, ry, 13.3, 0.5, 600, 2);
        let a = bx0 + (d.lo - lo_all) / span * (bx1 - bx0);
        let e = bx0 + (d.hi - lo_all) / span * (bx1 - bx0);
        p.line(a, ry, e.max(a + 1.0), ry, 3.1, wa(0.9));
        tl(p, &deg(d.hi), r.right() - 17.1, ry, 13.3, 1.0, 600, 2);
    }
}

// -- calendars --------------------------------------------------------------------------------------------

/// Up next: the day and the date, then what is on tomorrow.
fn up_next(p: &mut Painter, t: &Tm, x: f32, y: f32) {
    tl(p, &DAYS[t.dow as usize].to_uppercase(), x + 17.0, y + 25.6, 10.8, 1.0, 600, 0);
    tl(p, &t.d.to_string(), x + 15.8, y + 50.8, 34.0, 1.0, 400, 0);
    tl(p, "TOMORROW", x + 17.0, y + 83.0, 10.8, 0.55, 600, 0);
    tl(p, "No events", x + 17.0, y + 107.0, 12.5, 0.55, 500, 0);
}

fn calendar(p: &mut Painter, size: u8, r: Rect) {
    let t = now();
    match size {
        0 => up_next(p, &t, r.x, r.y),
        1 => {
            up_next(p, &t, r.x, r.y);
            month_grid(p, Rect::new(r.x + 172.0, r.y + 14.0, r.w - 186.0, r.h - 28.0), &t, 11.0);
        }
        _ => day_view(p, &t, r),
    }
}

/// Today from this hour on, and tomorrow from 9 to 4, with a line at the time now.
fn day_view(p: &mut Painter, t: &Tm, r: Rect) {
    let (x, y) = (r.x, r.y);
    tl(p, &DAYS[t.dow as usize].to_uppercase(), x + 16.8, y + 22.8, 10.3, 1.0, 600, 0);
    tl(p, &t.d.to_string(), x + 15.6, y + 47.1, 34.3, 1.0, 400, 0);
    tl(p, "TOMORROW", x + 186.2, y + 22.8, 10.3, 0.6, 600, 0);
    for i in 0..5 {
        let ly = y + 83.6 + i as f32 * 56.4;
        tl(p, &clock12(t.h + i).to_string(), x + 28.0, ly, 10.5, 0.55, 600, 2);
        p.fill_rect(Rect::new(x + 31.8, ly - 0.5, 131.0, 1.0), wa(0.12));
    }
    let ny = y + 83.6 + t.mi as f32 / 60.0 * 56.4;
    p.line(x + 19.3, ny, x + 162.8, ny, 1.9, wa(0.92));
    p.fill_circle(x + 19.3, ny, 2.6, wa(1.0));
    for i in 0..8 {
        let ly = y + 47.4 + i as f32 * 37.4;
        tl(p, &clock12(9 + i).to_string(), x + 182.5, ly, 10.5, 0.55, 600, 2);
        p.fill_rect(Rect::new(x + 186.2, ly - 0.5, 131.0, 1.0), wa(0.12));
    }
}

/// A month: weekday letters, then the days, today in a white square.
fn month_grid(p: &mut Painter, area: Rect, t: &Tm, font: f32) {
    let first = weekday(t.y, t.mo, 1);
    let n = days_in_month(t.y, t.mo);
    let rows = ((first + n + 6) / 7) as f32;
    let cw = area.w / 7.0;
    let ch = area.h / (rows + 1.0);
    for (i, l) in ["S", "M", "T", "W", "T", "F", "S"].iter().enumerate() {
        tl(p, l, area.x + (i as f32 + 0.5) * cw, area.y + ch * 0.5, font * 0.9, 0.7, 500, 1);
    }
    for d in 1..=n {
        let slot = first + d - 1;
        let (c, rw) = (slot % 7, slot / 7);
        let (cx, cy) = (area.x + (c as f32 + 0.5) * cw, area.y + (rw as f32 + 1.5) * ch);
        let today = d == t.d;
        if today {
            let s = ch.min(cw) * 0.96;
            p.fill_rounded(Rect::centered(cx, cy, s, s), s * 0.2, wa(0.92));
        }
        let st = TextStyle::new(font, if today { Color::black(0.85) } else { wa(1.0) }).weight(600).center();
        p.text(&d.to_string(), Rect::centered(cx, cy + font * 0.09, cw, font * 2.0), &st);
    }
}

/// Where the Month widget's month sits: the whole small card, the right of the medium one, all of the large one.
fn month_face_rect(size: u8, r: Rect) -> Rect {
    match size {
        1 => Rect::new(r.right() - 158.0, r.y, 158.0, 158.0),
        _ => Rect::new(r.x, r.y, r.w.min(r.h), r.w.min(r.h)),
    }
}

fn month(p: &mut Painter, size: u8, r: Rect) {
    let t = now();
    let m0 = t.y * 12 + (t.mo - 1) + MONTH_OFF.load(Ordering::Relaxed);
    let (yy, mm) = (m0.div_euclid(12), m0.rem_euclid(12) + 1);
    if size == 1 {
        tl(p, &DAYS[t.dow as usize].to_uppercase(), r.x + 17.0, r.y + 25.6, 10.8, 1.0, 600, 0);
        tl(p, &t.d.to_string(), r.x + 15.8, r.y + 50.8, 34.0, 1.0, 400, 0);
        tl(p, &format!("{} {}", MONTHS[(t.mo - 1) as usize], t.y), r.x + 17.0, r.bottom() - 22.0, 12.5, 0.55, 500, 0);
    }
    let f = month_face_rect(size, r);
    let k = f.w / 158.0;
    let (x, y) = (f.x, f.y);
    // the arrows and the month's name
    for (cx, dir) in [(x + 18.6 * k, -1.0f32), (x + 138.4 * k, 1.0)] {
        let cy = y + 19.2 * k;
        let (ex, ey) = (2.4 * k, 4.7 * k);
        p.line(cx - dir * ex, cy - ey, cx + dir * ex, cy, 1.7 * k, wa(0.95));
        p.line(cx + dir * ex, cy, cx - dir * ex, cy + ey, 1.7 * k, wa(0.95));
    }
    tl(p, &format!("{} {}", MONTHS[(mm - 1) as usize], yy), x + 79.0 * k, y + 19.2 * k, 14.0 * k, 1.0, 600, 1);
    let col = |i: i32| x + (20.2 + i as f32 * 19.45) * k;
    for (i, l) in ["S", "M", "T", "W", "T", "F", "S"].iter().enumerate() {
        tl(p, l, col(i as i32), y + 40.7 * k, 10.0 * k, 0.72, 500, 1);
    }
    p.fill_rect(Rect::new(x + 11.5 * k, y + 49.0 * k, 135.0 * k, k.max(1.0)), wa(0.15));
    let first = weekday(yy, mm, 1);
    let n = days_in_month(yy, mm);
    let rows = (first + n + 6) / 7;
    let (py, pm) = if mm == 1 { (yy - 1, 12) } else { (yy, mm - 1) };
    let prev_n = days_in_month(py, pm);
    let (y0, step) = if rows > 5 { (58.0, 16.6) } else { (59.9, 19.4) };
    let this_month = yy == t.y && mm == t.mo;
    for cell in 0..rows * 7 {
        let (c, rw) = (cell % 7, cell / 7);
        let (cx, cy) = (col(c), y + (y0 + rw as f32 * step) * k);
        let d = cell - first + 1;
        let (num, inside) = if d < 1 {
            (prev_n + d, false)
        } else if d > n {
            (d - n, false)
        } else {
            (d, true)
        };
        if inside && this_month && d == t.d {
            p.fill_rounded(Rect::new(x + 10.6 * k, cy - 9.3 * k, 135.9 * k, 18.6 * k), 3.0 * k, wa(0.14));
            p.fill_rounded(Rect::centered(cx, cy, 18.6 * k, 18.6 * k), 3.7 * k, wa(0.92));
        }
        let today = inside && this_month && d == t.d;
        let st = TextStyle::new(11.5 * k, if today { Color::black(0.85) } else { wa(if inside { 1.0 } else { 0.45 }) })
            .weight(600)
            .center();
        p.text(&num.to_string(), Rect::centered(cx, cy + 11.5 * k * 0.09, 19.0 * k, 24.0 * k), &st);
    }
}

// -- the clock --------------------------------------------------------------------------------------------

/// The square clock face: minute and hour marks round the edge, 12, 3, 6 and 9, and two hands.
fn face(p: &mut Painter, f: Rect, t: &Tm) {
    let k = f.w / 158.0;
    let (cx, cy) = (f.cx(), f.cy());
    let h = (79.0 - 6.8) * k;
    for i in 0..60 {
        let a = i as f32 / 60.0 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        let (dx, dy) = (a.cos(), a.sin());
        // the marks end on a rounded square, not a circle
        let d = h / (dx.abs().powf(4.5) + dy.abs().powf(4.5)).powf(1.0 / 4.5);
        let major = i % 5 == 0;
        let len = if major { 14.3 } else { 7.6 } * k;
        p.line(
            cx + dx * d,
            cy + dy * d,
            cx + dx * (d - len),
            cy + dy * (d - len),
            if major { 1.7 } else { 1.1 } * k,
            wa(if major { 0.95 } else { 0.55 }),
        );
    }
    for (s, ox, oy) in [("12", 0.0, -42.0), ("3", 45.4, 0.6), ("6", 0.0, 42.6), ("9", -45.0, 0.6)] {
        tl(p, s, cx + ox * k, cy + oy * k, 22.2 * k, 1.0, 600, 1);
    }
    let hand = |p: &mut Painter, frac: f32, len: f32, w: f32| {
        let a = frac * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        let (dx, dy) = (a.cos(), a.sin());
        let stub = 7.0 * k;
        p.line(cx, cy, cx + dx * stub, cy + dy * stub, 1.8 * k, wa(1.0));
        p.line(cx + dx * stub, cy + dy * stub, cx + dx * len * k, cy + dy * len * k, w * k, wa(1.0));
    };
    let (hh, mi, s) = (t.h as f32, t.mi as f32, t.s as f32);
    hand(p, ((hh % 12.0) + mi / 60.0) / 12.0, 41.7, 4.4);
    hand(p, (mi + s / 60.0) / 60.0, 72.0, 4.0);
    p.fill_circle(cx, cy, 4.3 * k, wa(1.0));
    p.fill_circle(cx, cy, 1.5 * k, Color::black(0.45));
}

fn clock(p: &mut Painter, size: u8, r: Rect) {
    let t = now();
    if size == 1 {
        face(p, Rect::new(r.x, r.y, r.h, r.h), &t);
        let x = r.x + r.h + 10.0;
        tl(p, &format!("{}:{:02}", clock12(t.h), t.mi), x, r.y + 62.0, 40.0, 1.0, 400, 0);
        tl(p, &DAYS[t.dow as usize].to_uppercase(), x + 2.0, r.y + 98.0, 10.8, 1.0, 600, 0);
        tl(p, &format!("{} {}", MONTHS[(t.mo - 1) as usize], t.d), x + 2.0, r.y + 116.0, 12.5, 0.55, 500, 0);
    } else {
        face(p, r.center_square(r.w.min(r.h)), &t);
    }
}

// -- batteries --------------------------------------------------------------------------------------------

/// What has a battery: this computer (kind 255), then the Bluetooth devices that report one.
fn battery_cells() -> Vec<(u8, u8, bool, String)> {
    let mut v = Vec::new();
    let mut s = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut s).is_ok() } && s.BatteryFlag != 128 && s.BatteryLifePercent != 255 {
        let pct = s.BatteryLifePercent.min(100);
        let charging = s.BatteryFlag & 8 != 0 || (s.ACLineStatus == 1 && pct < 100);
        v.push((255, pct, charging, "This PC".to_string()));
    }
    if let Ok(b) = crate::modules::bluetooth::BATTERIES.lock() {
        for (name, kind, level) in b.iter() {
            v.push((*kind, *level, false, name.clone()));
        }
    }
    v
}

/// A laptop drawn in white, about `s` (a ring's radius) wide.
fn laptop(p: &Painter, cx: f32, cy: f32, s: f32) {
    let (sw, sh) = (0.92 * s, 0.58 * s);
    let scr = Rect::new(cx - sw * 0.5, cy - sh * 0.6, sw, sh);
    p.fill_rounded(scr, 0.08 * s, wa(0.95));
    p.fill_rounded(scr.inset(0.07 * s), 0.035 * s, Color::black(0.5));
    p.fill_rounded(Rect::centered(cx, scr.y + 0.09 * s, 0.17 * s, 0.05 * s), 0.02 * s, wa(0.95));
    p.fill_rounded(Rect::new(cx - 0.6 * s, scr.bottom() + 0.03 * s, 1.2 * s, 0.075 * s), 0.035 * s, wa(0.95));
}

/// A battery ring: the track, the level from 12 o'clock round, and what it belongs to inside.
fn battery_ring(p: &mut Painter, cell: Option<&(u8, u8, bool, String)>, cx: f32, cy: f32, rad: f32, w: f32) {
    p.stroke_circle(cx, cy, rad, w, wa(0.14));
    let Some((kind, level, charging, _)) = cell else { return };
    let f = *level as f32 / 100.0;
    if *charging {
        // a gap at the top for the bolt
        let gap = 0.26;
        if f * std::f32::consts::TAU > gap * 2.0 {
            p.arc(cx, cy, rad, gap, f * std::f32::consts::TAU - gap, w + 0.6, wa(0.95));
        }
        bolt(p, cx, cy - rad - w * 1.4, w * 4.6, wa(0.95));
    } else if f > 0.004 {
        p.arc(cx, cy, rad, 0.0, f * std::f32::consts::TAU, w + 0.6, wa(0.95));
    }
    let box_ = Rect::centered(cx, cy, rad * 0.95, rad * 0.95);
    match *kind {
        255 => laptop(p, cx, cy, rad * 1.02),
        0 => p.icon(Icon::Headphones, box_, wa(0.95)),
        1 => p.icon(Icon::Mouse, box_, wa(0.95)),
        2 => p.icon(Icon::Keyboard, box_, wa(0.95)),
        3 => p.icon(Icon::Gamepad, box_, wa(0.95)),
        4 => p.icon(Icon::Phone, box_, wa(0.95)),
        _ => p.icon(Icon::Bluetooth, box_, wa(0.95)),
    }
}

fn battery(p: &mut Painter, size: u8, r: Rect) {
    let cells = battery_cells();
    match size {
        0 => {
            for i in 0..4 {
                let (cx, cy) = (r.x + 42.0 + (i % 2) as f32 * 74.0, r.y + 42.0 + (i / 2) as f32 * 74.0);
                battery_ring(p, cells.get(i), cx, cy, 26.0, 3.7);
            }
        }
        1 => {
            for i in 0..4 {
                let cx = r.x + 48.7 + i as f32 * 78.8;
                battery_ring(p, cells.get(i), cx, r.y + 64.3, 28.1, 3.9);
                if let Some(c) = cells.get(i) {
                    tl(p, &format!("{}%", c.1), cx, r.y + 119.5, 15.6, 1.0, 500, 1);
                }
            }
        }
        _ => {
            for i in 0..4 {
                let cy = r.y + 44.0 + i as f32 * 82.0;
                battery_ring(p, cells.get(i), r.x + 50.0, cy, 28.1, 3.9);
                if let Some(c) = cells.get(i) {
                    tl(p, &c.3, r.x + 96.0, cy, 14.0, 1.0, 600, 0);
                    tl(p, &format!("{}%", c.1), r.right() - 20.0, cy, 20.0, 1.0, 500, 2);
                }
            }
        }
    }
}

// -- screen time ------------------------------------------------------------------------------------------

/// Today's use of the computer: seconds in each hour, and seconds in each app (name, program, seconds), most first.
#[derive(Clone, Default)]
struct Usage {
    day: i32,
    hours: [u32; 24],
    apps: Vec<(String, String, u32)>,
}

static USAGE: Mutex<Option<Usage>> = Mutex::new(None);
/// The apps' icons, by program (looked up once each, on the counting thread).
static APP_ICONS: Mutex<Vec<(String, Option<crate::gfx::ImageData>)>> = Mutex::new(Vec::new());

fn today_key() -> i32 {
    let t = now();
    t.y * 10000 + t.mo * 100 + t.d
}

fn usage_file() -> std::path::PathBuf {
    crate::util::app_dir().join("screentime.txt")
}

fn usage_load() -> Usage {
    let day = today_key();
    let mut u = Usage { day, ..Default::default() };
    if let Ok(s) = std::fs::read_to_string(usage_file()) {
        let mut lines = s.lines();
        if lines.next().and_then(|l| l.trim().parse::<i32>().ok()) == Some(day) {
            if let Some(h) = lines.next() {
                for (i, v) in h.split(',').enumerate().take(24) {
                    u.hours[i] = v.trim().parse().unwrap_or(0);
                }
            }
            for l in lines {
                let mut f = l.splitn(3, '|');
                if let (Some(secs), Some(name), Some(path)) = (f.next(), f.next(), f.next()) {
                    if let Ok(secs) = secs.parse() {
                        u.apps.push((name.to_string(), path.to_string(), secs));
                    }
                }
            }
        }
    }
    u
}

fn usage_save(u: &Usage) {
    let mut s = format!("{}\n{}\n", u.day, u.hours.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(","));
    for (n, path, secs) in &u.apps {
        s.push_str(&format!("{secs}|{n}|{path}\n"));
    }
    let _ = std::fs::write(usage_file(), s);
}

fn app_name(path: &str) -> String {
    let stem = std::path::Path::new(path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let mut c = stem.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// The program of the window in front.
fn foreground_exe() -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid <= 4 {
            return None;
        }
        let ph = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(ph, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len)
            .is_ok();
        let _ = CloseHandle(ph);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Seconds since the keyboard or mouse was last used.
fn idle_secs() -> u32 {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut li = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if !GetLastInputInfo(&mut li).as_bool() {
            return 0;
        }
        windows::Win32::System::SystemInformation::GetTickCount().wrapping_sub(li.dwTime) / 1000
    }
}

fn want_icon(path: &str) {
    let known = APP_ICONS.lock().map(|v| v.iter().any(|i| i.0.eq_ignore_ascii_case(path))).unwrap_or(true);
    if !known {
        let img = crate::dock::icon_for(&app_name(path), path);
        if let Ok(mut v) = APP_ICONS.lock() {
            v.push((path.to_string(), img));
        }
    }
}

/// Counts the time on a thread of its own: every 5 s, the app in front gets 5 s (unless nobody has touched the
/// keyboard or mouse for two minutes). Kept in screentime.txt, so a restart keeps today's count.
fn usage_loop() {
    unsafe {
        let _ =
            windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
    }
    const STEP: u32 = 5;
    let mut u = usage_load();
    for (_, path, _) in u.apps.iter().take(6) {
        want_icon(path);
    }
    if let Ok(mut g) = USAGE.lock() {
        *g = Some(u.clone());
    }
    let mut since_save = 0;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(STEP as u64));
        let t = now();
        let day = t.y * 10000 + t.mo * 100 + t.d;
        if day != u.day {
            u = Usage { day, ..Default::default() };
        }
        if idle_secs() < 120 {
            if let Some(path) = foreground_exe() {
                let low = path.to_ascii_lowercase();
                if !low.ends_with("\\lockapp.exe") && !low.ends_with("\\dynamic-notch.exe") {
                    u.hours[t.h.clamp(0, 23) as usize] += STEP;
                    match u.apps.iter_mut().find(|a| a.1.eq_ignore_ascii_case(&path)) {
                        Some(a) => a.2 += STEP,
                        None => u.apps.push((app_name(&path), path.clone(), STEP)),
                    }
                    want_icon(&path);
                }
            }
        }
        u.apps.sort_by(|a, b| b.2.cmp(&a.2));
        if let Ok(mut g) = USAGE.lock() {
            *g = Some(u.clone());
        }
        since_save += STEP;
        if since_save >= 60 {
            since_save = 0;
            usage_save(&u);
        }
    }
}

fn usage_start() {
    static ON: std::sync::Once = std::sync::Once::new();
    ON.call_once(|| {
        let _ = std::thread::Builder::new().name("screen-time".into()).spawn(usage_loop);
    });
}

fn app_icon(path: &str) -> Option<crate::gfx::ImageData> {
    APP_ICONS.lock().ok()?.iter().find(|i| i.0.eq_ignore_ascii_case(path)).and_then(|i| i.1.clone())
}

/// The bars: one per hour from 6 am (later in the evening, the last 15 hours), on a 60-minute scale.
fn usage_chart(p: &mut Painter, hours: &[u32; 24], plot: Rect, lab: f32) {
    let t = now();
    let n = 15;
    let start = if t.h >= 21 { t.h - 14 } else { 6 };
    let cw = plot.w / n as f32;
    p.fill_rect(Rect::new(plot.x, plot.y, plot.w, 1.0), wa(0.14));
    p.fill_rect(Rect::new(plot.x, plot.y + plot.h * 0.5, plot.w, 1.0), wa(0.14));
    p.fill_rect(Rect::new(plot.x, plot.bottom(), plot.w, 1.0), wa(0.22));
    for i in 0..=n {
        let hh = start + i;
        if hh % 6 != 0 {
            continue;
        }
        let vx = plot.x + i as f32 * cw;
        let mut yy = plot.y;
        while yy < plot.bottom() + lab * 1.4 {
            p.fill_rect(Rect::new(vx, yy, 1.0, 2.0), wa(0.18));
            yy += 4.0;
        }
        if i < n {
            let name = match hh % 24 {
                0 => "12 am".to_string(),
                12 => "12 pm".to_string(),
                h if h < 12 => format!("{h} am"),
                h => format!("{} pm", h - 12),
            };
            tl(p, &name, vx + 4.6, plot.bottom() + lab * 1.0 + 0.6, lab, 0.6, 500, 0);
        }
    }
    let bw = 5.6 * cw / 11.95;
    for i in 0..n {
        let hh = start + i;
        if hh > 23 {
            break;
        }
        let h = (hours[hh as usize] as f32 / 3600.0).min(1.0) * plot.h;
        if h > 0.5 {
            let bx = plot.x + (i as f32 + 0.5) * cw - bw * 0.5;
            p.fill_rounded(Rect::new(bx, plot.bottom() - h, bw, h), (bw * 0.3).min(h * 0.5), wa(0.95));
        }
    }
    for (s, yy) in [("60m", plot.y), ("30m", plot.y + plot.h * 0.5), ("0", plot.bottom())] {
        tl(p, s, plot.right() + 3.8, yy, lab, 0.6, 500, 0);
    }
}

fn app_tile(p: &mut Painter, path: &str, r: Rect) {
    match app_icon(path) {
        Some(img) => p.image(&img, r, r.w * 0.22, 1.0),
        None => p.fill_rounded(r, r.w * 0.22, wa(0.25)),
    }
}

fn screentime(p: &mut Painter, size: u8, r: Rect) {
    let u = USAGE.lock().ok().and_then(|g| g.clone()).filter(|u| u.day == today_key()).unwrap_or_default();
    let total: u32 = u.hours.iter().sum();
    let (x, y) = (r.x, r.y);
    let head = |p: &mut Painter, cx: f32, cy: f32, rad: f32, tx: f32, size: f32| {
        match u.apps.first().and_then(|a| app_icon(&a.1)) {
            Some(img) => p.image_disc(&img, cx, cy, rad, 0.0),
            None => p.fill_circle(cx, cy, rad, wa(0.22)),
        }
        tl(p, &dur(total), tx, cy + 1.0, size, 1.0, 400, 0);
    };
    match size {
        0 => {
            head(p, x + 28.0, y + 28.0, 13.0, x + 49.0, 18.5);
            usage_chart(p, &u.hours, Rect::from_ltrb(x + 14.0, y + 60.0, x + 124.0, y + 122.0), 9.0);
        }
        1 => {
            head(p, x + 30.5, y + 30.2, 14.0, x + 53.3, 19.6);
            usage_chart(p, &u.hours, Rect::from_ltrb(x + 16.5, y + 52.4, x + 195.8, y + 124.7), 11.0);
            for (i, (_, path, secs)) in u.apps.iter().take(4).enumerate() {
                let cy = y + 26.5 + i as f32 * 35.03;
                app_tile(p, path, Rect::centered(x + 258.2, cy, 16.2, 16.2));
                tl(p, &dur(*secs), x + 280.0, cy, 11.7, 0.6, 500, 0);
            }
        }
        _ => {
            head(p, x + 30.5, y + 30.2, 14.0, x + 53.3, 19.6);
            usage_chart(p, &u.hours, Rect::from_ltrb(x + 16.5, y + 56.0, r.right() - 44.0, y + 150.0), 11.0);
            for (i, (name, path, secs)) in u.apps.iter().take(6).enumerate() {
                let cy = y + 188.0 + i as f32 * 23.5;
                app_tile(p, path, Rect::centered(x + 26.0, cy, 17.0, 17.0));
                tl(p, name, x + 44.0, cy, 13.0, 1.0, 600, 0);
                tl(p, &dur(*secs), r.right() - 17.0, cy, 12.5, 0.6, 500, 2);
            }
        }
    }
}

// -- ask Siri ---------------------------------------------------------------------------------------------

/// The Siri widget's parts: where, what a click does, and what is drawn (0 the pill, 1 camera, 2 photo, 3 mic,
/// 4 sound wave).
fn siri_parts(size: u8, r: Rect) -> Vec<(Rect, u8, u8)> {
    let (x, y) = (r.x, r.y);
    match size {
        0 => vec![
            (Rect::new(x + 14.0, y + 16.0, r.w - 28.0, 56.0), 1, 0),
            (Rect::centered(x + 44.0, y + 113.0, 54.0, 54.0), 3, 1),
            (Rect::centered(x + 114.0, y + 113.0, 54.0, 54.0), 2, 3),
        ],
        1 => {
            let mut v = vec![(Rect::new(x + 16.5, y + 17.2, 300.4, 60.2), 1, 0)];
            for (i, (a, g)) in [(3u8, 1u8), (1, 2), (2, 3), (2, 4)].iter().enumerate() {
                v.push((Rect::centered(x + 44.6 + i as f32 * 81.5, y + 113.2, 56.2, 56.2), *a, *g));
            }
            v
        }
        _ => {
            let mut v = vec![(Rect::new(x + 16.5, y + 17.2, 300.4, 60.2), 1, 0)];
            for (i, (a, g)) in [(3u8, 1u8), (1, 2), (2, 3), (2, 4)].iter().enumerate() {
                let (cx, cy) = (x + 90.0 + (i % 2) as f32 * 154.0, y + 150.0 + (i / 2) as f32 * 108.0);
                v.push((Rect::centered(cx, cy, 92.0, 92.0), *a, *g));
            }
            v
        }
    }
}

/// Siri's mark, drawn in white: a ring with three waves through it.
fn siri_glyph(p: &Painter, cx: f32, cy: f32, rad: f32) {
    p.stroke_circle(cx, cy, rad, rad * 0.09, wa(0.9));
    for (amp, ph, a) in [(0.55f32, 0.0f32, 0.95f32), (0.38, 1.3, 0.7), (0.24, 2.4, 0.5)] {
        let n = 18;
        let pt = |i: usize| {
            let u = i as f32 / n as f32 * 2.0 - 1.0;
            let env = (u * std::f32::consts::FRAC_PI_2).cos();
            (cx + u * 0.74 * rad, cy + (ph + u * 2.6 * std::f32::consts::PI).sin() * amp * rad * env)
        };
        for i in 0..n {
            let (a0, a1) = (pt(i), pt(i + 1));
            p.line(a0.0, a0.1, a1.0, a1.1, rad * 0.075, wa(a));
        }
    }
}

fn siri_icon(p: &mut Painter, g: u8, cx: f32, cy: f32, s: f32) {
    let c = wa(0.9);
    let lw = 0.075 * s;
    match g {
        1 => {
            let body = Rect::centered(cx, cy + 0.05 * s, 0.92 * s, 0.66 * s);
            p.stroke_rounded(Rect::centered(cx, body.y - 0.03 * s, 0.34 * s, 0.16 * s), 0.05 * s, lw, c);
            p.stroke_rounded(body, 0.16 * s, lw, c);
            p.stroke_circle(cx, cy + 0.07 * s, 0.17 * s, lw, c);
        }
        2 => {
            let fr = Rect::centered(cx, cy, 0.82 * s, 0.82 * s);
            p.stroke_rounded(fr, 0.15 * s, lw, c);
            p.stroke_circle(cx + 0.17 * s, cy - 0.17 * s, 0.075 * s, lw * 0.9, c);
            p.line(fr.x + 0.05 * s, cy + 0.30 * s, cx - 0.10 * s, cy + 0.04 * s, lw, c);
            p.line(cx - 0.10 * s, cy + 0.04 * s, fr.right() - 0.05 * s, fr.bottom() - 0.04 * s, lw, c);
        }
        3 => {
            p.stroke_rounded(Rect::centered(cx, cy - 0.13 * s, 0.30 * s, 0.52 * s), 0.15 * s, lw, c);
            p.arc(cx, cy - 0.05 * s, 0.30 * s, std::f32::consts::FRAC_PI_2, std::f32::consts::PI, lw, c);
            p.line(cx, cy + 0.25 * s, cx, cy + 0.40 * s, lw, c);
            p.line(cx - 0.16 * s, cy + 0.40 * s, cx + 0.16 * s, cy + 0.40 * s, lw, c);
        }
        _ => {
            for (i, hgt) in [0.24f32, 0.5, 0.86, 0.5, 0.24].iter().enumerate() {
                let x = cx + (i as f32 - 2.0) * 0.18 * s;
                p.line(x, cy - hgt * 0.5 * s, x, cy + hgt * 0.5 * s, lw, c);
            }
        }
    }
}

fn siri(p: &mut Painter, size: u8, r: Rect) {
    for (z, _, g) in siri_parts(size, r) {
        if g == 0 {
            p.fill_rounded(z, z.h * 0.5, wa(0.24));
            siri_glyph(p, z.x + z.h * 0.47, z.cy(), z.h * 0.245);
            let words = if size == 0 { "Ask Siri" } else { "Ask anything" };
            tl(p, words, z.x + z.h * 0.97, z.cy(), z.h * 0.315, 0.5, 400, 0);
        } else {
            p.fill_circle(z.cx(), z.cy(), z.w * 0.5, wa(0.24));
            siri_icon(p, g, z.cx(), z.cy(), z.w * 0.5);
        }
    }
}

// -- now playing ------------------------------------------------------------------------------------------

struct Playing {
    title: String,
    artist: String,
    playing: bool,
}

static PLAYING: Mutex<Option<Playing>> = Mutex::new(None);
static MUSIC_BUSY: AtomicBool = AtomicBool::new(false);

/// Ask Windows what is playing (on a thread, so drawing never waits for it); the answer is there next time.
fn music_refresh() {
    if MUSIC_BUSY.swap(true, Ordering::Relaxed) {
        return;
    }
    let _ = std::thread::Builder::new().name("desk-music".into()).spawn(|| {
        use windows::Media::Control::{
            GlobalSystemMediaTransportControlsSessionManager as Mgr,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
        };
        unsafe {
            let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
        }
        let got = (|| -> windows::core::Result<Playing> {
            let mgr = Mgr::RequestAsync()?.join()?;
            let s = mgr.GetCurrentSession()?;
            let props = s.TryGetMediaPropertiesAsync()?.join()?;
            let playing = s.GetPlaybackInfo()?.PlaybackStatus()? == Status::Playing;
            Ok(Playing { title: props.Title()?.to_string(), artist: props.Artist()?.to_string(), playing })
        })();
        if let Ok(mut g) = PLAYING.lock() {
            *g = got.ok().filter(|p| !p.title.is_empty());
        }
        MUSIC_BUSY.store(false, Ordering::Relaxed);
    });
}

fn music(p: &mut Painter, size: u8, r: Rect) {
    let (title, artist, playing) =
        match PLAYING.lock().ok().and_then(|g| g.as_ref().map(|m| (m.title.clone(), m.artist.clone(), m.playing))) {
            Some(v) => v,
            None => ("Nothing playing".to_string(), String::new(), false),
        };
    let tile = |p: &mut Painter, t: Rect| {
        p.fill_rounded(t, t.w * 0.2, Color::white(0.18));
        p.icon(Icon::Music, t.inset(t.w * 0.26), Color::white(0.95));
    };
    let state = if playing { "Playing" } else { "Paused" };
    match size {
        0 => {
            tile(p, Rect::new(r.x + 16.0, r.y + 16.0, 56.0, 56.0));
            p.push_clip(Rect::new(r.x + 12.0, r.y + 80.0, r.w - 24.0, 70.0));
            txt(p, &title, Rect::new(r.x + 16.0, r.y + 82.0, r.w - 32.0, 22.0), 14.0, 1.0, true, false);
            txt(p, &artist, Rect::new(r.x + 16.0, r.y + 104.0, r.w - 32.0, 18.0), 12.0, 0.55, false, false);
            p.pop_clip();
        }
        1 => {
            tile(p, Rect::new(r.x + 18.0, r.y + 18.0, r.h - 36.0, r.h - 36.0));
            let x = r.x + r.h;
            p.push_clip(Rect::new(x, r.y, r.right() - x - 8.0, r.h));
            txt(p, &title, Rect::new(x, r.y + 38.0, r.right() - x - 16.0, 26.0), 17.0, 1.0, true, false);
            txt(p, &artist, Rect::new(x, r.y + 66.0, r.right() - x - 16.0, 20.0), 13.5, 0.62, false, false);
            txt(
                p,
                if artist.is_empty() && !playing { "" } else { state },
                Rect::new(x, r.y + 96.0, 120.0, 18.0),
                12.0,
                0.42,
                false,
                false,
            );
            p.pop_clip();
        }
        _ => {
            tile(p, Rect::centered(r.cx(), r.y + 28.0 + 110.0, 220.0, 220.0));
            p.push_clip(Rect::new(r.x + 10.0, r.y + 250.0, r.w - 20.0, 80.0));
            txt(p, &title, Rect::new(r.x + 20.0, r.y + 254.0, r.w - 40.0, 26.0), 18.0, 1.0, true, true);
            txt(p, &artist, Rect::new(r.x + 20.0, r.y + 282.0, r.w - 40.0, 20.0), 14.0, 0.62, false, true);
            txt(
                p,
                if artist.is_empty() && !playing { "" } else { state },
                Rect::new(r.x + 20.0, r.y + 304.0, r.w - 40.0, 18.0),
                12.0,
                0.42,
                false,
                true,
            );
            p.pop_clip();
        }
    }
}

// -- the window class -------------------------------------------------------------------------------------

/// The window that holds the desktop's icons (Progman, or the WorkerW Windows moves them into): widgets owned by it stay
/// when "Show desktop" hides every other window.
fn desktop_owner() -> Option<HWND> {
    unsafe {
        let progman = FindWindowW(w!("Progman"), PCWSTR::null()).ok()?;
        if FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null()).is_ok() {
            return Some(progman);
        }
        let mut wk = FindWindowExW(None, None, w!("WorkerW"), PCWSTR::null()).ok();
        while let Some(h) = wk {
            if FindWindowExW(Some(h), None, w!("SHELLDLL_DefView"), PCWSTR::null()).is_ok() {
                return Some(h);
            }
            wk = FindWindowExW(None, Some(h), w!("WorkerW"), PCWSTR::null()).ok();
        }
        Some(progman)
    }
}

fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(desk_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            w!("Dynamic Notch Widget"),
            WS_POPUP,
            0,
            0,
            8,
            8,
            None,
            None,
            Some(hinst.into()),
            None,
        )?;
        // (owned by the desktop: "Show desktop" leaves it on screen)
        if let Some(owner) = desktop_owner() {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, owner.0 as isize);
        }
        let no_round = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &no_round as *const _ as _,
            std::mem::size_of_val(&no_round) as u32,
        );
        let on = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_EXCLUDED_FROM_PEEK, &on as *const _ as _, 4);
        // the card must not show up in the screen copies its own glass is made from
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &none as *const _ as _, 4);
        Ok(hwnd)
    }
}

extern "system" fn desk_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(|| crate::window::with_app(|a| a.desk_message(hwnd, msg, wp, lp)).flatten());
    match r {
        Ok(Some(v)) => v,
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
