//! Hot corners, as on a Mac: rest the pointer in a corner of the main screen and something happens (Mission
//! Control, the desktop, the notifications, the lock screen or Spotlight). Each corner is chosen in Settings → Look.
//!
//! A small thread looks at the pointer 20 times a second (a very cheap call) and only when at least one corner is in
//! use; it posts the app a message once the pointer has rested in a corner for a moment, and fires once per visit.

use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering::Relaxed};
use std::sync::Once;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_D,
    VK_LWIN, VK_N,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, PostMessageW, SM_CXSCREEN, SM_CYSCREEN, WM_APP,
};

use crate::hotkeys::Action;

/// The message the watcher posts to the app: wparam = what the corner does (see `NAMES`).
pub const WM_CORNER: u32 = WM_APP + 0x3C1;

/// What a corner can do, as written in the settings: nothing, Mission Control, show the desktop, the notifications,
/// lock the screen, Spotlight.
const NAMES: [&str; 6] = ["off", "mission", "desktop", "notifications", "lock", "spotlight"];

/// Top left, top right, bottom left, bottom right (an index into `NAMES`).
static ACTS: [AtomicU8; 4] = [AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0)];
static APP: AtomicIsize = AtomicIsize::new(0);
static WATCH: Once = Once::new();

fn code(s: &str) -> u8 {
    NAMES.iter().position(|n| n.eq_ignore_ascii_case(s.trim())).unwrap_or(0) as u8
}

/// Takes the corners from the settings (called at start and whenever the settings change).
pub fn configure(app: HWND, m: &crate::config::MenubarCfg) {
    for (i, s) in [&m.corner_tl, &m.corner_tr, &m.corner_bl, &m.corner_br].into_iter().enumerate() {
        ACTS[i].store(code(s), Relaxed);
    }
    APP.store(app.0 as isize, Relaxed);
    if ACTS.iter().any(|a| a.load(Relaxed) != 0) {
        WATCH.call_once(|| {
            let _ = std::thread::Builder::new().name("hot-corners".into()).spawn(watch);
        });
    }
}

fn watch() {
    let mut inside: Option<usize> = None;
    let mut rest = 0u32;
    let mut fired = false;
    loop {
        // every corner off: look only now and then (the settings may turn one on)
        let idle = ACTS.iter().all(|a| a.load(Relaxed) == 0);
        std::thread::sleep(Duration::from_millis(if idle { 600 } else { 50 }));
        if idle {
            inside = None;
            continue;
        }
        let mut p = POINT::default();
        if unsafe { GetCursorPos(&mut p) }.is_err() {
            continue;
        }
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let (l, t, r, b) = (p.x <= 1, p.y <= 1, p.x >= w - 2, p.y >= h - 2);
        let corner = if l && t {
            Some(0)
        } else if r && t {
            Some(1)
        } else if l && b {
            Some(2)
        } else if r && b {
            Some(3)
        } else {
            None
        };
        if corner != inside {
            inside = corner;
            rest = 0;
            fired = false;
            continue;
        }
        let Some(c) = corner else { continue };
        rest += 1;
        // a short rest in the corner (about 0.15 s): passing over it on the way to the menu bar does nothing
        if !fired && rest >= 3 {
            fired = true;
            let act = ACTS[c].load(Relaxed);
            let app = APP.load(Relaxed);
            if act != 0 && app != 0 {
                unsafe {
                    let _ = PostMessageW(Some(HWND(app as *mut _)), WM_CORNER, WPARAM(act as usize), LPARAM(0));
                }
            }
        }
    }
}

/// Does what a corner asks for: Mission Control and Spotlight are the app's own (returned for it to run); the
/// desktop, the notifications and the lock screen are Windows' and are done here.
pub fn act(what: usize) -> Option<Action> {
    match what {
        1 => Some(Action::Mission),
        5 => Some(Action::Launcher),
        2 => {
            press(&[VK_LWIN, VK_D]);
            None
        }
        3 => {
            press(&[VK_LWIN, VK_N]);
            None
        }
        4 => {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("rundll32.exe")
                .args(["user32.dll,LockWorkStation"])
                .creation_flags(0x0800_0000)
                .spawn();
            None
        }
        _ => None,
    }
}

/// Presses the keys together, then lets them go in the other order.
fn press(keys: &[VIRTUAL_KEY]) {
    let key = |vk: VIRTUAL_KEY, up: bool| INPUT {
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
    };
    let mut inputs: Vec<INPUT> = keys.iter().map(|&k| key(k, false)).collect();
    inputs.extend(keys.iter().rev().map(|&k| key(k, true)));
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}
