//! Global hotkeys from config strings like "Ctrl+Alt+Space".

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId, IsZoomed, PostMessageW,
    ShowWindowAsync, GWL_STYLE, SW_MAXIMIZE, SW_RESTORE, WM_CLOSE, WS_MAXIMIZEBOX,
};

use crate::config::Hotkeys as HotkeyCfg;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Toggle,
    Ai,
    Timer,
    Clipboard,
    PlayPause,
    Dictate,
    Launcher,
    /// The launcher in clipboard mode.
    LauncherClip,
    /// The launcher in Gemini mode.
    LauncherAi,
    /// The launcher as a Run box.
    LauncherRun,
    /// The window switcher (Alt+Tab), forwards.
    LauncherSwitch,
    /// The window switcher, backwards (Alt+Shift+Tab).
    LauncherSwitchBack,
    /// Maximise the window in front, or put it back.
    WindowMax,
    /// Close the window in front.
    WindowClose,
    /// The radial menu of apps around the pointer.
    Radial,
    /// Mission Control: every open window in a grid (Win+Tab).
    Mission,
    /// Pick an area of the screen and ask Siri about it (Win+S).
    Snip,
    /// The microphone Siri (Win+G).
    LauncherVoice,
    /// One of the user's combos (its place in `[combos] items`).
    Combo(usize),
}

const BASE_ID: i32 = 0x4E00;

pub struct Registered {
    pub id: i32,
    pub action: Action,
}

pub fn parse(s: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut mods = MOD_NOREPEAT;
    let mut vk: Option<u32> = None;
    // split on '+' but allow "+" itself as the final key ("Ctrl+Shift++" is unusual; skip)
    for part in s.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        let lower = part.to_ascii_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" | "meta" => mods |= MOD_WIN,
            _ => vk = Some(key_code(&lower)?),
        }
    }
    vk.map(|v| (mods, v))
}

fn key_code(k: &str) -> Option<u32> {
    let named = match k {
        "space" => VK_SPACE,
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "esc" | "escape" => VK_ESCAPE,
        "backspace" => VK_BACK,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "insert" | "ins" => VK_INSERT,
        "delete" | "del" => VK_DELETE,
        "`" | "backtick" => VK_OEM_3,
        "-" | "minus" => VK_OEM_MINUS,
        "=" | "equals" => VK_OEM_PLUS,
        "[" => VK_OEM_4,
        "]" => VK_OEM_6,
        ";" => VK_OEM_1,
        "'" => VK_OEM_7,
        "," | "comma" => VK_OEM_COMMA,
        "." | "period" => VK_OEM_PERIOD,
        "/" | "slash" => VK_OEM_2,
        "\\" | "backslash" => VK_OEM_5,
        "playpause" | "mediaplaypause" => VK_MEDIA_PLAY_PAUSE,
        _ => VIRTUAL_KEY(0),
    };
    if named.0 != 0 {
        return Some(named.0 as u32);
    }
    let b = k.as_bytes();
    if b.len() == 1 && (b[0].is_ascii_alphanumeric()) {
        return Some(b[0].to_ascii_uppercase() as u32);
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(VK_F1.0 as u32 + n - 1);
        }
    }
    None
}

/// Register all configured hotkeys. Returns what succeeded and a list of
/// human-readable failures (bad syntax or already taken by another app).
pub fn register_all(hwnd: HWND, cfg: &HotkeyCfg) -> (Vec<Registered>, Vec<String>) {
    unregister_all(hwnd);
    let mut ok = Vec::new();
    let mut errors = Vec::new();
    let list = [
        (Action::Toggle, &cfg.toggle),
        (Action::Ai, &cfg.ai),
        (Action::Timer, &cfg.timer),
        (Action::Clipboard, &cfg.clipboard),
        (Action::PlayPause, &cfg.play_pause),
        (Action::Dictate, &cfg.dictate),
        (Action::Launcher, &cfg.launcher),
    ];
    for (i, (action, s)) in list.iter().enumerate() {
        if s.trim().is_empty() {
            continue;
        }
        match parse(s) {
            Some((mods, vk)) => {
                let id = BASE_ID + i as i32;
                if unsafe { RegisterHotKey(Some(hwnd), id, mods, vk) }.is_ok() {
                    ok.push(Registered { id, action: *action });
                } else {
                    errors.push(format!("{s} is already in use"));
                }
            }
            None => errors.push(format!("can't parse hotkey \"{s}\"")),
        }
    }
    (ok, errors)
}

pub fn unregister_all(hwnd: HWND) {
    for i in 0..8 {
        unsafe {
            let _ = UnregisterHotKey(Some(hwnd), BASE_ID + i);
        }
    }
    for i in 0..MAX_COMBOS {
        unsafe {
            let _ = UnregisterHotKey(Some(hwnd), COMBO_BASE + i as i32);
        }
    }
}

const COMBO_BASE: i32 = BASE_ID + 32;
const MAX_COMBOS: usize = 24;
const CLIP_ID: i32 = COMBO_BASE + 80;
const AI_ID: i32 = COMBO_BASE + 81;
const MAX_ID: i32 = COMBO_BASE + 82;
const CLOSE_ID: i32 = COMBO_BASE + 83;
const RADIAL_ID: i32 = COMBO_BASE + 84;
const RUN_ID: i32 = COMBO_BASE + 85;
const SWITCH_ID: i32 = COMBO_BASE + 86;
const SWITCH_BACK_ID: i32 = COMBO_BASE + 87;
const MISSION_ID: i32 = COMBO_BASE + 88;
const SNIP_ID: i32 = COMBO_BASE + 89;
const VISUAL_ID: i32 = COMBO_BASE + 91;
const VOICE_ID: i32 = COMBO_BASE + 90;

/// Is this a key combination a combo may use? It needs Ctrl, Alt, Shift or Win (or be an F key), so a
/// combo can't take over a plain letter.
pub fn check_combo(keys: &str) -> Result<(), &'static str> {
    let Some((mods, vk)) = parse(keys) else {
        return Err("Can't read that key combination (try Win+B or Ctrl+Alt+G)");
    };
    let has_mod = mods.0 & (MOD_CONTROL.0 | MOD_ALT.0 | MOD_SHIFT.0 | MOD_WIN.0) != 0;
    let f_key = (VK_F1.0 as u32..=VK_F24.0 as u32).contains(&vk);
    if has_mod || f_key {
        Ok(())
    } else {
        Err("Add Ctrl, Alt, Shift or Win to the keys")
    }
}

/// A combo as it is saved: "keys|what to open|name shown" (the name is optional).
pub fn split_item(item: &str) -> (&str, &str, &str) {
    let mut it = item.splitn(3, '|');
    let keys = it.next().unwrap_or("").trim();
    let target = it.next().unwrap_or("").trim();
    let label = it.next().unwrap_or("").trim();
    (keys, target, label)
}

/// Hand the user's combos to the keyboard hook (`lowkeys`), which sees every key before Windows does.
/// Returns what can be used and what cannot.
/// `own` are the keys of the built-in ones that need the hook: clipboard, Gemini, maximise, close, radial, run, switcher.
pub fn register_combos(hwnd: HWND, items: &[String], own: [&str; 7]) -> (Vec<Registered>, Vec<String>) {
    let mut ok = Vec::new();
    let mut errors = Vec::new();
    let mut table = Vec::new();
    // the launcher's own hotkeys go first: they win when a combo uses the same keys
    for (keys, id, action) in [
        (own[0], CLIP_ID, Action::LauncherClip),
        (own[1], AI_ID, Action::LauncherAi),
        (own[2], MAX_ID, Action::WindowMax),
        (own[3], CLOSE_ID, Action::WindowClose),
        (own[4], RADIAL_ID, Action::Radial),
        (own[5], RUN_ID, Action::LauncherRun),
        (own[6], SWITCH_ID, Action::LauncherSwitch),
    ] {
        let keys = keys.trim();
        if keys.is_empty() {
            continue;
        }
        match check_combo(keys) {
            Ok(()) => {
                if let Some((mods, vk)) = parse(keys) {
                    // Win+G is the listening Siri (the orb): set as the launcher's Siri key it opens listening
                    let action = if id == AI_ID && (mods.0 & 0xF) == MOD_WIN.0 && vk == 0x47 {
                        Action::LauncherVoice
                    } else {
                        action
                    };
                    table.push((mods.0 & 0xF, vk, id));
                    ok.push(Registered { id, action });
                    if id == SWITCH_ID {
                        // the same keys with Shift go the other way round
                        table.push(((mods.0 & 0xF) | MOD_SHIFT.0, vk, SWITCH_BACK_ID));
                        ok.push(Registered { id: SWITCH_BACK_ID, action: Action::LauncherSwitchBack });
                    }
                }
            }
            Err(e) => errors.push(format!("{keys}: {e}")),
        }
    }
    // Win+Tab opens Mission Control (unless one of the keys above already uses it)
    if !table.iter().any(|t| t.0 == MOD_WIN.0 && t.1 == 0x09) {
        table.push((MOD_WIN.0 & 0xF, 0x09u32, MISSION_ID));
        ok.push(Registered { id: MISSION_ID, action: Action::Mission });
    }
    // Win+S: the crosshair for Siri (unless one of the keys above already uses it)
    if !table.iter().any(|t| t.0 == MOD_WIN.0 && t.1 == 0x53) {
        table.push((MOD_WIN.0 & 0xF, 0x53u32, SNIP_ID));
        ok.push(Registered { id: SNIP_ID, action: Action::Snip });
    }
    // Win+Shift+Space: the same (the keys macOS 27 uses), unless one of the keys above already uses them
    if !table.iter().any(|t| t.0 == (MOD_WIN.0 | MOD_SHIFT.0) && t.1 == 0x20) {
        table.push(((MOD_WIN.0 | MOD_SHIFT.0) & 0xF, 0x20u32, VISUAL_ID));
        ok.push(Registered { id: VISUAL_ID, action: Action::Snip });
    }
    // Win+G: Siri listens (unless one of the keys above already uses it); the hook keeps Windows' Game Bar from seeing it
    if !table.iter().any(|t| t.0 == MOD_WIN.0 && t.1 == 0x47) {
        table.push((MOD_WIN.0 & 0xF, 0x47u32, VOICE_ID));
        ok.push(Registered { id: VOICE_ID, action: Action::LauncherVoice });
    }
    for (i, item) in items.iter().take(MAX_COMBOS).enumerate() {
        let keys = split_item(item).0;
        if let Err(e) = check_combo(keys) {
            errors.push(format!("{keys}: {e}"));
            continue;
        }
        let Some((mods, vk)) = parse(keys) else { continue };
        let id = COMBO_BASE + i as i32;
        table.push((mods.0 & 0xF, vk, id));
        ok.push(Registered { id, action: Action::Combo(i) });
    }
    crate::lowkeys::set_combos(hwnd, table);
    (ok, errors)
}

/// Maximise the window in front, or put it back if it already is maximised. Windows that cannot be
/// maximised, the desktop and the taskbar are left alone.
pub fn maximize_active() {
    let Some(hwnd) = active_window() else { return };
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & WS_MAXIMIZEBOX.0 == 0 {
            return;
        }
        let _ = ShowWindowAsync(hwnd, if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
    }
}

/// Close the window in front, the way its close button would.
pub fn close_active() {
    let Some(hwnd) = active_window() else { return };
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// The window in front, unless it is one of ours, the desktop or the taskbar.
fn active_window() -> Option<HWND> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == GetCurrentProcessId() {
            return None;
        }
        let mut class = [0u16; 64];
        let n = (GetClassNameW(hwnd, &mut class).max(0) as usize).min(class.len());
        let name = String::from_utf16_lossy(&class[..n]);
        const SHELL: [&str; 5] =
            ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "Windows.UI.Core.CoreWindow"];
        if SHELL.contains(&name.as_str()) {
            return None;
        }
        Some(hwnd)
    }
}

/// Open what a combo points at: `browser` is the default browser, anything else is opened as typed
/// (an app, file, folder or link; %VARIABLES% work).
pub fn open_target(target: &str, search_url: &str) {
    let t = target.trim();
    if t.is_empty() {
        return;
    }
    if t.eq_ignore_ascii_case("browser") || t.eq_ignore_ascii_case("default browser") {
        // the start page of the search engine opens the default browser
        let site = search_url
            .strip_prefix("https://")
            .or_else(|| search_url.strip_prefix("http://"))
            .and_then(|r| r.split('/').next())
            .filter(|h| !h.is_empty())
            .map_or("https://www.google.com".to_string(), |h| format!("https://{h}"));
        crate::sys::shell_open(&site);
    } else {
        crate::sys::shell_open(&crate::dock::expand_env(t));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let (m, k) = parse("Ctrl+Alt+Space").unwrap();
        assert!(m.contains(MOD_CONTROL) && m.contains(MOD_ALT));
        assert_eq!(k, VK_SPACE.0 as u32);
        assert_eq!(parse("win+shift+n").unwrap().1, b'N' as u32);
        assert_eq!(parse("Alt+F12").unwrap().1, VK_F12.0 as u32);
        assert!(parse("Ctrl+Nope").is_none());
        assert!(parse("").is_none());
    }

    #[test]
    fn combos_need_a_modifier() {
        assert!(check_combo("Win+B").is_ok());
        assert!(check_combo("Ctrl+Alt+G").is_ok());
        assert!(check_combo("F9").is_ok());
        assert!(check_combo("B").is_err());
        assert!(check_combo("Win+Nope").is_err());
    }
}
