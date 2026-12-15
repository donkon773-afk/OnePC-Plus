use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read},
    process::{Child, Command, Stdio},
};
use windows::{
    Win32::{
        Foundation as win,
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
    },
    core::Interface,
};

#[test]
#[ignore = "child only"]
fn flip_helper() -> Result<()> {
    let size = std::env::var("ONEPC_FLIP")?.parse::<i32>()?;
    let (tx, rx) = mpsc::channel::<()>();
    thread::spawn(move || {
        let _ = std::io::stdin().read(&mut [0]);
        drop(tx)
    });
    unsafe {
        let width = size.min(GetSystemMetrics(SM_CXSCREEN));
        let height = (width * 9 / 16).min(GetSystemMetrics(SM_CYSCREEN));
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE
                | if std::env::var_os("ONEPC_TOOL_PROBE").is_some() {
                    WS_EX_TOOLWINDOW
                } else {
                    WS_EX_APPWINDOW
                },
            windows_sys::w!("STATIC"),
            windows_sys::w!("OnePC Flip Test"),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            width,
            height,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        );
        ensure!(!hwnd.is_null());
        let (dev, ctx) = wgc::device()?;
        let context: ID3D11DeviceContext1 = ctx.cast()?;
        let factory: IDXGIFactory2 = CreateDXGIFactory1()?;
        let swap = factory.CreateSwapChainForHwnd(
            &dev,
            win::HWND(hwnd),
            &DXGI_SWAP_CHAIN_DESC1 {
                Width: width as u32,
                Height: height as u32,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            },
            None,
            None,
        )?;
        let tex: ID3D11Texture2D = swap.GetBuffer(0)?;
        let mut view = None;
        dev.CreateRenderTargetView(&tex, None, Some(&mut view))?;
        let view = view.unwrap();
        let mut msg = MSG::default();
        let t = Instant::now();
        let mut i = 0;
        while rx.try_recv() == Err(mpsc::TryRecvError::Empty) && t.elapsed().as_secs() < 150 {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_APP {
                    MoveWindow(hwnd, 0, 0, msg.wParam as i32, 449, 1);
                }
                DispatchMessageW(&msg);
            }
            let x = i * 7 % (width - 100);
            context.ClearRenderTargetView(&view, &[(i % 256) as f32 / 255., 0.3, 0.7, 1.]);
            context.ClearView(
                &view,
                &[0.2, 1., 0.2, 1.],
                Some(&[win::RECT {
                    left: x,
                    top: 100,
                    right: x + 100,
                    bottom: 300,
                }]),
            );
            swap.Present(1, DXGI_PRESENT(0)).ok()?;
            if i == 1 {
                eprintln!("{}", hwnd as usize)
            }
            i += 1;
        }
        DestroyWindow(hwnd);
    }
    Ok(())
}
fn flip(width: i32) -> Result<(Child, Window)> {
    flip_style(width, false)
}
fn flip_style(width: i32, tool: bool) -> Result<(Child, Window)> {
    let mut command = Command::new(std::env::current_exe()?);
    if tool {
        command.env("ONEPC_TOOL_PROBE", "1");
    } else {
        command.env_remove("ONEPC_TOOL_PROBE");
    }
    let mut child = command
        .env("ONEPC_FLIP", width.to_string())
        .args([
            "--exact",
            "capture::bench::flip_helper",
            "--ignored",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut line = String::new();
    BufReader::new(child.stderr.take().unwrap()).read_line(&mut line)?;
    let hwnd = line.trim().parse::<usize>().context(line)? as HWND;
    let w = identify(hwnd).context("Flip")?;
    ensure!(w.pid == child.id());
    Ok((child, w))
}
fn record(rows: &mut Vec<Value>, row: Value) -> Result<()> {
    println!("{row}");
    rows.push(row);
    std::fs::create_dir_all("target/bench")?;
    std::fs::write("target/bench/flip.json", serde_json::to_vec_pretty(rows)?)?;
    Ok(())
}
fn measure(w: &Window, rows: &mut Vec<Value>) -> Result<()> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe {
        EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode);
    }
    for flag in [1, 3, 0] {
        let mut source = if flag == 0 {
            Some(wgc::Source::new(w)?)
        } else {
            None
        };
        let mut black = 0;
        let mut changes = 0;
        let mut previous = None;
        let mut count = 0;
        let t = Instant::now();
        while count < 300 && t.elapsed().as_secs() < 20 {
            let data = if let Some(src) = &mut source {
                let Some(d) = src.next(w)? else {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                };
                d
            } else {
                w.image(flag)?.2
            };
            if data.as_chunks::<4>().0.iter().all(|p| p[..3] == [0; 3]) {
                black += 1
            }
            if previous.replace(data[2]).is_some_and(|v| v != data[2]) {
                changes += 1;
            }
            count += 1;
        }
        record(
            rows,
            json!({"method":if flag==0{"WGC"}else{"PrintWindow"},"flag":flag,"hz":mode.dmDisplayFrequency,"frames":count,"changes":changes,"black":black,"fps":count as f64/t.elapsed().as_secs_f64()}),
        )?;
    }
    Ok(())
}
fn connect(a: &Node, b: &Node, w: &Window, fps: u32) -> Result<Channel> {
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Control, "test".into()));
    let mut c = a.id.connect(b.id.addr, b.id.key())?;
    c.put(&Request::Control(
        w.clone(),
        Options {
            hardware: true,
            fps,
            ..Default::default()
        },
    ))?;
    for _ in 0..250 {
        if let Some(q) = b.prompts.lock().unwrap().pop_front() {
            ensure!(q.key == a.id.key());
            q.answer.send(Some(Access::Full)).unwrap();
            break;
        }
        thread::sleep(Duration::from_millis(10))
    }
    let reply = c.get::<Reply>(4096)?;
    ensure!(matches!(reply, Reply::Ready), "{reply:?}");
    c.read_timeout(5)?;
    let mut writer = c.opposite()?;
    thread::spawn(move || {
        while writer.put(&(micros(), vec![Input::Heartbeat])).is_ok() {
            thread::sleep(Duration::from_millis(125))
        }
    });
    Ok(c)
}
fn stream(a: &Node, b: &Node, w: &Window, rows: &mut Vec<Value>, fps: u32) -> Result<()> {
    let mut c = connect(a, b, w, fps)?;
    let mut r = view::Reader::default();
    let mut times = vec![];
    let mut rates = vec![];
    let mut bytes = 0;
    let mut start = Instant::now();
    let mut block = start;
    for i in 0..330 {
        let sample = r.frame(&mut c, true)?;
        let f = sample.meta;
        ensure!(f.nvenc, "NVENC unavailable");
        if i < 30 {
            start = Instant::now();
            block = start;
            continue;
        }
        bytes += f.len;
        times.push([
            f.capture,
            f.encode,
            sample.end.saturating_sub(f.sent + sample.decode),
            sample.decode,
            sample.end.saturating_sub(f.start),
        ]);
        if times.len() % 30 == 0 {
            rates.push(30. / block.elapsed().as_secs_f64());
            block = Instant::now()
        }
        if i == 329 {
            let dt = start.elapsed().as_secs_f64();
            rates.sort_by(f64::total_cmp);
            let mut stats = vec![];
            for j in 0..5 {
                times.sort_by_key(|v| v[j]);
                stats.push([times[150][j], times[285][j], times[297][j]]);
            }
            record(
                rows,
                json!({"target":fps,"size":[f.w,f.h],"wgc":f.wgc,"fps":300./dt,"median_fps":(rates[4]+rates[5])/2.,"Mbps":bytes as f64*8e-6/dt,"dropped":f.dropped,"us":stats}),
            )?;
        }
    }
    c.shutdown();
    Ok(())
}
#[test]
#[ignore = "own flip windows only"]
fn flip_bench() -> Result<()> {
    ensure!(unlocked());
    let tmp = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
    let a = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("a"))?;
    let b = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("b"))?;
    println!("{} {}", a.id.addr, b.id.addr);
    let mut rows = vec![];
    for width in [1280, 1920] {
        let (mut child, w) = flip(width)?;
        if width == 1280
            && let Err(e) = measure(&w, &mut rows)
        {
            record(&mut rows, json!({"WGC_error":format!("{e:#}")}))?;
        }
        let outcome = stream(&a, &b, &w, &mut rows, 144);
        if outcome.is_ok() && width == 1280 {
            thread::sleep(Duration::from_millis(200));
            stream(&a, &b, &w, &mut rows, 60)?;
        }
        drop(child.stdin.take());
        child.wait()?;
        outcome?;
        thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}
#[test]
#[ignore = "own flip resize"]
fn cycle_bench() -> Result<()> {
    use std::sync::atomic::Ordering;
    ensure!(unlocked());
    let tmp = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
    let a = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("a"))?;
    let b = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("b"))?;
    let (mut child, w) = flip(800)?;
    for i in 0..20 {
        let mut c = connect(&a, &b, &w, 144)?;
        let mut r = view::Reader::default();
        let sample = r.frame(&mut c, true)?;
        ensure!(sample.meta.nvenc);
        let width = if i % 2 == 0 { 639 } else { 800 };
        unsafe {
            ensure!(PostMessageW(w.target()?, WM_APP, width, 0) != 0);
        }
        let t = Instant::now();
        loop {
            let s = r.frame(&mut c, true)?;
            ensure!(s.meta.nvenc && t.elapsed().as_secs() < 5);
            if s.meta.w == width {
                break;
            }
        }
        c.shutdown();
        drop(r);
        for _ in 0..100 {
            if codec::ACTIVE.load(Ordering::SeqCst) == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(20))
        }
        ensure!(codec::ACTIVE.load(Ordering::SeqCst) == 0);
        thread::sleep(Duration::from_millis(80));
        println!("{} · ffmpeg 0", i + 1);
    }
    drop(child.stdin.take());
    child.wait()?;
    std::fs::create_dir_all("target/bench")?;
    std::fs::write(
        "target/bench/cycles.json",
        json!({"cycles":20,"orphans":0}).to_string(),
    )?;
    Ok(())
} // This helper runs only via the explicit owner test. It never injects events.
#[test]
#[ignore = "child only"]
fn scroll_helper() -> Result<()> {
    ensure!(std::env::var("ONEPC_SCROLL_CHILD").as_deref() == Ok("1"));
    let (tx, rx) = mpsc::channel::<()>();
    thread::spawn(move || {
        let _ = std::io::stdin().read(&mut [0]);
        drop(tx)
    });
    unsafe {
        let text: Vec<u16> = format!("OnePC test\r\n{}\0", "line\r\n".repeat(150))
            .encode_utf16()
            .collect();
        let h = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            windows_sys::w!("EDIT"),
            text.as_ptr(),
            WS_POPUP | WS_VISIBLE | WS_VSCROLL | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32,
            100,
            130,
            700,
            400,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        );
        ensure!(!h.is_null());
        SetForegroundWindow(h);
        eprintln!("{}", h as usize);
        let t = Instant::now();
        let mut msg = MSG::default();
        let mut wheel = vec![];
        let mut scroll = false;
        let mut drag = vec![];
        let mut keys = vec![];
        while rx.try_recv() == Err(mpsc::TryRecvError::Empty) && t.elapsed().as_secs() < 15 {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                match msg.message {
                    WM_MOUSEWHEEL => wheel.push((msg.wParam >> 16) as i16),
                    WM_LBUTTONDOWN | WM_LBUTTONUP => drag.push(msg.message),
                    WM_MOUSEMOVE if msg.wParam & 1 != 0 => drag.push(WM_MOUSEMOVE),
                    WM_KEYDOWN | WM_KEYUP if matches!(msg.wParam, 112 | 113) => {
                        keys.push((msg.message, msg.wParam, micros()));
                        if msg.message == WM_KEYUP && msg.wParam == 113 {
                            eprintln!("{}", micros());
                        }
                    }
                    WM_APP => {
                        let mut buf = [0u16; 64];
                        let n = GetWindowTextW(h, buf.as_mut_ptr(), 64);
                        ensure!(String::from_utf16_lossy(&buf[..n as usize]) == "Привет");
                    }
                    _ => (),
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
                scroll |= SendMessageW(h, 0x00CE, 0, 0) > 0; // EM_GETFIRSTVISIBLELINE
            }
            thread::sleep(Duration::from_millis(2))
        }
        DestroyWindow(h);
        ensure!(wheel == [-120, 120] && scroll);
        ensure!(
            drag.len() >= 5
                && drag[0] == WM_LBUTTONDOWN
                && drag.last() == Some(&WM_LBUTTONUP)
                && drag[1..drag.len() - 1].iter().all(|v| *v == WM_MOUSEMOVE)
        );
        ensure!(
            keys.len() == 4
                && keys[0].0 == WM_KEYDOWN
                && keys[1].0 == WM_KEYUP
                && keys[1].2 - keys[0].2 >= 280000
                && keys[2].0 == WM_KEYDOWN
                && keys[3].0 == WM_KEYUP
        );
    }
    Ok(())
}
#[test]
#[ignore = "owner only, real SendInput"]
fn live_owner() -> Result<()> {
    ensure!(std::env::var("ONEPC_OWNER_INPUT").as_deref() == Ok("YES"));
    let mut child = Command::new(std::env::current_exe()?)
        .env("ONEPC_SCROLL_CHILD", "1")
        .args([
            "--exact",
            "capture::bench::scroll_helper",
            "--ignored",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut log = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    log.read_line(&mut line)?;
    let hwnd = line.trim().parse::<usize>()? as HWND;
    let w = identify(hwnd).context("EDIT")?;
    ensure!(w.pid == child.id());
    let temp = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
    let a = Node::start("127.0.0.1:0".parse()?, &temp.path().join("a"))?;
    let b = Node::start("127.0.0.1:0".parse()?, &temp.path().join("b"))?;
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Control, "test".into()));
    let mut c = a.id.connect(b.id.addr, b.id.key())?;
    c.put(&Request::Control(
        w.clone(),
        Options {
            full: true,
            print: true,
            fps: 30,
            ..Default::default()
        },
    ))?;
    for _ in 0..200 {
        if let Some(q) = b.prompts.lock().unwrap().pop_front() {
            ensure!(q.request.contains("ПОЛНОЕ УПРАВЛЕНИЕ") && q.key == a.id.key());
            q.answer.send(Some(Access::Full)).unwrap();
            break;
        }
        thread::sleep(Duration::from_millis(10))
    }
    ensure!(matches!(c.get::<Reply>(4096)?, Reply::Ready));
    let mut reader = c.opposite()?;
    thread::spawn(move || {
        let mut r = view::Reader::default();
        while r.frame(&mut reader, false).is_ok() {}
    });
    let key = |vk, down| Input::Key {
        vk,
        down,
        extended: false,
        scan: 0,
    };
    let mut send = |e| -> Result<()> {
        ensure!(w.target()? == hwnd && unsafe { GetForegroundWindow() == hwnd });
        c.put(&(micros(), vec![Input::Heartbeat, e]))?;
        thread::sleep(Duration::from_millis(30));
        Ok(())
    };
    send(Input::MouseAbs { x: 20000, y: 20000 })?;
    for dy in [-120, 120] {
        send(Input::Wheel { dx: 0, dy })?
    }
    send(Input::Button {
        btn: Button::L,
        down: true,
    })?;
    for x in [23000, 26000, 29000, 32000, 35000] {
        send(Input::MouseAbs { x, y: 20000 })?
    }
    send(Input::Button {
        btn: Button::L,
        down: false,
    })?;
    for e in [
        key(17, true),
        key(65, true),
        key(65, false),
        key(17, false),
        Input::Text("Привет".into()),
    ] {
        send(e)?
    }
    unsafe {
        PostMessageW(hwnd, WM_APP, 0, 0);
    }
    send(key(112, true))?;
    for _ in 0..2 {
        thread::sleep(Duration::from_millis(105));
        send(Input::Heartbeat)?
    }
    send(key(112, false))?;
    send(key(113, true))?;
    let closed = micros();
    c.shutdown();
    line.clear();
    log.read_line(&mut line)?;
    let released = line.trim().parse::<u64>()?;
    ensure!((closed..=closed + 500000).contains(&released));
    drop(child.stdin.take());
    ensure!(child.wait()?.success());
    Ok(())
}

#[test]
#[ignore = "own flip window, no input"]
fn wgc_rate() -> Result<()> {
    let (mut probe, tool) = flip_style(1920, true)?;
    println!("WS_EX_TOOLWINDOW: {:?}", wgc::Source::new(&tool).err());
    drop(probe.stdin.take());
    probe.wait()?;
    let (mut child, w) = flip(1920)?;
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe {
        ensure!(EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) != 0);
    }
    let hz = mode.dmDisplayFrequency;
    let mut source = wgc::Source::new(&w)?;
    let t = Instant::now();
    let mut count = 0;
    let mut changes = 0;
    let mut prev = None;
    while t.elapsed() < Duration::from_secs(4) {
        if let Some(p) = source.next(&w)? {
            count += 1;
            changes += usize::from(prev.replace(p[2]) != Some(p[2]));
        } else {
            thread::sleep(Duration::from_millis(1));
        }
    }
    let fps = count as f64 / t.elapsed().as_secs_f64();
    println!(
        "WGC {:?} {hz} Hz: {fps:.2} fps {count} frames {changes} changes",
        w.dimensions()?
    );
    drop(child.stdin.take());
    child.wait()?;
    ensure!(fps >= 0.9 * hz as f64 && changes > count * 9 / 10);
    Ok(())
}

#[test]
#[ignore = "own 1080p flip source + D3D11 viewer, no input"]
fn stage3_loopback() -> Result<()> {
    let (mut child, w) = flip(1920)?;
    let tmp = tempfile::tempdir_in("target-astra")?;
    let a = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("viewer"))?;
    let b = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("host"))?;
    println!("{} → {}", a.id.addr, b.id.addr);
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Control, "bench".into()));
    let target = video::Target::Window(w.clone());
    let o = Options {
        fps: 144,
        mbps: 40,
        hardware: true,
        ..Default::default()
    };
    for (udp, recovery) in [(true, false), (false, false), (true, true)] {
        let mut c = a.id.connect(b.id.addr, b.id.key())?;
        c.put(&Request::Stream(target.clone(), o, udp))?;
        for _ in 0..300 {
            if let Some(q) = b.prompts.lock().unwrap().pop_front() {
                ensure!(q.key == a.id.key() && q.request.contains("мягкое управление"));
                q.answer.send(Some(Access::Control)).unwrap();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        match c.get::<Reply>(4096)? {
            Reply::Ready => (),
            r => bail!("{r:?}"),
        }
        if recovery {
            video::client::recovery(&a.id, c, &w)?;
            break;
        }
        let r = video::client::run(
            &a.id,
            c,
            &target,
            o,
            udp,
            video::client::Output::Bench,
            |_| Some(vec![]),
        )
        .inspect_err(|_| {
            for line in b.events.lock().unwrap().iter().take(3) {
                println!("host: {line}");
            }
        })?;
        println!("udp={udp} p50/p95 ms {}", r.summary());
        ensure!(r.samples.len() >= 100 && r.gpu >= 100 && r.wgc >= 100 && (r.udp >= 100) == udp);
        thread::sleep(Duration::from_millis(300));
    }
    drop(child.stdin.take());
    child.wait()?;
    Ok(())
}

#[test]
#[ignore = "DXGI primary, GPU-only, no display, no input"]
fn desktop_texture() -> Result<()> {
    let (mut child, _) = flip(1920)?;
    let m = video::desktop::list()?
        .into_iter()
        .find(|m| m.left == 0 && m.top == 0)
        .context("Нет основного монитора")?;
    let mut d = video::desktop::Dup::new(&m)?;
    let mut texture = None;
    unsafe {
        d.dev.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: m.width,
                Height: m.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            },
            None,
            Some(&mut texture),
        )?;
    }
    let t = Instant::now();
    let mut n = 0;
    while t.elapsed() < Duration::from_secs(2) {
        if d.read(texture.as_ref())?.is_some() {
            n += 1;
        }
    }
    println!(
        "DDA {}: {n} frames in {:.3}s",
        m.label(),
        t.elapsed().as_secs_f64()
    );
    drop(child.stdin.take());
    child.wait()?;
    ensure!(n > 1);
    Ok(())
}
