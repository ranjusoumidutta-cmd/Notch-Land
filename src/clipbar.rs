//! The clipboard bar: press the clipboard hotkey (Win+C) and a wide black panel rises along the bottom of the
//! screen with everything you copied as a row of cards, newest first. A card shows what it holds (the
//! words, a link, a picture, code, a colour, files), when it was copied, and how big it is. Click a card to
//! paste it, or use the arrow keys and Enter. The `...` button (or a right click) opens the menu of a card.
//! Typing searches, and the mouse wheel scrolls sideways. Cards that run out of view at either end fade out.
//! Everything moves: the panel rises, the cards come in one after the other, they glide when the list
//! changes, lift under the pointer, sink when pressed and fade when deleted; the search box grows out of the
//! magnifier; the menus open and close with a highlight that glides.
//!
//! Cost: nothing exists until the hotkey is pressed for the first time. While it is closed there is no
//! timer and no drawing; while it is open the 15 ms timer runs only as long as something moves.

use std::mem::size_of;
use std::time::Instant;

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_EXCLUDED_FROM_PEEK, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_DONOTROUND,
};
use windows::Win32::Graphics::Gdi::{
    CreateRoundRectRgn, GetMonitorInfoW, MonitorFromPoint, SetWindowRgn, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Compositor;

use crate::cliphist::{self, Row};
use crate::gfx::{Gfx, Icon, Painter, Res, TextStyle};
use crate::host::Host;
use crate::util::{Color, Rect};

use logic::*;

const CLASS: PCWSTR = w!("DynamicNotch.ClipBar");
const T_ANIM: usize = 1;
/// The caret of the search box.
const T_BLINK: usize = 2;
/// The pointer left the window (the windows crate has no name for it).
const WM_MOUSELEAVE: u32 = 0x02A3;

// -- layout (dips) -----------------------------------------------------------------------------------------
/// Space between the panel and the edges of the screen.
const MARGIN: f32 = 8.0;
/// Space left and right of the row of cards.
const PAD: f32 = 17.0;
/// The strip with the search, the label and the menu button.
const HEAD: f32 = 46.0;
const CARD_W: f32 = 161.0;
const CARD_H: f32 = 162.0;
const GAP: f32 = 17.0;
const PANEL_H: f32 = HEAD + CARD_H + 18.0;
const PANEL_R: f32 = 22.0;
const CARD_R: f32 = 11.0;
/// How far the panel rises while it opens.
const RISE: f32 = 26.0;
const MENU_W: f32 = 158.0;
const MENU_ROW: f32 = 25.0;
/// The "Clipboard" label in the strip along the top, and the search box that grows out of the magnifier.
const PILL_W: f32 = 94.0;
const PILL_H: f32 = 22.0;
const FIELD_W: f32 = 340.0;
const FIELD_H: f32 = 28.0;

/// Pure helpers (no Windows in here, so they can be tested anywhere).
mod logic {
    /// What a card holds.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Kind {
        Text,
        Link,
        Image,
        Code,
        Color,
        Files,
    }

    /// "14 min. ago", "1 hr. ago".
    pub fn ago(secs: u64) -> String {
        if secs < 45 {
            return "just now".to_string();
        }
        let m = (secs + 30) / 60;
        if m < 60 {
            return format!("{} min. ago", m.max(1));
        }
        let h = m / 60;
        if h < 24 {
            return format!("{h} hr. ago");
        }
        format!("{} d. ago", h / 24)
    }

    /// "#6E7BF2", "#fff" or "rgb(110, 123, 242)" as red, green and blue.
    pub fn parse_color(t: &str) -> Option<(u8, u8, u8)> {
        let t = t.trim();
        if let Some(h) = t.strip_prefix('#') {
            if !h.chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            return match h.len() {
                6 => {
                    let v = u32::from_str_radix(h, 16).ok()?;
                    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
                }
                3 => {
                    let v = u32::from_str_radix(h, 16).ok()?;
                    let (r, g, b) = ((v >> 8) & 15, (v >> 4) & 15, v & 15);
                    Some(((r * 17) as u8, (g * 17) as u8, (b * 17) as u8))
                }
                _ => None,
            };
        }
        let low = t.to_ascii_lowercase();
        let inner = low.strip_prefix("rgb(")?.strip_suffix(')')?;
        let mut it = inner.split(',').map(|s| s.trim().parse::<u16>());
        let (r, g, b) = (it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?);
        if it.next().is_some() || r > 255 || g > 255 || b > 255 {
            return None;
        }
        Some((r as u8, g as u8, b as u8))
    }

    /// Whether the words look like program code (and which language, as far as can be told).
    pub fn code_lang(t: &str) -> Option<&'static str> {
        const MARKS: [&str; 18] = [
            "{", "}", ");", "=>", "->", "fn ", "func ", "def ", "class ", "import ", "#include", "const ", "let ",
            "var ", "return ", "</", "/>", "::",
        ];
        let hits = MARKS.iter().filter(|m| t.contains(**m)).count();
        let multi = t.contains('\n');
        if !(hits >= 2 || (hits >= 1 && multi)) {
            return None;
        }
        let low = t.to_ascii_lowercase();
        Some(if t.contains("#include") {
            "C++"
        } else if t.contains("fn ") && (t.contains("let ") || t.contains("->") || t.contains("::")) {
            "Rust"
        } else if t.contains("func ") && (t.contains("var ") || t.contains("let ") || t.contains("->")) {
            "Swift"
        } else if t.contains("def ") || (t.contains("import ") && t.contains(':') && !t.contains(';')) {
            "Python"
        } else if low.contains("select ") && low.contains(" from ") {
            "SQL"
        } else if t.contains("</") || t.contains("/>") {
            "HTML"
        } else if t.contains("function") || t.contains("=>") || t.contains("console.") || t.contains("const ") {
            "JavaScript"
        } else {
            "Code"
        })
    }

    /// 0 plain, 1 keyword, 2 text in quotes, 3 number, 4 comment, 5 a type (starts with a capital).
    pub type Run = (String, u8);

    const KEYWORDS: [&str; 34] = [
        "func", "fn", "let", "var", "const", "def", "class", "struct", "enum", "impl", "pub", "use", "mod", "if",
        "else", "for", "while", "in", "return", "import", "from", "match", "switch", "case", "self", "true", "false",
        "nil", "null", "new", "async", "await", "print", "static",
    ];

    /// One line of code cut into runs of one kind each, for colouring.
    pub fn code_runs(line: &str) -> Vec<Run> {
        let cs: Vec<char> = line.chars().collect();
        let mut out: Vec<Run> = Vec::new();
        let mut push = |s: String, k: u8| {
            if s.is_empty() {
                return;
            }
            match out.last_mut() {
                Some(last) if last.1 == k => last.0.push_str(&s),
                _ => out.push((s, k)),
            }
        };
        let mut i = 0;
        while i < cs.len() {
            let c = cs[i];
            if c == '/' && cs.get(i + 1) == Some(&'/') {
                push(cs[i..].iter().collect(), 4);
                break;
            }
            if c == '"' {
                let mut j = i + 1;
                while j < cs.len() && cs[j] != '"' {
                    j += if cs[j] == '\\' { 2 } else { 1 };
                }
                let end = (j + 1).min(cs.len());
                push(cs[i..end].iter().collect(), 2);
                i = end;
            } else if c.is_alphabetic() || c == '_' {
                let mut j = i;
                while j < cs.len() && (cs[j].is_alphanumeric() || cs[j] == '_') {
                    j += 1;
                }
                let word: String = cs[i..j].iter().collect();
                let k = if KEYWORDS.contains(&word.as_str()) {
                    1
                } else if c.is_uppercase() {
                    5
                } else {
                    0
                };
                push(word, k);
                i = j;
            } else if c.is_ascii_digit() {
                let mut j = i;
                while j < cs.len() && (cs[j].is_ascii_alphanumeric() || cs[j] == '.') {
                    j += 1;
                }
                push(cs[i..j].iter().collect(), 3);
                i = j;
            } else {
                push(c.to_string(), 0);
                i += 1;
            }
        }
        out
    }

    /// Black on light colours, white on dark ones: 1 for black ink, 0 for white.
    pub fn dark_ink(r: u8, g: u8, b: u8) -> bool {
        0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32 > 150.0
    }

    /// `n` of something: "1 character", "40 characters".
    pub fn count(n: usize, one: &str, many: &str) -> String {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    }

    pub fn toward(x: f32, t: f32, step: f32) -> f32 {
        if (t - x).abs() <= step {
            t
        } else {
            x + step * (t - x).signum()
        }
    }

    pub fn ease_out(t: f32) -> f32 {
        let t = 1.0 - t.clamp(0.0, 1.0);
        1.0 - t * t * t
    }

    pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
        a + (b - a) * t
    }

    /// Progress (eased, 0..1) of a part that starts `delay` into a whole that runs from 0 to 1.
    pub fn part(t: f32, delay: f32) -> f32 {
        ease_out(((t - delay) / (1.0 - delay)).clamp(0.0, 1.0))
    }

    /// 0 to 1 with a little overshoot on the way.
    pub fn pop(t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0) - 1.0;
        1.0 + 2.70158 * t * t * t + 1.70158 * t * t
    }

    /// Moves `x` a fraction `k` of the way to `t` (it stops when it is `eps` away). True while it moves.
    pub fn glide(x: &mut f32, t: f32, k: f32, eps: f32) -> bool {
        let d = t - *x;
        if d.abs() <= eps {
            *x = t;
            false
        } else {
            *x += d * k;
            true
        }
    }

    /// Moves `x` by at most `by` towards `t`. True while it has not arrived.
    pub fn step(x: &mut f32, t: f32, by: f32) -> bool {
        *x = toward(*x, t, by);
        *x != t
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn motion() {
            assert!(pop(0.0).abs() < 1e-6 && (pop(1.0) - 1.0).abs() < 1e-6);
            assert!((0..100).any(|i| pop(i as f32 / 100.0) > 1.0), "it overshoots a little");
            assert!(part(0.0, 0.3) == 0.0 && (part(1.0, 0.3) - 1.0).abs() < 1e-6);
            assert!(part(0.5, 0.0) > part(0.5, 0.3));
            let mut x = 0.0;
            let mut n = 0;
            while glide(&mut x, 10.0, 0.3, 0.05) {
                n += 1;
                assert!(n < 100);
            }
            assert_eq!(x, 10.0);
            let mut y = 0.0;
            assert!(step(&mut y, 1.0, 0.4) && step(&mut y, 1.0, 0.4) && !step(&mut y, 1.0, 0.4) && y == 1.0);
            assert!(!step(&mut y, 1.0, 0.4));
        }

        #[test]
        fn ages() {
            assert_eq!(ago(5), "just now");
            assert_eq!(ago(14 * 60), "14 min. ago");
            assert_eq!(ago(60 * 60 + 5), "1 hr. ago");
            assert_eq!(ago(3 * 86_400), "3 d. ago");
        }

        #[test]
        fn colours() {
            assert_eq!(parse_color("#6E7BF2"), Some((110, 123, 242)));
            assert_eq!(parse_color(" #fff "), Some((255, 255, 255)));
            assert_eq!(parse_color("rgb(1, 2, 3)"), Some((1, 2, 3)));
            assert_eq!(parse_color("rgb(1, 2, 300)"), None);
            assert_eq!(parse_color("#12345"), None);
            assert_eq!(parse_color("hello"), None);
        }

        #[test]
        fn code() {
            let swift = "func greet(_ name: String) -> String {\n    \"Hello\"\n}";
            assert_eq!(code_lang(swift), Some("Swift"));
            assert_eq!(code_lang("Launch review moved to 10:00."), None);
            assert_eq!(code_lang("fn main() { let x = 1; }"), Some("Rust"));
        }

        #[test]
        fn runs() {
            let r = code_runs("func greet(\"Hi\") // x");
            assert_eq!(r[0], ("func".to_string(), 1));
            assert!(r.iter().any(|(s, k)| s == "\"Hi\"" && *k == 2));
            assert_eq!(r.last().unwrap().1, 4);
            let joined: String = r.iter().map(|(s, _)| s.as_str()).collect();
            assert_eq!(joined, "func greet(\"Hi\") // x");
        }

        #[test]
        fn counts() {
            assert_eq!(count(1, "character", "characters"), "1 character");
            assert_eq!(count(40, "character", "characters"), "40 characters");
            assert!(dark_ink(255, 255, 255) && !dark_ink(0, 0, 0));
        }
    }
}

/// What a card's menu entry does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    Paste,
    Copy,
    Pin,
    Fav,
    Delete,
    ClearAll,
}

/// A menu that is open: over a card, or the one of the button in the corner.
struct Menu {
    /// The card it belongs to (None: the corner menu).
    id: Option<u64>,
    rect: Rect,
    items: Vec<(String, Act)>,
    hot: Option<usize>,
    /// 0 = gone, 1 = fully open; it sinks away again while `closing`.
    t: f32,
    closing: bool,
    /// Where the highlight is (it glides from row to row) and how visible it is.
    hot_y: f32,
    hot_a: f32,
}

impl Menu {
    fn row_y(&self, i: usize) -> f32 {
        self.rect.y + 5.0 + i as f32 * MENU_ROW
    }

    fn set_hot(&mut self, h: Option<usize>) {
        if let Some(i) = h {
            if self.hot_a < 0.02 {
                self.hot_y = self.row_y(i);
            }
        }
        self.hot = h;
    }
}

/// How one card is doing: where it is (it glides) and how far each of its little animations has come.
struct Ca {
    id: u64,
    x: f32,
    /// Appearing: below 0 it still waits its turn, at 1 it is there.
    t: f32,
    hov: f32,
    prs: f32,
    pin: f32,
    fav: f32,
}

/// A card that was taken away: it fades out where it was.
struct Ghost {
    row: Row,
    x: f32,
    die: f32,
}

/// Where card `i` rests (dips, from the start of the row).
fn target_x(i: usize) -> f32 {
    PAD + i as f32 * (CARD_W + GAP)
}

pub struct ClipBar {
    hwnd: HWND,
    host: Host,
    res: Res,
    ui_scale: f32,
    open: bool,
    visible: bool,
    scale: f32,
    win_px: (i32, i32, i32, i32),
    /// Width of the panel (dips).
    w: f32,
    /// 0 = gone, 1 = fully open.
    anim: f32,
    /// What is shown now: the history through the search.
    rows: Vec<Row>,
    cards: Vec<Ca>,
    ghosts: Vec<Ghost>,
    loaded: Instant,
    sel: usize,
    /// How far the row is scrolled (dips) and where it is heading.
    scroll: f32,
    scroll_to: f32,
    query: String,
    searching: bool,
    /// How far the search box has opened.
    search_t: f32,
    caret_on: bool,
    blink_on: bool,
    menu: Option<Menu>,
    /// The pointer in dips (-1 when it is not over the panel).
    mouse: (f32, f32),
    /// Hover glow of the search button and of the three dots.
    hv: [f32; 2],
    empty_t: f32,
    /// The ring around the chosen card: where it is (it glides) and how visible it is.
    ring: (f32, f32),
    /// The card the button is held down on.
    press: Option<u64>,
    timer_on: bool,
    tracking: bool,
    last_tick: Instant,
}

impl ClipBar {
    pub fn new(gfx: &Gfx, compositor: Compositor) -> windows::core::Result<Self> {
        let hwnd = create_window()?;
        let host = Host::new_shared(hwnd, gfx, 64, 64, compositor)?;
        let res = Res::new(gfx)?;
        Ok(Self {
            hwnd,
            host,
            res,
            ui_scale: 1.0,
            open: false,
            visible: false,
            scale: 1.0,
            win_px: (0, 0, 0, 0),
            w: 800.0,
            anim: 0.0,
            rows: Vec::new(),
            cards: Vec::new(),
            ghosts: Vec::new(),
            loaded: Instant::now(),
            sel: 0,
            scroll: 0.0,
            scroll_to: 0.0,
            query: String::new(),
            searching: false,
            search_t: 0.0,
            caret_on: true,
            blink_on: false,
            menu: None,
            mouse: (-1.0, -1.0),
            hv: [0.0; 2],
            empty_t: 0.0,
            ring: (PAD, 0.0),
            press: None,
            timer_on: false,
            tracking: false,
            last_tick: Instant::now(),
        })
    }

    pub fn recover(&mut self, gfx: &Gfx) {
        let _ = self.host.set_rendering_device(gfx);
        if let Ok(r) = Res::new(gfx) {
            self.res = r;
        }
        self.draw(gfx);
    }

    pub fn toggle(&mut self, gfx: &Gfx, ui_scale: f32) {
        self.ui_scale = ui_scale;
        if self.open {
            self.hide();
        } else {
            self.show(gfx);
        }
    }

    // -- the cards ---------------------------------------------------------------------------------------

    /// The history again, through the search. Cards that are gone fade out where they were, the others glide
    /// to their new places, new ones come in. With `intro` the cards come in one after the other.
    fn reload(&mut self, intro: bool) {
        let old = std::mem::replace(&mut self.rows, cliphist::rows(&self.query));
        for r in old {
            if self.rows.iter().any(|n| n.id == r.id) {
                continue;
            }
            if let Some(i) = self.cards.iter().position(|c| c.id == r.id) {
                let c = self.cards.remove(i);
                self.ghosts.push(Ghost { row: r, x: c.x, die: 0.0 });
            }
        }
        for (i, r) in self.rows.iter().enumerate() {
            if self.cards.iter().any(|c| c.id == r.id) {
                continue;
            }
            let t = if intro { -(i.min(9) as f32) * 0.09 } else { 0.0 };
            let (pin, fav) = (r.pinned as u8 as f32, r.fav as u8 as f32);
            self.cards.push(Ca { id: r.id, x: target_x(i), t, hov: 0.0, prs: 0.0, pin, fav });
        }
        self.loaded = Instant::now();
        self.sel = self.sel.min(self.rows.len().saturating_sub(1));
        self.clamp_scroll();
    }

    fn content_w(&self) -> f32 {
        let n = self.rows.len() as f32;
        PAD * 2.0 + n * CARD_W + (n - 1.0).max(0.0) * GAP
    }

    fn max_scroll(&self) -> f32 {
        (self.content_w() - self.w).max(0.0)
    }

    fn clamp_scroll(&mut self) {
        let m = self.max_scroll();
        self.scroll_to = self.scroll_to.clamp(0.0, m);
        self.scroll = self.scroll.clamp(0.0, m);
    }

    /// Where card `i` is right now (it may still be gliding).
    fn card_rect(&self, i: usize) -> Rect {
        let id = self.rows[i].id;
        let x = self.cards.iter().find(|c| c.id == id).map_or(target_x(i), |c| c.x);
        Rect::new(x - self.scroll, HEAD, CARD_W, CARD_H)
    }

    /// Scroll so that card `i` is fully in view.
    fn reveal(&mut self, i: usize) {
        let x = target_x(i);
        if x - self.scroll_to < PAD {
            self.scroll_to = x - PAD;
        } else if x + CARD_W - self.scroll_to > self.w - PAD {
            self.scroll_to = x + CARD_W - (self.w - PAD);
        }
        self.clamp_scroll();
    }

    fn card_at(&self, x: f32, y: f32) -> Option<usize> {
        if y < HEAD || y > HEAD + CARD_H {
            return None;
        }
        (0..self.rows.len()).find(|&i| self.card_rect(i).contains(x, y))
    }

    fn searching_shown(&self) -> bool {
        self.searching || !self.query.is_empty()
    }

    /// The part of the search that reacts to the pointer: the magnifier, or the cross once it is open.
    fn search_btn(&self, hr: &HeadRects) -> Rect {
        if self.searching_shown() {
            hr.close
        } else {
            hr.search
        }
    }

    // -- menus -------------------------------------------------------------------------------------------

    /// The menu, unless it is on its way out.
    fn menu_live(&self) -> Option<&Menu> {
        self.menu.as_ref().filter(|m| !m.closing)
    }

    /// The menu sinks away (and is gone when that is done).
    fn close_menu(&mut self) {
        if let Some(m) = self.menu.as_mut().filter(|m| !m.closing) {
            m.closing = true;
            m.hot = None;
            self.kick();
        }
    }

    // -- showing and hiding ------------------------------------------------------------------------------

    fn show(&mut self, gfx: &Gfx) {
        if !self.place() {
            return;
        }
        let again = self.visible;
        self.query.clear();
        self.searching = false;
        self.menu = None;
        self.press = None;
        self.sel = 0;
        self.scroll = 0.0;
        self.scroll_to = 0.0;
        self.mouse = (-1.0, -1.0);
        self.search_t = 0.0;
        self.hv = [0.0; 2];
        self.empty_t = 0.0;
        self.ring = (PAD, 0.0);
        self.cards.clear();
        self.ghosts.clear();
        self.rows.clear();
        self.reload(true);
        self.open = true;
        self.visible = true;
        if !again {
            self.anim = 0.0;
        }
        unsafe {
            if !again {
                let _ = ShowWindow(self.hwnd, SW_SHOW);
            }
            if !SetForegroundWindow(self.hwnd).as_bool() || GetForegroundWindow() != self.hwnd {
                // Windows only lets the window in front take the focus: a harmless key tap unlocks it
                let inputs = [key_input(VK_MENU, false), key_input(VK_MENU, true)];
                SendInput(&inputs, size_of::<INPUT>() as i32);
                let _ = SetForegroundWindow(self.hwnd);
            }
            let _ = SetFocus(Some(self.hwnd));
        }
        self.sync_blink();
        self.draw(gfx);
        self.kick();
    }

    /// Start closing: it sinks away, then `finish_hide` puts the window away.
    pub fn hide(&mut self) {
        if !self.open {
            return;
        }
        self.open = false;
        self.menu = None;
        self.press = None;
        self.sync_blink();
        self.kick();
    }

    fn finish_hide(&mut self) {
        self.visible = false;
        self.tracking = false;
        self.rows = Vec::new();
        self.cards = Vec::new();
        self.ghosts = Vec::new();
        self.blink_on = false;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_ANIM);
            let _ = KillTimer(Some(self.hwnd), T_BLINK);
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.timer_on = false;
    }

    fn kick(&mut self) {
        if self.timer_on {
            return;
        }
        self.timer_on = true;
        self.last_tick = Instant::now();
        unsafe {
            SetTimer(Some(self.hwnd), T_ANIM, 15, None);
        }
    }

    /// The caret of the search box blinks on a slow timer of its own, only while the box is open.
    fn sync_blink(&mut self) {
        let want = self.open && self.searching_shown();
        if want && !self.blink_on {
            self.blink_on = true;
            self.caret_on = true;
            unsafe {
                SetTimer(Some(self.hwnd), T_BLINK, 530, None);
            }
        } else if !want && self.blink_on {
            self.blink_on = false;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_BLINK);
            }
        }
    }

    /// One step of every animation. Returns whether anything is still moving.
    fn tick(&mut self) -> bool {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32().min(0.05);
        self.last_tick = now;
        let mut busy = false;

        let open_to = if self.open { 1.0 } else { 0.0 };
        self.anim = toward(self.anim, open_to, dt / if self.open { 0.36 } else { 0.18 });
        busy |= self.anim != open_to;
        busy |= glide(&mut self.scroll, self.scroll_to, 1.0 - (-dt * 16.0).exp(), 0.3);

        // the search box opens and closes
        let shown = if self.searching_shown() { 1.0 } else { 0.0 };
        busy |= step(&mut self.search_t, shown, dt / 0.26);

        // the glow under the buttons
        let hr = head_rects(self.w);
        let (mx, my) = self.mouse;
        let corner = self.menu_live().is_some_and(|m| m.id.is_none());
        let over = [self.search_btn(&hr).contains(mx, my), hr.more.contains(mx, my) || corner];
        for (h, o) in self.hv.iter_mut().zip(over) {
            busy |= step(h, o as u8 as f32, dt / 0.13);
        }

        // the cards: glide to their places, come in, lift under the pointer, sink when pressed, pop their badges
        let sel_id = self.rows.get(self.sel).map(|r| r.id);
        let press = self.press;
        let kx = 1.0 - (-dt * 13.0).exp();
        for (i, r) in self.rows.iter().enumerate() {
            let Some(c) = self.cards.iter_mut().find(|c| c.id == r.id) else { continue };
            busy |= glide(&mut c.x, target_x(i), kx, 0.3);
            if c.t < 1.0 {
                c.t = (c.t + dt / 0.3).min(1.0);
                busy = true;
            }
            busy |= step(&mut c.hov, (sel_id == Some(r.id)) as u8 as f32, dt / 0.14);
            busy |= step(&mut c.prs, (press == Some(r.id)) as u8 as f32, dt / 0.09);
            busy |= step(&mut c.pin, r.pinned as u8 as f32, dt / 0.26);
            busy |= step(&mut c.fav, r.fav as u8 as f32, dt / 0.26);
        }
        for g in self.ghosts.iter_mut() {
            g.die = (g.die + dt / 0.2).min(1.0);
        }
        self.ghosts.retain(|g| g.die < 1.0);
        busy |= !self.ghosts.is_empty();

        // the ring follows the chosen card
        busy |= glide(&mut self.ring.0, target_x(self.sel), 1.0 - (-dt * 15.0).exp(), 0.3);
        busy |= step(&mut self.ring.1, if self.rows.is_empty() { 0.0 } else { 1.0 }, dt / 0.45);
        busy |= step(&mut self.empty_t, self.rows.is_empty() as u8 as f32, dt / 0.3);

        // the menu opens, its highlight glides, it sinks away again
        let mut gone = false;
        if let Some(m) = self.menu.as_mut() {
            let to = if m.closing { 0.0 } else { 1.0 };
            m.t = toward(m.t, to, dt / if m.closing { 0.12 } else { 0.22 });
            busy |= m.t != to;
            if let Some(h) = m.hot {
                let y = m.row_y(h);
                busy |= glide(&mut m.hot_y, y, 1.0 - (-dt * 22.0).exp(), 0.2);
            }
            busy |= step(&mut m.hot_a, m.hot.is_some() as u8 as f32, dt / 0.12);
            gone = m.closing && m.t <= 0.0;
        }
        if gone {
            self.menu = None;
        }
        busy
    }

    /// The window runs along the bottom of the screen the pointer is on, above the taskbar.
    fn place(&mut self) -> bool {
        unsafe {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(mon, &mut mi).as_bool() {
                return false;
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let scale = dx as f32 / 96.0 * self.ui_scale;
            let work = mi.rcWork;
            let m = (MARGIN * scale).round() as i32;
            let wpx = (work.right - work.left) - 2 * m;
            let hpx = (PANEL_H * scale).ceil() as i32;
            if wpx < (300.0 * scale) as i32 {
                return false;
            }
            let x = work.left + m;
            let y = work.bottom - hpx - m;
            let resized = (wpx, hpx) != (self.win_px.2, self.win_px.3) || (scale - self.scale).abs() > 0.001;
            self.scale = scale;
            self.w = wpx as f32 / scale;
            self.win_px = (x, y, wpx, hpx);
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, wpx, hpx, SWP_NOACTIVATE);
            if resized {
                let _ = self.host.resize(wpx, hpx);
            }
            // rounded, so the corners of the window never catch a click
            let r = (PANEL_R * 2.0 * scale) as i32;
            let rgn = CreateRoundRectRgn(0, 0, wpx + 1, hpx + 1, r, r);
            SetWindowRgn(self.hwnd, Some(rgn), false);
        }
        true
    }

    // -- doing things ------------------------------------------------------------------------------------

    fn paste(&mut self, id: u64) {
        let hwnd = self.hwnd;
        self.hide();
        if cliphist::copy_back(hwnd, id) {
            paste_soon();
        }
    }

    /// The menu of a card (or, with `id` None, of the button in the corner), with its corner at (`x`, `y`).
    fn open_menu(&mut self, id: Option<u64>, x: f32, y: f32) {
        let items: Vec<(String, Act)> = match id {
            None => vec![("Clear history".to_string(), Act::ClearAll)],
            Some(id) => {
                let r = self.rows.iter().find(|r| r.id == id);
                let (pinned, fav) = r.map_or((false, false), |r| (r.pinned, r.fav));
                vec![
                    ("Paste".to_string(), Act::Paste),
                    ("Copy".to_string(), Act::Copy),
                    (if pinned { "Unpin" } else { "Pin" }.to_string(), Act::Pin),
                    (if fav { "Unfavorite" } else { "Favorite" }.to_string(), Act::Fav),
                    ("Delete".to_string(), Act::Delete),
                ]
            }
        };
        let h = items.len() as f32 * MENU_ROW + 10.0;
        let rx = x.clamp(6.0, (self.w - MENU_W - 6.0).max(6.0));
        let ry = y.clamp(6.0, (PANEL_H - h - 6.0).max(6.0));
        let rect = Rect::new(rx, ry, MENU_W, h);
        self.menu = Some(Menu { id, rect, items, hot: None, t: 0.0, closing: false, hot_y: ry + 5.0, hot_a: 0.0 });
        self.kick();
    }

    fn menu_hit(&self, x: f32, y: f32) -> Option<usize> {
        let m = self.menu_live()?;
        if !m.rect.contains(x, y) {
            return None;
        }
        let i = ((y - m.rect.y - 5.0) / MENU_ROW).floor();
        (i >= 0.0 && (i as usize) < m.items.len()).then_some(i as usize)
    }

    fn run_menu(&mut self, i: usize) {
        let Some(m) = self.menu_live() else { return };
        let Some(&(_, act)) = m.items.get(i) else { return };
        let id = m.id;
        let hwnd = self.hwnd;
        self.close_menu();
        match (act, id) {
            (Act::Paste, Some(id)) => {
                self.paste(id);
                return;
            }
            (Act::Copy, Some(id)) => {
                self.hide();
                cliphist::copy_back(hwnd, id);
                return;
            }
            (Act::Pin, Some(id)) => cliphist::toggle_pin(id),
            (Act::Fav, Some(id)) => cliphist::toggle_fav(id),
            (Act::Delete, Some(id)) => cliphist::remove(id),
            (Act::ClearAll, _) => cliphist::clear_unpinned(),
            _ => {}
        }
        self.reload(false);
        self.kick();
    }

    /// A letter typed: the cards are searched.
    fn typed(&mut self, ch: u32) {
        if ch < 32 || ch == 127 {
            return;
        }
        let Some(c) = char::from_u32(ch) else { return };
        self.close_menu();
        self.query.push(c);
        self.searching = true;
        self.caret_on = true;
        self.sel = 0;
        self.scroll_to = 0.0;
        self.reload(false);
        self.sync_blink();
        self.kick();
    }

    fn key(&mut self, vk: u16) {
        let n = self.rows.len();
        if vk == VK_ESCAPE.0 {
            if self.menu_live().is_some() {
                self.close_menu();
            } else if !self.query.is_empty() || self.searching {
                self.query.clear();
                self.searching = false;
                self.reload(false);
            } else {
                self.hide();
            }
        } else if vk == VK_BACK.0 {
            if self.query.pop().is_some() {
                self.caret_on = true;
                self.reload(false);
            } else {
                self.searching = false;
            }
        } else if vk == VK_UP.0 || vk == VK_DOWN.0 {
            if let Some(m) = self.menu.as_mut().filter(|m| !m.closing) {
                let last = m.items.len().saturating_sub(1);
                let h = match (m.hot, vk == VK_DOWN.0) {
                    (None, true) => 0,
                    (None, false) => last,
                    (Some(h), true) => (h + 1).min(last),
                    (Some(h), false) => h.saturating_sub(1),
                };
                m.set_hot(Some(h));
            }
        } else if vk == VK_LEFT.0 && n > 0 {
            self.sel = self.sel.saturating_sub(1);
            self.reveal(self.sel);
        } else if vk == VK_RIGHT.0 && n > 0 {
            self.sel = (self.sel + 1).min(n - 1);
            self.reveal(self.sel);
        } else if vk == VK_HOME.0 && n > 0 {
            self.sel = 0;
            self.reveal(0);
        } else if vk == VK_END.0 && n > 0 {
            self.sel = n - 1;
            self.reveal(n - 1);
        } else if vk == VK_RETURN.0 {
            if let Some(h) = self.menu_live().and_then(|m| m.hot) {
                self.run_menu(h);
            } else if let Some(id) = self.rows.get(self.sel).map(|r| r.id) {
                self.paste(id);
            }
        } else if vk == VK_DELETE.0 {
            if let Some(id) = self.rows.get(self.sel).map(|r| r.id) {
                cliphist::remove(id);
                self.reload(false);
            }
        }
        self.sync_blink();
        self.kick();
    }

    fn click(&mut self, x: f32, y: f32) {
        if self.menu_live().is_some() {
            match self.menu_hit(x, y) {
                Some(i) => self.run_menu(i),
                None => self.close_menu(),
            }
            self.kick();
            return;
        }
        let hr = head_rects(self.w);
        if self.searching_shown() && hr.close.contains(x, y) {
            // the cross puts the search away
            self.query.clear();
            self.searching = false;
            self.reload(false);
        } else if !self.searching_shown() && hr.search.contains(x, y) {
            self.searching = true;
            self.caret_on = true;
        } else if hr.more.contains(x, y) {
            self.open_menu(None, hr.more.right() - MENU_W, hr.more.bottom() + 4.0);
        } else if let Some(i) = self.card_at(x, y) {
            let c = self.card_rect(i);
            let id = self.rows[i].id;
            if more_button(c).contains(x, y) {
                self.sel = i;
                let b = more_button(c);
                self.open_menu(Some(id), b.right() - MENU_W, b.bottom() + 4.0);
            } else {
                self.paste(id);
            }
        }
        self.sync_blink();
        self.kick();
    }

    pub fn handle(&mut self, gfx: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let pos = |s: &Self| {
            let (x, y) = (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32);
            (x as f32 / s.scale.max(0.1), y as f32 / s.scale.max(0.1))
        };
        match msg {
            WM_ACTIVATE => {
                // it is a pop-up: clicking anywhere else puts it away
                if (wp.0 & 0xFFFF) == 0 && self.open {
                    self.hide();
                }
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_KEYDOWN | WM_SYSKEYDOWN if self.open => {
                self.key(wp.0 as u16);
                Some(LRESULT(0))
            }
            WM_CHAR if self.open => {
                self.typed(wp.0 as u32);
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE if self.open => {
                if !self.tracking {
                    self.tracking = true;
                    let mut t = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut t);
                    }
                }
                let (x, y) = pos(self);
                self.mouse = (x, y);
                if self.menu_live().is_some() {
                    let hot = self.menu_hit(x, y);
                    if let Some(m) = self.menu.as_mut() {
                        m.set_hot(hot);
                    }
                } else if let Some(i) = self.card_at(x, y) {
                    self.sel = i;
                }
                self.kick();
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                self.mouse = (-1.0, -1.0);
                self.press = None;
                self.kick();
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL if self.open => {
                let d = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as f32 / 120.0;
                // the wheel moves the row sideways: rolling down goes on to older cards
                let step = if msg == WM_MOUSEWHEEL { -d } else { d } * (CARD_W + GAP);
                self.scroll_to += step;
                self.clamp_scroll();
                self.kick();
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN if self.open => {
                let (x, y) = pos(self);
                if self.menu_live().is_none() {
                    self.press = self
                        .card_at(x, y)
                        .filter(|&i| !more_button(self.card_rect(i)).contains(x, y))
                        .map(|i| self.rows[i].id);
                }
                self.kick();
                Some(LRESULT(0))
            }
            WM_LBUTTONUP if self.open => {
                let (x, y) = pos(self);
                self.press = None;
                self.click(x, y);
                Some(LRESULT(0))
            }
            WM_RBUTTONUP if self.open => {
                let (x, y) = pos(self);
                if self.menu_live().is_some() {
                    self.close_menu();
                } else if let Some(i) = self.card_at(x, y) {
                    self.sel = i;
                    let id = self.rows[i].id;
                    self.open_menu(Some(id), x, y);
                }
                self.kick();
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_BLINK => {
                self.caret_on = !self.caret_on;
                self.draw(gfx);
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_ANIM => {
                let more = self.tick();
                if !more && !self.open {
                    self.finish_hide();
                    return Some(LRESULT(0));
                }
                self.draw(gfx);
                if !more {
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_ANIM);
                    }
                    self.timer_on = false;
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    // -- drawing -----------------------------------------------------------------------------------------

    fn draw(&mut self, gfx: &Gfx) {
        if !self.visible || self.win_px.2 == 0 {
            return;
        }
        let (dc, _) = match self.host.begin_draw() {
            Ok(v) => v,
            Err(err) => {
                crate::log!("clipbar: begin_draw failed: {err}");
                return;
            }
        };
        let e = ease_out(self.anim.clamp(0.0, 1.0));
        let rise = (1.0 - e) * RISE;
        let scale = self.scale;
        let age = self.loaded.elapsed().as_secs();
        // black to clear: Windows' live blur sits behind the panel, under the fade
        self.host.set_backdrop2_rounded(
            Rect::new(0.0, rise * scale, self.w * scale, PANEL_H * scale),
            PANEL_R * scale,
            e,
        );
        {
            let Self {
                res,
                rows,
                cards,
                ghosts,
                menu,
                query,
                caret_on,
                sel,
                scroll,
                w,
                search_t,
                hv,
                empty_t,
                ring,
                anim,
                ..
            } = &mut *self;
            let mut p = Painter::new(dc, gfx, res, scale, 0.0, rise * scale);
            p.clear();
            p.alpha = e;
            let v = View {
                w: *w,
                rows: &rows[..],
                cards: &cards[..],
                ghosts: &ghosts[..],
                sel: *sel,
                scroll: *scroll,
                query: query.as_str(),
                caret_on: *caret_on,
                search_t: *search_t,
                menu: menu.as_ref(),
                hv: *hv,
                empty_t: *empty_t,
                ring: *ring,
                anim: *anim,
                e,
                age,
            };
            paint(&mut p, &v);
        }
        if let Err(err) = self.host.end_draw() {
            crate::log!("clipbar: end_draw failed: {err}");
        }
        self.res.end_frame();
    }
}

impl Drop for ClipBar {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_ANIM);
            let _ = KillTimer(Some(self.hwnd), T_BLINK);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Where the parts of the strip along the top are.
struct HeadRects {
    logo: Rect,
    /// The magnifier button.
    search: Rect,
    /// The "Clipboard" label.
    pill: Rect,
    /// The search box when it is open, and the cross inside it.
    field: Rect,
    close: Rect,
    more: Rect,
}

fn head_rects(w: f32) -> HeadRects {
    let cy = HEAD * 0.5 - 2.0;
    let pill = Rect::centered(w * 0.5, cy, PILL_W, PILL_H);
    let field = Rect::centered(w * 0.5, cy, FIELD_W.min(w - 160.0), FIELD_H);
    HeadRects {
        logo: Rect::centered(24.0, cy, 16.0, 16.0),
        search: Rect::centered(pill.x - 22.0, cy, 24.0, 24.0),
        pill,
        field,
        close: Rect::centered(field.right() - 17.0, cy, 24.0, 24.0),
        more: Rect::centered(w - 26.0, cy, 26.0, 24.0),
    }
}

/// The `...` button of a card.
fn more_button(c: Rect) -> Rect {
    Rect::new(c.right() - 5.0 - 24.0, c.y + 5.0, 24.0, 19.0)
}

/// Everything `paint` needs, borrowed from the bar.
struct View<'a> {
    w: f32,
    rows: &'a [Row],
    cards: &'a [Ca],
    ghosts: &'a [Ghost],
    sel: usize,
    scroll: f32,
    query: &'a str,
    caret_on: bool,
    search_t: f32,
    menu: Option<&'a Menu>,
    hv: [f32; 2],
    empty_t: f32,
    ring: (f32, f32),
    /// How far the panel has opened (0..1, linear) and the same eased.
    anim: f32,
    e: f32,
    /// Seconds passed since the cards were loaded.
    age: u64,
}

fn paint(p: &mut Painter, v: &View) {
    let panel = Rect::new(0.0, 0.0, v.w, PANEL_H);
    // the whole panel grows a little as it opens
    let whole = p.push_scale(0.94 + 0.06 * v.e, v.w * 0.5, PANEL_H);
    if let Some(g) = p.path(|b| {
        let (r, rad) = (panel, PANEL_R);
        b.move_to(r.x + rad, r.y);
        b.line_to(r.right() - rad, r.y);
        b.arc_to(r.right(), r.y + rad, rad, true);
        b.line_to(r.right(), r.bottom() - rad);
        b.arc_to(r.right() - rad, r.bottom(), rad, true);
        b.line_to(r.x + rad, r.bottom());
        b.arc_to(r.x, r.bottom() - rad, rad, true);
        b.line_to(r.x, r.y + rad);
        b.arc_to(r.x + rad, r.y, rad, true);
    }) {
        let mut st = [(0.0f32, Color::rgba(0.0, 0.0, 0.0, 1.0)); 8];
        for (i, s) in st.iter_mut().enumerate() {
            let u = i as f32 / 7.0;
            let k = ((u - 0.12) / 0.88).clamp(0.0, 1.0);
            let k = k * k * (3.0 - 2.0 * k);
            *s = (u, Color::rgba(0.0, 0.0, 0.0, 1.0 - 0.62 * k));
        }
        p.fill_geometry_vgrad(&g, panel.y, panel.bottom(), &st);
    }
    p.stroke_rounded(panel.inset(0.5), PANEL_R - 0.5, 1.0, Color::white(0.09));
    paint_head(p, v);

    // the cards, cut off at both ends of the panel
    let row = Rect::new(0.0, HEAD - 6.0, v.w, CARD_H + 12.0);
    p.push_clip(row);
    if v.empty_t > 0.01 {
        let msg = if v.query.is_empty() { "Nothing copied yet" } else { "Nothing found" };
        let lift = (1.0 - ease_out(v.empty_t)) * 8.0;
        p.alpha = v.e * v.empty_t;
        p.icon(
            Icon::Clipboard,
            Rect::centered(v.w * 0.5, HEAD + CARD_H * 0.5 - 18.0 + lift, 30.0, 30.0),
            Color::white(0.28),
        );
        let st = TextStyle::new(13.0, Color::white(0.45)).medium().center();
        p.text(msg, Rect::new(0.0, HEAD + CARD_H * 0.5 + 6.0 + lift, v.w, 20.0), &st);
        p.alpha = v.e;
    }
    // cards that were taken away fade where they were
    for g in v.ghosts {
        let base = Rect::new(g.x - v.scroll, HEAD, CARD_W, CARD_H);
        if base.right() < -4.0 || base.x > v.w + 4.0 {
            continue;
        }
        let d = ease_out(g.die);
        draw_card(
            p,
            base,
            &g.row,
            v.age,
            v.e * (1.0 - d),
            1.0 - 0.1 * d,
            g.row.pinned as u8 as f32,
            g.row.fav as u8 as f32,
        );
    }
    let mut cards: Vec<Rect> = Vec::new();
    for (i, r) in v.rows.iter().enumerate() {
        let ca = v.cards.iter().find(|c| c.id == r.id);
        let x = ca.map_or(target_x(i), |c| c.x);
        let base = Rect::new(x - v.scroll, HEAD, CARD_W, CARD_H);
        if base.right() < -4.0 || base.x > v.w + 4.0 {
            continue;
        }
        let (t, hov, prs, pin, fav) = ca
            .map_or((1.0, 0.0, 0.0, r.pinned as u8 as f32, r.fav as u8 as f32), |c| (c.t, c.hov, c.prs, c.pin, c.fav));
        let a = ease_out(t.clamp(0.0, 1.0));
        if a <= 0.0 {
            continue;
        }
        cards.push(base);
        // it comes up from below, lifts a little under the pointer and sinks when it is pressed
        let h = ease_out(hov);
        let c = base.translate(0.0, (1.0 - a) * 16.0 - 3.0 * h);
        let s = (0.94 + 0.06 * a) * (1.0 + 0.025 * h) * (1.0 - 0.04 * prs);
        draw_card(p, c, r, v.age, v.e * a, s, pin, fav);
    }
    // the ring around the chosen card glides from card to card
    if v.ring.1 > 0.01 && !v.rows.is_empty() && v.sel < v.rows.len() {
        let rr = Rect::new(v.ring.0 - v.scroll, HEAD - 3.0, CARD_W, CARD_H).expand(4.0);
        p.alpha = v.e * v.ring.1;
        p.stroke_rounded(rr, CARD_R + 4.0, 2.2, Color::white(0.96));
        p.alpha = v.e;
    }
    fade_cut(p, &cards, Rect::new(0.0, HEAD, v.w, CARD_H));
    p.pop_clip();

    if let Some(m) = v.menu {
        // the panel dims a little behind the menu
        p.alpha = v.e * ease_out(m.t);
        p.fill_rounded(panel, PANEL_R, Color::black(0.45));
        p.alpha = v.e;
        paint_menu(p, m);
    }
    p.pop_local(whole);
}

/// A card with its own opacity and size.
fn draw_card(p: &mut Painter, c: Rect, r: &Row, age: u64, alpha: f32, s: f32, pin: f32, fav: f32) {
    let keep = p.alpha;
    p.alpha = alpha;
    let prev = p.push_scale(s, c.cx(), c.cy());
    paint_card(p, c, r, age, pin, fav);
    p.pop_local(prev);
    p.alpha = keep;
}

/// Dims the part of a card that is cut off at either end of the row, the same way the Wi-Fi and Bluetooth
/// cards do: only cards that run out of view fade, and the nearer a bit is to the edge the dimmer it is.
fn fade_cut(p: &mut Painter, cards: &[Rect], area: Rect) {
    let fw = 78.0_f32.min(area.w * 0.3);
    let black = Color::rgba(0.0, 0.0, 0.0, 1.0);
    for c in cards {
        if c.right() > area.right() + 0.5 && c.x < area.right() {
            let z0 = area.right() - fw;
            let x0 = c.x.max(z0);
            let pts =
                [(x0, c.y - 4.0), (area.right(), c.y - 4.0), (area.right(), c.bottom() + 4.0), (x0, c.bottom() + 4.0)];
            p.fill_gradient_poly(&pts, &[(0.0, black.with_a(0.0)), (1.0, black.with_a(0.92))], z0, area.right());
        }
        if c.x < area.x - 0.5 && c.right() > area.x {
            let z1 = area.x + fw;
            let x1 = c.right().min(z1);
            let pts = [(area.x, c.y - 4.0), (x1, c.y - 4.0), (x1, c.bottom() + 4.0), (area.x, c.bottom() + 4.0)];
            p.fill_gradient_poly(&pts, &[(0.0, black.with_a(0.92)), (1.0, black.with_a(0.0))], area.x, z1);
        }
    }
}

fn paint_head(p: &mut Painter, v: &View) {
    let hr = head_rects(v.w);
    // the parts of the strip come in one after the other
    let at = |d: f32| part(v.anim, d);
    let se = ease_out(v.search_t);
    let ink = Color::white(0.74);

    // the app's mark at the left
    p.alpha = at(0.06);
    p.icon(Icon::Clipboard, hr.logo, Color::white(0.5));

    // the magnifier grows into the search box
    let a0 = at(0.14);
    p.alpha = a0;
    let (btn, field) = (hr.search, hr.field);
    let cur = Rect::new(
        lerp(btn.x, field.x, se),
        lerp(btn.y, field.y, se),
        lerp(btn.w, field.w, se),
        lerp(btn.h, field.h, se),
    );
    let hv = v.hv[0];
    if se > 0.01 {
        p.alpha = a0 * se;
        p.fill_rounded(cur, cur.h * 0.5, Color::white(0.10));
    } else if hv > 0.01 {
        p.alpha = a0 * hv;
        p.fill_rounded(btn, 8.0, Color::white(0.08));
    }
    p.alpha = a0;
    magnifier(p, lerp(btn.cx(), field.x + 16.0, se), cur.cy(), Color::white(lerp(0.74, 0.95, hv.max(se))));
    if se > 0.02 {
        p.alpha = a0 * se;
        p.push_clip(cur.inset(1.0));
        let tr = Rect::new(field.x + 32.0, field.y, field.w - 32.0 - 36.0, field.h);
        let st = TextStyle::new(12.0, Color::white(0.95));
        let tw = if v.query.is_empty() {
            p.text("Search what you copied", tr, &TextStyle::new(12.0, Color::white(0.38)));
            0.0
        } else {
            p.text(v.query, tr, &st);
            p.measure(v.query, &st).0.min(tr.w)
        };
        if v.caret_on && v.search_t > 0.5 {
            let cx = tr.x + tw + 1.0;
            p.line(cx, cur.cy() - 7.0, cx, cur.cy() + 7.0, 1.3, Color::white(0.9));
        }
        // the cross at the right end puts the search away
        let cr = hr.close;
        if hv > 0.01 {
            p.alpha = a0 * se * hv;
            p.fill_circle(cr.cx(), cr.cy(), 10.0, Color::white(0.14));
            p.alpha = a0 * se;
        }
        let cc = Color::white(lerp(0.55, 0.95, hv));
        p.line(cr.cx() - 3.5, cr.cy() - 3.5, cr.cx() + 3.5, cr.cy() + 3.5, 1.5, cc);
        p.line(cr.cx() - 3.5, cr.cy() + 3.5, cr.cx() + 3.5, cr.cy() - 3.5, 1.5, cc);
        p.pop_clip();
    }

    // the label fades out while the search box is open
    let pa = a0 * (1.0 - se);
    if pa > 0.01 {
        p.alpha = pa;
        let t = hr.pill;
        p.fill_rounded(t, 8.0, Color::white(0.13));
        clock(p, t.x + 13.0, t.cy(), Color::white(0.95));
        let st = TextStyle::new(11.5, Color::white(0.95)).medium();
        p.text("Clipboard", Rect::new(t.x + 25.0, t.y, t.w - 29.0, t.h), &st);
    }

    // the three dots
    let a1 = at(0.22);
    let mo = hr.more;
    if v.hv[1] > 0.01 {
        p.alpha = a1 * v.hv[1];
        p.fill_rounded(mo, 8.0, Color::white(0.10));
    }
    p.alpha = a1;
    for k in -1..=1 {
        p.fill_circle(mo.cx() + k as f32 * 5.5, mo.cy(), 1.7, ink);
    }
    p.alpha = v.e;
}

fn magnifier(p: &mut Painter, cx: f32, cy: f32, c: Color) {
    p.stroke_circle(cx - 1.5, cy - 1.5, 5.0, 1.4, c);
    p.line(cx + 2.2, cy + 2.2, cx + 6.0, cy + 6.0, 1.5, c);
}

fn clock(p: &mut Painter, cx: f32, cy: f32, c: Color) {
    p.stroke_circle(cx, cy, 5.4, 1.2, c);
    p.line(cx, cy, cx, cy - 3.0, 1.2, c);
    p.line(cx, cy, cx + 2.4, cy + 1.2, 1.2, c);
}

fn kind_of(r: &Row) -> (Kind, &'static str) {
    match r.code {
        1 => (Kind::Link, ""),
        2 => (Kind::Image, ""),
        3 => (Kind::Files, ""),
        _ => {
            if parse_color(&r.text).is_some() {
                (Kind::Color, "")
            } else if let Some(l) = code_lang(&r.text) {
                (Kind::Code, l)
            } else {
                (Kind::Text, "")
            }
        }
    }
}

fn kind_info(k: Kind) -> (&'static str, Color, Icon) {
    match k {
        Kind::Text => ("Text", Color::hex(0x34C759), Icon::Clipboard),
        Kind::Link => ("Link", Color::hex(0x2F7CF6), Icon::Link),
        Kind::Image => ("Image", Color::hex(0xE8573C), Icon::Image),
        Kind::Code => ("Code", Color::hex(0x2F7CF6), Icon::Edit),
        Kind::Color => ("Color", Color::hex(0xB45CF0), Icon::Grid),
        Kind::Files => ("Files", Color::hex(0x8E8E93), Icon::File),
    }
}

/// A small round dark button on a card.
fn dark_pill(p: &mut Painter, b: Rect) {
    p.fill_rounded(b, 9.5, Color::black(0.78));
    p.stroke_rounded(b.inset(0.5), 9.0, 1.0, Color::white(0.16));
}

/// A badge that pops in (with a little overshoot) when it is switched on and shrinks away when it is off.
fn badge(p: &mut Painter, b: Rect, t: f32, draw: impl FnOnce(&mut Painter, Rect)) {
    let keep = p.alpha;
    p.alpha = keep * t.clamp(0.0, 1.0);
    let prev = p.push_scale(pop(t), b.cx(), b.cy());
    dark_pill(p, b);
    draw(p, b);
    p.pop_local(prev);
    p.alpha = keep;
}

fn paint_card(p: &mut Painter, c: Rect, r: &Row, age: u64, pin_t: f32, fav_t: f32) {
    let (kind, lang) = kind_of(r);
    let swatch = if kind == Kind::Color { parse_color(&r.text) } else { None };
    let bg = match swatch {
        Some((cr, cg, cb)) => Color::rgba(cr as f32 / 255.0, cg as f32 / 255.0, cb as f32 / 255.0, 1.0),
        None => Color::hex(0x1B1B1D),
    };
    p.fill_rounded(c, CARD_R, bg);
    let foot = Rect::new(c.x, c.bottom() - 21.0, c.w, 17.0);
    let body = Rect::new(c.x + 10.0, c.y + 31.0, c.w - 20.0, c.h - 31.0 - 23.0);
    let ink = Color::white(0.55);
    match kind {
        Kind::Text => {
            p.push_clip(body);
            p.text(&r.text, body, &TextStyle::new(11.0, Color::white(0.94)).wrap().top());
            p.pop_clip();
            let st = TextStyle::new(9.5, ink).center();
            p.text(&count(r.chars, "character", "characters"), foot, &st);
        }
        Kind::Link => {
            let (cx, cy) = (c.cx(), c.y + 76.0);
            p.fill_circle(cx, cy, 14.0, Color::hex(0x5B5BF0));
            p.icon(Icon::Globe, Rect::centered(cx, cy, 15.0, 15.0), Color::white(0.95));
            let st = TextStyle::new(9.0, ink);
            p.text(&r.summary, Rect::new(c.x + 8.0, foot.y, c.w - 16.0, foot.h), &st);
        }
        Kind::Image => {
            let img = Rect::new(c.x, c.y + 20.0, c.w, c.h - 20.0 - 22.0);
            match &r.thumb {
                Some(t) => p.image(t, img, 0.0, 1.0),
                None => p.icon(Icon::Image, Rect::centered(img.cx(), img.cy(), 30.0, 30.0), Color::white(0.3)),
            }
            let st = TextStyle::new(9.5, Color::white(0.88)).medium().center();
            p.text(&format!("{} × {}", r.dims.0, r.dims.1), foot, &st);
        }
        Kind::Code => {
            code_block(p, body, &r.text);
            let st = TextStyle::new(9.5, ink).center();
            p.text(&format!("{} · {}", lang, count(r.chars, "character", "characters")), foot, &st);
        }
        Kind::Color => {
            let (cr, cg, cb) = swatch.unwrap_or((128, 128, 128));
            let dark = dark_ink(cr, cg, cb);
            let tc = if dark { Color::black(0.78) } else { Color::white(0.95) };
            let hex = format!("#{:02X}{:02X}{:02X}", cr, cg, cb);
            p.text(&hex, Rect::new(c.x, c.cy() - 16.0, c.w, 30.0), &TextStyle::new(17.0, tc).semibold().center());
            let st = TextStyle::new(9.5, tc.with_a(0.62)).center();
            p.text(&format!("RGB {cr}, {cg}, {cb}"), foot, &st);
        }
        Kind::Files => {
            p.icon(Icon::File, Rect::centered(c.cx(), c.y + 58.0, 30.0, 30.0), Color::white(0.62));
            let names = Rect::new(c.x + 10.0, c.y + 80.0, c.w - 20.0, 50.0);
            p.push_clip(names);
            p.text(&r.text, names, &TextStyle::new(10.0, Color::white(0.9)).wrap().top().center());
            p.pop_clip();
            p.text(&count(r.chars, "file", "files"), foot, &TextStyle::new(9.5, ink).center());
        }
    }

    // the label at the top left and the buttons at the top right
    let dots = more_button(c);
    dark_pill(p, dots);
    for k in -1..=1 {
        p.fill_circle(dots.cx() + k as f32 * 4.6, dots.cy(), 1.5, Color::white(0.92));
    }
    let mut right = dots.x - 4.0;
    if fav_t > 0.02 {
        let b = Rect::new(right - 22.0, c.y + 5.0, 22.0, 19.0);
        badge(p, b, fav_t, |p, b| star(p, b.cx(), b.cy(), Color::hex(0xF5B72B)));
        right = b.x - 4.0;
    }
    if pin_t > 0.02 {
        let b = Rect::new(right - 22.0, c.y + 5.0, 22.0, 19.0);
        badge(p, b, pin_t, |p, b| pin(p, b.cx(), b.cy(), Color::hex(0xE5483D)));
        right = b.x - 4.0;
    }
    let (label, tint, icon) = kind_info(kind);
    let when = ago(r.age_secs + age);
    let lst = TextStyle::new(9.5, Color::black(0.86)).semibold();
    let wst = TextStyle::new(9.5, Color::black(0.5));
    let lw = p.measure(label, &lst).0;
    let ww = p.measure(&when, &wst).0;
    let full = 5.0 + 12.0 + 5.0 + lw + 5.0 + ww + 7.0;
    let chip = Rect::new(c.x + 5.0, c.y + 5.0, full.min((right - (c.x + 5.0)).max(20.0)), 19.0);
    let fill = if kind == Kind::Code { Color::hex(0xF5A23A) } else { Color::white(0.93) };
    p.fill_rounded(chip, 9.5, fill);
    let sq = Rect::new(chip.x + 5.0, chip.y + 3.5, 12.0, 12.0);
    p.fill_rounded(sq, 3.4, tint);
    p.icon(icon, sq.inset(2.2), Color::white(0.97));
    p.push_clip(chip);
    p.text(label, Rect::new(sq.right() + 5.0, chip.y, lw + 4.0, chip.h), &lst);
    p.text(&when, Rect::new(sq.right() + 5.0 + lw + 5.0, chip.y, ww + 4.0, chip.h), &wst);
    p.pop_clip();
}

/// The first lines of some code, coloured (keywords, text in quotes, numbers, comments, types).
fn code_block(p: &mut Painter, body: Rect, text: &str) {
    let st = TextStyle::new(9.5, Color::white(0.9)).mono();
    let cw = p.measure("M", &st).0.max(3.0);
    let lh = 12.5;
    let max_lines = (body.h / lh).floor() as usize;
    let max_chars = (body.w / cw).floor() as usize;
    let pal = [
        Color::white(0.9),
        Color::hex(0xFC5FA3),
        Color::hex(0xFC6A5D),
        Color::hex(0xD9C97C),
        Color::hex(0x7F8C98),
        Color::hex(0x5DD8FF),
    ];
    p.push_clip(body);
    for (n, line) in text.lines().take(max_lines).enumerate() {
        let line: String = line.trim_end().chars().take(max_chars).collect();
        let y = body.y + n as f32 * lh;
        let mut x = body.x;
        for (run, k) in code_runs(&line) {
            let w = run.chars().count() as f32 * cw;
            p.text(&run, Rect::new(x, y, w + 4.0, lh), &st.color(pal[(k as usize).min(5)]));
            x += w;
        }
    }
    p.pop_clip();
}

fn star(p: &mut Painter, cx: f32, cy: f32, c: Color) {
    let g = p.path(|b| {
        for k in 0..10 {
            let a = -std::f32::consts::FRAC_PI_2 + k as f32 * std::f32::consts::PI / 5.0;
            let r = if k % 2 == 0 { 5.4 } else { 2.3 };
            let (x, y) = (cx + r * a.cos(), cy + r * a.sin());
            if k == 0 {
                b.move_to(x, y);
            } else {
                b.line_to(x, y);
            }
        }
        b.close();
    });
    if let Some(g) = g {
        p.fill_geometry(&g, c);
    }
}

fn pin(p: &mut Painter, cx: f32, cy: f32, c: Color) {
    p.fill_circle(cx, cy - 2.2, 3.2, c);
    p.line(cx - 3.6, cy + 0.6, cx + 3.6, cy + 0.6, 1.3, c);
    p.line(cx, cy + 0.6, cx, cy + 5.4, 1.3, c);
}

/// A black menu: it grows from its top edge, its rows come in one after the other, and the highlight glides.
fn paint_menu(p: &mut Painter, m: &Menu) {
    let a = ease_out(m.t);
    let keep = p.alpha;
    let prev = p.push_scale(0.9 + 0.1 * a, m.rect.cx(), m.rect.y);
    p.alpha = keep * a;
    p.shadow(m.rect, 10.0, 0.6);
    p.fill_rounded(m.rect, 10.0, Color::hex(0x000000));
    p.stroke_rounded(m.rect.inset(0.5), 9.5, 1.0, Color::white(0.16));
    if m.hot_a > 0.01 {
        p.alpha = keep * a * m.hot_a;
        p.fill_rounded(Rect::new(m.rect.x + 5.0, m.hot_y, m.rect.w - 10.0, MENU_ROW), 6.0, Color::white(0.14));
    }
    for (i, (label, act)) in m.items.iter().enumerate() {
        let ia = part(m.t, 0.05 * i as f32);
        p.alpha = keep * a * ia;
        let y = m.row_y(i) + (1.0 - ia) * 4.0;
        let danger = matches!(act, Act::Delete | Act::ClearAll);
        let col = if m.hot == Some(i) {
            Color::white(1.0)
        } else if danger {
            Color::hex(0xFF6B62)
        } else {
            Color::white(0.92)
        };
        p.text(label, Rect::new(m.rect.x + 14.0, y, m.rect.w - 24.0, MENU_ROW), &TextStyle::new(11.5, col));
    }
    p.alpha = keep;
    p.pop_local(prev);
}

fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(clipbar_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            CLASS,
            w!("Dynamic Notch Clipboard"),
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
        let _ = DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_USE_HOSTBACKDROPBRUSH,
            &on as *const _ as _,
            4,
        );
        let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &none as *const _ as _, 4);
        Ok(hwnd)
    }
}

extern "system" fn clipbar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(|| crate::window::with_app(|a| a.clipbar_message(msg, wp, lp)).flatten());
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

/// Press Ctrl+V a moment from now, when the window that had the focus before has it back.
fn paste_soon() {
    let _ = std::thread::Builder::new().name("clipbar-paste".into()).spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(260));
        let v = VIRTUAL_KEY(0x56);
        let keys = [key_input(VK_CONTROL, false), key_input(v, false), key_input(v, true), key_input(VK_CONTROL, true)];
        unsafe {
            SendInput(&keys, size_of::<INPUT>() as i32);
        }
    });
}
