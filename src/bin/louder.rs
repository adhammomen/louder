#![windows_subsystem = "windows"]
//! The program people start.
use eframe::egui::{Theme, ViewportBuilder};
use lo::board::Board;
use lo::{keep, login, tray, wasapi, window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

fn main() -> eframe::Result {
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a.first().map(String::as_str) {
        Some("watch") => {
            wasapi::init();
            keep::watchdog(a.get(1).and_then(|x| x.parse().ok()).unwrap_or(0));
            return Ok(());
        }
        Some("fix") => {
            wasapi::init();
            let _ = keep::recover() + keep::sweep(&wasapi::sessions());
            return Ok(());
        }
        _ => {}
    }
    // Started by Windows at sign-in: no window.
    let quiet = a.first().is_some_and(|x| x == "quiet") || login::started_by_windows();
    if !tray::only_one(quiet) {
        return Ok(());
    }
    login::repair();
    wasapi::high_priority();
    if let Ok(me) = std::env::current_exe() {
        let _ = std::process::Command::new(me).args(["watch", &std::process::id().to_string()]).spawn();
    }
    let board = Board::open(Some(keep::journal_dir().join("settings.txt")));
    let b = board.clone();
    let worker = wasapi::named("board", move || b.run());
    let (f, e) = (board.clone(), board.clone());
    tray::start(tray::Acts {
        fix: Box::new(move || window::fix(&f)),
        end: Box::new(move || {
            e.stop.store(true, SeqCst);
            let t = Instant::now();
            while !e.ended.load(SeqCst) && t.elapsed() < Duration::from_secs(4) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }),
    });
    if quiet {
        tray::start_hidden();
    }
    let opt = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("Louder")
            .with_inner_size([440.0, 560.0])
            .with_min_inner_size([340.0, 260.0])
            .with_visible(!quiet),
        ..Default::default()
    };
    eframe::run_native(
        "Louder",
        opt,
        Box::new(move |cc| {
            window::fonts(&cc.egui_ctx);
            if let Ok(h) = cc.window_handle()
                && let RawWindowHandle::Win32(h) = h.as_raw()
            {
                tray::main_window(h.hwnd.get());
            }
            match std::env::var("LO_THEME").as_deref() {
                Ok("dark") => cc.egui_ctx.set_theme(Theme::Dark),
                Ok("light") => cc.egui_ctx.set_theme(Theme::Light),
                _ => {}
            }
            Ok(Box::new(window::Win::new(board, Some(worker))))
        }),
    )
}

