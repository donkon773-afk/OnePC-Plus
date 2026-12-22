//! Служба «OnePC Plus Node» (LocalSystem) — этап 2 v2.
//!
//! Устройство:
//! - `--install-service` (только администратор; кнопка в GUI запускает его через один запрос UAC)
//!   копирует EXE в `%ProgramFiles%\OnePC Plus\`, где писать может только администратор, регистрирует
//!   службу с автозапуском и запускает её. `--uninstall-service` останавливает и удаляет службу.
//! - Служба держит брокер прав — именованный канал `\\.\pipe\OnePCPlusBroker` (только локальные
//!   клиенты, DACL: SYSTEM и интерактивные пользователи). Клиент принимается, только если его EXE —
//!   копия службы или подписан ключом владельца (`.exe.sig`). Брокер запускает программу в сеансе
//!   пользователя с повышенным (связанным) токеном или выполняет команду с правами системы.
//! - Узел к брокеру не обращается: ручной запуск программы с другого ПК подтверждает владелец
//!   (см. `node.rs`). Это не обход UAC: права выдал администратор при установке службы.
//! - При входе пользователя служба запускает OnePC в его сеансе, если это включено при установке.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{Read, Write},
    os::windows::{ffi::OsStrExt, io::FromRawHandle},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_LINKED_TOKEN,
        TokenElevationType, TokenElevationTypeLimited, TokenLinkedToken,
    },
    Storage::FileSystem::{FlushFileBuffers, PIPE_ACCESS_DUPLEX},
    System::{
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
            PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
            PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
        },
        RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken},
        Services::*,
        Threading::{
            CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
            GetExitCodeProcess, OpenProcess, PROCESS_INFORMATION,
            PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, STARTUPINFOW,
            WaitForSingleObject,
        },
    },
    UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
};

pub const NAME: &str = "OnePCPlusNode";
pub const DISPLAY: &str = "OnePC Plus Node";
pub const PIPE: &str = r"\\.\pipe\OnePCPlusBroker";
const SDDL: &str = "D:P(A;;GA;;;SY)(A;;GRGW;;;IU)";
const MAX_MESSAGE: u32 = 4 * 1024 * 1024;
const RUN_TIMEOUT: Duration = Duration::from_secs(60);

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

#[derive(Debug, Serialize, Deserialize)]
pub enum BrokerRequest {
    Ping,
    /// Запуск программы в сеансе вызывающего пользователя с повышенными правами, без окна UAC.
    RunElevated {
        exe: String,
        args: Vec<String>,
    },
    /// Команда с правами системы, вывод и код возврата (до 60 с, вывод до 1 МиБ на поток).
    RunSystem {
        exe: String,
        args: Vec<String>,
    },
}
#[derive(Debug, Serialize, Deserialize)]
pub enum BrokerReply {
    Pong(String),
    Started(u32),
    Output {
        code: i32,
        stdout: String,
        stderr: String,
    },
    Error(String),
}

// ---------- кадры канала ----------
fn send<T: Serialize>(w: &mut impl Write, v: &T) -> Result<()> {
    let data = serde_json::to_vec(v)?;
    ensure!(
        data.len() as u32 <= MAX_MESSAGE,
        "Сообщение брокера слишком большое"
    );
    w.write_all(&(data.len() as u32).to_le_bytes())?;
    w.write_all(&data)?;
    w.flush()?;
    Ok(())
}
fn recv<T: for<'a> Deserialize<'a>>(r: &mut impl Read) -> Result<T> {
    let mut len = [0; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len);
    ensure!(len <= MAX_MESSAGE, "Сообщение брокера слишком большое");
    let mut data = vec![0; len as usize];
    r.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}

// ---------- клиент (узел OnePC) ----------
/// Вызов брокера службы. Ошибка — служба не установлена, не запущена или отказала.
pub fn call(req: &BrokerRequest) -> Result<BrokerReply> {
    call_at(PIPE, req)
}
fn call_at(pipe: &str, req: &BrokerRequest) -> Result<BrokerReply> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut file = loop {
        match fs::OpenOptions::new().read(true).write(true).open(pipe) {
            Ok(f) => break f,
            // 231 — все экземпляры заняты; 2 — сервер между соединениями ещё не создал новый.
            Err(e) if e.raw_os_error() == Some(231) && Instant::now() < deadline => unsafe {
                WaitNamedPipeW(wide(pipe).as_ptr(), 500);
            },
            Err(e) if e.raw_os_error() == Some(2) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50))
            }
            Err(e) => return Err(e).context(crate::i18n::tr("Служба OnePC Plus Node недоступна")),
        }
    };
    send(&mut file, req)?;
    match recv(&mut file)? {
        BrokerReply::Error(e) => bail!("{e}"),
        r => Ok(r),
    }
}
/// Служба установлена и отвечает.
pub fn available() -> bool {
    matches!(call(&BrokerRequest::Ping), Ok(BrokerReply::Pong(_)))
}

// ---------- сервер (внутри службы) ----------
struct PipeSecurity(PSECURITY_DESCRIPTOR);
impl Drop for PipeSecurity {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0 as _) };
    }
}
fn security() -> Result<PipeSecurity> {
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(SDDL).as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    ensure!(ok != 0, "SDDL канала: {}", std::io::Error::last_os_error());
    Ok(PipeSecurity(sd))
}

/// Кто может звать брокер: проверка EXE клиента.
pub type Verify = dyn Fn(&Path) -> Result<()> + Send + Sync;

/// Цикл брокера; `stop` завершает его после текущего соединения.
fn serve_pipe(pipe: &str, stop: &AtomicBool, verify: &Verify) -> Result<()> {
    let sd = security()?;
    let name = wide(pipe);
    while !stop.load(Ordering::Acquire) {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: 0,
        };
        let h = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                &sa,
            )
        };
        ensure!(
            h != INVALID_HANDLE_VALUE,
            "Канал брокера: {}",
            std::io::Error::last_os_error()
        );
        let connected = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } != 0
            || unsafe { GetLastError() } == 535; // ERROR_PIPE_CONNECTED
        if !connected {
            unsafe { CloseHandle(h) };
            continue;
        }
        let mut pid = 0;
        unsafe { GetNamedPipeClientProcessId(h, &mut pid) };
        let mut file = unsafe { File::from_raw_handle(h as _) };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let reply = (|| -> Result<BrokerReply> {
            let image = image_of(pid)?;
            verify(&image).context(crate::i18n::tr(
                "Клиент брокера не является доверенным OnePC Plus",
            ))?;
            let req: BrokerRequest = recv(&mut file)?;
            handle(pid, req)
        })()
        .unwrap_or_else(|e| BrokerReply::Error(format!("{e:#}")));
        let _ = send(&mut file, &reply);
        // Дождаться, пока клиент прочитает ответ: Disconnect выбрасывает непрочитанное.
        unsafe { FlushFileBuffers(h) };
        unsafe { DisconnectNamedPipe(h) };
        // file закрывает дескриптор
    }
    Ok(())
}

fn image_of(pid: u32) -> Result<PathBuf> {
    ensure!(pid != 0, "Неизвестный клиент канала");
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    ensure!(!h.is_null(), "Процесс клиента недоступен");
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(h) };
    ensure!(ok != 0, "Путь EXE клиента недоступен");
    Ok(PathBuf::from(String::from_utf16_lossy(
        &buf[..len as usize],
    )))
}

/// Клиент — сама копия службы или EXE с действительной подписью владельца.
fn trusted(image: &Path) -> Result<()> {
    let own = std::env::current_exe()?;
    let same = |a: &Path, b: &Path| {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    };
    if same(image, &own) {
        return Ok(());
    }
    let sig = image.with_extension("exe.sig");
    let manifest: crate::release::Manifest =
        serde_json::from_slice(&fs::read(&sig).context(crate::i18n::tr("Нет подписи .exe.sig"))?)?;
    manifest.verify(crate::release::PUBLIC)?;
    manifest.check(&fs::read(image)?)?;
    Ok(())
}

fn exe_path(exe: &str) -> Result<PathBuf> {
    let p = crate::actions::checked(exe)?;
    ensure!(
        p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")),
        "Укажите полный путь к EXE"
    );
    Ok(p)
}

fn handle(pid: u32, req: BrokerRequest) -> Result<BrokerReply> {
    Ok(match req {
        BrokerRequest::Ping => BrokerReply::Pong(crate::release::VERSION.into()),
        BrokerRequest::RunElevated { exe, args } => {
            let exe = exe_path(&exe)?;
            let mut session = 0;
            ensure!(
                unsafe { ProcessIdToSessionId(pid, &mut session) } != 0,
                "Сеанс клиента не определён"
            );
            BrokerReply::Started(run_in_session(session, &exe, &args)?)
        }
        BrokerRequest::RunSystem { exe, args } => {
            let exe = exe_path(&exe)?;
            let (code, stdout, stderr) = run_captured(&exe, &args, RUN_TIMEOUT)?;
            BrokerReply::Output {
                code,
                stdout,
                stderr,
            }
        }
    })
}

/// Команда с выводом и пределом времени (в службе — с правами системы).
pub fn run_captured(exe: &Path, args: &[String], limit: Duration) -> Result<(i32, String, String)> {
    use std::os::windows::process::CommandExt;
    let mut child = Command::new(exe)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()?;
    let read = |mut r: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.by_ref().take(1 << 20).read_to_end(&mut buf);
            let _ = std::io::copy(&mut r, &mut std::io::sink());
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = read(Box::new(child.stdout.take().context("stdout")?));
    let err = read(Box::new(child.stderr.take().context("stderr")?));
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Время выполнения истекло ({} с)", limit.as_secs());
        }
        thread::sleep(Duration::from_millis(30));
    };
    Ok((
        status.code().unwrap_or(-1),
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    ))
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Запуск в сеансе пользователя: связанный токен администратора, если он есть.
fn run_in_session(session: u32, exe: &Path, args: &[String]) -> Result<u32> {
    let mut user: HANDLE = std::ptr::null_mut();
    ensure!(
        unsafe { WTSQueryUserToken(session, &mut user) } != 0,
        "Токен сеанса недоступен (служба должна работать как LocalSystem): {}",
        std::io::Error::last_os_error()
    );
    let user = Handle(user);
    let mut token = Handle(std::ptr::null_mut());
    let mut kind = 0i32;
    let mut len = 0;
    let limited = unsafe {
        GetTokenInformation(
            user.0,
            TokenElevationType,
            &mut kind as *mut _ as _,
            4,
            &mut len,
        )
    } != 0
        && kind == TokenElevationTypeLimited;
    if limited {
        let mut linked = TOKEN_LINKED_TOKEN {
            LinkedToken: std::ptr::null_mut(),
        };
        let size = std::mem::size_of::<TOKEN_LINKED_TOKEN>() as u32;
        if unsafe {
            GetTokenInformation(
                user.0,
                TokenLinkedToken,
                &mut linked as *mut _ as _,
                size,
                &mut len,
            )
        } != 0
        {
            token = Handle(linked.LinkedToken);
        }
    }
    let use_token = if token.0.is_null() { user.0 } else { token.0 };
    let mut env = std::ptr::null_mut();
    let has_env = unsafe { CreateEnvironmentBlock(&mut env, use_token, 0) } != 0;
    let mut cmd = wide(command_line(exe, args));
    let mut desktop = wide("winsta0\\default");
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop.as_mut_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let cwd = exe.parent().map(wide);
    let ok = unsafe {
        CreateProcessAsUserW(
            use_token,
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_CONSOLE,
            if has_env { env } else { std::ptr::null_mut() },
            cwd.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            &si,
            &mut pi,
        )
    };
    let err = std::io::Error::last_os_error();
    if has_env {
        unsafe { DestroyEnvironmentBlock(env) };
    }
    ensure!(ok != 0, "Запуск в сеансе пользователя: {err}");
    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(pi.dwProcessId)
}

/// Командная строка по правилам CommandLineToArgvW.
pub fn command_line(exe: &Path, args: &[String]) -> String {
    let quote = |s: &str| {
        if !s.is_empty() && !s.contains([' ', '\t', '"']) {
            return s.to_string();
        }
        let mut out = String::from("\"");
        let mut slashes = 0;
        for ch in s.chars() {
            match ch {
                '\\' => slashes += 1,
                '"' => {
                    out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                    out.push('"');
                    slashes = 0;
                }
                c => {
                    out.extend(std::iter::repeat_n('\\', slashes));
                    out.push(c);
                    slashes = 0;
                }
            }
        }
        out.extend(std::iter::repeat_n('\\', slashes * 2));
        out.push('"');
        out
    };
    let mut line = quote(&exe.display().to_string());
    for a in args {
        line.push(' ');
        line.push_str(&quote(a));
    }
    line
}

// ---------- SCM ----------
struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseServiceHandle(self.0) };
        }
    }
}
fn manager(access: u32) -> Result<Sc> {
    let h = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
    ensure!(
        !h.is_null(),
        "Диспетчер служб: {}",
        std::io::Error::last_os_error()
    );
    Ok(Sc(h))
}
fn open(access: u32) -> Option<Sc> {
    let m = manager(SC_MANAGER_CONNECT).ok()?;
    let h = unsafe { OpenServiceW(m.0, wide(NAME).as_ptr(), access) };
    (!h.is_null()).then_some(Sc(h))
}
/// Служба зарегистрирована.
pub fn installed() -> bool {
    open(SERVICE_QUERY_STATUS).is_some()
}

pub fn install_dir() -> Result<PathBuf> {
    let base = std::env::var_os("ProgramFiles").context(crate::i18n::tr("Нет %ProgramFiles%"))?;
    Ok(PathBuf::from(base).join("OnePC Plus"))
}

fn wait_state(s: &Sc, want: u32, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { QueryServiceStatus(s.0, &mut st) } == 0 {
            return false;
        }
        if st.dwCurrentState == want {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn install(autostart_ui: bool) -> Result<()> {
    ensure!(crate::node::admin(), "Нужны права администратора");
    // Сначала убрать старую службу, чтобы заменить EXE.
    if installed() {
        uninstall(false)?;
    }
    let dir = install_dir()?;
    fs::create_dir_all(&dir)?;
    let src = std::env::current_exe()?;
    let dst = dir.join("onepc-plus.exe");
    fs::copy(&src, &dst).context(crate::i18n::tr("Копирование EXE в Program Files"))?;
    let sig = src.with_extension("exe.sig");
    if sig.is_file() {
        fs::copy(&sig, dst.with_extension("exe.sig"))?;
    }
    if autostart_ui {
        fs::write(dir.join("autostart-ui"), b"1")?;
    } else {
        let _ = fs::remove_file(dir.join("autostart-ui"));
    }
    let m = manager(SC_MANAGER_CREATE_SERVICE)?;
    let bin = wide(format!("\"{}\" --service", dst.display()));
    let h = unsafe {
        CreateServiceW(
            m.0,
            wide(NAME).as_ptr(),
            wide(DISPLAY).as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            bin.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(), // LocalSystem
            std::ptr::null(),
        )
    };
    ensure!(
        !h.is_null(),
        "Создание службы: {}",
        std::io::Error::last_os_error()
    );
    let s = Sc(h);
    let mut text = wide(crate::i18n::tr(
        "OnePC Plus: открывает программу при входе в Windows. Удаление: onepc-plus.exe --uninstall-service",
    ));
    let desc = SERVICE_DESCRIPTIONW {
        lpDescription: text.as_mut_ptr(),
    };
    unsafe { ChangeServiceConfig2W(s.0, SERVICE_CONFIG_DESCRIPTION, &desc as *const _ as _) };
    ensure!(
        unsafe { StartServiceW(s.0, 0, std::ptr::null()) } != 0,
        "Запуск службы: {}",
        std::io::Error::last_os_error()
    );
    ensure!(
        wait_state(&s, SERVICE_RUNNING, Duration::from_secs(15)),
        "Служба не перешла в рабочее состояние"
    );
    // Без ярлыка программу в Program Files не найти. Ошибка ярлыка установку не отменяет.
    let links = crate::desktop::shell::program_link_dirs();
    if let Err(e) = crate::desktop::shell::put_program_links(&links, &dst) {
        eprintln!("OnePC Plus: ярлык: {e:#}");
    }
    Ok(())
}

fn uninstall(remove_files: bool) -> Result<()> {
    ensure!(crate::node::admin(), "Нужны права администратора");
    if let Some(s) = open(
        SERVICE_STOP | SERVICE_QUERY_STATUS | 0x0001_0000, /* DELETE */
    ) {
        let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        unsafe { ControlService(s.0, SERVICE_CONTROL_STOP, &mut st) };
        wait_state(&s, SERVICE_STOPPED, Duration::from_secs(15));
        ensure!(
            unsafe { DeleteService(s.0) } != 0 || unsafe { GetLastError() } == 1072,
            "Удаление службы: {}",
            std::io::Error::last_os_error()
        );
    }
    if remove_files && let Ok(dir) = install_dir() {
        for f in ["onepc-plus.exe", "onepc-plus.exe.sig", "autostart-ui"] {
            let _ = fs::remove_file(dir.join(f));
        }
        let exe = dir.join("onepc-plus.exe");
        let links = crate::desktop::shell::program_link_dirs();
        let _ = crate::desktop::shell::remove_program_links(&links, &exe);
        // Копии прежних сборок, оставшиеся после обновлений.
        for old in crate::restart::old_names(&exe).chain([exe.with_extension("exe.sig.old")]) {
            let _ = fs::remove_file(old);
        }
        let _ = fs::remove_dir(&dir);
    }
    Ok(())
}

/// Запуск этого EXE с ключом через один запрос UAC; ждёт завершения.
pub fn elevate(flag: &str) -> Result<()> {
    let exe = wide(std::env::current_exe()?);
    let verb = wide("runas");
    let params = wide(flag);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: params.as_ptr(),
        nShow: 0,
        ..unsafe { std::mem::zeroed() }
    };
    ensure!(
        unsafe { ShellExecuteExW(&mut info) } != 0,
        "Отменено в окне UAC"
    );
    let p = Handle(info.hProcess);
    unsafe { WaitForSingleObject(p.0, 120_000) };
    let mut code = 1;
    unsafe { GetExitCodeProcess(p.0, &mut code) };
    ensure!(
        code == 0,
        "Установщик завершился с кодом {code}; подробности — install-service.log в папке EXE"
    );
    Ok(())
}

/// Ключи командной строки службы. Возвращается, только если их нет.
pub fn cli() {
    let args: Vec<String> = std::env::args().collect();
    let Some(flag) = args.get(1) else { return };
    let log = |r: Result<()>| {
        let code = match &r {
            Ok(()) => 0,
            Err(_) => 1,
        };
        if let Err(e) = &r
            && let Ok(exe) = std::env::current_exe()
        {
            let _ = fs::write(exe.with_file_name("install-service.log"), format!("{e:#}"));
        }
        std::process::exit(code)
    };
    match flag.as_str() {
        "--install-service" => log(install(args.iter().any(|a| a == "--autostart-ui"))),
        "--uninstall-service" => log(uninstall(true)),
        "--service" => log(run_service()),
        _ => {}
    }
}

// ---------- тело службы ----------
static STATUS: OnceLock<usize> = OnceLock::new();
static STOP: AtomicBool = AtomicBool::new(false);

fn set_state(state: u32) {
    let Some(&h) = STATUS.get() else { return };
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 5000,
    };
    unsafe { SetServiceStatus(h as SERVICE_STATUS_HANDLE, &st) };
}

unsafe extern "system" fn control(
    code: u32,
    event: u32,
    _data: *mut core::ffi::c_void,
    _ctx: *mut core::ffi::c_void,
) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            set_state(SERVICE_STOP_PENDING);
            STOP.store(true, Ordering::Release);
            let _ = File::options().read(true).write(true).open(PIPE); // разбудить ConnectNamedPipe
        }
        SERVICE_CONTROL_SESSIONCHANGE if event == 5 => {
            // WTS_SESSION_LOGON
            thread::spawn(launch_ui);
        }
        _ => {}
    }
    0 // NO_ERROR
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
    let h = unsafe {
        RegisterServiceCtrlHandlerExW(wide(NAME).as_ptr(), Some(control), std::ptr::null())
    };
    if h.is_null() {
        return;
    }
    let _ = STATUS.set(h as usize);
    set_state(SERVICE_RUNNING);
    thread::spawn(launch_ui);
    let _ = serve_pipe(PIPE, &STOP, &|p: &Path| trusted(p));
    set_state(SERVICE_STOPPED);
}

fn run_service() -> Result<()> {
    let mut name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: std::ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    ensure!(
        unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } != 0,
        "Запуск как службы: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// Запуск OnePC в активном сеансе (с правами администратора), если владелец включил это при установке.
fn launch_ui() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if !exe.with_file_name("autostart-ui").is_file() {
        return;
    }
    thread::sleep(Duration::from_secs(3));
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == u32::MAX {
        return;
    }
    // Окно запускается с правами администратора (связанный токен сеанса, как у брокера): команды и правки
    // агента с сопряжённого ПК требуют повышенного узла (node.rs), а профиль рядом с EXE в Program Files
    // доступен на запись только администратору. Без UAC-разделения токен пользователя берётся как есть.
    if let Err(e) = run_in_session(session, &exe, &[]) {
        eprintln!("OnePC Plus: запуск окна в сеансе {session}: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn command_line_quoting() {
        let exe = Path::new(r"C:\Program Files\x.exe");
        assert_eq!(
            command_line(
                exe,
                &["a b".into(), r#"q"t"#.into(), r"end\".into(), "".into()]
            ),
            r#""C:\Program Files\x.exe" "a b" "q\"t" end\ """#
        );
    }

    #[test]
    fn broker_pipe_roundtrip_and_refusal() -> Result<()> {
        let pipe = format!(r"\\.\pipe\OnePCPlusBroker-test-{}", std::process::id());
        let stop = Arc::new(AtomicBool::new(false));
        let allow = Arc::new(AtomicBool::new(true));
        let (p, s, a) = (pipe.clone(), stop.clone(), allow.clone());
        let server = thread::spawn(move || {
            serve_pipe(&p, &s, &move |img: &Path| {
                ensure!(img.is_file(), "нет EXE");
                ensure!(a.load(Ordering::Acquire), "клиент не доверен");
                Ok(())
            })
        });
        thread::sleep(Duration::from_millis(200));
        assert!(matches!(
            call_at(&pipe, &BrokerRequest::Ping)?,
            BrokerReply::Pong(_)
        ));
        let cmd =
            std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into());
        let out = call_at(
            &pipe,
            &BrokerRequest::RunSystem {
                exe: cmd,
                args: vec!["/c".into(), "echo onepc-broker".into()],
            },
        )?;
        let BrokerReply::Output { code, stdout, .. } = out else {
            bail!("ожидался вывод")
        };
        assert_eq!(code, 0);
        assert!(stdout.contains("onepc-broker"));
        // Относительный путь и не-EXE отклоняются.
        assert!(
            call_at(
                &pipe,
                &BrokerRequest::RunSystem {
                    exe: "cmd.exe".into(),
                    args: vec![]
                }
            )
            .is_err()
        );
        // Недоверенный клиент получает отказ.
        allow.store(false, Ordering::Release);
        let e = call_at(&pipe, &BrokerRequest::Ping).unwrap_err();
        assert!(e.to_string().contains("не является доверенным"), "{e:#}");
        stop.store(true, Ordering::Release);
        let _ = File::options().read(true).write(true).open(&pipe);
        server.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn run_captured_timeout() {
        let cmd =
            std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into());
        let r = run_captured(
            Path::new(&cmd),
            &["/c".into(), "ping -n 5 127.0.0.1 >nul".into()],
            Duration::from_millis(300),
        );
        assert!(r.unwrap_err().to_string().contains("истекло"));
    }

    #[test]
    fn untrusted_image_without_signature() {
        let exe = std::env::current_dir().unwrap().join("Cargo.toml");
        assert!(trusted(&exe).is_err());
    }
}
