//! Timing. Windows mixes sound every 10 ms, and hands us an app's sound on a second 10 ms clock of its own that starts
//! at a random point of the first. How long we then wait for the next mix is pure luck, up to 10 ms, and it drifts by
//! a few millionths. So: open taps until one arrives early in the cycle, and replace it before it wears out.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::wasapi::*;

/// One mixing period, in milliseconds.
pub const CYCLE: f64 = 10.0;
/// What a tap delivers at a time, and how many of those two taps may be apart.
const BLOCK: usize = 480;
const REACH: usize = 3;
/// Arrivals this soon after a tick belong to the one before.
const EDGE: f64 = 1.1;
/// Good arrivals, in milliseconds after the mixer's tick. The ticks themselves wander by about one, and a tap that opens
/// too close after a tick may carry the block before for as long as it lives: that costs a whole period.
const BEST: f64 = 3.9;
const GOOD: std::ops::Range<f64> = 3.1..4.8;
/// Beyond this a fresh tap is worth opening.
const WORN: std::ops::Range<f64> = 1.6..6.0;

/// Frames that must be waiting just before we write, for a tap that arrives `phase` ms after the tick, when we want
/// `slack` ms to spare before the mixer needs the next block.
pub fn queue(phase: Option<f64>, slack: f64) -> f64 {
    match phase {
        // A little more than nothing: the resampler gives a frame more or less.
        Some(p) => ((slack - (CYCLE - p)).max(0.0) * 48.0 + 24.0).round(),
        // Not known: room for the worst case.
        None => 540.0,
    }
}

/// The spare time to ask for after a fault: always more than there was, or nothing would change.
pub fn after_fault(phase: Option<f64>, slack: f64, max: f64) -> f64 {
    let had = phase.map_or(slack, |p| slack.max(CYCLE - p));
    (had + 2.5).min(max)
}

/// Where in the cycle things arrive: the median, taken around the circle.
pub fn median_phase(ticks: &[u64], arrivals: &[u64]) -> Option<f64> {
    let mut v: Vec<f64> = arrivals
        .iter()
        .filter_map(|a| {
            let t = ticks.iter().rev().find(|t| **t <= *a)?;
            let d = (*a - *t) as f64 / 1e4;
            (d < 2.0 * CYCLE).then_some(d % CYCLE)
        })
        .collect();
    if v.len() < 6 {
        return None;
    }
    // Cut the circle open where nothing is, so that 9.8 and 0.2 are neighbours.
    v.sort_by(f64::total_cmp);
    let n = v.len();
    let gap = |i: usize| if i + 1 < n { v[i + 1] - v[i] } else { v[0] + CYCLE - v[i] };
    let cut = (0..n).max_by(|a, b| gap(*a).total_cmp(&gap(*b))).unwrap_or(n - 1);
    Some(v[(cut + 1 + n / 2) % n])
}

/// How far `b` runs ahead of `a`: a[i] is the same sound as b[i + lag]. None when they do not match.
///
/// Two taps deliver the very same blocks, so the answer is a whole number of blocks and the samples are identical.
/// `guess` comes from the clock. A steady note looks the same in many places, so the sound can confirm it but not find it.
/// The second half of the answer says whether the sound alone was enough to tell.
pub fn align(a: &[f32], b: &[f32], guess: isize) -> Option<(isize, bool)> {
    let n = a.len().min(b.len()).saturating_sub(2 * REACH * BLOCK).min(8000);
    if n < 1000 {
        return None;
    }
    // A stretch from the middle of `a`, looked for around the same place in `b`.
    let s = (a.len().min(b.len()) - n) / 2;
    let x = &a[s..s + n];
    let xx: f64 = x.iter().map(|v| (*v as f64).powi(2)).sum();
    let off = |lag: isize| -> f64 {
        let y = &b[(s as isize + lag) as usize..][..n];
        x.iter().zip(y).map(|(p, q)| (*p as f64 - *q as f64).powi(2)).sum()
    };
    if xx <= 0.0 {
        // Silence says nothing: trust the clock.
        return (guess.unsigned_abs() <= REACH * BLOCK && off(guess) <= 0.0).then_some((guess, false));
    }
    let mut lags: Vec<isize> = (-(REACH as isize)..=REACH as isize).map(|k| k * BLOCK as isize).collect();
    lags.sort_by_key(|l| (l - guess).abs());
    lags.retain(|l| off(*l) < xx * 1e-4);
    Some((*lags.first()?, lags.len() == 1))
}

/// Which tick's block an arrival carries, counted from the tick at `zero`. A tap that comes within a millisecond after a
/// tick still brings the block before.
pub fn block_of(at: u64, zero: u64, phase: f64) -> i64 {
    let p = if phase < EDGE { phase + CYCLE } else { phase };
    (((at as f64 - zero as f64) / 1e4 - p) / CYCLE).round() as i64
}

/// How many blocks the running tap is behind a new one that carries the same sound `lag` samples further on, when the
/// clock says they should be `apart` blocks from each other.
pub fn behind(lag: isize, apart: i64) -> i64 {
    -(lag as i64) / BLOCK as i64 - apart
}

/// A fresh tap, ready to take over from the running one.
pub struct Next {
    pub tap: Loopback,
    /// Samples already read from it, oldest first.
    pub have: VecDeque<[f32; 2]>,
    /// Position of `have[0]` in the new tap, counted in the old tap's samples.
    pub at: i64,
    pub phase: f64,
    /// How many pauses there had been when it was compared.
    pub breaks: u64,
}

/// What the audio thread and the timing thread tell each other.
pub struct Timing {
    /// Fired by the mixer at every tick.
    pub tick: Event,
    arrivals: [AtomicU64; 64],
    n: AtomicU64,
    /// Milliseconds after the tick, as bits. NaN when unknown.
    phase: AtomicU64,
    /// When the latest tick was seen.
    ticked: AtomicU64,
    /// Copies of what the running tap delivers, while somebody wants them.
    listen: AtomicBool,
    heard: Mutex<(i64, Vec<f32>)>,
    pub next: Mutex<Option<Next>>,
    /// The tap that was replaced. Closing it takes time the audio thread does not have.
    pub old: Mutex<Option<Loopback>>,
    pub swaps: AtomicU64,
    /// Pauses in what the app delivers.
    pub breaks: AtomicU64,
    /// The app has made a sound lately.
    pub sound: AtomicBool,
    /// The running tap may be carrying old sound: nobody has compared it with another yet.
    pub doubt: AtomicBool,
}

impl Timing {
    pub fn new() -> Timing {
        Timing {
            tick: Event::new(),
            arrivals: std::array::from_fn(|_| AtomicU64::new(0)),
            n: AtomicU64::new(0),
            phase: AtomicU64::new(f64::NAN.to_bits()),
            ticked: AtomicU64::new(0),
            listen: AtomicBool::new(false),
            heard: Mutex::new((0, vec![])),
            next: Mutex::new(None),
            old: Mutex::new(None),
            swaps: AtomicU64::new(0),
            breaks: AtomicU64::new(0),
            sound: AtomicBool::new(false),
            doubt: AtomicBool::new(true),
        }
    }
    pub fn phase(&self) -> Option<f64> {
        let p = f64::from_bits(self.phase.load(Relaxed));
        p.is_finite().then_some(p)
    }
    pub fn set_phase(&self, p: Option<f64>) {
        self.phase.store(p.unwrap_or(f64::NAN).to_bits(), Relaxed);
    }
    /// Audio thread: a packet has arrived.
    pub fn arrived(&self, at: u64) {
        let n = self.n.fetch_add(1, Relaxed);
        self.arrivals[n as usize % 64].store(at, Relaxed);
    }
    /// Audio thread: what the packet held. `at` is the position of its first sample.
    pub fn note(&self, at: i64, x: &[[f32; 2]]) {
        if self.listen.load(Relaxed)
            && let Ok(mut h) = self.heard.try_lock()
        {
            if h.1.is_empty() || h.0 + h.1.len() as i64 != at {
                h.0 = at;
                h.1.clear();
            }
            h.1.extend(x.iter().map(|v| v[0] + v[1]));
        }
    }
    fn ticks(&self, ms: u64) -> Vec<u64> {
        let t = Instant::now();
        let mut v = vec![];
        while t.elapsed() < Duration::from_millis(ms) {
            if self.tick.wait(50) {
                v.push(now());
            }
        }
        v
    }
    /// Measures the running tap.
    fn measure(&self) -> Option<f64> {
        urgent_thread();
        let from = self.n.load(Relaxed);
        let ticks = self.ticks(500);
        calm_thread();
        let to = self.n.load(Relaxed);
        let a: Vec<u64> = (from..to).rev().take(60).map(|i| self.arrivals[i as usize % 64].load(Relaxed)).collect();
        median_phase(&ticks, &a)
    }
}

impl Default for Timing {
    fn default() -> Self {
        Self::new()
    }
}

/// Opens taps until one arrives at a good moment. `None` for the phase when the mixer's ticks cannot be seen.
pub fn open(pid: u32, t: &Timing, tries: usize) -> windows::core::Result<(Loopback, Option<f64>)> {
    let mut best: Option<(Loopback, f64)> = None;
    for k in 0..tries {
        // The moment of opening decides the phase, only roughly. Walk through the cycle.
        if t.tick.wait(30) {
            std::thread::sleep(Duration::from_micros((k as u64 * 3700) % 10_000));
        }
        let l = Loopback::new(pid)?;
        let (mut ticks, mut arr, mut buf) = (vec![], vec![], vec![]);
        let begin = Instant::now();
        // The first packets come in a burst.
        while begin.elapsed() < Duration::from_millis(200) && arr.len() < 8 {
            match wait_two(&t.tick, l.event, 30) {
                0 => {
                    ticks.push(now());
                    t.ticked.store(now(), Relaxed);
                }
                1 => {
                    let w = now();
                    while let Ok(Some(_)) = l.read(&mut buf) {
                        buf.clear();
                    }
                    if begin.elapsed() > Duration::from_millis(25) {
                        arr.push(w);
                    }
                }
                _ => {}
            }
        }
        let Some(p) = median_phase(&ticks, &arr) else {
            // Without ticks or packets timing cannot be chosen here.
            if k < 2 && !ticks.is_empty() {
                continue;
            }
            if best.is_some() {
                break;
            }
            return Ok((l, None));
        };
        let off = |p: f64| {
            let d = (p - BEST).rem_euclid(CYCLE);
            d.min(CYCLE - d) + if p < GOOD.start { 1.0 } else { 0.0 }
        };
        if best.as_ref().is_none_or(|b| off(p) < off(b.1)) {
            best = Some((l, p));
        }
        if best.as_ref().is_some_and(|b| GOOD.contains(&b.1)) {
            break;
        }
    }
    let (l, p) = best.ok_or(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    Ok((l, Some(p)))
}

/// What comparing the running tap with a fresh one showed.
enum Found {
    /// The fresh one is better.
    Better(Next),
    /// The running one is as early as a tap can be.
    Same,
    Unclear,
}

/// Watches the phase, and prepares a fresh tap when the running one has drifted too far or carries old sound.
pub fn keep(t: Arc<Timing>, pid: u32, stop: impl Fn() -> bool) {
    init();
    let forced = std::env::var("LO_SWAP").ok().and_then(|s| s.parse::<f64>().ok());
    let nap = |s: f64| {
        let b = Instant::now();
        let seen = t.breaks.load(Relaxed);
        // After a pause the tap may arrive at another moment: look again at once.
        while b.elapsed().as_secs_f64() < s && !stop() && (t.breaks.load(Relaxed) == seen || forced.is_some()) {
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let mut fails = 0u32;
    // Comparing costs a little, so an app that pauses all the time is not compared every time.
    let mut compared = Instant::now() - Duration::from_secs(60);
    nap(0.5);
    while !stop() {
        let p = t.measure();
        // A new tap is measured by the audio it delivers, so never overwrite it with a guess.
        if p.is_some() {
            t.set_phase(p);
        }
        let worn = p.is_some_and(|p| !WORN.contains(&p));
        let move_on = worn || forced.is_some();
        // Only sound can show whether the tap is late.
        let settled = fails > 0 || compared.elapsed() > Duration::from_secs(10);
        let check = t.sound.swap(false, Relaxed) && p.is_some() && t.doubt.load(Relaxed) && settled;
        if (move_on || check) && t.next.lock().unwrap().is_none() {
            compared = Instant::now();
            match prepare(&t, pid, p.unwrap_or(0.0), move_on, forced.is_some()) {
                Found::Better(n) => {
                    *t.next.lock().unwrap() = Some(n);
                    fails = 0;
                }
                Found::Same => {
                    t.doubt.store(false, Relaxed);
                    fails = 0;
                }
                Found::Unclear => fails += 1,
            }
            t.listen.store(false, SeqCst);
        }
        // Until it is known that the tap is not a late one, ask again soon. When it does not work, for instance on a
        // steady note, ask less and less often.
        let more = (1 << fails.min(5)) as f64;
        let first = t.doubt.load(Relaxed) && (check || p.is_none()) && fails < 4;
        nap(forced.unwrap_or(if first { 0.5 * more } else { 15.0 * more.min(16.0) }));
        // Offered and not taken: the audio thread could not use it. Reading must not pile up in there.
        let left = t.next.lock().unwrap().take();
        let old = t.old.lock().unwrap().take();
        drop((left, old));
    }
}

fn prepare(t: &Timing, pid: u32, old: f64, move_on: bool, any: bool) -> Found {
    urgent_thread();
    let r = (|| {
        let (tap, p) = open(pid, t, 8).ok()?;
        let p = p?;
        if move_on && !any && !GOOD.contains(&p) && (p > old || p < WORN.start) && old < CYCLE - 1.0 {
            return None;
        }
        let breaks = t.breaks.load(Relaxed);
        *t.heard.lock().unwrap() = (0, vec![]);
        t.listen.store(true, SeqCst);
        // Both deliver the same sound: compare a third of a second of it.
        let mut have: Vec<[f32; 2]> = vec![];
        let mut buf = vec![];
        let begin = Instant::now();
        let mut first = true;
        let mut came = 0;
        while begin.elapsed() < Duration::from_millis(360) {
            tap.wait(20);
            let w = now();
            while let Ok(Some((fl, _))) = tap.read(&mut buf) {
                if fl & 1 != 0 && !first {
                    have.clear();
                }
                first = false;
                came = w;
                have.append(&mut buf);
            }
        }
        let (at, a, theirs) = {
            let h = t.heard.lock().unwrap();
            let n = t.n.load(Relaxed);
            (h.0, h.1.clone(), t.arrivals[n.wrapping_sub(1) as usize % 64].load(Relaxed))
        };
        let b: Vec<f32> = have.iter().map(|v| v[0] + v[1]).collect();
        // Ends line up to within a couple of packets: compare from the end backwards.
        let n = a.len().min(b.len());
        let (sa, sb) = (a.len() - n, b.len() - n);
        // The ends carry these blocks, by the clock.
        let zero = t.ticked.load(Relaxed);
        let apart = block_of(came, zero, p) - block_of(theirs, zero, old);
        if t.breaks.load(Relaxed) != breaks {
            return None;
        }
        let found = align(&a[sa..], &b[sb..], -(apart as isize) * BLOCK as isize);
        let trace = std::env::var_os("LO_TRACE").is_some();
        if trace && found.is_none() {
            eprintln!("swap: {old:.2} to {p:.2}, blocks apart {apart}, no match in {} and {}", a.len(), b.len());
        }
        let (lag, sure) = found?;
        let late = behind(lag, apart);
        if trace {
            eprintln!("swap: {old:.2} to {p:.2}, blocks apart {apart}, lag {lag}, behind {late}, sure {sure}");
        }
        if late < 0 || (late > 0 && !sure) {
            return None;
        }
        if late == 0 && !move_on {
            return sure.then_some(Found::Same);
        }
        // a[sa + i] == b[sb + i + lag], and a[sa + i] is number at + sa + i.
        let first = at + sa as i64 - (sb as i64 + lag as i64);
        Some(Found::Better(Next { tap, have: have.into(), at: first, phase: p, breaks }))
    })();
    calm_thread();
    r.unwrap_or(Found::Unclear)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sound(n: usize) -> Vec<f32> {
        // Music-like: several notes that change, with a little noise.
        let mut seed = 99u64;
        (0..n)
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let t = i as f32 / 48000.0;
                let f = 180.0 + 90.0 * ((i / 5000) % 5) as f32;
                0.2 * (6.283 * f * t).sin() + 0.1 * (6.283 * 2.7 * f * t).sin() + 0.01 * (seed as f32 / u64::MAX as f32 - 0.5)
            })
            .collect()
    }

    #[test]
    fn two_taps_are_matched_to_the_sample() {
        let s = sound(40_000);
        for lag in [-1440isize, -480, 0, 480, 960] {
            let a = &s[3000..19_000];
            let b = &s[(3000 - lag) as usize..(19_000 - lag) as usize];
            assert_eq!(align(a, b, 0), Some((lag, true)));
        }
    }

    #[test]
    fn only_the_same_sound_is_matched() {
        let s = sound(80_000);
        assert_eq!(align(&s[..16_000], &s[50_000..66_000], 0), None);
        assert_eq!(align(&s[..16_000], &s[7..16_007], 0), None, "not a whole number of blocks");
        assert_eq!(align(&[0.0; 16_000], &[0.0; 16_000], -480), Some((-480, false)));
        assert_eq!(align(&[0.0; 16_000], &s[..16_000], 0), None);
        assert_eq!(align(&s[..500], &s[..500], 0), None);
    }

    #[test]
    fn on_a_steady_note_the_clock_decides() {
        let s: Vec<f32> = (0..20_000).map(|i| (i as f32 * std::f32::consts::TAU / 48.0).sin()).collect();
        for lag in [-960isize, -480, 0, 480] {
            assert_eq!(align(&s[..16_000], &s[..16_000], lag), Some((lag, false)));
        }
    }

    #[test]
    fn a_late_tap_is_recognised() {
        // The same sound sits further back in the new one than the clock explains.
        assert_eq!(behind(-480, 0), 1);
        assert_eq!(behind(-960, 1), 1);
        assert_eq!(behind(-480, 1), 0);
        assert_eq!(behind(0, 0), 0);
        assert_eq!(behind(0, 1), -1);
        assert_eq!(behind(480, 0), -1);
    }

    #[test]
    fn arrivals_are_put_in_the_right_block() {
        let zero = 50_000_000u64;
        let at = |block: i64, ms: f64| (zero as i64 + block * 100_000 + (ms * 1e4) as i64) as u64;
        assert_eq!(block_of(at(7, 2.9), zero, 2.9), 7);
        assert_eq!(block_of(at(7, 6.2), zero, 6.2), 7);
        assert_eq!(block_of(at(7, 9.8), zero, 9.8), 7);
        // Just after a tick: still the block before.
        assert_eq!(block_of(at(8, 0.3), zero, 0.3), 7);
        assert_eq!(block_of(at(-3, 4.0), zero, 4.0), -3);
    }

    #[test]
    fn the_queue_is_small_when_the_tap_is_early() {
        assert_eq!(queue(Some(3.0), 5.0), 24.0);
        assert_eq!(queue(Some(6.0), 5.0), 72.0);
        assert!(queue(Some(9.0), 5.0) > 200.0);
        assert_eq!(queue(None, 5.0), 540.0);
    }

    #[test]
    fn every_fault_makes_the_queue_longer() {
        for p in [0.2, 1.8, 3.0, 6.0, 9.5] {
            let (mut slack, mut q) = (5.0, queue(Some(p), 5.0));
            for _ in 0..3 {
                slack = after_fault(Some(p), slack, 17.0);
                let n = queue(Some(p), slack);
                assert!(n >= q + 100.0, "phase {p}: {q} then {n}");
                q = n;
            }
        }
    }

    #[test]
    fn phase_is_measured_around_the_circle() {
        let ticks: Vec<u64> = (0..40).map(|i| 1_000_000 + i * 100_000).collect();
        let at = |ms: f64| -> Vec<u64> {
            (2..38).map(|i| (1_000_000.0 + i as f64 * 100_000.0 + ms * 1e4 + ((i * 7) % 5) as f64 * 2000.0 - 4000.0) as u64).collect()
        };
        for want in [0.1, 1.8, 5.0, 9.9] {
            let got = median_phase(&ticks, &at(want)).unwrap();
            let d = (got - want).rem_euclid(CYCLE);
            assert!(d.min(CYCLE - d) < 0.5, "{want}: {got}");
        }
        assert_eq!(median_phase(&ticks, &[]), None);
        assert_eq!(median_phase(&[], &at(1.0)), None);
    }
}
