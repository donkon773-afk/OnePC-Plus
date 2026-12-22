use crate::{
    App,
    node::Node,
    release::{Manifest, PUBLIC, VERSION, newer},
    update::Package,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

struct Restart {
    package: Package,
    profile: PathBuf,
    ip: String,
    port: u16,
    node: Weak<Node>,
}
static REQUEST: Mutex<Option<Restart>> = Mutex::new(None);
const PROFILE: &str = "ONEPC_RESTART_PROFILE";
const PORT: &str = "ONEPC_RESTART_PORT";
const IP: &str = "ONEPC_RESTART_IP";
const TOKEN: &str = "ONEPC_RESTART_TOKEN";
const RESULT: &str = "ONEPC_RESTART_RESULT";

pub fn schedule(n: &Arc<Node>, pkg: Package) {
    n.shutdown();
    *REQUEST.lock().unwrap() = Some(Restart {
        package: pkg,
        profile: n.profile.clone(),
        port: n.id.addr.port(),
        ip: n.selected_ip.map(|ip| ip.to_string()).unwrap_or_default(),
        node: Arc::downgrade(n),
    });
}

pub fn restore(app: &mut App) -> Result<()> {
    if let Ok(name) = env::var(PROFILE) {
        app.profile = name;
        app.port = env::var(PORT)?;
        let ip = env::var(IP)?;
        if !ip.is_empty() {
            let ip = ip.parse::<std::net::Ipv4Addr>()?;
            app.bind = app
                .interfaces
                .iter()
                .position(|v| v.0 == ip)
                .context(crate::i18n::tr("Нет выбранного интерфейса"))?
                + 1;
        }
    }
    Ok(())
}
pub fn ready(n: &Node) -> Result<()> {
    if let Ok(token) = env::var(TOKEN) {
        ensure!(token.len() == 32 && token.bytes().all(|c| c.is_ascii_hexdigit()));
        ensure!(env::var(RESULT)? == VERSION);
        let msg = crate::i18n::trs(format!("Обновлено до {VERSION}"));
        n.audit(&msg)?;
        n.updates.report(msg);
        fs::File::create_new(n.profile.join(format!("ready-{token}")))?;
    } else if let Ok(msg) = env::var(RESULT) {
        n.updates.report(msg);
    }
    Ok(())
}

fn staged(exe: &Path, data: &[u8]) -> Result<tempfile::TempPath> {
    let mut f = tempfile::NamedTempFile::new_in(
        exe.parent().context(crate::i18n::tr("Нет каталога EXE"))?,
    )?;
    f.write_all(data)?;
    f.as_file().sync_all()?;
    Ok(f.into_temp_path())
}

/// Имена для прежнего EXE: `.exe.old`, затем `.exe.old2` … `.exe.old9`.
pub(crate) fn old_names(exe: &Path) -> impl Iterator<Item = PathBuf> {
    (1..=9).map(move |n| match n {
        1 => exe.with_extension("exe.old"),
        n => exe.with_extension(format!("exe.old{n}")),
    })
}

/// Убирает EXE под первое имя, которое отдаёт Windows. Служба, запущенная до прошлого обновления,
/// работает из своего `.exe.old`: заменить этот файл нельзя, пока она не завершится.
fn retire(exe: &Path) -> Result<PathBuf> {
    let failed = crate::i18n::tr("Не удалось убрать прежний EXE");
    for old in old_names(exe) {
        match fs::rename(exe, &old) {
            Ok(()) => return Ok(old),
            // Имя свободно, значит, не отдаётся сам EXE.
            Err(e) if !old.try_exists().unwrap_or(true) => return Err(e).context(failed),
            // Имя занято работающим процессом: пробуем следующее.
            Err(_) => {}
        }
    }
    bail!("{failed}")
}

/// Версия EXE на диске, если подпись рядом относится именно к нему. Другое окно из этого же файла
/// могло уже обновить его, пока это работает из прежней сборки.
fn on_disk(exe: &Path, public: &str) -> Option<String> {
    let m: Manifest =
        serde_json::from_slice(&fs::read(exe.with_extension("exe.sig")).ok()?).ok()?;
    m.verify(public).ok()?;
    m.check(&fs::read(exe).ok()?).ok()?;
    Some(m.version)
}

// The previous process stays alive as watchdog until the new GUI opens the same profile.
pub(crate) fn replace(
    exe: &Path,
    pkg: &Package,
    public: &str,
    current: &str,
    start: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let m = &pkg.manifest;
    m.verify(public)?;
    ensure!(newer(&m.version, current)?, "Запрещён откат версии");
    if let Some(disk) = on_disk(exe, public) {
        ensure!(newer(&m.version, &disk)?, "Запрещён откат версии");
    }
    m.check(&pkg.data)?;
    let binary = staged(exe, &pkg.data)?;
    let signature = staged(exe, &serde_json::to_vec(m)?)?;
    let sig = exe.with_extension("exe.sig");
    let old_sig = exe.with_extension("exe.sig.old");
    let signed = sig.try_exists()?;
    if signed {
        fs::rename(&sig, &old_sig)?;
    }
    let old = match retire(exe) {
        Ok(old) => old,
        Err(e) => {
            if signed {
                fs::rename(old_sig, sig)?;
            }
            return Err(e);
        }
    };
    let result = (|| -> Result<()> {
        binary.persist_noclobber(exe)?;
        signature.persist_noclobber(&sig)?;
        m.check(&fs::read(exe)?)?;
        start()
    })();
    if let Err(e) = result {
        fs::rename(&old, exe).with_context(|| {
            crate::i18n::trs(format!("Не удалось восстановить {}", old.display()))
        })?;
        if signed {
            fs::rename(old_sig, sig)?;
        } else if sig.exists() {
            fs::remove_file(sig)?;
        }
        return Err(e);
    }
    // Для отката нужна одна прежняя сборка; занятые копии уйдут при следующем обновлении.
    for stale in old_names(exe).filter(|p| *p != old) {
        let _ = fs::remove_file(stale);
    }
    Ok(())
}
fn watch(command: &mut Command, dir: &Path, version: &str) -> Result<()> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut random = [0u8; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| anyhow::anyhow!("Нет источника случайных чисел"))?;
    let token = format!("{:032x}", u128::from_le_bytes(random));
    let ready = dir.join(format!("ready-{token}"));
    let mut child = command.env(TOKEN, token).env(RESULT, version).spawn()?;
    let start = Instant::now();
    loop {
        ensure!(
            child.try_wait()?.is_none(),
            "Новая сборка завершилась до запуска"
        );
        if ready.is_file() {
            let _ = fs::remove_file(ready);
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            child.wait()?;
            bail!("Таймаут запуска новой сборки")
        }
        thread::sleep(Duration::from_millis(100))
    }
}

pub fn finish() -> Result<()> {
    let Some(r) = REQUEST.lock().unwrap().take() else {
        return Ok(());
    };
    let exe = env::current_exe()?;
    let version = &r.package.manifest.version;
    let mut command = Command::new(&exe);
    command
        .args(env::args_os().skip(1))
        .env(PROFILE, r.profile.file_name().unwrap())
        .env(IP, r.ip)
        .env(PORT, r.port.to_string());
    let start = Instant::now();
    while r.node.strong_count() > 0 && start.elapsed() < Duration::from_secs(10) {
        thread::sleep(Duration::from_millis(100))
    }
    let result = if r.node.strong_count() > 0 {
        Err(anyhow::anyhow!("Профиль ещё занят"))
    } else {
        replace(&exe, &r.package, PUBLIC, VERSION, || {
            watch(&mut command, &r.profile, version)
        })
    };
    if let Err(e) = result {
        let msg = crate::i18n::trs(format!(
            "Сбой обновления до {version} · {e:#} · возврат к {VERSION}"
        ));
        let _ = fs::write(r.profile.join("failed.version"), version);
        if let Ok(mut f) = fs::OpenOptions::new()
            .append(true)
            .open(r.profile.join("audit.log"))
        {
            let _ = writeln!(f, "{msg}");
        }
        command.env_remove(TOKEN).env(RESULT, msg).spawn()?;
    }
    Ok(())
}
