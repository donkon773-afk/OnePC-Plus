use super::*;
use crate::{
    capture::{MAX, micros},
    codec, wgc,
    wire::*,
};
use anyhow::{Context, bail};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Foundation::HWND;
enum Packet {
    Data(Frame, Vec<u8>, bool, u64),
    Lost(u64),
    NoUdp,
    Text(String),
    Ping(u64),
}
fn valid(f: &Frame) -> Result<()> {
    ensure!(
        (1..=4096).contains(&f.w)
            && (1..=2160).contains(&f.h)
            && (1..=MAX + 1024 * 1024).contains(&f.len)
    );
    Ok(())
}
fn tcp(mut c: Channel, tx: &mpsc::SyncSender<Result<Packet>>) -> Result<()> {
    loop {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Video(Message),
            Error {
                #[serde(rename = "Error")]
                reason: String,
            },
        }
        let msg = match c.get::<Wire>(128 * 1024)? {
            Wire::Error { reason } => bail!("{reason}"),
            Wire::Video(Message::Text(s)) => Packet::Text(s),
            Wire::Video(Message::Ping(t)) => Packet::Ping(t),
            Wire::Video(Message::Frame(f)) => {
                valid(&f)?;
                let mut data = Vec::with_capacity(f.len);
                while data.len() < f.len {
                    let chunk = c.recv()?;
                    ensure!(!chunk.is_empty() && data.len() + chunk.len() <= f.len);
                    data.extend(chunk);
                }
                Packet::Data(f, data, false, micros())
            }
        };
        if tx.send(Ok(msg)).is_err() {
            return Ok(());
        }
    }
}
struct Stop(Arc<AtomicBool>, Channel);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.shutdown()
    }
}
#[derive(Default)]
pub struct Stats {
    pub samples: Vec<[u64; 6]>,
    pub frames: usize,
    pub gpu: usize,
    pub udp: usize,
    pub wgc: usize,
    pub elapsed: f64,
    pub size: (u32, u32),
}
impl Stats {
    #[cfg(test)]
    pub fn summary(&self) -> String {
        let mut text = format!(
            "{:?}, {} frames / {:.3}s = {:.2} fps, WGC {} DXVA {} UDP {}",
            self.size,
            self.frames,
            self.elapsed,
            self.frames.saturating_sub(1) as f64 / self.elapsed,
            self.wgc,
            self.gpu,
            self.udp
        );
        for (i, label) in ["capture", "encode", "network", "decode", "present", "total"]
            .iter()
            .enumerate()
        {
            let mut v: Vec<_> = self.samples.iter().map(|r| r[i]).collect();
            v.sort_unstable();
            if !v.is_empty() {
                text.push_str(&format!(
                    " {label}={:.3}/{:.3}",
                    v[v.len() / 2] as f64 / 1000.,
                    v[v.len() * 95 / 100] as f64 / 1000.
                ));
            }
        }
        text
    }
}
pub enum Output<'a> {
    Native,
    #[cfg(test)]
    Bench,
    Embedded(&'a mut dyn FnMut(crate::egui::ColorImage)),
}
pub fn run(
    id: &Identity,
    mut c: Channel,
    target: &Target,
    o: Options,
    use_udp: bool,
    mut output: Output<'_>,
    mut status: impl FnMut(&str) -> Option<Vec<Input>>,
) -> Result<Stats> {
    let desktop = target.is_desktop();
    #[cfg(test)]
    let bench = matches!(output, Output::Bench);
    #[cfg(not(test))]
    let bench = false;
    let embedded = matches!(output, Output::Embedded(_));
    ensure!(!embedded || !desktop);
    c.read_timeout(5)?;
    let link = if use_udp {
        id.video_socket(&mut c, true)?
    } else {
        None
    };
    let stop = Stop(Arc::new(AtomicBool::new(false)), c.opposite()?);
    let (tx, rx) = mpsc::sync_channel(4);
    let reader = c.opposite()?;
    if let Some(link) = link {
        let done = stop.0.clone();
        let feed = tx.clone();
        thread::spawn(move || {
            let mut udp = udp::Receiver::default();
            while !done.load(Ordering::Acquire) {
                let packet = match udp.receive(&link) {
                    Ok(udp::Event::Frame(f, bytes)) => Packet::Data(f, bytes, true, micros()),
                    Ok(udp::Event::Lost(n)) => Packet::Lost(n),
                    Ok(udp::Event::Idle) => continue,
                    Err(_) => {
                        let _ = feed.send(Ok(Packet::NoUdp));
                        return;
                    }
                };
                if let Err(mpsc::TrySendError::Disconnected(_)) = feed.try_send(Ok(packet)) {
                    break;
                }
            }
        });
    }
    thread::spawn(move || {
        if let Err(e) = tcp(reader, &tx) {
            let _ = tx.send(Err(e));
        }
    });
    c.put(&Control::Input(micros(), vec![Input::Heartbeat]))?;
    let mut window = if embedded {
        None
    } else {
        Some(native::Viewer::new(desktop, bench)?)
    };
    let (dev, ctx) = wgc::device()?;
    let mut display: Option<decode::Display> = None;
    let mut decoder: Option<decode::Decoder> = None;
    let mut pipe: Option<codec::Pipe> = None;
    let mut software = false;
    let mut raw = false;
    let mut pending = VecDeque::new();
    let mut since = Instant::now();
    let mut pulse = Instant::now();
    let mut last = 0;
    let mut last_request = Instant::now() - Duration::from_secs(1);
    let mut need_idr = true;
    let mut stats = Stats::default();
    let mut begin = Instant::now();
    let mut tcp_only = false;
    let mut title = String::from("Ожидание видео");
    let mut refresh = Instant::now();
    loop {
        if bench {
            ensure!(since.elapsed() < Duration::from_secs(10), "Нет кадров");
        }
        let Some(shortcut) = status(&title) else {
            break;
        };
        if (desktop || embedded) && !bench && !shortcut.is_empty() {
            c.put(&Control::Input(micros(), shortcut))?;
        }
        if let Some(window) = &mut window
            && !window.pump(|m| if bench { Ok(()) } else { c.put(&m) })?
        {
            break;
        }
        if pulse.elapsed() >= Duration::from_millis(100) {
            c.put(&Control::Input(micros(), vec![Input::Heartbeat]))?;
            pulse = Instant::now();
        }
        let (f, mut bytes, udp, recv) = match rx.recv_timeout(Duration::from_millis(2)) {
            Ok(p) => match p? {
                Packet::Ping(t) => {
                    c.put(&Control::Ack(last, t))?;
                    continue;
                }
                Packet::Text(s) => {
                    if desktop && let Some(window) = &mut window {
                        window.receive_text(s)?;
                    }
                    continue;
                }
                Packet::Lost(n) => {
                    if !tcp_only && n > last {
                        c.put(&Control::Lost(n))?;
                        need_idr = true;
                    }
                    continue;
                }
                Packet::NoUdp => {
                    c.put(&Control::Tcp)?;
                    tcp_only = true;
                    continue;
                }
                Packet::Data(f, b, u, t) => (f, b, u, t),
            },
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => bail!("Соединение закрыто"),
        };
        valid(&f)?;
        if f.number <= last || udp && tcp_only {
            continue;
        }
        if udp && micros().saturating_sub(recv) > 45_000 {
            if !need_idr {
                c.put(&Control::Lost(f.number))?;
            }
            last = f.number;
            need_idr = true;
            continue;
        }
        if !udp {
            tcp_only = true
        }
        if f.nvenc && f.number != last + 1 {
            c.put(&Control::Lost(last + 1))?;
            need_idr = true;
        }
        last = f.number;
        if raw && f.nvenc {
            continue;
        }
        if f.nvenc && need_idr {
            if !bytes
                .windows(4)
                .any(|s| s[..3] == [0, 0, 1] && s[3] & 31 == 5)
            {
                if last_request.elapsed() > Duration::from_millis(150) {
                    c.put(&Control::Lost(last))?;
                    last_request = Instant::now();
                }
                continue;
            }
            need_idr = false;
            decoder = None;
            pipe = None;
            pending.clear();
        }
        let size = (f.w as u32, f.h as u32);
        if display.as_ref().is_none_or(|d| d.size != size) {
            drop(display.take());
            decoder = None;
            pipe = None;
            pending.clear();
            unsafe {
                ctx.Flush();
            }
            display = Some(match &window {
                Some(window) => decode::Display::new(&dev, HWND(window.hwnd), size)?,
                None => decode::Display::embedded(&dev, size)?,
            });
        }
        let screen = display.as_mut().unwrap();
        let start = micros();
        let (meta, arrival, decode_start, show, gpu) = if !f.nvenc {
            let data = miniz_oxide::inflate::decompress_to_vec_with_limit(&bytes, f.w * f.h * 4)
                .map_err(|_| anyhow::anyhow!("Кадр повреждён"))?;
            let show = micros();
            screen.upload(&ctx, &data)?;
            (f, recv, start, show, false)
        } else if software {
            if pipe.is_none() {
                pipe = codec::Pipe::new(f.w, f.h, None).ok()
            }
            let Some(p) = pipe.as_mut() else {
                c.put(&Control::Raw)?;
                raw = true;
                continue;
            };
            bytes.extend_from_slice(&[0, 0, 0, 1, 9, 240]);
            bytes.extend_from_slice(&[0; 32]);
            let result = (|| -> Result<_> {
                p.push(f, bytes, false)?;
                loop {
                    if let Some(out) = p.pop(true)? {
                        return Ok(Some(out));
                    }
                    if p.ready() {
                        return Ok(None);
                    }
                }
            })();
            match result {
                Ok(Some((meta, pixels, us))) => {
                    let show = micros();
                    screen.upload(&ctx, &pixels)?;
                    (meta, recv, show.saturating_sub(us), show, false)
                }
                Ok(None) => continue,
                Err(_) => {
                    raw = true;
                    c.put(&Control::Raw)?;
                    continue;
                }
            }
        } else {
            let result = (|| -> Result<_> {
                if decoder.is_none() {
                    decoder = Some(decode::Decoder::new(&dev, size, o.fps).context("DXVA init")?)
                }
                let number = f.number;
                pending.push_back((f, recv, start));
                ensure!(pending.len() < 10, "Декодер не отдаёт кадры");
                let Some(surface) = decoder.as_ref().unwrap().submit(&bytes, number, o.fps)? else {
                    return Ok(None);
                };
                let show = micros();
                let i = pending
                    .iter()
                    .position(|(f, _, _)| f.number == surface.number)
                    .context("DXVA timestamp")?;
                let (meta, arrival, decode_start) = pending.remove(i).unwrap();
                screen.blit(&dev, &surface)?;
                Ok(Some((meta, arrival, decode_start, show, true)))
            })();
            match result {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(e) if bench => return Err(e),
                Err(_) => {
                    software = true;
                    need_idr = true;
                    decoder = None;
                    pending.clear();
                    c.put(&Control::Lost(last))?;
                    continue;
                }
            }
        };
        if let Output::Embedded(publish) = &mut output {
            publish(screen.image(&ctx)?)
        }
        let end = micros();
        since = Instant::now();
        if stats.frames == 0 {
            begin = Instant::now();
        }
        stats.frames += 1;
        stats.gpu += usize::from(gpu);
        stats.udp += usize::from(udp);
        stats.wgc += usize::from(meta.wgc);
        stats.size = size;
        stats.elapsed = begin.elapsed().as_secs_f64();
        if bench {
            if stats.frames == 31 {
                begin = Instant::now();
                stats.gpu = usize::from(gpu);
                stats.wgc = usize::from(meta.wgc);
                stats.udp = usize::from(udp);
            }
            if stats.frames >= 31 {
                stats.samples.push([
                    meta.capture,
                    meta.encode,
                    arrival.saturating_sub(meta.sent),
                    show.saturating_sub(decode_start),
                    end.saturating_sub(show),
                    end.saturating_sub(meta.start),
                ]);
            }
            if stats.samples.len() >= 361 || stats.elapsed > 12. {
                stats.frames = stats.samples.len();
                stats.elapsed = begin.elapsed().as_secs_f64();
                break;
            }
        }
        if refresh.elapsed() >= Duration::from_millis(500) {
            title = format!(
                "{} · {} · {} · {:.1} кадр/с",
                if desktop {
                    "DXGI"
                } else if meta.wgc {
                    "WGC"
                } else {
                    "PrintWindow"
                },
                if gpu {
                    "NVENC → D3D11VA"
                } else if meta.nvenc {
                    "FFmpeg"
                } else {
                    "DEFLATE"
                },
                if udp { "UDP" } else { "TCP" },
                stats.frames as f64 / stats.elapsed
            );
            if let Some(window) = &window {
                window.title(&title);
            }
            refresh = Instant::now();
        }
    }
    let _ = c.put(&Control::Input(micros(), vec![Input::ReleaseAll]));
    Ok(stats)
}

#[cfg(test)]
pub(crate) fn recovery(
    id: &Identity,
    mut c: Channel,
    window: &crate::capture::Window,
) -> Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
    // Complete IK, but deliberately never consume UDP. Only the TCP heartbeat
    // survives. The host must switch after its delivery deadline.
    let _unused = id.video_socket(&mut c, true)?.context("нет UDP")?;
    let start = Instant::now();
    c.read_timeout(3)?;
    let mut resized = false;
    let mut lost = None;
    let mut pulse = Instant::now() - Duration::from_secs(1);
    loop {
        ensure!(
            start.elapsed() < Duration::from_secs(8),
            "Нет восстановления"
        );
        if pulse.elapsed() >= Duration::from_millis(80) {
            c.put(&Control::Input(micros(), vec![Input::Heartbeat]))?;
            pulse = Instant::now();
        }
        match c.get::<Message>(4096)? {
            Message::Ping(t) => c.put(&Control::Ack(0, t))?,
            Message::Frame(f) => {
                valid(&f)?;
                let mut data = Vec::new();
                while data.len() < f.len {
                    let chunk = c.recv()?;
                    ensure!(!chunk.is_empty());
                    data.extend(chunk);
                }
                ensure!(f.nvenc && f.wgc && data.len() == f.len);
                let idr = data
                    .windows(4)
                    .any(|p| p[..3] == [0, 0, 1] && p[3] & 31 == 5);
                if !resized {
                    ensure!(idr && f.w == 1920);
                    println!(
                        "UDP timeout → TCP IDR #{} at {:?}",
                        f.number,
                        start.elapsed()
                    );
                    unsafe {
                        ensure!(PostMessageW(window.target()?, WM_APP, 801, 0) != 0);
                    }
                    resized = true;
                } else if f.w == 801 && lost.is_none() {
                    ensure!(idr && f.h == 449);
                    println!("801 × 449 IDR #{}", f.number);
                    c.put(&Control::Lost(f.number))?;
                    lost = Some(f.number);
                } else if let Some(n) = lost
                    && idr
                {
                    ensure!(f.number > n);
                    println!("Lost #{n} → IDR #{}", f.number);
                    c.shutdown();
                    return Ok(());
                }
            }
            _ => bail!("unexpected message"),
        }
    }
}
