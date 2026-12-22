//! Согласие владельца принимающего ПК на новые файлы.
//!
//! - Копирование спрашивает один раз и до передачи данных (`CopyBegin`): дальше тот же ПК
//!   создаёт в названном месте не больше заявленного, пока задание не закончится.
//! - «Доверенная пара» снимает вопрос для новых файлов и папок так же, как для
//!   `AgentWriteFile`. Жёсткие запреты действуют, каждое действие попадает в журнал.
//!   После остановки с плашки пара снова спрашивает, пока владелец не вернёт ей доверие.
//! - Вызывающая сторона сразу узнаёт, что операция ждёт человека, а не медленной сети.
use crate::{
    actions::{Refused, Reply, Request, checked},
    agent::banner::RemoteOpGuard,
    cas_net,
    node::{Node, Peer},
    wire::{Addr, Key, code},
};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// Сколько запрос ждёт владельца.
pub const ANSWER: Duration = Duration::from_secs(75);
/// Ответ без вопроса владельцу приходит за миллисекунды; дольше — проверяем, не ждёт ли он.
const PROMPT_HINT: Duration = Duration::from_millis(700);
/// Задание, которым не пользуются, закрывается само: та сторона могла пропасть.
const JOB_IDLE: Duration = Duration::from_secs(15 * 60);
/// Как часто напоминать получателю о копировании, пока данные до него не доходят.
pub(crate) const KEEP: Duration = Duration::from_secs(5 * 60);
/// Столько места на диске хранилище блоков оставляет свободным.
const DISK_RESERVE: u64 = 2 * 1024 * 1024 * 1024;

/// Что именно собирается создать другой ПК. Владелец соглашается ровно на это.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CopyPlan {
    pub dst: String,
    pub files: u32,
    pub folders: u32,
    /// Общий размер, если источник его знает.
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CopyGrant {
    /// Файлы до этого размера можно слать блоками: им хватит и квоты, и места на дисках.
    pub cas_limit: u64,
}

struct Job {
    key: Key,
    epoch: usize,
    root: PathBuf,
    entries: usize,
    bytes: Option<u64>,
    /// Повтор того же файла после обрыва не расходует разрешение.
    used: HashMap<PathBuf, u64>,
    touched: Instant,
}

/// Операция этого ПК, которая ждёт человека за другим ПК.
#[derive(Clone)]
pub struct Waiting {
    pub key: Key,
    pub name: String,
    pub since: Instant,
}

#[derive(Default)]
pub struct Approvals {
    jobs: Mutex<Vec<Job>>,
    waiting: Mutex<HashMap<u64, Waiting>>,
    next: AtomicU64,
}

impl Approvals {
    fn open(&self, key: Key, epoch: usize, root: PathBuf, plan: &CopyPlan) {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|j| j.touched.elapsed() < JOB_IDLE && !(j.key == key && j.root == root));
        jobs.push(Job {
            key,
            epoch,
            root,
            entries: plan.files as usize + plan.folders as usize,
            bytes: plan.bytes,
            used: HashMap::new(),
            touched: Instant::now(),
        });
    }
    fn close(&self, key: Key, root: &Path) {
        self.jobs
            .lock()
            .unwrap()
            .retain(|j| !(j.key == key && j.root == root));
    }
    pub fn forget(&self, key: Key) {
        self.jobs.lock().unwrap().retain(|j| j.key != key);
    }
    /// Данные идут, значит, копирование живо: большой файл передаётся дольше `JOB_IDLE`.
    pub fn touch(&self, key: Key) {
        let mut jobs = self.jobs.lock().unwrap();
        for j in jobs.iter_mut() {
            if j.key == key && j.touched.elapsed() < JOB_IDLE {
                j.touched = Instant::now();
            }
        }
    }
    /// Входит ли новый объект в уже разрешённое копирование. Всё сверх заявленного
    /// (другое место, лишние файлы или байты) спрашивается отдельно.
    fn covers(&self, key: Key, epoch: usize, path: &Path, size: u64) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|j| j.touched.elapsed() < JOB_IDLE);
        let Some(j) = jobs
            .iter_mut()
            .find(|j| j.key == key && j.epoch == epoch && path.starts_with(&j.root))
        else {
            return false;
        };
        let known = j.used.contains_key(path);
        let others: u64 = j
            .used
            .iter()
            .filter(|(p, _)| p.as_path() != path)
            .map(|(_, n)| n)
            .sum();
        if (!known && j.used.len() >= j.entries)
            || j.bytes.is_some_and(|max| others.saturating_add(size) > max)
        {
            return false;
        }
        j.used.insert(path.to_owned(), size);
        j.touched = Instant::now();
        true
    }
    /// Сколько времени назад о копировании этого ПК слышали в последний раз.
    #[cfg(test)]
    pub fn idle(&self, key: Key) -> Option<Duration> {
        let jobs = self.jobs.lock().unwrap();
        jobs.iter()
            .find(|j| j.key == key)
            .map(|j| j.touched.elapsed())
    }
    /// Есть ли разрешённое копирование, которое ещё идёт: согласие хранится только в памяти.
    pub fn busy(&self) -> bool {
        let jobs = self.jobs.lock().unwrap();
        jobs.iter().any(|j| j.touched.elapsed() < JOB_IDLE)
    }
    /// Кого сейчас ждут операции этого ПК.
    pub fn waiting(&self) -> Vec<Waiting> {
        self.waiting.lock().unwrap().values().cloned().collect()
    }
}

/// Пока жив, операция числится ожидающей владельца другого ПК.
pub struct WaitGuard<'a> {
    node: &'a Node,
    id: u64,
    key: Key,
}
impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.node.approvals.waiting.lock().unwrap().remove(&self.id);
        self.node.emit_waiting(self.key, false);
    }
}

/// Запросы, на которые узел без вопроса владельцу отвечает сразу. По задержке ответа видно
/// ожидание и там, где узел ещё не умеет о нём рассказать.
fn instant(r: &Request) -> bool {
    matches!(
        r,
        Request::Pair
            | Request::Unified
            | Request::Windows
            | Request::Write(..)
            | Request::MakeDir(_)
            | Request::Delete(_)
            | Request::Rename(..)
            | Request::Shortcut(..)
            | Request::Run(..)
            | Request::Stop(_)
    )
}
fn may_ask(r: &Request) -> bool {
    instant(r)
        || matches!(
            r,
            Request::CopyBegin(_)
                | Request::Cluster(_)
                | Request::CasAssemble(..)
                | Request::Monitors
                | Request::Recycle(_)
                | Request::Restore(_)
                | Request::OpenFile(_)
                | Request::Console(..)
                | Request::LinkDeploy(_)
                | Request::AgentShell { .. }
                | Request::AgentWriteFile { .. }
                | Request::AgentEditFile { .. }
                | Request::AgentRollback { .. }
        )
}
/// Запросы, которые «доверенная пара» выполняет без вопроса.
fn trust_covers(r: &Request) -> bool {
    matches!(
        r,
        Request::Write(..)
            | Request::MakeDir(_)
            | Request::CopyBegin(_)
            | Request::CasAssemble(..)
            | Request::AgentShell { .. }
            | Request::AgentWriteFile { .. }
            | Request::AgentEditFile { .. }
            | Request::AgentRollback { .. }
    )
}

pub(crate) fn size_text(bytes: u64) -> String {
    let mib = bytes as f64 / 1048576.;
    if mib >= 1024. {
        crate::i18n::trs(format!("{:.1} ГиБ", mib / 1024.))
    } else if mib >= 0.1 {
        crate::i18n::trs(format!("{mib:.1} МиБ"))
    } else {
        crate::i18n::trs(format!("{bytes} байт"))
    }
}
/// Вопрос владельцу о новых файлах. Путь с другого ПК показывается дословно.
pub(crate) fn question(r: &Request) -> Option<String> {
    let (text, path) = match r {
        Request::Write(path, size) => (
            crate::i18n::trs(format!("Создать новый файл · {}", size_text(*size))),
            path,
        ),
        Request::CasAssemble(m, path) => (
            crate::i18n::trs(format!("Создать новый файл · {}", size_text(m.size))),
            path,
        ),
        Request::MakeDir(path) => (crate::i18n::tr("Создать папку").into(), path),
        Request::CopyBegin(p) => {
            let size = p
                .bytes
                .map_or_else(|| crate::i18n::tr("размер неизвестен").into(), size_text);
            (
                crate::i18n::trs(format!(
                    "Скопировать на этот ПК · файлов: {}, папок: {}, {size}. Одно согласие на всё копирование",
                    p.files, p.folders
                )),
                &p.dst,
            )
        }
        _ => return None,
    };
    Some(format!("{text}\n{path}"))
}

/// Кто не ответил и что нажать. Одинаково на обеих сторонах. `suspended` — «доверенная пара»
/// включена, но остановлена владельцем: галочка там уже стоит, доверие возвращает кнопка.
fn no_answer(name: &str, r: &Request, suspended: bool) -> String {
    let secs = ANSWER.as_secs();
    if matches!(r, Request::Pair | Request::EasyPair(..)) {
        format!(
            "Владелец ПК {name} не ответил за {secs} с. Повторите и разрешите подключение в OnePC Plus на том ПК"
        )
    } else if trust_covers(r) && suspended {
        format!(
            "Владелец ПК {name} остановил действия этого ПК и не ответил за {secs} с. Повторите и нажмите в OnePC Plus на том ПК «Разрешить один раз» или «Снова доверять» на вкладке «Устройства»"
        )
    } else if trust_covers(r) {
        format!(
            "Владелец ПК {name} не ответил за {secs} с. Повторите и нажмите в OnePC Plus на том ПК «Разрешить один раз» или включите там «Доверенная пара»"
        )
    } else {
        format!(
            "Владелец ПК {name} не ответил за {secs} с. Повторите и нажмите в OnePC Plus на том ПК «Разрешить один раз»"
        )
    }
}

/// Жёсткие запреты агента для пути в том виде, в каком его откроет Windows: короткие имена
/// вроде `C:\PROGRA~1` иначе прошли бы мимо проверки.
fn destination_allowed(path: &Path) -> Result<()> {
    let mut base = path;
    let mut tail = vec![];
    let real = loop {
        if let Ok(real) = base.canonicalize() {
            break real;
        }
        let (Some(name), Some(parent)) = (base.file_name(), base.parent()) else {
            bail!("Нет диска назначения");
        };
        tail.push(name);
        base = parent;
    };
    let real = tail.into_iter().rev().fold(real, |p, name| p.join(name));
    for p in [path, &real] {
        // Косая черта в конце: сама запрещённая папка запрещена так же, как её содержимое.
        crate::agent::policy::check_hard_forbidden(
            "write_file",
            &serde_json::json!({ "path": format!("{}\\", p.display()) }),
        )?;
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Сколько места «свободно» на любом диске для проверок этого потока.
    pub(crate) static FREE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}
/// Свободное место на диске ближайшей существующей папки и номер этого диска.
fn free_space(path: &Path) -> Option<(u64, PathBuf)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir = path.ancestors().find(|p| p.is_dir())?;
    #[cfg(test)]
    if let Some(free) = FREE.get() {
        return Some((free, "диск".into()));
    }
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    let disk = dir
        .canonicalize()
        .ok()?
        .components()
        .next()?
        .as_os_str()
        .into();
    (ok != 0).then_some((free, disk))
}

/// Помещается ли готовый файл на диск назначения. Без запаса: `copy_begin` считает так же, а
/// отказ после передачи всех данных был бы напрасной работой.
pub(crate) fn room_for(dir: &Path, size: u64) -> bool {
    free_space(dir).is_none_or(|(free, _)| free >= size)
}
/// Хватит ли места на диске этой папки под блоки или временную копию, с запасом.
pub(crate) fn fits(dir: &Path, size: u64) -> bool {
    free_space(dir).is_none_or(|(free, _)| free.saturating_sub(64 * 1024 * 1024) >= size)
}

/// Предел файла для обмена блоками. На одном диске блоки и готовый файл какое-то время
/// лежат вместе; половина квоты оставляет место другим копированиям.
pub(crate) fn cas_limit(store: (u64, &Path), dst: (u64, &Path), coming: u64, quota: u64) -> u64 {
    let taken = if store.1 == dst.1 { coming } else { 0 };
    let room = store.0.saturating_sub(taken).saturating_sub(DISK_RESERVE);
    room.min(quota / 2)
}

impl Node {
    /// Имя ПК для сообщений человеку.
    pub(crate) fn peer_name(&self, p: Peer) -> String {
        let (incoming, outgoing) = self.known();
        outgoing
            .iter()
            .chain(&incoming)
            .find(|d| d.peer.key == p.key)
            .map_or_else(|| p.addr.to_string(), |d| d.name.clone())
    }

    /// «Доверенная пара» действует: включена владельцем и не остановлена им с плашки.
    pub(crate) fn trusts(&self, key: Key) -> bool {
        self.agent_trusted(key) && !self.agent.is_paused(key)
    }
    /// Возвращает «доверенную пару» после остановки. Только для интерфейса этого ПК.
    pub(crate) fn resume_trust(&self, key: Key) -> Result<()> {
        self.agent.resume(key);
        self.audit(&crate::i18n::trs(format!(
            "Доверенная пара с {} снова действует после остановки",
            code(&key)
        )))
    }
    /// Плашка «идёт приём» для доверенной пары: её действия владелец не подтверждает, но
    /// видит и может остановить.
    pub(crate) fn show_trusted(&self, key: Key) -> Option<RemoteOpGuard> {
        self.trusts(key).then(|| {
            self.agent
                .begin_remote_op(key, crate::i18n::tr("Приём файлов с другого ПК"))
        })
    }
    /// Можно ли начать или продолжить приём. `by_trust` — он идёт без вопроса владельцу:
    /// тогда остановка с плашки и снятое доверие прерывают его, сколько бы он ни длился.
    pub(crate) fn not_stopped(&self, key: Key, by_trust: bool) -> Result<()> {
        let trusted = self.agent_trusted(key);
        ensure!(!by_trust || trusted, "Разрешения изменены");
        let stopped = if by_trust {
            self.agent.is_paused(key)
        } else {
            trusted && self.agent.is_remote_killed(key)
        };
        ensure!(
            !stopped,
            "Агент остановлен пользователем на этом устройстве"
        );
        Ok(())
    }

    /// Новый файл или папка от другого ПК. Возвращает охрану, если действие идёт без вопроса
    /// по «доверенной паре»: пока она жива, видна плашка, и Ctrl+Alt+F8 прерывает запись.
    pub(crate) fn allow_new(
        &self,
        key: Key,
        addr: Addr,
        r: &Request,
    ) -> Result<Option<RemoteOpGuard>> {
        let (path, size) = match r {
            Request::Write(path, size) => (path, *size),
            Request::MakeDir(path) => (path, 0),
            Request::CasAssemble(m, path) => (path, m.size),
            Request::CopyBegin(plan) => (&plan.dst, 0),
            _ => bail!("Неизвестная операция"),
        };
        let target = checked(path)?;
        self.not_stopped(key, false)?;
        if let Some(shown) = self.show_trusted(key) {
            destination_allowed(&target)?;
            self.audit(&format!(
                "{} {} · {path:?}",
                code(&key),
                crate::i18n::tr("новые файлы без подтверждения (доверенная пара)")
            ))?;
            return Ok(Some(shown));
        }
        // О запретном месте внутри разрешённой папки спрашиваем отдельно.
        if destination_allowed(&target).is_ok()
            && self.approvals.covers(key, self.epoch(key), &target, size)
        {
            return Ok(None);
        }
        self.ask(key, addr.to_string(), r)?;
        Ok(None)
    }

    /// Одно согласие на всё копирование — до того, как по сети пойдут данные.
    pub(crate) fn copy_begin(&self, key: Key, addr: Addr, plan: CopyPlan) -> Result<Reply> {
        let root = checked(&plan.dst)?;
        ensure!(
            root.parent().is_some(),
            "Нужен путь к новому файлу или папке"
        );
        ensure!(!root.try_exists()?, "Файл уже существует");
        let entries = u64::from(plan.files) + u64::from(plan.folders);
        ensure!((1..=10_000).contains(&entries), "Лимит 10 000 записей");
        let coming = plan.bytes.unwrap_or(0);
        let store = free_space(&self.profile);
        let dst = free_space(&root);
        if let Some((free, _)) = &dst {
            ensure!(coming <= *free, "На диске назначения не хватает места");
        }
        let epoch = self.epoch(key);
        let trusted = self
            .allow_new(key, addr, &Request::CopyBegin(plan.clone()))?
            .is_some();
        ensure!(epoch == self.epoch(key), "Разрешения изменены");
        // Доверенная пара и дальше проверяется по каждому файлу: выключат её посреди
        // копирования — остаток снова потребует согласия.
        if !trusted {
            self.approvals.open(key, epoch, root, &plan);
        }
        let quota = crate::prefs::get().cas_quota();
        Ok(Reply::CopyReady(CopyGrant {
            cas_limit: match (store, dst) {
                (Some(s), Some(d)) => cas_limit((s.0, &s.1), (d.0, &d.1), coming, quota),
                _ => 0,
            },
        }))
    }
    pub(crate) fn copy_end(&self, key: Key, dst: &str) -> Result<Reply> {
        self.approvals.close(key, &checked(dst)?);
        Ok(Reply::Ready)
    }

    /// Сколько секунд осталось запросу этого ПК, если он ждёт здесь владельца. 0 — не ждёт.
    pub(crate) fn pending_for(&self, key: Key) -> u64 {
        self.prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|q| q.key == key)
            .map(|q| ANSWER.saturating_sub(q.since.elapsed()).as_secs().max(1))
            .max()
            .unwrap_or(0)
    }

    /// Текст отказа по времени на принимающей стороне.
    pub(crate) fn no_answer(&self, key: Key, r: &Request) -> String {
        let suspended = self.agent_trusted(key) && self.agent.is_paused(key);
        no_answer(&self.name, r, suspended)
    }
    /// Узлы до этой версии вместо причины присылали внутреннюю ошибку канала.
    pub(crate) fn explain(&self, p: Peer, r: &Request, e: anyhow::Error) -> anyhow::Error {
        if e.is::<Refused>() && e.to_string().contains("timed out waiting on channel") {
            Refused(no_answer(&self.peer_name(p), r, false)).into()
        } else {
            e
        }
    }

    /// Если ответ задерживается, выясняет у того ПК, не ждёт ли он владельца, и сообщает об
    /// этом здесь: в строке состояния, журнале и событиях локального API.
    pub(crate) fn watch_answer(
        &self,
        c: &crate::wire::Channel,
        p: Peer,
        r: &Request,
    ) -> Option<WaitGuard<'_>> {
        if !may_ask(r) || c.answered(PROMPT_HINT) {
            return None;
        }
        if !self.asks_owner(p).unwrap_or_else(|| instant(r)) {
            return None;
        }
        let name = self.peer_name(p);
        let id = self.approvals.next.fetch_add(1, Ordering::Relaxed);
        let _ = self.audit(&crate::i18n::trs(format!(
            "Ждём владельца ПК {name}: на том ПК нужно нажать «Разрешить один раз» в OnePC Plus"
        )));
        self.approvals.waiting.lock().unwrap().insert(
            id,
            Waiting {
                key: p.key,
                name,
                since: Instant::now(),
            },
        );
        self.emit_waiting(p.key, true);
        Some(WaitGuard {
            node: self,
            id,
            key: p.key,
        })
    }
    /// None — узел старый или не ответил.
    fn asks_owner(&self, p: Peer) -> Option<bool> {
        let mut c = self.id.connect(p.addr, p.key).ok()?;
        c.read_timeout(3).ok()?;
        c.put(&Request::ApprovalPending).ok()?;
        match c.get(4096).ok()? {
            Reply::Size(left) => Some(left > 0),
            _ => None,
        }
    }
    fn emit_waiting(&self, key: Key, waiting: bool) {
        self.integration.emit(
            "approval_waiting",
            serde_json::json!({
                "device_id": code(&key),
                "waiting": waiting,
                "timeout_sec": ANSWER.as_secs(),
            }),
            false,
        );
    }
    /// Строка состояния, пока операция ждёт человека за другим ПК.
    pub fn waiting_text(&self) -> Option<String> {
        let list = self.approvals.waiting();
        let w = list.iter().min_by_key(|w| w.since)?;
        let left = ANSWER.saturating_sub(w.since.elapsed()).as_secs();
        Some(crate::i18n::trs(format!(
            "Ждём владельца ПК {}: нажмите там «Разрешить один раз» (осталось {left} с)",
            w.name
        )))
    }

    /// Просит разрешение на копирование целиком. None — узел старый: он спросит по-своему.
    pub(crate) fn request_copy(&self, p: Peer, plan: CopyPlan) -> Result<Option<CopyJob<'_>>> {
        let dst = plan.dst.clone();
        match self.call(p, Request::CopyBegin(plan), "") {
            Ok(Reply::CopyReady(grant)) => Ok(Some(CopyJob {
                node: self,
                peer: p,
                dst,
                grant,
            })),
            Ok(other) => bail!("Неожиданный ответ {other:?}"),
            Err(e) if cas_net::unsupported(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Пока идёт `work`, до получателя данные не доходят (файл собирается здесь или режется на
/// блоки у источника). Чтобы его разрешение не истекло, напоминаем о себе раз в `every`.
/// `CasHave` понимает и старый узел.
pub(crate) fn keep_alive<T>(node: &Node, to: Peer, every: Duration, work: impl FnOnce() -> T) -> T {
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel::<()>();
        scope.spawn(move || {
            while wait.recv_timeout(every) == Err(mpsc::RecvTimeoutError::Timeout) {
                let _ = node.call(to, Request::CasHave(vec![]), "");
            }
        });
        let out = work();
        drop(done);
        out
    })
}

/// Разрешённое копирование: при завершении с любым исходом разрешение отзывается.
pub(crate) struct CopyJob<'a> {
    node: &'a Node,
    peer: Peer,
    dst: String,
    pub grant: CopyGrant,
}
impl Drop for CopyJob<'_> {
    fn drop(&mut self) {
        let _ = self.node.call(
            self.peer,
            Request::CopyEnd(std::mem::take(&mut self.dst)),
            "",
        );
    }
}
