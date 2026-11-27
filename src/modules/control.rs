//! Control Center: Wi-Fi and Bluetooth in one tab.
//!
//! Two buttons at the top switch between the Wi-Fi list and the Bluetooth
//! list; the lists slide sideways with a fade, and the highlight glides
//! between the buttons. Scrolling the wheel over the buttons switches too.
//!
//! The two lists are the `Wifi` and `Bluetooth` modules, kept as parts of
//! this one: their worker threads send their messages to "control", and this
//! module hands each message to whichever part it belongs to.

use std::any::Any;
use std::time::Instant;

use super::bluetooth::Bluetooth;
use super::mirror::Mirror;
use super::traylist::TrayList;
use super::wifi::Wifi;
use super::{CardSize, Cx, Key, Module, ModuleId, SystemEvent};
use crate::gfx::{Icon, TextStyle};
use crate::ui::Ui;
use crate::util::{palette, Color, Rect};

/// A tab the control center should show next (0 = Wi-Fi, 1 = Bluetooth, -1 = none): set by its pills.
pub static WANT_TAB: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

const ID: ModuleId = "control";
const BAR_H: f32 = 40.0;
const BAR_GAP: f32 = 12.0;

pub struct ControlCenter {
    wifi: Wifi,
    bt: Bluetooth,
    tray: TrayList,
    /// The camera view (the Mirror tab, Alcove only).
    mirror: Mirror,
    /// 0 = Wi-Fi, 1 = Bluetooth, 2 = Tray.
    tab: usize,
    /// The tab drawn last time (to notice when Tray is opened).
    shown: usize,
    /// Animated position between the tabs (0.0 .. 1.0).
    pos: f32,
    last: Instant,
}

impl ControlCenter {
    pub fn new() -> Self {
        Self {
            wifi: Wifi::new(),
            bt: Bluetooth::new(),
            tray: TrayList::new(),
            mirror: Mirror::in_control(),
            tab: 0,
            shown: 0,
            pos: 0.0,
            last: Instant::now(),
        }
    }
}

impl Module for ControlCenter {
    fn id(&self) -> ModuleId {
        ID
    }
    fn title(&self) -> &str {
        "Wi-Fi & Bluetooth"
    }
    fn icon(&self) -> Icon {
        Icon::Control
    }

    fn start(&mut self, cx: &mut Cx) {
        self.wifi.start(cx);
        self.bt.start(cx);
    }

    fn stop(&mut self) {
        self.wifi.stop();
        self.bt.stop();
        self.tray.stop();
        self.mirror.stop();
    }

    fn on_message(&mut self, msg: Box<dyn Any + Send>, cx: &mut Cx) {
        if Wifi::accepts(&msg) {
            self.wifi.on_message(msg, cx);
        } else if Bluetooth::accepts(&msg) {
            self.bt.on_message(msg, cx);
        } else if Mirror::accepts(&msg) {
            self.mirror.on_message(msg, cx);
        }
    }

    fn on_system(&mut self, ev: &SystemEvent, cx: &mut Cx) {
        self.wifi.on_system(ev, cx);
        self.bt.on_system(ev, cx);
        self.mirror.on_system(ev, cx);
    }

    fn next_tick(&self) -> Option<Instant> {
        match (self.tray.deadline(), self.mirror.next_tick()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn on_tick(&mut self, cx: &mut Cx) {
        if self.tray.finish(Instant::now()) {
            cx.fx.redraw = true;
        }
        self.mirror.on_tick(cx);
    }

    fn glance(&self) -> Option<(Icon, String)> {
        self.wifi.glance()
    }

    fn glance_for(&self, id: &str) -> Option<(Icon, String)> {
        if id == "bluetooth" {
            self.bt.glance()
        } else {
            self.wifi.glance()
        }
    }

    // -- home card: two halves, each opens its list ---------------------------

    fn card(&self) -> Option<CardSize> {
        Some(CardSize::Small)
    }

    fn draw_card(&mut self, ui: &mut Ui, r: Rect) {
        ui.card(r, false);
        let half = r.w * 0.5;
        let halves = [Rect::new(r.x, r.y, half, r.h), Rect::new(r.x + half, r.y, half, r.h)];
        let info = [self.wifi.glance(), self.bt.glance()];
        for (i, (h, g)) in halves.iter().zip(info.iter()).enumerate() {
            if ui.hovered(*h) {
                ui.hot = true;
                ui.p.fill_rounded(h.inset(3.0), 10.0, Color::white(0.07));
            }
            if let Some((icon, text)) = g {
                let inner = h.inset_xy(10.0, 0.0);
                ui.p.icon(*icon, Rect::new(inner.x, h.cy() - 8.0, 16.0, 16.0), palette::TEXT_DIM);
                ui.p.text(
                    text,
                    Rect::new(inner.x + 22.0, h.y, (inner.w - 22.0).max(0.0), h.h),
                    &TextStyle::new(12.0, palette::TEXT).medium(),
                );
            }
            if ui.clicked(*h) {
                self.tab = i;
                ui.fx.open_page = Some(ID);
            }
        }
        ui.p.line(r.x + half, r.y + 9.0, r.x + half, r.bottom() - 9.0, 1.0, Color::white(0.1));
    }

    // -- page ---------------------------------------------------------------------

    fn has_page(&self) -> bool {
        true
    }

    fn wants_keyboard(&self) -> bool {
        self.tab == 0 && self.wifi.wants_keyboard()
    }

    fn page_height(&self, w: f32) -> f32 {
        let h =
            [self.wifi.page_height(w), self.bt.page_height(w), self.tray.page_height(w), self.mirror.page_height(w)];
        let t = self.pos.clamp(0.0, 3.0);
        let i = (t.floor() as usize).min(2);
        BAR_H + BAR_GAP + h[i] + (h[i + 1] - h[i]) * (t - i as f32)
    }

    fn on_key(&mut self, key: Key, cx: &mut Cx) {
        if self.tab == 0 {
            self.wifi.on_key(key, cx);
        }
    }

    fn draw_page(&mut self, ui: &mut Ui, r: Rect) {
        let want = WANT_TAB.swap(-1, std::sync::atomic::Ordering::Relaxed);
        if (0..=2).contains(&want) {
            self.tab = want as usize;
        }
        // glide toward the selected tab
        let dt = ui.now.saturating_duration_since(self.last).as_secs_f32().min(0.05);
        self.last = ui.now;
        let target = self.tab as f32;
        if crate::ui::look_alcove() {
            // Alcove: the lists settle with a little spring
            self.pos = ui.page_spring(crate::ui::gkey("control-pos", 0), target);
            if self.pos != target {
                ui.fx.layout_changed = true;
            }
        } else if (self.pos - target).abs() < 0.003 {
            self.pos = target;
        } else {
            self.pos += (target - self.pos) * (1.0 - (-dt * 13.0).exp());
            ui.animate();
            ui.fx.layout_changed = true;
        }
        let settled = self.pos == target;

        // --- the two buttons ---------------------------------------------------
        let bar = Rect::new(r.x, r.y, r.w, BAR_H);
        if crate::ui::look_alcove() {
            // capsules; the open one has a soft pill that slides (with a little spring) to the one you pick.
            // Mirror is the fourth tab: the camera opens right here.
            let items =
                [(Icon::Wifi, "Wi-Fi"), (Icon::Bluetooth, "Bluetooth"), (Icon::Grid, "Tray"), (Icon::Camera, "Mirror")];
            let n = if ui.cfg.modules.is_enabled("mirror") { 4 } else { 3 };
            let mut rects = [Rect::new(0.0, 0.0, 0.0, 0.0); 4];
            let mut x = bar.x;
            for (i, (icon, label)) in items.iter().enumerate().take(n) {
                let w = crate::alcove::chip_w(ui, label, Some(*icon)) + 10.0;
                rects[i] = Rect::new(x, bar.y + 4.0, w, 30.0);
                x += w + 8.0;
            }
            let mono = crate::ui::mono_icons();
            if mono {
                let sp = ui.page_spring(crate::ui::gkey("control-pill", 0), self.tab as f32);
                let i0 = (sp.floor().max(0.0) as usize).min(n - 2);
                let k = sp - i0 as f32;
                let (a, b) = (rects[i0], rects[i0 + 1]);
                let pill = Rect::new(a.x + (b.x - a.x) * k, a.y, a.w + (b.w - a.w) * k, a.h);
                ui.p.fill_rounded(pill, pill.h * 0.5, Color::white(0.12));
            }
            for (i, (icon, label)) in items.iter().enumerate().take(n) {
                if crate::alcove::tab_chip_over(ui, rects[i], label, Some(*icon), self.tab == i, mono) {
                    self.tab = i;
                }
            }
        } else {
            // minimal: two quiet labels over a hairline, with one blue beam gliding under the open one
            let half = bar.w / 3.0;
            ui.p.fill_rect(Rect::new(bar.x, bar.bottom() - 1.0, bar.w, 1.0), Color::white(0.07));
            let bx = bar.x + self.pos * half + half * 0.5;
            ui.p.fill_rounded(Rect::new(bx - 22.0, bar.bottom() - 2.5, 44.0, 2.5), 1.25, palette::BLUE);
            for (i, (icon, label)) in
                [(Icon::Wifi, "Wi-Fi"), (Icon::Bluetooth, "Bluetooth"), (Icon::Grid, "Tray")].iter().enumerate()
            {
                let b = Rect::new(bar.x + i as f32 * half, bar.y, half, bar.h);
                if ui.hovered(b) {
                    ui.hot = true;
                }
                let near = (1.0 - (self.pos - i as f32).abs()).clamp(0.0, 1.0);
                let col = palette::TEXT_FAINT.lerp(palette::TEXT, near);
                let st = TextStyle::new(13.0, col).medium();
                let (tw, _) = ui.p.measure(label, &st);
                let x = b.cx() - (16.0 + 8.0 + tw) * 0.5;
                ui.p.icon(*icon, Rect::new(x, b.cy() - 8.0 - 1.0, 16.0, 16.0), col);
                ui.p.text(label, Rect::new(x + 24.0, b.y - 1.0, tw + 4.0, b.h), &st);
                if ui.clicked(b) {
                    self.tab = i;
                }
            }
        }
        // wheel over the buttons: down = next, up = previous
        let last = if crate::ui::look_alcove() && ui.cfg.modules.is_enabled("mirror") { 3 } else { 2 };
        if self.tab > last {
            self.tab = 0;
        }
        let wheel = ui.wheel(bar);
        if wheel < 0.0 {
            self.tab = (self.tab + 1).min(last);
        } else if wheel > 0.0 {
            self.tab = self.tab.saturating_sub(1);
        }
        if self.tab == 2 && self.shown != 2 {
            self.tray.enter();
        }
        self.shown = self.tab;

        // --- the two lists, sliding ------------------------------------------------
        let area = Rect::new(r.x, bar.bottom() + BAR_GAP, r.w, (r.h - BAR_H - BAR_GAP).max(0.0));
        let step = area.w + 28.0;
        ui.p.push_clip(area);
        for i in 0..4usize {
            let d = i as f32 - self.pos;
            let al = crate::ui::look_alcove();
            // Alcove: the lists move up and down and fade, like the pages do
            let off = if al { 0.0 } else { d * step };
            let off_y = if al { d * 30.0 } else { 0.0 };
            if (!al && off.abs() >= area.w) || (al && d.abs() >= 1.0) {
                continue;
            }
            let alpha = ui.p.alpha;
            ui.p.alpha =
                alpha * if al { (1.0 - d.abs()).clamp(0.0, 1.0) } else { 1.0 - 0.85 * d.abs().clamp(0.0, 1.0) };
            let was = ui.interactive;
            // only the visible, settled list reacts to the mouse
            ui.interactive = was && settled && i == self.tab;
            let sub = Rect::new(area.x + off, area.y + off_y, area.w, area.h);
            match i {
                0 => self.wifi.draw_page(ui, sub),
                1 => self.bt.draw_page(ui, sub),
                2 => self.tray.draw_page(ui, sub),
                _ => self.mirror.draw_page(ui, sub),
            }
            ui.interactive = was;
            ui.p.alpha = alpha;
        }
        ui.p.pop_clip();
        if self.tab != 2 {
            super::traylist::clear_tiles();
        }
        // the camera goes off as soon as you settle on another tab
        if settled && self.tab != 3 {
            self.mirror.stop();
        }
    }
}
