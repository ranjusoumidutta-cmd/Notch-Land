//! The Siri window: the conversation of the launcher's card, kept in a window of its own with the whole chat
//! history (the expand button of the card opens it). It has its own box to type in, scrolls, and goes on
//! asking the assistant with the turns before it as context. One window at a time. Every chat is saved
//! (`siri_chats.json` next to the settings): the Chats button lists them, and a click goes on with one.
//!
//! It is drawn with the app's graphics device: every message comes through `siri_handle`, which the app calls
//! with its `Gfx` (the window itself owns no device).

use std::cell::RefCell;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, ScreenToClient, ValidateRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_END, VK_ESCAPE, VK_NEXT, VK_PRIOR,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Compositor;

use crate::gfx::{Gfx, Icon, Painter, Res, TextStyle};
use crate::host::Host;
use crate::sys::clip;
use crate::util::{Color, Rect, SendHwnd};

use super::super::AiShared;

const CLASS: PCWSTR = w!("DynamicNotch.SiriChat");
const WM_AI: u32 = WM_APP + 32;
const T_BEAT: usize = 7;
/// The frames of the window growing out of the card, and how long that takes.
const T_GROW: usize = 8;
const GROW_S: f32 = 0.42;
/// The window, in dips.
const WIN_W: f32 = 560.0;
const WIN_H: f32 = 720.0;
const RADIUS: f32 = 30.0;
const HEAD: f32 = 58.0;
const FOOT: f32 = 84.0;
/// The row of file chips over the box, when there are files.
const CHIPS: f32 = 44.0;
/// The height of the pictures that go with an answer.
const PIC_H: f32 = 104.0;

/// One question and its answer.
struct Turn {
    q: String,
    a: String,
    err: bool,
    /// How many files went with the question.
    files: usize,
}

/// A question that is on its way.
struct Pending {
    shared: Arc<Mutex<AiShared>>,
    seq: u64,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Default)]
struct Hot {
    close: Option<Rect>,
    fresh: Option<Rect>,
    /// The Chats button, and in the list of chats: each row and its delete button (with the chat's place).
    chats: Option<Rect>,
    rows: Vec<(Rect, usize)>,
    dels: Vec<(Rect, usize)>,
    send: Option<Rect>,
    plus: Option<Rect>,
    chips: Vec<Rect>,
    copies: Vec<(Rect, usize)>,
    /// Back (to the conversations, or to the chat), search, and a new chat (iOS 27).
    back: Option<Rect>,
    search: Option<Rect>,
    compose: Option<Rect>,
}

struct Win {
    hwnd: HWND,
    host: Host,
    res: Res,
    scale: f32,
    w: f32,
    h: f32,
    cfg: crate::config::GeminiCfg,
    turns: Vec<Turn>,
    input: String,
    pending: Option<Pending>,
    /// Files that go with the next question, and a word about the last that failed.
    atts: Vec<super::Att>,
    note: String,
    seq: u64,
    scroll: f32,
    max_scroll: f32,
    stick: bool,
    hot: Hot,
    born: Instant,
    fast: bool,
    /// The saved chat this is (0: not saved yet), and the list of chats when it is showing.
    chat_id: u64,
    list: Option<Vec<super::SavedChat>>,
    /// Searching the conversations (what is typed filters the list).
    search: bool,
    /// Where the launcher's card was (the window grows out of it, in its own dips), and when that began.
    from: Option<Rect>,
    grow_at: Instant,
    /// The newest answer wiping in: its turn and when it began.
    reveal: Option<(usize, Instant)>,
}

thread_local! {
    static WIN: RefCell<Option<Win>> = const { RefCell::new(None) };
    /// The chat that was open last (a closed window opens again with it), and its saved chat.
    static KEPT: RefCell<(u64, Vec<(String, String)>)> = const { RefCell::new((0, Vec::new())) };
}

thread_local! {
    /// Where the launcher's card is on the screen (pixels), for the next window to grow out of.
    static GROW_FROM: std::cell::Cell<Option<[i32; 4]>> = const { std::cell::Cell::new(None) };
}

/// The next window grows out of this spot (the launcher's card: x, y, width, height, in pixels).
pub fn grow_from(r: [i32; 4]) {
    GROW_FROM.with(|g| g.set(Some(r)));
}

/// Open the window (or bring the open one forward). `convo` is the conversation of the card: the turns so far,
/// the last one included, and `chat_id` its saved chat (0: none). When it is empty the chat that was kept from
/// before comes back. `chats`: open on the list of saved chats.
pub fn open(
    gfx: &Gfx,
    comp: &Compositor,
    cfg: &crate::config::GeminiCfg,
    convo: Vec<(String, String)>,
    chat_id: u64,
    chats: bool,
    scale: f32,
) {
    let grow = GROW_FROM.with(|g| g.take());
    let existing = WIN.with(|w| {
        let Ok(mut g) = w.try_borrow_mut() else { return true };
        if let Some(win) = g.as_mut() {
            // already open: take over what the card said and bring it forward
            if !convo.is_empty() && win.pending.is_none() {
                win.turns =
                    convo.iter().map(|(q, a)| Turn { q: q.clone(), a: a.clone(), err: false, files: 0 }).collect();
                win.chat_id = if chat_id != 0 { chat_id } else { super::chat_now() };
                win.list = None;
                win.stick = true;
            }
            if chats {
                win.show_list();
            }
            unsafe {
                let _ = ShowWindow(win.hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(win.hwnd);
                let _ = SetFocus(Some(win.hwnd));
            }
            win.draw(gfx);
            return true;
        }
        false
    });
    if existing {
        return;
    }
    let (chat_id, turns): (u64, Vec<Turn>) = if convo.is_empty() {
        KEPT.with(|k| {
            let k = k.borrow();
            (
                k.0,
                k.1.iter()
                    .map(|(q, a)| Turn { q: q.clone(), a: a.clone(), err: false, files: 0 })
                    .collect::<Vec<Turn>>(),
            )
        })
    } else {
        (
            if chat_id != 0 { chat_id } else { super::chat_now() },
            convo.into_iter().map(|(q, a)| Turn { q, a, err: false, files: 0 }).collect(),
        )
    };
    let sc = scale.max(0.5);
    let (ax, ay, aw, ah) = work_area();
    let h_dips = WIN_H.min((ah as f32 / sc) * 0.92);
    let (px, py) = ((WIN_W * sc).round() as i32, (h_dips * sc).round() as i32);
    let (x, y) = (ax + (aw - px) / 2, ay + (ah - py) / 2);
    let Ok(hwnd) = create_window(x, y, px, py) else { return };
    // the card's spot in the window's own dips (the window grows out of it)
    let from = grow
        .filter(|r| r[2] > 8 && r[3] > 8)
        .map(|r| Rect::new((r[0] - x) as f32 / sc, (r[1] - y) as f32 / sc, r[2] as f32 / sc, r[3] as f32 / sc));
    let Ok(mut host) = Host::new_shared(hwnd, gfx, px.max(8), py.max(8), comp.clone()) else {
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
    host.renew_glass(false);
    let mut win = Win {
        hwnd,
        host,
        res,
        scale: sc,
        w: WIN_W,
        h: h_dips,
        cfg: cfg.clone(),
        turns,
        input: String::new(),
        pending: None,
        atts: Vec::new(),
        note: String::new(),
        seq: 0,
        scroll: 0.0,
        max_scroll: 0.0,
        stick: true,
        hot: Hot::default(),
        born: Instant::now(),
        fast: false,
        chat_id,
        list: None,
        search: false,
        from,
        grow_at: Instant::now(),
        reveal: None,
    };
    if chats {
        win.show_list();
    }
    // what the card brought along is saved right away (it may be a chat that was never saved)
    win.keep();
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        SetTimer(Some(hwnd), T_BEAT, 450, None);
        if win.from.is_some() {
            SetTimer(Some(hwnd), T_GROW, 15, None);
        }
    }
    win.draw(gfx);
    WIN.with(|w| {
        if let Ok(mut g) = w.try_borrow_mut() {
            *g = Some(win);
        }
    });
}

/// The work area of the screen the pointer is on: x, y, width, height (pixels).
fn work_area() -> (i32, i32, i32, i32) {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let r = mi.rcWork;
            return (r.left, r.top, r.right - r.left, r.bottom - r.top);
        }
        (0, 0, 1280, 720)
    }
}

fn create_window(x: i32, y: i32, w: i32, h: i32) -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(siri_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW,
            CLASS,
            w!("Siri"),
            WS_POPUP,
            x,
            y,
            w,
            h,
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
        let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &none as *const _ as _, 4);
        // Windows is told that this window shows its blur behind it (without this its glass had no blur at all), and
        // the glass's live picture leaves the window out
        let on = windows::core::BOOL(1);
        let _ = DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_USE_HOSTBACKDROPBRUSH,
            &on as *const _ as _,
            4,
        );
        crate::glasscap::hide_from_capture(hwnd);
        Ok(hwnd)
    }
}

extern "system" fn siri_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::window::with_app(|a| a.siri_message(hwnd, msg, wp, lp)).flatten()
    }));
    match r {
        Ok(Some(v)) => v,
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// A message for the Siri window (None: not ours, or nothing to do).
pub fn handle(gfx: &Gfx, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    WIN.with(|cell| {
        let mut g = cell.try_borrow_mut().ok()?;
        let win = g.as_mut()?;
        if win.hwnd != hwnd {
            return None;
        }
        let (out, close) = win.message(gfx, msg, wp, lp);
        if close {
            // the chat is kept for the next time
            let kept: Vec<(String, String)> =
                win.turns.iter().filter(|t| !t.err).map(|t| (t.q.clone(), t.a.clone())).collect();
            let id = win.chat_id;
            KEPT.with(|k| *k.borrow_mut() = (id, kept));
            *g = None;
        }
        out
    })
}

impl Win {
    fn message(&mut self, gfx: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM) -> (Option<LRESULT>, bool) {
        match msg {
            WM_ERASEBKGND => (Some(LRESULT(1)), false),
            WM_PAINT => {
                unsafe {
                    let _ = ValidateRect(Some(self.hwnd), None);
                }
                self.draw(gfx);
                (Some(LRESULT(0)), false)
            }
            WM_NCHITTEST => {
                let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
                unsafe {
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                }
                let (x, y) = (pt.x as f32 / self.scale, pt.y as f32 / self.scale);
                let on_button = [self.hot.close, self.hot.fresh, self.hot.chats, self.hot.back]
                    .iter()
                    .flatten()
                    .any(|r| r.contains(x, y));
                // the header is a handle: Windows moves the window itself
                (Some(LRESULT(if y < HEAD && !on_button { 2 } else { 1 })), false)
            }
            WM_LBUTTONUP => {
                let (x, y) = self.pt(lp);
                if S_SCREEN_BTN.with(|b| b.get()).is_some_and(|r| r.contains(x, y)) {
                    let mut wr = windows::Win32::Foundation::RECT::default();
                    unsafe {
                        let _ = GetWindowRect(self.hwnd, &mut wr);
                    }
                    super::screen_btn_press((wr.left + wr.right) / 2, (wr.top + wr.bottom) / 2);
                    self.draw(gfx);
                    return (Some(LRESULT(0)), false);
                }
                if self.hot.close.is_some_and(|r| r.contains(x, y)) {
                    return (Some(LRESULT(0)), true);
                }
                if self.hot.back.is_some_and(|r| r.contains(x, y)) {
                    super::btn_fire("s-back");
                    if self.list.is_some() {
                        self.list = None;
                        self.search = false;
                        self.input.clear();
                        self.stick = true;
                    } else {
                        self.show_list();
                    }
                    self.draw(gfx);
                    return (Some(LRESULT(0)), false);
                }
                if self.list.is_some() && self.hot.search.is_some_and(|r| r.contains(x, y)) {
                    super::btn_fire("s-search");
                    self.search = !self.search;
                    self.input.clear();
                    self.scroll = 0.0;
                    self.draw(gfx);
                    return (Some(LRESULT(0)), false);
                }
                if self.list.is_some() && self.hot.compose.is_some_and(|r| r.contains(x, y)) {
                    super::btn_fire("s-new");
                    self.fresh();
                    self.search = false;
                    self.input.clear();
                    self.draw(gfx);
                    return (Some(LRESULT(0)), false);
                }
                let in_area = y > HEAD && y < self.h - self.foot();
                if self.hot.fresh.is_some_and(|r| r.contains(x, y)) {
                    self.fresh();
                } else if self.hot.chats.is_some_and(|r| r.contains(x, y)) {
                    if self.list.is_some() {
                        self.list = None;
                        self.stick = true;
                    } else {
                        self.show_list();
                    }
                } else if let Some(&(_, i)) =
                    self.hot.dels.iter().find(|(r, _)| r.contains(x, y) && in_area).filter(|_| self.list.is_some())
                {
                    self.delete_chat(i);
                } else if let Some(&(_, i)) =
                    self.hot.rows.iter().find(|(r, _)| r.contains(x, y) && in_area).filter(|_| self.list.is_some())
                {
                    self.load_chat(i);
                } else if self.hot.send.is_some_and(|r| r.contains(x, y)) {
                    self.send();
                } else if self.hot.plus.is_some_and(|r| r.contains(x, y)) {
                    self.pick();
                } else if let Some(i) = self.hot.chips.iter().position(|r| r.contains(x, y)) {
                    if i < self.atts.len() {
                        self.atts.remove(i);
                    }
                } else if let Some(&(_, i)) =
                    self.hot.copies.iter().find(|(r, _)| r.contains(x, y) && y > HEAD && y < self.h - self.foot())
                {
                    if let Some(t) = self.turns.get(i) {
                        clip::set_text(self.hwnd, &t.a);
                    }
                }
                self.draw(gfx);
                (Some(LRESULT(0)), false)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as f32 / 120.0;
                self.scroll = (self.scroll - delta * 64.0).clamp(0.0, self.max_scroll);
                self.stick = self.scroll >= self.max_scroll - 1.0;
                self.draw(gfx);
                (Some(LRESULT(0)), false)
            }
            WM_CHAR => {
                let c = char::from_u32(wp.0 as u32).unwrap_or('\0');
                // typing over the list of conversations searches it
                if self.list.is_some() && !self.search && !c.is_control() {
                    self.search = true;
                    self.input.clear();
                    self.scroll = 0.0;
                }
                match c {
                    '\r' => self.send(),
                    '\u{8}' => {
                        // Backspace in an empty box takes the last file away
                        if self.input.pop().is_none() {
                            self.atts.pop();
                        }
                    }
                    c if !c.is_control() && self.input.chars().count() < 2000 => self.input.push(c),
                    _ => {}
                }
                self.draw(gfx);
                (Some(LRESULT(0)), false)
            }
            WM_KEYDOWN => {
                let vk = wp.0 as u16;
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                if vk == VK_ESCAPE.0 {
                    if self.search {
                        self.search = false;
                        self.input.clear();
                        self.draw(gfx);
                        return (Some(LRESULT(0)), false);
                    }
                    if self.list.is_some() {
                        self.list = None;
                        self.stick = true;
                        self.draw(gfx);
                        return (Some(LRESULT(0)), false);
                    }
                    return (Some(LRESULT(0)), true);
                }
                if ctrl && vk == b'O' as u16 {
                    self.pick();
                } else if ctrl && vk == b'V' as u16 {
                    if let Some(t) = clip::get_text(self.hwnd) {
                        let room = 2000usize.saturating_sub(self.input.chars().count());
                        self.input.extend(t.replace(['\r', '\n'], " ").chars().take(room));
                    }
                } else if vk == VK_PRIOR.0 {
                    self.scroll = (self.scroll - self.h * 0.7).max(0.0);
                    self.stick = false;
                } else if vk == VK_NEXT.0 {
                    self.scroll = (self.scroll + self.h * 0.7).min(self.max_scroll);
                    self.stick = self.scroll >= self.max_scroll - 1.0;
                } else if vk == VK_END.0 {
                    self.stick = true;
                } else {
                    return (None, false);
                }
                self.draw(gfx);
                (Some(LRESULT(0)), false)
            }
            WM_AI => {
                self.poll();
                self.draw(gfx);
                (Some(LRESULT(0)), false)
            }
            WM_TIMER if wp.0 == T_GROW => {
                if self.grow_at.elapsed().as_secs_f32() >= GROW_S {
                    self.from = None;
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_GROW);
                    }
                }
                self.draw(gfx);
                (Some(LRESULT(0)), false)
            }
            WM_TIMER if wp.0 == T_BEAT => {
                // the caret pulses; the dots turn faster while an answer is awaited
                let want_fast = self.pending.is_some() || self.animating();
                if want_fast != self.fast {
                    self.fast = want_fast;
                    unsafe {
                        SetTimer(Some(self.hwnd), T_BEAT, if want_fast { 33 } else { 450 }, None);
                    }
                }
                self.draw(gfx);
                (Some(LRESULT(0)), false)
            }
            WM_CLOSE => (Some(LRESULT(0)), true),
            _ => (None, false),
        }
    }

    /// Is something moving that needs frames: the newest answer wiping in, or its pictures on their way.
    fn animating(&self) -> bool {
        let wiping = self.reveal.is_some_and(|(_, t)| t.elapsed().as_secs_f32() < 2.6);
        // (and the round buttons turning into lenses, or doing their little animations)
        let lens_in = S_LENS_K.with(|c| c.get().0 < 1.0) && S_LENS.with(|l| !l.borrow().is_empty());
        let wiping = wiping || lens_in || super::btn_moving();
        let loading = self.turns.last().is_some_and(|t| super::pic_tags(&t.a).iter().any(|g| super::pic_loading(g)));
        wiping || loading
    }

    fn pt(&self, lp: LPARAM) -> (f32, f32) {
        let x = (lp.0 & 0xFFFF) as i16 as f32;
        let y = ((lp.0 >> 16) & 0xFFFF) as i16 as f32;
        (x / self.scale, y / self.scale)
    }

    /// How tall the bottom is: the box, and the chips over it when there are files.
    fn foot(&self) -> f32 {
        FOOT + if self.atts.is_empty() { 0.0 } else { CHIPS }
    }

    /// Choose files for the next question.
    fn pick(&mut self) {
        let files = super::pick_files(self.hwnd);
        self.note.clear();
        for f in files {
            if self.atts.len() >= 6 {
                break;
            }
            match super::Att::load(&f) {
                Ok(a) => {
                    let used: usize = self.atts.iter().map(|x| x.data.len()).sum();
                    if used + a.data.len() > super::ATT_MAX {
                        self.note = "Those files are too big together (18 MB at most).".into();
                        break;
                    }
                    self.atts.push(a);
                }
                Err(e) => self.note = e,
            }
        }
        unsafe {
            let _ = SetForegroundWindow(self.hwnd);
            let _ = SetFocus(Some(self.hwnd));
        }
    }

    /// Start a new chat: the old one stays saved (an answer on its way is dropped).
    fn fresh(&mut self) {
        if let Some(p) = self.pending.take() {
            p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.turns.clear();
        self.chat_id = 0;
        self.list = None;
        self.scroll = 0.0;
        self.stick = true;
    }

    /// Save this chat as it is now (the answered turns; nothing when there are none).
    fn keep(&mut self) {
        let turns: Vec<(String, String)> =
            self.turns.iter().filter(|t| !t.err && !t.a.is_empty()).map(|t| (t.q.clone(), t.a.clone())).collect();
        if turns.is_empty() {
            return;
        }
        if self.chat_id == 0 {
            self.chat_id = super::chat_now();
        }
        super::chat_save(self.chat_id, &turns);
    }

    /// Show the list of saved chats (read from the file now; the newest first).
    fn show_list(&mut self) {
        self.list = Some(super::chats_load());
        self.search = false;
        self.scroll = 0.0;
        self.stick = false;
    }

    /// Go on with a saved chat from the list.
    fn load_chat(&mut self, i: usize) {
        let Some(c) = self.list.as_ref().and_then(|l| l.get(i)).cloned() else { return };
        if let Some(p) = self.pending.take() {
            p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.turns = c.turns.into_iter().map(|(q, a)| Turn { q, a, err: false, files: 0 }).collect();
        self.chat_id = c.id;
        self.list = None;
        self.stick = true;
    }

    /// Delete a saved chat (the one open now is emptied with it).
    fn delete_chat(&mut self, i: usize) {
        let Some(id) = self.list.as_ref().and_then(|l| l.get(i)).map(|c| c.id) else { return };
        super::chat_delete(id);
        if let Some(l) = self.list.as_mut() {
            l.retain(|c| c.id != id);
        }
        if id == self.chat_id {
            if let Some(p) = self.pending.take() {
                p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.turns.clear();
            self.chat_id = 0;
        }
        KEPT.with(|k| {
            let mut k = k.borrow_mut();
            if k.0 == id {
                *k = (0, Vec::new());
            }
        });
    }

    /// Ask what is typed, with the turns before it as the context.
    fn send(&mut self) {
        // in the list of conversations, Enter opens the first one found
        if self.list.is_some() {
            if self.search {
                if let Some(&i) = self.shown().first() {
                    self.load_chat(i);
                    self.search = false;
                    self.input.clear();
                }
            }
            return;
        }
        let mut q = self.input.trim().to_string();
        if (q.is_empty() && self.atts.is_empty()) || self.pending.is_some() {
            return;
        }
        if q.is_empty() {
            q = "What is this? Describe it and point out anything that matters.".into();
        }
        crate::haptic::tick();
        // asking from the list goes on with the chat that was open
        self.list = None;
        if self.chat_id == 0 {
            self.chat_id = super::chat_now();
        }
        self.input.clear();
        self.note.clear();
        let atts = std::mem::take(&mut self.atts);
        let history: Vec<(String, String)> =
            self.turns.iter().filter(|t| !t.err && !t.a.is_empty()).map(|t| (t.q.clone(), t.a.clone())).collect();
        self.turns.push(Turn { q: q.clone(), a: String::new(), err: false, files: atts.len() });
        self.stick = true;
        let provs = super::ai_providers(&self.cfg);
        if provs.is_empty() {
            if let Some(t) = self.turns.last_mut() {
                t.a = super::NO_KEY.into();
                t.err = true;
            }
            return;
        }
        self.seq += 1;
        let shared = Arc::new(Mutex::new(AiShared { seq: self.seq, text: String::new(), done: false, err: None }));
        let cancel = Arc::new(AtomicBool::new(false));
        super::spawn_ai_att(
            shared.clone(),
            SendHwnd::new(self.hwnd),
            self.seq,
            cancel.clone(),
            self.cfg.clone(),
            provs,
            q,
            history,
            Vec::new(),
            false,
            atts,
        );
        self.pending = Some(Pending { shared, seq: self.seq, cancel });
        self.born = Instant::now();
    }

    /// More of the answer has come.
    fn poll(&mut self) {
        let (shared, seq) = match &self.pending {
            Some(p) => (p.shared.clone(), p.seq),
            None => return,
        };
        let (text, done, err) = {
            let Ok(sh) = shared.lock() else { return };
            if sh.seq != seq {
                return;
            }
            (sh.text.clone(), sh.done, sh.err.clone())
        };
        let mut revealed = false;
        if let Some(t) = self.turns.last_mut() {
            match err {
                Some(e) => {
                    t.a = e;
                    t.err = true;
                    self.pending = None;
                }
                None => {
                    t.a = text;
                    if done {
                        self.pending = None;
                        revealed = !t.a.is_empty();
                    }
                }
            }
        }
        if revealed {
            self.reveal = Some((self.turns.len().saturating_sub(1), Instant::now()));
        }
        if self.pending.is_none() {
            self.keep();
        }
    }

    fn draw(&mut self, gfx: &Gfx) {
        let (dc, _) = match self.host.begin_draw() {
            Ok(v) => v,
            Err(err) => {
                crate::log!("siri window: begin_draw failed: {err}");
                return;
            }
        };
        let (w, h, sc) = (self.w, self.h, self.scale);
        let t = self.born.elapsed().as_secs_f32();
        let pulse = 0.5 + 0.5 * (t * std::f32::consts::TAU / 1.1).cos();
        let waiting = self.pending.is_some();
        // iOS 27: the window grows out of the launcher's card, with a small jelly settle at the end
        let gt = match self.from {
            Some(_) => (self.grow_at.elapsed().as_secs_f32() / GROW_S).min(1.0),
            None => 1.0,
        };
        let body = match self.from {
            Some(f) if gt < 1.0 => {
                let j = 1.0 - (-5.0 * gt).exp() * (1.5 * std::f32::consts::PI * gt).cos();
                let l = |a: f32, b: f32| a + (b - a) * j;
                let (x0, y0) = (l(f.x, 0.0).max(0.0), l(f.y, 0.0).max(0.0));
                let (x1, y1) = (l(f.right(), w).min(w), l(f.bottom(), h).min(h));
                Rect::new(x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0))
            }
            _ => Rect::new(0.0, 0.0, w, h),
        };
        let body_r = 30.0 + (RADIUS - 30.0) * gt;
        // the live blur behind the glass (the launcher's glass), seen where the black fades out
        let own: u8 = if crate::glasscap::launcher_blur() > 0.0 { 4 } else { 0 };
        // the round buttons are lenses of clear glass (a very light blur of their own, bent at the edge, and white light on
        // the rim) once the window has grown
        let mut lens: Vec<(Rect, f32)> = Vec::new();
        if gt >= 0.999 {
            let listing = self.list.is_some();
            if !listing || !self.turns.is_empty() {
                lens.push((Rect::centered(34.0, 30.0, 36.0, 36.0), 18.0));
            }
            lens.push((Rect::centered(w - 34.0, 30.0, 36.0, 36.0), 18.0));
            if listing {
                lens.push((Rect::centered(44.0, h - 42.0, 48.0, 48.0), 24.0));
                lens.push((Rect::centered(w - 44.0, h - 42.0, 48.0, 48.0), 24.0));
            }
        }
        let (lens_k, _) = s_lens_step(!lens.is_empty());
        S_LENS.with(|l| {
            let mut l = l.borrow_mut();
            l.clear();
            for (r, rad) in &lens {
                l.push((r.cx(), r.cy(), *rad, lens_k));
            }
        });
        let mut styles = vec![own];
        let mut pieces = vec![(Rect::new(body.x * sc, body.y * sc, body.w * sc, body.h * sc), body_r * sc, 1.0)];
        for (r, rad) in &lens {
            pieces.push((Rect::new(r.x * sc, r.y * sc, r.w * sc, r.h * sc), rad * sc, 1.0));
            styles.push(6);
        }
        self.host.set_glass_styles(&styles);
        self.host.set_glass(&pieces);
        // the contents come in once the glass has mostly grown
        let ca = ((gt - 0.35) / 0.5).clamp(0.0, 1.0);
        let ca = ca * ca * (3.0 - 2.0 * ca);
        let mut hot = Hot::default();
        #[allow(unused_assignments)]
        let mut max_scroll = self.max_scroll;
        let mut scroll = self.scroll;
        let shown = self.shown();
        for t in self.turns.iter().rev().take(6) {
            for g in super::pic_tags(&t.a) {
                super::pic_request(&g, self.hwnd);
            }
        }
        let pics = self
            .turns
            .iter()
            .map(|t| super::pic_tags(&t.a).iter().filter_map(|g| super::pic_ready(g)).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        {
            let mut p = Painter::new(dc, gfx, &mut self.res, sc, 0.0, 0.0);
            p.smooth = true;
            p.clear();
            // dark mode: black glass, a touch lighter toward the bottom
            // (the round buttons that are lenses are cut out of the black, so their own glass shows through)
            let holes: Vec<(Rect, f32)> = S_LENS
                .with(|l| l.borrow().iter().map(|e| (Rect::centered(e.0, e.1, e.2 * 2.0, e.2 * 2.0), e.2)).collect());
            if let Some(g) = p.path(|b| {
                super::rr(b, body, body_r);
                for (hr, hrad) in &holes {
                    b.smooth_rounded_rect_ccw(*hr, *hrad);
                }
            }) {
                p.fill_geometry_vgrad(
                    &g,
                    body.y,
                    body.bottom(),
                    &super::black_fade(0.985, 0.04, super::BLACK_END, super::SIRI_FLOOR),
                );
            }
            super::lit_rim(&mut p, body, body_r, 0.7);
            edge_glow(&mut p, body, body_r, 0.4 + 0.6 * gt);
            if ca > 0.001 {
                p.alpha = ca;
                p.push_clip(body);
                let listing = self.list.is_some();
                let white = Color::white(0.96);

                if let Some(list) = &self.list {
                    // -- Conversations: a big title, the chats by day, search and a new chat at the bottom --------
                    const ROW: f32 = 74.0;
                    const SEC: f32 = 36.0;
                    const TOP: f32 = 56.0;
                    let area = Rect::new(20.0, HEAD, w - 40.0, h - HEAD);
                    let mut lay: Vec<(f32, Result<&'static str, usize>)> = Vec::with_capacity(shown.len() + 6);
                    let mut y_off = TOP;
                    let mut last_sec = "";
                    for &i in &shown {
                        let sec = section_of(list[i].at);
                        if sec != last_sec {
                            lay.push((y_off, Ok(sec)));
                            y_off += SEC;
                            last_sec = sec;
                        }
                        lay.push((y_off, Err(i)));
                        y_off += ROW;
                    }
                    // room under the last one for the floating buttons
                    let total = y_off + 84.0;
                    max_scroll = (total - area.h).max(0.0);
                    scroll = scroll.clamp(0.0, max_scroll);
                    p.push_clip(area);
                    let y0 = area.y - scroll;
                    p.text(
                        if self.search { "Search" } else { "Conversations" },
                        Rect::new(area.x + 4.0, y0 + 4.0, area.w - 8.0, 42.0),
                        &TextStyle::new(30.0, Color::white(0.97)).weight(700),
                    );
                    let title_st = TextStyle::new(15.0, Color::white(0.95)).semibold();
                    let prev_st = TextStyle::new(13.0, Color::white(0.50)).top().wrap();
                    let sec_st = TextStyle::new(13.0, Color::white(0.42)).semibold();
                    if shown.is_empty() {
                        let (big, small) = if self.search && !self.input.trim().is_empty() {
                            ("No results", "Try other words.")
                        } else {
                            ("No conversations yet", "Every chat with Siri is kept here.")
                        };
                        let cy = area.y + area.h * 0.42;
                        p.text(
                            big,
                            Rect::new(area.x, cy - 24.0, area.w, 24.0),
                            &TextStyle::new(17.0, Color::white(0.80)).semibold().center(),
                        );
                        p.text(
                            small,
                            Rect::new(area.x, cy + 2.0, area.w, 20.0),
                            &TextStyle::new(12.5, Color::white(0.42)).center(),
                        );
                    }
                    for (oy, it) in &lay {
                        let ry = y0 + oy;
                        // only what shows is drawn (a long list stays cheap)
                        if ry > area.bottom() || ry + ROW < area.y {
                            continue;
                        }
                        match it {
                            Ok(sec) => p.text(sec, Rect::new(area.x + 6.0, ry + 12.0, area.w, 20.0), &sec_st),
                            Err(i) => {
                                let c = &list[*i];
                                let r = Rect::new(area.x, ry, area.w, ROW - 6.0);
                                if c.id == self.chat_id && !self.turns.is_empty() {
                                    p.fill_rounded(r, 16.0, Color::white(0.07));
                                }
                                let tw = r.w - 58.0;
                                p.text(&c.title, Rect::new(r.x + 8.0, r.y + 6.0, tw, 21.0), &title_st);
                                let pv = c.turns.first().map(|(_, a)| preview(a)).unwrap_or_default();
                                let pr = Rect::new(r.x + 8.0, r.y + 28.0, tw, 35.0);
                                p.push_clip(pr);
                                p.text(&pv, Rect::new(pr.x, pr.y, pr.w, 60.0), &prev_st);
                                p.pop_clip();
                                let del = Rect::centered(r.right() - 22.0, r.cy(), 26.0, 26.0);
                                p.icon(Icon::Trash, del.inset(6.5), Color::white(0.30));
                                hot.dels.push((del.expand(2.0), *i));
                                hot.rows.push((r, *i));
                            }
                        }
                    }
                    p.pop_clip();
                    // the list fades out under the buttons
                    let fade = Rect::new(body.x, h - 104.0, body.w, 104.0);
                    if let Some(g) = p.path(|b| {
                        super::rr(b, fade, 0.0);
                        for (hr, hrad) in holes.iter().filter(|(hr, _)| hr.cy() > fade.y) {
                            b.smooth_rounded_rect_ccw(*hr, *hrad);
                        }
                    }) {
                        p.fill_geometry_vgrad(
                            &g,
                            fade.y,
                            fade.bottom(),
                            &[(0.0, Color::rgba(0.0, 0.0, 0.0, 0.0)), (0.7, Color::rgba(0.03, 0.03, 0.035, 0.92))],
                        );
                    }
                    // search at the left, a new chat at the right (round glass), the search field between them
                    let sb = Rect::centered(44.0, h - 42.0, 48.0, 48.0);
                    glass_btn(&mut p, sb, self.search);
                    // search: the glass pops
                    let sa = super::btn_age("s-search");
                    magnifier(
                        &mut p,
                        sb.cx(),
                        sb.cy(),
                        super::btn_press(sa) * (1.0 + 0.25 * super::btn_bump(sa, 0.35)),
                        white,
                    );
                    hot.search = Some(sb.expand(3.0));
                    let nb = Rect::centered(w - 44.0, h - 42.0, 48.0, 48.0);
                    glass_btn(&mut p, nb, false);
                    // a new chat: the pencil wiggles
                    let na = super::btn_age("s-new");
                    let wig = if na < 0.6 { 14.0 * (na * 30.0).sin() * (1.0 - na / 0.6) } else { 0.0 };
                    let prev = p.push_rotate(wig, nb.cx(), nb.cy());
                    p.icon(Icon::Edit, grow_r(nb.inset(14.0), super::btn_press(na)), white);
                    p.pop_local(prev);
                    hot.compose = Some(nb.expand(3.0));
                    if self.search {
                        let fr = Rect::new(sb.right() + 10.0, sb.y, nb.x - 10.0 - (sb.right() + 10.0), 48.0);
                        p.fill_rounded(fr, 24.0, Color::white(0.10));
                        super::rim(&mut p, fr, 24.0, 0.8);
                        let ir = Rect::new(fr.x + 18.0, fr.y, fr.w - 36.0, fr.h);
                        if self.input.is_empty() {
                            p.text("Search", ir, &TextStyle::new(15.0, Color::white(0.42)));
                            super::caret(&mut p, ir.x - 1.0, fr.cy(), 20.0, pulse);
                        } else {
                            let st = TextStyle::new(15.0, Color::white(0.96));
                            let s = super::tail(&self.input, 30);
                            let (qw, _) = p.measure(&s, &st);
                            p.text(&s, ir, &st);
                            super::caret(&mut p, ir.x + qw.min(ir.w) + 1.5, fr.cy(), 20.0, pulse);
                        }
                    }
                } else {
                    // -- the chat: what was asked in grey bubbles at the right, the answers as plain text ---------
                    let foot = FOOT + if self.atts.is_empty() { 0.0 } else { CHIPS };
                    let area = Rect::new(24.0, HEAD, w - 48.0, (h - HEAD - foot).max(10.0));
                    let bub_one = TextStyle::new(14.0, Color::white(0.96));
                    let bub_st = TextStyle::new(14.0, Color::white(0.96)).top().wrap();
                    let ans_st = TextStyle::new(15.0, Color::white(0.93)).top().wrap();
                    let dim_st = TextStyle::new(14.0, Color::white(0.55));
                    if self.turns.is_empty() {
                        p.text(
                            "Ask Siri anything",
                            Rect::new(area.x, area.cy() - 24.0, area.w, 24.0),
                            &TextStyle::new(17.0, Color::white(0.80)).semibold().center(),
                        );
                        p.text(
                            "Your whole conversation stays here.",
                            Rect::new(area.x, area.cy() + 2.0, area.w, 20.0),
                            &TextStyle::new(12.5, Color::white(0.42)).center(),
                        );
                        max_scroll = 0.0;
                        scroll = 0.0;
                    } else {
                        let bmax = area.w * 0.78;
                        let answers: Vec<String> = self.turns.iter().map(|t| super::plain(&t.a)).collect();
                        let mut sizes: Vec<(f32, f32, f32)> = Vec::with_capacity(self.turns.len());
                        let mut total = 12.0;
                        for (ti, (t, a)) in self.turns.iter().zip(&answers).enumerate() {
                            let (tw, _) = p.measure(&t.q, &bub_one);
                            let bw = (tw + 30.0).min(bmax);
                            let bh = p.measure_wrapped(&t.q, &bub_st, bw - 30.0) + 20.0;
                            let ah = if a.is_empty() { 28.0 } else { p.measure_wrapped(a, &ans_st, area.w) + 4.0 };
                            sizes.push((bw, bh, ah));
                            total += bh
                                + 16.0
                                + if t.files > 0 { 18.0 } else { 0.0 }
                                + ah
                                + if a.is_empty() { 0.0 } else { 34.0 }
                                + if pics.get(ti).is_some_and(|v| !v.is_empty()) { PIC_H + 12.0 } else { 0.0 }
                                + 18.0;
                        }
                        max_scroll = (total - area.h).max(0.0);
                        if self.stick {
                            scroll = max_scroll;
                        }
                        scroll = scroll.clamp(0.0, max_scroll);
                        p.push_clip(area);
                        let mut y = area.y + 12.0 - scroll;
                        for (i, ((t, a), (bw, bh, ah))) in self.turns.iter().zip(&answers).zip(&sizes).enumerate() {
                            let b = Rect::new(area.right() - bw, y, *bw, *bh);
                            p.fill_rounded(b, 18.0, Color::rgba(0.17, 0.17, 0.18, 1.0));
                            p.text(&t.q, Rect::new(b.x + 15.0, b.y + 10.0, b.w - 30.0, b.h - 12.0), &bub_st);
                            y += bh + 16.0;
                            if t.files > 0 {
                                let word = if t.files == 1 {
                                    "1 file attached".to_string()
                                } else {
                                    format!("{} files attached", t.files)
                                };
                                p.text(
                                    &word,
                                    Rect::new(area.x, y - 12.0, area.w, 16.0),
                                    &TextStyle::new(11.0, Color::white(0.45)).right(),
                                );
                                y += 18.0;
                            }
                            if let Some(pv) = pics.get(i).filter(|v| !v.is_empty()) {
                                super::draw_pic_strip(&mut p, pv, area.x, y, area.w, PIC_H);
                                y += PIC_H + 12.0;
                            }
                            if a.is_empty() {
                                if waiting && i + 1 == self.turns.len() {
                                    let ts = self.born.elapsed().as_secs_f32();
                                    // one dot first, the others grow out of it into the ring
                                    super::dots_in(
                                        &mut p,
                                        area.x + 11.0,
                                        y + 13.0,
                                        8.0,
                                        t_spin(self.born),
                                        1.0,
                                        (ts / 0.55).min(1.0),
                                    );
                                    // the word fades in once the ring has formed, then its light slowly rises and falls
                                    let la = ((ts - 0.40) / 0.30).clamp(0.0, 1.0)
                                        * (0.55 + 0.45 * (0.5 - 0.5 * (ts * 3.2).cos()));
                                    let keep = p.alpha;
                                    p.alpha = keep * la;
                                    p.text(
                                        "Searching",
                                        Rect::new(area.x + 30.0, y, area.w - 30.0, 26.0),
                                        &TextStyle { color: Color::white(0.88), ..dim_st },
                                    );
                                    p.alpha = keep;
                                }
                            } else {
                                let col = if t.err { Color::rgba(1.0, 0.62, 0.58, 0.95) } else { Color::white(0.93) };
                                let st = TextStyle { color: col, ..ans_st };
                                let ar = Rect::new(area.x, y, area.w, *ah);
                                match self.reveal {
                                    Some((ri, t0)) if ri == i && !t.err => {
                                        let rpx = super::wipe_px(*ah, t0.elapsed().as_secs_f32());
                                        if rpx < *ah + super::REVEAL_EDGE {
                                            super::draw_reveal(&mut p, a, ar, &st, rpx);
                                        } else {
                                            p.text(a, ar, &st);
                                        }
                                    }
                                    _ => p.text(a, ar, &st),
                                }
                            }
                            y += ah;
                            if !a.is_empty() {
                                let cp = Rect::centered(area.x + 11.0, y + 17.0, 22.0, 22.0);
                                p.icon(Icon::Copy, cp, Color::white(0.42));
                                hot.copies.push((cp.expand(6.0), i));
                                y += 34.0;
                            }
                            y += 18.0;
                        }
                        p.pop_clip();
                    }
                    // the words fade out under the top and above the box (no hard edge)
                    let top = Rect::new(body.x, HEAD - 1.0, body.w, 30.0);
                    if let Some(g) = p.path(|b| super::rr(b, top, 0.0)) {
                        p.fill_geometry_vgrad(
                            &g,
                            top.y,
                            top.bottom(),
                            &[(0.0, Color::rgba(0.0, 0.0, 0.0, 0.985)), (1.0, Color::rgba(0.0, 0.0, 0.0, 0.0))],
                        );
                    }
                    let low = Rect::new(body.x, h - foot - 36.0, body.w, 52.0);
                    if let Some(g) = p.path(|b| super::rr(b, low, 0.0)) {
                        p.fill_geometry_vgrad(
                            &g,
                            low.y,
                            low.bottom(),
                            &[
                                (0.0, Color::rgba(0.04, 0.04, 0.045, 0.0)),
                                (0.69, Color::rgba(0.04, 0.04, 0.045, 0.6)),
                                (1.0, Color::rgba(0.04, 0.04, 0.045, 0.0)),
                            ],
                        );
                    }

                    // -- the box at the bottom: a capsule of glass, + at the left, send at the right -----------------
                    let inp = Rect::new(16.0, h - 16.0 - 52.0, w - 32.0, 52.0);
                    p.fill_rounded(inp, 26.0, Color::white(0.10));
                    super::rim(&mut p, inp, 26.0, 0.8);
                    let ist = TextStyle::new(15.0, Color::white(0.96));
                    let sroom = if self.cfg.see_screen { 36.0 } else { 0.0 };
                    let ir = Rect::new(inp.x + 50.0, inp.y, inp.w - 50.0 - 60.0 - sroom, inp.h);
                    let plus = Rect::centered(inp.x + 26.0, inp.cy(), 30.0, 30.0);
                    p.icon(Icon::Plus, plus.inset(7.5), Color::white(0.85));
                    hot.plus = Some(plus.expand(4.0));
                    // the files that go with the next question
                    let mut cx0 = inp.x + 6.0;
                    for a in &self.atts {
                        let name: String = if a.name.chars().count() > 18 {
                            a.name.chars().take(17).collect::<String>() + "\u{2026}"
                        } else {
                            a.name.clone()
                        };
                        let (tw, _) = p.measure(&name, &TextStyle::new(12.0, Color::white(0.9)));
                        let chip = Rect::new(cx0, inp.y - CHIPS + 6.0, (tw + 66.0).min(w - 40.0 - (cx0 - inp.x)), 30.0);
                        p.fill_rounded(chip, 15.0, Color::white(0.12));
                        super::rim(&mut p, chip, 15.0, 0.7);
                        p.icon(
                            if a.mime.starts_with("image/") { Icon::Image } else { Icon::File },
                            Rect::centered(chip.x + 17.0, chip.cy(), 14.0, 14.0),
                            Color::white(0.82),
                        );
                        p.text(
                            &name,
                            Rect::new(chip.x + 32.0, chip.y, chip.w - 32.0 - 26.0, chip.h),
                            &TextStyle::new(12.0, Color::white(0.9)),
                        );
                        let xr = Rect::centered(chip.right() - 15.0, chip.cy(), 16.0, 16.0);
                        p.fill_circle(xr.cx(), xr.cy(), 8.0, Color::white(0.16));
                        p.icon(Icon::Close, xr.inset(4.5), Color::white(0.82));
                        hot.chips.push(xr.expand(4.0));
                        cx0 += chip.w + 8.0;
                    }
                    if self.input.is_empty() {
                        p.text(
                            if waiting {
                                "Waiting for the answer\u{2026}"
                            } else if !self.note.is_empty() {
                                self.note.as_str()
                            } else if !self.atts.is_empty() {
                                "Ask about the files"
                            } else {
                                "Ask Siri"
                            },
                            ir,
                            &TextStyle::new(15.0, Color::white(0.42)),
                        );
                        super::caret(&mut p, ir.x - 1.0, inp.cy(), 22.0, pulse);
                    } else {
                        let shown_q = super::tail(&self.input, 40);
                        let (qw, _) = p.measure(&shown_q, &ist);
                        p.text(&shown_q, ir, &ist);
                        super::caret(&mut p, ir.x + qw.min(ir.w) + 1.5, inp.cy(), 22.0, pulse);
                    }
                    // the send button: a white circle with a dark arrow once there is something to send
                    let sbr = Rect::centered(inp.right() - 28.0, inp.cy(), 34.0, 34.0);
                    let ready = (!self.input.trim().is_empty() || !self.atts.is_empty()) && !waiting;
                    p.fill_circle(sbr.cx(), sbr.cy(), 17.0, Color::white(if ready { 0.95 } else { 0.12 }));
                    let ink = if ready { Color::rgba(0.0, 0.0, 0.0, 0.95) } else { Color::white(0.40) };
                    let (ax, ay) = (sbr.cx(), sbr.cy());
                    p.line(ax, ay + 6.5, ax, ay - 6.0, 2.2, ink);
                    p.line(ax, ay - 6.5, ax - 5.5, ay - 1.0, 2.2, ink);
                    p.line(ax, ay - 6.5, ax + 5.5, ay - 1.0, 2.2, ink);
                    hot.send = Some(sbr.expand(4.0));
                    // the screen button: pressed, the picture of the screen goes with the next question for sure
                    S_SCREEN_BTN.with(|b| b.set(None));
                    if self.cfg.see_screen {
                        let (bx, by) = (inp.right() - 66.0, inp.cy());
                        super::screen_btn_draw(
                            &mut p,
                            bx,
                            by,
                            super::SCREEN_ONCE.load(std::sync::atomic::Ordering::Relaxed),
                        );
                        S_SCREEN_BTN.with(|b| b.set(Some(Rect::centered(bx, by, 32.0, 32.0))));
                    }
                }

                // -- the top: back at the left (to the conversations, or back to the chat), close at the right --
                if listing {
                    // the small title once the big one has scrolled away
                    let k = ((scroll - 24.0) / 22.0).clamp(0.0, 1.0);
                    if k > 0.01 {
                        let base = p.alpha;
                        p.alpha = base * k;
                        p.text(
                            "Conversations",
                            Rect::new(110.0, 0.0, w - 220.0, HEAD),
                            &TextStyle::new(15.0, white).semibold().center(),
                        );
                        p.alpha = base;
                    }
                }
                if !listing || !self.turns.is_empty() {
                    let back = Rect::centered(34.0, 30.0, 36.0, 36.0);
                    glass_btn(&mut p, back, false);
                    // back: the arrow nudges the way it goes
                    let ba = super::btn_age("s-back");
                    chevron_left(&mut p, back.cx() - 4.0 * super::btn_bump(ba, 0.35), back.cy(), white);
                    hot.back = Some(back.expand(4.0));
                }
                let close = Rect::centered(w - 34.0, 30.0, 36.0, 36.0);
                glass_btn(&mut p, close, false);
                p.icon(Icon::Close, close.inset(11.0), Color::white(0.85));
                hot.close = Some(close.expand(4.0));
                p.pop_clip();
            }
        }
        if let Err(err) = self.host.end_draw() {
            crate::log!("siri window: end_draw failed: {err}");
        }
        self.res.end_frame();
        self.hot = hot;
        self.max_scroll = max_scroll;
        self.scroll = scroll;
    }

    /// The conversations that show: all of them, or those that match what is typed while searching (the title and
    /// the start of the first answer are looked at).
    fn shown(&self) -> Vec<usize> {
        let Some(list) = &self.list else { return Vec::new() };
        let q = self.input.trim().to_lowercase();
        if !self.search || q.is_empty() {
            return (0..list.len()).collect();
        }
        list.iter()
            .enumerate()
            .filter(|(_, c)| {
                c.title.to_lowercase().contains(&q)
                    || c.turns.first().is_some_and(|(a, b)| {
                        a.to_lowercase().contains(&q)
                            || b.chars().take(400).collect::<String>().to_lowercase().contains(&q)
                    })
            })
            .map(|(i, _)| i)
            .collect()
    }
}

/// Which day group a chat goes under (iOS 27 groups the conversations by how long ago they were).
fn section_of(at: u64) -> &'static str {
    let days = super::chat_now().saturating_sub(at) / 86_400_000;
    match days {
        0 => "Today",
        1 => "Yesterday",
        2..=6 => "Previous 7 Days",
        7..=29 => "Previous 30 Days",
        _ => "Older",
    }
}

/// The first words of an answer, on one line, for the list.
fn preview(a: &str) -> String {
    let flat = super::plain(a).split_whitespace().take(40).collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 150 {
        flat.chars().take(149).collect::<String>() + "\u{2026}"
    } else {
        flat
    }
}

/// The soft light along the inside of the Siri window's glass (iOS 27): blue, a little violet toward the bottom,
/// strongest along the lower edge and corners, thin up the sides and fading inward (`k` is how much shows).
fn edge_glow(p: &mut Painter, r: Rect, rad: f32, k: f32) {
    if k <= 0.01 || r.w < 40.0 || r.h < 40.0 {
        return;
    }
    const N: usize = 8;
    // a thin film all the way round
    for i in 0..N {
        let f = 1.0 - i as f32 / N as f32;
        let inset = 0.8 + i as f32 * 1.6;
        p.stroke_rounded(r.inset(inset), (rad - inset).max(2.0), 1.8, Color::rgba(0.36, 0.52, 1.0, 0.030 * f * f * k));
    }
    // and the same ring again over the lower part only, in layers, so the light builds toward the bottom edge
    for j in 0..4 {
        let band = r.h * (0.46 - 0.10 * j as f32);
        p.push_clip(Rect::new(r.x, r.bottom() - band, r.w, band));
        for i in 0..N {
            let f = 1.0 - i as f32 / N as f32;
            let inset = 0.8 + i as f32 * 1.6;
            let a = 0.022 * f * f * k;
            let col = if j < 2 { Color::rgba(0.34, 0.50, 1.0, a) } else { Color::rgba(0.62, 0.48, 1.0, a) };
            p.stroke_rounded(r.inset(inset), (rad - inset).max(2.0), 1.8, col);
        }
        p.pop_clip();
    }
}

thread_local! {
    /// The window's buttons that are lenses of clear glass this frame: (centre x, centre y, radius, how far in 0 - 1).
    static S_LENS: std::cell::RefCell<Vec<(f32, f32, f32, f32)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// How far they have turned into clear glass (eased), and the last frame's time.
    static S_LENS_K: std::cell::Cell<(f32, Option<Instant>)> = const { std::cell::Cell::new((0.0, None)) };
}

/// Eases the window's lenses in once it has grown, and drops them at once otherwise: how far in, and still moving.
fn s_lens_step(settled: bool) -> (f32, bool) {
    S_LENS_K.with(|c| {
        let (v, last) = c.get();
        let now = Instant::now();
        let dt = last.map_or(0.0, |l: Instant| now.duration_since(l).as_secs_f32()).min(0.1);
        let v = if settled { (v + dt / 0.28).min(1.0) } else { 0.0 };
        c.set((v, Some(now)));
        (v * v * (3.0 - 2.0 * v), settled && v < 1.0)
    })
}

/// The window's lens at (cx, cy), if that button is one this frame: how far in.
fn s_lens(cx: f32, cy: f32) -> Option<f32> {
    S_LENS.with(|l| l.borrow().iter().find(|e| (e.0 - cx).abs() < 2.0 && (e.1 - cy).abs() < 2.0).map(|e| e.3))
}

thread_local! {
    /// Where the screen button was last drawn in the window.
    static S_SCREEN_BTN: std::cell::Cell<Option<Rect>> = const { std::cell::Cell::new(None) };
}

/// A round button of glass (lit while its mode is on).
fn glass_btn(p: &mut Painter, r: Rect, lit: bool) {
    let rad = r.w.min(r.h) * 0.5;
    let (cx, cy) = (r.cx(), r.cy());
    match s_lens(cx, cy) {
        // a lens of clear glass: the window's black is cut away under it (it is put back while the lens comes in), a
        // light frost, and white light on its rim
        Some(k) => {
            p.fill_circle(cx, cy, rad, Color::rgba(0.0, 0.0, 0.0, 0.95 * (1.0 - k) + 0.30 * k));
            let frost = if lit { 0.22 - 0.06 * k } else { 0.12 - 0.06 * k };
            p.fill_circle(cx, cy, rad, Color::white(frost));
            super::lens_rims(p, cx, cy, rad, k);
        }
        None => p.fill_circle(cx, cy, rad, Color::white(if lit { 0.22 } else { 0.12 })),
    }
    super::rim(p, r, rad, 0.8);
}

/// `r` grown (or shrunk) by `k` about its middle.
fn grow_r(r: Rect, k: f32) -> Rect {
    Rect::centered(r.cx(), r.cy(), r.w * k, r.h * k)
}

/// "<": the back arrow.
fn chevron_left(p: &mut Painter, cx: f32, cy: f32, c: Color) {
    p.line(cx + 3.0, cy - 7.0, cx - 3.5, cy, 2.4, c);
    p.line(cx - 3.5, cy, cx + 3.0, cy + 7.0, 2.4, c);
}

/// A magnifying glass, `k` times its usual size.
fn magnifier(p: &mut Painter, cx: f32, cy: f32, k: f32, c: Color) {
    p.stroke_circle(cx - 1.5 * k, cy - 1.5 * k, 6.5 * k, 2.2 * k, c);
    p.line(cx + 3.3 * k, cy + 3.3 * k, cx + 8.0 * k, cy + 8.0 * k, 2.4 * k, c);
}

/// The turn of the dots (0 - 1), from when the question was asked.
fn t_spin(born: Instant) -> f32 {
    (born.elapsed().as_secs_f32() * 1.1).fract()
}

impl Drop for Win {
    fn drop(&mut self) {
        if let Some(p) = self.pending.take() {
            p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_BEAT);
            let _ = KillTimer(Some(self.hwnd), T_GROW);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
