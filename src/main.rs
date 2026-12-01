use lo::{engine, keep, wasapi};
use std::process::Command;
use std::time::{Duration, Instant};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let num = |i: usize, d: f64| a.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(d);
    wasapi::init();
    match a.first().map(String::as_str) {
        Some("run") => {
            keep::recover();
            let me = std::process::id();
            wasapi::high_priority();
            let _ = Command::new(std::env::current_exe().unwrap()).args(["watch", &me.to_string()]).spawn();
            let keeper = std::sync::Arc::new(keep::Keeper::new(true));
            let b = match engine::Boost::start(num(1, 0.0) as u32, num(2, 2.0) as f32, num(4, 0.98) as f32, keeper.clone()) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
            };
            println!("engine up, pid {me}, app {}, sessions {}", b.pid, b.shared.keeper.held.lock().unwrap().len());
            let t = Instant::now();
            let mut report = 60.0;
            let secs = num(3, 1e9);
            while t.elapsed().as_secs_f64() < secs && !b.shared.gone.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
                if t.elapsed().as_secs_f64() > report {
                    println!("t={report:.0}s {} phase {:?} swaps {} cpu {:.2}%", b.shared.stats, b.shared.timing.phase(), b.shared.timing.swaps.load(std::sync::atomic::Ordering::Relaxed), 100.0 * wasapi::cpu_seconds() / t.elapsed().as_secs_f64());
                    report += 300.0;
                }
            }
            println!("end: {} phase {:?} swaps {} cpu {:.2}%", b.shared.stats, b.shared.timing.phase(), b.shared.timing.swaps.load(std::sync::atomic::Ordering::Relaxed), 100.0 * wasapi::cpu_seconds() / t.elapsed().as_secs_f64());
            b.stop();
        }
        Some("watch") => keep::watchdog(num(1, 0.0) as u32),
        Some("guard") => println!("guard repairs {}", keep::guard(num(1, 1e12))),
        Some("fix") => println!("repaired {}", keep::recover() + keep::sweep(&wasapi::sessions())),
        Some("list") => {
            let p = wasapi::processes();
            for s in wasapi::sessions() {
                let n = p.iter().find(|x| x.pid == s.pid).map_or("?", |x| &x.exe);
                println!("{:>6} {:<28} {} {:?}", s.pid, n, if s.active() { "playing" } else { "idle   " }, s.channels());
            }
        }
        _ => println!("lo run <pid> <gain> [seconds] [ceiling] | guard | fix | list"),
    }
}
