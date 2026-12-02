//! Boosts one app: turn it down, capture it, play it back louder.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::dsp::*;
use crate::keep::*;
use crate::phase::{self, Timing};
use crate::tone::*;
use crate::wasapi::*;

/// Milliseconds to spare before the mixer needs our next block. Every fault adds to it, quiet minutes take it back.
const SLACK: f64 = 5.0;
const SLACK_MAX: f64 = 17.0;
const PERIOD: f64 = 480.0;
/// How much faster than the app we may play to use up what is too much in hand: 250 millionths, less than half a cent.
const SHED: f64 = 250e-6;
const LOOK: usize = 72;

#[derive(Default)]
pub struct Stats {
    pub blocks: AtomicU64,
    pub underruns: AtomicU64,
    pub trims: AtomicU64,
    pub gaps: AtomicU64,
    pub mutes: AtomicU64,
    pub reopens: AtomicU64,
    /// Times the app stopped giving sound for a moment.
    pub pauses: AtomicU64,
    slack: AtomicU64,
    /// Largest delay between two wake-ups, in microseconds.
    pub late: AtomicU64,
    queue: AtomicU64,
    ppm: AtomicU64,
    age: AtomicU64,
    peak: AtomicU32,
}

impl Stats {
    pub fn queue_ms(&self) -> f64 {
        f64::from_bits(self.queue.load(Relaxed)) / 48.0
    }
    pub fn ppm(&self) -> f64 {
        f64::from_bits(self.ppm.load(Relaxed))
    }
    pub fn age_ms(&self) -> f64 {
        f64::from_bits(self.age.load(Relaxed))
    }
    pub fn peak(&self) -> f32 {
        f32::from_bits(self.peak.load(Relaxed))
    }
}

impl std::fmt::Display for Stats {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "blocks {} underruns {} trims {} gaps {} mutes {} reopens {} pauses {} queue {:.1} ms slack {:.1} ms drift {:+.1} ppm late {:.1} ms age {:.1} ms peak {:.4}",
            self.blocks.load(Relaxed),
            self.underruns.load(Relaxed),
            self.trims.load(Relaxed),
            self.gaps.load(Relaxed),
            self.mutes.load(Relaxed),
            self.reopens.load(Relaxed),
            self.pauses.load(Relaxed),
            self.queue_ms(),
            f64::from_bits(self.slack.load(Relaxed)),
            self.ppm(),
            self.late.load(Relaxed) as f64 / 1000.0,
            self.age_ms(),
            self.peak()
        )
    }
}

pub struct Shared {
    pub stop: AtomicBool,
    /// True once the app has closed.
    pub gone: AtomicBool,
    gain: AtomicU32,
    level: AtomicU32,
    eq: [AtomicU32; 5],
    pub timing: Arc<Timing>,
    pub stats: Stats,
    pub keeper: Arc<Keeper>,
    /// The app's processes. One keeper serves several boosts, so this says which sessions are ours.
    family: Mutex<HashSet<u32>>,
    /// Sessions opened since the start, and how many of them discovery has dealt with.
    made: AtomicU64,
    done: AtomicU64,
    kick: Mutex<bool>,
    kicked: Condvar,
    /// Loudest sample the tap gave since the last look, as bits. Exactly zero means it gave us nothing at all.
    heard: AtomicU32,
    /// Sessions we cannot hear. Windows lets nobody listen to a call, and turning one down would silence it.
    deaf: Mutex<HashMap<String, Sess>>,
    /// A session we hold was found turned up again.
    loose: AtomicBool,
    /// Device the app plays on.
    endpoint: Mutex<Option<String>>,
    endpoint_rev: AtomicU64,
}

impl Shared {
    pub fn set_gain(&self, g: f32) {
        self.gain.store(g.to_bits(), Relaxed);
    }
    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain.load(Relaxed))
    }
    /// How much to bring loud and quiet together, 0 to 1.
    pub fn set_level(&self, v: f32) {
        self.level.store(v.to_bits(), Relaxed);
    }
    pub fn set_eq(&self, band: usize, db: f32) {
        self.eq[band].store(db.to_bits(), Relaxed);
    }
    /// Part of the app cannot be heard, so it cannot be boosted.
    pub fn deaf(&self) -> bool {
        !self.deaf.lock().unwrap().is_empty()
    }
    /// Gives this app's volumes back.
    fn give_back(&self) {
        let f = self.family.lock().unwrap().clone();
        self.keeper.put_back(|s| f.contains(&s.pid));
    }
    /// Wakes discovery.
    fn wake(&self) {
        *self.kick.lock().unwrap() = true;
        self.kicked.notify_all();
    }
}

pub struct Boost {
    pub pid: u32,
    pub shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

/// Some apps hand over to another process and exit. Follow the oldest survivor of the same family.
pub fn follow(pid: u32) -> Option<u32> {
    if started(pid).is_some() {
        return Some(pid);
    }
    tree(pid).into_iter().filter_map(|p| started(p).map(|t| (t, p))).min().map(|x| x.1)
}

impl Boost {
    pub fn start(pid: u32, gain: f32, ceil: f32, keeper: Arc<Keeper>) -> Result<Boost, String> {
        init();
        let pid = follow(pid).ok_or("the app is not running")?;
        let me = std::process::id();
        let sh = Arc::new(Shared {
            stop: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            gain: AtomicU32::new(gain.to_bits()),
            level: AtomicU32::new(0),
            eq: Default::default(),
            timing: Arc::new(Timing::new()),
            stats: Stats::default(),
            keeper,
            family: Mutex::new(tree(pid)),
            made: AtomicU64::new(0),
            done: AtomicU64::new(0),
            kick: Mutex::new(false),
            kicked: Condvar::new(),
            heard: AtomicU32::new(0),
            deaf: Mutex::new(HashMap::new()),
            loose: AtomicBool::new(false),
            endpoint: Mutex::new(None),
            endpoint_rev: AtomicU64::new(0),
        });
        // Runs inside Windows' own callback, so the new session is turned down before it plays a sound.
        let s2 = sh.clone();
        let mixer = Mixer::new(Arc::new(move |s: Sess| {
            let mut f = s2.family.lock().unwrap();
            if !f.contains(&s.pid) {
                f.extend(tree(pid));
            }
            if s.pid == me || !f.contains(&s.pid) || s2.stop.load(SeqCst) {
                return;
            }
            if s2.deaf.lock().unwrap().contains_key(&s.id) {
                return;
            }
            s2.made.fetch_add(1, SeqCst);
            s2.wake();
            if s2.keeper.remember(&s) {
                let n = s.channels().len();
                s.set_channels(&vec![ATT; n]);
            }
        }));
        // The sound device first: its ticks tell when to open the tap. Nothing is turned down yet.
        let on = {
            let f = sh.family.lock().unwrap().clone();
            mixer.sessions().into_iter().find(|s| f.contains(&s.pid) && s.active()).map(|s| s.endpoint)
        };
        *sh.endpoint.lock().unwrap() = on.clone();
        let render = Render::timed(on.as_deref(), None, Some(&sh.timing.tick)).map_err(|e| match e.code().0 as u32 {
            0x8889_000A => "another program has the sound device to itself".to_string(),
            _ => format!("cannot open the sound device: {e}"),
        })?;
        render.start().map_err(|e| format!("cannot start the sound device: {e}"))?;
        let (loopback, phase) = phase::open(pid, &sh.timing, 10).map_err(|e| format!("cannot listen to the app: {e}"))?;
        sh.timing.set_phase(phase);
        if cannot_hear(&loopback, &mixer, &sh) {
            return Err(CALL.into());
        }
        if !adopt(&sh, &mixer, pid, me) {
            sh.stop.store(true, SeqCst);
            sh.give_back();
            return Err("cannot write the file that puts volumes back after a crash".into());
        }
        let a = sh.clone();
        let t1 = named("discover", move || discover(a, mixer, pid, me));
        let a = sh.clone();
        let t2 = named("audio", move || audio(a, loopback, render, pid, ceil));
        let a = sh.clone();
        let t3 = named("sentry", move || sentry(a));
        let (a, t) = (sh.clone(), sh.timing.clone());
        let t4 = named("phase", move || phase::keep(t, pid, || a.stop.load(SeqCst)));
        Ok(Boost { pid, shared: sh, threads: vec![t1, t2, t3, t4] })
    }

    pub fn stop(mut self) {
        self.shut();
    }

    fn shut(&mut self) {
        self.shared.stop.store(true, SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        self.shared.give_back();
    }
}

impl Drop for Boost {
    fn drop(&mut self) {
        self.shut();
    }
}

/// Why a call cannot be boosted.
pub const CALL: &str = "Windows does not let other programs hear calls";
/// A session's own meter above this means that it is making sound.
const AUDIBLE: f32 = 2e-4;

/// True when the app is making sound and the tap gives nothing. Looks before anything is turned down.
fn cannot_hear(lb: &Loopback, mixer: &Mixer, sh: &Shared) -> bool {
    let f = sh.family.lock().unwrap().clone();
    let all: Vec<Sess> = mixer.sessions().into_iter().filter(|s| f.contains(&s.pid) && s.active()).collect();
    let (t, mut buf, mut loud) = (Instant::now(), vec![], 0);
    while t.elapsed() < Duration::from_millis(150) {
        lb.wait(20);
        while let Ok(Some(_)) = lb.read(&mut buf) {}
        if buf.iter().any(|v| v[0] != 0.0 || v[1] != 0.0) {
            return false;
        }
        if all.iter().any(|s| s.peak() > AUDIBLE) {
            loud += 1;
        }
    }
    // The tap is about 40 ms behind the meter.
    loud > 6
}

/// Finds the app's sessions and turns each one down, journal first. False when the journal cannot be written: then
/// nothing new stays turned down, because after a crash nobody would know what to put back.
fn adopt(sh: &Shared, mixer: &Mixer, pid: u32, me: u32) -> bool {
    let family = {
        let mut f = sh.family.lock().unwrap();
        f.extend(tree(pid));
        f.clone()
    };
    let deaf: HashSet<String> = sh.deaf.lock().unwrap().keys().cloned().collect();
    let all: Vec<Sess> =
        mixer.sessions().into_iter().filter(|s| s.pid != me && family.contains(&s.pid) && !deaf.contains(&s.id)).collect();
    let fresh: Vec<Sess> = {
        let held = sh.keeper.held.lock().unwrap();
        all.iter().filter(|s| !held.contains_key(&s.id)).cloned().collect()
    };
    let fresh: Vec<Sess> = fresh.into_iter().filter(|s| sh.keeper.remember(s)).collect();
    if !fresh.is_empty() {
        let mut orig = sh.keeper.orig.lock().unwrap();
        if save(&journal_of(me), &orig).is_err() {
            for s in &fresh {
                if let Some(o) = orig.remove(&s.id) {
                    s.set_channels(&o);
                }
            }
            return false;
        }
        drop(orig);
        for s in &fresh {
            sh.keeper.held.lock().unwrap().insert(s.id.clone(), s.clone());
            sh.keeper.watch(s.pid);
        }
    }
    for s in &all {
        let v = s.channels();
        if !v.is_empty() && !v.iter().all(|x| down(*x)) && !sh.stop.load(SeqCst) {
            s.set_channels(&vec![ATT; v.len()]);
        }
    }
    // Play on the device the app is playing on.
    if let Some(s) = all.iter().find(|s| s.active()) {
        let mut e = sh.endpoint.lock().unwrap();
        if e.as_deref() != Some(&s.endpoint) {
            *e = Some(s.endpoint.clone());
            sh.endpoint_rev.fetch_add(1, SeqCst);
        }
    }
    true
}

/// Session discovery is far too slow for the audio thread, so it has its own.
fn discover(sh: Arc<Shared>, mut mixer: Mixer, pid: u32, me: u32) {
    init();
    let mut last = Instant::now();
    // Windows tells us about new sessions and devices. For a while after such news look often, because a session is
    // announced before it plays. Otherwise look rarely: reading the whole list is slow.
    let mut news = Instant::now();
    while !sh.stop.load(SeqCst) {
        let g = sh.kick.lock().unwrap();
        let (mut g, _) = sh.kicked.wait_timeout_while(g, Duration::from_millis(100), |k| !*k).unwrap();
        let kick = std::mem::take(&mut *g);
        drop(g);
        let devices = mixer.changed();
        if kick || devices {
            news = Instant::now();
        }
        let rest = if news.elapsed() < Duration::from_secs(3) { 300 } else { 5000 };
        let due = devices || last.elapsed() > Duration::from_millis(rest);
        if kick || due {
            let m = sh.made.load(SeqCst);
            if due {
                mixer.refresh();
                last = Instant::now();
            }
            adopt(&sh, &mixer, pid, me);
            sh.done.store(m, SeqCst);
        }
    }
}

/// Checks every 15 ms that every session is still turned down. Asking Windows can take 15 ms or more when it is busy,
/// so this must never happen on the audio thread.
///
/// Also gives back whatever turns out to be silent in the tap while its own meter moves.
fn sentry(sh: Arc<Shared>) {
    init();
    let mut silent: HashMap<String, u32> = HashMap::new();
    let mut round = 0u32;
    while !sh.stop.load(SeqCst) {
        let f = sh.family.lock().unwrap().clone();
        let held: Vec<Sess> = sh.keeper.held.lock().unwrap().values().filter(|s| f.contains(&s.pid)).cloned().collect();
        if held.iter().any(|s| s.first_channel().is_some_and(|v| !down(v)) && s.active()) {
            sh.loose.store(true, SeqCst);
            sh.wake();
        }
        round += 1;
        if round % 4 == 0 {
            if f32::from_bits(sh.heard.swap(0, SeqCst)) > 0.0 {
                silent.clear();
                // We do hear something. If only a given-up session is making sound, we were wrong about it, for
                // instance because the whole computer stood still for a moment: take it back.
                let mut deaf = sh.deaf.lock().unwrap();
                if !deaf.is_empty() && !held.iter().any(|s| s.peak() > AUDIBLE / 4.0) {
                    let n = deaf.len();
                    deaf.retain(|_, s| s.peak() <= AUDIBLE);
                    if deaf.len() < n {
                        sh.made.fetch_add(1, SeqCst);
                        sh.wake();
                    }
                }
            } else {
                for s in &held {
                    let n = silent.entry(s.id.clone()).or_insert(0);
                    *n = if s.peak() > AUDIBLE { *n + 1 } else { 0 };
                    // Longer than the tap is ever behind, as short as possible otherwise.
                    if *n >= 4 {
                        sh.deaf.lock().unwrap().insert(s.id.clone(), s.clone());
                        sh.keeper.put_back(|x| x.id == s.id);
                        silent.remove(&s.id);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn audio(sh: Arc<Shared>, mut lb: Loopback, mut out: Render, pid: u32, ceil: f32) {
    init();
    pro_audio();
    let st = &sh.stats;
    let app = Wait::open(pid);
    let mut lim = Limiter::new(ceil, LOOK, 0.12);
    let mut drift = Drift::new();
    let mut pilot = Pilot::new();
    let mut mid = Middle::default();
    let mut inb: Vec<[f32; 2]> = Vec::with_capacity(9600);
    let mut buf = vec![[0.0f32; 2]; 9600];
    let mut rev = sh.endpoint_rev.load(SeqCst);
    let mut hold = 4800u32;
    let mut open = 0.0f32;
    let time = sh.timing.clone();
    let mut slack = SLACK;
    // A computer that faults often keeps some of the extra room; half an hour without a fault gives it back, one
    // millisecond at a time, so a single upset (a device coming and going) does not cost delay for the whole session.
    let mut floor = SLACK;
    let mut calm = Instant::now();
    let mut steady = Instant::now();
    // LO_STEADY shortens the half hour, for tests only.
    let give_back = Duration::from_secs(std::env::var("LO_STEADY").ok().and_then(|v| v.parse().ok()).unwrap_or(1800));
    // Samples the tap has delivered so far.
    let mut pos = 0i64;
    let mut spare: Vec<[f32; 2]> = Vec::with_capacity(9600);
    // What a switch to an earlier tap brought in all at once, and for how many packets the app has been silent.
    let mut extra = 0.0f64;
    // Packets to look at after a switch before judging how much that was, and the least seen in them.
    let (mut settle, mut least) = (0u32, u32::MAX);
    let mut quiet = 0u32;
    let mut waited = 0;
    let mut eq = Eq::default();
    let mut level = Level::default();
    let mut target = phase::queue(time.phase(), slack);
    let (mut qavg, mut aavg) = (target, 0.0f64);
    let mut g_now = sh.gain();
    let mut min_pad = u32::MAX;
    let mut trim_at = Instant::now() + Duration::from_secs(1);
    let begin = Instant::now();
    let mut woke = Instant::now();
    let mut last_pkt = Instant::now();
    // When the latest packet was captured, and until when running dry is the app's doing: it stopped and started again.
    let (mut last_q, mut paused) = (0u64, Instant::now());
    let trace = std::env::var_os("LO_TRACE").is_some();
    let mut hist = std::collections::VecDeque::with_capacity(16);
    let mut dump = 0;
    let mut dead = false;
    // Starting up leaves a backlog. Playing it would add its length to the delay for good.
    while let Ok(Some(_)) = lb.read(&mut inb) {
        inb.clear();
    }
    let _ = out.silence((target + PERIOD) as u32);

    while !sh.stop.load(SeqCst) {
        lb.wait(20);
        let came = now();
        let mut first = true;
        let gap = woke.elapsed();
        woke = Instant::now();
        let warm = begin.elapsed() > Duration::from_secs(1);
        if warm {
            st.late.fetch_max(gap.as_micros() as u64, Relaxed);
        }
        if app.as_ref().is_none_or(|a| a.ended(0)) {
            sh.gone.store(true, SeqCst);
            break;
        }
        // The sound device changed or disappeared.
        let r = sh.endpoint_rev.load(SeqCst);
        if r != rev || dead {
            let want = sh.endpoint.lock().unwrap().clone();
            if dead || want.as_deref() != Some(&out.endpoint) {
                match Render::timed(want.as_deref(), None, Some(&time.tick)) {
                    Ok(o) => {
                        out = o;
                        // Another device ticks at another moment.
                        time.set_phase(None);
                        time.doubt.store(true, Relaxed);
                        extra = 0.0;
                        target = phase::queue(None, slack);
                        let _ = out.silence((target + PERIOD) as u32);
                        let _ = out.start();
                        pilot.reset();
                        dead = false;
                        st.reopens.fetch_add(1, Relaxed);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
            rev = r;
        }
        loop {
            inb.clear();
            let (fl, q) = match lb.read(&mut inb) {
                Ok(Some(x)) => x,
                _ => break,
            };
            if first {
                time.arrived(came);
                first = false;
            }
            // A packet that only comes late was still captured on time. A step in the capture time means that there was
            // nothing to capture.
            if last_q > 0 && q.saturating_sub(last_q) > 125_000 {
                paused = Instant::now() + Duration::from_millis(200);
                st.pauses.fetch_add(1, Relaxed);
                // Two taps need not come back from a pause in step: whatever was compared before counts no more.
                time.breaks.fetch_add(1, Relaxed);
                time.doubt.store(true, Relaxed);
            }
            last_q = q;
            time.note(pos, &inb);
            let a0 = pos;
            pos += inb.len() as i64;
            // A better timed tap is ready: fade over to it on exactly the same samples.
            if let Ok(mut slot) = time.next.try_lock()
                && let Some(mut nx) = slot.take()
            {
                spare.clear();
                while let Ok(Some(_)) = nx.tap.read(&mut spare) {}
                nx.have.extend(spare.iter());
                // Out of step with us since a pause: a place that does not exist.
                let skip = if nx.breaks == time.breaks.load(Relaxed) { a0 - nx.at } else { -1 };
                let n = inb.len();
                // A tap that comes later in the cycle still has to bring this block. Wait for it, once, if there is time.
                let later = time.phase().is_some_and(|p| nx.phase > p && nx.phase < p + 4.0 && nx.phase < 6.0);
                if waited == 0 && later && skip >= 0 && nx.have.len() < skip as usize + n {
                    nx.tap.wait(4);
                    spare.clear();
                    while let Ok(Some(_)) = nx.tap.read(&mut spare) {}
                    nx.have.extend(spare.iter());
                }
                if skip >= 0 && nx.have.len() >= skip as usize + n {
                    for (i, v) in inb.iter_mut().enumerate() {
                        let (w, o) = ((i + 1) as f32 / n as f32, nx.have[skip as usize + i]);
                        *v = [v[0] + (o[0] - v[0]) * w, v[1] + (o[1] - v[1]) * w];
                    }
                    inb.extend(nx.have.iter().skip(skip as usize + n));
                    (settle, least) = (4, u32::MAX);
                    last_q = 0;
                    pos = a0 + inb.len() as i64;
                    time.set_phase(Some(nx.phase));
                    time.swaps.fetch_add(1, Relaxed);
                    let old = std::mem::replace(&mut lb, nx.tap);
                    if let Ok(mut o) = time.old.try_lock() {
                        *o = Some(old);
                    }
                    waited = 0;
                } else if waited < 10 {
                    waited += 1;
                    *slot = Some(nx);
                } else {
                    // It should have fitted at once. Give it back: what it delivers must not pile up here.
                    waited = 0;
                    if let Ok(mut o) = time.old.try_lock() {
                        *o = Some(nx.tap);
                    }
                }
            }
            let k = inb.len();
            let age = now().saturating_sub(q) as f64 / 1e4;
            if trace {
                hist.push_back((begin.elapsed().as_secs_f64(), last_pkt.elapsed().as_secs_f64() * 1e3, age, out.pad().unwrap_or(9999), inb.len(), fl));
                if hist.len() > 12 {
                    hist.pop_front();
                }
                if warm && (last_pkt.elapsed().as_micros() > 15000 || hist.back().unwrap().3 == 0) {
                    dump = 6;
                }
                if dump > 0 {
                    dump -= 1;
                    if dump == 0 {
                        for h in &hist {
                            eprintln!("  {:.4}s +{:.1} ms age {:.1} queue {} frames {} flags {}", h.0, h.1, h.2, h.3, h.4, h.5);
                        }
                        eprintln!("  --");
                    }
                }
            }
            last_pkt = Instant::now();
            let pause = Instant::now() < paused;
            st.blocks.fetch_add(1, Relaxed);
            aavg += (age - aavg) * 0.01;
            if fl & 1 != 0 && warm {
                st.gaps.fetch_add(1, Relaxed);
            }
            // Never amplify something that is not turned down. That would be painfully loud.
            let pk = inb.iter().fold(0.0f32, |m, v| m.max(v[0].abs()).max(v[1].abs()));
            let bad = pk > ATT * 1.5 || sh.made.load(SeqCst) != sh.done.load(SeqCst) || sh.loose.swap(false, SeqCst);
            sh.heard.fetch_max(pk.to_bits(), Relaxed);
            quiet = if pk > 0.0 { 0 } else { quiet.saturating_add(1) };
            if pk > 0.0 {
                time.sound.store(true, Relaxed);
            }
            if bad {
                st.mutes.fetch_add(1, Relaxed);
                hold = 4800;
                open = 0.0;
                sh.wake();
                lim.reset();
                eq.reset();
            }
            for v in inb.iter_mut() {
                if !(v[0].is_finite() && v[1].is_finite()) {
                    *v = [0.0; 2];
                }
                *v = [v[0] / ATT, v[1] / ATT];
            }
            level.run(&mut inb, f32::from_bits(sh.level.load(Relaxed)));
            let bands = std::array::from_fn(|i| f32::from_bits(sh.eq[i].load(Relaxed)));
            eq.run(&mut inb, &bands);
            let g_to = sh.gain();
            let g_step = (g_to - g_now) / k.max(1) as f32;
            let mut peak = 0.0f32;
            for v in inb.iter_mut() {
                if hold > 0 {
                    hold -= 1;
                } else if open < 1.0 {
                    open = (open + 1.0 / 960.0).min(1.0);
                }
                g_now += g_step;
                let g = g_now * open;
                *v = lim.step([v[0] * g, v[1] * g]);
                peak = peak.max(v[0].abs()).max(v[1].abs());
            }
            g_now = g_to;
            st.peak.store(peak.max(st.peak() * 0.9).to_bits(), Relaxed);
            if dead {
                continue;
            }
            let pad = match out.pad() {
                Ok(p) => p,
                Err(_) => {
                    dead = true;
                    continue;
                }
            };
            if warm {
                qavg += (pad as f64 - qavg) * 0.005;
                min_pad = min_pad.min(pad);
            }
            // Too much in hand is used up slowly, or at once when nobody can hear it.
            extra = if pad == 0 || open == 0.0 { 0.0 } else { (extra - k as f64 * SHED).max(0.0) };
            let shed = if quiet > 2 { extra.min(k as f64) } else { 0.0 };
            extra -= shed;
            target = phase::queue(time.phase(), slack) + extra;
            if pad == 0 || open == 0.0 {
                settle = 0;
            }
            if settle > 0 {
                // The first one still belongs to the old tap.
                if settle < 4 {
                    least = least.min(pad);
                }
                settle -= 1;
                if settle == 0 {
                    extra = least as f64 - phase::queue(time.phase(), slack);
                    extra = if extra > 240.0 { extra } else { 0.0 };
                    target = phase::queue(time.phase(), slack) + extra;
                } else {
                    target = pad as f64;
                }
                min_pad = u32::MAX;
            }
            if calm.elapsed() > Duration::from_secs(120) {
                calm = Instant::now();
                slack = (slack - 1.0).max(floor);
            }
            if floor > SLACK && steady.elapsed() > give_back {
                steady = Instant::now();
                floor = (floor - 1.0).max(SLACK);
            }
            if pad == 0 {
                if warm && !pause {
                    st.underruns.fetch_add(1, Relaxed);
                    slack = phase::after_fault(time.phase(), slack, SLACK_MAX);
                    floor = (floor + 1.0).min(SLACK_MAX - 5.0);
                    calm = Instant::now();
                    steady = Instant::now();
                }
                let _ = out.silence(target as u32);
                pilot.reset();
                trim_at = Instant::now() + Duration::from_secs(5);
                min_pad = u32::MAX;
            } else {
                let r = pilot.step(pad as f64 - target - shed, k as f64 / 48000.0);
                drift.ratio = if extra > 0.0 { (r + SHED).min(1.0 + Pilot::MAX * 1e-6) } else { r };
            }
            let mut n = drift.run(&inb, &mut buf);
            n -= (shed as usize).min(n);
            // While muted there is nothing to hear, so the queue can be set right at once, as soon as it is sure.
            if open == 0.0 {
                let over = mid.add(pad as f64) - target;
                if mid.full() && over.abs() > 1.0 {
                    if over > 0.0 {
                        n -= (over as usize).min(n);
                    } else if pad > 0 {
                        let _ = out.silence((-over) as u32);
                    }
                    mid.clear();
                }
                pilot.reset();
            } else {
                mid.clear();
            }
            // A long stall can leave a surplus that steering would take minutes to remove: cut it once, cross-faded.
            let mut off = 0;
            if n > 0 && Instant::now() > trim_at {
                if min_pad != u32::MAX && min_pad as f64 > target + 400.0 && n > 384 {
                    // The mixer once found less than a block and played silence instead.
                    if warm && begin.elapsed().as_secs() > 4 {
                        slack = phase::after_fault(time.phase(), slack, SLACK_MAX);
                        floor = (floor + 1.0).min(SLACK_MAX - 5.0);
                        calm = Instant::now();
                        steady = Instant::now();
                    }
                    let cut = ((min_pad as f64 - target) as usize).min(n - 192);
                    off = cut;
                    for i in 0..96 {
                        let w = (i + 1) as f32 / 97.0;
                        for c in 0..2 {
                            buf[off + i][c] = buf[off + i][c] * w + buf[i][c] * (1.0 - w);
                        }
                    }
                    pilot.reset();
                    st.trims.fetch_add(1, Relaxed);
                }
                min_pad = u32::MAX;
                // Starting an app's sound is the busiest moment, so look more often then.
                trim_at = Instant::now() + Duration::from_secs(if begin.elapsed().as_secs() < 15 { 1 } else { 5 });
            }
            if pad as usize + (n - off) <= out.size as usize && out.write(&buf[off..n]).is_err() {
                dead = true;
            }
            st.slack.store(slack.to_bits(), Relaxed);
            st.queue.store(qavg.to_bits(), Relaxed);
            st.ppm.store(pilot.ppm.to_bits(), Relaxed);
            st.age.store(aavg.to_bits(), Relaxed);
        }
    }
    // Put the app back before our own sound stops, so there is no gap in which it is nearly silent.
    sh.give_back();
    if sh.gone.load(SeqCst) {
        sh.stop.store(true, SeqCst);
    }
}
