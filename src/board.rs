//! The list of apps that make sound, and what the user wants for each.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::engine::Boost;
use crate::keep::*;
use crate::wasapi::*;

pub const MAX: f32 = 400.0;

/// What the user asked for. Remembered per program.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Want {
    pub percent: f32,
    pub level: f32,
    pub eq: [f32; 5],
}

impl Default for Want {
    fn default() -> Self {
        Want { percent: 100.0, level: 0.0, eq: [0.0; 5] }
    }
}

impl Want {
    /// Windows can do everything else by itself.
    pub fn needs_engine(&self) -> bool {
        self.percent > 100.5 || self.level > 0.01 || self.eq.iter().any(|v| v.abs() > 0.05)
    }
    fn line(&self) -> String {
        let e: Vec<String> = self.eq.iter().map(|v| v.to_string()).collect();
        format!("{} {} {}", self.percent, self.level, e.join(" "))
    }
    fn parse(s: &str) -> Option<Want> {
        let v: Vec<f32> = s.split(' ').map(|x| x.parse().ok().filter(|f: &f32| f.is_finite())).collect::<Option<_>>()?;
        if v.len() != 7 {
            return None;
        }
        Some(Want {
            percent: v[0].clamp(0.0, MAX),
            level: v[1].clamp(0.0, 1.0),
            eq: std::array::from_fn(|i| v[2 + i].clamp(-12.0, 12.0)),
        })
    }
}

#[derive(Clone)]
pub struct App {
    /// The program's path in lower case: how it is remembered.
    pub key: String,
    pub name: String,
    pub path: String,
    pub playing: bool,
    /// Has played something since we started: such apps come first.
    pub heard: bool,
    pub peak: f32,
    pub boosted: bool,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct Board {
    pub apps: Mutex<Vec<App>>,
    pub want: Mutex<HashMap<String, Want>>,
    /// Programs the user has changed since they were last applied.
    touched: Mutex<HashSet<String>>,
    changed: Mutex<HashMap<String, Instant>>,
    pub stop: AtomicBool,
    /// Every volume has been given back.
    pub ended: AtomicBool,
    pub repaired: std::sync::atomic::AtomicUsize,
    file: Option<PathBuf>,
}

impl Board {
    pub fn open(file: Option<PathBuf>) -> Arc<Board> {
        let mut m = HashMap::new();
        if let Some(t) = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()) {
            for l in t.lines() {
                if let Some((k, w)) = l.split_once('\t').and_then(|(w, k)| Some((k, Want::parse(w)?))) {
                    m.insert(k.to_string(), w);
                }
            }
        }
        Arc::new(Board { want: Mutex::new(m), file, ..Default::default() })
    }
    pub fn get(&self, key: &str) -> Want {
        self.want.lock().unwrap().get(key).copied().unwrap_or_default()
    }
    pub fn set(&self, key: &str, w: Want) {
        self.want.lock().unwrap().insert(key.into(), w);
        self.changed.lock().unwrap().insert(key.into(), Instant::now());
        self.touched.lock().unwrap().insert(key.into());
    }
    /// Takes every boost and tone change off. Ordinary volumes stay where the user put them.
    pub fn calm(&self) {
        let keys: Vec<(String, Want)> = self.want.lock().unwrap().iter().map(|(k, w)| (k.clone(), *w)).collect();
        for (k, w) in keys {
            if w.needs_engine() {
                self.set(&k, Want { percent: w.percent.min(100.0), ..Default::default() });
            }
        }
    }
    fn store(&self) {
        let Some(f) = &self.file else { return };
        let m = self.want.lock().unwrap();
        let t: String =
            m.iter().filter(|(_, w)| **w != Want::default()).map(|(k, w)| format!("{}\t{k}\n", w.line())).collect();
        let tmp = f.with_extension("new");
        if std::fs::write(&tmp, t).is_ok() {
            let _ = std::fs::rename(tmp, f);
        }
    }

    /// Runs until `stop`: follows the apps, applies what is wanted, repairs anything left turned down.
    pub fn run(self: &Arc<Self>) {
        init();
        recover();
        let keeper = Arc::new(Keeper::new(true));
        // One for each running copy of a program: two windows of a player are two separate sounds.
        let mut boosts: HashMap<(String, u32), Boost> = HashMap::new();
        let mut errors: HashMap<String, (String, Instant)> = HashMap::new();
        let mut info: HashMap<u32, Option<(String, String)>> = HashMap::new();
        let mut heard: HashSet<String> = HashSet::new();
        let new = Arc::new(AtomicBool::new(true));
        let n2 = new.clone();
        let mut mixer = Mixer::new(Arc::new(move |_| n2.store(true, SeqCst)));
        let mut groups: HashMap<String, Group> = HashMap::new();
        let mut full = Instant::now() - Duration::from_secs(9);
        let mut news = Instant::now();
        let mut dirty = None::<Instant>;
        let mut round = 0u64;
        while !self.stop.load(SeqCst) {
            let found = new.swap(false, SeqCst);
            let seen = !crate::tray::hidden();
            round += 1;
            let devices = mixer.changed();
            if devices {
                mixer.refresh();
            }
            if found || devices {
                news = Instant::now();
            }
            // Asking Windows for everything is slow. It tells us when something new appears, so look often only for a
            // while after that. Most rounds only read the meters.
            let rest = if news.elapsed() < Duration::from_secs(3) { 500 } else { 4000 };
            if found || devices || full.elapsed() > Duration::from_millis(rest) {
                let all = mixer.sessions();
                let fixed = sweep(&all);
                self.repaired.fetch_add(fixed, SeqCst);
                groups = group(&all, &processes(), &mut info);
                full = Instant::now();
            }
            let touched: HashSet<String> = std::mem::take(&mut *self.touched.lock().unwrap());
            if !touched.is_empty() {
                dirty = Some(Instant::now());
            }
            if dirty.is_some_and(|d| d.elapsed() > Duration::from_millis(800)) {
                self.store();
                dirty = None;
            }
            boosts.retain(|_, b| !b.shared.gone.load(SeqCst));
            let mut list = Vec::new();
            for (key, g) in &groups {
                let key = key.clone();
                let mut w = self.get(&key);
                // Follow the Windows mixer, unless the user is moving our slider right now.
                let busy = self.changed.lock().unwrap().get(&key).is_some_and(|t| t.elapsed() < Duration::from_millis(600));
                if (round % 3 == 0 || found) && !busy && w.percent <= 100.5 && let Some(s) = g.sessions.first() {
                    let p = (s.slider() * 100.0).round();
                    if (p - w.percent).abs() >= 1.0 {
                        w.percent = p;
                        self.want.lock().unwrap().insert(key.clone(), w);
                    }
                }
                boosts.retain(|(k, root), _| *k != key || (w.needs_engine() && g.roots.contains_key(root)));
                if touched.contains(&key) {
                    errors.remove(&key);
                    for s in &g.sessions {
                        s.set_slider((w.percent / 100.0).clamp(0.0, 1.0));
                    }
                }
                let blocked = errors.get(&key).is_some_and(|e| e.1.elapsed() < Duration::from_secs(5));
                let playing = g.sessions.iter().any(|s| s.active());
                for (root, family) in &g.roots {
                    let id = (key.clone(), *root);
                    let sounds = g.sessions.iter().any(|s| family.contains(&s.pid) && s.active());
                    if !w.needs_engine() || boosts.contains_key(&id) || blocked || !sounds {
                        continue;
                    }
                    match Boost::start(*root, w.percent.max(100.0) / 100.0, 0.98, keeper.clone()) {
                        Ok(b) => {
                            errors.remove(&key);
                            boosts.insert(id, b);
                        }
                        Err(e) => {
                            errors.insert(key.clone(), (e, Instant::now()));
                        }
                    }
                }
                let mine: Vec<&Boost> = boosts.iter().filter(|(k, _)| k.0 == key).map(|x| x.1).collect();
                for b in &mine {
                    let s = &b.shared;
                    s.set_gain(w.percent.max(100.0) / 100.0);
                    s.set_level(w.level);
                    (0..5).for_each(|i| s.set_eq(i, w.eq[i]));
                }
                list.push(App {
                    peak: if mine.is_empty() && (!seen || !playing) {
                        0.0
                    } else if mine.is_empty() {
                        g.sessions.iter().map(Sess::peak).fold(0.0, f32::max)
                    } else {
                        mine.iter().map(|b| b.shared.stats.peak()).fold(0.0, f32::max)
                    },
                    boosted: !mine.is_empty(),
                    error: errors
                        .get(&key)
                        .map(|e| e.0.clone())
                        .or_else(|| mine.iter().any(|b| b.shared.deaf()).then(|| crate::engine::CALL.into())),
                    name: g.name.clone(),
                    path: g.path.clone(),
                    playing,
                    heard: heard.contains(&key) || (playing && heard.insert(key.clone())),
                    key,
                });
            }
            list.sort_by_key(|a| (!a.heard, a.name.to_lowercase()));
            *self.apps.lock().unwrap() = list;
            let t = Instant::now();
            let lively = self.apps.lock().unwrap().iter().any(|a| a.peak > 0.0);
            let nap = if found { 20 } else if seen && lively { 100 } else { 300 };
            while t.elapsed() < Duration::from_millis(nap)
                && !new.load(SeqCst)
                && self.touched.lock().unwrap().is_empty()
                && !self.stop.load(SeqCst)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        drop(boosts);
        keeper.put_back(|_| true);
        self.store();
        self.ended.store(true, SeqCst);
    }
}

struct Group {
    name: String,
    path: String,
    /// The first process of each running copy, with everything it started.
    roots: HashMap<u32, HashSet<u32>>,
    sessions: Vec<Sess>,
}

/// One row per program: a browser's ten processes are one app.
fn group(all: &[Sess], procs: &[Proc], info: &mut HashMap<u32, Option<(String, String)>>) -> HashMap<String, Group> {
    let by: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    info.retain(|p, _| by.contains_key(p));
    let me = std::process::id();
    let mut out: HashMap<String, Group> = HashMap::new();
    for s in all {
        if s.pid == 0 || s.pid == me || s.expired() || by.get(&s.pid).is_some_and(|p| crate::keep::US.contains(&p.exe.as_str())) {
            continue;
        }
        let Some(p) = by.get(&s.pid) else { continue };
        let mut root = *p;
        while let Some(up) = by.get(&root.parent)
            && up.exe.eq_ignore_ascii_case(&root.exe)
            && up.pid != root.pid
        {
            root = up;
        }
        let Some((path, name)) = info.entry(root.pid).or_insert_with(|| describe(root.pid)) else { continue };
        let key = path.to_lowercase();
        let g = out.entry(key).or_insert_with(|| Group {
            name: name.clone(),
            path: path.clone(),
            roots: HashMap::new(),
            sessions: vec![],
        });
        // A copy started by another copy through something else is already part of it.
        if !g.roots.values().any(|f| f.contains(&root.pid)) {
            let f = tree_in(root.pid, procs);
            g.roots.retain(|r, _| !f.contains(r));
            g.roots.insert(root.pid, f);
        }
        g.sessions.push(s.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wants_survive_saving() {
        let w = Want { percent: 250.0, level: 0.5, eq: [1.0, -2.5, 0.0, 3.0, -12.0] };
        assert_eq!(Want::parse(&w.line()), Some(w));
        assert_eq!(Want::parse("nonsense"), None);
        assert_eq!(Want::parse("NaN 0 0 0 0 0 0"), None);
        assert_eq!(Want::parse("99999 7 50 0 0 0 0").unwrap().percent, MAX);
    }

    #[test]
    fn plain_volume_needs_no_engine() {
        assert!(!Want::default().needs_engine());
        assert!(!Want { percent: 40.0, ..Default::default() }.needs_engine());
        assert!(Want { percent: 150.0, ..Default::default() }.needs_engine());
        assert!(Want { level: 0.5, ..Default::default() }.needs_engine());
    }
}
