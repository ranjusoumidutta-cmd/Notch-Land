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
const WM_EXITSIZEMOVE: u32 = 0x0232;

/// The widgets: (id, name, icon for Settings).
pub const CHOICES: [(&str, &str, Icon); 10] = [
    ("clock", "Analog clock", Icon::Timer),
    ("digital", "Digital clock", Icon::Info),
    ("calendar", "Calendar", Icon::Grid),
    ("progress", "Day, month and year", Icon::Pulse),
    ("weather", "Weather", Icon::Cloud),
    ("music", "Now playing", Icon::Music),
    ("battery", "Battery", Icon::Bolt),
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
}

pub struct Desk {
    ws: Vec<Wd>,
}

impl Desk {
    pub fn new() -> Self {
        Self { ws: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.ws.is_empty()
    }

    /// Make the windows match `specs`: new ones appear, switched-off ones go, the size and place follow.
    pub fn sync(&mut self, gfx: &Gfx, comp: &Compositor, specs: Vec<Spec>, ui_scale: f32) {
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

    pub fn handle(&mut self, gfx: &Gfx, hwnd: HWND, msg: u32, wp: WPARAM, _lp: LPARAM) -> Option<LRESULT> {
        let i = self.ws.iter().position(|w| w.hwnd == hwnd)?;
        match msg {
            // the whole card is a handle: Windows moves the window itself
            WM_NCHITTEST => Some(LRESULT(2)),
            WM_MOUSEACTIVATE => Some(LRESULT(3)),
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_TIMER if wp.0 == T_GLASS => {
                self.ws[i].glass_tick(gfx);
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_TICK => {
                self.ws[i].draw(gfx);
                Some(LRESULT(0))
            }
            WM_EXITSIZEMOVE => {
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
            // the wide bending edge, then the thin light along it
            if let Some(g) = rim.as_ref() {
                p.draw_rim_to(g, g.rect, 1.0);
            }
            p.stroke_rounded_lit(r.inset(0.75), CORNER - 0.75, 1.6, &LIT);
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
        "progress" | "weather" => 30_000,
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
fn ring(p: &mut Painter, cx: f32, cy: f32, rad: f32, width: f32, frac: Option<f32>, col: Color) {
    p.stroke_circle(cx, cy, rad, width, Color::white(0.10));
    if let Some(f) = frac {
        let f = f.clamp(0.0, 1.0);
        if f > 0.004 {
            p.arc(cx, cy, rad, -std::f32::consts::FRAC_PI_2, f * std::f32::consts::TAU, width, col);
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

fn clock(p: &mut Painter, size: u8, r: Rect) {
    let t = now();
    let pad = 16.0;
    let rad = match size {
        0 => r.w.min(r.h) * 0.5 - pad,
        1 => r.h * 0.5 - pad,
        _ => r.w * 0.5 - pad - 20.0,
    };
    let (cx, cy) = match size {
        0 => (r.cx(), r.cy()),
        1 => (r.x + pad + rad, r.cy()),
        _ => (r.cx(), r.y + pad + rad + 6.0),
    };
    p.fill_circle(cx, cy, rad, Color::white(0.05));
    for i in 0..60 {
        let a = i as f32 / 60.0 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        let major = i % 5 == 0;
        let (r0, r1) = (rad * if major { 0.84 } else { 0.91 }, rad * 0.97);
        p.line(
            cx + a.cos() * r0,
            cy + a.sin() * r0,
            cx + a.cos() * r1,
            cy + a.sin() * r1,
            if major { 2.2 } else { 1.0 },
            Color::white(if major { 0.85 } else { 0.28 }),
        );
    }
    let hand = |p: &mut Painter, frac: f32, len: f32, tail: f32, width: f32, c: Color| {
        let a = frac * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        p.line(
            cx - a.cos() * rad * tail,
            cy - a.sin() * rad * tail,
            cx + a.cos() * rad * len,
            cy + a.sin() * rad * len,
            width,
            c,
        );
    };
    let (h, m, s) = (t.h as f32, t.mi as f32, t.s as f32);
    hand(p, ((h % 12.0) + m / 60.0) / 12.0, 0.50, 0.0, 4.4, Color::white(0.96));
    hand(p, (m + s / 60.0) / 60.0, 0.78, 0.0, 3.2, Color::white(0.96));
    hand(p, s / 60.0, 0.86, 0.16, 1.5, Color::rgba(1.0, 0.45, 0.30, 1.0));
    p.fill_circle(cx, cy, 4.0, Color::rgba(1.0, 0.45, 0.30, 1.0));
    match size {
        1 => {
            let x = cx + rad + 26.0;
            let w = r.right() - x - 14.0;
            txt(p, &format!("{}:{:02}", clock12(t.h), t.mi), Rect::new(x, r.y + 34.0, w, 50.0), 40.0, 1.0, true, false);
            txt(p, DAYS[t.dow as usize], Rect::new(x, r.y + 88.0, w, 20.0), 14.0, 0.75, true, false);
            txt(
                p,
                &format!("{} {}", MONTHS[(t.mo - 1) as usize], t.d),
                Rect::new(x, r.y + 108.0, w, 20.0),
                13.0,
                0.55,
                false,
                false,
            );
        }
        2 => {
            let y = cy + rad + 14.0;
            txt(p, &format!("{}:{:02}", clock12(t.h), t.mi), Rect::new(r.x, y, r.w, 44.0), 36.0, 1.0, true, true);
            txt(
                p,
                &format!("{}, {} {}", DAYS[t.dow as usize], MONTHS[(t.mo - 1) as usize], t.d),
                Rect::new(r.x, y + 42.0, r.w, 22.0),
                14.0,
                0.65,
                false,
                true,
            );
        }
        _ => {}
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

/// A month: weekday letters, then the days, today in a red disc.
fn month_grid(p: &mut Painter, area: Rect, t: &Tm, font: f32) {
    let first = weekday(t.y, t.mo, 1);
    let n = days_in_month(t.y, t.mo);
    let rows = ((first + n + 6) / 7) as f32;
    let cw = area.w / 7.0;
    let ch = area.h / (rows + 1.0);
    for (i, l) in ["S", "M", "T", "W", "T", "F", "S"].iter().enumerate() {
        txt(p, l, Rect::new(area.x + i as f32 * cw, area.y, cw, ch), font * 0.9, 0.42, true, true);
    }
    for d in 1..=n {
        let slot = first + d - 1;
        let (c, rw) = (slot % 7, slot / 7);
        let cell = Rect::new(area.x + c as f32 * cw, area.y + (rw as f32 + 1.0) * ch, cw, ch);
        let today = d == t.d;
        if today {
            p.fill_circle(cell.cx(), cell.cy(), ch.min(cw) * 0.46, Color::rgba(1.0, 0.30, 0.28, 1.0));
        }
        txt(
            p,
            &d.to_string(),
            cell,
            font,
            if today {
                1.0
            } else if c == 0 || c == 6 {
                0.50
            } else {
                0.88
            },
            today,
            true,
        );
    }
}

fn calendar(p: &mut Painter, size: u8, r: Rect) {
    let t = now();
    let red = Color::rgba(1.0, 0.36, 0.34, 1.0);
    let wd = DAYS[t.dow as usize].to_uppercase();
    match size {
        0 => {
            p.text(
                &wd[..3],
                Rect::new(r.x + 18.0, r.y + 16.0, r.w - 36.0, 20.0),
                &TextStyle::new(14.0, red).semibold(),
            );
            txt(p, &t.d.to_string(), Rect::new(r.x + 14.0, r.y + 36.0, r.w - 28.0, 78.0), 66.0, 1.0, true, false);
            txt(
                p,
                MONTHS[(t.mo - 1) as usize],
                Rect::new(r.x + 18.0, r.bottom() - 36.0, r.w - 36.0, 20.0),
                13.0,
                0.62,
                false,
                false,
            );
        }
        1 => {
            p.text(&wd, Rect::new(r.x + 18.0, r.y + 16.0, 140.0, 20.0), &TextStyle::new(14.0, red).semibold());
            txt(p, &t.d.to_string(), Rect::new(r.x + 14.0, r.y + 36.0, 140.0, 78.0), 66.0, 1.0, true, false);
            txt(
                p,
                &format!("{} {}", MONTHS[(t.mo - 1) as usize], t.y),
                Rect::new(r.x + 18.0, r.bottom() - 36.0, 150.0, 20.0),
                13.0,
                0.62,
                false,
                false,
            );
            month_grid(p, Rect::new(r.x + 172.0, r.y + 14.0, r.w - 172.0 - 14.0, r.h - 28.0), &t, 11.0);
        }
        _ => {
            p.text(
                &format!("{} {}", MONTHS[(t.mo - 1) as usize].to_uppercase(), t.y),
                Rect::new(r.x + 20.0, r.y + 16.0, r.w - 40.0, 24.0),
                &TextStyle::new(16.0, red).semibold(),
            );
            month_grid(p, Rect::new(r.x + 14.0, r.y + 52.0, r.w - 28.0, r.h - 52.0 - 16.0), &t, 16.0);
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
                p.fill_circle(r.x + 30.0, y + 12.0, 5.0, rows[i].2);
                txt(p, rows[i].0, Rect::new(r.x + 46.0, y, 80.0, 24.0), 14.0, 0.95, true, false);
                txt(p, l, Rect::new(r.x + 120.0, y, r.w - 134.0, 24.0), 13.0, 0.62, false, false);
            }
        }
    }
}

fn battery(p: &mut Painter, size: u8, r: Rect) {
    let mut s = SYSTEM_POWER_STATUS::default();
    let ok = unsafe { GetSystemPowerStatus(&mut s).is_ok() };
    let none = !ok || s.BatteryFlag == 128 || s.BatteryLifePercent == 255;
    if none {
        gauge(p, size, r, "Power", None, "AC", "No battery found", "Plugged in", Color::rgba(0.40, 0.85, 0.55, 1.0));
        return;
    }
    let pct = s.BatteryLifePercent as u32;
    let charging = s.BatteryFlag & 8 != 0 || (s.ACLineStatus == 1 && pct < 100);
    let col = if charging {
        Color::rgba(0.40, 0.85, 0.55, 1.0)
    } else if pct <= 20 {
        Color::rgba(1.0, 0.40, 0.35, 1.0)
    } else {
        Color::white(0.95)
    };
    let state = if charging {
        "Charging"
    } else if s.ACLineStatus == 1 {
        "Plugged in"
    } else {
        "On battery"
    };
    let left = if s.BatteryLifeTime != u32::MAX && !charging {
        format!("{}h {:02}m left", s.BatteryLifeTime / 3600, s.BatteryLifeTime % 3600 / 60)
    } else {
        String::new()
    };
    gauge(p, size, r, "Battery", Some(pct as f32 / 100.0), &format!("{pct}%"), state, &left, col);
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

fn weather(p: &mut Painter, size: u8, r: Rect) {
    let Some(b) = crate::modules::weather::brief() else {
        p.icon(Icon::Cloud, Rect::centered(r.cx(), r.cy() - 16.0, 44.0, 44.0), Color::white(0.55));
        txt(
            p,
            "Weather shows up here once",
            Rect::new(r.x + 8.0, r.cy() + 12.0, r.w - 16.0, 18.0),
            12.0,
            0.62,
            false,
            true,
        );
        txt(
            p,
            "the forecast has loaded",
            Rect::new(r.x + 8.0, r.cy() + 30.0, r.w - 16.0, 18.0),
            12.0,
            0.62,
            false,
            true,
        );
        return;
    };
    let temp = format!("{:.0}\u{b0}", b.temp);
    match size {
        0 => {
            b.draw_icon(p, Rect::new(r.x + 16.0, r.y + 14.0, 44.0, 44.0));
            txt(p, &temp, Rect::new(r.x + 14.0, r.y + 62.0, r.w - 28.0, 54.0), 46.0, 1.0, true, false);
            txt(p, b.label, Rect::new(r.x + 16.0, r.bottom() - 40.0, r.w - 32.0, 18.0), 12.5, 0.70, true, false);
            txt(p, &b.place, Rect::new(r.x + 16.0, r.bottom() - 22.0, r.w - 32.0, 16.0), 11.0, 0.45, false, false);
        }
        1 => {
            b.draw_icon(p, Rect::new(r.x + 16.0, r.y + 14.0, 40.0, 40.0));
            txt(p, &temp, Rect::new(r.x + 14.0, r.y + 54.0, 120.0, 54.0), 46.0, 1.0, true, false);
            txt(p, b.label, Rect::new(r.x + 16.0, r.bottom() - 40.0, 130.0, 18.0), 12.5, 0.70, true, false);
            txt(p, &b.place, Rect::new(r.x + 16.0, r.bottom() - 22.0, 130.0, 16.0), 11.0, 0.45, false, false);
            let n = b.days.len().min(3);
            let cw = (r.w - 160.0 - 10.0) / 3.0;
            for i in 0..n {
                let d = &b.days[i];
                let x = r.x + 160.0 + i as f32 * cw;
                txt(p, &d.label, Rect::new(x, r.y + 18.0, cw, 18.0), 12.0, 0.62, true, true);
                b.day_icon(i, p, Rect::centered(x + cw * 0.5, r.y + 62.0, 32.0, 32.0));
                txt(p, &format!("{:.0}\u{b0}", d.hi), Rect::new(x, r.y + 90.0, cw, 20.0), 14.0, 1.0, true, true);
                txt(p, &format!("{:.0}\u{b0}", d.lo), Rect::new(x, r.y + 110.0, cw, 18.0), 12.5, 0.45, false, true);
            }
        }
        _ => {
            b.draw_icon(p, Rect::new(r.x + 20.0, r.y + 18.0, 56.0, 56.0));
            txt(p, &temp, Rect::new(r.x + 90.0, r.y + 14.0, 140.0, 66.0), 58.0, 1.0, true, false);
            txt(p, b.label, Rect::new(r.x + 20.0, r.y + 84.0, r.w - 40.0, 22.0), 15.0, 0.80, true, false);
            txt(p, &b.place, Rect::new(r.x + 20.0, r.y + 106.0, r.w - 40.0, 18.0), 12.5, 0.50, false, false);
            let n = b.days.len().min(5);
            for i in 0..n {
                let d = &b.days[i];
                let y = r.y + 140.0 + i as f32 * 38.0;
                p.fill_rounded(Rect::new(r.x + 14.0, y, r.w - 28.0, 34.0), 10.0, Color::white(0.05));
                txt(p, &d.label, Rect::new(r.x + 26.0, y, 100.0, 34.0), 13.0, 0.90, true, false);
                b.day_icon(i, p, Rect::centered(r.cx() - 10.0, y + 17.0, 24.0, 24.0));
                txt(
                    p,
                    &format!("{:.0}\u{b0}", d.lo),
                    Rect::new(r.right() - 120.0, y, 44.0, 34.0),
                    13.0,
                    0.45,
                    false,
                    true,
                );
                txt(
                    p,
                    &format!("{:.0}\u{b0}", d.hi),
                    Rect::new(r.right() - 76.0, y, 44.0, 34.0),
                    13.5,
                    1.0,
                    true,
                    true,
                );
            }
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
        p.fill_rounded(t, t.w * 0.2, Color::rgba(0.55, 0.30, 0.95, 0.90));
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
