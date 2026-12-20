#[cfg(test)]
mod bench;
use super::*;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ptr::null_mut,
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    Storage::Xps::PrintWindow,
    System::StationsAndDesktops::*,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Window {
    pub handle: usize,
    pub pid: u32,
    pub title: String,
}
pub(crate) mod input;
pub use input::{Button, Input};
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Options {
    pub game: bool,
    pub fps: u32,
    pub mbps: u32,
    pub hardware: bool,
    pub full: bool,
    pub print: bool,
}
impl Default for Options {
    fn default() -> Self {
        // Defaults from the settings tab; plain defaults until prefs::load().
        let p = crate::prefs::get();
        Self {
            fps: p.video_fps,
            game: false,
            mbps: p.video_mbps,
            hardware: p.video_hardware,
            full: false,
            print: p.video_print,
        }
    }
}
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Frame {
    pub number: u64,
    pub w: usize,
    pub h: usize,
    pub len: usize,
    pub nvenc: bool,
    pub wgc: bool,
    pub start: u64,
    pub capture: u64,
    pub encode: u64,
    pub sent: u64,
    pub dropped: u64,
    pub echo: u64,
    pub focus: bool,
}
pub fn micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}
pub const MAX: usize = 4096 * 2160 * 4;
pub(crate) fn unlocked() -> bool {
    unsafe {
        let d = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if d.is_null() {
            return false;
        }
        let mut buf = [0u16; 128];
        let mut len = 0;
        let ok = GetUserObjectInformationW(d, UOI_NAME, buf.as_mut_ptr().cast(), 256, &mut len);
        CloseDesktop(d);
        ok != 0
            && String::from_utf16_lossy(&buf)
                .trim_end_matches('\0')
                .eq_ignore_ascii_case("default")
    }
}
fn identify(h: HWND) -> Option<Window> {
    unsafe {
        let mut pid = 0;
        let mut affinity = 0;
        if GetWindowThreadProcessId(h, &mut pid) == 0
            || pid == std::process::id()
            || GetAncestor(h, GA_ROOT) != h
            || IsWindowVisible(h) == 0
            || IsIconic(h) != 0
            || IsWindowEnabled(h) == 0
            || GetWindowDisplayAffinity(h, &mut affinity) == 0
            || affinity != 0
        {
            return None;
        }
        let mut title = [0u16; 512];
        let n = GetWindowTextW(h, title.as_mut_ptr(), 512);
        (n > 0).then(|| Window {
            handle: h as usize,
            pid,
            title: String::from_utf16_lossy(&title[..n as usize]),
        })
    }
}
pub fn list() -> Vec<Window> {
    unsafe extern "system" fn add(h: HWND, l: LPARAM) -> i32 {
        let v = unsafe { &mut *(l as *mut Vec<Window>) };
        if let Some(w) = identify(h) {
            v.push(w)
        }
        (v.len() < 256) as i32
    }
    let mut v: Vec<Window> = vec![];
    if unlocked() {
        unsafe {
            EnumWindows(Some(add), &mut v as *mut _ as isize);
        }
    }
    v
}
impl Window {
    pub fn verify(&self) -> Result<()> {
        ensure!(
            unlocked() && identify(self.handle as HWND).as_ref() == Some(self),
            "Окно недоступно или изменилось"
        );
        Ok(())
    }
    pub(crate) fn target(&self) -> Result<HWND> {
        let h = self.handle as HWND;
        ensure!(
            unlocked() && identify(h).is_some_and(|w| w.pid == self.pid),
            "Окно закрыто, свёрнуто или защищено"
        );
        Ok(h)
    }
    pub(crate) fn dimensions(&self) -> Result<(usize, usize)> {
        let mut r = RECT::default();
        ensure!(
            unsafe { GetClientRect(self.target()?, &mut r) } != 0
                && (1..=4096).contains(&r.right)
                && (1..=2160).contains(&r.bottom),
            "Размер вне 1..4096 × 1..2160"
        );
        Ok((r.right as usize, r.bottom as usize))
    }
    pub(crate) fn image(&self, flags: u32) -> Result<(usize, usize, Vec<u8>)> {
        let (w, h) = self.dimensions()?;
        let window = self.target()?;
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            ensure!(!dc.is_null());
            let mut info = BITMAPINFO::default();
            info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = w as i32;
            info.bmiHeader.biHeight = -(h as i32);
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            let mut bits = null_mut();
            let bm = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bm.is_null() {
                DeleteDC(dc);
                bail!("DIB")
            }
            let old = SelectObject(dc, bm);
            // PW_RENDERFULLCONTENT (0x2) is undocumented. Fall back to PW_CLIENTONLY.
            let ok = !old.is_null()
                && (PrintWindow(window, dc, flags) != 0
                    || (flags == 3 && PrintWindow(window, dc, 1) != 0));
            GdiFlush();
            let pixels = if ok {
                std::slice::from_raw_parts(bits.cast::<u8>(), w * h * 4).to_vec()
            } else {
                vec![]
            };
            SelectObject(dc, old);
            DeleteObject(bm);
            DeleteDC(dc);
            ensure!(ok, "PrintWindow");
            Ok((w, h, pixels))
        }
    }
}
// A separate native thread owns both the always-on-top stop button and hotkey.
// It remains responsive while the network or PrintWindow is blocked.
pub(crate) struct Banner(pub Arc<AtomicBool>);
impl Drop for Banner {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release)
    }
}
impl Banner {
    pub(crate) fn start() -> Result<Self> {
        Self::show(false)
    }
    pub(crate) fn show(mode: bool) -> Result<Self> {
        #[cfg(test)]
        if mode {
            return Ok(Self(Arc::new(AtomicBool::new(true))));
        }
        let active = Arc::new(AtomicBool::new(true));
        let flag = active.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || unsafe {
            let _guard = Banner(flag.clone());
            if RegisterHotKey(
                null_mut(),
                1,
                MOD_CONTROL | MOD_ALT,
                if mode { 0x78 } else { 0x79 },
            ) == 0
            {
                return;
            }
            let title: Vec<u16> = if mode {
                crate::i18n::tr("Единый компьютер включён · Выключить режим (Ctrl+Alt+F9)\0")
            } else {
                crate::i18n::tr("OnePC Plus · Идёт управление · Отключить (Ctrl+Alt+F10)\0")
            }
            .encode_utf16()
            .collect();
            let h = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                windows_sys::w!("BUTTON"),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                12,
                if mode { 66 } else { 12 },
                540,
                48,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            );
            if !h.is_null() {
                use windows_sys::Win32::UI::Shell::*;
                let mut tray = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: h,
                    uID: 2,
                    uFlags: NIF_ICON | NIF_TIP,
                    hIcon: LoadIconW(null_mut(), IDI_APPLICATION),
                    ..Default::default()
                };
                tray.szTip[..title.len()].copy_from_slice(&title);
                if mode && Shell_NotifyIconW(NIM_ADD, &tray) == 0 {
                    DestroyWindow(h);
                    UnregisterHotKey(null_mut(), 1);
                    return;
                }
                if tx.send(()).is_err() || !unlocked() {
                    flag.store(false, Ordering::Release);
                }
                while flag.load(Ordering::Acquire) && IsWindowVisible(h) != 0 && unlocked() {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                        if matches!(msg.message, WM_HOTKEY | WM_LBUTTONDOWN | WM_CLOSE | WM_QUIT) {
                            flag.store(false, Ordering::Release);
                            break;
                        }
                        DispatchMessageW(&msg);
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                flag.store(false, Ordering::Release);
                if mode {
                    Shell_NotifyIconW(NIM_DELETE, &tray);
                }
                DestroyWindow(h);
            }
            UnregisterHotKey(null_mut(), 1);
        });
        rx.recv_timeout(Duration::from_secs(2))
            .context(crate::i18n::tr(
                "Недоступна плашка, значок или сочетание Ctrl+Alt+F9/F10",
            ))?;
        Ok(Self(active))
    }
}
type Raw = (Frame, Vec<u8>);
#[derive(Default)]
struct Slot {
    latest: std::sync::Mutex<Option<Result<Raw>>>,
    dropped: std::sync::atomic::AtomicU64,
}
fn produce(w: Window, o: Options, slot: &Slot, active: &AtomicBool) -> Result<()> {
    let mut source = if o.print {
        None
    } else {
        wgc::Source::new(&w).ok()
    };
    let interval = Duration::from_secs_f64(1. / o.fps as f64);
    let mut next = Instant::now();
    let mut last = next;
    let mut black = 0;
    let mut number = 0;
    while active.load(Ordering::Acquire) {
        let dims = w.dimensions()?;
        let t = Instant::now();
        let start = micros();
        let (width, height, pixels) = if let Some(src) = &mut source {
            match src.next(&w) {
                Ok(Some(data)) if data.len() == dims.0 * dims.1 * 4 => (dims.0, dims.1, data),
                Ok(_) if last.elapsed() < Duration::from_secs(1) => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                _ => {
                    source = None;
                    continue;
                }
            }
        } else {
            w.image(3)?
        };
        last = Instant::now();
        let capture = t.elapsed().as_micros() as u64;
        if pixels.as_chunks::<4>().0.iter().all(|p| p[..3] == [0; 3]) {
            black += 1
        } else {
            black = 0
        }
        ensure!(
            black < 30,
            "Окно не отдаёт изображение: возможно, защищённое содержимое"
        );
        number += 1;
        let f = Frame {
            number,
            w: width,
            h: height,
            wgc: source.is_some(),
            start,
            capture,
            ..Default::default()
        };
        if slot
            .latest
            .lock()
            .unwrap()
            .replace(Ok((f, pixels)))
            .is_some()
        {
            slot.dropped.fetch_add(1, Ordering::Relaxed);
        }
        next = (next + interval).max(Instant::now());
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    Ok(())
}
pub fn serve(
    c: &mut Channel,
    w: Window,
    o: Options,
    check: impl Fn() -> Result<()> + Sync,
) -> Result<Reply> {
    w.verify()?;
    ensure!(!o.game || o.full);
    ensure!(matches!(o.fps, 30 | 60 | 120 | 144) && (1..=120).contains(&o.mbps));
    if o.full {
        input::verify(&w)?;
    }
    let banner = Banner::start()?;
    if o.full {
        unsafe {
            SetForegroundWindow(w.target()?);
        }
    }
    let active = banner.0.clone();
    let slot = Arc::new(Slot::default());
    let echo = std::sync::atomic::AtomicU64::new(0);
    c.read_timeout(2)?;
    let mut reader = c.opposite()?;
    c.put(&Reply::Ready)?;
    let (tx, rx) = mpsc::sync_channel(8);
    thread::spawn(move || {
        while let Ok((stamp, events)) = reader.get::<(u64, Vec<Input>)>(8192) {
            if events.len() > 64 || tx.try_send((stamp, events)).is_err() {
                break;
            }
        }
    });
    let allowed = || -> Result<()> {
        check()?;
        ensure!(active.load(Ordering::Acquire), "Управление отключено");
        Ok(())
    };
    let outcome = thread::scope(|scope| {
        scope.spawn(|| {
            let _guard = Banner(active.clone());
            let _ = input::listen(&w, o, rx, &echo, allowed);
        });
        let _end = Banner(active.clone());
        let window = w.clone();
        let buffer = slot.clone();
        let running = active.clone();
        thread::spawn(move || {
            if let Err(e) = produce(window, o, &buffer, &running) {
                *buffer.latest.lock().unwrap() = Some(Err(e));
            }
        });
        let mut pipe: Option<codec::Pipe> = None;
        let mut hardware = o.hardware;
        let mut last = Instant::now();
        loop {
            allowed()?;
            ensure!(last.elapsed() < Duration::from_secs(4), "Окно не отвечает");
            let mut packet = None;
            if let Some(p) = &mut pipe {
                match p.pop(!p.ready()) {
                    Ok(Some((mut f, data, us))) => {
                        f.encode = us;
                        f.nvenc = true;
                        packet = Some((f, data))
                    }
                    Ok(None) if !p.ready() => continue,
                    Err(_) => {
                        pipe = None;
                        hardware = false
                    }
                    _ => (),
                }
            }
            let (mut f, data) = if let Some(pair) = packet {
                pair
            } else {
                let Some(sample) = slot.latest.lock().unwrap().take() else {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                };
                let (mut f, raw) = sample?;
                if hardware {
                    if !pipe.as_ref().is_some_and(|p| p.matches(&f)) {
                        drop(pipe.take());
                        pipe = codec::Pipe::new(f.w, f.h, Some(o)).ok();
                    }
                    if let Some(p) = &mut pipe {
                        if p.push(f, raw, true).is_err() {
                            pipe = None;
                            hardware = false
                        }
                        continue;
                    }
                    hardware = false;
                }
                let t = Instant::now();
                let bytes = miniz_oxide::deflate::compress_to_vec(&raw, 1);
                f.encode = t.elapsed().as_micros() as u64;
                (f, bytes)
            };
            allowed()?;
            w.target()?;
            f.focus = !o.full || input::focused(&w);
            f.len = data.len();
            f.echo = echo.load(Ordering::Acquire);
            f.dropped = slot.dropped.load(Ordering::Relaxed);
            f.sent = micros();
            c.put(&f)?;
            for bytes in data.chunks(BLOCK) {
                allowed()?;
                c.send(bytes)?
            }
            last = Instant::now();
        }
    });
    c.stop_read();
    outcome
}
#[test]
fn wire_input() -> Result<()> {
    let events = vec![
        Input::MouseAbs { x: 0, y: 65535 },
        Input::Text(crate::i18n::tr("Привіт").into()),
        Input::Button {
            btn: Button::L,
            down: true,
        },
    ];
    assert_eq!(
        serde_json::from_slice::<Vec<Input>>(&serde_json::to_vec(&events)?)?,
        events
    );
    assert!(serde_json::from_str::<Input>(r#"{"MouseAbs":{"x":70000,"y":0}}"#).is_err());
    Ok(())
}
#[test]
#[ignore = "child process only"]
fn edit_helper() -> Result<()> {
    use std::io::Read;
    ensure!(std::env::var_os("ONEPC_EDIT_TEST").is_some());
    let (close, stop) = mpsc::channel::<()>();
    thread::spawn(move || {
        let _ = std::io::stdin().read(&mut [0]);
        drop(close);
    });
    unsafe {
        let h = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            windows_sys::w!("EDIT"),
            windows_sys::w!("OnePC Test"),
            WS_POPUP | WS_VISIBLE | ES_MULTILINE as u32,
            32,
            90,
            800,
            450,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        );
        ensure!(!h.is_null());
        eprintln!("{}", h as usize);
        let mut msg = MSG::default();
        let mut clicks = (0, 0);
        let start = Instant::now();
        while stop.try_recv() == Err(mpsc::TryRecvError::Empty) && start.elapsed().as_secs() < 45 {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                match msg.message {
                    WM_APP => {
                        MoveWindow(h, 32, 90, 640, 360, 1);
                    }
                    WM_LBUTTONDOWN => clicks.0 += 1,
                    WM_LBUTTONUP => clicks.1 += 1,
                    _ => (),
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            thread::sleep(Duration::from_millis(2));
        }
        let mut value = [0u16; 512];
        let len = GetWindowTextW(h, value.as_mut_ptr(), 512);
        let value = String::from_utf16_lossy(&value[..len as usize]);
        DestroyWindow(h);
        assert!(value.contains("Привет") && !value.contains('X'));
        assert_eq!(clicks, (1, 1));
    }
    Ok(())
}
#[test]
#[ignore = "interactive test, creates only its own Win32 EDIT"]
fn native_loopback() -> Result<()> {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };
    ensure!(unlocked(), "Нет интерактивного Default desktop");
    let mut child = Command::new(std::env::current_exe()?)
        .env("ONEPC_EDIT_TEST", "1")
        .args([
            "--exact",
            "capture::edit_helper",
            "--ignored",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut buf = String::new();
    BufReader::new(child.stderr.take().unwrap()).read_line(&mut buf)?;
    let hwnd = buf.trim().parse::<usize>()? as HWND;
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    assert_eq!(pid, child.id());
    let w = identify(hwnd).context(crate::i18n::tr("Окно EDIT недоступно"))?;
    let temp = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
    let a = Node::start("127.0.0.1:0".parse()?, &temp.path().join("viewer"))?;
    let b = Node::start("127.0.0.1:0".parse()?, &temp.path().join("host"))?;
    println!("Window {} → {}", a.id.addr, b.id.addr);
    let p = Peer {
        addr: b.id.addr,
        key: b.id.key(),
    };
    let request = Request::Control(
        w.clone(),
        Options {
            fps: 144,
            print: true,
            ..Default::default()
        },
    );
    assert!(a.call(p, request.clone(), "").is_err());
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Full, "test".into()));
    assert!(
        a.call(p, request.clone(), "")
            .unwrap_err()
            .to_string()
            .contains("Управление окнами")
    );
    assert!(b.prompts.lock().unwrap().is_empty());
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Control, "test".into()));
    let connect = |allow, full| -> Result<Channel> {
        let mut c = a.id.connect(p.addr, p.key)?;
        let mut req = request.clone();
        if let Request::Control(_, ref mut options) = req {
            options.full = full;
        }
        c.put(&req)?;
        for _ in 0..200 {
            if let Some(q) = b.prompts.lock().unwrap().pop_front() {
                assert!(q.request.contains("ОТДЕЛЬНОЕ"));
                assert_eq!(q.request.contains("ПОЛНОЕ УПРАВЛЕНИЕ"), full);
                q.answer.send(allow).unwrap();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        match c.get::<Reply>(4096)? {
            Reply::Ready => Ok(c),
            other => bail!("{other:?}"),
        }
    };
    assert!(connect(None, false).is_err());
    assert!(connect(None, true).is_err());
    let mut c = connect(Some(Access::Full), false)?;
    let mut reader = view::Reader::default();
    let t = Instant::now();
    let mut total = 0;
    for i in 0..300 {
        let mut events = vec![Input::Heartbeat];
        if i == 0 {
            events.extend([
                Input::MouseAbs { x: 200, y: 200 },
                Input::Button {
                    btn: Button::L,
                    down: true,
                },
                Input::Button {
                    btn: Button::L,
                    down: false,
                },
                Input::Text(crate::i18n::tr("Привет").into()),
            ]);
        }
        c.put(&(micros(), events))?;
        let sample = reader.frame(&mut c, false)?;
        assert_eq!(sample.image.size, [800, 450]);
        assert!(
            sample
                .image
                .pixels
                .iter()
                .any(|p| p != &sample.image.pixels[0])
        );
        total += sample.meta.len;
    }
    let dt = t.elapsed().as_secs_f64();
    let row = serde_json::json!({"fps":300./dt,"Mbps":total as f64*8e-6/dt});
    println!("EDIT {row}");
    std::fs::create_dir_all("target/bench")?;
    std::fs::write("target/bench/edit.json", row.to_string())?;
    unsafe {
        PostMessageW(hwnd, WM_APP, 0, 0);
    }
    thread::sleep(Duration::from_millis(80));
    ensure!((0..40).any(|_| {
        reader
            .frame(&mut c, false)
            .is_ok_and(|s| s.image.size == [640, 360])
    }));
    b.revoke(a.id.key());
    let _ = c.put(&(micros(), vec![Input::Text("X".into())]));
    ensure!((0..40).any(|_| reader.frame(&mut c, false).is_err()));
    // Re-establish a new session, then let the target disappear.
    thread::sleep(Duration::from_millis(120));
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Control, "test".into()));
    let mut c = connect(Some(Access::Full), false)?;
    drop(child.stdin.take());
    assert!(child.wait()?.success());
    ensure!((0..40).any(|_| reader.frame(&mut c, false).is_err()));
    Ok(())
}
