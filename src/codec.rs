//! Independent keyframes keep resize and fallback stateless. Bound the child,
//! its lifetime and the decoded output even for a broken peer.
use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub fn convert(data: Vec<u8>, w: usize, h: usize, encode: bool) -> Result<Vec<u8>> {
    let mut command = Command::new(crate::pool::binary("ffmpeg.exe")?);
    command.args([
        "-nostdin",
        "-v",
        "error",
        "-protocol_whitelist",
        "pipe",
        "-threads",
        "1",
    ]);
    if encode {
        command.args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-s",
            &format!("{w}x{h}"),
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p1",
            "-tune",
            "ull",
            "-pix_fmt",
            "yuv420p",
            "-qp",
            "20",
            "-f",
            "h264",
        ]);
    } else {
        command.args([
            "-max_pixels",
            "8847360",
            "-f",
            "h264",
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
        ]);
    }
    let mut child = command
        .arg("pipe:1")
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let limit = if encode {
        crate::capture::MAX
    } else {
        w * h * 4
    };
    let writer = thread::spawn(move || input.write_all(&data));
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        output
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "FFmpeg H.264 · {status}");
            break;
        }
        if start.elapsed() > Duration::from_millis(1800) {
            let _ = child.kill();
            child.wait()?;
            anyhow::bail!("Тайм-аут FFmpeg")
        }
        thread::sleep(Duration::from_millis(3))
    }
    writer.join().ok().context("stdin")??;
    let out = reader.join().ok().context("stdout")??;
    ensure!(!out.is_empty() && out.len() <= limit);
    Ok(out)
}
