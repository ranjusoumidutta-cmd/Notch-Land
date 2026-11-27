//! Recent clipboard items. Uses AddClipboardFormatListener (event driven).
//! History lives in memory only and content flagged by password managers
//! ("ExcludeClipboardContentFromMonitorProcessing") is never read.

use std::any::Any;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, DROPFILES, HDROP};

use super::{CardSize, Cx, Module, ModuleId, Peek, SystemEvent};
use crate::gfx::{image, Icon, ImageData, TextStyle};
use crate::sys::clip::{self, with_global};
use crate::ui::{ButtonStyle, Ui};
use crate::util::{one_line, palette, truncate_chars, Color, Rect, SendHwnd};

const ID: ModuleId = "clipboard";
const ROW_H: f32 = 36.0;
const MAX_ROWS: usize = 6;

#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Text(String),
    Files(Vec<String>),
    Image { w: u32, h: u32 },
}

#[derive(Clone, Debug)]
struct Item {
    id: u64,
    kind: Kind,
    thumb: Option<ImageData>,
    at: Instant,
}

impl Item {
    fn summary(&self) -> String {
        match &self.kind {
            Kind::Text(t) => truncate_chars(&one_line(t), 160),
            Kind::Files(f) if f.len() == 1 => file_name(&f[0]),
            Kind::Files(f) => format!("{} and {} more", file_name(&f[0]), f.len() - 1),
            Kind::Image { w, h } => format!("Image  {w} × {h}"),
        }
    }
    fn icon(&self) -> Icon {
        match &self.kind {
            Kind::Text(t) if t.trim_start().starts_with("http") => Icon::Link,
            Kind::Text(_) => Icon::Clipboard,
            Kind::Files(f) if f.len() == 1 => Icon::File,
            Kind::Files(_) => Icon::Folder,
            Kind::Image { .. } => Icon::Image,
        }
    }
}

struct Thumb(u64, Option<ImageData>);

pub struct Clipboard {
    items: Vec<Item>,
    next_id: u64,
    max: usize,
    hwnd: SendHwnd,
    self_write: bool,
    /// Alcove: which items show (0 all, 1 text, 2 images, 3 files).
    filter: usize,
    /// How many times in a row the clipboard could not be read (it is looked at again a moment later).
    retry: u8,
}

impl Clipboard {
    pub fn new() -> Self {
        Self { items: Vec::new(), next_id: 1, max: 8, hwnd: SendHwnd(0), self_write: false, filter: 0, retry: 0 }
    }

    fn push(&mut self, kind: Kind) -> u64 {
        if let Some(pos) = self.items.iter().position(|i| i.kind == kind) {
            let mut it = self.items.remove(pos);
            it.at = Instant::now();
            let id = it.id;
            self.items.insert(0, it);
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.items.insert(0, Item { id, kind, thumb: None, at: Instant::now() });
        self.items.truncate(self.max);
        id
    }

    fn copy_back(&mut self, idx: usize, cx_peek: &mut Vec<Peek>) {
        let Some(item) = self.items.get(idx).cloned() else { return };
        let ok = match &item.kind {
            Kind::Text(t) => clip::set_text(self.hwnd.hwnd(), t),
            Kind::Files(f) => set_files(self.hwnd.hwnd(), f),
            Kind::Image { .. } => false,
        };
        if ok {
            self.self_write = true;
            let it = self.items.remove(idx);
            self.items.insert(0, Item { at: Instant::now(), ..it });
            cx_peek.push(
                Peek::new(Icon::Check, palette::GREEN, "Copied to clipboard", item.summary())
                    .key("clipboard")
                    .duration_ms(1400),
            );
        }
    }
}

impl Module for Clipboard {
    fn id(&self) -> ModuleId {
        ID
    }
    fn title(&self) -> &str {
        "Clipboard"
    }
    fn icon(&self) -> Icon {
        Icon::Clipboard
    }

    fn start(&mut self, cx: &mut Cx) {
        self.hwnd = cx.hwnd;
        self.max = cx.cfg.clipboard.history;
    }

    fn stop(&mut self) {
        self.items.clear();
    }

    fn on_message(&mut self, msg: Box<dyn Any + Send>, cx: &mut Cx) {
        if let Ok(t) = msg.downcast::<Thumb>() {
            if let Some(it) = self.items.iter_mut().find(|i| i.id == t.0) {
                it.thumb = t.1;
                cx.fx.redraw = true;
            }
        }
    }

    fn on_system(&mut self, ev: &SystemEvent, cx: &mut Cx) {
        match ev {
            SystemEvent::ConfigReloaded => {
                self.max = cx.cfg.clipboard.history;
                self.items.truncate(self.max);
            }
            SystemEvent::ClipboardChanged => {
                let owner = unsafe { GetClipboardOwner() }.ok();
                crate::log!(
                    "clipboard: copy seen (our own write: {})",
                    self.self_write || owner == Some(self.hwnd.hwnd())
                );
                if self.self_write || owner == Some(self.hwnd.hwnd()) {
                    self.self_write = false;
                    return;
                }
                let Some(read) = read_clipboard(self.hwnd.hwnd()) else {
                    // the app that copied may still hold the clipboard, or fill it a moment late: look again shortly
                    if self.retry < 3 {
                        self.retry += 1;
                        let raw = self.hwnd;
                        let _ = std::thread::Builder::new().name("clip-retry".into()).spawn(move || {
                            std::thread::sleep(Duration::from_millis(200));
                            unsafe {
                                let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                                    Some(raw.hwnd()),
                                    windows::Win32::UI::WindowsAndMessaging::WM_CLIPBOARDUPDATE,
                                    windows::Win32::Foundation::WPARAM(0),
                                    windows::Win32::Foundation::LPARAM(0),
                                );
                            }
                        });
                    } else {
                        self.retry = 0;
                    }
                    return;
                };
                self.retry = 0;
                let (kind, dib) = read;
                crate::log!("clipboard: saved to the history");
                // the launcher's clipboard mode keeps its own, longer history
                let hist = match &kind {
                    Kind::Text(t) => crate::cliphist::Content::Text(t.clone()),
                    Kind::Files(f) => crate::cliphist::Content::Files(f.clone()),
                    Kind::Image { w, h } => crate::cliphist::Content::Image { w: *w, h: *h },
                };
                let hid = crate::cliphist::add(hist, dib.as_deref());
                let id = self.push(kind);
                if let Some(bytes) = dib {
                    let bus = cx.bus.clone();
                    let _ = std::thread::Builder::new().name("clip-thumb".into()).spawn(move || {
                        unsafe {
                            let _ = windows::Win32::System::Com::CoInitializeEx(
                                None,
                                windows::Win32::System::Com::COINIT_MULTITHREADED,
                            );
                        }
                        let img = image::decode(&bytes, 160);
                        if let Some(i) = &img {
                            crate::cliphist::set_thumb(hid, i.clone());
                        }
                        bus.to_module(ID, Thumb(id, img));
                    });
                }
                if cx.cfg.clipboard.flash_on_copy {
                    if let Some(it) = self.items.first() {
                        cx.fx.peek(
                            Peek::new(it.icon(), palette::BLUE, "Copied", it.summary())
                                .key("clipboard")
                                .duration_ms(1400)
                                .page(ID),
                        );
                    }
                }
                cx.fx.redraw = true;
            }
            _ => {}
        }
    }

    fn card(&self) -> Option<CardSize> {
        (!self.items.is_empty()).then_some(CardSize::Small)
    }

    fn draw_card(&mut self, ui: &mut Ui, r: Rect) {
        if ui.card(r, true) {
            ui.fx.open_page = Some(ID);
        }
        let Some(it) = self.items.first() else { return };
        let inner = r.inset_xy(12.0, 0.0);
        let is = 18.0;
        match &it.thumb {
            Some(t) => ui.p.image(t, Rect::new(inner.x, r.cy() - 11.0, 22.0, 22.0), 5.0, 1.0),
            None => ui.p.icon(it.icon(), Rect::new(inner.x, r.cy() - is * 0.5, is, is), palette::BLUE),
        }
        let tx = inner.x + 30.0;
        let fill = self.items.len() as f32 / self.max.max(1) as f32;
        ui.ticks(Rect::new(inner.right() - 40.0, r.cy() - 4.0, 40.0, 8.0), fill, Color::white(0.85));
        ui.p.text(
            &it.summary(),
            Rect::new(tx, r.y, inner.right() - tx - 50.0, r.h),
            &TextStyle::new(12.5, palette::TEXT),
        );
    }

    fn has_page(&self) -> bool {
        true
    }

    fn page_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn page_height(&self, _w: f32) -> f32 {
        if crate::ui::look_alcove() {
            return if self.items.is_empty() { 120.0 } else { 178.0 };
        }
        if self.items.is_empty() {
            110.0
        } else {
            28.0 + self.items.len().min(MAX_ROWS) as f32 * (ROW_H + 4.0)
        }
    }

    fn draw_page(&mut self, ui: &mut Ui, r: Rect) {
        if crate::ui::look_alcove() {
            return self.draw_alcove(ui, r);
        }
        let (head, body) = r.split_top(24.0, 4.0);
        ui.caption("CLIPBOARD HISTORY", Rect::new(head.x, head.y, 200.0, head.h));
        if self.items.is_empty() {
            ui.empty_state(body, Icon::Clipboard, "Copy something and it shows up here");
            return;
        }
        let clear = Rect::new(head.right() - 24.0, head.y, 24.0, 24.0);
        if ui.icon_button(clear, Icon::Trash, ButtonStyle::default().scale(0.55).fg(palette::TEXT_DIM)) {
            self.items.clear();
            return;
        }
        // how full the history is, as a short run of ticks beside the clear button
        let fill = self.items.len() as f32 / self.max.max(1) as f32;
        ui.ticks(Rect::new(clear.x - 10.0 - 72.0, head.cy() - 5.0, 72.0, 10.0), fill, Color::white(0.85));
        let mut peeks = Vec::new();
        let mut copy_idx = None;
        for (i, it) in self.items.iter().take(MAX_ROWS).enumerate() {
            let row = Rect::new(body.x, body.y + i as f32 * (ROW_H + 4.0), body.w, ROW_H);
            let copyable = !matches!(it.kind, Kind::Image { .. });
            let hover = copyable && ui.hovered(row);
            ui.row_bg(row, hover, None);
            let ir = Rect::new(row.x + 10.0, row.cy() - 10.0, 20.0, 20.0);
            match &it.thumb {
                Some(t) => ui.p.image(t, ir.expand(2.0), 4.0, 1.0),
                None => ui.p.icon(it.icon(), ir.inset(1.0), palette::TEXT_DIM),
            }
            let age = fmt_age(it.at.elapsed());
            let age_st = TextStyle::new(11.0, palette::TEXT_FAINT).right();
            let tx = row.x + 40.0;
            ui.p.text(
                &it.summary(),
                Rect::new(tx, row.y, row.right() - tx - 100.0, row.h),
                &TextStyle::new(12.5, palette::TEXT),
            );
            // freshness: the ticks burn down over the first hour
            let fresh = 1.0 - (it.at.elapsed().as_secs_f32() / 3600.0).min(1.0);
            ui.ticks(Rect::new(row.right() - 94.0, row.cy() - 4.0, 28.0, 8.0), fresh, Color::white(0.7));
            if hover {
                ui.hot = true;
                ui.p.icon(Icon::Copy, Rect::new(row.right() - 28.0, row.cy() - 8.0, 16.0, 16.0), palette::TEXT_DIM);
            } else {
                ui.p.text(&age, Rect::new(row.right() - 70.0, row.y, 60.0, row.h), &age_st);
            }
            if copyable && ui.clicked(row) {
                copy_idx = Some(i);
            }
        }
        if let Some(i) = copy_idx {
            self.copy_back(i, &mut peeks);
        }
        for p in peeks {
            ui.fx.peek(p);
        }
    }
}

impl Clipboard {
    /// Alcove: a row of cards you scroll sideways; a click copies one back.
    fn draw_alcove(&mut self, ui: &mut Ui, r: Rect) {
        let (head, body) = r.split_top(32.0, 12.0);
        crate::alcove::title(ui, head, Icon::Clipboard, palette::BLUE, "Clipboard", "");
        if self.items.is_empty() {
            crate::alcove::empty(
                ui,
                Rect::new(r.x, head.bottom() + 6.0, r.w, r.bottom() - head.bottom() - 6.0),
                Icon::Clipboard,
                "Copy something and it shows up here",
            );
            return;
        }
        let group = |k: &Kind| match k {
            Kind::Text(_) => 1,
            Kind::Image { .. } => 2,
            Kind::Files(_) => 3,
        };
        let mut counts = [self.items.len(), 0, 0, 0];
        for it in &self.items {
            counts[group(&it.kind)] += 1;
        }
        if counts[self.filter] == 0 {
            self.filter = 0;
        }
        let mut x = head.x + crate::alcove::title_w(ui, head, "Clipboard");
        for (k, name) in ["All", "Text", "Images", "Files"].iter().enumerate() {
            if k > 0 && counts[k] == 0 {
                continue;
            }
            let w = crate::alcove::chip_w(ui, name, None) + 6.0;
            if crate::alcove::chip(ui, Rect::new(x, head.y + 2.0, w, 28.0), name, None, self.filter == k) {
                self.filter = k;
            }
            x += w + 8.0;
        }
        let cw = crate::alcove::chip_w(ui, "Clear", None);
        if crate::alcove::chip(ui, Rect::new(head.right() - cw, head.y + 2.0, cw, 28.0), "Clear", None, false) {
            self.items.clear();
            return;
        }
        let card_w = 176.0;
        let gap = 10.0;
        let filter = self.filter;
        let visible: Vec<usize> = (0..self.items.len())
            .filter(|&i| filter == 0 || group(&self.items[i].kind) == filter)
            .take(MAX_ROWS.max(10))
            .collect();
        let n = visible.len();
        let content_w = n as f32 * (card_w + gap) - gap;
        let off = crate::alcove::scroll_x(ui, body, content_w, "clip-scroll");
        let mut peeks = Vec::new();
        let mut copy_idx = None;
        ui.p.push_clip(body);
        for (j, &i) in visible.iter().enumerate() {
            let it = &self.items[i];
            let c = Rect::new(body.x + j as f32 * (card_w + gap) - off, body.y, card_w, body.h);
            if c.right() < body.x - 4.0 || c.x > body.right() + 4.0 {
                continue;
            }
            let copyable = !matches!(it.kind, Kind::Image { .. });
            let hover = copyable && ui.hovered(c) && ui.hovered(body);
            if hover {
                ui.hot = true;
            }
            if hover {
                ui.p.fill_rounded(c, 24.0, Color::white(0.08));
            }
            // the kind of item in a round chip, and how old it is
            ui.p.icon(it.icon(), Rect::centered(c.x + 26.0, c.y + 26.0, 15.0, 15.0), Color::white(0.85));
            ui.p.text(
                &fmt_age(it.at.elapsed()),
                Rect::new(c.right() - 80.0, c.y + 14.0, 66.0, 24.0),
                &TextStyle::new(11.5, palette::TEXT_FAINT).medium().right(),
            );
            let area = Rect::new(c.x + 14.0, c.y + 48.0, c.w - 28.0, c.h - 60.0);
            match &it.thumb {
                Some(t) => ui.p.image(t, area, 14.0, 1.0),
                None => {
                    let st = TextStyle::new(13.0, Color::white(0.93)).wrap().top();
                    ui.p.push_clip(area);
                    ui.p.text(&it.summary(), area, &st);
                    ui.p.pop_clip();
                }
            }
            if hover {
                let b = Rect::new(c.right() - 54.0, c.bottom() - 40.0, 40.0, 28.0);
                ui.p.fill_rounded(b, 14.0, Color::white(0.94));
                ui.p.icon(Icon::Copy, b.center_square(14.0), palette::INK);
                if ui.clicked(c) {
                    copy_idx = Some(i);
                }
            }
        }
        ui.p.pop_clip();
        if let Some(i) = copy_idx {
            self.copy_back(i, &mut peeks);
        }
        for p in peeks {
            ui.fx.peek(p);
        }
    }
}

fn fmt_age(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m ago", s / 60),
        _ => format!("{}h ago", s / 3600),
    }
}

fn file_name(p: &str) -> String {
    p.rsplit(['\\', '/']).next().unwrap_or(p).to_string()
}

/// Read the clipboard. Returns the item and, for images, a BMP file to
/// decode off-thread.
/// Put what was just copied into the launcher's history. The app calls this when the Clipboard module is off, so
/// the Win+C list works either way.
pub fn record_history(app: HWND) {
    if unsafe { GetClipboardOwner() }.ok() == Some(app) {
        return;
    }
    let Some((kind, dib)) = read_clipboard(app) else { return };
    let hist = match &kind {
        Kind::Text(t) => crate::cliphist::Content::Text(t.clone()),
        Kind::Files(f) => crate::cliphist::Content::Files(f.clone()),
        Kind::Image { w, h } => crate::cliphist::Content::Image { w: *w, h: *h },
    };
    let hid = crate::cliphist::add(hist, dib.as_deref());
    if let Some(bytes) = dib {
        let _ = std::thread::Builder::new().name("clip-thumb".into()).spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                );
            }
            if let Some(i) = image::decode(&bytes, 160) {
                crate::cliphist::set_thumb(hid, i);
            }
        });
    }
}

fn read_clipboard(hwnd: HWND) -> Option<(Kind, Option<Vec<u8>>)> {
    unsafe {
        let exclude = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        let viewer_ignore = RegisterClipboardFormatW(w!("Clipboard Viewer Ignore"));
        let history = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
        if IsClipboardFormatAvailable(exclude).is_ok() || IsClipboardFormatAvailable(viewer_ignore).is_ok() {
            crate::log!("clipboard: skipped, the app marked it private");
            return None;
        }
        // another app may hold the clipboard for a moment
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(Some(hwnd)).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if !opened {
            crate::log!("clipboard: skipped, could not open the clipboard");
            return None;
        }
        let result = (|| {
            if let Ok(h) = GetClipboardData(history) {
                if let Some(v) = with_global(h, |b| b.get(0..4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))) {
                    if v == Some(0) {
                        crate::log!("clipboard: skipped, the app asked to keep it out of the history");
                        return None;
                    }
                }
            }
            if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
                let drop = HDROP(h.0);
                let n = DragQueryFileW(drop, u32::MAX, None);
                let mut files = Vec::new();
                for i in 0..n.min(200) {
                    let len = DragQueryFileW(drop, i, None) as usize;
                    let mut buf = vec![0u16; len + 1];
                    DragQueryFileW(drop, i, Some(&mut buf));
                    files.push(String::from_utf16_lossy(&buf[..len]));
                }
                if !files.is_empty() {
                    return Some((Kind::Files(files), None));
                }
            }
            if let Ok(h) = GetClipboardData(CF_UNICODETEXT.0 as u32) {
                let text = with_global(h, |b| {
                    let words: Vec<u16> = b
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&c| u16::from_le_bytes(c))
                        .take_while(|&c| c != 0)
                        .take(20_000)
                        .collect();
                    String::from_utf16_lossy(&words)
                })?;
                if text.trim().is_empty() {
                    crate::log!("clipboard: skipped, the text was empty");
                    return None;
                }
                return Some((Kind::Text(text), None));
            }
            let dib = GetClipboardData(CF_DIBV5.0 as u32).or_else(|_| GetClipboardData(CF_DIB.0 as u32));
            if let Ok(h) = dib {
                return with_global(h, |b| {
                    let (w, hgt) = dib_size(b)?;
                    let bmp = (b.len() <= 64 * 1024 * 1024).then(|| dib_to_bmp(b)).flatten();
                    Some((Kind::Image { w, h: hgt }, bmp))
                })
                .flatten();
            }
            crate::log!("clipboard: skipped, no text, files or picture on it");
            None
        })();
        let _ = CloseClipboard();
        result
    }
}

fn dib_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 16 {
        return None;
    }
    let w = i32::from_le_bytes(b[4..8].try_into().ok()?);
    let h = i32::from_le_bytes(b[8..12].try_into().ok()?);
    Some((w.unsigned_abs(), h.unsigned_abs()))
}

/// Prefix a packed DIB with a BITMAPFILEHEADER so WIC can decode it.
fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let hsize = u32::from_le_bytes(dib[0..4].try_into().ok()?);
    let bits = u16::from_le_bytes(dib[14..16].try_into().ok()?) as u32;
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?);
    let masks = if compression == 3 && hsize == 40 { 12 } else { 0 };
    let palette = if clr_used > 0 {
        clr_used
    } else if bits <= 8 {
        1 << bits
    } else {
        0
    };
    let off = 14 + hsize + masks + palette * 4;
    let mut out = Vec::with_capacity(dib.len() + 14);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((dib.len() + 14) as u32).to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&off.to_le_bytes());
    out.extend_from_slice(dib);
    Some(out)
}

fn set_files(hwnd: HWND, files: &[String]) -> bool {
    let header = std::mem::size_of::<DROPFILES>();
    let mut list: Vec<u16> = Vec::new();
    for f in files {
        list.extend(f.encode_utf16());
        list.push(0);
    }
    list.push(0);
    let mut bytes = vec![0u8; header];
    let df = DROPFILES { pFiles: header as u32, fWide: true.into(), ..Default::default() };
    unsafe { std::ptr::copy_nonoverlapping(&df as *const _ as *const u8, bytes.as_mut_ptr(), header) };
    bytes.extend(list.iter().flat_map(|c| c.to_le_bytes()));
    clip::set_data(hwnd, CF_HDROP.0 as u32, &bytes)
}
