//! One bounded pipeline per direction. Never discard a submitted access unit.
use crate::capture::{Frame, MAX, Options};
use anyhow::{Result, bail, ensure};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    os::windows::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
pub static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub struct Pipe {
    child: Child,
    size: (usize, usize),
    tx: mpsc::SyncSender<Vec<u8>>,
    rx: mpsc::Receiver<Vec<u8>>,
    pending: VecDeque<(Frame, Instant)>,
}
impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _status = self.child.wait();
        #[cfg(test)]
        if _status.is_ok() {
            ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}
// Annex B. Include any fourth start-code byte in the next AU.
fn cut(data: &[u8], from: usize) -> Option<usize> {
    for i in from.max(4)..data.len() {
        if data[i] & 31 == 9 && data[i - 3..i] == [0, 0, 1] && i >= 7 {
            return Some(i - 3 - usize::from(data[i - 4] == 0));
        }
    }
    None
}
fn read_units(mut out: impl Read, tx: mpsc::SyncSender<Vec<u8>>) -> Result<()> {
    let mut data = Vec::new();
    let mut block = [0; 65536];
    loop {
        let n = out.read(&mut block)?;
        ensure!(n > 0);
        let mut from = data.len();
        data.extend_from_slice(&block[..n]);
        while let Some(i) = cut(&data, from) {
            let rest = data.split_off(i);
            tx.send(data)?;
            data = rest;
            from = 0;
        }
        ensure!(data.len() <= MAX);
    }
}
impl Pipe {
    pub fn new(w: usize, h: usize, encoder: Option<Options>) -> Result<Self> {
        let (pw, ph) = (w.next_multiple_of(2), h.next_multiple_of(2));
        let mut cmd = Command::new(crate::pool::binary("ffmpeg.exe")?);
        cmd.args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "pipe",
            "-threads",
            "1",
            "-filter_threads",
            "1",
        ]);
        if let Some(o) = encoder {
            cmd.args([
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-fpsprobesize",
                "0",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgra",
                "-s",
                &format!("{pw}x{ph}"),
                "-r",
                &o.fps.to_string(),
                "-i",
                "pipe:0",
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p1",
                "-tune",
                "ull",
                "-rc",
                "cbr",
                "-b:v",
                &format!("{}M", o.mbps),
                "-bf",
                "0",
                "-g",
                "999999",
                "-intra-refresh",
                "1",
                "-zerolatency",
                "1",
                "-delay",
                "0",
                "-aud",
                "1",
                "-f",
                "h264",
            ]);
        } else {
            // Keep the probed IDR. nobuffer discards it on raw h264 input.
            cmd.args([
                "-flags",
                "low_delay",
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-max_pixels",
                "8847360",
                "-f",
                "h264",
                "-i",
                "pipe:0",
                "-threads",
                "1",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgra",
            ]);
        }
        let mut child = cmd
            .args(["-flush_packets", "1", "pipe:1"])
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        #[cfg(test)]
        ACTIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut input = child.stdin.take().unwrap();
        let mut out = child.stdout.take().unwrap();
        let (tx, writer) = mpsc::sync_channel::<Vec<u8>>(1);
        let (reader, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            while let Ok(data) = writer.recv() {
                if input.write_all(&data).is_err() {
                    break;
                }
            }
        });
        thread::spawn(move || {
            if encoder.is_some() {
                let _ = read_units(out, reader);
                return;
            }
            loop {
                let mut pixels = vec![0; pw * ph * 4];
                if out.read_exact(&mut pixels).is_err() {
                    break;
                }
                if pw != w {
                    for y in 1..h {
                        pixels.copy_within(y * pw * 4..(y * pw + w) * 4, y * w * 4)
                    }
                }
                pixels.truncate(w * h * 4);
                if reader.send(pixels).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            size: (w, h),
            tx,
            rx,
            pending: Default::default(),
        })
    }
    pub fn matches(&self, f: &Frame) -> bool {
        self.size == (f.w, f.h)
    }
    pub fn ready(&self) -> bool {
        self.pending.len() < 4
    }
    pub fn push(&mut self, f: Frame, mut data: Vec<u8>, encode: bool) -> Result<()> {
        let t = Instant::now();
        if encode {
            let (w, h) = self.size;
            let pitch = w.next_multiple_of(2) * 4;
            data.resize(pitch * h.next_multiple_of(2), 0);
            if w % 2 == 1 {
                for y in (1..h).rev() {
                    data.copy_within(y * w * 4..(y + 1) * w * 4, y * pitch)
                }
            }
        }
        loop {
            match self.tx.try_send(data) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(d)) if t.elapsed() < Duration::from_secs(2) => {
                    data = d;
                    thread::sleep(Duration::from_millis(1))
                }
                _ => bail!("FFmpeg stdin"),
            }
        }
        self.pending.push_back((f, t));
        Ok(())
    }
    pub fn pop(&mut self, wait: bool) -> Result<Option<(Frame, Vec<u8>, u64)>> {
        let Some((_, start)) = self.pending.front() else {
            return Ok(None);
        };
        ensure!(start.elapsed() < Duration::from_secs(3), "Тайм-аут FFmpeg");
        match self
            .rx
            .recv_timeout(Duration::from_millis(if wait { 9 } else { 0 }))
        {
            Ok(bytes) => {
                let (f, t) = self.pending.pop_front().unwrap();
                Ok(Some((f, bytes, t.elapsed().as_micros() as u64)))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            _ => bail!("FFmpeg завершился"),
        }
    }
}
#[test]
fn aud_boundaries() {
    assert_eq!(
        cut(&[0, 0, 0, 1, 9, 16, 0, 0, 1, 5, 8, 0, 0, 0, 1, 9], 12),
        Some(11)
    );
}
