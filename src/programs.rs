use crate::actions::{Reply, checked};
use anyhow::{Result, bail, ensure};
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{System::Com::*, UI::Shell::*},
    core::{HSTRING, Interface},
};

pub(crate) fn shortcut(path: &Path) -> windows::core::Result<Option<String>> {
    // Read only. Never call Resolve, invoke the shell or follow network targets.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let file: IPersistFile = link.cast()?;
        file.Load(&HSTRING::from(path.as_os_str()), STGM_READ)?;
        let mut buf = vec![0u16; 32768];
        link.GetArguments(&mut buf)?;
        if buf[0] != 0 {
            return Ok(None);
        }
        link.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(String::from_utf16(&buf[..end]).ok())
    }
}

pub fn scan() -> Result<Vec<(String, String)>> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let _apt = Apartment;
    let mut out = Vec::new();
    let mut stack = vec![];
    for (var, sub, depth, links) in [
        ("ProgramFiles", "", 3, false),
        ("ProgramFiles(x86)", "", 3, false),
        ("LOCALAPPDATA", "Programs", 3, false),
        ("SystemRoot", "System32", 0, false),
        (
            "ProgramData",
            r"Microsoft\Windows\Start Menu\Programs",
            8,
            true,
        ),
        ("APPDATA", r"Microsoft\Windows\Start Menu\Programs", 8, true),
    ] {
        if let Some(root) = std::env::var_os(var) {
            stack.push((Path::new(&root).join(sub), depth, links));
        }
    }
    let mut budget = 80000;
    while let Some((dir, depth, links)) = stack.pop() {
        if checked(&dir.to_string_lossy()).is_err() {
            continue;
        }
        let Ok(entries) = dir.read_dir() else {
            continue;
        };
        for entry in entries.flatten() {
            if budget == 0 || out.len() >= 10000 {
                return Ok(out);
            }
            budget -= 1;
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && depth > 0 {
                stack.push((path, depth - 1, links));
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let ext = path.extension().unwrap_or_default();
            let target = if links && ext.eq_ignore_ascii_case("lnk") {
                if checked(&path.to_string_lossy()).is_err() {
                    continue;
                }
                let Ok(Some(s)) = shortcut(&path) else {
                    continue;
                };
                s
            } else if ext.eq_ignore_ascii_case("exe") {
                path.display().to_string()
            } else {
                continue;
            };
            if target.to_ascii_lowercase().ends_with(".exe")
                && checked(&target).is_ok_and(|p| p.is_file())
            {
                out.push((
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    target,
                ));
            }
        }
    }
    Ok(out)
}

fn drain(mut stream: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut data = vec![];
        let mut block = [0; 8192];
        let mut truncated = false;
        while let Ok(n) = stream.read(&mut block) {
            if n == 0 {
                break;
            }
            let keep = n.min(65536 - data.len());
            data.extend_from_slice(&block[..keep]);
            truncated |= keep < n;
        }
        let mut text = String::from_utf8(data).unwrap_or_else(|err| {
            use windows_sys::Win32::Globalization::{CP_OEMCP, MultiByteToWideChar};
            let bytes = err.into_bytes();
            let mut wide = vec![0; bytes.len()];
            let n = unsafe {
                MultiByteToWideChar(
                    CP_OEMCP,
                    0,
                    bytes.as_ptr(),
                    bytes.len() as i32,
                    wide.as_mut_ptr(),
                    wide.len() as i32,
                )
            };
            String::from_utf16_lossy(&wide[..n as usize])
        });
        if truncated {
            text.push_str(crate::i18n::tr("\n[вывод сокращён]"))
        }
        let _ = tx.send(text);
    });
    rx
}

pub fn console(path: String, args: Vec<String>, check: impl Fn() -> Result<()>) -> Result<Reply> {
    let exe = checked(&path)?;
    ensure!(
        exe.is_file()
            && exe
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("exe")),
        "Нужен EXE"
    );
    check()?;
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            let read = |rx: mpsc::Receiver<String>| {
                rx.recv_timeout(Duration::from_secs(1))
                    .unwrap_or_else(|_| crate::i18n::tr("[канал не закрыт]").into())
            };
            let output = crate::i18n::trs(format!(
                "Код завершения {} \nstdout\n{}\nstderr\n{}",
                status.code().unwrap_or(-1),
                read(stdout),
                read(stderr)
            ));
            check()?;
            return Ok(Reply::Output(output));
        }
        if start.elapsed() >= Duration::from_secs(60) || check().is_err() {
            child.kill()?;
            child.wait()?;
            bail!("Истекло 60 с или доступ отозван")
        }
        thread::sleep(Duration::from_millis(40));
    }
}
