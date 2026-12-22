use crate::{
    metrics::{self, Process, Stats},
    wire::{BLOCK, Channel},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum Request {
    Pair,
    PlusPair,
    Unified,
    Inbox(String, u64),
    #[serde(rename = "EasyPair5")]
    EasyPair(String, u16),
    Windows,
    Control(crate::capture::Window, crate::capture::Options),
    VideoTools,
    Batch(crate::pool::Plan),
    Monitor,
    List(String),
    Read(String),
    Write(String, u64),
    Delete(String),
    MakeDir(String),
    Programs,
    Console(String, Vec<String>),
    Processes,
    Run(String, Vec<String>),
    Stop(Process),
    Compute(Job, u64),
    // Хранилище по содержимому (cas.rs, cas_net.rs). Только в конец enum.
    CasPublish(String),
    CasHave(Vec<String>),
    CasGet(String),
    CasPut(String, u64),
    CasFetch(crate::node::Peer, Vec<String>),
    CasAssemble(crate::cas::Manifest, String),
    // Stage 7: BlackFox Link integration RPCs (strictly appended to the end of enum Request; no paths/URLs).
    LinkState,
    LinkStartAgent(LinkAgentMode, u16),
    LinkDeploy(LinkDeploySpec),
    LinkActivity(LinkActivityNotice),
    // Этап 3: видео и весь стол.
    Monitors,
    Stream(crate::video::Target, crate::capture::Options, bool),
    // Этап 5: протокол агента (строго в конец enum).
    AgentShell {
        shell: String,
        command: String,
        cwd: Option<String>,
        timeout_sec: u32,
    },
    AgentWriteFile {
        path: String,
        content: Vec<u8>,
        overwrite: bool,
        backup_id: Option<String>,
    },
    AgentEditFile {
        path: String,
        old_text: String,
        new_text: String,
        replace_all: bool,
        backup_id: Option<String>,
    },
    AgentSearch {
        path: String,
        pattern: String,
        name_glob: Option<String>,
        max_results: u32,
    },
    AgentRollback {
        backup_id: String,
    },
    AgentActivity {
        active: bool,
        label: String,
        ttl_sec: u32,
    },
    // Этап 4. Старые варианты сохраняют порядок.
    DesktopRoots,
    Icons(Vec<String>),
    Inspect(String),
    Rename(String, String),
    Recycle(String),
    Shortcut(String, String),
    OpenFile(String),
    Restore(String),
    // Копирование: одно согласие владельца на задание и обмен блоками пачками.
    // Старый узел отвечает на них ошибкой версии. Только в конец enum.
    CopyBegin(crate::approval::CopyPlan),
    CopyEnd(String),
    ApprovalPending,
    CasGetBatch(Vec<String>),
    CasPutBatch(Vec<(String, u64)>),
    // Кластер (cluster.rs): замер каналов и задания внешних программ.
    Cluster(crate::cluster::Ask),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LinkAgentMode {
    #[default]
    Agent,
    BfmoeWorker,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkDeploySpec {
    pub action: String,
    pub channel: String,
    #[serde(default)]
    pub target_version: Option<String>,
    #[serde(default)]
    pub start_agent_after: bool,
    #[serde(default)]
    pub source_port: u16,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkActivityNotice {
    pub active: bool,
    pub engine: String,
    pub model_label: String,
    pub layers: String,
    pub ttl_sec: u32,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkRemoteState {
    pub allow_link: bool,
    pub is_admin: bool,
    pub onepc_version: String,
    pub update_v2_capable: bool,
    pub installed: bool,
    pub install_kind: Option<String>,
    pub link_version: Option<String>,
    pub agent_running: bool,
    pub agent_port: Option<u16>,
    pub rpc_running: bool,
    pub rpc_port: Option<u16>,
    pub bfmoe_worker_running: bool,
    pub bfmoe_worker_port: Option<u16>,
}
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Sha256,
    Sha512,
    Stress,
    External,
}
#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Ok(String),
    Stats(Stats),
    Entries(Vec<(String, bool)>),
    Processes(Vec<Process>),
    Size(u64),
    Programs(Vec<(String, String)>),
    Output(String),
    Windows(Vec<crate::capture::Window>),
    Alive,
    Ready,
    Error(String),
    // Только в конец enum.
    Manifest(crate::cas::Manifest),
    Missing(Vec<String>),
    LinkInfo(LinkRemoteState),
    Monitors(Vec<crate::video::desktop::Monitor>),
    // Этап 5: ответы агента (строго в конец enum).
    AgentShellResult {
        exit_code: i32,
        stdout: String,
        stderr: String,
        timed_out: bool,
        stopped: bool,
    },
    AgentFileEdited {
        path: String,
        diff: String,
        backup: String,
    },
    AgentSearchHits(Vec<String>),
    Icons(Vec<String>),
    FileInfo(u64, u64, bool, Option<(String, bool)>),
    CopyReady(crate::approval::CopyGrant),
    Cluster(crate::cluster::Answer),
}
pub fn checked(input: &str) -> Result<PathBuf> {
    let bytes = input.as_bytes();
    ensure!(
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == b":\\",
        "Нужен локальный путь с буквой диска"
    );
    let root = [bytes[0] as u16, 58, 92, 0];
    ensure!(
        matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 5 | 6),
        "Только локальные тома"
    );
    let mut p = PathBuf::from(&input[..3]);
    for part in input[3..].split('\\').filter(|s| !s.is_empty()) {
        ensure!(
            !part.ends_with(['.', ' ']) && !part.contains([':', '/', '\0']),
            "Недопустимый компонент пути"
        );
        let device = part
            .split('.')
            .next()
            .unwrap()
            .trim_end()
            .to_ascii_uppercase();
        ensure!(
            !matches!(
                device.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ) && !["COM", "LPT"]
                .iter()
                .any(
                    |prefix| device.strip_prefix(prefix).is_some_and(|suffix| suffix
                        .chars()
                        .count()
                        == 1
                        && suffix.chars().all(char::is_numeric))
                ),
            "Зарезервированное имя Windows"
        );
        p.push(part);
        match p.symlink_metadata() {
            Ok(meta) => ensure!(
                meta.file_attributes() & 0x400 == 0,
                "Переход через reparse point запрещён"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(p)
}
pub fn list(path: &str) -> Result<Reply> {
    let mut entries = vec![];
    if path.is_empty() {
        let mask = unsafe { GetLogicalDrives() };
        for i in 0..26 {
            if mask & (1 << i) != 0 {
                let drive = format!("{}:\\", (b'A' + i) as char);
                if checked(&drive).is_ok() {
                    entries.push((drive, true));
                }
            }
        }
    } else {
        for e in fs::read_dir(checked(path)?)? {
            let e = e?;
            if let Some(s) = e.path().to_str() {
                entries.push((s.into(), e.file_type()?.is_dir()));
            }
            ensure!(entries.len() <= 100000, "Слишком много записей");
        }
        entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    }
    Ok(Reply::Entries(entries))
}
/// Отказ, который прислал другой ПК. Всё прочее при обмене с ним — обрыв связи.
#[derive(Debug)]
pub struct Refused(pub String);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refused {}

pub fn send_file(
    c: &mut Channel,
    f: &mut File,
    mut left: u64,
    check: impl Fn() -> Result<()>,
    progress: impl Fn(u64, u64),
) -> Result<()> {
    let total = left;
    let mut buf = vec![0; BLOCK];
    let mut sent = 0u32;
    while left > 0 {
        check()?;
        // Принимающая сторона молчит до конца файла. Если она ответила раньше, это отказ
        // (нет места, доступ отозван): сообщаем причину, а не обрыв соединения.
        if sent.is_multiple_of(16) && c.peer_disconnected() {
            match c.get(1 << 20)? {
                Reply::Error(e) => return Err(Refused(e).into()),
                _ => anyhow::bail!("Передача прервана другой стороной"),
            }
        }
        sent += 1;
        let n = left.min(BLOCK as u64) as usize;
        f.read_exact(&mut buf[..n])?;
        c.send(&buf[..n])?;
        left -= n as u64;
        progress(total - left, total);
    }
    // A distinct authenticated terminator prevents an error response from
    // being persisted as the last short data block on a failed transfer.
    c.send(&[])
}
pub fn receive(
    c: &mut Channel,
    mut left: u64,
    mut consume: impl FnMut(&[u8]) -> Result<()>,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    while left > 0 {
        let b = c.recv()?;
        check()?;
        ensure!(!b.is_empty() && b.len() as u64 <= left);
        consume(&b)?;
        left -= b.len() as u64;
    }
    ensure!(c.recv()?.is_empty(), "Передача не завершена");
    check()
}
pub fn save(
    c: &mut Channel,
    path: &str,
    size: u64,
    check: impl Fn() -> Result<()>,
    progress: impl Fn(u64, u64),
) -> Result<()> {
    let p = checked(path)?;
    ensure!(!p.try_exists()?, "Файл уже существует");
    let mut tmp =
        tempfile::NamedTempFile::new_in(p.parent().context(crate::i18n::tr("Нет папки"))?)?;
    let mut done = 0;
    receive(
        c,
        size,
        |b| {
            tmp.write_all(b)?;
            done += b.len() as u64;
            progress(done, size);
            Ok(())
        },
        &check,
    )?;
    check()?;
    tmp.persist_noclobber(p)?;
    Ok(())
}

pub fn compute(
    job: Job,
    mut source: impl FnMut(&mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()>,
) -> Result<String> {
    ensure!(job != Job::External);
    let mut a = Sha256::new();
    let mut b = Sha512::new();
    source(&mut |data| {
        if job == Job::Sha512 {
            b.update(data)
        } else {
            a.update(data)
        }
        Ok(())
    })?;
    if job == Job::Sha512 {
        return Ok(format!("{:x}", b.finalize()));
    }
    let mut value = a.finalize();
    if job == Job::Stress {
        for _ in 0..100000 {
            value = Sha256::digest(value);
        }
    }
    Ok(format!("{value:x}"))
}
pub fn execute(c: &mut Channel, r: Request, check: impl Fn() -> Result<()>) -> Result<Reply> {
    check()?;
    match r {
        Request::List(path) => list(&path),
        Request::Read(path) => {
            let mut f = File::open(checked(&path)?)?;
            let size = f.metadata()?.len();
            c.put(&Reply::Size(size))?;
            c.bulk()?;
            send_file(c, &mut f, size, check, |_, _| {})?;
            Ok(Reply::Ok(crate::i18n::trs(format!("{size} байт"))))
        }
        Request::Write(path, size) => {
            ensure!(!checked(&path)?.try_exists()?, "Файл уже существует");
            c.put(&Reply::Ready)?;
            c.bulk()?;
            save(c, &path, size, check, |_, _| {})?;
            Ok(Reply::Ok(crate::i18n::trs(format!("{size} байт"))))
        }
        Request::Compute(job, size) => {
            c.put(&Reply::Ready)?;
            let hash = compute(job, |consume| receive(c, size, consume, &check))?;
            Ok(Reply::Ok(hash))
        }
        other => standalone(other, check),
    }
}
pub fn standalone(r: Request, check: impl Fn() -> Result<()>) -> Result<Reply> {
    check()?;
    match r {
        Request::List(path) => list(&path),
        Request::Programs => {
            let programs = crate::programs::scan()?;
            check()?;
            Ok(Reply::Programs(programs))
        }
        Request::Console(path, args) => crate::programs::console(path, args, check),
        Request::MakeDir(path) => {
            fs::create_dir(checked(&path)?)?;
            Ok(Reply::Ok(crate::i18n::tr("Папка создана").into()))
        }
        Request::Delete(path) => {
            let p = checked(&path)?;
            ensure!(p.parent().is_some());
            if p.is_dir() {
                fs::remove_dir(p)?
            } else {
                fs::remove_file(p)?
            }
            Ok(Reply::Ok(crate::i18n::tr("Удалено").into()))
        }
        Request::Processes => Ok(Reply::Processes(metrics::processes()?)),
        Request::Run(path, args) => {
            let p = checked(&path)?;
            ensure!(
                p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) && p.is_file(),
                "Укажите полный путь к EXE"
            );
            let mut child = Command::new(p).args(args).spawn()?;
            let pid = child.id();
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(Reply::Ok(format!("PID {pid}")))
        }
        Request::Stop((pid, start, name)) => {
            ensure!(pid > 4 && pid != std::process::id() && start > 0);
            use std::os::windows::io::{FromRawHandle, OwnedHandle};
            use windows_sys::Win32::System::Threading::*;
            let handle = unsafe {
                OpenProcess(
                    PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                )
            };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let _owned = unsafe { OwnedHandle::from_raw_handle(handle) };
            let mut critical = 1;
            ensure!(
                unsafe { IsProcessCritical(handle, &mut critical) } != 0 && critical == 0,
                "Защищённый процесс"
            );
            let mut s = sysinfo::System::new()?;
            let id = sysinfo::Pid::from_u32(pid);
            s.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[id]), true);
            let p = s.process(id).context(crate::i18n::tr("Процесс завершён"))?;
            ensure!(
                p.start_time() == start && p.name().to_string_lossy() == name,
                "PID изменился"
            );
            ensure!(
                unsafe { TerminateProcess(handle, 1) } != 0,
                "Не удалось завершить процесс"
            );
            Ok(Reply::Ok(crate::i18n::trs(format!("Завершён PID {pid}"))))
        }
        other => crate::desktop::shell::execute(other, check),
    }
}
pub fn local(job: Job, path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    compute(job, |consume| {
        let mut buf = vec![0; BLOCK];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            consume(&buf[..n])?;
        }
    })
}
