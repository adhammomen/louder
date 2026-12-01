//! Thin helpers over the Windows audio session API.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Performance::*;
use windows::Win32::System::Threading::*;
use windows::core::*;

/// Marks our own volume changes, so other programs can tell them apart.
pub const CONTEXT: GUID = GUID::from_u128(0x7a1c3d52_9b0e_4d41_8c1f_2f3a6b7c8d9e);

/// COM pointers made in the multithreaded apartment may be used from any of our threads.
pub struct Any<T>(pub T);
unsafe impl<T> Send for Any<T> {}
unsafe impl<T> Sync for Any<T> {}

pub fn init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn take(p: PWSTR) -> String {
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

pub struct Proc {
    pub pid: u32,
    pub parent: u32,
    pub exe: String,
}

pub fn processes() -> Vec<Proc> {
    let mut v = Vec::new();
    unsafe {
        let Ok(h) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return v };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(h, &mut e).is_ok();
        while ok {
            let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            v.push(Proc { pid: e.th32ProcessID, parent: e.th32ParentProcessID, exe: String::from_utf16_lossy(&e.szExeFile[..n]) });
            ok = Process32NextW(h, &mut e).is_ok();
        }
        let _ = CloseHandle(h);
    }
    v
}

/// A process and everything it started.
pub fn tree(root: u32) -> HashSet<u32> {
    tree_in(root, &processes())
}

pub fn tree_in(root: u32, all: &[Proc]) -> HashSet<u32> {
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in all {
        if p.pid != 0 && p.pid != p.parent {
            kids.entry(p.parent).or_default().push(p.pid);
        }
    }
    let mut out = HashSet::from([root]);
    let mut todo = vec![root];
    while let Some(p) = todo.pop() {
        for k in kids.get(&p).into_iter().flatten() {
            if out.insert(*k) {
                todo.push(*k);
            }
        }
    }
    out
}

pub fn started(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut a, mut b, mut c, mut d) = Default::default();
        let r = GetProcessTimes(h, &mut a, &mut b, &mut c, &mut d);
        let mut code = 0;
        let alive = GetExitCodeProcess(h, &mut code).is_ok() && code == 259;
        let _ = CloseHandle(h);
        (r.is_ok() && alive).then_some((a.dwHighDateTime as u64) << 32 | a.dwLowDateTime as u64)
    }
}

pub fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

pub fn endpoints() -> Result<Vec<(String, IMMDevice)>> {
    unsafe {
        let c = enumerator()?.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut v = Vec::new();
        for i in 0..c.GetCount()? {
            let d = c.Item(i)?;
            v.push((take(d.GetId()?), d));
        }
        Ok(v)
    }
}

pub fn default_endpoint() -> Result<(String, IMMDevice)> {
    unsafe {
        let d = enumerator()?.GetDefaultAudioEndpoint(eRender, eConsole)?;
        Ok((take(d.GetId()?), d))
    }
}

/// One entry of the volume mixer.
#[derive(Clone)]
pub struct Sess {
    pub pid: u32,
    /// Instance identifier: unique to this session.
    pub id: String,
    pub endpoint: String,
    ctl: IAudioSessionControl2,
    chan: IChannelAudioVolume,
    vol: ISimpleAudioVolume,
    meter: Option<IAudioMeterInformation>,
}
unsafe impl Send for Sess {}
unsafe impl Sync for Sess {}

impl Sess {
    pub fn from_control(c: &IAudioSessionControl, endpoint: &str) -> Result<Sess> {
        unsafe {
            let ctl: IAudioSessionControl2 = c.cast()?;
            Ok(Sess {
                pid: ctl.GetProcessId()?,
                id: take(ctl.GetSessionInstanceIdentifier()?),
                endpoint: endpoint.to_string(),
                chan: ctl.cast()?,
                vol: ctl.cast()?,
                meter: ctl.cast().ok(),
                ctl,
            })
        }
    }
    pub fn active(&self) -> bool {
        unsafe { self.ctl.GetState().is_ok_and(|s| s == AudioSessionStateActive) }
    }
    pub fn expired(&self) -> bool {
        unsafe { self.ctl.GetState().map_or(true, |s| s == AudioSessionStateExpired) }
    }
    pub fn channels(&self) -> Vec<f32> {
        unsafe {
            let Ok(n) = self.chan.GetChannelCount() else { return vec![] };
            let mut v = vec![0.0; n as usize];
            if n == 0 || self.chan.GetAllVolumes(&mut v).is_err() { vec![] } else { v }
        }
    }
    /// First channel only. No allocation: safe for the audio thread.
    pub fn first_channel(&self) -> Option<f32> {
        unsafe { self.chan.GetChannelVolume(0).ok() }
    }
    pub fn set_channels(&self, v: &[f32]) -> bool {
        unsafe { !v.is_empty() && self.chan.SetAllVolumes(v, &CONTEXT).is_ok() }
    }
    /// The ordinary volume slider, 0 to 1.
    pub fn set_slider(&self, v: f32) {
        unsafe {
            let _ = self.vol.SetMasterVolume(v.clamp(0.0, 1.0), &CONTEXT);
        }
    }
    pub fn slider(&self) -> f32 {
        unsafe { self.vol.GetMasterVolume().unwrap_or(1.0) }
    }
    pub fn peak(&self) -> f32 {
        unsafe { self.meter.as_ref().and_then(|m| m.GetPeakValue().ok()).unwrap_or(0.0) }
    }
    /// The part of the identifier that names the app, without the device and the process.
    pub fn app(&self) -> &str {
        app_of(&self.id)
    }
}

/// `{device}|\Device\...\app.exe%b{guid}|1%b1234` -> `\Device\...\app.exe`
pub fn app_of(id: &str) -> &str {
    match (id.find('|'), id.find("%b")) {
        (Some(a), Some(b)) if b > a => &id[a..b],
        _ => id,
    }
}

pub fn sessions_on(id: &str, mgr: &IAudioSessionManager2) -> Vec<Sess> {
    unsafe {
        let mut v = Vec::new();
        if let Ok(e) = mgr.GetSessionEnumerator() {
            for i in 0..e.GetCount().unwrap_or(0) {
                if let Ok(s) = e.GetSession(i).and_then(|c| Sess::from_control(&c, id)) {
                    v.push(s);
                }
            }
        }
        v
    }
}

pub fn manager(d: &IMMDevice) -> Result<IAudioSessionManager2> {
    unsafe { d.Activate(CLSCTX_ALL, None) }
}

pub fn sessions() -> Vec<Sess> {
    let mut v = Vec::new();
    for (id, d) in endpoints().unwrap_or_default() {
        if let Ok(m) = manager(&d) {
            v.extend(sessions_on(&id, &m));
        }
    }
    v
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Done(Arc<(Mutex<bool>, Condvar)>);
impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_all();
        Ok(())
    }
}

fn float_stereo() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 3,
        nChannels: 2,
        nSamplesPerSec: 48000,
        nAvgBytesPerSec: 384000,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// Opens the tap on one process tree.
pub fn process_client(pid: u32) -> Result<IAudioClient> {
    unsafe {
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        // A PROPVARIANT holding a blob, written by hand: the typed one would try to free our memory.
        let mut pv = [0u64; 3];
        pv[0] = 65; // VT_BLOB
        pv[1] = size_of_val(&params) as u64;
        pv[2] = &params as *const _ as u64;
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let h: IActivateAudioInterfaceCompletionHandler = Done(done.clone()).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(pv.as_ptr() as *const PROPVARIANT),
            &h,
        )?;
        let g = done.1.wait_timeout_while(done.0.lock().unwrap(), Duration::from_secs(5), |d| !*d).unwrap();
        if !*g.0 {
            return Err(Error::from(E_FAIL));
        }
        drop(g);
        let mut hr = HRESULT(0);
        let mut unk = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        unk.ok_or(Error::from(E_POINTER))?.cast()
    }
}

/// Everything one process tree plays, as 48 kHz stereo float.
pub struct Loopback {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    pub event: HANDLE,
}
unsafe impl Send for Loopback {}

impl Loopback {
    pub fn new(pid: u32) -> Result<Loopback> {
        unsafe {
            let client = process_client(pid)?;
            let f = float_stereo();
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                2_000_000,
                0,
                &f,
                None,
            )?;
            let event = CreateEventW(None, false, false, None)?;
            client.SetEventHandle(event)?;
            let cap = client.GetService()?;
            client.Start()?;
            Ok(Loopback { client, cap, event })
        }
    }
    pub fn wait(&self, ms: u32) {
        unsafe {
            WaitForSingleObject(self.event, ms);
        }
    }
    /// Appends the next packet to `out`. Returns the packet's flags and capture time in 100 ns units.
    pub fn read(&self, out: &mut Vec<[f32; 2]>) -> Result<Option<(u32, u64)>> {
        unsafe {
            if self.cap.GetNextPacketSize()? == 0 {
                return Ok(None);
            }
            let (mut p, mut n, mut fl, mut q) = (std::ptr::null_mut(), 0u32, 0u32, 0u64);
            self.cap.GetBuffer(&mut p, &mut n, &mut fl, None, Some(&mut q))?;
            if fl & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || p.is_null() {
                out.resize(out.len() + n as usize, [0.0; 2]);
            } else {
                out.extend_from_slice(std::slice::from_raw_parts(p as *const [f32; 2], n as usize));
            }
            self.cap.ReleaseBuffer(n)?;
            Ok(Some((fl, q)))
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

pub struct Render {
    client: IAudioClient,
    rc: IAudioRenderClient,
    pub size: u32,
    pub endpoint: String,
    pub native: bool,
}
unsafe impl Send for Render {}

impl Render {
    /// Opens the device with this identifier, or the default one.
    pub fn new(want: Option<&str>, session: Option<&GUID>) -> Result<Render> {
        Self::timed(want, session, None)
    }
    /// The same, with an event fired at every tick of the mixer. The event must outlive this.
    pub fn timed(want: Option<&str>, session: Option<&GUID>, tick: Option<&Event>) -> Result<Render> {
        unsafe {
            let found = want.and_then(|w| endpoints().ok()?.into_iter().find(|e| e.0 == w));
            let (endpoint, d) = match found {
                Some(e) => e,
                None => default_endpoint()?,
            };
            let client: IAudioClient = d.Activate(CLSCTX_ALL, None)?;
            let mix = client.GetMixFormat()?;
            let m = std::ptr::read_unaligned(mix);
            let native = { m.nChannels } == 2 && { m.nSamplesPerSec } == 48000 && { m.wBitsPerSample } == 32;
            let f = float_stereo();
            let flags =
                if native { 0 } else { AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY };
            let flags = flags | if tick.is_some() { AUDCLNT_STREAMFLAGS_EVENTCALLBACK } else { 0 };
            let r = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                1_000_000,
                0,
                if native { mix } else { &f },
                session.map(|g| g as *const GUID),
            );
            CoTaskMemFree(Some(mix as _));
            r?;
            if let Some(t) = tick {
                client.SetEventHandle(t.0)?;
            }
            let size = client.GetBufferSize()?;
            let rc = client.GetService()?;
            Ok(Render { client, rc, size, endpoint, native })
        }
    }
    pub fn start(&self) -> Result<()> {
        unsafe { self.client.Start() }
    }
    pub fn stop(&self) -> Result<()> {
        unsafe { self.client.Stop() }
    }
    pub fn pad(&self) -> Result<u32> {
        unsafe { self.client.GetCurrentPadding() }
    }
    pub fn write(&self, x: &[[f32; 2]]) -> Result<()> {
        if x.is_empty() {
            return Ok(());
        }
        unsafe {
            let p = self.rc.GetBuffer(x.len() as u32)?;
            std::ptr::copy_nonoverlapping(x.as_ptr(), p as *mut [f32; 2], x.len());
            self.rc.ReleaseBuffer(x.len() as u32, 0)
        }
    }
    pub fn silence(&self, n: u32) -> Result<()> {
        unsafe {
            self.rc.GetBuffer(n)?;
            self.rc.ReleaseBuffer(n, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
        }
    }
}

impl Drop for Render {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Calls back the moment any app opens a new session on a device.
#[implement(IAudioSessionNotification)]
struct OnNew {
    endpoint: String,
    f: Arc<dyn Fn(Sess) + Send + Sync>,
}
impl IAudioSessionNotification_Impl for OnNew_Impl {
    fn OnSessionCreated(&self, c: Ref<IAudioSessionControl>) -> Result<()> {
        if let Ok(s) = Sess::from_control(c.ok()?, &self.endpoint) {
            (self.f)(s);
        }
        Ok(())
    }
}

/// Sets a flag when a device comes, goes or becomes the default one.
#[implement(IMMNotificationClient)]
struct OnDevice(Arc<AtomicBool>);
impl IMMNotificationClient_Impl for OnDevice_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        self.0.store(true, SeqCst);
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        self.0.store(true, SeqCst);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        self.0.store(true, SeqCst);
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, _: EDataFlow, _: ERole, _: &PCWSTR) -> Result<()> {
        self.0.store(true, SeqCst);
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &windows::Win32::Foundation::PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// All devices, watched for new sessions. Call `refresh` when `changed` says that devices came or went.
pub struct Mixer {
    devices: Option<(IMMDeviceEnumerator, IMMNotificationClient)>,
    flag: Arc<AtomicBool>,
    devs: HashMap<String, (IAudioSessionManager2, IAudioSessionNotification)>,
    f: Arc<dyn Fn(Sess) + Send + Sync>,
}
unsafe impl Send for Mixer {}

impl Mixer {
    pub fn new(f: Arc<dyn Fn(Sess) + Send + Sync>) -> Mixer {
        let flag = Arc::new(AtomicBool::new(false));
        let n: IMMNotificationClient = OnDevice(flag.clone()).into();
        let devices = enumerator().ok().filter(|e| unsafe { e.RegisterEndpointNotificationCallback(&n).is_ok() }).map(|e| (e, n));
        let mut m = Mixer { devices, flag, devs: HashMap::new(), f };
        m.refresh();
        m
    }
    /// True once after a device came, went or became the default.
    pub fn changed(&self) -> bool {
        self.flag.swap(false, SeqCst)
    }
    pub fn refresh(&mut self) {
        let Ok(eps) = endpoints() else { return };
        let gone: Vec<String> = self.devs.keys().filter(|k| !eps.iter().any(|e| &e.0 == *k)).cloned().collect();
        for g in gone {
            if let Some((m, n)) = self.devs.remove(&g) {
                let _ = unsafe { m.UnregisterSessionNotification(&n) };
            }
        }
        for (id, d) in eps {
            if self.devs.contains_key(&id) {
                continue;
            }
            let Ok(m) = manager(&d) else { continue };
            let n: IAudioSessionNotification = OnNew { endpoint: id.clone(), f: self.f.clone() }.into();
            unsafe {
                // Windows only sends notifications after the list has been read once.
                let _ = m.GetSessionEnumerator().and_then(|e| e.GetCount());
                if m.RegisterSessionNotification(&n).is_ok() {
                    self.devs.insert(id, (m, n));
                }
            }
        }
    }
    pub fn sessions(&self) -> Vec<Sess> {
        self.devs.iter().flat_map(|(id, (m, _))| sessions_on(id, m)).collect()
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        for (m, n) in self.devs.values() {
            let _ = unsafe { m.UnregisterSessionNotification(n) };
        }
        if let Some((e, n)) = &self.devices {
            let _ = unsafe { e.UnregisterEndpointNotificationCallback(n) };
        }
    }
}

/// The audio clock, in 100 ns units.
pub fn now() -> u64 {
    unsafe {
        let (mut c, mut f) = (0, 0);
        let _ = QueryPerformanceCounter(&mut c);
        let _ = QueryPerformanceFrequency(&mut f);
        (c as u128 * 10_000_000 / f as u128) as u64
    }
}

/// Asks Windows to schedule this thread as professional audio.
pub fn pro_audio() {
    unsafe {
        let mut i = 0;
        if let Ok(h) = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut i) {
            let _ = AvSetMmThreadPriority(h, AVRT_PRIORITY_CRITICAL);
        }
    }
}

/// Waits for a process to end. Returns at once if it is already gone.
pub struct Wait(Any<HANDLE>);

impl Wait {
    pub fn open(pid: u32) -> Option<Wait> {
        unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok().map(|h| Wait(Any(h))) }
    }
    /// True when the process has ended.
    pub fn ended(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0.0, ms) == WAIT_OBJECT_0 }
    }
}
impl Drop for Wait {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0.0);
        }
    }
}

pub fn high_priority() {
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
    }
}
/// An automatic-reset event.
pub struct Event(pub HANDLE);
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Event {
    pub fn new() -> Event {
        unsafe { Event(CreateEventW(None, false, false, None).unwrap_or_default()) }
    }
    pub fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}
impl Default for Event {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
/// Waits for either. 0 or 1 says which, 2 that neither came.
pub fn wait_two(a: &Event, b: HANDLE, ms: u32) -> u32 {
    unsafe { WaitForMultipleObjects(&[a.0, b], false, ms).0.min(2) }
}

pub fn calm_thread() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
    }
}
pub fn urgent_thread() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}
/// Processor time this process has used, in seconds.
pub fn cpu_seconds() -> f64 {
    unsafe {
        let (mut a, mut b, mut k, mut u) = Default::default();
        let _ = GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u);
        let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
        t(k) + t(u)
    }
}

/// A program's path and its friendly name.
pub fn describe(pid: u32) -> Option<(String, String)> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut b = [0u16; 1024];
        let mut n = b.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n);
        let _ = CloseHandle(h);
        r.ok()?;
        let path = String::from_utf16_lossy(&b[..n as usize]);
        let stem = path.rsplit('\\').next().unwrap_or(&path).trim_end_matches(".exe").to_string();
        let name = file_description(&path).filter(|s| !s.trim().is_empty()).unwrap_or(stem);
        Some((path, name.trim().to_string()))
    }
}

fn file_description(path: &str) -> Option<String> {
    unsafe {
        let p = HSTRING::from(path);
        let n = GetFileVersionInfoSizeW(&p, None);
        if n == 0 {
            return None;
        }
        let mut d = vec![0u8; n as usize];
        GetFileVersionInfoW(&p, None, n, d.as_mut_ptr() as _).ok()?;
        let (mut q, mut len) = (std::ptr::null_mut(), 0u32);
        if !VerQueryValueW(d.as_ptr() as _, w!("\\VarFileInfo\\Translation"), &mut q, &mut len).as_bool() || len < 4 {
            return None;
        }
        let t = std::slice::from_raw_parts(q as *const u16, 2);
        let k = HSTRING::from(format!("\\StringFileInfo\\{:04x}{:04x}\\FileDescription", t[0], t[1]));
        if !VerQueryValueW(d.as_ptr() as _, &k, &mut q, &mut len).as_bool() || len < 1 {
            return None;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(q as *const u16, len as usize - 1)))
    }
}

/// The program's icon as 32 x 32 RGBA.
pub fn icon(path: &str) -> Option<(usize, usize, Vec<u8>)> {
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::Shell::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let mut i = SHFILEINFOW::default();
        let size = size_of::<SHFILEINFOW>() as u32;
        if SHGetFileInfoW(&HSTRING::from(path), Default::default(), Some(&mut i), size, SHGFI_ICON | SHGFI_LARGEICON) == 0 {
            return None;
        }
        let mut ii = ICONINFO::default();
        let ok = GetIconInfo(i.hIcon, &mut ii).is_ok();
        let _ = DestroyIcon(i.hIcon);
        if !ok {
            return None;
        }
        let mut bm = BITMAP::default();
        GetObjectW(ii.hbmColor.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _));
        let (w, h) = (bm.bmWidth.max(0) as usize, bm.bmHeight.max(0) as usize);
        let mut px = vec![0u8; w * h * 4];
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w as i32;
        bi.bmiHeader.biHeight = -(h as i32);
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let dc = GetDC(None);
        let n = GetDIBits(dc, ii.hbmColor, 0, h as u32, Some(px.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        let _ = DeleteObject(ii.hbmColor.into());
        let _ = DeleteObject(ii.hbmMask.into());
        if n == 0 || px.is_empty() {
            return None;
        }
        let opaque = px.chunks(4).all(|p| p[3] == 0);
        for p in px.chunks_mut(4) {
            p.swap(0, 2);
            if opaque {
                p[3] = 255;
            }
        }
        Some((w, h, px))
    }
}

/// A thread with a name, so that a profiler can tell them apart.
pub fn named(name: &str, f: impl FnOnce() + Send + 'static) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("a thread")
}
