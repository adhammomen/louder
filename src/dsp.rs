//! Sound processing. No Windows code, no allocation after construction.

pub const RATE: f32 = 48000.0;

/// Look-ahead peak limiter, stereo-linked. Output never exceeds `ceil`.
pub struct Limiter {
    ceil: f32,
    delay: Vec<[f32; 2]>,
    pos: usize,
    /// Sliding-window minimum of the gain each sample needs.
    q: Vec<(f32, u64)>,
    head: usize,
    len: usize,
    n: u64,
    /// Moving average of the windowed minimum: it reaches the needed gain
    /// exactly when the peak leaves the delay line.
    ring: Vec<f64>,
    sum: f64,
    rel: f32,
    held: f32,
}

impl Limiter {
    pub fn new(ceil: f32, look: usize, release_s: f32) -> Self {
        Limiter {
            ceil,
            delay: vec![[0.0; 2]; look],
            pos: 0,
            q: vec![(1.0, 0); look + 2],
            head: 0,
            len: 0,
            n: 0,
            ring: vec![1.0; look + 1],
            sum: (look + 1) as f64,
            rel: (-1.0 / (release_s * RATE)).exp(),
            held: 1.0,
        }
    }

    pub fn reset(&mut self) {
        self.delay.fill([0.0; 2]);
        self.ring.fill(1.0);
        self.sum = self.ring.len() as f64;
        self.len = 0;
        self.held = 1.0;
    }

    /// Gain for the next sample, from the sample that has just arrived.
    #[inline]
    fn gain(&mut self, m: f32) -> f32 {
        let look = self.delay.len();
        let cap = self.q.len();
        let need = if m > self.ceil { self.ceil / m } else { 1.0 };
        while self.len > 0 && self.q[(self.head + self.len - 1) % cap].0 >= need {
            self.len -= 1;
        }
        self.q[(self.head + self.len) % cap] = (need, self.n);
        self.len += 1;
        // The minimum must still be held while the average looks back over `look` samples.
        if self.q[self.head].1 + (look as u64) < self.n {
            self.head = (self.head + 1) % cap;
            self.len -= 1;
        }
        let min = self.q[self.head].0;
        self.held = if min < self.held { min } else { min + (self.held - min) * self.rel };
        let r = (self.n % (look as u64 + 1)) as usize;
        self.sum += self.held as f64 - self.ring[r];
        self.ring[r] = self.held as f64;
        self.n += 1;
        (self.sum / (look + 1) as f64) as f32
    }

    #[inline]
    pub fn step(&mut self, x: [f32; 2]) -> [f32; 2] {
        let m = x[0].abs().max(x[1].abs());
        let ok = x[0].is_finite() && x[1].is_finite();
        let x = if ok { x } else { [0.0; 2] };
        let g = self.gain(if ok { m } else { 0.0 });
        let o = std::mem::replace(&mut self.delay[self.pos], x);
        self.pos = (self.pos + 1) % self.delay.len();
        [(o[0] * g).clamp(-self.ceil, self.ceil), (o[1] * g).clamp(-self.ceil, self.ceil)]
    }
}

const TAPS: usize = 32;
const PHASES: usize = 512;

/// Changes the speed of the sound by a few millionths, to follow the sound card's clock.
pub struct Drift {
    table: Vec<f32>,
    hist: Vec<[f32; 2]>,
    frac: f64,
    /// Input frames per output frame.
    pub ratio: f64,
}

impl Default for Drift {
    fn default() -> Self {
        Self::new()
    }
}

impl Drift {
    pub fn new() -> Self {
        let mut table = vec![0.0f32; (PHASES + 1) * TAPS];
        for p in 0..=PHASES {
            let d = p as f64 / PHASES as f64;
            let row = &mut table[p * TAPS..(p + 1) * TAPS];
            let mut s = 0.0;
            for (k, v) in row.iter_mut().enumerate() {
                let t = k as f64 - (TAPS / 2 - 1) as f64 - d;
                let a = std::f64::consts::PI * t;
                let sinc = if t.abs() < 1e-12 { 1.0 } else { a.sin() / a };
                let u = t / (TAPS as f64 / 2.0);
                let w = if u.abs() >= 1.0 { 0.0 } else { bessel(9.0 * (1.0 - u * u).sqrt()) / bessel(9.0) };
                *v = (sinc * w) as f32;
                s += sinc * w;
            }
            row.iter_mut().for_each(|v| *v = (*v as f64 / s) as f32);
        }
        let mut hist = Vec::with_capacity(16384);
        hist.resize(TAPS - 1, [0.0; 2]);
        Drift { table, hist, frac: 0.0, ratio: 1.0 }
    }

    /// Consumes all of `x`, writes into `out` and returns how many frames were written.
    pub fn run(&mut self, x: &[[f32; 2]], out: &mut [[f32; 2]]) -> usize {
        self.hist.extend_from_slice(x);
        let mut i = 0usize;
        let mut n = 0;
        while i + TAPS <= self.hist.len() && n < out.len() {
            let f = self.frac * PHASES as f64;
            let p = (f as usize).min(PHASES - 1);
            let a = (f - p as f64) as f32;
            let r0 = &self.table[p * TAPS..(p + 1) * TAPS];
            let r1 = &self.table[(p + 1) * TAPS..(p + 2) * TAPS];
            let h = &self.hist[i..i + TAPS];
            let mut l = 0.0;
            let mut r = 0.0;
            for k in 0..TAPS {
                let c = r0[k] + (r1[k] - r0[k]) * a;
                l += h[k][0] * c;
                r += h[k][1] * c;
            }
            out[n] = [l, r];
            n += 1;
            self.frac += self.ratio;
            while self.frac >= 1.0 {
                self.frac -= 1.0;
                i += 1;
            }
        }
        let i = i.min(self.hist.len());
        self.hist.copy_within(i.., 0);
        let left = self.hist.len() - i;
        self.hist.truncate(left);
        n
    }
}

fn bessel(x: f64) -> f64 {
    let (mut s, mut t, mut k) = (1.0, 1.0, 1.0);
    while t > 1e-12 * s {
        t *= (x / 2.0 / k) * (x / 2.0 / k);
        s += t;
        k += 1.0;
    }
    s
}

/// The middle one of the last five readings. Windows reports the queue in steps of one period, and a reading taken
/// just before or after the card's own step is a whole period off.
#[derive(Default)]
pub struct Middle {
    last: [f64; 5],
    n: usize,
}

impl Middle {
    pub fn clear(&mut self) {
        self.n = 0;
    }
    pub fn add(&mut self, v: f64) -> f64 {
        self.last[self.n % 5] = v;
        self.n += 1;
        let mut s = self.last;
        let s = &mut s[..self.n.min(5)];
        s.sort_by(f64::total_cmp);
        s[(s.len() - 1) / 2]
    }
    pub fn full(&self) -> bool {
        self.n >= 5
    }
}

/// Keeps the output queue at a target by steering the speed. Fed once per block.
pub struct Pilot {
    avg: f64,
    slow: f64,
    pub ppm: f64,
    primed: bool,
    mid: Middle,
}

impl Default for Pilot {
    fn default() -> Self {
        Self::new()
    }
}

impl Pilot {
    /// Largest speed change. 300 millionths is half a cent of pitch: nobody can hear it.
    pub const MAX: f64 = 300.0;

    pub fn new() -> Self {
        Pilot { avg: 0.0, slow: 0.0, ppm: 0.0, primed: false, mid: Middle::default() }
    }
    pub fn reset(&mut self) {
        self.primed = false;
        self.mid.clear();
    }
    /// `err` = queued frames minus the target, `dt` = seconds since the last call. Returns the ratio.
    pub fn step(&mut self, err: f64, dt: f64) -> f64 {
        let err = self.mid.add(err);
        if !self.mid.full() {
            self.ppm = self.slow;
            return 1.0 + self.ppm * 1e-6;
        }
        if !self.primed {
            self.avg = err;
            self.primed = true;
        }
        self.avg += (err - self.avg) * (dt / 2.0).min(1.0);
        // Remove the error over about twenty seconds, and learn the steady drift over minutes.
        let p = self.avg / (RATE as f64 * 20.0) * 1e6;
        if p.abs() < Self::MAX {
            self.slow = (self.slow + p * dt / 120.0).clamp(-200.0, 200.0);
        }
        self.ppm = (p + self.slow).clamp(-Self::MAX, Self::MAX);
        1.0 + self.ppm * 1e-6
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(seed: &mut u64) -> f32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed as f64 / u64::MAX as f64 * 2.0 - 1.0) as f32
    }

    #[test]
    fn limiter_is_right_even_without_the_final_clamp() {
        let mut s = 7;
        let mut l = Limiter::new(0.9, 72, 0.12);
        let mut worst = 0.0f32;
        let mut buf = std::collections::VecDeque::from(vec![0.0f32; 72]);
        for i in 0..400_000u32 {
            let x = noise(&mut s) * if i % 9000 < 40 { 30.0 } else { 0.8 };
            buf.push_back(x);
            let g = l.gain(x.abs());
            worst = worst.max((buf.pop_front().unwrap() * g).abs());
        }
        assert!(worst < 0.9 * 1.0001, "{worst}");
    }

    #[test]
    fn limiter_leaves_quiet_sound_untouched() {
        let mut s = 3;
        let mut l = Limiter::new(0.98, 72, 0.12);
        let x: Vec<f32> = (0..20_000).map(|_| noise(&mut s) * 0.9).collect();
        let o: Vec<f32> = x.iter().map(|v| l.step([*v, *v])[0]).collect();
        for i in 72..x.len() {
            assert!((o[i] - x[i - 72]).abs() < 1e-5);
        }
    }

    #[test]
    fn limiter_survives_bad_numbers() {
        let mut l = Limiter::new(0.98, 72, 0.12);
        for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5] {
            for _ in 0..200 {
                let o = l.step([v, -v]);
                assert!(o[0].abs() <= 0.98 && o[1].abs() <= 0.98);
                let o = l.step([0.1, v]);
                assert!(o[0].abs() <= 0.98 && o[1].abs() <= 0.98);
            }
        }
        let mut last = 0.0;
        for _ in 0..100_000 {
            last = l.step([0.5, 0.5])[0];
        }
        assert!((last - 0.5).abs() < 1e-3);
    }

    /// A tone through the resampler against the ideal tone: signal to error in dB.
    fn tone_error(f: f64, ratio: f64) -> f64 {
        let mut d = Drift::new();
        d.ratio = ratio;
        let tau = 2.0 * std::f64::consts::PI;
        let x: Vec<[f32; 2]> = (0..48000).map(|i| [(0.5 * (tau * f * i as f64 / 48000.0).sin()) as f32; 2]).collect();
        let mut out = vec![[0.0; 2]; 49000];
        let mut n = 0;
        for c in x.chunks(480) {
            let k = d.run(c, &mut out[n..]);
            n += k;
        }
        assert!((n as f64 - 48000.0 / ratio).abs() < 40.0, "{n}");
        let w = tau * f * ratio / 48000.0;
        let (a, b) = (2000, 46000);
        // Least squares fit of sine and cosine.
        let (mut cc, mut ss, mut cs, mut cy, mut sy) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, o) in out.iter().enumerate().take(b).skip(a) {
            let (c, s, y) = ((w * i as f64).cos(), (w * i as f64).sin(), o[0] as f64);
            cc += c * c;
            ss += s * s;
            cs += c * s;
            cy += c * y;
            sy += s * y;
        }
        let det = cc * ss - cs * cs;
        let (c, s) = ((cy * ss - sy * cs) / det, (sy * cc - cy * cs) / det);
        let e: f64 = (a..b).map(|i| (out[i][0] as f64 - c * (w * i as f64).cos() - s * (w * i as f64).sin()).powi(2)).sum();
        10.0 * ((c * c + s * s) / 2.0 / (e / (b - a) as f64)).log10()
    }

    #[test]
    fn drift_is_clean() {
        for (f, want) in [(100.0, 95.0), (1000.0, 95.0), (10000.0, 85.0), (16000.0, 75.0)] {
            for r in [1.0, 1.00005, 0.99995, 1.0003] {
                let snr = tone_error(f, r);
                println!("{f} Hz ratio {r}: {snr:.1} dB");
                assert!(snr > want, "{f} Hz ratio {r}: {snr:.1} dB");
            }
        }
    }

    #[test]
    fn pilot_ignores_stray_readings() {
        let mut p = Pilot::new();
        let mut worst = 0.0f64;
        for i in 0..3000 {
            let stray = if i % 8 < 2 { if i % 16 < 8 { -480.0 } else { 480.0 } } else { 0.0 };
            p.step(stray, 0.01);
            worst = worst.max(p.ppm.abs());
        }
        assert!(worst < 1.0, "steered by {worst} millionths");
    }

    #[test]
    fn pilot_never_bends_the_pitch_audibly() {
        let mut p = Pilot::new();
        for _ in 0..3000 {
            p.step(-480.0, 0.01);
            assert!(p.ppm.abs() <= 300.0);
        }
    }

    #[test]
    fn pilot_follows_a_wrong_clock() {
        for off in [-150.0, -4.0, 0.0, 4.0, 150.0] {
            let mut p = Pilot::new();
            let mut q = 900.0;
            let mut worst_late = 0.0f64;
            for i in 0..120_000 {
                let r = p.step(q - 500.0, 0.01);
                // 480 in at the capture clock, played at a clock `off` millionths faster.
                q += 480.0 / r - 480.0 * (1.0 + off * 1e-6);
                if i > 60_000 {
                    worst_late = worst_late.max((q - 500.0f64).abs());
                }
                assert!(q > 100.0 && q < 1200.0, "offset {off}: queue {q}");
            }
            assert!(worst_late < 30.0, "offset {off}: {worst_late}");
        }
    }
}
