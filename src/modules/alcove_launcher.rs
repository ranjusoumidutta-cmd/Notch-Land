//! The Alcove launcher: the quick launcher, drawn inside the notch.
//!
//! It is a hidden page of the notch. It has no tab and cannot be scrolled to: only the launcher hotkeys
//! open it (the launcher, clipboard, Ask AI, Run and window-switcher hotkeys), and only while the Alcove look
//! is on and `[launcher] alcove` is true. Otherwise the hotkeys open Tuna's launcher as before.
//!
//! It uses the helpers of `launcher.rs` (the calculator, conversions, link and fuzzy matching, the Run box
//! history, quitting programs) through the `bridge_*` functions there, so both launchers find the same things
//! the same way. Modes (Tab cycles them; ">" starts Run, "?" Ask AI, ":" Emoji): Search (apps, files, sums, conversions, links, the
//! web, computer commands), Clipboard, Ask AI (hands the question to the Gemini page), Quit apps, Run, and the
//! window switcher.
//!
//! Cost: nothing is built until the first hotkey press. The app and file lists are looked for in the
//! background then, and handed back 30 seconds after the launcher closes. Frames only come while something
//! moves (opening, the selection gliding, rows sliding in).

use std::any::Any;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_MENU};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use super::widgets::TextField;
use super::{Cx, Effects, Key, Module, ModuleId, SystemEvent};
use crate::anim::{ease_out, smoothstep};
use crate::bus::Bus;
use crate::gfx::{Icon, ImageData, TextStyle};
use crate::sys::{self, clip};
use crate::ui::{gkey, Ui};
use crate::util::{palette, Color, Rect, SendHwnd};

pub const ID: ModuleId = "alcove-launcher";

/// One row of a list.
const ROW: f32 = 46.0;
/// Rows that show at once.
const VIS: usize = 5;
/// One line of the Ctrl+K menu.
const MENU_ROW: f32 = 34.0;
/// The line with the icon and the text field.
const HEAD: f32 = 46.0;
/// The line of mode chips.
const CHIPS: f32 = 20.0;
const GAP: f32 = 8.0;
/// The foot of the results card, and the space around its rows.
const FOOT_H: f32 = 34.0;
/// The space between the search bar and the floating results window.
const FLOAT_GAP: f32 = 14.0;

static FLOATING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True while the normal launcher (not the window switcher) is on show: the notch shape then only wraps the bar.
pub fn floating() -> bool {
    FLOATING.load(std::sync::atomic::Ordering::Relaxed)
}
const CARD_PAD: f32 = 10.0;
/// A window card of the switcher.
const CARD_W: f32 = 150.0;
const CARD_H: f32 = 104.0;
const CARD_GAP: f32 = 10.0;
/// The switcher's icon row: an icon, the space between, and the height of the page.
const SW_ICON: f32 = 64.0;
const SW_GAP: f32 = 18.0;
const SW_H: f32 = 92.0;
/// Matches kept for a search.
const KEEP: usize = 30;
/// Commands the Run box remembers.
const RUN_KEEP: usize = 20;
/// How long the lists are kept after the launcher closed.
const FREE_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Search,
    Clip,
    Ai,
    Kill,
    Emoji,
    Run,
    Windows,
}

const MODES: [Mode; 6] = [Mode::Search, Mode::Ai, Mode::Kill, Mode::Emoji, Mode::Run, Mode::Windows];

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Mode::Search => "Search",
            Mode::Clip => "Clipboard",
            Mode::Ai => "Ask AI",
            Mode::Kill => "Quit apps",
            Mode::Emoji => "Emoji",
            Mode::Run => "Run",
            Mode::Windows => "Windows",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Mode::Search => Icon::Grid,
            Mode::Clip => Icon::Clipboard,
            Mode::Ai => Icon::Sparkle,
            Mode::Kill => Icon::Cpu,
            Mode::Emoji => Icon::Chat,
            Mode::Run => Icon::Keyboard,
            Mode::Windows => Icon::Image,
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Mode::Search => "Search apps, files, sums or the web",
            Mode::Clip => "Search what you copied",
            Mode::Ai => "Ask Gemini anything",
            Mode::Kill => "Pick an app to quit",
            Mode::Emoji => "Search emoji",
            Mode::Run => "Type a command to run",
            Mode::Windows => "Switch to a window",
        }
    }

    fn next(self) -> Mode {
        let i = MODES.iter().position(|m| *m == self).unwrap_or(0);
        MODES[(i + 1) % MODES.len()]
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum K {
    App,
    Folder,
    File,
    Calc,
    Url,
    Web,
    System,
    Clip,
    Prog,
    Cmd,
    Emoji,
    Ask,
}

/// A thing that can be chosen.
#[derive(Clone)]
struct Hit {
    kind: K,
    name: String,
    detail: String,
    /// What gets opened (and the key of its icon).
    path: String,
    /// Place in the system table (System), kind of item (Clip).
    idx: usize,
    /// The clipboard item, or 1 when a system command asks twice.
    id: u64,
    thumb: Option<ImageData>,
}

impl Hit {
    fn new(kind: K, name: String, detail: String, path: String) -> Self {
        Self { kind, name, detail, path, idx: 0, id: 0, thumb: None }
    }
}

/// From the background threads.
enum Msg {
    Apps(Vec<(String, String)>),
    Files(Vec<(String, bool)>),
}

/// A picture file: its thumbnail is shown instead of the word PNG.
fn is_image(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, e)| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "jfif" | "gif" | "bmp" | "webp" | "ico" | "tif" | "tiff" | "heic" | "avif"
        )
    })
}

impl Icons {
    fn thumb(&mut self, path: &str) -> Option<ImageData> {
        if let Some(v) = self.thumbs.get(path) {
            return v.clone();
        }
        if self.tbudget == 0 {
            self.starved = true;
            return None;
        }
        self.tbudget -= 1;
        let img = crate::sys::dragdrop::thumbnail(path, 128);
        if self.thumbs.len() > 120 {
            self.thumbs.clear();
        }
        self.thumbs.insert(path.to_string(), img.clone());
        img
    }

    fn folder_level(&mut self, path: &str) -> u8 {
        if let Some(v) = self.counts.get(path) {
            return *v;
        }
        if self.budget == 0 {
            self.starved = true;
            return 0;
        }
        self.budget -= 1;
        let n = std::fs::read_dir(path).map(|d| d.take(10).count()).unwrap_or(0);
        let level = match n {
            0 => 0,
            1..=9 => 1,
            _ => 2,
        };
        if self.counts.len() > 400 {
            self.counts.clear();
        }
        self.counts.insert(path.to_string(), level);
        level
    }
}

/// The shell icons shown so far. At most three new ones are loaded per frame so a long list never stalls.
struct Icons {
    map: HashMap<String, Option<ImageData>>,
    /// Picture thumbnails of image files, and how full each folder is (0 empty, 1 a few, 2 many).
    thumbs: HashMap<String, Option<ImageData>>,
    counts: HashMap<String, u8>,
    budget: u8,
    /// Thumbnails made this frame (one at most, they take longer).
    tbudget: u8,
    starved: bool,
}

impl Icons {
    fn get(&mut self, path: &str, name: &str) -> Option<ImageData> {
        if path.is_empty() {
            return None;
        }
        if let Some(v) = self.map.get(path) {
            return v.clone();
        }
        if self.budget == 0 {
            self.starved = true;
            return None;
        }
        self.budget -= 1;
        let img = crate::dock::icon_for_path(path, name);
        if self.map.len() > 200 {
            self.map.clear();
        }
        self.map.insert(path.to_string(), img.clone());
        img
    }
}

pub struct AlcoveLauncher {
    input: TextField,
    mode: Mode,
    /// Shown right now (from the hotkey until the notch closes).
    open: bool,
    hits: Vec<Hit>,
    sel: usize,
    /// First row of the list that shows.
    top: usize,
    apps: Vec<(String, String)>,
    files: Vec<(String, bool)>,
    apps_started: bool,
    files_started: bool,
    /// What was opened before (this run): the apps used most come first.
    usage: HashMap<String, u32>,
    icons: Icons,
    /// The open windows (the switcher and the quit list).
    wins: Vec<crate::switcher::Win>,
    wsel: usize,
    run_hist: Vec<String>,
    /// A system command that waits for its second Enter (its place in the table).
    armed: Option<usize>,
    notice: Option<(String, Instant, bool)>,
    t_list: Instant,
    t_open: Instant,
    t_mv: Instant,
    mvt: f32,
    res_on: bool,
    t_res: Instant,
    t_mode: Instant,
    closed_at: Option<Instant>,
    /// The window that had the focus before the hotkey, and whether it gets it back on closing.
    prev_fg: isize,
    restore_focus: bool,
    /// The switcher was opened with Alt held: letting go of Alt chooses.
    alt_open: bool,
    /// Wheel / swipe travel not yet turned into a step of the switcher.
    wacc: f32,
    hwnd: SendHwnd,
    search_url: String,
    files_on: bool,
    folders: Vec<String>,
    /// The Ctrl+K menu of what can be done with the chosen row, and the line chosen in it.
    menu: bool,
    msel: usize,
    t_menu: Instant,
    /// "Open with", "Move to" or "Copy to" waits for the app or folder to be chosen.
    pending: Option<(Act, Hit)>,
    /// An app that waits for its second "Uninstall".
    armed_path: Option<String>,
    /// Quick Look: the picture of the chosen file (Space), and whether it is showing.
    preview: Option<(String, Option<ImageData>)>,
    pv_open: bool,
    /// The choice was moved with the arrow keys (so Space may open the preview instead of typing a space).
    nav: bool,
    /// How far open the actions menu is, 0..1 (set while drawing).
    mv: f32,
}

impl AlcoveLauncher {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            input: TextField::new(300).flat(),
            mode: Mode::Search,
            open: false,
            hits: Vec::new(),
            sel: 0,
            top: 0,
            apps: Vec::new(),
            files: Vec::new(),
            apps_started: false,
            files_started: false,
            usage: HashMap::new(),
            icons: Icons {
                map: HashMap::new(),
                thumbs: HashMap::new(),
                counts: HashMap::new(),
                budget: 3,
                tbudget: 1,
                starved: false,
            },
            wins: Vec::new(),
            wsel: 0,
            run_hist: Vec::new(),
            armed: None,
            notice: None,
            t_list: now,
            t_open: now,
            t_mv: now,
            mvt: 0.0,
            res_on: false,
            t_res: now,
            t_mode: now,
            closed_at: None,
            prev_fg: 0,
            restore_focus: true,
            alt_open: false,
            wacc: 0.0,
            hwnd: SendHwnd(0),
            search_url: "https://www.google.com/search?q=".to_string(),
            files_on: true,
            folders: Vec::new(),
            menu: false,
            msel: 0,
            t_menu: now,
            pending: None,
            armed_path: None,
            preview: None,
            pv_open: false,
            nav: false,
            mv: 0.0,
        }
    }

    fn holds_memory(&self) -> bool {
        self.apps_started || self.files_started || !self.icons.map.is_empty()
    }

    /// Hand the lists back (the launcher has been closed for a while).
    fn free(&mut self) {
        self.apps = Vec::new();
        self.files = Vec::new();
        self.apps_started = false;
        self.files_started = false;
        self.icons.map = HashMap::new();
        self.wins = Vec::new();
        self.closed_at = None;
    }

    /// The apps (and files) are looked for in the background the first time they are needed.
    fn ensure_index(&mut self, bus: &Bus) {
        if !self.apps_started {
            self.apps_started = true;
            let bus = bus.clone();
            let _ = std::thread::Builder::new().name("alcove-launcher-apps".into()).spawn(move || {
                let list = crate::launcher::bridge_apps();
                bus.to_module(ID, Msg::Apps(list));
            });
        }
        if self.files_on && !self.files_started {
            self.files_started = true;
            let bus = bus.clone();
            let folders = self.folders.clone();
            let _ = std::thread::Builder::new().name("alcove-launcher-files".into()).spawn(move || {
                let list = crate::launcher::bridge_files(&folders);
                bus.to_module(ID, Msg::Files(list));
            });
        }
    }

    // -- opening, closing, modes ------------------------------------------------------------------------

    /// A launcher hotkey was pressed. `what` is which one; `showing` is whether this page is on screen already.
    fn launch(&mut self, what: &str, showing: bool, cx: &mut Cx) {
        if what == "switch-end" {
            // the fingers came off the touchpad: open the window the switcher stopped on
            if showing && self.open && self.mode == Mode::Windows {
                self.commit_window(cx.fx);
                cx.fx.redraw = true;
            }
            return;
        }
        let (mode, back) = match what {
            "clip" => (Mode::Clip, false),
            "ai" => (Mode::Ai, false),
            "run" => (Mode::Run, false),
            "switch" => (Mode::Windows, false),
            "switch-back" => (Mode::Windows, true),
            _ => (Mode::Search, false),
        };
        if showing && self.open && self.mode == mode {
            if mode == Mode::Windows {
                // the switcher key again: on to the next window
                self.step(if back { -1 } else { 1 });
                cx.fx.redraw = true;
            } else {
                // the same hotkey again puts it away
                cx.fx.collapse = true;
            }
            return;
        }
        if !showing || !self.open {
            let fg = unsafe { GetForegroundWindow() };
            let fg = fg.0 as isize;
            self.prev_fg = if fg == self.hwnd.0 { 0 } else { fg };
            self.restore_focus = true;
        }
        self.open = true;
        self.closed_at = None;
        self.t_list = Instant::now();
        self.t_open = Instant::now();
        self.res_on = false;
        self.set_mode(mode, cx.bus);
        self.alt_open = mode == Mode::Windows && alt_down();
        if mode == Mode::Windows && back {
            self.step(-1);
            self.step(-1);
        }
        cx.fx.open_page = Some(ID);
        cx.fx.keyboard_focus = Some(true);
        cx.fx.redraw = true;
    }

    /// The notch closed.
    fn closed(&mut self) {
        self.pv_open = false;
        self.preview = None;
        if !self.open {
            return;
        }
        self.open = false;
        self.alt_open = false;
        // the focus goes back to what had it, unless something else was started or chosen meanwhile
        if self.restore_focus && self.prev_fg != 0 {
            let now = unsafe { GetForegroundWindow() };
            if now.0 as isize == self.hwnd.0 {
                sys::activate_window(self.prev_fg);
            }
        }
        self.prev_fg = 0;
        self.input.clear();
        self.hits = Vec::new();
        self.wins = Vec::new();
        self.armed = None;
        self.notice = None;
        self.menu = false;
        self.pending = None;
        self.armed_path = None;
        self.closed_at = Some(Instant::now());
    }

    fn set_mode(&mut self, mode: Mode, bus: &Bus) {
        self.mode = mode;
        self.t_mode = Instant::now();
        self.t_list = Instant::now();
        self.input.clear();
        self.sel = 0;
        self.top = 0;
        self.armed = None;
        self.notice = None;
        self.menu = false;
        self.pending = None;
        self.armed_path = None;
        match mode {
            Mode::Windows => {
                self.wins = crate::switcher::list();
                // the one in front is first; the choice starts on the one before it
                self.wsel = if self.wins.len() > 1 { 1 } else { 0 };
                self.wacc = 0.0;
            }
            Mode::Kill => self.wins = crate::switcher::list(),
            Mode::Run => self.run_hist = crate::launcher::bridge_run_history(),
            Mode::Search => self.ensure_index(bus),
            Mode::Clip | Mode::Ai | Mode::Emoji => {}
        }
        self.refresh();
    }

    fn step(&mut self, d: i32) {
        let n = self.wins.len() as i32;
        if n > 0 {
            self.wsel = (self.wsel as i32 + d).rem_euclid(n) as usize;
        }
    }

    fn notify(&mut self, text: &str, bad: bool) {
        self.notice = Some((text.to_string(), Instant::now(), bad));
    }

    // -- what is listed -----------------------------------------------------------------------------------

    fn refresh(&mut self) {
        self.hits.clear();
        let q = self.input.text().trim().to_string();
        match self.mode {
            Mode::Search => self.list_search(&q),
            Mode::Clip => self.list_clip(&q),
            Mode::Kill => self.list_kill(&q),
            Mode::Run => self.list_run(&q),
            Mode::Emoji => self.list_emoji(&q),
            Mode::Ai | Mode::Windows => {}
        }
        self.sel = self.sel.min(self.hits.len().saturating_sub(1));
        self.fix_top();
    }

    /// The list scrolls just enough to keep the choice in view.
    fn fix_top(&mut self) {
        let n = self.hits.len();
        let max_top = n.saturating_sub(VIS);
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + VIS {
            self.top = self.sel + 1 - VIS;
        }
        self.top = self.top.min(max_top);
    }

    fn list_search(&mut self, q: &str) {
        if let Some((act, _)) = &self.pending {
            let act = *act;
            return self.list_targets(act, q);
        }
        if q.is_empty() {
            // nothing typed: the apps used most
            let mut order: Vec<usize> = (0..self.apps.len()).collect();
            order.sort_by_key(|&i| (std::cmp::Reverse(self.usage.get(&self.apps[i].1).copied().unwrap_or(0)), i));
            for i in order.into_iter().take(KEEP) {
                let (name, path) = &self.apps[i];
                self.hits.push(Hit::new(K::App, name.clone(), app_detail(path), path.clone()));
            }
            return;
        }
        if let Some((result, detail)) = crate::launcher::bridge_answer(q) {
            self.hits.push(Hit::new(K::Calc, result, detail, String::new()));
        } else if let Some(u) = crate::launcher::bridge_url(q) {
            self.hits.push(Hit::new(K::Url, u.clone(), "Open in the browser".into(), u));
        }
        // "restart", "shut down", "lock" ...
        for (i, name, twice) in crate::launcher::bridge_system(q) {
            let mut h = Hit::new(K::System, name, "System".into(), format!("sys:{i}"));
            h.idx = i;
            h.id = u64::from(twice);
            self.hits.push(h);
        }
        let ql = q.to_ascii_lowercase();
        let qb = &ql.as_bytes()[..ql.len().min(40)];
        let na = self.apps.len();
        let mut pos: Vec<usize> = Vec::new();
        let mut best: Vec<(i32, usize)> = Vec::with_capacity(KEEP + 1);
        for k in 0..na + self.files.len() {
            let (name, path, kind) = if k < na {
                (self.apps[k].0.as_str(), self.apps[k].1.as_str(), K::App)
            } else {
                let f = &self.files[k - na];
                (file_name(&f.0), f.0.as_str(), if f.1 { K::Folder } else { K::File })
            };
            let Some(s) = crate::launcher::bridge_match(name, qb, k < na || qb.len() >= 3, &mut pos) else {
                continue;
            };
            let mut s = s - name.len().min(80) as i32;
            s += match kind {
                K::App => 800,
                K::Folder => 100,
                _ => 0,
            };
            if let Some(&n) = self.usage.get(path) {
                s += n.min(20) as i32 * 12;
            }
            if best.len() < KEEP || s > best[best.len() - 1].0 {
                let at = best.partition_point(|b| b.0 >= s);
                best.insert(at, (s, k));
                best.truncate(KEEP);
            }
        }
        for &(_, k) in &best {
            if k < na {
                let (name, path) = &self.apps[k];
                self.hits.push(Hit::new(K::App, name.clone(), app_detail(path), path.clone()));
            } else {
                let (path, dir) = &self.files[k - na];
                let kind = if *dir { K::Folder } else { K::File };
                self.hits.push(Hit::new(
                    kind,
                    file_name(path).to_string(),
                    (if *dir { "Folder" } else { "File" }).to_string(),
                    path.clone(),
                ));
            }
        }
        // always there at the end: send what was typed to the web, the file search or Gemini
        let enc = crate::launcher::bridge_enc(q);
        let qm = crate::launcher::bridge_mid(q, 40);
        self.hits.push(Hit::new(
            K::Web,
            format!("Send \u{201C}{qm}\u{201D} to Google"),
            "Web Search".into(),
            format!("{}{}", self.search_url, enc),
        ));
        let mut f = Hit::new(
            K::Web,
            format!("Send \u{201C}{qm}\u{201D} to Search files"),
            "Command".into(),
            format!("search-ms:query={enc}"),
        );
        f.idx = 1;
        self.hits.push(f);
        self.hits.push(Hit::new(
            K::Ask,
            format!("Send \u{201C}{qm}\u{201D} to Ask AI"),
            "Command".into(),
            q.to_string(),
        ));
    }

    fn list_clip(&mut self, q: &str) {
        for r in crate::cliphist::rows(q).into_iter().take(60) {
            let mut h = Hit::new(K::Clip, r.summary, age_text(r.age_secs), String::new());
            h.id = r.id;
            h.idx = r.code as usize;
            h.thumb = r.thumb;
            self.hits.push(h);
        }
    }

    fn list_kill(&mut self, q: &str) {
        let ql = q.to_lowercase();
        let mut seen: Vec<String> = Vec::new();
        for w in &self.wins {
            let key = w.exe.to_lowercase();
            if w.exe.is_empty() || seen.contains(&key) {
                continue;
            }
            let app = w.app();
            if !ql.is_empty() && !app.to_lowercase().contains(&ql) && !w.title.to_lowercase().contains(&ql) {
                continue;
            }
            seen.push(key);
            self.hits.push(Hit::new(K::Prog, app, w.title.clone(), w.exe.clone()));
        }
    }

    fn list_emoji(&mut self, q: &str) {
        for (glyph, name) in crate::launcher::bridge_emoji(q) {
            let mut title = name.clone();
            if let Some(c) = title.get_mut(0..1) {
                c.make_ascii_uppercase();
            }
            self.hits.push(Hit::new(K::Emoji, title, "Emoji".into(), glyph));
        }
    }

    fn list_run(&mut self, q: &str) {
        let ql = q.to_lowercase();
        for c in self.run_hist.iter().filter(|c| ql.is_empty() || c.to_lowercase().contains(&ql)) {
            self.hits.push(Hit::new(K::Cmd, c.clone(), "Recent command".into(), c.clone()));
        }
    }

    // -- choosing -------------------------------------------------------------------------------------------

    fn move_sel(&mut self, d: i32) {
        let n = self.hits.len();
        if n == 0 {
            return;
        }
        self.sel = (self.sel as i32 + d).clamp(0, n as i32 - 1) as usize;
        self.armed = None;
        self.fix_top();
    }

    fn commit_window(&mut self, fx: &mut Effects) {
        let Some(h) = self.wins.get(self.wsel).map(|w| w.hwnd) else {
            return;
        };
        self.restore_focus = false;
        sys::activate_window(h);
        fx.collapse = true;
    }

    /// Enter on the choice (`shift`: the other thing to do: copy instead of paste, force quit, show in folder).
    fn run(&mut self, shift: bool, fx: &mut Effects, bus: &Bus) {
        match self.mode {
            Mode::Windows => return self.commit_window(fx),
            Mode::Ai => return self.ask(fx, bus),
            Mode::Run => return self.run_command(fx),
            _ => {}
        }
        // choosing where an action goes: Enter finishes it
        if let Some((act, subject)) = self.pending.clone() {
            let Some(t) = self.hits.get(self.sel).cloned() else {
                return;
            };
            let code = match act {
                Act::OpenWith => 0,
                Act::MoveTo => 1,
                _ => 2,
            };
            crate::launcher::bridge_target(code, subject.path.clone(), t.path.clone());
            self.pending = None;
            self.restore_focus = false;
            fx.collapse = true;
            return;
        }
        let Some(h) = self.hits.get(self.sel).cloned() else {
            return;
        };
        let hwnd = self.hwnd.hwnd();
        match h.kind {
            K::App | K::File | K::Folder => {
                if shift && h.kind != K::App {
                    sys::shell_reveal(&h.path);
                } else {
                    sys::shell_open(&h.path);
                }
                *self.usage.entry(h.path.clone()).or_insert(0) += 1;
                self.restore_focus = false;
                fx.collapse = true;
            }
            K::Url | K::Web => {
                sys::shell_open(&h.path);
                self.restore_focus = false;
                fx.collapse = true;
            }
            K::Calc => {
                clip::set_text(hwnd, &h.name);
                fx.collapse = true;
            }
            K::System => {
                // switching the computer off asks twice
                if h.id == 1 && self.armed != Some(h.idx) {
                    self.armed = Some(h.idx);
                    return;
                }
                crate::launcher::bridge_run_system(h.idx);
                self.restore_focus = false;
                fx.collapse = true;
            }
            K::Clip => {
                if crate::cliphist::copy_back(hwnd, h.id) && !shift {
                    // the window that had the focus gets it back, then the paste follows
                    if self.prev_fg != 0 {
                        sys::activate_window(self.prev_fg);
                    }
                    self.restore_focus = false;
                    crate::launcher::bridge_paste();
                }
                fx.collapse = true;
            }
            K::Prog => {
                crate::launcher::bridge_quit(&h.path, shift);
                self.notify(if shift { "Ended" } else { "Asked to quit" }, false);
                // the list keeps its place; the program leaves it after a moment
                self.wins.retain(|w| !w.exe.eq_ignore_ascii_case(&h.path));
                self.refresh();
            }
            K::Cmd => {
                let c = h.path.clone();
                self.start_command(&c, fx);
            }
            K::Emoji => {
                clip::set_text(hwnd, &h.path);
                if !shift {
                    if self.prev_fg != 0 {
                        sys::activate_window(self.prev_fg);
                    }
                    self.restore_focus = false;
                    crate::launcher::bridge_paste();
                }
                fx.collapse = true;
            }
            K::Ask => {
                bus.to_module("gemini", super::gemini::Ask(h.path.clone()));
                fx.open_page = Some("gemini");
                fx.keyboard_focus = Some(true);
                fx.redraw = true;
            }
        }
    }

    fn run_command(&mut self, fx: &mut Effects) {
        let typed = self.input.text().trim().to_string();
        let cmd =
            if typed.is_empty() { self.hits.get(self.sel).map(|h| h.path.clone()).unwrap_or_default() } else { typed };
        if cmd.is_empty() {
            return;
        }
        self.start_command(&cmd, fx);
    }

    fn start_command(&mut self, cmd: &str, fx: &mut Effects) {
        if sys::shell_run(cmd) {
            self.run_hist.retain(|c| c != cmd);
            self.run_hist.insert(0, cmd.to_string());
            self.run_hist.truncate(RUN_KEEP);
            crate::launcher::bridge_save_run_history(&self.run_hist);
            self.restore_focus = false;
            fx.collapse = true;
        } else {
            self.notify("Windows can't find that", true);
        }
    }

    /// The question goes to the Gemini page, which answers it there.
    fn ask(&mut self, fx: &mut Effects, bus: &Bus) {
        let q = self.input.text().trim().to_string();
        if q.is_empty() {
            return;
        }
        bus.to_module("gemini", super::gemini::Ask(q));
        fx.open_page = Some("gemini");
        fx.keyboard_focus = Some(true);
        fx.redraw = true;
    }

    /// Text was typed.
    fn typed(&mut self, bus: &Bus) {
        self.nav = false;
        self.pv_open = false;
        if self.mode == Mode::Search {
            // ">" starts the Run box, "?" asks the AI
            match self.input.text().as_str() {
                ">" => return self.set_mode(Mode::Run, bus),
                "?" => return self.set_mode(Mode::Ai, bus),
                ":" => return self.set_mode(Mode::Emoji, bus),
                _ => {}
            }
        }
        self.sel = 0;
        self.top = 0;
        self.armed = None;
        self.refresh();
    }

    /// Search with nothing typed: only the bar shows.
    fn idle(&self) -> bool {
        self.mode == Mode::Search && self.input.is_empty() && self.pending.is_none()
    }

    fn can_menu(&self) -> bool {
        !self.idle()
            && self.pending.is_none()
            && !matches!(self.mode, Mode::Windows | Mode::Ai)
            && !self.hits.is_empty()
    }

    /// Height of what is above the bar (0 = nothing).
    fn list_h(&self) -> f32 {
        match self.mode {
            Mode::Ai => 0.0,
            Mode::Windows if !self.wins.is_empty() => CARD_H + 6.0,
            Mode::Windows => 90.0,
            _ if self.idle() => 0.0,
            _ if self.hits.is_empty() => 90.0,
            _ => self.hits.len().min(VIS) as f32 * ROW + 4.0,
        }
    }

    fn menu_h(&self) -> f32 {
        self.hits.get(self.sel).map_or(0.0, |h| acts(h).len() as f32 * MENU_ROW + 12.0)
    }

    /// "Open with", "Move to", "Copy to": the apps or the folders to choose from.
    fn list_targets(&mut self, act: Act, q: &str) {
        let ql = q.to_ascii_lowercase();
        let qb = &ql.as_bytes()[..ql.len().min(40)];
        let apps = act == Act::OpenWith;
        let total = if apps { self.apps.len() } else { self.files.len() };
        let mut pos: Vec<usize> = Vec::new();
        let mut best: Vec<(i32, usize)> = Vec::with_capacity(KEEP + 1);
        for k in 0..total {
            let (name, dir) =
                if apps { (self.apps[k].0.as_str(), true) } else { (file_name(&self.files[k].0), self.files[k].1) };
            if !dir {
                continue;
            }
            let s = if qb.is_empty() { Some(0) } else { crate::launcher::bridge_match(name, qb, true, &mut pos) };
            let Some(s) = s else { continue };
            let s = s - name.len().min(80) as i32;
            if best.len() < KEEP || s > best[best.len() - 1].0 {
                let at = best.partition_point(|b| b.0 >= s);
                best.insert(at, (s, k));
                best.truncate(KEEP);
            }
        }
        for &(_, k) in &best {
            if apps {
                let (name, path) = &self.apps[k];
                self.hits.push(Hit::new(K::App, name.clone(), app_detail(path), path.clone()));
            } else {
                let path = &self.files[k].0;
                self.hits.push(Hit::new(K::Folder, file_name(path).to_string(), "Folder".to_string(), path.clone()));
            }
        }
    }

    /// The line chosen in the Ctrl+K menu is done.
    fn do_menu(&mut self, fx: &mut Effects, bus: &Bus) {
        let Some(h) = self.hits.get(self.sel).cloned() else {
            self.menu = false;
            return;
        };
        let Some((act, _)) = acts(&h).get(self.msel).copied() else {
            self.menu = false;
            return;
        };
        let hwnd = self.hwnd.hwnd();
        // taking an app off the computer asks twice
        if act == Act::Uninstall && self.armed_path.as_deref() != Some(h.path.as_str()) {
            self.armed_path = Some(h.path.clone());
            self.notify("Choose it again to uninstall", true);
            return;
        }
        self.menu = false;
        match act {
            Act::Open | Act::OpenLink | Act::Search | Act::Run | Act::Paste | Act::CopyResult | Act::Ask => {
                self.run(false, fx, bus)
            }
            Act::CopyClip => self.run(true, fx, bus),
            Act::Admin => {
                crate::launcher::bridge_admin(&h.path);
                *self.usage.entry(h.path.clone()).or_insert(0) += 1;
                self.restore_focus = false;
                fx.collapse = true;
            }
            Act::Reveal => {
                sys::shell_reveal(&h.path);
                self.restore_focus = false;
                fx.collapse = true;
            }
            Act::CopyPath | Act::CopyCmd => {
                clip::set_text(hwnd, &h.path);
                self.notify("Copied", false);
            }
            Act::Quit | Act::ForceQuit => {
                if h.kind == K::Prog {
                    self.run(act == Act::ForceQuit, fx, bus);
                } else {
                    crate::launcher::bridge_quit(&h.path, act == Act::ForceQuit);
                    fx.collapse = true;
                }
            }
            Act::Restart => {
                crate::launcher::bridge_restart(&h.path);
                fx.collapse = true;
            }
            Act::Uninstall => {
                crate::launcher::bridge_uninstall(&h.path, &h.name);
                self.apps.retain(|a| a.1 != h.path);
                self.restore_focus = false;
                fx.collapse = true;
            }
            Act::OpenWith | Act::MoveTo | Act::CopyTo => {
                self.pending = Some((act, h));
                self.input.clear();
                self.sel = 0;
                self.top = 0;
                self.t_list = Instant::now();
                self.refresh();
            }
            Act::DeleteClip => {
                crate::cliphist::remove(h.id);
                self.refresh();
            }
        }
    }

    // -- drawing ----------------------------------------------------------------------------------------------

    fn draw_empty(&mut self, ui: &mut Ui, list: Rect, since: f32) {
        let (icon, msg) = match self.mode {
            Mode::Search if self.input.is_empty() && self.apps.is_empty() => {
                (Icon::Grid, "Looking for your apps\u{2026}")
            }
            Mode::Search => (Icon::Grid, "Nothing found"),
            Mode::Clip => (Icon::Clipboard, "Nothing copied yet"),
            Mode::Kill => (Icon::Cpu, "No apps to quit"),
            Mode::Emoji => (Icon::Chat, "No emoji found"),
            Mode::Run => (Icon::Keyboard, "Type a command and press Enter"),
            Mode::Ai if self.input.is_empty() => (Icon::Sparkle, "Ask a question and press Enter"),
            Mode::Ai => (Icon::Sparkle, "Press Enter to ask Gemini"),
            Mode::Windows => (Icon::Image, "No open windows"),
        };
        let a0 = ui.p.alpha;
        ui.p.alpha = a0 * ease_out((since / 0.28).clamp(0.0, 1.0));
        crate::alcove::empty(ui, list, icon, msg);
        ui.p.alpha = a0;
    }

    /// A little key: "↵", "Ctrl", "K". Returns its width.
    fn keycap(ui: &mut Ui, x: f32, cy: f32, s: &str, a: f32) -> f32 {
        let st = TextStyle::new(9.5, Color::white(0.82 * a)).medium().center();
        let w = (ui.p.measure(s, &st).0 + 8.0).max(16.0);
        let r = Rect::new(x, cy - 8.0, w, 16.0);
        ui.p.fill_rounded(r, 5.0, Color::white(0.13 * a));
        ui.p.text(s, r, &st);
        w
    }

    /// The chosen match when it is a picture file.
    fn selected_image(&self) -> Option<String> {
        let h = self.hits.get(self.sel)?;
        (h.kind == K::File && is_image(&h.path)).then(|| h.path.clone())
    }

    /// Open (or refresh) the big picture of the chosen file; anything that is not a picture closes it.
    fn show_preview(&mut self) {
        match self.selected_image() {
            Some(p) => {
                let img = crate::sys::dragdrop::thumbnail(&p, 900);
                self.preview = Some((p, img));
                self.pv_open = true;
            }
            None => self.pv_open = false,
        }
    }

    fn toggle_menu(&mut self) {
        self.menu = !self.menu && self.can_menu();
        self.msel = 0;
        self.t_menu = Instant::now();
    }

    /// One floating black orb: the backdrop of the "..." button and of the two pills under the results window.
    fn orb(ui: &mut Ui, r: Rect, hv: bool) {
        let rad = r.h * 0.5;
        ui.p.fill_rounded(r, rad, Color::rgba(0.012, 0.012, 0.016, 1.0));
        if hv {
            ui.p.fill_rounded(r, rad, Color::white(0.08));
        }
        ui.p.stroke_rounded(r.inset(0.5), rad - 0.5, 1.0, Color::white(0.11));
    }

    /// The buttons floating under the results window: the "..." orb at the left, what Enter does and the way to
    /// the menu at the right, each on its own black orb.
    fn draw_footer(&mut self, ui: &mut Ui, foot: Rect) {
        let cy = foot.cy();
        let bh = FOOT_H;
        let dots = Rect::new(foot.x, cy - bh * 0.5, bh, bh);
        let hv = ui.hovered(dots);
        if hv {
            ui.hot = true;
        }
        Self::orb(ui, dots, hv);
        for k in -1..=1 {
            ui.p.fill_circle(dots.cx() + k as f32 * 5.0, cy, 1.5, Color::white(0.8));
        }
        if ui.clicked(dots) {
            self.toggle_menu();
        }
        let Some(h) = self.hits.get(self.sel).cloned() else {
            return;
        };
        let word = if self.pending.is_some() { "Choose" } else { primary_word(&h) };
        let st = TextStyle::new(11.5, Color::white(0.9)).medium();
        let dim = TextStyle::new(11.5, Color::white(0.58)).medium();
        let (w_word, _) = ui.p.measure(word, &st);
        let (w_act, _) = ui.p.measure("Actions", &dim);
        let (w_ctrl, _) = ui.p.measure("Ctrl", &TextStyle::new(9.5, Color::white(1.0)).medium());
        let w_ctrl = (w_ctrl + 8.0).max(16.0);
        let w_a = 14.0 + w_word + 6.0 + 16.0 + 12.0;
        let w_b = 14.0 + w_act + 6.0 + w_ctrl + 3.0 + 16.0 + 12.0;
        let rb = Rect::new(foot.right() - w_b, cy - bh * 0.5, w_b, bh);
        let ra = Rect::new(rb.x - 8.0 - w_a, rb.y, w_a, bh);
        let (ha, hb) = (ui.hovered(ra), ui.hovered(rb) && self.can_menu());
        if ha || hb {
            ui.hot = true;
        }
        Self::orb(ui, ra, ha);
        Self::orb(ui, rb, hb);
        ui.p.text(word, Rect::new(ra.x + 14.0, ra.y, w_word + 8.0, bh), &st);
        Self::keycap(ui, ra.x + 14.0 + w_word + 6.0, cy, "\u{21B5}", 1.0);
        let mut x = rb.x + 14.0;
        ui.p.text("Actions", Rect::new(x, rb.y, w_act + 8.0, bh), &dim);
        x += w_act + 6.0;
        x += Self::keycap(ui, x, cy, "Ctrl", 1.0) + 3.0;
        Self::keycap(ui, x, cy, "K", 1.0);
        let (ca, cb) = (ui.clicked(ra), ui.clicked(rb));
        if cb {
            self.toggle_menu();
        } else if ca {
            if self.menu {
                self.menu = false;
            } else {
                self.run(false, ui.fx, ui.bus);
            }
        }
    }

    /// The matches, best one first at the top.
    fn draw_list(&mut self, ui: &mut Ui, list: Rect, since: f32) -> bool {
        let n = self.hits.len();
        let a0 = ui.p.alpha;
        let mut busy = false;
        // behind the open actions menu the words go soft
        let mv = self.mv;
        let soft = mv * 3.2;
        // the wheel moves the list a row at a time (up goes back towards the best match)
        if !self.menu {
            let w = ui.wheel(list);
            if w > 0.0 {
                self.top = self.top.saturating_sub(1);
            } else if w < 0.0 {
                self.top = (self.top + 1).min(n.saturating_sub(VIS));
            }
        }
        let off = ui.glide(gkey("alcl-off", 0), self.top as f32);
        let sel_y = ui.glide(gkey("alcl-sel", 0), self.sel as f32);
        let first = off.floor().max(0.0) as usize;
        let last = ((off + VIS as f32).ceil() as usize + 1).min(n);
        let slot = |i: f32| list.y + 2.0 + (i - off) * ROW;
        ui.p.push_clip(list);
        // the choice: a soft light that glides from row to row
        let pill = Rect::new(list.x, slot(sel_y), list.w, ROW - 4.0);
        ui.p.fill_rounded(pill, 14.0, Color::white(0.10));
        let mut clicked = None;
        for i in first..last {
            let rk = ease_out(((since - (i.saturating_sub(self.top)).min(8) as f32 * 0.025) / 0.24).clamp(0.0, 1.0));
            if rk < 1.0 {
                busy = true;
            }
            let row = Rect::new(list.x, slot(i as f32) - (1.0 - rk) * 8.0, list.w, ROW - 4.0);
            ui.p.alpha = a0 * rk;
            let h = &self.hits[i];
            let hover = !self.menu && ui.hovered(row);
            if hover {
                ui.hot = true;
                if i != self.sel {
                    ui.p.fill_rounded(row, 14.0, Color::white(0.05));
                }
            }
            // the picture
            let ib = Rect::new(row.x + 12.0, row.cy() - 14.0, 28.0, 28.0);
            let shell = matches!(h.kind, K::App | K::Prog);
            let img = if shell { self.icons.get(&h.path, &h.name) } else { h.thumb.clone() };
            let level = if h.kind == K::Folder { Some(self.icons.folder_level(&h.path)) } else { None };
            let pic = if h.kind == K::File && is_image(&h.path) { self.icons.thumb(&h.path) } else { None };
            ui.p.alpha = a0 * rk * (1.0 - 0.55 * mv);
            if h.kind == K::Emoji {
                ui.p.text(&h.path, ib, &TextStyle::new(21.0, Color::white(1.0)).center());
            } else if let Some(lv) = level {
                crate::gfx::folder_icon::draw(ui.p, ib.inset(-3.0), lv);
            } else if let Some(pic) = pic {
                ui.p.image(&pic, ib, 7.0, 1.0);
            } else if h.kind == K::File {
                crate::alcove::file_badge(ui, ib, &crate::alcove::badge_label(&h.path, false));
            } else {
                match img {
                    Some(img) => ui.p.image(&img, ib, 8.0, 1.0),
                    None => ui.p.icon(kind_icon(h), ib.inset(3.0), Color::white(0.92)),
                }
            }
            ui.p.alpha = a0 * rk;
            // the words
            let tx = ib.right() + 14.0;
            let tw = (row.right() - tx - 96.0).max(40.0);
            ui.p.push_clip(Rect::new(tx, row.y, tw, row.h));
            let name_r = Rect::new(tx, row.y + 4.0, tw + 100.0, 20.0);
            let name_st = TextStyle::new(13.5, palette::TEXT).medium();
            let (detail, dc) = if h.kind == K::System && self.armed == Some(h.idx) {
                ("Press Enter again to confirm".to_string(), palette::ORANGE)
            } else {
                (h.detail.clone(), palette::TEXT_FAINT)
            };
            let det_r = Rect::new(tx, row.y + 23.0, tw + 100.0, 16.0);
            if soft > 0.2 {
                ui.p.text_blurred(&h.name, name_r, &name_st, soft);
                ui.p.text_blurred(&detail, det_r, &TextStyle::new(11.0, dc), soft);
            } else {
                ui.p.text(&h.name, name_r, &name_st);
                ui.p.text(&detail, det_r, &TextStyle::new(11.0, dc));
            }
            ui.p.pop_clip();
            // what kind of thing it is
            let a = if i == self.sel { 0.6 } else { 0.34 };
            let kr = Rect::new(row.right() - 100.0, row.y, 88.0, row.h);
            let kst = TextStyle::new(11.0, Color::white(a)).medium().right();
            if soft > 0.2 {
                ui.p.text_blurred(kind_word(h), kr, &kst, soft);
            } else {
                ui.p.text(kind_word(h), kr, &kst);
            }
            if !self.menu && ui.clicked(row) {
                clicked = Some(i);
            }
        }
        ui.p.alpha = a0;
        ui.p.pop_clip();
        // a thin marker for a list that scrolls
        if n > VIS {
            let track = Rect::new(list.right() - 3.0, list.y + 2.0, 3.0, list.h - 4.0);
            let frac = VIS as f32 / n as f32;
            let th = (track.h * frac).max(14.0);
            let ty = track.y + (track.h - th) * (off / (n - VIS) as f32).clamp(0.0, 1.0);
            ui.p.fill_rounded(Rect::new(track.x, ty, track.w, th), 1.5, Color::white(0.22));
        }
        if let Some(i) = clicked {
            self.sel = i;
            self.armed = None;
            self.run(false, ui.fx, ui.bus);
        }
        busy
    }

    /// The picture of the chosen file, large over the results (Space, like Quick Look).
    fn draw_preview(&mut self, ui: &mut Ui, r: Rect) -> bool {
        let t = ui.glide(gkey("alcl-pv", 0), if self.pv_open { 1.0 } else { 0.0 });
        if t < 0.01 {
            if !self.pv_open {
                self.preview = None;
            }
            return false;
        }
        let Some((path, img)) = self.preview.clone() else {
            return false;
        };
        let a0 = ui.p.alpha;
        let area = Rect::new(r.x, r.y, r.w, r.h);
        ui.p.alpha = a0 * t;
        ui.p.fill_rounded(area, 26.0, Color::rgba(0.0, 0.0, 0.0, 0.84));
        let name = path.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or("").to_string();
        let avail = Rect::new(area.x + 24.0, area.y + 14.0, area.w - 48.0, area.h - 14.0 - 44.0);
        let sc = 0.9 + 0.1 * t;
        match img {
            Some(img) => {
                let (iw, ih) = (img.width.max(1) as f32, img.height.max(1) as f32);
                let s = (avail.w / iw).min(avail.h / ih).min(2.0) * sc;
                let (w, h) = (iw * s, ih * s);
                let pr = Rect::new(avail.cx() - w * 0.5, avail.cy() - h * 0.5, w, h);
                ui.p.fill_rounded(pr.inset(-3.0), 16.0, Color::rgba(0.0, 0.0, 0.0, 0.5));
                ui.p.image(&img, pr, 13.0, 1.0);
            }
            None => {
                ui.p.text("No preview for this one", avail, &TextStyle::new(14.0, Color::white(0.5)).medium().center());
            }
        }
        ui.p.text(
            &name,
            Rect::new(area.x + 24.0, area.bottom() - 40.0, area.w - 48.0, 24.0),
            &TextStyle::new(12.5, Color::white(0.78)).medium().center(),
        );
        ui.p.text(
            "Space to close",
            Rect::new(area.x + 24.0, area.bottom() - 22.0, area.w - 48.0, 16.0),
            &TextStyle::new(10.5, Color::white(0.32)).center(),
        );
        ui.p.alpha = a0;
        if self.pv_open && ui.clicked(area) {
            self.pv_open = false;
        }
        ui.hot = true;
        t < 0.99
    }

    /// The Ctrl+K menu: a black card above the buttons, at the right. `mv` is how far open it is (0..1). It does
    /// not move: it comes out of a blur (the words sharpen as it fades in) and goes back into one.
    fn draw_menu(&mut self, ui: &mut Ui, r: Rect, foot: Rect, mv: f32) -> bool {
        let Some(h) = self.hits.get(self.sel).cloned() else {
            return false;
        };
        let list = acts(&h);
        let t = mv.clamp(0.0, 1.0);
        let w = 244.0f32.min(r.w);
        let ch = list.len() as f32 * MENU_ROW + 12.0;
        let y = (foot.y - 8.0 - ch).max(r.y + 2.0);
        let mc = Rect::new(foot.right() - w, y, w, ch);
        let a0 = ui.p.alpha;
        ui.p.alpha = a0 * t;
        ui.p.fill_rounded(mc, 18.0, Color::rgba(0.03, 0.03, 0.036, 0.97));
        ui.p.stroke_rounded(mc.inset(0.5), 17.5, 1.0, Color::white(0.12));
        let live = self.menu && t > 0.85;
        let sel_y = ui.glide(gkey("alcl-msel", 0), self.msel as f32);
        ui.p.fill_rounded(
            Rect::new(mc.x + 6.0, mc.y + 6.0 + sel_y * MENU_ROW, mc.w - 12.0, MENU_ROW - 2.0),
            12.0,
            Color::white(0.10),
        );
        let sigma = (1.0 - t) * 7.0;
        let mut pick = None;
        for (i, (act, label)) in list.iter().enumerate() {
            let row = Rect::new(mc.x + 6.0, mc.y + 6.0 + i as f32 * MENU_ROW, mc.w - 12.0, MENU_ROW - 2.0);
            if live && ui.hovered(row) {
                ui.hot = true;
                self.msel = i;
            }
            ui.p.icon(act.icon(), Rect::new(row.x + 12.0, row.cy() - 8.0, 16.0, 16.0), Color::white(0.78));
            ui.p.text_blurred(
                label,
                Rect::new(row.x + 38.0, row.y, row.w - 46.0, row.h),
                &TextStyle::new(13.0, palette::TEXT).medium(),
                sigma,
            );
            if live && ui.clicked(row) {
                pick = Some(i);
            }
        }
        ui.p.alpha = a0;
        if let Some(i) = pick {
            self.msel = i;
            self.do_menu(ui.fx, ui.bus);
        } else if live && !ui.hovered(mc) && ui.clicked(r) {
            self.menu = false;
        }
        t < 0.99
    }

    fn draw_windows(&mut self, ui: &mut Ui, list: Rect, since: f32) -> bool {
        let n = self.wins.len();
        let a0 = ui.p.alpha;
        let mut busy = false;
        let pitch = CARD_W + CARD_GAP;
        let total = n as f32 * pitch - CARD_GAP;
        let target = if total <= list.w {
            -(list.w - total) * 0.5
        } else {
            (self.wsel as f32 * pitch - (list.w - CARD_W) * 0.5).clamp(0.0, total - list.w)
        };
        let off = ui.glide(gkey("alcl-woff", 0), target);
        let sel_x = ui.glide(gkey("alcl-wsel", 0), self.wsel as f32);
        ui.p.push_clip(list);
        let ring = Rect::new(list.x - off + sel_x * pitch, list.y, CARD_W, CARD_H);
        ui.p.fill_rounded(ring, 18.0, Color::white(0.15));
        ui.p.stroke_rounded(ring.inset(0.5), 17.5, 1.0, Color::white(0.38));
        let mut clicked = None;
        for i in 0..n {
            let x = list.x - off + i as f32 * pitch;
            if x + CARD_W < list.x - 4.0 || x > list.right() + 4.0 {
                continue;
            }
            let rk = ease_out(((since - i.min(8) as f32 * 0.03) / 0.26).clamp(0.0, 1.0));
            if rk < 1.0 {
                busy = true;
            }
            let card = Rect::new(x, list.y + (1.0 - rk) * 12.0, CARD_W, CARD_H);
            ui.p.alpha = a0 * rk;
            let w = &self.wins[i];
            if ui.hovered(card) {
                ui.hot = true;
                if i != self.wsel {
                    ui.p.fill_rounded(card, 18.0, Color::white(0.06));
                }
            }
            let ib = Rect::new(card.x + 14.0, card.y + 14.0, 36.0, 36.0);
            let app = w.app();
            match self.icons.get(&w.exe, &app) {
                Some(img) => ui.p.image(&img, ib, 8.0, 1.0),
                None => {
                    ui.p.fill_rounded(ib, 10.0, Color::white(0.10));
                    ui.p.icon(Icon::Image, ib.inset(8.0), Color::white(0.9));
                }
            }
            if w.minimized {
                ui.p.text(
                    "Minimized",
                    Rect::new(card.x + 56.0, card.y + 14.0, CARD_W - 68.0, 14.0),
                    &TextStyle::new(10.5, palette::TEXT_FAINT).right(),
                );
            }
            let title = if w.title.trim().is_empty() { app.clone() } else { w.title.clone() };
            ui.p.push_clip(Rect::new(card.x + 12.0, card.y, CARD_W - 24.0, card.h));
            ui.p.text(
                &title,
                Rect::new(card.x + 14.0, card.y + 58.0, CARD_W + 80.0, 20.0),
                &TextStyle::new(12.5, palette::TEXT).medium(),
            );
            ui.p.text(
                &app,
                Rect::new(card.x + 14.0, card.y + 78.0, CARD_W + 80.0, 16.0),
                &TextStyle::new(11.0, palette::TEXT_FAINT),
            );
            ui.p.pop_clip();
            if ui.clicked(card) {
                clicked = Some(i);
            }
        }
        ui.p.alpha = a0;
        ui.p.pop_clip();
        if let Some(i) = clicked {
            self.wsel = i;
            self.commit_window(ui.fx);
        }
        busy
    }

    /// The switcher: just a row of the open windows' icons (the dock's own pictures where one was chosen). The
    /// choice is a lit square that glides along. Tab, the arrows, the wheel or a sideways swipe move it, a click
    /// or Enter opens.
    fn draw_switcher(&mut self, ui: &mut Ui, r: Rect) {
        let n = self.wins.len();
        let a0 = ui.p.alpha;
        let since = ui.now.saturating_duration_since(self.t_list).as_secs_f32();
        let mut busy = since < 0.5;
        // the wheel and sideways swipes (up and left: before)
        if ui.hovered(r) {
            self.wacc += ui.input.hwheel - ui.wheel(r);
            while self.wacc >= 1.0 {
                self.step(1);
                self.wacc -= 1.0;
            }
            while self.wacc <= -1.0 {
                self.step(-1);
                self.wacc += 1.0;
            }
        }
        let pitch = SW_ICON + SW_GAP;
        let total = n as f32 * pitch - SW_GAP;
        let target = if total <= r.w {
            -(r.w - total) * 0.5
        } else {
            (self.wsel as f32 * pitch - (r.w - SW_ICON) * 0.5).clamp(0.0, total - r.w)
        };
        let off = ui.glide(gkey("alcl-woff", 0), target);
        let sel_x = ui.glide(gkey("alcl-wsel", 0), self.wsel as f32);
        let top = r.y + 14.0;
        ui.p.push_clip(r);
        let lit = Rect::new(r.x - off + sel_x * pitch - 7.0, top - 7.0, SW_ICON + 14.0, SW_ICON + 14.0);
        ui.p.fill_rounded(lit, 20.0, Color::white(0.15));
        ui.p.stroke_rounded(lit.inset(0.5), 19.5, 1.0, Color::white(0.36));
        let mut clicked = None;
        for i in 0..n {
            let x = r.x - off + i as f32 * pitch;
            if x + SW_ICON < r.x - 8.0 || x > r.right() + 8.0 {
                continue;
            }
            let rk = ease_out(((since - i.min(8) as f32 * 0.03) / 0.26).clamp(0.0, 1.0));
            if rk < 1.0 {
                busy = true;
            }
            let slot = Rect::new(x, top, SW_ICON, SW_ICON);
            if ui.hovered(slot) {
                ui.hot = true;
                if i != self.wsel {
                    ui.p.fill_rounded(slot.inset(-6.0), 18.0, Color::white(0.07));
                }
            }
            ui.p.alpha = a0 * rk;
            let ib = slot.center_square(SW_ICON * (0.8 + 0.2 * rk));
            let w = &self.wins[i];
            let app = w.app();
            match self.icons.get(&w.exe, &app) {
                Some(img) => ui.p.image(&img, ib, 14.0, if w.minimized { 0.55 } else { 1.0 }),
                None => {
                    ui.p.fill_rounded(ib, 14.0, Color::white(0.10));
                    ui.p.icon(Icon::Image, ib.inset(16.0), Color::white(0.9));
                }
            }
            ui.p.alpha = a0;
            if ui.clicked(slot) {
                clicked = Some(i);
            }
        }
        ui.p.pop_clip();
        if let Some(i) = clicked {
            self.wsel = i;
            self.commit_window(ui.fx);
        }
        if busy || self.icons.starved {
            ui.animate();
        }
    }
}

impl Module for AlcoveLauncher {
    fn id(&self) -> ModuleId {
        ID
    }

    fn title(&self) -> &str {
        "Alcove launcher"
    }

    fn icon(&self) -> Icon {
        Icon::Grid
    }

    fn start(&mut self, cx: &mut Cx) {
        self.hwnd = cx.hwnd;
        self.search_url = cx.cfg.launcher.search_url.clone();
        self.files_on = cx.cfg.launcher.files;
        self.folders = cx.cfg.launcher.folders.clone();
    }

    fn stop(&mut self) {
        self.free();
        self.open = false;
    }

    fn on_message(&mut self, msg: Box<dyn Any + Send>, cx: &mut Cx) {
        let Ok(m) = msg.downcast::<Msg>() else { return };
        match *m {
            Msg::Apps(list) => self.apps = list,
            Msg::Files(list) => self.files = list,
        }
        if self.open && self.mode == Mode::Search {
            self.refresh();
            cx.fx.redraw = true;
        }
    }

    fn on_system(&mut self, ev: &SystemEvent, cx: &mut Cx) {
        match ev {
            SystemEvent::Command { verb, args } if verb == "alcove-launcher" => {
                let what = args.first().map(String::as_str).unwrap_or("search");
                let showing = args.get(1).is_some_and(|s| s == "open");
                self.launch(what, showing, cx);
            }
            SystemEvent::Expanded(false) => self.closed(),
            SystemEvent::ConfigReloaded => {
                self.search_url = cx.cfg.launcher.search_url.clone();
                self.files_on = cx.cfg.launcher.files;
                self.folders = cx.cfg.launcher.folders.clone();
            }
            _ => {}
        }
    }

    fn next_tick(&self) -> Option<Instant> {
        if self.open {
            // the switcher opened with Alt held: watch for Alt being let go
            return (self.alt_open && self.mode == Mode::Windows).then(|| Instant::now() + Duration::from_millis(40));
        }
        self.closed_at.filter(|_| self.holds_memory()).map(|t| t + FREE_AFTER)
    }

    fn on_tick(&mut self, cx: &mut Cx) {
        if self.open {
            if self.alt_open && self.mode == Mode::Windows && !alt_down() {
                self.alt_open = false;
                self.commit_window(cx.fx);
                cx.fx.redraw = true;
            }
        } else if self.closed_at.is_some_and(|t| t.elapsed() >= FREE_AFTER) {
            self.free();
        }
    }

    fn has_page(&self) -> bool {
        true
    }

    fn wants_keyboard(&self) -> bool {
        true
    }

    fn page_height(&self, _width: f32) -> f32 {
        if self.mode == Mode::Windows && !self.wins.is_empty() && self.pending.is_none() {
            return SW_H;
        }
        let lh = self.list_h();
        let buttons =
            if !self.hits.is_empty() && !matches!(self.mode, Mode::Ai | Mode::Windows) { GAP + FOOT_H } else { 0.0 };
        let mut h = if lh > 0.0 { HEAD + FLOAT_GAP + lh + CARD_PAD + buttons } else { HEAD };
        if self.menu {
            h = h.max(HEAD + FLOAT_GAP + self.menu_h() + 8.0 + GAP + FOOT_H);
        }
        h
    }

    fn on_key(&mut self, key: Key, cx: &mut Cx) {
        cx.fx.redraw = true;
        if self.pv_open {
            match key {
                Key::Up | Key::Down => {
                    self.move_sel(if key == Key::Up { -1 } else { 1 });
                    self.show_preview();
                }
                // Space, Enter and anything else put the picture away
                _ => self.pv_open = false,
            }
            return;
        }
        if matches!(key, Key::Up | Key::Down) {
            self.nav = true;
        }
        if key == Key::Char(' ') && self.mode == Mode::Search && self.pending.is_none() && !self.menu {
            // Space on a picture that was chosen with the arrow keys: look at it
            if self.nav && self.selected_image().is_some() {
                self.show_preview();
                return;
            }
        }
        if key == Key::Menu {
            self.menu = !self.menu && self.can_menu();
            self.msel = 0;
            self.t_menu = Instant::now();
            return;
        }
        if self.menu {
            let n = self.hits.get(self.sel).map_or(0, |h| acts(h).len());
            match key {
                Key::Up => {
                    self.msel = self.msel.saturating_sub(1);
                    return;
                }
                Key::Down => {
                    self.msel = (self.msel + 1).min(n.saturating_sub(1));
                    return;
                }
                Key::Enter { .. } => {
                    self.do_menu(cx.fx, cx.bus);
                    return;
                }
                Key::Tab | Key::Left | Key::Right => return,
                // typing goes on: the menu just closes
                _ => self.menu = false,
            }
        }
        if self.mode == Mode::Windows {
            match key {
                Key::Tab | Key::Right | Key::Down => self.step(1),
                Key::Left | Key::Up => self.step(-1),
                Key::Home => self.wsel = 0,
                Key::End => self.wsel = self.wins.len().saturating_sub(1),
                Key::Enter { .. } => self.commit_window(cx.fx),
                _ => {}
            }
            return;
        }
        match key {
            // the best match is at the top: Down goes on to the next one, Up comes back
            Key::Up => self.move_sel(-1),
            Key::Down => self.move_sel(1),
            // the other bars (run, window switcher) are only reached by their own shortcuts
            Key::Tab => self.move_sel(1),
            // nothing typed: nothing is listed, so Enter has nothing to open
            Key::Enter { .. } if self.idle() => {}
            Key::Enter { shift } => self.run(shift, cx.fx, cx.bus),
            // nothing left to delete in another mode: back to searching
            // choosing an app or folder: Backspace on nothing goes back
            Key::Backspace if self.input.is_empty() && self.pending.is_some() => {
                self.pending = None;
                self.refresh();
            }
            Key::Backspace if self.input.is_empty() && self.mode != Mode::Search => self.set_mode(Mode::Search, cx.bus),
            k => {
                let before = self.input.text();
                self.input.key(k, cx.hwnd);
                if self.input.text() != before {
                    self.typed(cx.bus);
                }
            }
        }
    }

    fn draw_page(&mut self, ui: &mut Ui, r: Rect) {
        let switcher = self.mode == Mode::Windows && !self.wins.is_empty() && self.pending.is_none();
        FLOATING.store(!switcher, std::sync::atomic::Ordering::Relaxed);
        self.icons.budget = 3;
        self.icons.tbudget = 1;
        self.icons.starved = false;
        if self.mode == Mode::Windows && !self.wins.is_empty() && self.pending.is_none() {
            return self.draw_switcher(ui, r);
        }
        // the launcher uses nearly the whole open notch: the margins shrink to a few pixels
        let ex = (crate::alcove::LEFT - 10.0).max(0.0);
        let ex_r = (crate::alcove::RIGHT - 10.0).max(0.0);
        let r = Rect::new(r.x - ex, r.y, r.w + ex + ex_r, r.h);
        let a0 = ui.p.alpha;
        let since = ui.now.saturating_duration_since(self.t_list).as_secs_f32();
        let mode_t = ui.now.saturating_duration_since(self.t_mode).as_secs_f32();
        let open_k = 1.0f32;
        let mut busy = since < 0.6 || mode_t < 0.35 || open_k < 1.0;
        // how far open the actions menu is: it moves by the clock (about 0.13 s either way), so it is quick
        let goal = if self.menu { 1.0 } else { 0.0 };
        let dt = ui.now.saturating_duration_since(self.t_mv).as_secs_f32().min(0.05);
        self.t_mv = ui.now;
        let stepv = dt / 0.13;
        self.mvt = if self.mvt < goal { (self.mvt + stepv).min(goal) } else { (self.mvt - stepv).max(goal) };
        let mv = smoothstep(0.0, 1.0, self.mvt);
        self.mv = mv;
        busy |= self.mvt != goal;

        // the search bar on top: no backdrop, it opens out from the middle (a faint capsule shows the width
        // growing, then fades away)
        let bar = Rect::new(r.x, r.y, r.w, HEAD);
        let grow = ease_out(open_k);
        let overshoot = 0.035 * (open_k * std::f32::consts::PI).sin() * (1.0 - open_k);
        let pw = r.w * (0.26 + 0.74 * grow + overshoot).min(1.0);
        let pill = Rect::new(r.cx() - pw * 0.5, bar.y + 3.0, pw, HEAD - 6.0);
        if open_k < 1.0 {
            ui.p.fill_rounded(pill, pill.h * 0.5, Color::white(0.12 * (1.0 - grow)));
            ui.p.stroke_rounded(pill.inset(0.5), pill.h * 0.5 - 0.5, 1.0, Color::white(0.2 * (1.0 - grow)));
        }
        let shown = smoothstep(0.1, 0.7, open_k);
        let pop = smoothstep(0.0, 0.3, mode_t);
        ui.p.alpha = a0 * pop * shown;
        let (ix, iy) = (pill.x + 24.0, pill.cy());
        let sc = 0.8 + 0.2 * pop;
        match self.mode {
            Mode::Search => {
                // a magnifier
                let col = Color::white(0.7);
                ui.p.stroke_circle(ix - 1.5, iy - 1.5, 6.0 * sc, 1.8, col);
                ui.p.line(ix + 2.8 * sc, iy + 2.8 * sc, ix + 7.6 * sc, iy + 7.6 * sc, 1.9, col);
            }
            Mode::Emoji => {
                // a smiley
                let col = Color::white(0.85);
                ui.p.stroke_circle(ix, iy, 8.0 * sc, 1.7, col);
                ui.p.fill_circle(ix - 3.0 * sc, iy - 2.2 * sc, 1.3, col);
                ui.p.fill_circle(ix + 3.0 * sc, iy - 2.2 * sc, 1.3, col);
                ui.p.arc_cached(ix, iy, 4.4 * sc, 0.55, 2.05, 1.6, col);
            }
            _ => {
                let ib = Rect::new(ix - 9.0, iy - 9.0, 18.0, 18.0);
                ui.p.icon(self.mode.icon(), ib.center_square(18.0 * (0.7 + 0.3 * pop)), palette::TEXT);
            }
        }
        ui.p.alpha = a0 * shown;

        // the right end of the bar: a short message (copied, can't find ...) or the kind of the chosen match
        if self.notice.as_ref().is_some_and(|n| n.1.elapsed() >= Duration::from_millis(2500)) {
            self.notice = None;
        }
        let side_w = 120.0;
        let mut field_w = pill.w - 42.0 - 16.0;
        let notice = self.notice.clone();
        if let Some((msg, _, bad)) = notice {
            let hr = Rect::new(pill.right() - side_w - 14.0, pill.y, side_w, pill.h);
            let c = if bad { palette::RED } else { palette::TEXT_DIM };
            ui.p.text(&msg, hr, &TextStyle::new(12.0, c).medium().right());
            ui.animate_slow();
            field_w = pill.w - 42.0 - side_w - 24.0;
        } else if self.pending.is_none() && !self.input.is_empty() {
            if let Some(h) = self.hits.get(self.sel) {
                let ib = Rect::centered(pill.right() - 28.0, pill.cy(), 22.0, 22.0);
                ui.p.icon(kind_icon(h), ib, Color::white(0.82));
                field_w = pill.w - 42.0 - 52.0;
            }
        }
        let field = Rect::new(pill.x + 42.0, bar.y, field_w.max(40.0), bar.h);
        let hint = match &self.pending {
            Some((Act::OpenWith, _)) => "Open with which app?",
            Some((Act::MoveTo, _)) => "Move to which folder?",
            Some(_) => "Copy to which folder?",
            None if self.mode == Mode::Search => "Search your PC",
            None => self.mode.hint(),
        };
        self.input.draw_bare(ui, field, hint, true, 18.0);
        // what Enter would do, as a ghost after the typed words
        if self.mode == Mode::Search && self.pending.is_none() && !self.input.is_empty() {
            if let Some(h) = self.hits.get(self.sel) {
                let word = format!("\u{2014} {}", ghost_word(h));
                let tw = ui.p.measure(&self.input.text(), &TextStyle::new(18.0, palette::TEXT)).0;
                let ghost = TextStyle::new(18.0, Color::white(0.28));
                let gw = ui.p.measure(&word, &ghost).0;
                if tw + gw + 18.0 < field.w {
                    ui.p.text(&word, Rect::new(field.x + tw + 10.0, field.y, gw + 12.0, field.h), &ghost);
                }
            }
        }
        ui.p.alpha = a0;

        // the results in a window of their own, and the buttons floating under it
        let lh = self.list_h();
        if (lh > 0.0) != self.res_on {
            self.res_on = lh > 0.0;
            self.t_res = ui.now;
        }
        // the results window and the buttons use the same spring as the pages (Settings: Page spring)
        let z = crate::anim::spring_damping(ui.cfg.appearance.page_spring);
        let has = !self.hits.is_empty();
        let grow = ui.spring(gkey("alcl-res", 0), if lh > 0.0 { 1.0 } else { 0.0 }, 0.4, z);
        let fk = ui.spring(gkey("alcl-foot", 0), if lh > 0.0 && has { 1.0 } else { 0.0 }, 0.5, z);
        #[allow(unused_assignments)]
        let mut foot_r = Rect::new(r.x, bar.bottom(), r.w, 0.0);
        let mut card = Rect::new(r.x, bar.bottom(), r.w, 0.0);
        let mut foot = Rect::new(r.x, bar.bottom(), r.w, 0.0);
        if lh > 0.0 {
            let rs = ui.now.saturating_duration_since(self.t_res).as_secs_f32();
            busy |= rs < 0.6;
            card = Rect::new(r.x, bar.bottom() + FLOAT_GAP, r.w, lh + CARD_PAD);
            foot = Rect::new(r.x, card.bottom() + GAP, r.w, FOOT_H);
            // the window springs open downward out of the bar, and the buttons spring up from under it
            let g = grow.clamp(0.0, 1.0);
            let vis = Rect::new(card.x, card.y, card.w, (card.h * grow.clamp(0.0, 1.06)).max(1.0));
            foot_r = Rect::new(foot.x, foot.y - (1.0 - fk) * 18.0, foot.w, foot.h);
            let rad = 24.0f32.min(vis.h * 0.5);
            ui.p.alpha = a0 * smoothstep(0.0, 0.3, g);
            ui.p.fill_rounded(vis, rad, Color::rgba(0.03, 0.03, 0.036, 1.0));
            ui.p.stroke_rounded(vis.inset(0.5), (rad - 0.5).max(0.0), 1.0, Color::white(0.09));
            ui.p.alpha = a0 * smoothstep(0.05, 0.6, g);
            ui.p.push_clip(vis);
            let list = Rect::new(card.x + 8.0, card.y + CARD_PAD * 0.5, card.w - 16.0, lh);
            let shown = match self.mode {
                Mode::Windows if !self.wins.is_empty() => self.draw_windows(ui, list, rs),
                Mode::Ai | Mode::Windows => {
                    self.draw_empty(ui, list, rs);
                    false
                }
                _ if self.hits.is_empty() => {
                    self.draw_empty(ui, list, rs);
                    false
                }
                _ => self.draw_list(ui, list, rs),
            };
            busy |= shown;
            ui.p.pop_clip();
            if !self.hits.is_empty() && !matches!(self.mode, Mode::Ai | Mode::Windows) {
                ui.p.alpha = a0 * fk.clamp(0.0, 1.0);
                self.draw_footer(ui, foot_r);
            }
            ui.p.alpha = a0;
        }
        if mv > 0.01 {
            busy |= self.draw_menu(ui, r, foot, mv);
        }
        if lh > 0.0 {
            busy |= self.draw_preview(ui, Rect::new(card.x, bar.bottom() + FLOAT_GAP, card.w, card.h));
        }
        busy |= self.icons.starved;
        if busy {
            ui.animate();
        }
    }
}

fn alt_down() -> bool {
    let state = unsafe { GetAsyncKeyState(VK_MENU.0 as i32) };
    state as u16 & 0x8000 != 0
}

/// What the Ctrl+K menu can do with a row (the same things as Tuna's launcher).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    Open,
    Admin,
    Reveal,
    CopyPath,
    CopyResult,
    OpenLink,
    Search,
    Quit,
    Restart,
    ForceQuit,
    Paste,
    CopyClip,
    DeleteClip,
    OpenWith,
    MoveTo,
    CopyTo,
    Run,
    Uninstall,
    CopyCmd,
    Ask,
}

impl Act {
    fn label(self) -> &'static str {
        match self {
            Act::Open => "Open",
            Act::Admin => "Run as administrator",
            Act::Reveal => "Show in folder",
            Act::CopyPath => "Copy path",
            Act::CopyResult => "Copy result",
            Act::OpenLink => "Open link",
            Act::Search => "Search the web",
            Act::Quit => "Quit",
            Act::Restart => "Restart",
            Act::ForceQuit => "Force quit",
            Act::Paste => "Paste",
            Act::CopyClip => "Copy",
            Act::DeleteClip => "Remove from history",
            Act::OpenWith => "Open with\u{2026}",
            Act::MoveTo => "Move to\u{2026}",
            Act::CopyTo => "Copy to\u{2026}",
            Act::Run => "Run",
            Act::Uninstall => "Uninstall",
            Act::CopyCmd => "Copy command",
            Act::Ask => "Ask AI",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Act::Open => Icon::Send,
            Act::Admin | Act::Run => Icon::Bolt,
            Act::Reveal | Act::MoveTo => Icon::Folder,
            Act::CopyPath | Act::CopyResult | Act::CopyClip | Act::CopyTo | Act::CopyCmd => Icon::Copy,
            Act::OpenLink => Icon::Link,
            Act::Search => Icon::Globe,
            Act::Quit => Icon::Close,
            Act::Restart => Icon::Refresh,
            Act::ForceQuit => Icon::Stop,
            Act::Paste => Icon::Clipboard,
            Act::DeleteClip | Act::Uninstall => Icon::Trash,
            Act::OpenWith => Icon::Grid,
            Act::Ask => Icon::Sparkle,
        }
    }
}

fn acts(h: &Hit) -> Vec<(Act, &'static str)> {
    let list: &[Act] = match h.kind {
        K::App if h.path.starts_with("shell:") => &[Act::Open, Act::Uninstall],
        K::App => &[Act::Open, Act::Admin, Act::Reveal, Act::Quit, Act::Restart, Act::ForceQuit, Act::Uninstall],
        K::File | K::Folder => &[Act::Open, Act::Reveal, Act::CopyPath, Act::OpenWith, Act::MoveTo, Act::CopyTo],
        K::Calc => &[Act::CopyResult],
        K::Url => &[Act::OpenLink, Act::CopyPath],
        K::Web => &[Act::Search],
        K::Clip => &[Act::Paste, Act::CopyClip, Act::DeleteClip],
        K::System => &[Act::Run],
        K::Prog => &[Act::Quit, Act::ForceQuit],
        K::Cmd => &[Act::Run, Act::CopyCmd],
        K::Emoji => &[Act::Paste, Act::CopyClip],
        K::Ask => &[Act::Ask],
    };
    list.iter().map(|a| (*a, a.label())).collect()
}

fn file_name(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}

fn app_detail(path: &str) -> String {
    if path.starts_with("shell:") {
        "Store app".to_string()
    } else {
        "Application".to_string()
    }
}

fn age_text(secs: u64) -> String {
    match secs {
        0..=59 => "Just now".to_string(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

fn kind_icon(h: &Hit) -> Icon {
    match h.kind {
        K::App => Icon::Package,
        K::Folder => Icon::Folder,
        K::File => Icon::File,
        K::Calc => Icon::Bolt,
        K::Url => Icon::Globe,
        K::Web if h.idx == 1 => Icon::File,
        K::Web => Icon::Globe,
        K::System => Icon::Settings,
        K::Clip => match h.idx {
            1 => Icon::Link,
            2 => Icon::Image,
            3 => Icon::Folder,
            _ => Icon::Clipboard,
        },
        K::Prog => Icon::Cpu,
        K::Cmd => Icon::Keyboard,
        K::Emoji => Icon::Chat,
        K::Ask => Icon::Sparkle,
    }
}

/// The small word at the right of a row that is not chosen.
fn kind_word(h: &Hit) -> &'static str {
    match h.kind {
        K::App => "App",
        K::Folder => "Folder",
        K::File => "File",
        K::Calc => "Answer",
        K::Url => "Link",
        K::Web if h.idx == 1 => "Command",
        K::Web => "Web Search",
        K::System => "System",
        K::Clip => "Clipboard",
        K::Prog => "Running",
        K::Cmd => "Recent",
        K::Emoji => "Emoji",
        K::Ask => "Command",
    }
}

/// What Enter does with the chosen row (the foot of the card).
fn primary_word(h: &Hit) -> &'static str {
    match h.kind {
        K::App | K::File | K::Folder => "Open",
        K::Url => "Open Link",
        K::Web if h.idx == 1 => "Search Files",
        K::Web => "Search the Web",
        K::Ask => "Ask AI",
        K::Calc => "Copy Answer",
        K::System | K::Cmd => "Run",
        K::Clip | K::Emoji => "Paste",
        K::Prog => "Quit",
    }
}

/// The same, as the ghost after the typed words.
fn ghost_word(h: &Hit) -> &'static str {
    match h.kind {
        K::Calc => "Copy Result",
        K::Web if h.idx == 0 => "Search",
        _ => primary_word(h),
    }
}
