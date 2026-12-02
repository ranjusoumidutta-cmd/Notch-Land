//! Dynamic Notch — a MacBook-style notch / desktop island for Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(unreachable_patterns)]

mod alcove;
mod anim;
mod app;
mod bloom;
mod bus;
mod claude;
mod clipbar;
mod cliphist;
mod config;
mod corners;
mod desk;
mod dock;
mod genie;
mod gfx;
mod glasscap;
mod haptic;
mod host;
mod hotkeys;
mod ipc;
mod launcher;
mod lowkeys;
mod menubar;
mod mission;
mod modules;
mod pacer;
mod pods3d;
mod procs;
mod radial;
mod refract;
mod remind;
mod settings_win;
mod snip;
mod switcher;
mod sys;
mod taskbar;
mod toasts;
mod touchpad;
mod tray;
mod tuna;
mod ui;
mod updater;
mod util;
mod window;

use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_SINGLETHREADED};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

use crate::config::LoadResult;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help" | "help" | "/?")) {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        println!("{}", ipc::HELP);
        return;
    }

    // Hook mode: forward to a running notch, never start one.
    if args.first().is_some_and(|a| a.eq_ignore_ascii_case("claude")) {
        claude::run(&args[1..]);
        return;
    }

    let instance = match ipc::acquire_single_instance() {
        Some(h) => Some(h),
        None => {
            // Already running: hand our command line to the existing instance.
            let cmd = if args.is_empty() { vec!["expand".to_string()] } else { args.clone() };
            if ipc::send_to_running(&cmd) || !args.is_empty() {
                return;
            }
            // (a copy is still closing: its window is gone but it has not ended yet, as right after an update;
            // wait for it instead of giving up without a word)
            let mut got = None;
            for _ in 0..50 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if let Some(h) = ipc::acquire_single_instance() {
                    got = Some(h);
                    break;
                }
            }
            got
        }
    };
    let Some(_instance) = instance else {
        util::log_init();
        log!("start: another copy of Dynamic Notch is still running and does not answer, so this one did not start");
        return;
    };

    util::log_init();
    log!("Dynamic Notch {} starting", env!("CARGO_PKG_VERSION"));
    updater::tidy();
    std::panic::set_hook(Box::new(|info| {
        log!("PANIC: {info}");
    }));

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = RoInitialize(RO_INIT_SINGLETHREADED);
    }

    let cfg = match config::load() {
        LoadResult::Ok(c) => c,
        LoadResult::Invalid(e) => {
            log!("config error, using defaults: {e}");
            config::Config::default()
        }
    };

    if let Err(e) = run(cfg, args) {
        log!("fatal: {e}");
        let msg = util::wide(&format!("Dynamic Notch failed to start:\n\n{e}"));
        unsafe {
            MessageBoxW(
                None,
                windows::core::PCWSTR(msg.as_ptr()),
                windows::core::w!("Dynamic Notch"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

fn run(cfg: config::Config, args: Vec<String>) -> windows::core::Result<()> {
    taskbar::recover_taskbar();
    let hwnd = window::create()?;
    let app = app::App::new(hwnd, cfg)?;
    window::APP.with(|a| *a.borrow_mut() = Some(app));
    window::with_app(|a| a.start());
    if !args.is_empty() {
        window::with_app(|a| a.on_ipc(args));
    }
    window::run_message_loop();
    // (whatever happens while it closes, it is gone within three seconds, so an update or a new start never finds it
    // half closed)
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        std::process::exit(0);
    });
    // Windows' own minimize animation back as it was
    genie::shutdown();
    window::APP.with(|a| drop(a.borrow_mut().take()));
    Ok(())
}
