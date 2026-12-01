//! Turning apps down, and above all putting them back.
//!
//! Windows saves an app's channel volume and the volume mixer cannot show it. If we leave it turned down, the app
//! stays almost silent for ever and nobody can see why. So there are three layers: the engine and the watchdog each
//! restore at the moment a process ends, and the guard repairs anything found at our signature value.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::wasapi::*;

/// About -40 dB. The odd value is our signature: nothing else sets exactly this.
pub const ATT: f32 = 0.010_375_977;

pub fn down(v: f32) -> bool {
    (v - ATT).abs() < ATT * 0.02
}

/// Sessions this process holds down, with the volumes to give back.
#[derive(Default)]
pub struct Keeper {
    pub held: Mutex<HashMap<String, Sess>>,
    pub orig: Mutex<HashMap<String, Vec<f32>>>,
    waiting: Mutex<HashSet<u32>>,
    /// The watchdog's copy must not touch the journal file.
    pub journal: bool,
}

impl Keeper {
    pub fn new(journal: bool) -> Keeper {
        Keeper { journal, ..Default::default() }
    }

    /// The saved volume can only be repaired in the instant the app's process ends, so wait for that on a thread of
    /// its own with the session already in hand. 200 ms later is too late.
    pub fn watch(self: &Arc<Self>, pid: u32) {
        if !self.waiting.lock().unwrap().insert(pid) {
            return;
        }
        let k = self.clone();
        std::thread::spawn(move || {
            init();
            urgent_thread();
            if let Some(w) = Wait::open(pid) {
                while !w.ended(u32::MAX) {}
            }
            k.put_back(|s| s.pid == pid);
            k.waiting.lock().unwrap().remove(&pid);
        });
    }

    /// Gives volumes back and forgets those sessions. The journal forgets them too.
    pub fn put_back(&self, f: impl Fn(&Sess) -> bool) -> usize {
        let mut held = self.held.lock().unwrap();
        let mut orig = self.orig.lock().unwrap();
        let ids: Vec<String> = held.iter().filter(|(_, s)| f(s)).map(|(k, _)| k.clone()).collect();
        for id in &ids {
            if let (Some(s), Some(o)) = (held.remove(id), orig.remove(id)) {
                s.set_channels(&o);
            }
        }
        if self.journal && !ids.is_empty() {
            let p = journal_of(std::process::id());
            let _ = if orig.is_empty() { fs::remove_file(p) } else { save(&p, &orig) };
        }
        ids.len()
    }

    /// Remembers a session's own volumes. Never records our signature as the app's own volume.
    pub fn remember(&self, s: &Sess) -> bool {
        let v = s.channels();
        if v.is_empty() {
            return false;
        }
        let v = if down(v[0]) { vec![1.0; v.len()] } else { v };
        self.orig.lock().unwrap().entry(s.id.clone()).or_insert(v);
        true
    }
}

pub fn journal_dir() -> PathBuf {
    // Never beside the program: that folder may be read-only, and it may be a different one tomorrow.
    let d = std::env::var_os("LO_DIR").map(PathBuf::from).unwrap_or_else(|| {
        std::env::var_os("LOCALAPPDATA").map(|p| Path::new(&p).join("Louder")).unwrap_or_else(std::env::temp_dir)
    });
    let _ = fs::create_dir_all(&d);
    d
}

pub fn journal_of(pid: u32) -> PathBuf {
    journal_dir().join(format!("journal-{pid}.txt"))
}

pub fn journals() -> Vec<(u32, PathBuf)> {
    let Ok(d) = fs::read_dir(journal_dir()) else { return vec![] };
    d.flatten()
        .filter_map(|e| {
            let n = e.file_name().into_string().ok()?;
            let pid = n.strip_prefix("journal-")?.strip_suffix(".txt")?.parse().ok()?;
            Some((pid, e.path()))
        })
        .collect()
}

/// Written before the first volume is touched, and forced to disk.
pub fn save(path: &Path, m: &HashMap<String, Vec<f32>>) -> std::io::Result<()> {
    let tmp = path.with_extension("new");
    let mut f = fs::File::create(&tmp)?;
    for (id, v) in m {
        let v: Vec<String> = v.iter().map(|x| x.to_string()).collect();
        writeln!(f, "{}\t{}", v.join(" "), id)?;
    }
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, path)
}

pub fn load(path: &Path) -> HashMap<String, Vec<f32>> {
    let mut m = HashMap::new();
    for l in fs::read_to_string(path).unwrap_or_default().lines() {
        if let Some((v, id)) = l.split_once('\t') {
            let v: Vec<f32> = v.split(' ').filter_map(|x| x.parse().ok()).collect();
            if !v.is_empty() {
                m.insert(id.to_string(), v);
            }
        }
    }
    m
}

/// Gives back what a journal remembers. Matches the app even if its session got a new identifier.
pub fn restore(path: &Path) -> usize {
    let want = load(path);
    let mut n = 0;
    for s in sessions() {
        let o = want.get(&s.id).or_else(|| want.iter().find(|w| app_of(w.0) == s.app()).map(|w| w.1));
        if let Some(o) = o {
            let v = s.channels();
            if v.iter().any(|x| down(*x)) && s.set_channels(&fit(o, v.len())) {
                n += 1;
            }
        }
    }
    n
}

fn fit(o: &[f32], n: usize) -> Vec<f32> {
    if o.len() == n { o.to_vec() } else { vec![1.0; n] }
}

/// Our own programs.
pub const US: [&str; 2] = ["lo.exe", "louder.exe"];

/// True while the process that wrote a journal is alive. A program that got the same number later started after the
/// journal was written. The file name proves nothing: people rename programs, and browsers add a number to them.
fn ours(pid: u32, journal: &Path) -> bool {
    if pid == std::process::id() {
        return true;
    }
    let wrote = fs::metadata(journal).and_then(|m| m.modified()).ok();
    let wrote = wrote.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    // Windows counts tenths of a microsecond from 1601. Some drives round file times, so allow three seconds.
    let wrote = wrote.map(|d| (d.as_nanos() / 100) as u64 + 116_444_736_000_000_000);
    matches!((started(pid), wrote), (Some(s), Some(w)) if s <= w + 30_000_000)
}

/// Journals whose owner is gone: a crash or a power cut.
pub fn recover() -> usize {
    let mut n = 0;
    for (pid, path) in journals() {
        if !ours(pid, &path) {
            n += restore(&path);
            let _ = fs::remove_file(path);
        }
    }
    n
}

/// Everything at our signature that no living engine holds is put back to full. Returns how many were repaired.
pub fn sweep(all: &[Sess]) -> usize {
    let mut live = HashSet::new();
    let mut fixed = 0;
    let mut read = false;
    for s in all {
        let v = s.channels();
        if v.is_empty() || !v.iter().all(|x| down(*x)) {
            continue;
        }
        if !read {
            read = true;
            for (pid, path) in journals() {
                if ours(pid, &path) {
                    live.extend(load(&path).into_keys().map(|k| app_of(&k).to_string()));
                }
            }
        }
        if !live.contains(s.app()) && !s.expired() && s.set_channels(&vec![1.0; v.len()]) {
            fixed += 1;
        }
    }
    fixed
}

/// Runs until `secs` have passed: the resident repairman.
pub fn guard(secs: f64) -> usize {
    init();
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let f2 = flag.clone();
    let mut mixer = Mixer::new(Arc::new(move |_| f2.store(true, std::sync::atomic::Ordering::SeqCst)));
    let t = Instant::now();
    let mut last = Instant::now();
    let mut n = 0;
    while t.elapsed().as_secs_f64() < secs {
        let hit = flag.swap(false, std::sync::atomic::Ordering::SeqCst);
        if hit || last.elapsed() > Duration::from_millis(1000) {
            if last.elapsed() > Duration::from_millis(1000) {
                mixer.refresh();
                last = Instant::now();
            }
            let k = sweep(&mixer.sessions());
            if k > 0 {
                println!("guard repaired {k}");
            }
            n += k;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    n
}

/// A second process that gives every volume back if the engine or the app dies without warning.
pub fn watchdog(engine: u32) {
    init();
    high_priority();
    let path = journal_of(engine);
    let k = Arc::new(Keeper::default());
    if let Some(w) = Wait::open(engine) {
        let mut seen = HashSet::new();
        while !w.ended(200) {
            let m = load(&path);
            if m.keys().any(|id| !seen.contains(id)) {
                for s in sessions() {
                    if let Some(o) = m.get(&s.id)
                        && seen.insert(s.id.clone())
                    {
                        let pid = s.pid;
                        k.orig.lock().unwrap().insert(s.id.clone(), o.clone());
                        k.held.lock().unwrap().insert(s.id.clone(), s);
                        k.watch(pid);
                    }
                }
            }
        }
    }
    k.put_back(|_| true);
    if path.exists() {
        restore(&path);
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_round_trip() {
        let p = std::env::temp_dir().join(format!("lo-test-{}.txt", std::process::id()));
        let mut m = HashMap::new();
        m.insert("{0.0.0}|\\Device\\a b.exe%b{g}|1%b12".to_string(), vec![1.0, 0.5]);
        m.insert("x".to_string(), vec![0.010_375_977]);
        save(&p, &m).unwrap();
        assert_eq!(load(&p), m);
        save(&p, &m).unwrap();
        let _ = fs::remove_file(p);
    }

    #[test]
    fn a_journal_belongs_to_whoever_was_running_when_it_was_written() {
        let d = std::env::temp_dir();
        let mut c = std::process::Command::new("cmd").args(["/c", "ping -n 20 127.0.0.1 >nul"]).spawn().unwrap();
        let p = d.join(format!("lo-own-{}.txt", c.id()));
        fs::write(&p, "x").unwrap();
        assert!(ours(c.id(), &p), "its writer is alive");
        let f = fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
        drop(f);
        assert!(!ours(c.id(), &p), "a newer program with the same number");
        let _ = c.kill();
        let _ = c.wait();
        fs::write(&p, "x").unwrap();
        assert!(!ours(c.id(), &p), "nobody alive");
        let _ = fs::remove_file(p);
    }

    #[test]
    fn names() {
        assert_eq!(app_of("{0.0.0}|\\Device\\a.exe%b{g}|1%b12"), "|\\Device\\a.exe");
        assert_eq!(app_of("strange"), "strange");
        assert!(down(ATT) && !down(0.0) && !down(1.0) && !down(0.0115));
    }
}
