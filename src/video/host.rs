use super::*;
use crate::{
    Reply,
    capture::{self, Banner, input, micros},
    wgc,
    wire::*,
};
use anyhow::Context;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Graphics::Direct3D11::*;

enum Source {
    Window(Window, Box<wgc::Source>),
    Print(Window, Option<(ID3D11Device, ID3D11DeviceContext)>),
    Desktop(desktop::Dup),
}
impl Source {
    fn open(t: &Target, o: Options) -> Result<Self> {
        match t {
            Target::Desktop(m) => Ok(Self::Desktop(desktop::Dup::new(m)?)),
            Target::Window(w) => {
                if !o.print
                    && let Ok(s) = wgc::Source::new(w)
                {
                    return Ok(Self::Window(w.clone(), Box::new(s)));
                }
                Ok(Self::Print(w.clone(), wgc::device().ok()))
            }
        }
    }
    fn dev(&self) -> Option<&ID3D11Device> {
        match self {
            Self::Desktop(d) => Some(&d.dev),
            Self::Print(_, d) => d.as_ref().map(|d| &d.0),
            Self::Window(_, s) => Some(s.device()),
        }
    }
    fn size(&self) -> Result<(u32, u32)> {
        match self {
            Self::Desktop(d) => Ok((d.monitor.width, d.monitor.height)),
            Self::Window(w, _) | Self::Print(w, _) => {
                let (x, y) = w.dimensions()?;
                Ok((x as u32, y as u32))
            }
        }
    }
    fn read(&mut self, enc: Option<&nvenc::Encoder>, size: (u32, u32)) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Desktop(d) => d.read(enc.map(|e| &e.texture)),
            Self::Window(w, s) => {
                if let Some(e) = enc {
                    Ok(s.copy(w, &e.texture)?.then(Vec::new))
                } else {
                    s.next(w)
                }
            }
            Self::Print(w, dev) => {
                let (x, y, data) = w.image(3)?;
                if size != (x as u32, y as u32) {
                    return Ok(None);
                }
                if let Some(e) = enc {
                    let region = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: x as u32,
                        bottom: y as u32,
                        back: 1,
                    };
                    unsafe {
                        dev.as_ref().unwrap().1.UpdateSubresource(
                            &e.texture,
                            0,
                            Some(&region),
                            data.as_ptr().cast(),
                            x as u32 * 4,
                            0,
                        )
                    }
                }
                Ok(Some(data))
            }
        }
    }
}

// Ctrl+Alt+F10 is process-wide. All approved streams share its visible
// emergency stop; closing one stream only releases that stream's local guard.
fn stream_banner() -> Result<std::sync::Arc<Banner>> {
    use std::sync::{Arc, Mutex, Weak};
    static SHARED: Mutex<Weak<Banner>> = Mutex::new(Weak::new());
    let mut slot = SHARED.lock().unwrap();
    if let Some(b) = slot.upgrade() {
        ensure!(b.0.load(Ordering::Acquire), "Управление остановлено");
        return Ok(b);
    }
    let b = Arc::new(Banner::start()?);
    *slot = Arc::downgrade(&b);
    Ok(b)
}

pub fn serve(
    id: &Identity,
    c: &mut Channel,
    t: Target,
    o: Options,
    udp: bool,
    unified: bool,
    check: impl Fn() -> Result<()> + Sync,
) -> Result<Reply> {
    t.validate(o)?;
    let banner = stream_banner()?;
    let local = Banner(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
        true,
    )));
    let active = &local.0;
    let allowed = || {
        check()?;
        ensure!(
            active.load(Ordering::Acquire)
                && banner.0.load(Ordering::Acquire)
                && capture::unlocked(),
            "Управление отключено"
        );
        Ok(())
    };
    let source = Source::open(&t, o)?;
    allowed()?;
    if let Target::Window(w) = &t
        && o.full
    {
        #[cfg(not(test))]
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(w.target()?);
        }
        #[cfg(test)]
        w.target()?;
    }
    c.read_timeout(3)?;
    c.put(&Reply::Ready)?;
    let link = if udp {
        id.video_socket(c, false)?
    } else {
        None
    };
    let mut reader = c.opposite()?;
    let (tx, rx) = mpsc::sync_channel(16);
    let (ctl, feedback) = mpsc::sync_channel(32);
    let echo = AtomicU64::new(0);
    thread::scope(|scope| {
        scope.spawn(|| {
            let _guard = Banner(active.clone());
            match &t {
                Target::Window(w) => {
                    let _ = input::listen(w, o, rx, &echo, allowed);
                }
                Target::Desktop(m) => {
                    let _ = input::desktop(m, unified, rx, allowed);
                }
            }
        });
        let running = active.clone();
        scope.spawn(move || {
            let _guard = Banner(running.clone());
            while running.load(Ordering::Acquire) {
                match reader.get::<Control>(128 * 1024) {
                    Ok(Control::Input(stamp, v)) if v.len() <= 64 => {
                        if tx.try_send((stamp, v)).is_err() {
                            break;
                        }
                    }
                    Ok(Control::Input(..)) | Err(_) => break,
                    Ok(m) => {
                        if ctl.try_send(m).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let r = stream(c, source, link, feedback, o, allowed);
        active.store(false, Ordering::Release);
        c.stop_read();
        r
    })
}
fn stream(
    c: &mut Channel,
    mut src: Source,
    link: Option<udp::Link>,
    feedback: mpsc::Receiver<Control>,
    o: Options,
    allowed: impl Fn() -> Result<()>,
) -> Result<Reply> {
    let mut udp = link.map(udp::Sender::new);
    let mut rate = udp::Rate::new(o.mbps);
    let mut enc: Option<nvenc::Encoder> = None;
    let mut hardware = o.hardware;
    let mut number = 0;
    let mut lost = None;
    let mut idr = true;
    let mut cached = false;
    let mut black = 0;
    let mut ping = Instant::now();
    let mut last = Instant::now();
    let mut next = last;
    let mut ack = 0;
    let mut waiting = None;
    let interval = Duration::from_secs_f64(1. / o.fps as f64);
    loop {
        allowed()?;
        for msg in feedback.try_iter() {
            allowed()?;
            match msg {
                Control::Input(..) => unreachable!(),
                Control::Lost(n) => {
                    ensure!(n > 0 && n <= number, "Некорректный Lost");
                    lost = Some(n);
                    rate.feedback(true, 0);
                }
                Control::Ack(n, stamp) => {
                    if n > ack && n <= number {
                        ack = n;
                        waiting = None;
                    }
                    rate.feedback(false, micros().saturating_sub(stamp) / 1000)
                }
                Control::Tcp => {
                    udp = None;
                    idr = true;
                }
                Control::Raw => {
                    hardware = false;
                    enc = None;
                    udp = None;
                }
                Control::ReadText => {
                    ensure!(matches!(src, Source::Desktop(_)));
                    c.put(&Message::Text(clipboard()?))?;
                }
                Control::WriteText(s) => {
                    ensure!(matches!(src, Source::Desktop(_)));
                    paste(s)?;
                }
            }
        }
        if ping.elapsed() >= Duration::from_millis(150) {
            c.put(&Message::Ping(micros()))?;
            ping = Instant::now();
        }
        if udp.is_some()
            && waiting.is_some_and(|t: Instant| t.elapsed() > Duration::from_millis(650))
        {
            udp = None;
            idr = true;
        }
        if Instant::now() < next {
            thread::sleep(
                (next.saturating_duration_since(Instant::now())).min(Duration::from_millis(2)),
            );
            continue;
        }
        let size = src.size()?;
        if hardware && enc.as_ref().is_none_or(|e| e.size != size) {
            cached = false;
            drop(enc.take());
            enc = src
                .dev()
                .and_then(|d| nvenc::Encoder::new(d, size, o.fps, rate.mbps).ok());
            if let Some(e) = enc.as_mut()
                && matches!(src, Source::Window(..))
            {
                e.guard = Some(black::Check::new(src.dev().unwrap(), &e.texture)?);
            }
            hardware = enc.is_some();
            idr = true;
        }
        let start = micros();
        let data = match src.read(enc.as_ref(), size) {
            Ok(Some(data)) => data,
            Ok(None)
                if !matches!(src, Source::Window(..))
                    || number > 0
                    || last.elapsed() < Duration::from_secs(2) =>
            {
                if (idr || lost.is_some()) && cached && enc.as_ref().is_some_and(|e| e.size == size)
                {
                    vec![]
                } else {
                    thread::sleep(Duration::from_micros(500));
                    continue;
                }
            }
            other => {
                if let Source::Window(w, _) = &src {
                    w.target()?;
                    src = Source::Print(w.clone(), wgc::device().ok());
                    enc = None;
                    continue;
                }
                other?.context(crate::i18n::tr("Нет изображения"))?
            }
        };
        let start = if let Source::Window(_, s) = &src {
            start.saturating_sub(s.age_us)
        } else {
            start
        };
        let capture = micros().saturating_sub(start);
        if !data.is_empty() {
            if data.len() != size.0 as usize * size.1 as usize * 4 {
                continue;
            }
            if data.as_chunks::<4>().0.iter().all(|p| p[..3] == [0; 3]) {
                black += 1
            } else {
                black = 0
            }
            ensure!(black < 30, "Возможно, защищённое содержимое");
        }
        last = Instant::now();
        next = (next + interval).max(last);
        let time = Instant::now();
        let bytes = if let Some(e) = &mut enc {
            if let Some(check) = &e.guard {
                check.submit();
            }
            let result = e
                .set_rate(rate.mbps, true)
                .and_then(|_| e.encode(number + 1, idr, lost.take()));
            let Ok(bytes) = result else {
                hardware = false;
                enc = None;
                udp = None;
                continue;
            };
            if let Some(check) = &e.guard {
                if check.black()? {
                    black += 1
                } else {
                    black = 0
                }
                ensure!(
                    black < 30,
                    "Окно не отдаёт изображение. Возможно, защищённое содержимое"
                );
            }
            cached = true;
            idr = false;
            bytes
        } else {
            miniz_oxide::deflate::compress_to_vec(&data, 1)
        };
        number += 1;
        let f = Frame {
            number,
            w: size.0 as usize,
            h: size.1 as usize,
            len: bytes.len(),
            nvenc: enc.is_some(),
            wgc: matches!(src, Source::Window(..)),
            start,
            capture,
            encode: time.elapsed().as_micros() as u64,
            sent: micros(),
            ..Default::default()
        };
        allowed()?;
        if let Source::Window(w, _) | Source::Print(w, _) = &src {
            w.target()?;
        }
        if let Some(sender) = &mut udp
            && f.nvenc
        {
            if sender.frame(&f, &bytes, &allowed).is_ok() {
                waiting.get_or_insert_with(Instant::now);
                continue;
            }
            udp = None;
        }
        allowed()?;
        c.put(&Message::Frame(f))?;
        for b in bytes.chunks(BLOCK) {
            allowed()?;
            c.send(b)?;
        }
    }
}
