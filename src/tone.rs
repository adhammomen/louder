//! Equaliser and loudness leveller. No Windows code.
use crate::dsp::RATE;

/// A standard second-order filter (RBJ cookbook), stereo.
#[derive(Clone, Copy, Default)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    z: [[f32; 2]; 2],
}

#[derive(Clone, Copy)]
enum Kind {
    Low,
    Peak,
    High,
}

impl Biquad {
    fn set(&mut self, kind: Kind, f: f32, db: f32) {
        let a = 10f64.powf(db as f64 / 40.0);
        let w = 2.0 * std::f64::consts::PI * f as f64 / RATE as f64;
        let (s, c) = w.sin_cos();
        let (b, d) = match kind {
            Kind::Peak => {
                let al = s / (2.0 * 0.8);
                ([1.0 + al * a, -2.0 * c, 1.0 - al * a], [1.0 + al / a, -2.0 * c, 1.0 - al / a])
            }
            _ => {
                let al = s / 2.0 * 2f64.sqrt();
                let q = 2.0 * a.sqrt() * al;
                let k = if matches!(kind, Kind::Low) { 1.0 } else { -1.0 };
                (
                    [
                        a * ((a + 1.0) - k * (a - 1.0) * c + q),
                        k * 2.0 * a * ((a - 1.0) - k * (a + 1.0) * c),
                        a * ((a + 1.0) - k * (a - 1.0) * c - q),
                    ],
                    [
                        (a + 1.0) + k * (a - 1.0) * c + q,
                        -k * 2.0 * ((a - 1.0) + k * (a + 1.0) * c),
                        (a + 1.0) + k * (a - 1.0) * c - q,
                    ],
                )
            }
        };
        self.b = [(b[0] / d[0]) as f32, (b[1] / d[0]) as f32, (b[2] / d[0]) as f32];
        self.a = [(d[1] / d[0]) as f32, (d[2] / d[0]) as f32];
    }

    #[inline]
    fn step(&mut self, x: [f32; 2]) -> [f32; 2] {
        let mut o = [0.0; 2];
        for c in 0..2 {
            let y = self.b[0] * x[c] + self.z[c][0];
            self.z[c][0] = self.b[1] * x[c] - self.a[0] * y + self.z[c][1];
            self.z[c][1] = self.b[2] * x[c] - self.a[1] * y;
            o[c] = y;
        }
        o
    }
}

pub const BANDS: [f32; 5] = [80.0, 250.0, 1000.0, 4000.0, 10000.0];

/// Five bands, up to 12 dB each way. Moving a band is smooth.
#[derive(Default)]
pub struct Eq {
    now: [f32; 5],
    f: [Biquad; 5],
    fresh: bool,
}

impl Eq {
    /// Processes one block, moving towards `want` decibels.
    pub fn run(&mut self, x: &mut [[f32; 2]], want: &[f32; 5]) {
        if !self.fresh {
            for (i, b) in self.f.iter_mut().enumerate() {
                b.set(kind(i), BANDS[i], self.now[i]);
            }
            self.fresh = true;
        }
        if want.iter().chain(&self.now).all(|v| v.abs() < 0.01) {
            return;
        }
        for c in x.chunks_mut(32) {
            for i in 0..5 {
                let w = if want[i].is_finite() { want[i].clamp(-12.0, 12.0) } else { 0.0 };
                if (w - self.now[i]).abs() > 0.005 {
                    self.now[i] += (w - self.now[i]) * 0.04;
                    self.f[i].set(kind(i), BANDS[i], self.now[i]);
                }
            }
            for v in c {
                for b in &mut self.f {
                    *v = b.step(*v);
                }
            }
        }
    }

    pub fn reset(&mut self) {
        for b in &mut self.f {
            b.z = Default::default();
        }
    }
}

fn kind(i: usize) -> Kind {
    match i {
        0 => Kind::Low,
        4 => Kind::High,
        _ => Kind::Peak,
    }
}

/// "Stop the loud bits": brings whispers and explosions closer together.
/// Works on the app's own level, before any boost.
pub struct Level {
    fast: f32,
    slow: f32,
    gain: f32,
}

impl Default for Level {
    fn default() -> Self {
        Level { fast: 0.0, slow: 0.0, gain: 1.0 }
    }
}

impl Level {
    /// `amount` 0 = off, 1 = strongest.
    pub fn run(&mut self, x: &mut [[f32; 2]], amount: f32) {
        let amount = if amount.is_finite() { amount.clamp(0.0, 1.0) } else { 0.0 };
        if amount <= 0.0 && (self.gain - 1.0).abs() < 1e-4 {
            self.gain = 1.0;
            return;
        }
        // One millisecond at a time: quick to notice loud, slow to forget it.
        for c in x.chunks_mut(48) {
            let mut p = c.iter().map(|v| v[0] * v[0] + v[1] * v[1]).sum::<f32>() / (2.0 * c.len() as f32);
            if !p.is_finite() {
                p = 0.0;
            }
            let k = if p > self.fast { 0.12 } else { 0.004 };
            self.fast += (p - self.fast) * k;
            self.slow += (p - self.slow) * 0.0004;
            let (f, s) = (db(self.fast), db(self.slow));
            // Loud above -24 dB is pressed 4:1. Quiet passages are lifted by up to 9 dB, hiss and silence are not.
            let press = -(f + 24.0).max(0.0) * 0.75;
            let lift = if f < -55.0 { 0.0 } else { (-27.0 - f.max(s - 12.0)).clamp(0.0, 12.0) * 0.75 };
            let to = 10f32.powf((press + lift) * amount / 20.0);
            let start = self.gain;
            let rate = if to < self.gain { 0.25 } else { 0.006 };
            self.gain += (to - self.gain) * rate;
            let step = (self.gain - start) / c.len() as f32;
            let mut g = start;
            for v in c {
                g += step;
                v[0] *= g;
                v[1] *= g;
            }
        }
    }
}

fn db(p: f32) -> f32 {
    10.0 * (p + 1e-12).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(f: f32, a: f32, n: usize) -> Vec<[f32; 2]> {
        (0..n)
            .map(|i| [a * (2.0 * std::f32::consts::PI * (f as f64 * i as f64 / 48000.0).fract() as f32).sin(); 2])
            .collect()
    }

    fn rms(x: &[[f32; 2]]) -> f32 {
        (x.iter().map(|v| v[0] * v[0]).sum::<f32>() / x.len() as f32).sqrt()
    }

    #[test]
    fn each_band_gives_its_decibels() {
        for i in 0..5 {
            for want in [-12.0, -6.0, 6.0, 12.0] {
                let mut e = Eq::default();
                let mut bands = [0.0; 5];
                bands[i] = want;
                // Shelves are measured well past their corner.
                let f = [20.0, 250.0, 1000.0, 4000.0, 19000.0][i];
                let mut x = sine(f, 0.1, 96000);
                for c in x.chunks_mut(480) {
                    e.run(c, &bands);
                }
                let got = 20.0 * (rms(&x[48000..]) / (0.1 / 2f32.sqrt())).log10();
                assert!((got - want).abs() < 0.8, "band {i}: wanted {want}, got {got}");
            }
        }
    }

    #[test]
    fn flat_changes_nothing_at_all() {
        let x = sine(440.0, 0.3, 4800);
        let mut y = x.clone();
        Eq::default().run(&mut y, &[0.0; 5]);
        Level::default().run(&mut y, 0.0);
        assert_eq!(x, y);
    }

    #[test]
    fn moving_a_band_never_clicks() {
        let mut e = Eq::default();
        let mut x = sine(200.0, 0.1, 96000);
        for (k, c) in x.chunks_mut(480).enumerate() {
            let v = if k / 20 % 2 == 0 { 12.0 } else { -12.0 };
            e.run(c, &[v, -v, v, -v, v]);
        }
        // A 200 Hz sine moves by at most 0.0026 a sample, four times that when boosted 12 dB.
        let worst = x.windows(2).map(|w| (w[1][0] - w[0][0]).abs()).fold(0.0, f32::max);
        assert!(worst < 0.0026 * 4.0 * 1.6, "{worst}");
    }

    #[test]
    fn leveller_brings_loud_and_quiet_together() {
        let mut l = Level::default();
        let mut quiet = sine(300.0, 0.02, 48000 * 6);
        let mut loud = sine(300.0, 0.8, 48000 * 3);
        let before = 20.0 * (rms(&loud) / rms(&quiet)).log10();
        for c in quiet.chunks_mut(480) {
            l.run(c, 1.0);
        }
        for c in loud.chunks_mut(480) {
            l.run(c, 1.0);
        }
        let after = 20.0 * (rms(&loud[48000..]) / rms(&quiet[48000 * 4..])).log10();
        println!("{before:.1} dB apart became {after:.1}");
        assert!(before > 31.0 && after < 14.0, "{before} {after}");
    }

    #[test]
    fn leveller_does_not_raise_hiss_or_break_on_bad_numbers() {
        let mut l = Level::default();
        let mut x = sine(3000.0, 0.0005, 48000 * 4);
        for c in x.chunks_mut(480) {
            l.run(c, 1.0);
        }
        assert!(rms(&x[96000..]) < 0.0005);
        let mut bad = vec![[f32::NAN, 1.0]; 480];
        l.run(&mut bad, 1.0);
        let mut x = sine(300.0, 0.1, 48000);
        l.run(&mut x, 1.0);
        assert!(x.iter().all(|v| v[0].is_finite()));
    }
}
