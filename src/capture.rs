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
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub enum Input {
    Text(String),
    Key(u8),
    Click(u16, u16, bool),
    Move(u16, u16),
}
#[derive(Serialize, Deserialize)]
pub struct Frame(pub usize, pub usize, pub usize, pub bool);
pub const MAX: usize = 4096 * 2160 * 4;
fn unlocked() -> bool {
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
    fn target(&self) -> Result<HWND> {
        let h = self.handle as HWND;
        ensure!(
            unlocked() && identify(h).is_some_and(|w| w.pid == self.pid),
            "Окно закрыто, свёрнуто или защищено"
        );
        Ok(h)
    }
    fn dimensions(&self) -> Result<(usize, usize)> {
        let mut r = RECT::default();
        ensure!(
            unsafe { GetClientRect(self.target()?, &mut r) } != 0
                && (1..=4096).contains(&r.right)
                && (1..=2160).contains(&r.bottom),
            "Размер вне 1..4096 × 1..2160"
        );
        Ok((r.right as usize, r.bottom as usize))
    }
    fn image(&self) -> Result<(usize, usize, Vec<u8>)> {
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
            let ok = !old.is_null() && PrintWindow(window, dc, 1) != 0;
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
    fn input(&self, input: Input) -> Result<()> {
        let root = self.target()?;
        unsafe {
            let tid = GetWindowThreadProcessId(root, null_mut());
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let mut target =
                if GetGUIThreadInfo(tid, &mut gui) != 0 && IsChild(root, gui.hwndFocus) != 0 {
                    gui.hwndFocus
                } else {
                    root
                };
            let send = |h: HWND, msg, wp, lp| -> Result<()> {
                let mut pid = 0;
                ensure!(
                    GetWindowThreadProcessId(h, &mut pid) != 0
                        && pid == self.pid
                        && (h == root || IsChild(root, h) != 0)
                );
                ensure!(PostMessageW(h, msg, wp, lp) != 0, "Ввод отклонён Windows");
                Ok(())
            };
            match input {
                Input::Text(s) => {
                    ensure!(s.len() <= 1024);
                    for ch in s.encode_utf16() {
                        send(target, WM_CHAR, ch as usize, 1)?
                    }
                }
                Input::Key(k) => {
                    ensure!(matches!(k, 8 | 9 | 13 | 35..=40 | 46));
                    send(target, WM_KEYDOWN, k as usize, 1)?;
                    send(target, WM_KEYUP, k as usize, 0xc0000001u32 as i32 as isize)?;
                }
                Input::Move(x, y) | Input::Click(x, y, _) => {
                    let (w, h) = self.dimensions()?;
                    let mut pt = POINT {
                        x: (x as usize * (w - 1) / 65535) as i32,
                        y: (y as usize * (h - 1) / 65535) as i32,
                    };
                    target = root;
                    for _ in 0..16 {
                        let child = ChildWindowFromPointEx(
                            target,
                            pt,
                            CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT,
                        );
                        if child.is_null() || child == target {
                            break;
                        }
                        MapWindowPoints(target, child, &mut pt, 1);
                        target = child
                    }
                    let pos = (pt.y as isize) << 16 | (pt.x as u16 as isize);
                    send(target, WM_MOUSEMOVE, 0, pos)?;
                    if let Input::Click(_, _, right) = input {
                        let (down, up, key) = if right {
                            (WM_RBUTTONDOWN, WM_RBUTTONUP, 2)
                        } else {
                            (WM_LBUTTONDOWN, WM_LBUTTONUP, 1)
                        };
                        send(target, down, key, pos)?;
                        send(target, up, 0, pos)?;
                    }
                }
            }
        }
        Ok(())
    }
}
// A separate native thread owns both the always-on-top stop button and hotkey.
// It remains responsive while the network or PrintWindow is blocked.
struct Banner(Arc<AtomicBool>);
impl Drop for Banner {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release)
    }
}
impl Banner {
    fn start() -> Result<Self> {
        let active = Arc::new(AtomicBool::new(true));
        let flag = active.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || unsafe {
            let _guard = Banner(flag.clone());
            if RegisterHotKey(null_mut(), 1, MOD_CONTROL | MOD_ALT, 0x79) == 0 {
                return;
            }
            let title: Vec<u16> = "OnePC Plus · Идёт управление · Отключить (Ctrl+Alt+F10)\0"
                .encode_utf16()
                .collect();
            let h = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                windows_sys::w!("BUTTON"),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                12,
                12,
                540,
                48,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            );
            if !h.is_null() {
                let _ = tx.send(());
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
                DestroyWindow(h);
            }
            UnregisterHotKey(null_mut(), 1);
        });
        rx.recv_timeout(Duration::from_secs(2))
            .context("Недоступна плашка или Ctrl+Alt+F10")?;
        Ok(Self(active))
    }
}
pub fn serve(c: &mut Channel, w: Window, check: impl Fn() -> Result<()>) -> Result<Reply> {
    w.verify()?;
    let banner = Banner::start()?;
    let allowed = || -> Result<()> {
        check()?;
        ensure!(banner.0.load(Ordering::Acquire), "Управление отключено");
        Ok(())
    };
    c.read_timeout(3)?;
    c.put(&Reply::Ready)?;
    let mut failed = false;
    loop {
        let Some((hardware, events)) = c.get::<Option<(bool, Vec<Input>)>>(8192)? else {
            break;
        };
        ensure!(events.len() <= 64);
        for ev in events {
            allowed()?;
            w.input(ev)?
        }
        allowed()?;
        let (tx, rx) = mpsc::sync_channel(1);
        let current = w.clone();
        thread::spawn(move || {
            let _ = tx.send(current.image());
        });
        let (width, height, raw) = rx
            .recv_timeout(Duration::from_secs(2))
            .context("Окно не отвечает")??;
        allowed()?;
        w.target()?;
        let encoded = if hardware && !failed && width % 2 == 0 && height % 2 == 0 {
            match codec::convert(raw.clone(), width, height, true) {
                Ok(data) => Some(data),
                Err(_) => {
                    failed = true;
                    None
                }
            }
        } else {
            None
        };
        let nvenc = encoded.is_some();
        let data = encoded.unwrap_or_else(|| miniz_oxide::deflate::compress_to_vec(&raw, 1));
        allowed()?;
        w.target()?;
        c.put(&Frame(width, height, data.len(), nvenc))?;
        for bytes in data.chunks(BLOCK) {
            allowed()?;
            c.send(bytes)?
        }
    }
    Ok(Reply::Ok("Управление завершено".into()))
}

#[test]
fn wire_input() -> Result<()> {
    let events = vec![
        Input::Click(1, 65535, true),
        Input::Text("Привіт, ёж".into()),
        Input::Key(13),
    ];
    let data = serde_json::to_vec(&events)?;
    assert_eq!(serde_json::from_slice::<Vec<Input>>(&data)?, events);
    assert!(serde_json::from_str::<Input>(r#"{"Click":[70000,1,true]}"#).is_err());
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
    let w = identify(hwnd).context("Окно EDIT недоступно")?;
    let temp = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
    let a = Node::start("127.0.0.1:0".parse()?, &temp.path().join("viewer"))?;
    let b = Node::start("127.0.0.1:0".parse()?, &temp.path().join("host"))?;
    println!("Window {} → {}", a.id.addr, b.id.addr);
    let p = Peer {
        addr: b.id.addr,
        key: b.id.key(),
    };
    let request = Request::Control(w.clone());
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
    let connect = |allow| -> Result<Channel> {
        let mut c = a.id.connect(p.addr, p.key)?;
        c.put(&request)?;
        for _ in 0..200 {
            if let Some(q) = b.prompts.lock().unwrap().pop_front() {
                assert!(q.request.contains("ОТДЕЛЬНОЕ"));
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
    assert!(connect(None).is_err());
    let mut c = connect(Some(Access::Full))?;
    let t = Instant::now();
    let mut total = 0;
    for i in 0..60 {
        let events = if i == 0 {
            vec![Input::Click(200, 200, false), Input::Text("Привет".into())]
        } else {
            vec![Input::Text("я".into())]
        };
        let (img, len, _) = view::frame(&mut c, events, false)?;
        assert_eq!(img.size, [800, 450]);
        assert!(img.pixels.iter().any(|px| px != &img.pixels[0]));
        total += len;
    }
    let dt = t.elapsed().as_secs_f64();
    println!(
        "800x450 EDIT · {:.2} fps · {:.2} ms · {:.3} Mbps",
        60. / dt,
        dt * 1000. / 60.,
        total as f64 * 8e-6 / dt
    );

    let start = Instant::now();
    let mut elapsed = Duration::ZERO;
    let mut bytes = 0;
    for _ in 0..60 {
        let cycle = Instant::now();
        let (_, len, _) = view::frame(&mut c, vec![Input::Text("а".into())], false)?;
        elapsed += cycle.elapsed();
        bytes += len;
        thread::sleep(Duration::from_millis(33).saturating_sub(cycle.elapsed()));
    }
    let dt = start.elapsed().as_secs_f64();
    println!(
        "Paced · {:.2} fps · {:.2} ms · {:.3} Mbps",
        60. / dt,
        elapsed.as_secs_f64() * 1000. / 60.,
        bytes as f64 * 8e-6 / dt
    );
    if pool::tools().is_ok() {
        let t = Instant::now();
        let mut total = 0;
        for _ in 0..10 {
            let (img, size, gpu) = view::frame(&mut c, vec![Input::Text("б".into())], true)?;
            if !gpu {
                println!("NVENC unavailable");
                break;
            }
            assert_eq!(img.size, [800, 450]);
            assert!(img.pixels.iter().any(|px| px != &img.pixels[0]));
            total += size;
        }
        let dt = t.elapsed().as_secs_f64();
        if total > 0 {
            println!(
                "NVENC · {:.2} fps · {:.2} ms · {:.3} Mbps",
                10. / dt,
                dt * 100.,
                total as f64 * 8e-6 / dt
            );
        }
    }
    unsafe {
        PostMessageW(hwnd, WM_APP, 0, 0);
    }
    thread::sleep(Duration::from_millis(80));
    assert_eq!(view::frame(&mut c, vec![], false)?.0.size, [640, 360]);
    b.revoke(a.id.key());
    assert!(view::frame(&mut c, vec![Input::Text("X".into())], false).is_err());
    // Re-establish a new session, then let the target disappear.
    thread::sleep(Duration::from_millis(120));
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Control, "test".into()));
    let mut c = connect(Some(Access::Full))?;
    drop(child.stdin.take());
    assert!(child.wait()?.success());
    assert!(view::frame(&mut c, vec![], false).is_err());
    Ok(())
}
