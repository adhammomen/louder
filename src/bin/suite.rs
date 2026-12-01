//! Tests against real Windows audio. Every signal is at -66 dBFS and the output is capped at 2%, so nothing is heard.
use lo::{keep, wasapi::*};
use std::io::Write as _;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::*;
use windows::core::*;

const AMP: f64 = 0.0005;

fn ms(n: u64) {
    std::thread::sleep(Duration::from_millis(n));
}

/// The test note. Half a cycle is left over in 10 ms, so a block in the wrong place cannot hide.
const HZ: f64 = 1050.0;

/// A pretend app: plays a tone or noise. `two` opens a second session half way; `rate` pretends its clock is wrong.
fn source(kind: &str, secs: f64, two: bool) {
    let mut r = Render::new(None, None).unwrap();
    let mut r2: Option<Render> = None;
    let mut rest = 0.0;
    let (mut n, mut n2, mut seed) = (0u64, 0u64, 88172645463325252u64);
    r.start().unwrap();
    let t = Instant::now();
    let tau = 2.0 * std::f64::consts::PI;
    while t.elapsed().as_secs_f64() < secs {
        // Stops for a moment every three seconds, the way a player does between two files.
        if kind == "pauses" && t.elapsed().as_secs_f64() > rest + 3.0 {
            ms(60);
            let _ = r.stop();
            drop(r);
            ms(40);
            r = Render::new(None, None).unwrap();
            let _ = r.start();
            rest = t.elapsed().as_secs_f64();
        }
        let k = r.size - r.pad().unwrap_or(0);
        let x: Vec<[f32; 2]> = (0..k)
            .map(|i| {
                let v = if kind == "noise" {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    AMP * (seed as f64 / u64::MAX as f64 * 2.0 - 1.0)
                } else {
                    AMP * (tau * HZ * ((n + i as u64) % 48000) as f64 / 48000.0).sin()
                };
                [v as f32; 2]
            })
            .collect();
        let _ = r.write(&x);
        n += k as u64;
        if two && r2.is_none() && t.elapsed().as_secs_f64() > secs / 2.0 {
            let q = Render::new(None, Some(&GUID::from_u128(now() as u128 | 0x4000_8000 << 64))).unwrap();
            q.start().unwrap();
            r2 = Some(q);
        }
        if let Some(q) = &r2 {
            let k = q.size - q.pad().unwrap_or(0);
            let x: Vec<[f32; 2]> =
                (0..k).map(|i| [(AMP * (tau * 1700.0 * ((n2 + i as u64) % 48000) as f64 / 48000.0).sin()) as f32; 2]).collect();
            let _ = q.write(&x);
            n2 += k as u64;
        }
        ms(5);
    }
}

/// Records everything that goes to the default device.
fn record_device(t: u64) -> Vec<f32> {
    use windows::Win32::System::Com::*;
    unsafe {
        let c: IAudioClient = default_endpoint().unwrap().1.Activate(CLSCTX_ALL, None).unwrap();
        let f = WAVEFORMATEX { wFormatTag: 3, nChannels: 2, nSamplesPerSec: 48000, nAvgBytesPerSec: 384000, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
        let fl = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
        c.Initialize(AUDCLNT_SHAREMODE_SHARED, fl, 10_000_000, 0, &f, None).unwrap();
        let cap: IAudioCaptureClient = c.GetService().unwrap();
        c.Start().unwrap();
        let (begin, mut out) = (Instant::now(), vec![]);
        while begin.elapsed() < Duration::from_millis(t) {
            ms(5);
            while cap.GetNextPacketSize().unwrap_or(0) > 0 {
                let (mut p, mut n, mut fl) = (std::ptr::null_mut(), 0u32, 0u32);
                cap.GetBuffer(&mut p, &mut n, &mut fl, None, None).unwrap();
                if fl & 2 != 0 || p.is_null() {
                    out.resize(out.len() + n as usize, 0.0);
                } else {
                    out.extend(std::slice::from_raw_parts(p as *const [f32; 2], n as usize).iter().map(|v| v[0]));
                }
                cap.ReleaseBuffer(n).unwrap();
            }
        }
        out
    }
}

/// Records what a process plays.
struct Rec {
    stop: Arc<AtomicBool>,
    th: std::thread::JoinHandle<(u64, Vec<f32>)>,
}
impl Rec {
    fn new(pid: u32) -> Rec {
        let stop = Arc::new(AtomicBool::new(false));
        let (s, (tx, rx)) = (stop.clone(), std::sync::mpsc::channel());
        let th = std::thread::spawn(move || {
            init();
            pro_audio();
            let l = Loopback::new(pid).unwrap();
            tx.send(()).unwrap();
            let (mut q0, mut out, mut b) = (0, Vec::<f32>::new(), Vec::new());
            while !s.load(SeqCst) {
                l.wait(20);
                loop {
                    b.clear();
                    let Ok(Some((_, q))) = l.read(&mut b) else { break };
                    if q0 == 0 {
                        q0 = q;
                    }
                    let want = ((q - q0) as f64 * 0.0048 + 0.5) as usize;
                    while out.len() + 240 < want {
                        out.push(0.0);
                    }
                    out.extend(b.iter().map(|v| v[0]));
                }
            }
            (q0, out)
        });
        let _ = rx.recv_timeout(Duration::from_secs(8));
        Rec { stop, th }
    }
    fn end(self) -> (u64, Vec<f32>) {
        self.stop.store(true, SeqCst);
        self.th.join().unwrap()
    }
}

fn record(pid: u32, t: u64) -> Vec<f32> {
    let r = Rec::new(pid);
    ms(t);
    r.end().1
}

/// Amplitude of the tone and signal to everything else. Finds the exact pitch first: drift steering moves it slightly.
fn tone(x: &[f32], f: f64) -> (f64, f64) {
    let x = &x[x.len() / 4..];
    let n = x.len() / 4800 * 4800;
    if n < 9600 {
        return (0.0, 0.0);
    }
    let fit = |w: f64| {
        let (mut cc, mut ss, mut cs, mut cy, mut sy, mut yy) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, y) in x[..n].iter().enumerate() {
            let (s, c) = (w * i as f64).sin_cos();
            let y = *y as f64;
            cc += c * c;
            ss += s * s;
            cs += c * s;
            cy += c * y;
            sy += s * y;
            yy += y * y;
        }
        let det = cc * ss - cs * cs;
        let (a, b) = ((cy * ss - sy * cs) / det, (sy * cc - cy * cs) / det);
        (a, b, (yy - a * cy - b * sy).max(0.0))
    };
    let w0 = 2.0 * std::f64::consts::PI * f / 48000.0;
    // A coarse search first: starting up may steer the pitch by up to 1200 millionths.
    let best = (-30..=30).map(|k| w0 * (1.0 + k as f64 * 5e-5)).min_by(|a, b| fit(*a).2.total_cmp(&fit(*b).2)).unwrap();
    let (mut lo, mut hi) = (best - w0 * 6e-5, best + w0 * 6e-5);
    for _ in 0..40 {
        let (a, b) = (lo + (hi - lo) / 3.0, hi - (hi - lo) / 3.0);
        if fit(a).2 < fit(b).2 { hi = b } else { lo = a }
    }
    let (a, b, e) = fit((lo + hi) / 2.0);
    let p = (a * a + b * b) / 2.0 * n as f64;
    ((a * a + b * b).sqrt(), 10.0 * (p / (e + 1e-30)).log10())
}

/// Places where a pure tone jumps or stops: what an ear hears as a click. Returns (clicks, frames).
struct Clicks {
    a: f64,
    b: f64,
    c: f64,
    skip: u32,
    pub n: u64,
    pub clicks: u64,
    pub when: Vec<f64>,
}
impl Clicks {
    fn new(f: f64) -> Clicks {
        let c = 2.0 * (2.0 * std::f64::consts::PI * f / 48000.0).cos();
        Clicks { a: 0.0, b: 0.0, c, skip: 48000, n: 0, clicks: 0, when: vec![] }
    }
    fn feed(&mut self, y: f64, amp: f64) {
        let e = (y - self.c * self.b + self.a).abs();
        self.a = self.b;
        self.b = y;
        self.n += 1;
        if self.skip > 0 {
            self.skip -= 1;
        } else if e > amp * 4e-4 {
            self.clicks += 1;
            self.when.push(self.n as f64 / 48000.0);
            self.skip = 4800;
        }
    }
}

fn me() -> String {
    std::env::current_exe().unwrap().to_string_lossy().into_owned()
}
fn lo_exe() -> String {
    std::env::current_exe().unwrap().with_file_name("lo.exe").to_string_lossy().into_owned()
}
fn src(kind: &str, secs: f64, two: bool) -> Child {
    let c = Command::new(me()).args(["src", kind, &secs.to_string(), if two { "two" } else { "" }]).spawn().unwrap();
    ms(1000);
    c
}
fn eng(pid: u32, gain: f64, secs: f64) -> Child {
    let a = ["run".to_string(), pid.to_string(), gain.to_string(), secs.to_string(), "0.02".to_string()];
    Command::new(lo_exe()).args(a).stdout(Stdio::piped()).spawn().unwrap()
}
fn finish(mut c: Child) -> String {
    let o = c.stdout.take();
    let _ = c.wait();
    let mut s = String::new();
    if let Some(mut o) = o {
        use std::io::Read;
        let _ = o.read_to_string(&mut s);
    }
    s.lines().last().unwrap_or("").to_string()
}
fn kill(mut c: Child) {
    let _ = c.kill();
    let _ = c.wait();
}
fn vol(pid: u32) -> f32 {
    let t = tree(pid);
    let v: Vec<f32> = sessions().iter().filter(|s| t.contains(&s.pid)).flat_map(|s| s.channels()).collect();
    if v.is_empty() { -1.0 } else { v.into_iter().fold(1.0, f32::min) }
}
fn up(pid: u32) {
    for s in sessions() {
        if s.pid == pid {
            s.set_channels(&vec![1.0; s.channels().len()]);
        }
    }
}
fn wait_up(pid: u32, max: u64) -> u64 {
    let t = Instant::now();
    while vol(pid) < 0.9 && (t.elapsed().as_millis() as u64) < max {
        ms(3);
    }
    t.elapsed().as_millis() as u64
}
fn killall() {
    let m = std::process::id();
    for p in processes() {
        if p.exe == "lo.exe" && p.pid != m {
            let _ = Command::new("taskkill").args(["/F", "/PID", &p.pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}
fn slider(pid: u32, v: f32) {
    unsafe {
        for (_, d) in endpoints().unwrap() {
            let e = manager(&d).unwrap().GetSessionEnumerator().unwrap();
            for i in 0..e.GetCount().unwrap() {
                let c: IAudioSessionControl2 = e.GetSession(i).unwrap().cast().unwrap();
                if c.GetProcessId() == Ok(pid) {
                    let _ = c.cast::<ISimpleAudioVolume>().unwrap().SetMasterVolume(v, std::ptr::null());
                }
            }
        }
    }
}
fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0.0, |m, v| m.max(v.abs()))
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let num = |i: usize, d: f64| a.get(i).and_then(|x| x.parse().ok()).unwrap_or(d);
    init();
    match a.first().map(String::as_str) {
        Some("src") => return source(&a[1], num(2, 10.0), a.get(3).is_some_and(|x| x == "two")),
        Some("hear") => {
            let x = record(num(1, 0.0) as u32, 2000);
            println!("{} samples, peak {:.6}, {:?}", x.len(), peak(&x), tone(&x, HZ));
            let d = record_device(1500);
            println!("device: peak {:.6}, {:?}", peak(&d), tone(&d, HZ));
            return;
        }
        Some("special") => return special(&a[1], num(2, 10.0), num(3, 0.0)),
        Some("watch") => return watch(num(1, 60.0), num(2, 2.0), &a[3], &a[4..]),
        Some("app") => return app(&a[1], &a[2..]),
        Some("soak") => return soak(num(1, 60.0), a.get(2).is_some_and(|x| x == "busy"), num(3, 2.0)),
        _ => {}
    }
    let only = a.first().cloned().unwrap_or_default();
    let on = |t: &str| only.is_empty() || only.split(',').any(|x| x == t);
    let say = |s: String| {
        println!("{s}");
        let _ = std::io::stdout().flush();
    };

    let s = src("tone", 8.0, false);
    slider(s.id(), 1.0);
    up(s.id());
    ms(300);
    let (base, snr) = tone(&record(s.id(), 1500), HZ);
    assert!(snr > 100.0, "the reference recording is not clean, run again");
    say(format!("untouched: {base:.4e} (sent {AMP:.4e}), {snr:.1} dB, volume {}", vol(s.id())));
    kill(s);
    ms(600);

    if on("gain") {
        for g in [1.0, 2.0, 4.0, 8.0] {
            let s = src("tone", 20.0, false);
            let e = eng(s.id(), g, 7.0);
            ms(3500);
            let (ro, ra) = (Rec::new(e.id()), Rec::new(s.id()));
            ms(2500);
            let (ao, so) = tone(&ro.end().1, HZ);
            let (al, _) = tone(&ra.end().1, HZ);
            let last = finish(e);
            say(format!("gain {g}: x{:.4}, {so:.1} dB clean, original {:.1} dB below, after stop {} | {last}", ao / base, 20.0 * (ao / al).log10(), vol(s.id())));
            kill(s);
            ms(600);
        }
    }
    if on("delay") {
        // Measured in what goes to the speakers: the app's faint original and the engine's copy are both in there. A tap
        // on one process is useless for this, it can be a whole period off. Boosting by a tenth keeps the engine from
        // drowning the app, and the delay does not depend on the gain.
        let delay = || {
            let x = record_device(2200);
            // Other sound on the computer drowns both.
            if peak(&x) > 1e-3 {
                return None;
            }
            let x: Vec<f32> = x[9600..].to_vec();
            let best = (240usize..6000)
                .map(|lag| {
                    let v: f64 = (0..x.len() - 6000).map(|i| x[i] as f64 * x[i + lag] as f64).sum();
                    (v, lag)
                })
                .fold((0.0, 0), |m, x| if x.0 > m.0 { x } else { m });
            Some(best.1 as f64 / 48.0)
        };
        let (mut all, mut what, mut tries) = (vec![], String::new(), 0);
        while all.len() < 16 && tries < 60 {
            tries += 1;
            let s = src("noise", 90.0, false);
            let mut e = eng(s.id(), 0.1, 60.0);
            ms(3500);
            match delay() {
                Some(d) if d > 44.5 => {
                    // It has to come down by itself.
                    ms(44_000);
                    let d2 = delay();
                    what = finish(e);
                    println!("{d:.1} ms at first, later {d2:?}; {what}");
                    all.push(d);
                }
                d => {
                    all.extend(d);
                    let _ = e.kill();
                    let _ = e.wait();
                }
            }
            kill(s);
            ms(600);
        }
        if tries > 16 {
            println!("{} starts left out: other sound was playing", tries - all.len());
        }
        say(format!("added delay at each of 16 starts: {}", all.iter().map(|v| format!("{v:.1}")).collect::<Vec<_>>().join(" ")));
        say(what);
    }
    if on("pause") {
        let s = src("pauses", 100.0, false);
        let e = eng(s.id(), 2.0, 80.0);
        let last = finish(e);
        say(format!("stopped and started every three seconds, after stop {} | {last}", vol(s.id())));
        kill(s);
        ms(600);
    }
    if on("kill") {
        let mut worst = 0;
        for _ in 0..10 {
            let s = src("tone", 30.0, false);
            let e = eng(s.id(), 2.0, 60.0);
            ms(1800);
            let before = vol(s.id());
            kill(e);
            let t = wait_up(s.id(), 10000);
            worst = worst.max(t);
            if !keep::down(before) || vol(s.id()) < 0.9 {
                say(format!("  FAILED: boosted at {before}, after {}", vol(s.id())));
            }
            kill(s);
            ms(600);
        }
        say(format!("engine killed 10 times: slowest return {worst} ms"));
    }
    if on("close") {
        let g = Command::new(lo_exe()).args(["guard", "900"]).stdout(Stdio::null()).spawn().unwrap();
        let (mut bad, mut worst) = (0, 0);
        for z in 0..25u64 {
            let s = src("tone", 60.0, false);
            let e = eng(s.id(), 2.0, 60.0);
            ms(1200 + z % 5 * 200);
            if z % 3 == 2 {
                let keepid = g.id();
                for p in processes() {
                    if p.exe == "lo.exe" && p.pid != keepid {
                        let _ = Command::new("taskkill").args(["/F", "/PID", &p.pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
                    }
                }
            }
            kill(s);
            let last = finish(e);
            let _ = last;
            ms(300 + z % 4 * 700);
            let s = Command::new(me()).args(["src", "tone", "10"]).spawn().unwrap();
            let t0 = Instant::now();
            while vol(s.id()) < 0.0 && t0.elapsed().as_millis() < 3000 {
                ms(2);
            }
            let t = wait_up(s.id(), 4000);
            worst = worst.max(t);
            if vol(s.id()) < 0.9 {
                bad += 1;
                say(format!("  FAILED run {z}: {}", vol(s.id())));
            }
            kill(s);
            ms(500);
        }
        kill(g);
        say(format!("closed while boosted and reopened, 25 times: {bad} stuck, slowest return {worst} ms"));
    }
    if on("drag") {
        let s = src("tone", 60.0, false);
        let e = eng(s.id(), 2.0, 18.0);
        ms(2500);
        let r = Rec::new(e.id());
        let mut seed = 12345u64;
        for _ in 0..30 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ms(300 + (seed >> 40) % 120);
            slider(s.id(), 0.05 + 0.95 * ((seed >> 33) as f32 / (1u64 << 31) as f32));
        }
        ms(600);
        let x = r.end().1;
        say(format!("slider dragged 30 times: loudest {:.2} times what is expected", peak(&x) as f64 / (AMP * 2.0)));
        slider(s.id(), 1.0);
        kill(e);
        kill(s);
        ms(600);
    }
    if on("stream") {
        let mut w = 0.0f64;
        for _ in 0..20 {
            let s = src("tone", 6.0, true);
            let e = eng(s.id(), 2.0, 4.6);
            ms(1200);
            let r = Rec::new(e.id());
            ms(2800);
            w = w.max(peak(&r.end().1) as f64);
            finish(e);
            kill(s);
        }
        say(format!("new stream while boosted, 20 times: loudest {:.2} times both streams together", w / (AMP * 4.0)));
    }
    if on("reset") {
        // Something else puts the app back to full while it is boosted: must be muted, never amplified.
        let mut w = 0.0f64;
        let s = src("tone", 60.0, false);
        let e = eng(s.id(), 2.0, 40.0);
        ms(2500);
        let r = Rec::new(e.id());
        for _ in 0..20 {
            up(s.id());
            ms(500);
        }
        w = w.max(peak(&r.end().1) as f64);
        say(format!("volume reset by another program 20 times: loudest {:.2} times what is expected, now {}", w / (AMP * 2.0), vol(s.id())));
        kill(e);
        kill(s);
        ms(600);
    }
    if on("power") {
        let s = src("tone", 60.0, false);
        let _e = eng(s.id(), 2.0, 60.0);
        ms(2500);
        killall();
        kill(s);
        ms(1500);
        let s = src("tone", 20.0, false);
        let v = vol(s.id());
        let _ = Command::new(lo_exe()).arg("fix").stdout(Stdio::null()).status();
        say(format!("everything killed at once: next launch {v}, after our repair {}", vol(s.id())));
        kill(s);
    }
    if on("two") {
        two(&say);
    }
    if on("call") {
        // Windows lets nobody hear a call. Then it must not be turned down either.
        let call = |late: f64, kind: &str| {
            let a = ["special".to_string(), kind.to_string(), "14".to_string(), late.to_string()];
            let c = Command::new(me()).args(a).stdout(Stdio::null()).spawn().unwrap();
            ms(1500);
            c
        };
        for (late, what) in [(0.0, "a call in progress"), (4.0, "a call that starts while boosted")] {
            let s = call(late, "comm");
            let e = eng(s.id(), 2.0, 8.0);
            let t = Instant::now();
            let mut quiet = 0.0;
            while t.elapsed().as_secs_f64() < 7.0 {
                let heard = sessions().iter().any(|x| x.pid == s.id() && x.peak() > 1e-4);
                if heard && keep::down(vol(s.id())) {
                    quiet += 0.05;
                }
                ms(50);
            }
            say(format!("{what}: silenced for {quiet:.2} s, then {}", vol(s.id())));
            finish(e);
            kill(s);
            ms(500);
        }
        let s = call(0.0, "media");
        let e = eng(s.id(), 2.0, 6.0);
        ms(4000);
        say(format!("the same program playing media: {}", vol(s.id())));
        finish(e);
        kill(s);
        ms(500);
    }
    if on("short") {
        soak(60.0, false, 2.0);
    }
    if on("busy") {
        soak(120.0, true, 2.0);
    }
    say("DONE".into());
}

/// Listens to the engine's output the whole time and counts every click.
fn soak(secs: f64, busy: bool, gain: f64) {
    let s = src("tone", secs + 60.0, false);
    up(s.id());
    let e = eng(s.id(), gain, secs + 12.0);
    let epid = e.id();
    ms(4000);
    let go = Arc::new(AtomicBool::new(true));
    let mut burn = vec![];
    if busy {
        for _ in 0..std::thread::available_parallelism().unwrap().get() {
            let g = go.clone();
            burn.push(std::thread::spawn(move || {
                let mut z = 1.0f64;
                while g.load(Relaxed) {
                    z = (z + 1.0).sqrt();
                }
                z
            }));
        }
    }
    let gaps = Arc::new(AtomicU64::new(0));
    let listen = |pid: u32, amp: f64| {
        let state = Arc::new(Mutex::new(Clicks::new(HZ)));
        let (st, gp, g2) = (state.clone(), gaps.clone(), go.clone());
        let th = std::thread::spawn(move || {
            init();
            pro_audio();
            let l = Loopback::new(pid).unwrap();
            let mut b = Vec::with_capacity(9600);
            let mut first = true;
            while g2.load(Relaxed) {
                l.wait(20);
                loop {
                    b.clear();
                    let Ok(Some((fl, _))) = l.read(&mut b) else { break };
                    if fl & 1 != 0 && !first {
                        gp.fetch_add(1, Relaxed);
                    }
                    first = false;
                    let mut c = st.lock().unwrap();
                    for v in &b {
                        c.feed(v[0] as f64, amp);
                    }
                }
            }
        });
        (state, th)
    };
    let (state, th) = listen(epid, AMP * gain);
    let (own, th2) = listen(s.id(), AMP * keep::ATT as f64);
    let t = Instant::now();
    let mut next = 60.0;
    while t.elapsed().as_secs_f64() < secs {
        ms(200);
        if t.elapsed().as_secs_f64() > next {
            let c = state.lock().unwrap();
            println!("t={:.0}s heard {:.0}s clicks {} at {:?}, the app's own {} (recorder gaps {})", next, c.n as f64 / 48000.0, c.clicks, c.when.iter().rev().take(5).map(|x| x.round()).collect::<Vec<_>>(), own.lock().unwrap().clicks, gaps.load(Relaxed));
            let _ = std::io::stdout().flush();
            next += if secs > 1000.0 { 300.0 } else { 60.0 };
        }
    }
    go.store(false, SeqCst);
    let _ = th.join();
    let _ = th2.join();
    for b in burn {
        let _ = b.join();
    }
    {
        let c = state.lock().unwrap();
        println!("soak {secs:.0}s{}: heard {:.0}s, clicks {}, the app's own {} (recorder gaps {})", if busy { " with every core busy" } else { "" }, c.n as f64 / 48000.0, c.clicks, own.lock().unwrap().clicks, gaps.load(Relaxed));
    }
    println!("  {}", finish(e));
    kill(s);
    let _ = std::io::stdout().flush();
}

/// A tone played the way a call does (`comm`), or with the device to itself (`alone`).
fn special(kind: &str, secs: f64, late: f64) {
    use windows::Win32::System::Com::*;
    use windows::Win32::System::Threading::*;
    unsafe {
        let c: IAudioClient3 = default_endpoint().unwrap().1.Activate(CLSCTX_ALL, None).unwrap();
        let t0 = Instant::now();
        let tau = 2.0 * std::f64::consts::PI;
        let mut n = 0u64;
        if kind == "comm" || kind == "media" {
            let p = AudioClientProperties { cbSize: size_of::<AudioClientProperties>() as u32, eCategory: if kind == "comm" { AudioCategory_Communications } else { AudioCategory_Media }, ..Default::default() };
            c.SetClientProperties(&p).unwrap();
            let f = c.GetMixFormat().unwrap();
            c.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, f, None).unwrap();
            let rc: IAudioRenderClient = c.GetService().unwrap();
            let size = c.GetBufferSize().unwrap();
            c.Start().unwrap();
            while t0.elapsed().as_secs_f64() < secs {
                let k = size - c.GetCurrentPadding().unwrap();
                let b = rc.GetBuffer(k).unwrap() as *mut [f32; 2];
                for i in 0..k as usize {
                    let a = if t0.elapsed().as_secs_f64() < late { 0.0 } else { AMP };
                    *b.add(i) = [(a * (tau * HZ * ((n + i as u64) % 48000) as f64 / 48000.0).sin()) as f32; 2];
                }
                rc.ReleaseBuffer(k, 0).unwrap();
                n += k as u64;
                ms(5);
            }
            return;
        }
        let f = WAVEFORMATEX { wFormatTag: 1, nChannels: 2, nSamplesPerSec: 48000, nAvgBytesPerSec: 192000, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 };
        let (mut d, mut m) = (0, 0);
        c.GetDevicePeriod(Some(&mut d), Some(&mut m)).unwrap();
        if let Err(e) = c.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, d, d, &f, None) {
            println!("this device cannot be used alone: {e}");
            return;
        }
        let ev = CreateEventW(None, false, false, None).unwrap();
        c.SetEventHandle(ev).unwrap();
        let rc: IAudioRenderClient = c.GetService().unwrap();
        let k = c.GetBufferSize().unwrap();
        c.Start().unwrap();
        println!("playing alone, {k} frames");
        let mut missed = 0;
        while t0.elapsed().as_secs_f64() < secs {
            if WaitForSingleObject(ev, 200).0 != 0 {
                missed += 1;
            }
            let Ok(b) = rc.GetBuffer(k) else {
                missed += 1;
                continue;
            };
            let b = b as *mut [i16; 2];
            for i in 0..k as usize {
                *b.add(i) = [(16.0 * (tau * HZ * ((n + i as u64) % 48000) as f64 / 48000.0).sin()) as i16; 2];
            }
            let _ = rc.ReleaseBuffer(k, 0);
            n += k as u64;
        }
        println!("played alone for {secs} s, missed {missed}");
    }
}

/// Boosts a real program for a long time and writes down everything that happens: clicks, devices coming and going.
fn watch(secs: f64, gain: f64, exe: &str, args: &[String]) {
    let c = Command::new(exe).args(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    ms(8000);
    let pid = lo::engine::follow(c.id()).unwrap_or(c.id());
    let (base, snr) = tone(&record(pid, 2000), HZ);
    println!("boosting {pid}: {base:.4e}, {snr:.0} dB clean, {:?}", state(pid));
    let a = ["run".to_string(), pid.to_string(), gain.to_string(), (secs + 5.0).to_string(), "0.02".to_string()];
    let mut e = Command::new(lo_exe()).args(a).spawn().unwrap();
    ms(4000);
    let listen = |p: u32, amp: f64| {
        let st = Arc::new(Mutex::new(Clicks::new(HZ)));
        let s2 = st.clone();
        std::thread::spawn(move || {
            init();
            pro_audio();
            let l = Loopback::new(p).unwrap();
            let mut b = Vec::with_capacity(9600);
            loop {
                l.wait(50);
                b.clear();
                while let Ok(Some(_)) = l.read(&mut b) {}
                let mut c = s2.lock().unwrap();
                b.iter().for_each(|v| c.feed(v[0] as f64, amp));
            }
        });
        st
    };
    let (ours, own) = (listen(e.id(), base * gain), listen(pid, base * keep::ATT as f64));
    let t = Instant::now();
    let devices = || endpoints().unwrap_or_default().into_iter().map(|e| e.0[e.0.len().saturating_sub(13)..].to_string()).collect::<Vec<_>>();
    let on = || {
        let t = tree(pid);
        let mut v: Vec<String> = sessions().iter().filter(|s| t.contains(&s.pid)).map(|s| format!("{}{} {:?}", &s.endpoint[s.endpoint.len().saturating_sub(13)..], if s.active() { " playing" } else { "" }, s.channels())).collect();
        v.sort();
        v
    };
    let (mut d0, mut on0, mut c0, mut next) = (devices(), on(), (0, 0), 600.0);
    println!("devices {d0:?}; the app {on0:?}");
    while t.elapsed().as_secs_f64() < secs && e.try_wait().is_ok_and(|x| x.is_none()) {
        ms(500);
        let at = t.elapsed().as_secs_f64();
        let (d, o, c) = (devices(), on(), (ours.lock().unwrap().clicks, own.lock().unwrap().clicks));
        if d != d0 || o != on0 || c != c0 || at > next {
            println!("t={at:.0} clicks {} (the app's own {}) devices {d:?} app {o:?}", c.0, c.1);
            let _ = std::io::stdout().flush();
            next = at + 600.0;
            (d0, on0, c0) = (d, o, c);
        }
    }
    let _ = e.wait();
    println!("after: {:?}", state(pid));
    for p in tree(pid) {
        let _ = Command::new("taskkill").args(["/F", "/PID", &p.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

/// The same program opened twice, boosted through the board as the window does it.
fn two(say: &dyn Fn(String)) {
    let copy = keep::journal_dir().join("tonecopy.exe");
    std::fs::copy(me(), &copy).unwrap();
    let start = || Command::new(&copy).args(["src", "tone", "60"]).spawn().unwrap();
    let (a, b) = (start(), start());
    ms(2500);
    let key = describe(a.id()).unwrap().0.to_lowercase();
    let board = lo::board::Board::open(None);
    let b2 = board.clone();
    let th = std::thread::spawn(move || b2.run());
    ms(500);
    board.set(&key, lo::board::Want { percent: 200.0, ..Default::default() });
    ms(3000);
    let rows = board.apps.lock().unwrap().iter().filter(|r| r.key == key).count();
    say(format!("same program twice: {rows} row, volumes {} and {}", vol(a.id()), vol(b.id())));
    // Each must be heard at twice its level: our own output carries both tones, so let one at a time play.
    for (x, y) in [(&a, &b), (&b, &a)] {
        for s in sessions().iter().filter(|s| s.pid == y.id()) {
            s.set_slider(0.0);
        }
        ms(1500);
        let (amp, snr) = tone(&record(std::process::id(), 2000), HZ);
        say(format!("  {} alone: x{:.3}, {snr:.0} dB clean", x.id(), amp / AMP));
        for s in sessions().iter().filter(|s| s.pid == y.id()) {
            s.set_slider(1.0);
        }
    }
    let c = start();
    ms(3500);
    say(format!("  a third one opened: {}", vol(c.id())));
    kill(a);
    ms(1500);
    say(format!("  first closed: others at {} and {}", vol(b.id()), vol(c.id())));
    board.calm();
    ms(1500);
    say(format!("  boost taken off: {} and {}", vol(b.id()), vol(c.id())));
    board.stop.store(true, SeqCst);
    let _ = th.join();
    kill(b);
    kill(c);
    ms(500);
    let _ = std::fs::remove_file(copy);
}

/// Boosts a real program that is already set up to play a quiet 1 kHz tone.
fn app(exe: &str, args: &[String]) {
    // Programs under our own tools folder are only ever run by us. Anywhere else, touch nothing but our own tree.
    let name = exe.rsplit('\\').next().unwrap().to_lowercase();
    let full = exe.to_lowercase();
    let mine = full.starts_with(r"d:\tools");
    let family = |pid: u32| -> Vec<u32> {
        if mine {
            let mut v: Vec<(u64, u32)> = processes()
                .iter()
                .filter(|p| p.exe.to_lowercase() == name && describe(p.pid).is_some_and(|d| d.0.to_lowercase() == full))
                .filter_map(|p| Some((started(p.pid)?, p.pid)))
                .collect();
            v.sort();
            v.into_iter().map(|x| x.1).collect()
        } else {
            lo::engine::follow(pid).map(|p| tree(p).into_iter().collect()).unwrap_or_default()
        }
    };
    let open = || {
        let c = Command::new(exe).args(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let t = Instant::now();
        let heard = |v: &[u32]| sessions().iter().any(|s| v.contains(&s.pid) && s.active());
        while t.elapsed().as_secs() < 60 && !heard(&family(c.id())) {
            ms(100);
        }
        let took = t.elapsed().as_secs_f64();
        ms(2500);
        let v = family(c.id());
        let pid = if mine { v.first().copied().unwrap_or(c.id()) } else { lo::engine::follow(c.id()).unwrap_or(c.id()) };
        println!("opened as {} now {pid}, sound after {took:.1} s; sessions {:?}", c.id(), state(pid));
        pid
    };
    let close = |pid: u32| {
        for _ in 0..3 {
            for p in family(pid) {
                let _ = Command::new("taskkill").args(["/F", "/PID", &p.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
            }
            ms(800);
        }
    };
    let mut pid = open();
    let (base, snr) = tone(&record(pid, 2000), HZ);
    println!("original {base:.4e}, {snr:.1} dB clean");
    if snr < 25.0 {
        close(pid);
        println!("NOT VALID: the app was not playing a clean tone");
        return;
    }
    for g in [2.0, 4.0] {
        let e = eng(pid, g, 45.0);
        ms(4000);
        let (amp, snr) = tone(&record(e.id(), 3000), HZ);
        let (leak, _) = tone(&record(pid, 1500), HZ);
        // The app is recorded too: its own clicks are not ours.
        let (ro, ra) = (Rec::new(e.id()), Rec::new(pid));
        ms(30000);
        let (mut c, mut own) = (Clicks::new(HZ), Clicks::new(HZ));
        ro.end().1.iter().for_each(|y| c.feed(*y as f64, amp));
        let q = base * keep::ATT as f64;
        ra.end().1.iter().for_each(|y| own.feed(*y as f64, q));
        println!("gain {g}: x{:.4}, {snr:.1} dB clean, original {:.1} dB below, clicks in 30 s {} at {:?}, the app's own {} at {:?}; {:?}", amp / base, 20.0 * (amp / leak.max(1e-12)).log10(), c.clicks, c.when, own.clicks, own.when, state(pid));
        println!("  {}", finish(e));
        println!("  after stop {:?}", state(pid));
    }
    let g = Command::new(lo_exe()).args(["guard", "120"]).stdout(Stdio::null()).spawn().unwrap();
    for k in 0..4 {
        let e = eng(pid, 2.0, 60.0);
        ms(3000);
        if k % 2 == 1 {
            kill(e);
            close(pid);
        } else {
            close(pid);
            finish(e);
        }
        pid = open();
        ms(500);
        println!("{} and reopened: {:?}", if k % 2 == 1 { "engine killed, app killed" } else { "app killed while boosted" }, state(pid));
    }
    kill(g);
    close(pid);
}

fn state(pid: u32) -> Vec<(u32, bool, Vec<f32>)> {
    let t = tree(pid);
    sessions().iter().filter(|s| t.contains(&s.pid)).map(|s| (s.pid, s.active(), s.channels())).collect()
}
