use super::*;
use windows_sys::Win32::{Security::*, System::Threading::*};
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Button {
    L,
    R,
    M,
    X1,
    X2,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Input {
    MouseAbs {
        x: u16,
        y: u16,
    },
    MouseRel {
        dx: i32,
        dy: i32,
    },
    Button {
        btn: Button,
        down: bool,
    },
    Wheel {
        dx: i32,
        dy: i32,
    },
    Key {
        vk: u16,
        scan: u16,
        extended: bool,
        down: bool,
    },
    Text(String),
    Heartbeat,
    ReleaseAll,
}
use Input::*;
fn integrity(pid: u32) -> Result<u32> {
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        ensure!(!p.is_null(), "Нет доступа к процессу");
        let mut token = null_mut();
        let ok = OpenProcessToken(p, TOKEN_QUERY, &mut token);
        CloseHandle(p);
        ensure!(ok != 0);
        let mut data = [0usize; 64];
        let mut len = 0;
        let ok = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut len,
        );
        CloseHandle(token);
        ensure!(ok != 0);
        let sid = (*(data.as_ptr().cast::<TOKEN_MANDATORY_LABEL>())).Label.Sid;
        ensure!(IsValidSid(sid) != 0);
        let n = *GetSidSubAuthorityCount(sid);
        ensure!(n > 0);
        Ok(*GetSidSubAuthority(sid, n as u32 - 1))
    }
}
fn permit(host: u32, target: u32) -> Result<()> {
    ensure!(
        host >= target,
        "Окно запущено от администратора: управление недоступно"
    );
    Ok(())
}
pub(crate) fn verify(w: &Window) -> Result<()> {
    permit(integrity(std::process::id())?, integrity(w.pid)?)
}
trait Injector {
    fn emit(&mut self, e: &Input) -> Result<()>;
    fn local(&self, _: u16) -> bool {
        false
    }
}
struct Held<I: Injector> {
    sink: I,
    ups: Vec<Input>,
    pulse: Instant,
    unrestricted: bool,
}
impl<I: Injector> Drop for Held<I> {
    fn drop(&mut self) {
        self.release()
    }
}
impl<I: Injector> Held<I> {
    fn new(sink: I) -> Self {
        Self {
            sink,
            ups: vec![],
            pulse: Instant::now(),
            unrestricted: false,
        }
    }
    fn release(&mut self) {
        while let Some(e) = self.ups.pop() {
            let _ = self.sink.emit(&e);
        }
    }
    fn tick(&mut self, allowed: bool) -> bool {
        let alive = self.pulse.elapsed() < Duration::from_millis(460);
        if !allowed || !alive {
            self.release()
        }
        alive
    }
    fn route(&mut self, e: Input, focused: bool) -> Result<()> {
        if !focused {
            self.release();
            if !matches!(e, Heartbeat | ReleaseAll) {
                return Ok(());
            }
        }
        self.event(e)
    }
    fn event(&mut self, e: Input) -> Result<()> {
        let mut up = e.clone();
        let down = match &mut up {
            Heartbeat => {
                self.pulse = Instant::now();
                return Ok(());
            }
            ReleaseAll => {
                self.release();
                return Ok(());
            }
            Input::Key {
                vk,
                scan,
                extended,
                down,
            } => {
                let k = *vk;
                // Only virtual keys from the viewer. Never trust peer-supplied scan codes.
                ensure!(matches!(k, 8..=254) && !matches!(k, 0xE5 | 0xE7));
                *scan = 0;
                *extended = matches!(k, 33..=40 | 45 | 46 | 91..=93 | 111 | 163 | 165)
                    || (k == 13 && *extended);
                let active = |code| {
                    self.ups
                        .iter()
                        .any(|x| matches!(x,Input::Key{vk,..} if *vk==code))
                        || self.sink.local(code)
                };
                let (ctrl, alt) = (
                    active(17) || active(162) || active(163),
                    active(18) || active(164) || active(165),
                );
                if *down
                    && (matches!(k, 120 | 121 | 46) && ctrl && alt
                        || !self.unrestricted
                            && (matches!(k, 91 | 92)
                                || k == 9 && alt
                                || k == 27 && (ctrl || alt)
                                || matches!(k, 18 | 164 | 165) && (active(9) || active(27))
                                || matches!(k, 17 | 162 | 163) && active(27)))
                {
                    return Ok(());
                }
                std::mem::take(down)
            }
            Input::Button { down, .. } => std::mem::take(down),
            Text(t) => {
                ensure!(t.len() <= 1024);
                return self.sink.emit(&e);
            }
            Wheel { dx, dy } => {
                ensure!(dx.unsigned_abs() <= 12000 && dy.unsigned_abs() <= 12000);
                return self.sink.emit(&e);
            }
            MouseRel { dx, dy } => {
                ensure!(dx.unsigned_abs() <= 32767 && dy.unsigned_abs() <= 32767);
                return self.sink.emit(&e);
            }
            MouseAbs { .. } => return self.sink.emit(&e),
        };
        let pos = self.ups.iter().position(|v| v == &up);
        if down {
            let mut press = up.clone();
            match &mut press {
                Input::Key { down, .. } | Input::Button { down, .. } => *down = true,
                _ => unreachable!(),
            }
            self.sink.emit(&press)?;
            if pos.is_none() {
                self.ups.push(up)
            }
        } else if let Some(i) = pos {
            self.sink.emit(&up)?;
            self.ups.remove(i);
        }
        Ok(())
    }
}
fn belongs(h: HWND, pid: u32) -> bool {
    unsafe {
        let mut id = 0;
        GetWindowThreadProcessId(h, &mut id) != 0 && id == pid
    }
}
pub(crate) fn focused(w: &Window) -> bool {
    unsafe { belongs(GetForegroundWindow(), w.pid) }
}
struct Native<'a> {
    game: bool,
    w: &'a Window,
    desktop: Option<&'a crate::video::desktop::Monitor>,
    full: bool,
    pos: POINT,
    buttons: usize,
}
fn pack(p: POINT) -> isize {
    (p.y as isize) << 16 | p.x as u16 as isize
}
fn button(b: Button) -> (u32, u32, u32, usize, u32) {
    match b {
        Button::L => (
            WM_LBUTTONDOWN,
            MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP,
            1,
            0,
        ),
        Button::R => (
            WM_RBUTTONDOWN,
            MOUSEEVENTF_RIGHTDOWN,
            MOUSEEVENTF_RIGHTUP,
            2,
            0,
        ),
        Button::M => (
            WM_MBUTTONDOWN,
            MOUSEEVENTF_MIDDLEDOWN,
            MOUSEEVENTF_MIDDLEUP,
            16,
            0,
        ),
        Button::X1 => (WM_XBUTTONDOWN, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 32, 1),
        Button::X2 => (WM_XBUTTONDOWN, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 64, 2),
    }
}
impl Injector for Native<'_> {
    fn local(&self, k: u16) -> bool {
        self.full && unsafe { GetAsyncKeyState(k as i32) < 0 }
    }
    fn emit(&mut self, e: &Input) -> Result<()> {
        let release = matches!(
            e,
            Input::Key { down: false, .. } | Input::Button { down: false, .. }
        );
        let root = if self.desktop.is_some() || self.full && release {
            self.w.handle as HWND
        } else {
            self.w.target()?
        };
        unsafe {
            if let MouseAbs { x, y } = *e {
                if let Some(m) = self.desktop {
                    let (x, y) = m.point(x, y);
                    self.pos = POINT { x, y };
                } else {
                    let (w, h) = self.w.dimensions()?;
                    self.pos = POINT {
                        x: (x as usize * (w - 1) / 65535) as i32,
                        y: (y as usize * (h - 1) / 65535) as i32,
                    };
                }
            }
            let mut pt = self.pos;
            if self.full {
                let send = |i: INPUT| -> Result<()> {
                    #[cfg(test)]
                    {
                        ensure!(std::env::var("ONEPC_OWNER_INPUT").as_deref() == Ok("YES"));
                        ensure!(GetForegroundWindow() == root && belongs(root, self.w.pid));
                    }
                    if self.desktop.is_some() {
                        ensure!(unlocked(), "Рабочий стол заблокирован");
                    } else if !release {
                        self.w.target()?;
                        ensure!(focused(self.w), "Окно не в фокусе на удалённом ПК")
                    }
                    ensure!(
                        SendInput(1, &i, size_of::<INPUT>() as i32) == 1,
                        "Ввод отклонён Windows"
                    );
                    Ok(())
                };
                let mouse = |flags, data, dx, dy| {
                    send(INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx,
                                dy,
                                mouseData: data,
                                dwFlags: flags,
                                ..Default::default()
                            },
                        },
                    })
                };
                let key = |vk, scan, flags| {
                    send(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: vk,
                                wScan: scan,
                                dwFlags: flags,
                                ..Default::default()
                            },
                        },
                    })
                };
                if matches!(e, Input::Button { down: true, .. } | Wheel { .. }) {
                    if let Some(m) = self.desktop {
                        ensure!(
                            GetCursorPos(&mut pt) != 0
                                && ((pt.x - m.left) as u32) < m.width
                                && ((pt.y - m.top) as u32) < m.height,
                            "Указатель вне монитора"
                        );
                    } else {
                        ensure!(
                            GetCursorPos(&mut pt) != 0 && belongs(WindowFromPoint(pt), self.w.pid),
                            "Указатель вне окна"
                        );
                        let mut area = RECT::default();
                        ensure!(
                            ScreenToClient(root, &mut pt) != 0
                                && GetClientRect(root, &mut area) != 0
                                && PtInRect(&area, pt) != 0
                        );
                    }
                }
                match *e {
                    MouseRel { dx, dy } if self.game => mouse(MOUSEEVENTF_MOVE, 0, dx, dy)?,
                    MouseAbs { .. } => {
                        if self.desktop.is_none() {
                            ensure!(ClientToScreen(root, &mut pt) != 0);
                        }
                        let norm = |v: i32, origin, extent| {
                            (((v - GetSystemMetrics(origin)) as i64 * 65535)
                                / (GetSystemMetrics(extent) - 1).max(1) as i64)
                                .clamp(0, 65535) as i32
                        };
                        mouse(
                            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                            0,
                            norm(pt.x, SM_XVIRTUALSCREEN, SM_CXVIRTUALSCREEN),
                            norm(pt.y, SM_YVIRTUALSCREEN, SM_CYVIRTUALSCREEN),
                        )?
                    }
                    Input::Key { vk, down, .. } if self.game => {
                        // Derive the scan code locally, after the VK shortcut filter.
                        let scan = MapVirtualKeyW(vk.into(), MAPVK_VK_TO_VSC_EX);
                        ensure!(scan != 0);
                        key(
                            0,
                            (scan & 255) as u16,
                            KEYEVENTF_SCANCODE
                                | if down { 0 } else { KEYEVENTF_KEYUP }
                                | if scan >> 8 == 0xe0 {
                                    KEYEVENTF_EXTENDEDKEY
                                } else {
                                    0
                                },
                        )?
                    }
                    Input::Key {
                        vk, down, extended, ..
                    } => key(
                        vk,
                        0,
                        if down { 0 } else { KEYEVENTF_KEYUP }
                            | if extended { KEYEVENTF_EXTENDEDKEY } else { 0 },
                    )?,
                    Text(ref s) => {
                        for ch in s.encode_utf16() {
                            key(0, ch, KEYEVENTF_UNICODE)?;
                            key(0, ch, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)?
                        }
                    }
                    Input::Button { btn, down } => {
                        let (_, d, u, _, x) = button(btn);
                        mouse(if down { d } else { u }, x, 0, 0)?
                    }
                    Wheel { dx, dy } => {
                        for (flag, v) in [(MOUSEEVENTF_WHEEL, dy), (MOUSEEVENTF_HWHEEL, dx)] {
                            if v != 0 {
                                mouse(flag, v as u32, 0, 0)?
                            }
                        }
                    }
                    _ => (),
                }
                return Ok(());
            }
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let mut target = root;
            if matches!(e, MouseAbs { .. } | Input::Button { .. } | Wheel { .. }) {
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
                    target = child;
                }
            } else if GetGUIThreadInfo(GetWindowThreadProcessId(root, null_mut()), &mut gui) != 0
                && IsChild(root, gui.hwndFocus) != 0
            {
                target = gui.hwndFocus;
            }
            let post = |msg, wp, lp| -> Result<()> {
                ensure!(belongs(target, self.w.pid) && PostMessageW(target, msg, wp, lp) != 0);
                Ok(())
            };
            match *e {
                MouseAbs { .. } => post(WM_MOUSEMOVE, self.buttons, pack(pt))?,
                Input::Button { btn, down } => {
                    let (msg, _, _, mask, x) = button(btn);
                    if down {
                        self.buttons |= mask
                    } else {
                        self.buttons &= !mask
                    }
                    post(
                        msg + u32::from(!down),
                        self.buttons | ((x as usize) << 16),
                        pack(pt),
                    )?
                }
                Wheel { dx, dy } => {
                    ensure!(ClientToScreen(target, &mut pt) != 0);
                    for (msg, v) in [(WM_MOUSEWHEEL, dy), (WM_MOUSEHWHEEL, dx)] {
                        if v != 0 {
                            post(msg, (v as u16 as usize) << 16 | self.buttons, pack(pt))?
                        }
                    }
                }
                Input::Key { vk, down, .. } => post(
                    if down { WM_KEYDOWN } else { WM_KEYUP },
                    vk as usize,
                    if down { 1 } else { 0xc0000001u32 as isize },
                )?,
                Text(ref s) => {
                    for ch in s.encode_utf16() {
                        post(WM_CHAR, ch as usize, 1)?
                    }
                }
                _ => (),
            }
            Ok(())
        }
    }
}
pub(crate) fn listen(
    w: &Window,
    options: Options,
    rx: mpsc::Receiver<(u64, Vec<Input>)>,
    echo: &std::sync::atomic::AtomicU64,
    allowed: impl Fn() -> Result<()>,
) -> Result<()> {
    let full = options.full;
    let mut held = Held::new(Native {
        game: options.game,
        w,
        desktop: None,
        full,
        pos: POINT::default(),
        buttons: 0,
    });
    loop {
        allowed()?;
        w.target()?;
        ensure!(held.tick(!full || focused(w)), "Нет heartbeat");
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok((stamp, events)) => {
                for e in events {
                    allowed()?;
                    if matches!(e, Heartbeat) {
                        echo.store(stamp, Ordering::Release)
                    }
                    held.route(e, !full || focused(w))?
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(_) => return Ok(()),
        }
    }
}
pub(crate) fn desktop(
    m: &crate::video::desktop::Monitor,
    unified: bool,
    rx: mpsc::Receiver<(u64, Vec<Input>)>,
    allowed: impl Fn() -> Result<()>,
) -> Result<()> {
    let dummy = Window {
        handle: 0,
        pid: 0,
        title: String::new(),
    };
    let mut held = Held::new(Native {
        game: false,
        w: &dummy,
        desktop: Some(m),
        full: true,
        pos: POINT::default(),
        buttons: 0,
    });
    held.unrestricted = unified;
    loop {
        allowed()?;
        ensure!(
            unlocked() && held.tick(true),
            "Рабочий стол недоступен или нет heartbeat"
        );
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok((_, events)) => {
                for e in events {
                    allowed()?;
                    held.event(e)?
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(_) => return Ok(()),
        }
    }
}
#[test]
fn safety() -> Result<()> {
    #[derive(Default, Clone)]
    struct Mock(std::rc::Rc<std::cell::RefCell<Vec<Input>>>);
    impl Injector for Mock {
        fn emit(&mut self, e: &Input) -> Result<()> {
            self.0.borrow_mut().push(e.clone());
            Ok(())
        }
    }
    let key = |vk| Input::Key {
        vk,
        scan: 0,
        extended: false,
        down: true,
    };
    for keys in [
        &[91][..],
        &[92],
        &[18, 9],
        &[165, 9],
        &[163, 27],
        &[9, 164],
        &[18, 27],
        &[17, 27],
        &[17, 16, 27],
        &[17, 18, 120],
        &[17, 18, 121],
    ] {
        let mut h = Held::new(Mock::default());
        for k in keys {
            h.event(key(*k))?
        }
        assert_eq!(h.sink.0.borrow().len(), keys.len() - 1);
    }
    let mut unified = Held::new(Mock::default());
    unified.unrestricted = true;
    for k in [91, 18, 9, 17, 27] {
        unified.event(key(k))?;
    }
    assert_eq!(unified.sink.0.borrow().len(), 5);
    unified.event(key(121))?;
    assert_eq!(unified.sink.0.borrow().len(), 5);
    for cause in [
        "release",
        "disconnect",
        "revoke",
        "banner",
        "focus",
        "heartbeat",
    ] {
        let sink = Mock::default();
        let mut h = Held::new(sink.clone());
        h.event(key(17))?;
        h.event(Input::Button {
            btn: Button::L,
            down: true,
        })?;
        match cause {
            "release" => h.event(ReleaseAll)?,
            "heartbeat" => {
                h.pulse -= Duration::from_millis(465);
                assert!(!h.tick(true))
            }
            "focus" => h.route(key(65), false)?,
            _ => (), // Disconnect and revocation return from listen and drop Held.
        }
        if matches!(cause, "focus" | "release" | "heartbeat") {
            assert!(h.ups.is_empty());
        }
        drop(h);
        let log = sink.0.borrow();
        assert_eq!(log.len(), 4);
        assert!(matches!(
            log[2],
            Input::Button {
                btn: Button::L,
                down: false
            }
        ));
        assert!(matches!(
            log[3],
            Input::Key {
                vk: 17,
                down: false,
                ..
            }
        ));
    }
    assert!(permit(1, 2).is_err());
    Ok(())
}
