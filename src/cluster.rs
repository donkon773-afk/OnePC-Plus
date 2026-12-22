//! Кластер: замер каналов между ПК и задания внешних программ, части которых выполняют
//! несколько ПК. Каждый ПК получает целую часть работы — файл, кадр, группу тестов; одна
//! обычная программа не может занять процессоры, память или видеокарты нескольких ПК.
//!
//! Раздаёт части очередь из lan.rs, запускает их cluster_tools.rs. Здесь — протокол, сеанс
//! на принимающем ПК и ведение задания.
use crate::{
    actions::{Reply, Request, checked, receive, send_file},
    agent::http::{CancelGuard, CancelToken},
    cluster_tools::{Allowed, Finished, Input, Run, Template, builtin, find, folder_text},
    lan::{Link, Outcome, Piece, Queue, Sample, Take, Tally, Worker, priors},
    metrics::Stats,
    node::{Access, Node, Peer},
    wire::{BLOCK, Channel, Key, code},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const PROBE_MAX: u32 = 32 << 20;
const PINGS: usize = 8;
const LINK_DAYS: u64 = 7;
const MAX_PARTS: usize = 10_000;
const MAX_FILE: u64 = 64 << 30;
/// ПК, который молчит столько секунд во время расчёта, считается пропавшим.
const LEASE: u64 = if cfg!(test) { 4 } else { 15 };
const PULSE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 3 });
const RECONNECT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// Сколько ПК, остановленный владельцем, не может начать здесь новый сеанс. Дольше, чем
/// идущее задание пробует переподключиться, поэтому само оно не вернётся.
const HALT: Duration = Duration::from_secs(60);
/// Сколько сеанс ждёт молчащего отправителя. Живой напоминает о себе каждые 20 секунд.
const SILENCE: Duration = Duration::from_secs(90);
/// Начало имени временной папки сеанса в профиле.
const SESSION: &str = "cluster-";
/// Сколько входов называет запрос владельцу; об остальных говорит их число.
const SHOWN: usize = 3;

/// Запросы кластера. Все требуют полного доступа; новые варианты — только в конец.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Ask {
    /// Замер канала этим соединением: столько байт туда и обратно.
    Probe(u32),
    /// С какими ПК сопряжён узел: только ключи, без адресов и прав.
    Mesh,
    /// Замерить канал до третьего ПК. Адрес узел берёт из своего списка, а не из запроса.
    ProbePeer(Key, u32),
    /// Чем располагает узел и какие шаблоны на нём разрешены.
    Tools,
    /// Сеанс выполнения частей.
    Open(Box<Open>),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Answer {
    Mesh(Vec<Key>),
    Probe(Metric),
    Tools(Machine),
    Done(Done),
    /// Программа не справилась с частью; сеанс продолжается.
    Failed(String),
    /// Сейчас узел занят игрой или работает от батареи.
    Busy(String),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Open {
    pub job: String,
    pub template: Template,
    pub settings: BTreeMap<String, String>,
    pub n: u32,
    pub needs: Needs,
    pub timeout: u32,
    /// Если шаблон не разрешён заранее, спросить владельца на время этого сеанса.
    pub ask: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Done {
    size: u64,
    sha256: String,
    code: i32,
    secs: f64,
    tail: String,
}
#[derive(Debug, Serialize, Deserialize)]
enum Step {
    Part {
        i: u32,
        input: Option<Bundle>,
    },
    /// Работы пока нет, но сеанс нужен.
    Idle,
    End,
}
/// Вход части: файл или папка. Общий для многих частей вход передаётся один раз.
#[derive(Debug, Serialize, Deserialize)]
struct Bundle {
    id: u32,
    name: String,
    folder: bool,
    files: u32,
    bytes: u64,
    /// Уже передан в этом сеансе.
    have: bool,
    /// Понадобится и следующим частям.
    keep: bool,
    /// Перед каждым файлом идёт `Entry`, а не пара «имя, размер». Прежняя версия этого поля
    /// не знает и не присылает.
    #[serde(default)]
    exact: bool,
}
/// Файл или папка входа с датами и атрибутами: программа на другом ПК должна получить то же,
/// что получила бы здесь.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    /// Относительное имя; пусто — сам вход.
    rel: String,
    size: u64,
    dir: bool,
    attributes: u32,
    /// Время в единицах Windows: сотни наносекунд от 1601 года, 0 — неизвестно.
    created: u64,
    modified: u64,
}
impl Entry {
    /// Только чтение, скрытый, системный, архивный, без индексации. Сжатие и шифрование
    /// относятся к диску, а не к файлу.
    const ATTRIBUTES: u32 = 0x1 | 0x2 | 0x4 | 0x20 | 0x2000;

    fn new(rel: &str, meta: &fs::Metadata) -> Self {
        Self {
            rel: rel.to_owned(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            dir: meta.is_dir(),
            attributes: meta.file_attributes() & Self::ATTRIBUTES,
            created: meta.creation_time(),
            modified: meta.last_write_time(),
        }
    }
    /// Ставит даты и атрибуты открытому файлу или папке.
    fn stamp(&self, f: &File) -> Result<()> {
        use windows_sys::Win32::Storage::FileSystem::*;
        // Ноль Windows понимает как «не менять», отрицательные значения для неё особые.
        let time = |t: u64| i64::try_from(t).unwrap_or(0);
        let info = FILE_BASIC_INFO {
            CreationTime: time(self.created),
            LastAccessTime: 0,
            LastWriteTime: time(self.modified),
            ChangeTime: 0,
            FileAttributes: match self.attributes & Self::ATTRIBUTES {
                0 => FILE_ATTRIBUTE_NORMAL,
                a => a,
            },
        };
        let ok = unsafe {
            SetFileInformationByHandle(
                f.as_raw_handle(),
                FileBasicInfo,
                (&raw const info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
        ensure!(ok != 0, std::io::Error::last_os_error());
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Needs {
    pub cores: u32,
    pub ram_gib: f64,
    pub vram_gib: f64,
}
/// Чем располагает ПК.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Machine {
    pub cores: u32,
    pub ram: u64,
    pub ram_free: u64,
    pub vram: u64,
    /// None — драйвер не сообщил, сколько занято всеми программами.
    pub vram_free: Option<u64>,
    pub nvidia: bool,
    /// Отпечатки разрешённых шаблонов.
    pub allowed: Vec<String>,
    /// Готовые шаблоны, для которых на ПК есть программа.
    pub found: Vec<String>,
    /// Узел принимает входы с датами, атрибутами и пустыми папками.
    pub exact: bool,
}
impl Machine {
    fn fits(&self, t: &Template, needs: &Needs) -> Result<()> {
        const GIB: f64 = 1073741824.;
        ensure!(
            self.cores >= needs.cores,
            "Нужно потоков: {}, есть {}",
            needs.cores,
            self.cores
        );
        // Нулевой объём означает, что узел ещё не успел измерить память.
        ensure!(
            self.ram == 0 || self.ram_free as f64 >= needs.ram_gib * GIB,
            "Нужно свободной ОЗУ {} ГиБ, есть {:.1}",
            needs.ram_gib,
            self.ram_free as f64 / GIB
        );
        let vram = self.vram_free.unwrap_or(self.vram);
        ensure!(
            vram as f64 >= needs.vram_gib * GIB,
            "Нужно видеопамяти {} ГиБ, есть {:.1}",
            needs.vram_gib,
            vram as f64 / GIB
        );
        ensure!(self.nvidia || !t.nvidia, "Нужна видеокарта NVIDIA");
        Ok(())
    }
    /// Сколько частей ПК может считать сразу: программа на несколько потоков не займёт
    /// весь процессор, если запускать её по одной.
    fn seats(&self, t: &Template, needs: &Needs) -> u32 {
        if t.threads == 0 || t.nvidia || needs.vram_gib > 0. {
            return 1;
        }
        let by_ram = if needs.ram_gib > 0. && self.ram > 0 {
            (self.ram_free as f64 / 1073741824. / needs.ram_gib) as u32
        } else {
            u32::MAX
        };
        (self.cores / t.threads.max(needs.cores))
            .min(by_ram)
            .clamp(1, 4)
    }
}

/// Замер канала. Скорость в байтах в секунду, задержка в секундах.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Metric {
    pub from: Key,
    pub to: Key,
    pub up: f64,
    /// 0 — обратное направление не измерено.
    pub down: f64,
    pub rtt: f64,
    pub jitter: f64,
    /// Unix-секунды замера.
    pub at: u64,
    /// Узел старой версии: измерена только отправка, вместе с проверкой хеша.
    pub approx: bool,
}
impl Metric {
    /// Замер старше недели не говорит о нынешней сети.
    fn fresh(&self) -> bool {
        self.age() < LINK_DAYS * 86400
    }
    pub fn age(&self) -> u64 {
        now().saturating_sub(self.at)
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Сеанс другого ПК: он считает здесь части своего задания.
struct Guest {
    peer: Key,
    job: String,
    /// Часть, которая считается сейчас; None — сеанс ждёт часть или принимает её вход.
    part: Option<u32>,
    stop: Arc<CancelToken>,
}
pub struct ClusterState {
    me: Key,
    file: PathBuf,
    links: Mutex<Vec<Metric>>,
    /// Узел сейчас меряет канал: одновременный второй замер испортил бы оба.
    probing: AtomicBool,
    measuring: AtomicBool,
    jobs: Mutex<Vec<Arc<Job>>>,
    next: AtomicU64,
    guests: Mutex<BTreeMap<u64, Guest>>,
    /// Кого и когда остановил владелец этого ПК.
    halted: Mutex<HashMap<Key, Instant>>,
    /// Искусственная задержка части: узлы с разной скоростью в одном процессе.
    #[cfg(test)]
    pub delay: AtomicU64,
}
impl ClusterState {
    pub fn open(me: Key, profile: &Path) -> Self {
        let file = profile.join("cluster-links.json");
        let mut links: Vec<Metric> = fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        links.retain(Metric::fresh);
        // Профиль уже занят этим узлом, поэтому живых сеансов в этих папках нет: программу
        // закрыли или пропало питание, а входы чужих заданий остались на диске.
        let left = leftovers(profile);
        if !left.is_empty() {
            thread::spawn(move || left.iter().for_each(|dir| wipe(dir)));
        }
        Self {
            me,
            file,
            links: Mutex::new(links),
            probing: AtomicBool::new(false),
            measuring: AtomicBool::new(false),
            jobs: Mutex::default(),
            next: AtomicU64::new(1),
            guests: Mutex::default(),
            halted: Mutex::default(),
            #[cfg(test)]
            delay: AtomicU64::new(0),
        }
    }
    /// Канал от этого ПК до `key` по последнему замеру.
    pub fn link(&self, key: &Key) -> Option<Link> {
        self.metric(&self.me, key).map(|m| Link {
            up: m.up,
            down: if m.down > 0. { m.down } else { m.up },
            rtt: m.rtt,
        })
    }
    /// Замер между двумя ПК в направлении a → b; встречный замер разворачивается.
    pub fn metric(&self, a: &Key, b: &Key) -> Option<Metric> {
        let links = self.links.lock().unwrap();
        let find = |x: &Key, y: &Key| {
            links
                .iter()
                .find(|m| m.from == *x && m.to == *y && m.fresh())
                .copied()
        };
        find(a, b).or_else(|| {
            let m = find(b, a).filter(|m| m.down > 0.)?;
            Some(Metric {
                from: *a,
                to: *b,
                up: m.down,
                down: m.up,
                ..m
            })
        })
    }
    fn store(&self, m: Metric) {
        let mut links = self.links.lock().unwrap();
        links.retain(|x| {
            !((x.from == m.from && x.to == m.to) || (x.from == m.to && x.to == m.from))
        });
        links.push(m);
        if let Ok(bytes) = serde_json::to_vec_pretty(&*links) {
            let tmp = self.file.with_extension("tmp");
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, &self.file);
            }
        }
    }
    pub fn measuring(&self) -> bool {
        self.measuring.load(Ordering::Acquire)
    }
    pub fn jobs(&self) -> Vec<Arc<Job>> {
        self.jobs.lock().unwrap().clone()
    }
    pub fn job(&self, id: u64) -> Option<Arc<Job>> {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .find(|j| j.id == id)
            .cloned()
    }
    /// Что этот ПК сейчас считает для других.
    pub fn serving(&self) -> Vec<String> {
        let all = self.guests.lock().unwrap();
        all.values()
            .filter_map(|g| Some(part_text(&g.job, g.part?)))
            .collect()
    }
    /// Сеансы других ПК, в том числе ожидающие части: номер для остановки и текст.
    pub fn guests(&self) -> Vec<(u64, String)> {
        let all = self.guests.lock().unwrap();
        all.iter()
            .map(|(id, g)| {
                let text = match g.part {
                    Some(i) => part_text(&g.job, i),
                    None => crate::i18n::trs(format!("«{}» · приём или ожидание части", g.job)),
                };
                (*id, text)
            })
            .collect()
    }
    /// Останавливает все сеансы того же ПК: у одного задания их бывает несколько.
    pub fn stop_guest(&self, id: u64) {
        let tokens: Vec<_> = {
            let all = self.guests.lock().unwrap();
            let Some(peer) = all.get(&id).map(|g| g.peer) else {
                return;
            };
            all.values()
                .filter(|g| g.peer == peer)
                .map(|g| g.stop.clone())
                .collect()
        };
        tokens.iter().for_each(|t| t.cancel());
    }
    /// Занят ли этот ПК заданием кластера: своим или частями чужого. Перезапуск программы
    /// в это время потерял бы работу.
    pub fn working(&self) -> bool {
        self.jobs().iter().any(|j| j.running()) || !self.guests.lock().unwrap().is_empty()
    }
    /// Идёт ли работа: на экране нужно плавное обновление.
    pub fn active(&self) -> bool {
        self.measuring() || self.working()
    }
}
fn part_text(job: &str, i: u32) -> String {
    crate::i18n::trs(format!("«{job}» · часть {i}"))
}
/// Временные папки сеансов, которые не успели убраться.
fn leftovers(profile: &Path) -> Vec<PathBuf> {
    let Ok(all) = fs::read_dir(profile) else {
        return vec![];
    };
    all.flatten()
        .filter(|e| {
            e.file_name().to_string_lossy().starts_with(SESSION)
                && e.metadata()
                    .is_ok_and(|m| m.is_dir() && m.file_attributes() & 0x400 == 0)
        })
        .map(|e| e.path())
        .collect()
}
/// Удаляет папку вместе с файлами «только для чтения»: не всякий диск удаляет их сразу.
fn wipe(dir: &Path) {
    if fs::remove_dir_all(dir).is_ok() || !dir.exists() {
        return;
    }
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if meta.file_attributes() & 0x400 != 0 {
                continue;
            }
            if meta.is_dir() {
                stack.push(e.path());
            }
            let mut rights = meta.permissions();
            if rights.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                rights.set_readonly(false);
                let _ = fs::set_permissions(e.path(), rights);
            }
        }
    }
    let _ = fs::remove_dir_all(dir);
}
/// Папка сеанса. Входы в ней бывают «только для чтения».
struct Room(tempfile::TempDir);
impl Drop for Room {
    fn drop(&mut self) {
        wipe(self.0.path());
    }
}
/// Снимает отметку при любом выходе из функции.
struct Flag<'a>(&'a AtomicBool);
impl<'a> Flag<'a> {
    fn raise(flag: &'a AtomicBool) -> Result<Self> {
        ensure!(!flag.swap(true, Ordering::AcqRel), "Замер канала уже идёт");
        Ok(Self(flag))
    }
}
impl Drop for Flag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
/// Отметка о сеансе снимается при любом выходе из него.
struct Seated<'a>(&'a ClusterState, u64);
impl Seated<'_> {
    fn part(&self, part: Option<u32>) {
        if let Some(g) = self.0.guests.lock().unwrap().get_mut(&self.1) {
            g.part = part;
        }
    }
}
impl Drop for Seated<'_> {
    fn drop(&mut self) {
        self.0.guests.lock().unwrap().remove(&self.1);
    }
}

impl Ask {
    pub fn describe(&self) -> String {
        match self {
            Ask::Probe(_) => crate::i18n::tr("Кластер · замер канала").into(),
            Ask::Mesh => crate::i18n::tr("Кластер · список связей").into(),
            Ask::ProbePeer(key, _) => {
                crate::i18n::trs(format!("Кластер · замер канала до {}", code(key)))
            }
            Ask::Tools => crate::i18n::tr("Кластер · возможности узла").into(),
            Ask::Open(o) => crate::i18n::trs(format!(
                "Кластер · задание «{}» · шаблон {}",
                o.job, o.template.id
            )),
        }
    }
    /// Текст запроса владельцу принимающего ПК.
    pub fn prompt(&self) -> String {
        match self {
            Ask::Open(o) => crate::i18n::trs(format!(
                "Разрешить заданию «{}» запускать здесь программу до отключения? Только доверенные данные и программы.\n{}",
                o.job,
                o.template.describe()
            )),
            other => other.describe(),
        }
    }
}

/// Причина не занимать этот ПК чужой или тяжёлой работой.
fn busy(node: &Node) -> Option<&'static str> {
    // Тесты не должны зависеть от того, играет ли владелец ПК.
    if cfg!(test) || node.stats.lock().unwrap().profile.available() {
        return None;
    }
    Some(crate::i18n::tr("батарея без сети или полноэкранная игра"))
}

impl Node {
    pub fn cluster_tools(&self) -> Vec<Allowed> {
        self.settings.lock().unwrap().cluster_tools.clone()
    }
    fn cluster_allowed(&self, digest: &str) -> Option<Allowed> {
        self.settings
            .lock()
            .unwrap()
            .cluster_tools
            .iter()
            .find(|a| a.template.digest() == digest)
            .cloned()
    }
    /// Разрешает шаблон на этом ПК. Вызывается только из окна программы.
    pub fn allow_cluster_tool(&self, tool: Allowed) -> Result<()> {
        tool.template.validate()?;
        let msg = crate::i18n::trs(format!(
            "Кластер · шаблон {} разрешён · {}",
            tool.template.id, tool.exe
        ));
        self.edit_cluster_tools(|all| {
            all.retain(|a| a.template.id != tool.template.id);
            all.push(tool);
        })?;
        self.audit(&msg)
    }
    pub fn deny_cluster_tool(&self, id: &str) -> Result<()> {
        self.edit_cluster_tools(|all| all.retain(|a| a.template.id != id))?;
        self.audit(&crate::i18n::trs(format!("Кластер · шаблон {id} отключён")))
    }
    fn edit_cluster_tools(&self, change: impl FnOnce(&mut Vec<Allowed>)) -> Result<()> {
        let mut s = self.settings.lock().unwrap();
        ensure!(!self.stopped(), "Узел остановлен");
        let mut update = s.clone();
        change(&mut update.cluster_tools);
        update.save(&self.profile)?;
        *s = update;
        Ok(())
    }
    pub fn machine(&self) -> Machine {
        let s = self.stats.lock().unwrap().clone();
        let card = s.profile.best_vram();
        Machine {
            cores: crate::profile::threads(),
            ram: s.ram.1,
            ram_free: s.ram.1.saturating_sub(s.ram.0),
            vram: card.map_or(0, |v| v.total),
            vram_free: card.and_then(|v| v.free()),
            nvidia: s.profile.nvenc(),
            allowed: self
                .cluster_tools()
                .iter()
                .filter(|a| a.ready().is_ok())
                .map(|a| a.template.digest())
                .collect(),
            found: builtin()
                .into_iter()
                .filter(|t| find(&t.program).is_ok())
                .map(|t| t.id)
                .collect(),
            exact: true,
        }
    }
    /// ПК, которым можно поручить работу.
    fn cluster_peers(&self) -> Vec<(Peer, String)> {
        self.known()
            .1
            .into_iter()
            .filter(|d| matches!(d.access, Access::Full | Access::Control))
            .map(|d| (d.peer, d.name))
            .collect()
    }
}

// ---------------------------------------------------------------- принимающий ПК

/// Обслуживает запросы кластера; другой запрос возвращается вызывающему. Полный доступ и
/// права администратора уже проверены в `check`.
pub fn serve(
    node: &Node,
    c: &mut Channel,
    r: Request,
    check: &dyn Fn() -> Result<()>,
    source: String,
) -> Result<std::result::Result<Reply, Request>> {
    let Request::Cluster(ask) = r else {
        return Ok(Err(r));
    };
    let reply = match ask {
        Ask::Probe(bytes) => {
            let _flag = Flag::raise(&node.cluster.probing)?;
            echo(c, bytes.min(PROBE_MAX), check)?;
            Reply::Ready
        }
        Ask::Mesh => Reply::Cluster(Answer::Mesh(
            node.known().1.iter().map(|d| d.peer.key).collect(),
        )),
        Ask::ProbePeer(key, bytes) => {
            let peer = node
                .known()
                .1
                .into_iter()
                .find(|d| d.peer.key == key)
                .context(crate::i18n::tr("Этот ПК не сопряжён с указанным"))?
                .peer;
            let _flag = Flag::raise(&node.cluster.probing)?;
            Reply::Cluster(Answer::Probe(probe(node, peer, bytes.min(PROBE_MAX))?))
        }
        Ask::Tools => Reply::Cluster(Answer::Tools(node.machine())),
        Ask::Open(mut open) => {
            // Название попадает в запрос владельцу и не должно выглядеть его частью.
            open.job = title(&open.job);
            session(node, c, *open, check, source)?
        }
    };
    Ok(Ok(reply))
}

/// Название задания для показа: одна строка разумной длины.
fn title(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect()
}
fn filler() -> Vec<u8> {
    // Несжимаемые данные: иначе VPN или Wi-Fi со сжатием показали бы лишнюю скорость.
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    (0..BLOCK)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}
fn flood(c: &mut Channel, bytes: u32, check: &dyn Fn() -> Result<()>) -> Result<()> {
    let data = filler();
    let mut left = bytes as usize;
    while left > 0 {
        check()?;
        let n = left.min(BLOCK);
        c.send(&data[..n])?;
        left -= n;
    }
    c.send(&[])
}
fn echo(c: &mut Channel, bytes: u32, check: &dyn Fn() -> Result<()>) -> Result<()> {
    c.read_timeout(30)?;
    c.put(&Reply::Ready)?;
    for _ in 0..PINGS {
        let b = c.recv()?;
        c.send(&b)?;
    }
    receive(c, bytes.into(), |_| Ok(()), check)?;
    c.put(&Reply::Ready)?;
    flood(c, bytes, check)
}

/// Вопрос владельцу, который снимается, как только отвечать на него стало незачем.
fn ask_while(
    node: &Node,
    key: Key,
    source: String,
    r: &Request,
    needed: &(dyn Fn() -> bool + Sync),
) -> Result<()> {
    let over = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !over.load(Ordering::Acquire) {
                if !needed() {
                    let mut all = node.prompts.lock().unwrap();
                    all.retain(|q| q.key != key || q.source != source);
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let answer = node.ask(key, source.clone(), r);
        over.store(true, Ordering::Release);
        answer.map(|_| ())
    })
}
/// Вопрос на время сеанса. Если отправитель закрыл соединение, задание уже закончилось или
/// отменено.
fn consent(node: &Node, c: &Channel, source: String, open: &Open) -> Result<()> {
    let line = c.opposite()?;
    let ask = Request::Cluster(Ask::Open(Box::new(open.clone())));
    ask_while(node, c.peer, source, &ask, &|| !line.peer_disconnected())
}
/// Ответ после остановки сеанса владельцем: кнопкой на вкладке, «Стоп» агента или Ctrl+Alt+F8.
const HALTED: &str = "Владелец того ПК остановил задания с этого ПК. Новое он примет через минуту";

fn session(
    node: &Node,
    c: &mut Channel,
    open: Open,
    check: &dyn Fn() -> Result<()>,
    source: String,
) -> Result<Reply> {
    let peer = c.peer;
    let barred = || {
        let mut all = node.cluster.halted.lock().unwrap();
        all.retain(|_, at| at.elapsed() < HALT);
        all.contains_key(&peer) || node.agent.is_remote_killed(peer)
    };
    ensure!(!barred(), "{HALTED}");
    open.template.validate()?;
    let digest = open.template.digest();
    let (allowed, standing) = match node.cluster_allowed(&digest) {
        Some(a) => (a, true),
        None => {
            ensure!(
                open.ask,
                "Шаблон «{}» не разрешён на этом ПК",
                open.template.id
            );
            ensure!(
                open.template.site.is_empty(),
                "Шаблону нужны пути этого ПК: владелец включает его на вкладке «Кластер»"
            );
            // Программа ищется до вопроса: незачем спрашивать о том, чего здесь нет.
            let a = Allowed::new(open.template.clone(), "", BTreeMap::new())?;
            consent(node, c, format!("{source} · {}", a.exe), &open)?;
            // Пока владелец думал, он мог остановить другой сеанс этого же ПК.
            ensure!(!barred(), "{HALTED}");
            (a, false)
        }
    };
    let stop = CancelToken::new();
    // Разрешение можно отозвать посреди сеанса — и доступ, и сам шаблон.
    let granted = || {
        check()?;
        ensure!(!stop.is_stopped(), "{HALTED}");
        ensure!(
            !standing || node.cluster_allowed(&digest).is_some(),
            "Шаблон отключён владельцем"
        );
        Ok(())
    };
    granted()?;
    let settings = allowed.template.settings(&open.settings)?;
    node.machine().fits(&allowed.template, &open.needs)?;
    let id = node.cluster.next.fetch_add(1, Ordering::Relaxed);
    {
        let mut all = node.cluster.guests.lock().unwrap();
        ensure!(all.len() < 8, "Слишком много сеансов кластера");
        let guest = Guest {
            peer,
            job: open.job.clone(),
            part: None,
            stop: stop.clone(),
        };
        all.insert(id, guest);
    }
    let seated = Seated(&node.cluster, id);
    // Плашка с Ctrl+Alt+F8, как у действий агента. Токен здесь свой: отметка об остановленном
    // ПК гаснет через секунды, а сеанс может дольше ждать следующую часть.
    let _banner = node.agent.begin_cluster_run(
        &crate::i18n::trs(format!("Кластер для другого ПК · «{}»", open.job)),
        stop.clone(),
    );
    let tmp = Room(
        tempfile::Builder::new()
            .prefix(SESSION)
            .tempdir_in(&node.profile)?,
    );
    let result = parts(
        node,
        c,
        &open,
        &allowed,
        &settings,
        tmp.0.path(),
        &seated,
        &granted,
    );
    if stop.is_stopped() {
        let mut all = node.cluster.halted.lock().unwrap();
        all.insert(peer, Instant::now());
        drop(all);
        node.audit(&crate::i18n::trs(format!(
            "{} · кластер «{}» · остановлено владельцем",
            code(&peer),
            open.job
        )))?;
        check()?;
        bail!("{HALTED}");
    }
    result
}
/// Ждёт, пока отправитель пришлёт следующий шаг. Начатое чтение прервать нельзя, не закрыв
/// соединение, а отправителю нужна причина; поэтому остановка проверяется до чтения.
fn next_step(c: &Channel, granted: &dyn Fn() -> Result<()>) -> Result<()> {
    let began = Instant::now();
    let mut checked = began;
    while !c.peer_disconnected() {
        if checked.elapsed() >= Duration::from_millis(100) {
            checked = Instant::now();
            granted()?;
            ensure!(began.elapsed() < SILENCE, "Отправитель задания не отвечает");
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
/// Части одного сеанса по очереди, пока отправитель не закончит.
#[allow(clippy::too_many_arguments)]
fn parts(
    node: &Node,
    c: &mut Channel,
    open: &Open,
    allowed: &Allowed,
    settings: &BTreeMap<String, String>,
    tmp: &Path,
    seated: &Seated,
    granted: &dyn Fn() -> Result<()>,
) -> Result<Reply> {
    c.read_timeout(SILENCE.as_secs())?;
    c.put(&Reply::Ready)?;
    let mut held: HashMap<u32, PathBuf> = HashMap::new();
    let mut turn = 0u32;
    loop {
        next_step(c, granted)?;
        let (i, input) = match c.get::<Step>(65536)? {
            Step::Idle => continue,
            Step::End => return Ok(Reply::Ok(crate::i18n::tr("Очередь завершена").into())),
            Step::Part { i, input } => (i, input),
        };
        granted()?;
        if let Some(why) = busy(node) {
            c.put(&Reply::Cluster(Answer::Busy(why.into())))?;
            continue;
        }
        ensure!(
            input.is_some() == (allowed.template.input != Input::None),
            "Вход части не подходит шаблону"
        );
        c.put(&Reply::Ready)?;
        let source = match &input {
            None => None,
            Some(b) if b.have => Some(
                held.get(&b.id)
                    .context(crate::i18n::tr("Вход части не найден"))?
                    .clone(),
            ),
            Some(b) => {
                let path = accept(node, c, b, &tmp.join(format!("in-{}", b.id)), granted)?;
                held.insert(b.id, path.clone());
                Some(path)
            }
        };
        node.audit(&crate::i18n::trs(format!(
            "{} · кластер «{}» · часть {i}",
            code(&c.peer),
            open.job
        )))?;
        seated.part(Some(i));
        turn += 1;
        let dir = tmp.join(format!("run-{turn}"));
        fs::create_dir(&dir)?;
        let state = RefCell::new((Instant::now(), &mut *c));
        let mut pulse = || -> Result<()> {
            granted()?;
            let mut s = state.borrow_mut();
            // Отправитель отменил задание или пропал: считать дальше не для кого.
            ensure!(!s.1.peer_disconnected(), "Задание отменено отправителем");
            if s.0.elapsed() >= PULSE {
                s.1.put(&Reply::Alive)?;
                s.0 = Instant::now();
            }
            Ok(())
        };
        let began = Instant::now();
        #[cfg(test)]
        drag(node, &mut pulse)?;
        let run = Run {
            allowed,
            settings,
            input: source.as_deref(),
            dir: &dir,
            i,
            n: open.n,
            timeout: Duration::from_secs(open.timeout.clamp(1, 86400).into()),
        };
        let result = run.start(&mut pulse).and_then(|f| {
            let hash = digest_file(&f.file, &mut pulse)?;
            Ok((f, hash))
        });
        // Ошибка программы не мешает следующим частям, а отзыв и обрыв закрывают сеанс.
        let over = pulse();
        drop(state);
        over?;
        match result {
            Ok((f, sha256)) => {
                let secs = began.elapsed().as_secs_f64();
                let mut file = File::open(&f.file)?;
                let size = file.metadata()?.len();
                c.put(&Reply::Cluster(Answer::Done(Done {
                    size,
                    sha256,
                    code: f.code,
                    secs,
                    tail: f.tail,
                })))?;
                send_file(c, &mut file, size, granted, |_, _| {})?;
            }
            Err(e) => c.put(&Reply::Cluster(Answer::Failed(format!("{e:#}"))))?,
        }
        seated.part(None);
        wipe(&dir);
        if let Some(b) = input.filter(|b| !b.keep) {
            held.remove(&b.id);
            wipe(&tmp.join(format!("in-{}", b.id)));
        }
    }
}
/// Задержка части в тестах, прерываемая как настоящая программа.
#[cfg(test)]
fn drag(node: &Node, stop: &mut dyn FnMut() -> Result<()>) -> Result<()> {
    let end = Instant::now() + Duration::from_millis(node.cluster.delay.load(Ordering::Relaxed));
    while Instant::now() < end {
        stop()?;
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
fn digest_file(path: &Path, pulse: &mut dyn FnMut() -> Result<()>) -> Result<String> {
    let mut f = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 4 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        hash.update(&buf[..n]);
        pulse()?;
    }
}
/// Принимает вход части во временную папку сеанса.
fn accept(
    node: &Node,
    c: &mut Channel,
    b: &Bundle,
    dir: &Path,
    check: &dyn Fn() -> Result<()>,
) -> Result<PathBuf> {
    ensure!(
        (b.folder || b.files == 1) && b.files as usize <= 100_000 && b.bytes <= MAX_FILE,
        "Вход части слишком большой"
    );
    let drive = dir.display().to_string().to_ascii_uppercase();
    if let Some((_, used, total)) = node
        .stats
        .lock()
        .unwrap()
        .disks
        .iter()
        .find(|d| drive.starts_with(&d.0.to_ascii_uppercase()))
    {
        ensure!(
            total.saturating_sub(*used) > b.bytes + (1 << 30),
            "На диске мало места для входа части"
        );
    }
    // Имена приходят от другого ПК: каждая часть пути проверяется, выход из папки невозможен.
    let place = |rel: &str| -> Result<PathBuf> {
        ensure!(!rel.is_empty() && rel.len() < 1000, "Неверное имя файла");
        checked(&format!("{}\\{rel}", dir.display()))
    };
    let name = Path::new(&b.name)
        .file_name()
        .filter(|n| n.to_str() == Some(b.name.as_str()))
        .and_then(|n| n.to_str())
        .context(crate::i18n::tr("Неверное имя файла"))?;
    let root = place(name)?;
    fs::create_dir_all(if b.folder { &root } else { dir })?;
    let mut left = b.bytes;
    let mut folders = vec![];
    for _ in 0..b.files {
        let e: Entry = if b.exact {
            c.get(8192)?
        } else {
            let (rel, size) = c.get(8192)?;
            Entry {
                rel,
                size,
                ..Default::default()
            }
        };
        ensure!(e.size <= left, "Вход части больше объявленного");
        left -= e.size;
        let path = if b.folder {
            place(&format!("{name}\\{}", e.rel))?
        } else {
            root.clone()
        };
        ensure!(path.starts_with(&root), "Неверное имя файла");
        if e.dir {
            ensure!(b.folder && e.size == 0, "Неверное имя файла");
            fs::create_dir_all(&path)?;
            folders.push((path, e));
            continue;
        }
        fs::create_dir_all(path.parent().context(crate::i18n::tr("Нет папки"))?)?;
        let mut f = File::create_new(&path)?;
        receive(c, e.size, |x| Ok(f.write_all(x)?), check)?;
        if b.exact {
            e.stamp(&f)?;
        }
    }
    // Каждый новый файл меняет дату своей папки, поэтому папки — после всех файлов.
    for (path, e) in folders {
        let f = fs::OpenOptions::new()
            .access_mode(0x100) // FILE_WRITE_ATTRIBUTES
            .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS: иначе папку не открыть
            .open(path)?;
        e.stamp(&f)?;
    }
    Ok(root)
}

// ---------------------------------------------------------------- замер каналов

fn reply(c: &mut Channel) -> Result<Reply> {
    match c.get(1 << 20)? {
        Reply::Error(e) => bail!("{e}"),
        v => Ok(v),
    }
}
fn request(node: &Node, p: Peer, ask: Ask) -> Result<Answer> {
    match node.call(p, Request::Cluster(ask), "")? {
        Reply::Cluster(a) => Ok(a),
        _ => bail!("Неожиданный ответ узла"),
    }
}
/// Замер канала до ПК. Старый узел без кластера замеряется приёмом файла с проверкой хеша.
fn probe(node: &Node, p: Peer, bytes: u32) -> Result<Metric> {
    let base = Metric {
        from: node.id.key(),
        to: p.key,
        up: 0.,
        down: 0.,
        rtt: 0.,
        jitter: 0.,
        at: now(),
        approx: false,
    };
    // Короткий заход выбирает объём: медленный Wi-Fi не должен качать 32 МиБ.
    let (short, _) = match exchange(node, p, 1 << 20) {
        Ok(v) => v,
        Err(e) if crate::cas_net::unsupported(&e) => {
            let (up, rtt) = probe_old(node, p)?;
            return Ok(Metric {
                up,
                rtt,
                approx: true,
                ..base
            });
        }
        Err(e) => return Err(e),
    };
    let size = (short.up.min(short.down) as u64).clamp(1 << 20, bytes.max(1 << 20).into()) as u32;
    let (link, jitter) = exchange(node, p, size)?;
    Ok(Metric {
        up: link.up,
        down: link.down,
        rtt: link.rtt,
        jitter,
        ..base
    })
}
fn exchange(node: &Node, p: Peer, bytes: u32) -> Result<(Link, f64)> {
    let mut c = node.id.connect(p.addr, p.key)?;
    c.read_timeout(30)?;
    c.put(&Request::Cluster(Ask::Probe(bytes)))?;
    ensure!(
        matches!(reply(&mut c)?, Reply::Ready),
        "Неожиданный ответ узла"
    );
    let mut times = vec![];
    for _ in 0..PINGS {
        let t = Instant::now();
        c.send(&[7; 16])?;
        c.recv()?;
        times.push(t.elapsed().as_secs_f64());
    }
    times.sort_by(f64::total_cmp);
    let rtt = times[times.len() / 2];
    let speed = |t: Instant| f64::from(bytes) / (t.elapsed().as_secs_f64() - rtt).max(1e-4);
    let t = Instant::now();
    flood(&mut c, bytes, &|| Ok(()))?;
    ensure!(
        matches!(reply(&mut c)?, Reply::Ready),
        "Неожиданный ответ узла"
    );
    let up = speed(t);
    let t = Instant::now();
    receive(&mut c, bytes.into(), |_| Ok(()), || Ok(()))?;
    let down = speed(t);
    reply(&mut c)?;
    Ok((Link { up, down, rtt }, times[times.len() - 1] - times[0]))
}
fn probe_old(node: &Node, p: Peer) -> Result<(f64, f64)> {
    let size = 8usize << 20;
    let mut f = tempfile::Builder::new()
        .prefix("probe-")
        .tempfile_in(&node.profile)?;
    let block = filler();
    let mut left = size;
    while left > 0 {
        let n = left.min(block.len());
        f.write_all(&block[..n])?;
        left -= n;
    }
    f.as_file().sync_all()?;
    let path = f.path().canonicalize()?.display().to_string();
    let path = path.trim_start_matches(r"\\?\");
    let want = crate::cluster_tools::sha256(Path::new(path))?;
    let t = Instant::now();
    node.id.connect(p.addr, p.key)?;
    // Соединение с рукопожатием — это три обмена.
    let rtt = t.elapsed().as_secs_f64() / 3.;
    let t = Instant::now();
    let job = crate::actions::Job::Sha256;
    let Reply::Ok(hash) = node.call(p, Request::Compute(job, size as u64), path)? else {
        bail!("Неожиданный ответ узла")
    };
    ensure!(hash == want, "Результаты различаются");
    Ok((size as f64 / t.elapsed().as_secs_f64().max(1e-4), rtt))
}
/// Замеряет каналы от этого ПК до остальных и, где они сопряжены друг с другом, между ними.
/// Замеры идут по одному: одновременные делили бы один и тот же канал. Возвращает список
/// ПК, до которых замер не удался, с причинами.
pub fn measure(node: &Node) -> Result<Vec<String>> {
    let _flag = Flag::raise(&node.cluster.measuring)?;
    let peers = node.cluster_peers();
    ensure!(!peers.is_empty(), "Нет ПК с полным доступом");
    let mut notes = vec![];
    let mut alive = vec![];
    for (p, name) in &peers {
        match probe(node, *p, PROBE_MAX) {
            Ok(m) => {
                node.cluster.store(m);
                alive.push((*p, name));
            }
            Err(e) => {
                let why = crate::i18n::trs(format!("{e:#}"));
                notes.push(format!("{name}: {why}"));
            }
        }
    }
    let mut done = HashSet::new();
    for (b, _) in &alive {
        // Старый узел о своих связях не рассказывает — это не ошибка.
        let Ok(Answer::Mesh(keys)) = request(node, *b, Ask::Mesh) else {
            continue;
        };
        for (c, _) in &alive {
            if c.key == b.key || !keys.contains(&c.key) || done.contains(&(c.key, b.key)) {
                continue;
            }
            if let Ok(Answer::Probe(m)) = request(node, *b, Ask::ProbePeer(c.key, PROBE_MAX)) {
                // Чей это замер, решает запрос, а не ответ узла.
                node.cluster.store(Metric {
                    from: b.key,
                    to: c.key,
                    at: now(),
                    ..m
                });
                done.insert((b.key, c.key));
            }
        }
    }
    Ok(notes)
}

// ---------------------------------------------------------------- задание

/// Файл задания (JSON).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    /// Имя готового или разрешённого на этом ПК шаблона.
    pub template: String,
    /// Собственный шаблон вместо имени.
    pub tool: Option<Template>,
    /// Файлы или папки; в последней части пути можно `*` и `?`.
    pub inputs: Vec<String>,
    /// Части по номерам: кадры или группы тестов. 0 — по одной части на вход.
    pub count: u32,
    pub first: u32,
    pub out_dir: String,
    pub params: BTreeMap<String, Value>,
    pub needs: Needs,
    pub timeout_sec: u32,
    pub retries: u32,
    /// Имена или коды ПК, `local` — этот; пусто — все.
    pub devices: Vec<String>,
    /// Сколько задание может передать по сети; 0 — без предела.
    pub budget_mib: u64,
    /// Повторять затянувшуюся часть на свободном ПК.
    pub duplicate: bool,
    /// Не считать заново части, результат которых уже есть в папке.
    pub resume: bool,
    /// Спросить владельцев ПК, где шаблон не разрешён заранее.
    pub ask: bool,
}
impl Default for Spec {
    fn default() -> Self {
        Self {
            name: String::new(),
            template: String::new(),
            tool: None,
            inputs: vec![],
            count: 0,
            first: 1,
            out_dir: String::new(),
            params: BTreeMap::new(),
            needs: Needs::default(),
            timeout_sec: 3600,
            retries: 2,
            devices: vec![],
            budget_mib: 0,
            duplicate: true,
            resume: false,
            ask: false,
        }
    }
}
struct Part {
    i: u32,
    input: Option<usize>,
    name: String,
}
struct Source {
    path: PathBuf,
    /// Сам вход и всё внутри него; у файла — одна запись.
    entries: Vec<Entry>,
    bytes: u64,
}
#[derive(Clone)]
struct Seat {
    peer: Option<Peer>,
    allowed: Option<Allowed>,
    /// Постоянного разрешения нет: программа запускается только с согласия на это задание.
    once: bool,
    /// ПК принимает даты, атрибуты и пустые папки.
    exact: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct PartResult {
    pub file: String,
    pub pc: String,
    pub sha256: String,
    pub code: i32,
    pub secs: f64,
}
struct JobState {
    queue: Queue,
    notes: Vec<String>,
    results: Vec<Option<PartResult>>,
    /// Когда исход стал известен. Дальше остаётся только закрыть сеансы.
    ended: Option<f64>,
    finished: Option<f64>,
}
pub struct Job {
    pub id: u64,
    pub name: String,
    pub out: PathBuf,
    template: Template,
    settings: BTreeMap<String, String>,
    needs: Needs,
    timeout: u32,
    ask: bool,
    n: u32,
    parts: Vec<Part>,
    inputs: Vec<Source>,
    shared: bool,
    seats: Vec<Seat>,
    skipped: usize,
    cancel: Arc<CancelToken>,
    /// Исход известен: чужих ответов больше никто не ждёт.
    over: Arc<CancelToken>,
    clock: Instant,
    state: Mutex<JobState>,
}
#[derive(Clone, Debug, Serialize)]
pub struct PcRow {
    pub name: String,
    pub local: bool,
    #[serde(flatten)]
    pub tally: Tally,
    /// Почему ПК сейчас не работает.
    pub away: Option<String>,
}
/// Состояние задания для окна, API и инструментов агента.
#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub id: u64,
    pub name: String,
    pub template: String,
    /// running, done, failed, cancelled
    pub state: &'static str,
    pub total: usize,
    pub done: usize,
    pub running: usize,
    /// Результаты уже были в папке до запуска.
    pub skipped: usize,
    /// Части с ненулевым кодом выхода, у которых результат есть: например, упавшие тесты.
    pub with_errors: usize,
    /// Готовые раньше результаты, про которые не известно, прошли ли в них тесты: имя файла
    /// об этом не говорит.
    pub unchecked: usize,
    /// Группы, которым не досталось ни одного теста.
    pub empty: usize,
    pub elapsed_sec: f64,
    pub eta_sec: Option<f64>,
    /// ПК, который справился бы быстрее остальных один, и его расчётное время.
    pub best_single: Option<(String, f64)>,
    /// Во сколько раз вместе быстрее, чем на лучшем одном ПК. Расчёт по скоростям,
    /// измеренным в этом задании, а не отдельный запуск.
    pub speedup_estimate: Option<f64>,
    pub pcs: Vec<PcRow>,
    pub notes: Vec<String>,
    pub out_dir: String,
}

impl Snapshot {
    /// Все части готовы, и ни одна программа не сообщила об ошибке.
    pub fn clean(&self) -> bool {
        self.state == "done" && self.with_errors == 0 && self.unchecked == 0 && !self.nothing()
    }
    fn nothing(&self) -> bool {
        self.empty > 0 && self.empty == self.total && self.skipped == 0
    }
    /// Исход для человека: упавшие тесты — готовый результат, но не успех.
    pub fn outcome(&self) -> &'static str {
        match self.state {
            "done" if self.with_errors > 0 => crate::i18n::tr("готово, но есть ошибки"),
            "done" if self.nothing() => crate::i18n::tr("готово, но тестов не нашлось"),
            "done" if self.unchecked > 0 => {
                crate::i18n::tr("готово, но прежние результаты не проверены")
            }
            state => state_name(state),
        }
    }
}

/// Проверенное задание, готовое к запуску.
pub struct Prepared(Job);
impl Prepared {
    pub fn parts(&self) -> usize {
        self.0.parts.len()
    }
    pub fn pcs(&self) -> Vec<String> {
        let g = self.0.state.lock().unwrap();
        let mut names: Vec<_> = (0..g.queue.len_workers())
            .map(|w| g.queue.worker(w).name.clone())
            .collect();
        names.dedup();
        names
    }
    /// Кто не участвует и почему, какие входы пропущены.
    pub fn notes(&self) -> Vec<String> {
        self.0.state.lock().unwrap().notes.clone()
    }
    /// Что запустится на этом ПК без заранее выданного разрешения. Название и пояснение
    /// шаблона пришли вместе с заданием, поэтому согласие даётся на саму команду.
    pub fn command(&self) -> Option<String> {
        let mut seats = self.0.seats.iter().filter(|s| s.once);
        let allowed = seats.find_map(|s| s.allowed.as_ref())?;
        let mut lines = vec![allowed.command(&self.0.settings)];
        lines.extend(self.0.surroundings());
        Some(lines.join("\n"))
    }
}

/// Подходит ли имя под образец с `*` и `?` без учёта регистра.
fn wild(pattern: &[char], name: &[char]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some('*'), _) => {
            wild(&pattern[1..], name) || (!name.is_empty() && wild(pattern, &name[1..]))
        }
        (Some('?'), Some(_)) => wild(&pattern[1..], &name[1..]),
        (Some(a), Some(b)) if a == b => wild(&pattern[1..], &name[1..]),
        _ => false,
    }
}
fn expand(pattern: &str, folder: bool) -> Result<Vec<PathBuf>> {
    let (dir, last) = pattern
        .rsplit_once('\\')
        .context(crate::i18n::tr("Нужен локальный путь с буквой диска"))?;
    if !last.contains(['*', '?']) {
        return Ok(vec![checked(pattern)?]);
    }
    let lower = |s: &str| s.to_lowercase().chars().collect::<Vec<_>>();
    // Подряд идущие звёздочки ничего не добавляют, но перебор с ними экспоненциальный.
    let mut want = lower(last);
    want.dedup_by(|a, b| *a == '*' && *b == '*');
    ensure!(
        want.iter().filter(|c| **c == '*').count() <= 4,
        "Слишком сложный образец имени"
    );
    let mut found = vec![];
    for e in fs::read_dir(checked(&format!("{dir}\\"))?)? {
        let e = e?;
        let meta = e.metadata()?;
        if meta.is_dir() == folder
            && meta.file_attributes() & 0x400 == 0
            && wild(&want, &lower(&e.file_name().to_string_lossy()))
        {
            found.push(checked(&e.path().display().to_string())?);
        }
    }
    found.sort();
    ensure!(!found.is_empty(), "Ничего не найдено: {pattern}");
    Ok(found)
}
fn walk(root: &Path) -> Result<Vec<Entry>> {
    let mut out = vec![Entry::new("", &root.metadata()?)];
    let mut stack = vec![root.to_owned()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(dir)? {
            let e = e?;
            let meta = e.metadata()?;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "Переход через reparse point запрещён"
            );
            let path = e.path();
            let rel = path
                .strip_prefix(root)?
                .to_str()
                .context(crate::i18n::tr("Неверное имя файла"))?;
            out.push(Entry::new(rel, &meta));
            if meta.is_dir() {
                stack.push(path);
            }
            ensure!(out.len() <= 100_000, "Слишком много записей");
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

/// Назван ли ПК именем, кодом или словом `local`.
fn is_pc(text: &str, name: &str, key: &Key, local: bool) -> bool {
    text.eq_ignore_ascii_case(name)
        || text.eq_ignore_ascii_case(&code(key))
        || (local && text.eq_ignore_ascii_case("local"))
}

impl Spec {
    pub fn parse(text: &str) -> Result<Self> {
        serde_json::from_str(text).context(crate::i18n::tr("Файл задания не разобран"))
    }
    fn pick(&self, node: &Node) -> Result<Template> {
        let t = match &self.tool {
            Some(t) => t.clone(),
            None => node
                .cluster_tools()
                .into_iter()
                .map(|a| a.template)
                .chain(builtin())
                .find(|t| t.id == self.template)
                .with_context(|| crate::i18n::trs(format!("Нет шаблона {}", self.template)))?,
        };
        t.validate()?;
        Ok(t)
    }
    fn settings(&self) -> Result<BTreeMap<String, String>> {
        self.params
            .iter()
            .map(|(k, v)| {
                let v = match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => bail!("Настройка {k} должна быть строкой или числом"),
                };
                Ok((k.clone(), v))
            })
            .collect()
    }
    fn wants(&self, name: &str, key: &Key, local: bool) -> bool {
        self.devices.is_empty() || self.devices.iter().any(|d| is_pc(d, name, key, local))
    }
    /// Части задания с именами результатов и отдельно части, результат которых уже есть.
    fn plan(&self, t: &Template, out: &Path) -> Result<(Vec<Source>, Vec<Part>, Vec<Part>)> {
        let mut sources: Vec<Source> = vec![];
        let mut known = HashSet::new();
        for p in &self.inputs {
            for path in expand(p.trim().trim_matches('"'), t.input == Input::Folder)? {
                // Один файл, попавший под два образца, — это одна часть.
                if !known.insert(path.display().to_string().to_lowercase()) {
                    continue;
                }
                let meta = path.metadata()?;
                ensure!(
                    meta.is_dir() == (t.input == Input::Folder),
                    "Вход не подходит шаблону: {}",
                    path.display()
                );
                let entries = if meta.is_dir() {
                    walk(&path)?
                } else {
                    vec![Entry::new("", &meta)]
                };
                let bytes = entries.iter().map(|e| e.size).sum();
                ensure!(bytes <= MAX_FILE, "Вход части слишком большой");
                sources.push(Source {
                    path,
                    entries,
                    bytes,
                });
                ensure!(sources.len() <= MAX_PARTS, "От 1 до 10000 частей");
            }
        }
        ensure!(
            sources.is_empty() == (t.input == Input::None),
            "{}",
            if t.input == Input::None {
                crate::i18n::tr("Этому шаблону входные файлы не нужны")
            } else {
                crate::i18n::tr("Укажите входные файлы или папки")
            }
        );
        let stem = |p: &Path| -> String {
            let name = if p.is_dir() {
                p.file_name()
            } else {
                p.file_stem()
            };
            name.map_or("part".into(), |s| s.to_string_lossy().into_owned())
        };
        let mut parts = vec![];
        if self.count > 0 {
            ensure!(
                sources.len() <= 1,
                "Номера частей работают с одним входом или без него"
            );
            ensure!(
                self.count as usize <= MAX_PARTS && self.first.checked_add(self.count).is_some(),
                "От 1 до 10000 частей"
            );
            let base = sources
                .first()
                .map_or_else(|| t.id.clone(), |s| stem(&s.path));
            for i in self.first..self.first + self.count {
                parts.push(Part {
                    i,
                    input: (!sources.is_empty()).then_some(0),
                    name: format!("{base}-{i:06}.{}", t.ext),
                });
            }
        } else {
            ensure!(!sources.is_empty(), "Укажите число частей");
            let mut same: HashMap<String, usize> = HashMap::new();
            for s in &sources {
                *same.entry(stem(&s.path).to_lowercase()).or_default() += 1;
            }
            let mut used = HashSet::new();
            for (k, s) in sources.iter().enumerate() {
                let mut name = stem(&s.path);
                // Имя не зависит от соседей и порядка: иначе с `resume` новый вход получил бы
                // имя уже готового чужого результата и был бы молча пропущен.
                if same[&name.to_lowercase()] > 1 {
                    let path = s.path.display().to_string().to_lowercase();
                    let hash = format!("{:x}", Sha256::digest(path));
                    name = format!("{name}-{}", &hash[..8]);
                }
                let name = format!("{name}.{}", t.ext);
                ensure!(used.insert(name.to_lowercase()), "Одинаковые имена входов");
                parts.push(Part {
                    i: k as u32 + 1,
                    input: Some(k),
                    name,
                });
            }
        }
        let (ready, parts): (Vec<_>, Vec<_>) =
            parts.into_iter().partition(|p| out.join(&p.name).exists());
        if let Some(p) = ready.first().filter(|_| !self.resume) {
            bail!("Файл уже есть в папке результата: {}", p.name);
        }
        ensure!(!parts.is_empty(), "Все результаты уже есть");
        Ok((sources, parts, ready))
    }
}

/// Короткий замер, если канал до ПК давно или никогда не меряли: по нему очередь решает,
/// стоит ли вообще что-то туда отправлять. Неудача не мешает заданию.
fn fresh_link(node: &Node, p: Peer) {
    let known = node.cluster.metric(&node.id.key(), &p.key);
    if known.is_none_or(|m| m.age() > 86400)
        && let Ok(m) = probe(node, p, 4 << 20)
    {
        node.cluster.store(m);
    }
}

/// Начало списка и сколько в нём ещё.
fn first_of(all: &[String]) -> String {
    let mut s = all[..all.len().min(SHOWN)].join("; ");
    if all.len() > SHOWN {
        s.push_str("; ");
        s.push_str(&crate::i18n::trs(format!("и ещё {}", all.len() - SHOWN)));
    }
    s
}

/// Проверяет задание и узнаёт, какие ПК могут его выполнять. Ничего не запускает.
pub fn prepare(node: &Arc<Node>, spec: &Spec) -> Result<Prepared> {
    let template = spec.pick(node)?;
    let settings = template.settings(&spec.settings()?)?;
    let out = checked(spec.out_dir.trim().trim_matches('"'))?;
    ensure!(
        out.is_dir() || (!out.exists() && out.parent().is_some_and(Path::is_dir)),
        "Укажите папку результата; создаётся только последняя папка пути"
    );
    let (inputs, parts, ready) = spec.plan(&template, &out)?;
    let shared = spec.count > 0 && !inputs.is_empty();
    let digest = template.digest();

    let mut notes = vec![];
    // Пропуск решает имя результата, поэтому владелец видит, какие входы сочтены готовыми.
    let same: Vec<String> = ready
        .iter()
        .filter_map(|p| Some(format!("{} → {}", inputs[p.input?].path.display(), p.name)))
        .collect();
    if !same.is_empty() && !shared {
        notes.push(crate::i18n::trs(format!(
            "Уже готово, пропущено: {}",
            first_of(&same)
        )));
    }
    // Имя, исполнитель, места, показатели.
    let mut crew: Vec<(String, Seat, u32, Option<Stats>)> = vec![];
    let this = crate::i18n::tr("Этот ПК").to_owned();
    if spec.wants(&node.name, &node.id.key(), true) {
        let machine = node.machine();
        let standing = node.cluster_allowed(&digest);
        let once = standing.is_none();
        let allowed = match standing {
            Some(a) => a.ready().map(|_| a),
            // Задание запускает владелец этого ПК, и разрешение нужно только на один раз.
            None if spec.ask && template.site.is_empty() => {
                Allowed::new(template.clone(), "", BTreeMap::new())
            }
            None => Err(anyhow::anyhow!("шаблон не разрешён на этом ПК")),
        }
        .and_then(|a| machine.fits(&template, &spec.needs).map(|()| a));
        match allowed {
            Ok(a) => crew.push((
                this,
                Seat {
                    peer: None,
                    allowed: Some(a),
                    once,
                    exact: true,
                },
                machine.seats(&template, &spec.needs),
                Some(node.stats.lock().unwrap().clone()),
            )),
            Err(e) => notes.push(crate::i18n::trs(format!("{this} пропущен · {e:#}"))),
        }
    }
    let mut peers = node.cluster_peers();
    // Опечатка в имени не должна молча оставить задание без одного из ПК.
    for d in &spec.devices {
        ensure!(
            is_pc(d, &node.name, &node.id.key(), true)
                || peers.iter().any(|(p, name)| is_pc(d, name, &p.key, false)),
            "Нет ПК с полным доступом: {d}"
        );
    }
    peers.retain(|(p, name)| spec.wants(name, &p.key, false));
    let asked: Vec<_> = thread::scope(|scope| {
        let all: Vec<_> = peers
            .iter()
            .map(|(p, _)| {
                scope.spawn(|| {
                    let Answer::Tools(m) = request(node, *p, Ask::Tools)? else {
                        bail!("Неожиданный ответ узла")
                    };
                    ensure!(
                        m.allowed.contains(&digest) || (spec.ask && template.site.is_empty()),
                        "шаблон не разрешён на этом ПК"
                    );
                    m.fits(&template, &spec.needs)?;
                    let stats = match node.call(*p, Request::Monitor, "") {
                        Ok(Reply::Stats(s)) => Some(s),
                        _ => None,
                    };
                    Ok((m, stats))
                })
            })
            .collect();
        all.into_iter()
            .map(|h| h.join().unwrap_or_else(|_| bail!("Ошибка потока")))
            .collect()
    });
    for ((peer, name), r) in peers.into_iter().zip(asked) {
        match r {
            Ok((m, stats)) => {
                // По одному: одновременные замеры поделили бы канал этого ПК.
                fresh_link(node, peer);
                // Каждый сеанс спросил бы владельца отдельно: достаточно одного.
                let once = !m.allowed.contains(&digest);
                let seats = if once {
                    1
                } else {
                    m.seats(&template, &spec.needs)
                };
                if template.input == Input::Folder && !m.exact {
                    notes.push(crate::i18n::trs(format!(
                        "{name} · прежняя версия OnePC: папки попадут туда без дат, атрибутов и пустых подпапок"
                    )));
                }
                let seat = Seat {
                    peer: Some(peer),
                    allowed: None,
                    once,
                    exact: m.exact,
                };
                crew.push((name, seat, seats, stats));
            }
            Err(e) => notes.push(crate::i18n::trs(format!("{name} пропущен · {e:#}"))),
        }
    }
    ensure!(
        !crew.is_empty(),
        "Ни один ПК не может выполнить задание\n{}",
        notes.join("\n")
    );

    let relative = if template.nvidia {
        // Скорость процессора ничего не говорит о видеокарте.
        vec![None; crew.len()]
    } else {
        priors(&crew.iter().map(|c| c.3.clone()).collect::<Vec<_>>())
    };
    let mut workers = vec![];
    let mut seats = vec![];
    for (pc, ((name, seat, count, _), prior)) in crew.into_iter().zip(relative).enumerate() {
        for _ in 0..count {
            workers.push(Worker {
                name: name.clone(),
                pc,
                local: seat.peer.is_none(),
                link: seat.peer.and_then(|p| node.cluster.link(&p.key)),
                prior: prior.map(|p| p / f64::from(count)),
                rate: None,
            });
            seats.push(seat.clone());
        }
    }
    let pieces = parts
        .iter()
        .map(|p| {
            let bytes = p.input.map_or(0, |k| inputs[k].bytes);
            Piece {
                // Номерные части считаются одинаковыми, файлы — по размеру.
                work: if spec.count > 0 {
                    1.
                } else {
                    bytes.max(1) as f64
                },
                input: if shared { 0 } else { bytes },
                output: None,
            }
        })
        .collect();
    let queue = Queue::new(pieces, workers)
        .shared(if shared { inputs[0].bytes } else { 0 })
        .budget((spec.budget_mib > 0).then(|| spec.budget_mib.saturating_mul(1 << 20)))
        .retries(spec.retries.min(20))
        .duplicate(spec.duplicate);
    let name = title(&spec.name);
    Ok(Prepared(Job {
        id: node.cluster.next.fetch_add(1, Ordering::Relaxed),
        name: if name.is_empty() {
            template.id.clone()
        } else {
            name
        },
        out,
        n: if spec.count > 0 {
            spec.count
        } else {
            (parts.len() + ready.len()) as u32
        },
        settings,
        needs: spec.needs,
        timeout: spec.timeout_sec.clamp(1, 86400),
        ask: spec.ask,
        shared,
        seats,
        skipped: ready.len(),
        cancel: CancelToken::new(),
        over: CancelToken::new(),
        clock: Instant::now(),
        state: Mutex::new(JobState {
            queue,
            notes,
            results: parts.iter().map(|_| None).collect(),
            ended: None,
            finished: None,
        }),
        template,
        parts,
        inputs,
    }))
}

/// Запускает подготовленное задание и сразу возвращает его.
pub fn start(node: &Arc<Node>, prepared: Prepared) -> Result<Arc<Job>> {
    launch(node, prepared, None)
}
/// `asked` — задание запустило приложение или агент: пока оно идёт, видна плашка, а
/// Ctrl+Alt+F8 и остановка самого агента его отменяют.
fn launch(
    node: &Arc<Node>,
    prepared: Prepared,
    asked: Option<&Arc<CancelToken>>,
) -> Result<Arc<Job>> {
    let mut job = prepared.0;
    ensure!(!node.stopped(), "Узел остановлен");
    if !job.out.exists() {
        fs::create_dir(&job.out)?;
    }
    // Рядом с результатами: готовый файл становится на место одним переименованием.
    let staging = tempfile::Builder::new()
        .prefix(".onepc-job-")
        .tempdir_in(&job.out)?;
    job.clock = Instant::now();
    let job = Arc::new(job);
    {
        let mut jobs = node.cluster.jobs.lock().unwrap();
        // Старые законченные задания уступают место новым.
        while jobs.len() >= 20 {
            let Some(k) = jobs.iter().position(|j| !j.running()) else {
                bail!("Слишком много заданий одновременно")
            };
            jobs.remove(k);
        }
        jobs.push(job.clone());
    }
    node.audit(&crate::i18n::trs(format!(
        "Кластер · задание «{}» · {} частей · шаблон {}",
        job.name,
        job.parts.len(),
        job.template.id
    )))?;
    let guards = asked.map(|agent| {
        let banner = node.agent.begin_cluster_run(
            &crate::i18n::trs(format!("Кластер · «{}»", job.name)),
            job.cancel.clone(),
        );
        let own = job.cancel.clone();
        (banner, agent.register(move || own.cancel()))
    });
    let (node, run) = (node.clone(), job.clone());
    thread::spawn(move || {
        let _guards = guards;
        thread::scope(|scope| {
            for w in 0..run.seats.len() {
                let (node, run, staging) = (&node, &run, staging.path());
                scope.spawn(move || run.work(node, w, staging));
            }
        });
        // Сначала уборка: «готово» означает, что в папке остались только результаты.
        drop(staging);
        run.finish(&node);
    });
    Ok(job)
}
/// Запуск по просьбе приложения: владелец этого ПК подтверждает его тем же запросом, что и
/// запуск программы, — независимо от режима доступа агента.
pub fn submit_asked(node: &Arc<Node>, who: &str, spec: &Spec) -> Result<Arc<Job>> {
    submit_run(node, who, spec, &CancelToken::new())
}
/// `agent` — работа агента, который просит о задании. Её остановка снимает вопрос владельцу и
/// отменяет уже начатое задание.
pub fn submit_run(
    node: &Arc<Node>,
    who: &str,
    spec: &Spec,
    agent: &Arc<CancelToken>,
) -> Result<Arc<Job>> {
    let live = || {
        ensure!(!agent.is_stopped(), "Остановлено пользователем");
        Ok(())
    };
    let p = prepare(node, spec)?;
    live()?;
    let mut lines = vec![crate::i18n::trs(format!(
        "{who} · задание кластера «{}» · частей {} · ПК: {} · результат в {}",
        p.0.name,
        p.parts(),
        p.pcs().join(", "),
        p.0.out.display()
    ))];
    if let Some(a) = p.0.seats.iter().find_map(|s| s.allowed.as_ref()) {
        lines.push(crate::i18n::trs(format!("Программа: {}", a.exe)));
    }
    lines.extend(p.0.surroundings());
    let mut args = p.0.template.args.clone();
    args.extend(p.0.settings.iter().map(|(k, v)| format!("{{{k}}}={v}")));
    let run = Request::Run(p.0.template.program.clone(), args);
    let answer = ask_while(node, node.id.key(), lines.join("\n"), &run, &|| {
        !agent.is_stopped()
    });
    // Ответ мог прийти одновременно с остановкой.
    live()?;
    answer?;
    launch(node, p, Some(agent))
}

/// Почему попытка не дала результата.
enum Halt {
    /// Программа не справилась или результат повреждён.
    Tool(String),
    /// ПК временно занят.
    Busy(String),
    /// Связь пропала; можно подключиться снова.
    Lost(anyhow::Error),
    /// ПК отказал: повторять бесполезно.
    Refused(String),
    /// Часть уже сделал другой ПК или задание отменено.
    Late,
}
/// Открытый сеанс на другом ПК.
struct Line {
    c: Channel,
    sent: HashSet<u32>,
    exact: bool,
    _guard: CancelGuard,
}
struct Outcoming {
    file: PathBuf,
    sha256: String,
    code: i32,
    secs: f64,
    tail: String,
}

impl Job {
    fn now(&self) -> f64 {
        self.clock.elapsed().as_secs_f64()
    }
    pub fn running(&self) -> bool {
        self.state.lock().unwrap().finished.is_none()
    }
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    fn note(&self, text: String) {
        let mut g = self.state.lock().unwrap();
        if g.notes.last() != Some(&text) && g.notes.len() < 500 {
            g.notes.push(text);
        }
    }
    fn stopped(&self, node: &Node) -> bool {
        self.cancel.is_stopped() || node.stopped()
    }
    /// Рабочая папка и входы — то, чего не видно в самой команде.
    fn surroundings(&self) -> Vec<String> {
        let mut lines = vec![];
        let here = self.seats.iter().find_map(|s| s.allowed.as_ref());
        let folder = match here {
            Some(a) => a.folder(&self.settings),
            None => Some(self.template.cwd.clone()).filter(|d| !d.is_empty()),
        };
        lines.extend(folder.map(|d| folder_text(&d)));
        let mut used: Vec<usize> = self.parts.iter().filter_map(|p| p.input).collect();
        used.dedup();
        let used: Vec<String> = used
            .iter()
            .map(|&k| self.inputs[k].path.display().to_string())
            .collect();
        if !used.is_empty() {
            lines.push(crate::i18n::trs(format!(
                "Входы ({}): {}",
                used.len(),
                first_of(&used)
            )));
        }
        lines
    }
    /// Если задание закончено или провалено, запоминает время и закрывает соединения, по
    /// которым ещё ждут ответа: владелец другого ПК мог отойти, а его часть уже готова.
    fn settle(&self) {
        {
            let now = self.now();
            let mut g = self.state.lock().unwrap();
            if !g.queue.finished() && g.queue.failed().is_none() {
                return;
            }
            g.ended.get_or_insert(now);
        }
        self.over.cancel();
    }
    fn live(&self, node: &Node, index: usize, attempt: u64) -> Result<()> {
        ensure!(!self.stopped(node), "Задание отменено");
        let g = self.state.lock().unwrap();
        ensure!(
            g.queue.failed().is_none() && g.queue.current(index, attempt),
            "Часть уже готова"
        );
        Ok(())
    }

    /// Работа одного исполнителя до конца задания.
    fn work(&self, node: &Arc<Node>, w: usize, staging: &Path) {
        let seat = &self.seats[w];
        let name = self.state.lock().unwrap().queue.worker(w).name.clone();
        let mut line: Option<Line> = None;
        let mut failures = 0;
        let mut quiet = Instant::now();
        // Возвращает false, если задание закончилось раньше.
        let pause = |time: Duration| {
            let end = Instant::now() + time;
            while Instant::now() < end {
                if self.over.is_stopped() || self.stopped(node) {
                    return false;
                }
                thread::sleep(Duration::from_millis(50));
            }
            true
        };
        let away = |why: &str| {
            self.state.lock().unwrap().queue.lost(w, why);
        };
        let rest = |why: &str| {
            let now = self.now();
            self.state.lock().unwrap().queue.pause(w, why, now);
        };
        while !self.stopped(node) && !self.over.is_stopped() {
            if seat.peer.is_none()
                && let Some(why) = busy(node)
            {
                rest(why);
                self.note(crate::i18n::trs(format!("{name} ждёт · {why}")));
                if !pause(Duration::from_secs(5)) {
                    break;
                }
                self.state.lock().unwrap().queue.revive(w);
                continue;
            }
            // Сеанс открывается до первой части: владелец другого ПК может думать над
            // запросом, и часть не должна ждать его ответа.
            if let Some(p) = seat.peer
                && line.is_none()
            {
                away(crate::i18n::tr("подключение"));
                match self.open(node, p, seat.exact) {
                    Ok(l) => {
                        line = Some(l);
                        quiet = Instant::now();
                        self.state.lock().unwrap().queue.revive(w);
                    }
                    Err(halt) => {
                        failures += 1;
                        let (text, last) = match halt {
                            Halt::Refused(e) => (e, true),
                            Halt::Lost(e) => (format!("{e:#}"), failures > 3),
                            _ => (String::new(), true),
                        };
                        if self.stopped(node) || self.over.is_stopped() {
                            break;
                        }
                        away(&text);
                        self.note(crate::i18n::trs(format!("{name} отключён · {text}")));
                        if last || !pause(RECONNECT) {
                            break;
                        }
                        continue;
                    }
                }
            }
            let take = self.state.lock().unwrap().queue.take(w, self.now());
            let (index, attempt) = match take {
                Take::Stop => {
                    self.settle();
                    break;
                }
                Take::Wait => {
                    if let Some(l) = &mut line
                        && quiet.elapsed().as_secs() >= 20
                    {
                        quiet = Instant::now();
                        if l.c.put(&Step::Idle).is_err() {
                            line = None;
                        }
                    }
                    thread::sleep(Duration::from_millis(30));
                    continue;
                }
                Take::Piece {
                    index,
                    attempt,
                    duplicate,
                } => {
                    if duplicate {
                        self.note(crate::i18n::trs(format!(
                            "Часть {} затянулась, её повторяет {name}",
                            self.parts[index].i
                        )));
                    }
                    (index, attempt)
                }
            };
            let part = &self.parts[index];
            let dir = staging.join(format!("{index}-{attempt}"));
            let mut sample = Sample::default();
            let result = fs::create_dir(&dir)
                .map_err(|e| Halt::Tool(e.to_string()))
                .and_then(|()| match &mut line {
                    None => self.local(node, seat, index, attempt, &dir, &mut sample),
                    Some(l) => self.remote(node, l, index, attempt, &dir, &mut sample),
                });
            quiet = Instant::now();
            if result.is_err() {
                self.state.lock().unwrap().queue.charge(w, &sample);
            }
            match result {
                Ok(out) => {
                    failures = 0;
                    self.publish(index, attempt, w, &name, out, sample);
                    self.settle();
                }
                Err(Halt::Late) => {
                    // Чужая попытка уже выиграла; сеанс с оборванной частью не продолжить.
                    line = None;
                    self.state.lock().unwrap().queue.put_back(index, attempt);
                }
                Err(Halt::Tool(e)) => {
                    let i = part.i;
                    let outcome = self.state.lock().unwrap().queue.fail(index, attempt, w, &e);
                    if outcome != Outcome::Stale {
                        self.note(crate::i18n::trs(format!(
                            "{name} · часть {i} · ошибка · {e}"
                        )));
                    }
                    self.settle();
                }
                Err(Halt::Busy(why)) => {
                    self.state.lock().unwrap().queue.put_back(index, attempt);
                    rest(&why);
                    self.note(crate::i18n::trs(format!("{name} ждёт · {why}")));
                    if !pause(Duration::from_secs(20)) {
                        break;
                    }
                    self.state.lock().unwrap().queue.revive(w);
                }
                Err(halt @ (Halt::Lost(_) | Halt::Refused(_))) => {
                    let (e, refused) = match halt {
                        Halt::Lost(e) => (format!("{e:#}"), false),
                        Halt::Refused(e) => (e, true),
                        _ => unreachable!(),
                    };
                    if self.stopped(node) || self.over.is_stopped() {
                        break;
                    }
                    line = None;
                    failures += 1;
                    away(&e);
                    self.note(crate::i18n::trs(format!(
                        "{name} отключён · часть {} возвращена в очередь · {e}",
                        part.i
                    )));
                    if refused || failures > 3 || !pause(RECONNECT) {
                        break;
                    }
                }
            }
            let _ = fs::remove_dir_all(&dir);
        }
        // Остальные больше не ждут, что этот ПК вернётся и возьмёт их неудачные части.
        self.state.lock().unwrap().queue.leave(w);
        if let Some(mut l) = line {
            let _ = l.c.put(&Step::End);
        }
    }

    fn open(&self, node: &Node, p: Peer, exact: bool) -> std::result::Result<Line, Halt> {
        let ask = Request::Cluster(Ask::Open(Box::new(Open {
            job: self.name.clone(),
            template: self.template.clone(),
            settings: self.settings.clone(),
            n: self.n,
            needs: self.needs,
            timeout: self.timeout,
            ask: self.ask,
        })));
        let connect = || -> Result<(Channel, CancelGuard, CancelGuard)> {
            node.audit(&format!("→ {} {}", p.addr, Node::describe(&ask)))?;
            let mut c = node.id.connect(p.addr, p.key)?;
            // «Отмена» закрывает соединение сразу, а принимающий ПК останавливает программу.
            let other = c.opposite()?;
            let guard = self.cancel.register(move || other.shutdown());
            // Ответа ждут, пока думает владелец того ПК: задание может закончиться раньше.
            let other = c.opposite()?;
            let waiting = self.over.register(move || other.shutdown());
            c.put(&ask)?;
            Ok((c, guard, waiting))
        };
        let (mut c, guard, _waiting) = connect().map_err(Halt::Lost)?;
        match c.get::<Reply>(65536) {
            Ok(Reply::Ready) => {}
            Ok(Reply::Error(e)) => return Err(Halt::Refused(e)),
            Ok(_) => {
                return Err(Halt::Refused(
                    crate::i18n::tr("Неожиданный ответ узла").into(),
                ));
            }
            Err(e) => return Err(Halt::Lost(e)),
        }
        c.read_timeout(LEASE).map_err(Halt::Lost)?;
        Ok(Line {
            c,
            sent: HashSet::new(),
            exact,
            _guard: guard,
        })
    }

    fn local(
        &self,
        node: &Node,
        seat: &Seat,
        index: usize,
        attempt: u64,
        dir: &Path,
        m: &mut Sample,
    ) -> std::result::Result<Outcoming, Halt> {
        let part = &self.parts[index];
        let mut stop = || self.live(node, index, attempt);
        let run = || -> Result<Outcoming> {
            let began = Instant::now();
            #[cfg(test)]
            drag(node, &mut stop)?;
            let Finished {
                file, code, tail, ..
            } = Run {
                allowed: seat
                    .allowed
                    .as_ref()
                    .context(crate::i18n::tr("шаблон не разрешён на этом ПК"))?,
                settings: &self.settings,
                input: part.input.map(|k| self.inputs[k].path.as_path()),
                dir,
                i: part.i,
                n: self.n,
                timeout: Duration::from_secs(self.timeout.into()),
            }
            .start(&mut stop)?;
            Ok(Outcoming {
                sha256: digest_file(&file, &mut stop)?,
                file,
                code,
                secs: began.elapsed().as_secs_f64(),
                tail,
            })
        };
        let mut run = run;
        match run() {
            Ok(out) => {
                m.work_secs = out.secs;
                Ok(out)
            }
            Err(_) if self.live(node, index, attempt).is_err() => Err(Halt::Late),
            Err(e) => Err(Halt::Tool(format!("{e:#}"))),
        }
    }

    fn remote(
        &self,
        node: &Node,
        line: &mut Line,
        index: usize,
        attempt: u64,
        dir: &Path,
        m: &mut Sample,
    ) -> std::result::Result<Outcoming, Halt> {
        let other = line.c.opposite().map_err(Halt::Lost)?;
        let _part = self.over.register(move || other.shutdown());
        let r = self.exchange(node, line, index, attempt, dir, m);
        match r {
            Ok(v) => v,
            Err(_) if self.live(node, index, attempt).is_err() => Err(Halt::Late),
            Err(e) => {
                let quiet = e.downcast_ref::<std::io::Error>().is_some_and(|x| {
                    matches!(
                        x.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    )
                });
                Err(Halt::Lost(if quiet {
                    e.context(crate::i18n::tr("аренда истекла"))
                } else {
                    e
                }))
            }
        }
    }
    /// Внешний результат — связь, внутренний — сама часть.
    fn exchange(
        &self,
        node: &Node,
        line: &mut Line,
        index: usize,
        attempt: u64,
        dir: &Path,
        m: &mut Sample,
    ) -> Result<std::result::Result<Outcoming, Halt>> {
        let part = &self.parts[index];
        let live = || self.live(node, index, attempt);
        let source = part.input.map(|k| (k as u32, &self.inputs[k]));
        let have = source.is_some_and(|(id, _)| line.sent.contains(&id));
        let exact = line.exact;
        let c = &mut line.c;
        c.put(&Step::Part {
            i: part.i,
            input: match source {
                None => None,
                Some((id, s)) => Some(Bundle {
                    id,
                    name: s
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .context(crate::i18n::tr("Неверное имя файла"))?
                        .to_owned(),
                    folder: self.template.input == Input::Folder,
                    files: s
                        .entries
                        .iter()
                        .filter(|e| exact || !e.dir)
                        .count()
                        .try_into()?,
                    bytes: s.bytes,
                    have,
                    keep: self.shared,
                    exact,
                }),
            },
        })?;
        match c.get::<Reply>(65536)? {
            Reply::Ready => {}
            Reply::Cluster(Answer::Busy(why)) => return Ok(Err(Halt::Busy(why))),
            Reply::Error(e) => return Ok(Err(Halt::Refused(e))),
            _ => bail!("Неожиданный ответ узла"),
        }
        if let Some((id, s)) = source
            && !have
        {
            let t = Instant::now();
            // Считается по ходу передачи: оборванная тоже прошла по сети.
            let sent = Cell::from_mut(&mut m.sent);
            for e in &s.entries {
                if e.dir {
                    if exact {
                        c.put(e)?;
                    }
                    continue;
                }
                let path = if e.rel.is_empty() {
                    s.path.clone()
                } else {
                    s.path.join(&e.rel)
                };
                let mut f = File::open(&path)?;
                ensure!(
                    f.metadata()?.len() == e.size,
                    "Входной файл изменился во время задания"
                );
                if exact {
                    c.put(e)?;
                } else {
                    c.put(&(&e.rel, e.size))?;
                }
                let before = sent.get();
                send_file(c, &mut f, e.size, live, |n, _| sent.set(before + n))?;
            }
            m.send_secs = t.elapsed().as_secs_f64();
            if self.shared {
                line.sent.insert(id);
            }
        }
        let done = loop {
            match c.get::<Reply>(65536)? {
                Reply::Alive => live()?,
                Reply::Cluster(Answer::Done(d)) => break d,
                Reply::Cluster(Answer::Failed(e)) => return Ok(Err(Halt::Tool(e))),
                Reply::Error(e) => return Ok(Err(Halt::Refused(e))),
                _ => bail!("Неожиданный ответ узла"),
            }
        };
        ensure!(done.size <= MAX_FILE, "Результат слишком большой");
        let file = dir.join("result");
        let t = Instant::now();
        let mut hash = Sha256::new();
        {
            let mut f = File::create_new(&file)?;
            receive(
                c,
                done.size,
                |b| {
                    m.received += b.len() as u64;
                    hash.update(b);
                    Ok(f.write_all(b)?)
                },
                live,
            )?;
        }
        m.receive_secs = t.elapsed().as_secs_f64();
        m.work_secs = done.secs.max(1e-3);
        let sha256 = format!("{:x}", hash.finalize());
        if sha256 != done.sha256 {
            return Ok(Err(Halt::Tool(
                crate::i18n::tr("хеш результата не совпал, результат отброшен").into(),
            )));
        }
        Ok(Ok(Outcoming {
            file,
            sha256,
            code: done.code,
            secs: done.secs,
            tail: done.tail,
        }))
    }

    /// Ставит результат на место, если попытка ещё действует. Проверка и переименование под
    /// одной блокировкой: двух результатов одной части не бывает.
    fn publish(&self, index: usize, attempt: u64, w: usize, pc: &str, out: Outcoming, m: Sample) {
        let part = &self.parts[index];
        let now = self.now();
        let mut g = self.state.lock().unwrap();
        if self.cancel.is_stopped() {
            return;
        }
        if g.queue.current(index, attempt) {
            let place = tempfile::TempPath::try_from_path(&out.file)
                .and_then(|p| Ok(p.persist_noclobber(self.out.join(&part.name))?));
            if let Err(e) = place {
                g.queue.abort(crate::i18n::trs(format!(
                    "Результат {} не записан · {e}",
                    part.name
                )));
                return;
            }
            if out.code != 0 && !self.template.idle(out.code) {
                g.notes.push(crate::i18n::trs(format!(
                    "{pc} · часть {} · код выхода {} · {}",
                    part.i, out.code, out.tail
                )));
            }
            g.results[index] = Some(PartResult {
                file: part.name.clone(),
                pc: pc.into(),
                sha256: out.sha256,
                code: out.code,
                secs: out.secs,
            });
        }
        g.queue.complete(index, attempt, w, m, now);
    }

    fn finish(&self, node: &Node) {
        let now = self.now();
        {
            let mut g = self.state.lock().unwrap();
            if !g.queue.finished() && g.queue.failed().is_none() && !self.stopped(node) {
                g.queue
                    .abort(crate::i18n::tr("Не осталось исполнителей").into());
            }
            if let Some(e) = g.queue.failed().map(String::from) {
                g.notes
                    .push(crate::i18n::trs(format!("Задание остановлено · {e}")));
            }
            let ended = g.ended.unwrap_or(now);
            g.finished = Some(ended);
        }
        let s = self.snapshot();
        let _ = node.audit(&crate::i18n::trs(format!(
            "Кластер · задание «{}» · {} · {} из {} частей",
            self.name,
            s.outcome(),
            s.done,
            s.total
        )));
        // Отчёт с хешами остаётся в профиле, папка результата содержит только результаты.
        let report = json!({ "job": s, "results": self.results() });
        let path = node.profile.join(format!(
            "cluster-job-{}-{}.json",
            crate::cluster::now(),
            self.id
        ));
        if let Ok(bytes) = serde_json::to_vec_pretty(&report) {
            let _ = fs::write(path, bytes);
        }
    }
    pub fn results(&self) -> Vec<PartResult> {
        let g = self.state.lock().unwrap();
        g.results.iter().flatten().cloned().collect()
    }
    pub fn snapshot(&self) -> Snapshot {
        let g = self.state.lock().unwrap();
        let q = &g.queue;
        let now = g.finished.or(g.ended).unwrap_or_else(|| self.now());
        let mut pcs: Vec<PcRow> = vec![];
        let mut last = usize::MAX;
        for w in 0..q.len_workers() {
            let worker = q.worker(w);
            let t = q.tally(w);
            let away = q.gone(w).map(String::from);
            if worker.pc == last
                && let Some(row) = pcs.last_mut()
            {
                row.tally.done += t.done;
                row.tally.running += t.running;
                row.tally.sent += t.sent;
                row.tally.received += t.received;
                row.tally.work_secs += t.work_secs;
                row.tally.transfer_secs += t.transfer_secs;
                // ПК отсутствует, только если отсутствуют все его исполнители.
                if away.is_none() {
                    row.away = None;
                }
                continue;
            }
            last = worker.pc;
            pcs.push(PcRow {
                name: worker.name.clone(),
                local: worker.local,
                tally: t,
                away,
            });
        }
        let state = match g.finished {
            None => "running",
            Some(_) if q.finished() => "done",
            Some(_) if q.failed().is_some() => "failed",
            Some(_) => "cancelled",
        };
        let eta = (state == "running").then(|| q.eta(now)).flatten();
        let best = q
            .best_single()
            .map(|(w, secs)| (q.worker(w).name.clone(), secs));
        // Пока время задания не известно целиком, сравнивать не с чем.
        let whole = match state {
            "done" => Some(now),
            "running" => eta.map(|e| now + e),
            _ => None,
        };
        let empty = |r: &&PartResult| self.template.idle(r.code);
        let codes = g.results.iter().flatten().filter(|r| r.code != 0);
        Snapshot {
            id: self.id,
            name: self.name.clone(),
            template: self.template.id.clone(),
            state,
            total: q.total(),
            done: q.done(),
            running: q.running(now).len(),
            skipped: self.skipped,
            unchecked: if self.template.soft_codes.is_empty() {
                0
            } else {
                self.skipped
            },
            with_errors: codes.clone().filter(|r| !empty(r)).count(),
            empty: codes.filter(empty).count(),
            elapsed_sec: now,
            eta_sec: eta,
            speedup_estimate: match (&best, whole) {
                (Some((_, single)), Some(t)) if t > 0. => Some(single / t),
                _ => None,
            },
            best_single: best,
            pcs,
            notes: g.notes.clone(),
            out_dir: self.out.display().to_string(),
        }
    }
}
fn state_name(state: &str) -> &'static str {
    match state {
        "running" => crate::i18n::tr("выполняется"),
        "done" => crate::i18n::tr("готово"),
        "failed" => crate::i18n::tr("остановлено из-за ошибки"),
        _ => crate::i18n::tr("отменено"),
    }
}

// ---------------------------------------------------------------- для API и инструментов

fn metric_json(m: &Metric) -> Value {
    let mbit = |v: f64| (v * 8. / 1e5).round() / 10.;
    json!({
        "up_mbit": mbit(m.up),
        "down_mbit": if m.down > 0. { json!(mbit(m.down)) } else { Value::Null },
        "rtt_ms": (m.rtt * 1e5).round() / 100.,
        "age_sec": m.age(),
        "approximate": m.approx,
    })
}
/// Состояние кластера: ПК, каналы, шаблоны и задания.
pub fn status(node: &Node) -> Value {
    let me = node.id.key();
    let peers = node.cluster_peers();
    let stats = node.peer_stats.lock().unwrap().clone();
    let allowed: Vec<_> = node.cluster_tools();
    let machine = node.machine();
    let mut templates: Vec<Template> = builtin();
    templates.extend(
        allowed
            .iter()
            .filter(|a| !templates.iter().any(|t| t.id == a.template.id))
            .map(|a| a.template.clone())
            .collect::<Vec<_>>(),
    );
    let mut between = vec![];
    for (k, (a, a_name)) in peers.iter().enumerate() {
        for (b, b_name) in &peers[k + 1..] {
            if let Some(m) = node.cluster.metric(&a.key, &b.key) {
                between.push(json!({"from": a_name, "to": b_name, "link": metric_json(&m)}));
            }
        }
    }
    json!({
        "this_pc": {
            "name": node.name,
            "device_id": code(&me),
            "cores": machine.cores,
            "ram_free_bytes": machine.ram_free,
            "vram_bytes": machine.vram,
            "vram_free_bytes": machine.vram_free,
            "nvidia": machine.nvidia,
            "computing_for_others": node.cluster.serving(),
        },
        "pcs": peers.iter().map(|(p, name)| json!({
            "name": name,
            "device_id": code(&p.key),
            "cpu_load": stats.get(&p.key).map(|s| s.load),
            "available": stats.get(&p.key).map(|s| s.profile.available()),
            "link": node.cluster.metric(&me, &p.key).map(|m| metric_json(&m)),
        })).collect::<Vec<_>>(),
        "links_between_pcs": between,
        "templates": templates.iter().map(|t| json!({
            "id": t.id,
            "title": t.name(),
            "program": t.program,
            "input": t.input,
            "params": t.params,
            "allowed_here": allowed.iter().any(|a| a.template.digest() == t.digest()),
            "installed_here": machine.found.contains(&t.id),
        })).collect::<Vec<_>>(),
        "jobs": node.cluster.jobs().iter().map(|j| {
            let s = j.snapshot();
            json!({
                "id": s.id,
                "name": s.name,
                "state": s.state,
                "done": s.done,
                "total": s.total,
                "with_errors": s.with_errors,
                "unchecked": s.unchecked,
            })
        }).collect::<Vec<_>>(),
    })
}
pub fn job_json(job: &Job) -> Value {
    let mut v = serde_json::to_value(job.snapshot()).unwrap_or_default();
    // Список файлов большого задания не поместился бы в ответ инструмента.
    let results = job.results();
    v["results"] = json!(results.iter().take(200).collect::<Vec<_>>());
    v["results_total"] = json!(results.len());
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cluster_tools::{
            Capture,
            tests::{sort, wait},
        },
        store::Device,
        wire::Identity,
    };
    use std::net::{SocketAddr, TcpListener};

    struct Bed {
        dir: tempfile::TempDir,
    }
    impl Bed {
        fn new() -> Result<Self> {
            let base = std::env::current_dir()?.join("target");
            fs::create_dir_all(&base)?;
            Ok(Self {
                dir: tempfile::tempdir_in(base)?,
            })
        }
        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }
        fn node(&self, name: &str, delay: u64, tools: &[Template]) -> Result<Arc<Node>> {
            let n = Node::start("127.0.0.1:0".parse()?, &self.path(name))?;
            n.cluster.delay.store(delay, Ordering::Relaxed);
            for t in tools {
                n.allow_cluster_tool(Allowed::new(t.clone(), "", BTreeMap::new())?)?;
            }
            Ok(n)
        }
        /// Файлы со строками в обратном порядке и с разным числом строк.
        fn files(&self, count: usize, lines: usize) -> Result<String> {
            let dir = self.path("in");
            fs::create_dir_all(&dir)?;
            for k in 0..count {
                let text: String = (0..lines + k)
                    .rev()
                    .map(|x| format!("{x:07}\r\n"))
                    .collect();
                fs::write(dir.join(format!("f{k:03}.txt")), text)?;
            }
            Ok(dir.join("*.txt").display().to_string())
        }
        fn spec(&self, t: &Template) -> Spec {
            Spec {
                name: "проверка".into(),
                template: t.id.clone(),
                tool: Some(t.clone()),
                out_dir: self.path("out").display().to_string(),
                ..Default::default()
            }
        }
        fn sorted(&self, count: usize, lines: usize) -> Result<()> {
            for k in 0..count {
                let text = fs::read_to_string(self.path("out").join(format!("f{k:03}.txt")))?;
                let want: String = (0..lines + k).map(|x| format!("{x:07}\r\n")).collect();
                ensure!(text == want, "часть {k} отличается");
            }
            // Кроме результатов, в папке ничего не осталось.
            let left = fs::read_dir(self.path("out"))?.count();
            ensure!(left == count, "лишние файлы: {left}");
            Ok(())
        }
    }
    /// `a` видит узел `key` и может им пользоваться.
    fn link(a: &Node, addr: crate::wire::Addr, key: Key, name: &str) {
        a.settings.lock().unwrap().outgoing.push(Device {
            peer: Peer { addr, key },
            name: name.into(),
            access: Access::Full,
        });
    }
    fn pair(a: &Node, b: &Node, name: &str) {
        link(a, b.id.addr, b.id.key(), name);
        b.grants
            .lock()
            .unwrap()
            .insert(a.id.key(), (Access::Full, "test".into()));
    }
    fn settle(job: &Job, secs: u64) -> Snapshot {
        let end = Instant::now() + Duration::from_secs(secs);
        while job.running() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        let s = job.snapshot();
        assert_ne!(s.state, "running", "{s:#?}");
        s
    }
    fn done_by(s: &Snapshot, name: &str) -> u32 {
        s.pcs.iter().find(|p| p.name == name).unwrap().tally.done
    }

    /// Поддельный ПК: отвечает как настоящий, пока не дойдёт до части.
    fn fake(
        t: Template,
        on_part: impl Fn(&mut Channel) -> Result<()> + Send + 'static,
    ) -> Result<(crate::wire::Addr, Key)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let SocketAddr::V4(addr) = listener.local_addr()? else {
            unreachable!()
        };
        let id = Identity::new(addr, 8)?;
        let key = id.key();
        thread::spawn(move || -> Result<()> {
            loop {
                let mut c = id.handshake(listener.accept()?.0, None)?;
                match c.get::<Request>(65536)? {
                    Request::Monitor => c.put(&Reply::Stats(Default::default()))?,
                    Request::Cluster(Ask::Tools) => {
                        c.put(&Reply::Cluster(Answer::Tools(Machine {
                            cores: 4,
                            allowed: vec![t.digest()],
                            ..Default::default()
                        })))?;
                    }
                    // Канал замерить не удалось: заданию это не мешает.
                    Request::Cluster(Ask::Probe(_)) => c.put(&Reply::Error("нет".into()))?,
                    Request::Cluster(Ask::Open(_)) => {
                        c.read_timeout(60)?;
                        c.put(&Reply::Ready)?;
                        loop {
                            match c.get::<Step>(65536)? {
                                Step::Idle => {}
                                Step::End => break,
                                Step::Part { input, .. } => {
                                    c.put(&Reply::Ready)?;
                                    if let Some(b) = input {
                                        for _ in 0..b.files {
                                            let (_, size): (String, u64) = c.get(8192)?;
                                            receive(&mut c, size, |_| Ok(()), || Ok(()))?;
                                        }
                                    }
                                    if on_part(&mut c).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    r => bail!("{r:?}"),
                }
            }
        });
        Ok((addr, key))
    }

    /// Скорости узлов моделируются задержкой, программа и передача файлов настоящие.
    #[test]
    fn three_nodes_share_real_files_by_speed() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 250, &[t.clone()])?;
        let b = bed.node("B", 60, &[t.clone()])?;
        let c = bed.node("C", 500, &[t.clone()])?;
        pair(&a, &b, "Быстрый");
        pair(&a, &c, "Медленный");
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(30, 50)?];
        let job = start(&a, prepare(&a, &spec)?)?;
        let s = settle(&job, 60);
        println!("Моделирование (задержки 250, 60 и 500 мс на часть): {s:#?}");
        assert_eq!((s.state, s.done), ("done", 30));
        bed.sorted(30, 50)?;
        let (this, fast, slow) = (
            done_by(&s, crate::i18n::tr("Этот ПК")),
            done_by(&s, "Быстрый"),
            done_by(&s, "Медленный"),
        );
        assert!(fast > this && this >= slow, "{fast} {this} {slow}");
        assert_eq!(s.best_single.as_ref().unwrap().0, "Быстрый");
        assert!(s.speedup_estimate.unwrap() > 1.1, "{s:#?}");
        // Каждый результат подтверждён хешем файла, который лежит в папке.
        for r in job.results() {
            let path = bed.path("out").join(&r.file);
            assert_eq!(crate::cluster_tools::sha256(&path)?, r.sha256);
        }
        // Повторный запуск не перезаписывает готовое, а с resume ему нечего делать.
        assert!(prepare(&a, &spec).is_err());
        fs::remove_file(bed.path("out").join("f003.txt"))?;
        spec.resume = true;
        let again = prepare(&a, &spec)?;
        assert_eq!((again.parts(), again.0.skipped), (1, 29));
        Ok(())
    }

    /// ПК замолчал посреди части, а потом прислал результат: аренда истекла, часть сделал
    /// другой ПК, опоздавший ответ ни на что не влияет.
    #[test]
    fn silent_pc_loses_its_lease() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 100, &[t.clone()])?;
        let late = Arc::new(AtomicBool::new(false));
        let seen = late.clone();
        let (addr, key) = fake(t.clone(), move |c| {
            thread::sleep(Duration::from_secs(LEASE + 1));
            seen.store(true, Ordering::Release);
            let bad = b"late";
            c.put(&Reply::Cluster(Answer::Done(Done {
                size: bad.len() as u64,
                sha256: format!("{:x}", Sha256::digest(bad)),
                code: 0,
                secs: 0.1,
                tail: String::new(),
            })))?;
            c.send(bad)?;
            c.send(&[])
        })?;
        link(&a, addr, key, "Молчун");
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(8, 20)?];
        // Без повторов хвоста: часть возвращает именно истёкшая аренда.
        spec.duplicate = false;
        let job = start(&a, prepare(&a, &spec)?)?;
        let s = settle(&job, 40);
        assert_eq!((s.state, s.done), ("done", 8), "{s:#?}");
        assert_eq!(done_by(&s, "Молчун"), 0);
        assert!(s.elapsed_sec > LEASE as f64 - 1., "{}", s.elapsed_sec);
        assert!(
            s.notes.iter().any(|n| n.contains("Молчун")),
            "{:?}",
            s.notes
        );
        thread::sleep(Duration::from_millis(1500));
        assert!(late.load(Ordering::Acquire));
        bed.sorted(8, 20)
    }

    /// Соединение оборвалось посреди части.
    #[test]
    fn dead_pc_returns_its_part() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 60, &[t.clone()])?;
        let b = bed.node("B", 60, &[t.clone()])?;
        pair(&a, &b, "Живой");
        let (addr, key) = fake(t.clone(), |c| {
            c.shutdown();
            bail!("обрыв")
        })?;
        link(&a, addr, key, "Пропавший");
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(16, 20)?];
        let job = start(&a, prepare(&a, &spec)?)?;
        let s = settle(&job, 40);
        assert_eq!((s.state, s.done), ("done", 16), "{s:#?}");
        assert_eq!(done_by(&s, "Пропавший"), 0);
        assert!(done_by(&s, "Живой") > 0);
        bed.sorted(16, 20)
    }

    #[test]
    fn wrong_hash_is_not_published() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 80, &[t.clone()])?;
        let (addr, key) = fake(t.clone(), |c| {
            c.put(&Reply::Cluster(Answer::Done(Done {
                size: 7,
                sha256: "00".repeat(32),
                code: 0,
                secs: 0.01,
                tail: String::new(),
            })))?;
            c.send(b"garbage")?;
            c.send(&[])
        })?;
        link(&a, addr, key, "Сбойный");
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(6, 20)?];
        spec.retries = 5;
        let job = start(&a, prepare(&a, &spec)?)?;
        let s = settle(&job, 40);
        assert_eq!((s.state, s.done), ("done", 6), "{s:#?}");
        assert_eq!(done_by(&s, "Сбойный"), 0);
        assert!(s.notes.iter().any(|n| n.contains("хеш")), "{:?}", s.notes);
        bed.sorted(6, 20)
    }

    /// Канал в 20 КБ/с (заданный, не настоящий): передача дольше расчёта на месте.
    #[test]
    fn slow_link_keeps_the_job_here() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 100, &[t.clone()])?;
        let b = bed.node("B", 0, &[t.clone()])?;
        pair(&a, &b, "Дальний");
        a.cluster.store(Metric {
            from: a.id.key(),
            to: b.id.key(),
            up: 20_000.,
            down: 20_000.,
            rtt: 0.05,
            jitter: 0.,
            at: now(),
            approx: false,
        });
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(6, 50_000)?];
        let job = start(&a, prepare(&a, &spec)?)?;
        let s = settle(&job, 40);
        assert_eq!((s.state, s.done), ("done", 6), "{s:#?}");
        assert_eq!(done_by(&s, "Дальний"), 0, "{s:#?}");
        bed.sorted(6, 50_000)
    }

    /// `pings` считает программы всего процесса тестов, поэтому такие тесты идут по очереди.
    fn alone() -> std::sync::MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn pings() -> usize {
        let mut sys = sysinfo::System::new().unwrap();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let me = sysinfo::Pid::from_u32(std::process::id());
        sys.processes()
            .values()
            .filter(|p| p.parent() == Some(me) && p.name().eq_ignore_ascii_case("ping.exe"))
            .count()
    }
    fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        while !ok() {
            assert!(Instant::now() < end, "{what}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Отмена и отзыв разрешения останавливают настоящие процессы на обоих узлах.
    #[test]
    fn cancel_and_revoke_kill_running_programs() -> Result<()> {
        let _turn = alone();
        let bed = Bed::new()?;
        let t = wait();
        let a = bed.node("A", 0, &[t.clone()])?;
        let b = bed.node("B", 0, &[t.clone()])?;
        pair(&a, &b, "Второй");
        let mut spec = bed.spec(&t);
        spec.count = 4;
        spec.params.insert("secs".into(), json!(50));
        let job = start(&a, prepare(&a, &spec)?)?;
        until("программы не запустились", 15, || {
            pings() == 2
        });
        assert_eq!(b.cluster.serving().len(), 1);
        job.cancel();
        let s = settle(&job, 10);
        assert_eq!((s.state, s.done), ("cancelled", 0));
        until("программы не остановлены", 10, || {
            pings() == 0
        });
        until("сеанс не закрыт", 10, || {
            b.cluster.serving().is_empty()
        });
        // После отмены в папке нет ни результатов, ни временных файлов.
        assert_eq!(fs::read_dir(bed.path("out"))?.count(), 0);

        spec.devices = vec!["Второй".into()];
        let job = start(&a, prepare(&a, &spec)?)?;
        until("программа не запустилась", 15, || {
            pings() == 1
        });
        b.deny_cluster_tool(&t.id)?;
        until("программа не остановлена", 10, || {
            pings() == 0
        });
        let s = settle(&job, 15);
        assert_eq!((s.state, s.done), ("failed", 0), "{s:#?}");
        Ok(())
    }

    #[test]
    fn template_must_be_allowed_on_each_pc() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 0, &[t.clone()])?;
        let b = bed.node("B", 0, &[])?;
        pair(&a, &b, "Чужой");
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(2, 10)?];
        let p = prepare(&a, &spec)?;
        assert_eq!(p.pcs().len(), 1);
        assert!(
            p.notes().iter().any(|n| n.contains("Чужой")),
            "{:?}",
            p.notes()
        );

        // Прямой запрос в обход проверки отправителя.
        let open = |ask| {
            Request::Cluster(Ask::Open(Box::new(Open {
                job: "обход".into(),
                template: t.clone(),
                settings: BTreeMap::new(),
                n: 1,
                needs: Needs::default(),
                timeout: 10,
                ask,
            })))
        };
        let peer = Peer {
            addr: b.id.addr,
            key: b.id.key(),
        };
        let e = a.call(peer, open(false), "").unwrap_err();
        assert!(e.to_string().contains("не разрешён"), "{e:#}");
        assert!(b.prompts.lock().unwrap().is_empty());

        // Другие аргументы — другой шаблон, прежнее разрешение на них не действует.
        b.allow_cluster_tool(Allowed::new(t.clone(), "", BTreeMap::new())?)?;
        let mut other = t.clone();
        other.args.push("/R".into());
        assert!(b.cluster_allowed(&t.digest()).is_some());
        assert!(b.cluster_allowed(&other.digest()).is_none());
        b.deny_cluster_tool(&t.id)?;

        // С просьбой спросить решает владелец принимающего ПК.
        let (a2, b2) = (a.clone(), b.clone());
        let with_ask = open(true);
        let asked = thread::spawn(move || a2.call(peer, with_ask, "").map(|_| ()));
        until("нет запроса владельцу", 10, || {
            !b2.prompts.lock().unwrap().is_empty()
        });
        let q = b2.prompts.lock().unwrap().pop_front().unwrap();
        assert!(q.request.contains("sort.exe"), "{}", q.request);
        q.answer.send(None)?;
        assert!(asked.join().unwrap().is_err());

        // Без полного доступа узел не отвечает даже на замер.
        b.grants
            .lock()
            .unwrap()
            .insert(a.id.key(), (Access::Monitor, "test".into()));
        assert!(request(&a, peer, Ask::Tools).is_err());
        assert!(request(&a, peer, Ask::Mesh).is_err());
        assert!(probe(&a, peer, 1 << 20).is_err());
        Ok(())
    }

    /// Владелец другого ПК не отвечает, а работа уже сделана здесь.
    #[test]
    fn owner_away_does_not_hold_a_finished_job() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 300, &[t.clone()])?;
        let b = bed.node("B", 0, &[])?;
        pair(&a, &b, "Без владельца");
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(5, 10)?];
        spec.ask = true;
        let job = start(&a, prepare(&a, &spec)?)?;
        until("нет запроса владельцу", 10, || {
            !b.prompts.lock().unwrap().is_empty()
        });
        let s = settle(&job, 30);
        assert_eq!((s.state, s.done), ("done", 5), "{s:#?}");
        assert!(s.elapsed_sec < 20., "{}", s.elapsed_sec);
        assert!(s.notes.is_empty(), "{:?}", s.notes);
        bed.sorted(5, 10)?;
        until("запрос не снят", 10, || {
            b.prompts.lock().unwrap().is_empty() && !b.cluster.working()
        });
        Ok(())
    }

    /// Последнюю часть повторил и сдал этот ПК: владельца другого больше не спрашивают.
    #[test]
    fn finished_job_does_not_ask_again() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 700, &[t.clone()])?;
        let b = bed.node("B", 600_000, &[])?;
        pair(&a, &b, "Застрял");
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(6, 10)?];
        spec.ask = true;
        spec.duplicate = true;
        let job = start(&a, prepare(&a, &spec)?)?;
        decide(&b, true);
        until("часть не начата", 10, || {
            b.cluster.serving().len() == 1
        });
        let s = settle(&job, 90);
        assert_eq!((s.state, s.done), ("done", 6), "{s:#?}");
        assert_eq!(done_by(&s, "Застрял"), 0);
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            assert!(b.prompts.lock().unwrap().is_empty(), "повторный запрос");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!b.cluster.working());
        bed.sorted(6, 10)
    }

    #[test]
    fn owner_prompts_name_the_program_folder_and_inputs() -> Result<()> {
        let bed = Bed::new()?;
        let inputs = bed.files(5, 10)?;
        let mut t = sort();
        t.cwd = bed.path("in").display().to_string();
        let a = bed.node("A", 0, &[t.clone()])?;
        let b = bed.node("B", 0, &[])?;
        pair(&a, &b, "Второй");
        let exe = find("sort.exe")?.display().to_string();
        let mut spec = bed.spec(&t);
        spec.inputs = vec![inputs];
        spec.ask = true;
        let ask = |n: &Arc<Node>| {
            let (n, s) = (n.clone(), spec.clone());
            thread::spawn(move || submit_asked(&n, "Проверка", &s).map(|_| ()))
        };
        let next = |n: &Node| {
            until("нет запроса владельцу", 10, || {
                !n.prompts.lock().unwrap().is_empty()
            });
            n.prompts.lock().unwrap().pop_front().unwrap()
        };
        let asked = ask(&a);
        let q = next(&a);
        for want in [&exe, &t.cwd, "f000.txt", "f002.txt", "(5)"] {
            assert!(q.source.contains(want), "{want}: {}", q.source);
        }
        assert!(!q.source.contains("f003.txt"), "{}", q.source);
        q.answer.send(None)?;
        assert!(asked.join().unwrap().is_err());

        spec.devices = vec!["Второй".into()];
        let job = start(&a, prepare(&a, &spec)?)?;
        let q = next(&b);
        assert!(q.source.contains(&exe), "{}", q.source);
        assert!(q.request.contains(&t.cwd), "{}", q.request);
        q.answer.send(None)?;
        assert_eq!(settle(&job, 20).state, "failed");
        Ok(())
    }

    /// «Стоп» агента и Ctrl+Alt+F8 действуют и на программы кластера, у обоих владельцев.
    #[test]
    fn emergency_stop_reaches_cluster_programs() -> Result<()> {
        let _turn = alone();
        let bed = Bed::new()?;
        let t = wait();
        let a = bed.node("A", 0, &[t.clone()])?;
        let b = bed.node("B", 0, &[t.clone()])?;
        pair(&a, &b, "Второй");
        let mut spec = bed.spec(&t);
        spec.count = 2;
        spec.params.insert("secs".into(), json!(50));
        spec.devices = vec!["Второй".into()];
        let started = || {
            until("программа не запустилась", 15, || {
                pings() == 1 && b.cluster.serving().len() == 1
            })
        };
        let stopped = || {
            until("программа не остановлена", 10, || {
                pings() == 0 && !b.cluster.working() && !b.agent.is_active()
            })
        };

        // Задание агента останавливает владелец того ПК, где агент работает.
        let (n, s) = (a.clone(), spec.clone());
        let asked = thread::spawn(move || submit_asked(&n, "Проверка", &s));
        until("нет запроса владельцу", 10, || {
            !a.prompts.lock().unwrap().is_empty()
        });
        let q = a.prompts.lock().unwrap().pop_front().unwrap();
        q.answer.send(Some(Access::Full))?;
        let job = asked.join().unwrap()?;
        started();
        assert!(a.agent.is_active() && b.agent.is_active());
        assert!(a.cluster.working() && b.cluster.working());
        a.agent.stop_all();
        assert_eq!(settle(&job, 15).state, "cancelled");
        stopped();
        until("плашка не снята", 5, || !a.agent.is_active());
        assert!(!a.cluster.working());

        // Свой ПК от чужого задания освобождает его владелец, и оно не возвращается.
        let job = start(&a, prepare(&a, &spec)?)?;
        started();
        assert!(!a.agent.is_active(), "своё задание — не действие агента");
        b.agent.stop_all();
        stopped();
        let s = settle(&job, 20);
        assert_eq!((s.state, s.done), ("failed", 0), "{s:#?}");
        assert!(s.notes.iter().any(|n| n.contains(HALTED)), "{:?}", s.notes);
        let s = settle(&*start(&a, prepare(&a, &spec)?)?, 20);
        assert_eq!((s.state, pings()), ("failed", 0), "{s:#?}");

        // Сеанс с разовым согласием закрывает кнопка на вкладке, вопроса заново нет.
        b.cluster.halted.lock().unwrap().clear();
        b.deny_cluster_tool(&t.id)?;
        spec.ask = true;
        let job = start(&a, prepare(&a, &spec)?)?;
        until("нет запроса владельцу", 10, || {
            !b.prompts.lock().unwrap().is_empty()
        });
        let q = b.prompts.lock().unwrap().pop_front().unwrap();
        q.answer.send(Some(Access::Full))?;
        started();
        b.cluster.stop_guest(b.cluster.guests()[0].0);
        stopped();
        assert_eq!(settle(&job, 20).state, "failed");
        assert!(b.prompts.lock().unwrap().is_empty());
        Ok(())
    }

    /// Модель агента: на каждый запрос отвечает следующей строкой сценария. Пустая строка —
    /// модель думает, пока её не прервут.
    fn model(script: Vec<Value>) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}/v1", listener.local_addr()?);
        thread::spawn(move || -> Result<()> {
            for step in script {
                let mut c = listener.accept()?.0;
                let (mut got, mut buf) = (vec![], [0; 4096]);
                loop {
                    let n = c.read(&mut buf)?;
                    ensure!(n > 0, "запрос оборван");
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).to_lowercase();
                    let Some((head, _)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let size = head.split("content-length:").nth(1);
                    let size = size.and_then(|s| s.lines().next()?.trim().parse().ok());
                    if got.len() >= head.len() + 4 + size.unwrap_or(0) {
                        break;
                    }
                }
                if step == json!("") {
                    let _ = c.read(&mut buf);
                    continue;
                }
                let delta = match step.as_str() {
                    Some(text) => json!({ "content": text }),
                    None => json!({"tool_calls": [{
                        "index": 0, "id": "call", "type": "function",
                        "function": {"name": step[0], "arguments": step[1].to_string()},
                    }]}),
                };
                let body = json!({"choices": [{"index": 0, "delta": delta}]});
                let body = format!("data: {body}\n\ndata: [DONE]\n\n");
                write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
            Ok(())
        });
        Ok(base)
    }

    /// «Стоп» в окне агента действует и на его задания: снимает вопрос владельцу, а начатое
    /// отменяет на всех ПК. Если агент уже закончил, задание живёт само по себе.
    #[test]
    fn stopping_the_agent_stops_its_jobs() -> Result<()> {
        let _turn = alone();
        use crate::agent::{AccessMode, Session, profiles};
        let bed = Bed::new()?;
        let t = wait();
        let a = bed.node("A", 0, &[t.clone()])?;
        let b = bed.node("B", 0, &[t.clone()])?;
        pair(&a, &b, "Второй");
        let mut spec = bed.spec(&t);
        spec.count = 20;
        spec.params.insert("secs".into(), json!(50));
        let submit = json!(["cluster_submit", spec]);
        let base = model(vec![
            submit.clone(),
            submit.clone(),
            submit.clone(),
            json!(["cluster_job", {"id": 0, "wait_sec": 120}]),
            json!(""),
            submit,
            json!("Запущено"),
            json!(""),
        ])?;
        let (id, url, name) = ("llama_cpp", Some(&*base), Some("m"));
        let p = profiles::create_from_template(&a.profile, id, name, url, name, None)?;
        let agent = Session::new(a.clone(), &p.id, AccessMode::Full)?;
        let asked = || {
            until("нет запроса владельцу", 15, || {
                !a.prompts.lock().unwrap().is_empty()
            })
        };
        let allow = || {
            asked();
            let q = a.prompts.lock().unwrap().pop_front().unwrap();
            q.answer.send(Some(Access::Full)).unwrap();
            until("программы не запустились", 20, || {
                pings() > 1 && b.cluster.working()
            });
            a.cluster.jobs().pop().unwrap()
        };
        let stopped = |job: &Job| {
            assert_eq!(settle(job, 15).state, "cancelled");
            until("программы не остановлены", 10, || {
                pings() == 0 && !b.cluster.working() && !agent.is_running()
            });
        };

        for by_key in [false, true] {
            agent.send("Посчитай".into(), vec![])?;
            asked();
            if by_key {
                a.agent.stop_all();
            } else {
                agent.stop();
            }
            until("вопрос не снят", 5, || {
                a.prompts.lock().unwrap().is_empty() && !agent.is_running()
            });
        }
        assert!(a.cluster.jobs().is_empty());

        agent.send("Посчитай".into(), vec![])?;
        let job = allow();
        agent.stop();
        stopped(&job);

        // Агент ответил и закончил: окно можно закрыть, а «Стоп» следующего вопроса в том же
        // диалоге останавливает всё, что диалог начал.
        until("прежний запуск не закончился", 5, || !agent.is_running());
        agent.send("Посчитай".into(), vec![])?;
        let job = allow();
        until("агент не закончил", 15, || {
            !agent.is_running()
        });
        agent.stop();
        thread::sleep(Duration::from_millis(500));
        assert!(job.running() && pings() > 1);
        agent.send("Как дела?".into(), vec![])?;
        agent.stop();
        stopped(&job);
        Ok(())
    }

    /// Программа не работает на одном ПК, а владелец другого ещё не ответил: задание ждёт его,
    /// а не тратит все попытки там, где они бесполезны.
    #[test]
    fn broken_pc_does_not_end_the_job_before_the_other_answers() -> Result<()> {
        for allow in [true, false] {
            let bed = Bed::new()?;
            let t = sort();
            let (addr, key) = fake(t.clone(), |c| {
                c.put(&Reply::Cluster(Answer::Failed("нет драйвера".into())))
            })?;
            let a = bed.node("A", 0, &[])?;
            let b = bed.node("B", 0, &[])?;
            link(&a, addr, key, "Сломанный");
            pair(&a, &b, "Второй");
            let mut spec = bed.spec(&t);
            spec.inputs = vec![bed.files(4, 10)?];
            spec.devices = vec!["Сломанный".into(), "Второй".into()];
            spec.ask = true;
            let job = start(&a, prepare(&a, &spec)?)?;
            until("нет запроса владельцу", 10, || {
                !b.prompts.lock().unwrap().is_empty()
            });
            thread::sleep(Duration::from_millis(1500));
            assert!(job.running(), "{:#?}", job.snapshot());
            decide(&b, allow);
            let s = settle(&job, 20);
            if allow {
                assert_eq!((s.state, s.done), ("done", 4), "{s:#?}");
                assert_eq!(done_by(&s, "Второй"), 4);
                bed.sorted(4, 10)?;
            } else {
                assert_eq!((s.state, s.done), ("failed", 0), "{s:#?}");
                assert!(s.notes.last().unwrap().contains("нет драйвера"), "{s:#?}");
            }
        }
        Ok(())
    }

    /// Программа проверки тестов: у группы 1 тесты упали, группе 4 тестов не досталось.
    #[test]
    fn failed_and_empty_test_groups_are_not_a_plain_success() -> Result<()> {
        let bed = Bed::new()?;
        // choice.exe возвращает номер выбранного ответа.
        let t = Template {
            id: "groups".into(),
            program: "choice.exe".into(),
            args: ["/C", "1234", "/N", "/T", "0", "/D", "{i}"]
                .map(String::from)
                .into(),
            ext: "txt".into(),
            capture: Capture::Both,
            soft_codes: vec![1, 2, 3, 4],
            ..Default::default()
        };
        let a = bed.node("A", 0, &[t.clone()])?;
        for (first, failed, outcome) in [
            (1, 1, "готово, но есть ошибки"),
            (4, 0, "готово, но тестов не нашлось"),
        ] {
            let mut spec = bed.spec(&t);
            spec.out_dir = bed.path(&format!("out{first}")).display().to_string();
            (spec.first, spec.count) = (first, 1);
            let mut p = prepare(&a, &spec)?;
            // Смысл кода зависит от программы, а запускает её здесь разрешение этого ПК.
            p.0.template.program = "cargo-nextest.exe".into();
            let s = settle(&*start(&a, p)?, 20);
            assert_eq!((s.state, s.done), ("done", 1), "{s:#?}");
            assert_eq!((s.with_errors, s.empty), (failed, 1 - failed), "{s:#?}");
            assert_eq!((s.outcome(), s.clean()), (outcome, false));
            assert_eq!(s.notes.len(), failed, "{:?}", s.notes);

            // Продолжение не знает, чем кончились прежние группы, и успехом себя не называет.
            (spec.first, spec.count, spec.resume) = (1, 4, true);
            let mut p = prepare(&a, &spec)?;
            p.0.template.program = "cargo-nextest.exe".into();
            let mut s = settle(&*start(&a, p)?, 20);
            assert_eq!((s.state, s.done, s.unchecked), ("done", 3, 1), "{s:#?}");
            s.with_errors = 0;
            assert_eq!(
                (s.outcome(), s.clean()),
                ("готово, но прежние результаты не проверены", false)
            );
        }
        // Часть групп пуста, остальные прошли — это успех.
        let mut s = a.cluster.jobs().last().unwrap().snapshot();
        (s.total, s.done, s.unchecked, s.with_errors, s.empty) = (2, 2, 0, 0, 1);
        assert_eq!((s.outcome(), s.clean()), ("готово", true));
        Ok(())
    }

    /// Между частями сеанс ждёт до 90 секунд: остановка его будит.
    #[test]
    fn waiting_session_stops_at_once() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 0, &[])?;
        let b = bed.node("B", 0, &[t.clone()])?;
        pair(&a, &b, "Второй");
        let mut c = a.id.connect(b.id.addr, b.id.key())?;
        c.read_timeout(10)?;
        c.put(&Request::Cluster(Ask::Open(Box::new(Open {
            job: "ожидание".into(),
            template: t,
            settings: BTreeMap::new(),
            n: 1,
            needs: Needs::default(),
            timeout: 10,
            ask: false,
        }))))?;
        assert!(matches!(reply(&mut c)?, Reply::Ready));
        assert!(b.cluster.working() && b.cluster.serving().is_empty());
        assert_eq!(b.cluster.guests().len(), 1);
        let began = Instant::now();
        b.agent.stop_all();
        let e = reply(&mut c).unwrap_err();
        assert!(e.to_string().contains(HALTED), "{e:#}");
        assert!(began.elapsed().as_secs() < 5);
        until("сеанс не закрыт", 5, || !b.cluster.working());
        Ok(())
    }

    /// Папка с пустой подпапкой, старыми датами, скрытым и защищённым от записи файлом.
    fn old_folder(root: &Path) -> Result<()> {
        use std::{
            fs::{FileTimes, OpenOptions},
            os::windows::fs::FileTimesExt,
        };
        fs::create_dir_all(root.join("пусто"))?;
        fs::create_dir_all(root.join("sub"))?;
        fs::write(root.join("b.txt"), "b")?;
        let mut hidden = OpenOptions::new();
        hidden.write(true).create_new(true).attributes(0x2);
        hidden
            .open(root.join("sub").join("hidden.txt"))?
            .write_all(b"h")?;
        fs::write(root.join("sub").join("locked.txt"), "locked")?;
        let day = |n: u64| UNIX_EPOCH + Duration::from_secs(1_000_000_000 + n * 86400);
        for (k, name) in [
            "sub/hidden.txt",
            "sub/locked.txt",
            "b.txt",
            "sub",
            "пусто",
            "",
        ]
        .iter()
        .enumerate()
        {
            let times = FileTimes::new()
                .set_modified(day(k as u64 + 10))
                .set_created(day(k as u64));
            OpenOptions::new()
                .access_mode(0x100)
                .custom_flags(0x0200_0000)
                .open(root.join(name))?
                .set_times(times)?;
        }
        let locked = root.join("sub").join("locked.txt");
        let mut rights = locked.metadata()?.permissions();
        rights.set_readonly(true);
        Ok(fs::set_permissions(locked, rights)?)
    }
    fn sessions(n: &Node) -> Vec<PathBuf> {
        leftovers(&n.profile)
    }
    fn folder_sort() -> Template {
        let mut t = sort();
        t.id = "folder-sort".into();
        t.input = Input::Folder;
        t
    }

    #[test]
    fn folder_arrives_with_dates_attributes_and_empty_subfolders() -> Result<()> {
        let bed = Bed::new()?;
        let t = folder_sort();
        let a = bed.node("A", 0, &[])?;
        // Пока часть «считается», вход лежит в папке сеанса.
        let b = bed.node("B", 600_000, &[t.clone()])?;
        pair(&a, &b, "Второй");
        let source = bed.path("in").join("pkg");
        old_folder(&source)?;
        let mut spec = bed.spec(&t);
        spec.inputs = vec![source.display().to_string()];
        let p = prepare(&a, &spec)?;
        let job = start(&a, p)?;
        until("вход не принят", 15, || {
            b.cluster.serving().len() == 1
        });
        let (want, got) = (
            walk(&source)?,
            walk(&sessions(&b)[0].join("in-0").join("pkg"))?,
        );
        assert_eq!(want.len(), 6);
        assert_eq!(want, got);
        assert!(got.iter().any(|e| e.attributes & 0x1 != 0));
        assert!(got.iter().any(|e| e.attributes & 0x2 != 0));
        job.cancel();
        assert_eq!(settle(&job, 10).state, "cancelled");
        // Защищённый от записи файл не мешает убрать папку сеанса.
        until("папка сеанса осталась", 10, || {
            sessions(&b).is_empty()
        });
        wipe(&source);
        assert!(!source.exists());
        Ok(())
    }

    /// ПК с прежней версией: заголовки файлов старые в обе стороны, владелец предупреждён.
    #[test]
    fn previous_version_exchanges_plain_files() -> Result<()> {
        let bed = Bed::new()?;
        let t = folder_sort();
        let a = bed.node("A", 0, &[])?;
        let (addr, key) = fake(t.clone(), |c| {
            c.put(&Reply::Cluster(Answer::Done(Done {
                size: 2,
                sha256: format!("{:x}", Sha256::digest(b"ok")),
                code: 0,
                secs: 0.1,
                tail: String::new(),
            })))?;
            c.send(b"ok")?;
            c.send(&[])
        })?;
        link(&a, addr, key, "Прежний");
        let source = bed.path("in").join("pkg");
        old_folder(&source)?;
        let mut spec = bed.spec(&t);
        spec.inputs = vec![source.display().to_string()];
        let p = prepare(&a, &spec)?;
        assert!(
            p.notes().iter().any(|n| n.contains("Прежний")),
            "{:?}",
            p.notes()
        );
        let s = settle(&*start(&a, p)?, 20);
        assert_eq!((s.state, s.done), ("done", 1), "{s:#?}");
        wipe(&source);

        // Отправитель прежней версии поля `exact` не знает.
        let t = sort();
        let b = bed.node("B", 0, &[t.clone()])?;
        pair(&a, &b, "Второй");
        let mut c = a.id.connect(b.id.addr, b.id.key())?;
        c.read_timeout(10)?;
        c.put(&Request::Cluster(Ask::Open(Box::new(Open {
            job: "прежний".into(),
            template: t,
            settings: BTreeMap::new(),
            n: 1,
            needs: Needs::default(),
            timeout: 10,
            ask: false,
        }))))?;
        assert!(matches!(reply(&mut c)?, Reply::Ready));
        c.put(&json!({"Part": {"i": 1, "input": {
            "id": 0, "name": "x.txt", "folder": false, "files": 1, "bytes": 6,
            "have": false, "keep": false,
        }}}))?;
        assert!(matches!(reply(&mut c)?, Reply::Ready));
        c.put(&("", 6u64))?;
        c.send(b"b\r\na\r\n"[..6].as_ref())?;
        c.send(&[])?;
        let done = loop {
            match reply(&mut c)? {
                Reply::Alive => {}
                Reply::Cluster(Answer::Done(d)) => break d,
                r => bail!("{r:?}"),
            }
        };
        assert_eq!(done.size, 6);
        Ok(())
    }

    /// ПК принимает вход и каждый раз не справляется: переданное всё равно считается.
    #[test]
    fn failed_uploads_count_against_the_budget() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 400, &[t.clone()])?;
        let tries = Arc::new(AtomicU64::new(0));
        let seen = tries.clone();
        let (addr, key) = fake(t.clone(), move |c| {
            seen.fetch_add(1, Ordering::Relaxed);
            c.put(&Reply::Cluster(Answer::Failed("нет кодека".into())))
        })?;
        link(&a, addr, key, "Без кодека");
        let mut spec = bed.spec(&t);
        // Около 440 КиБ каждый: в предел помещаются два.
        spec.inputs = vec![bed.files(8, 50_000)?];
        spec.budget_mib = 1;
        spec.retries = 20;
        let s = settle(&*start(&a, prepare(&a, &spec)?)?, 60);
        assert_eq!((s.state, s.done), ("done", 8), "{s:#?}");
        let tries = tries.load(Ordering::Relaxed);
        assert!((1..=2).contains(&tries), "{tries}");
        let pc = s.pcs.iter().find(|p| p.name == "Без кодека").unwrap();
        assert!(
            pc.tally.sent >= tries * 440_000 && pc.tally.sent <= 1 << 20,
            "{}",
            pc.tally.sent
        );
        bed.sorted(8, 50_000)
    }

    #[test]
    fn resume_never_takes_a_new_input_for_a_finished_one() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 0, &[t.clone()])?;
        let dir = bed.path("in");
        fs::create_dir_all(&dir)?;
        let put = |name: &str| fs::write(dir.join(name), format!("{name}\r\n"));
        put("other.txt")?;
        put("clip.mkv")?;
        let mut spec = bed.spec(&t);
        // Второй образец повторяет первый: файл всё равно обрабатывается один раз.
        spec.inputs = vec![
            dir.join("*").display().to_string(),
            dir.join("O*").display().to_string(),
        ];
        let out = bed.path("out");
        let run = |spec: &Spec, parts: usize| -> Result<Vec<String>> {
            let p = prepare(&a, spec)?;
            assert_eq!(p.parts(), parts, "{:?}", p.notes());
            let notes = p.notes();
            assert_eq!(settle(&*start(&a, p)?, 20).state, "done");
            Ok(notes)
        };
        assert!(run(&spec, 2)?.is_empty());
        assert!(out.join("clip.txt").exists() && out.join("other.txt").exists());

        // Каждый новый файл с тем же именем обрабатывается, где бы он ни встал в списке.
        spec.resume = true;
        for (name, parts) in [("Clip.mov", 2), ("clip.avi", 1)] {
            put(name)?;
            let notes = run(&spec, parts)?;
            assert!(notes[0].contains("other.txt → other.txt"), "{notes:?}");
        }
        let all: Vec<String> = fs::read_dir(&out)?
            .map(|e| Ok(fs::read_to_string(e?.path())?.trim().to_owned()))
            .collect::<Result<_>>()?;
        for name in ["other.txt", "clip.mkv", "Clip.mov", "clip.avi"] {
            assert!(all.iter().any(|x| x == name), "{name}: {all:?}");
        }
        assert!(prepare(&a, &spec).is_err(), "делать больше нечего");
        Ok(())
    }

    /// Программу закрыли посреди сеанса: чужие входы убирает следующий запуск.
    #[test]
    fn abandoned_sessions_are_removed_at_start() -> Result<()> {
        let bed = Bed::new()?;
        let profile = bed.path("A");
        old_folder(&profile.join("cluster-abc").join("in-0").join("pkg"))?;
        fs::create_dir_all(profile.join("clusters"))?;
        fs::write(profile.join("cluster-job-1.json"), "{}")?;
        let a = bed.node("A", 0, &[])?;
        until("папка сеанса осталась", 10, || {
            sessions(&a).is_empty()
        });
        assert!(profile.join("clusters").exists());
        assert!(profile.join("cluster-job-1.json").exists());
        Ok(())
    }

    /// Имена файлов приходят с другого ПК и не могут вывести запись из временной папки.
    #[test]
    fn hostile_names_stay_inside_the_session() -> Result<()> {
        let bed = Bed::new()?;
        let mut t = sort();
        t.id = "folder-sort".into();
        t.input = Input::Folder;
        let a = bed.node("A", 0, &[])?;
        let b = bed.node("B", 0, &[t.clone()])?;
        pair(&a, &b, "Второй");
        for (root, rel, exact) in [
            ("in", r"..\..\..\evil.txt"),
            ("in", r"C:\evil.txt"),
            ("in", r"x:stream"),
            (r"..\evil", "a.txt"),
            ("..", "evil.txt"),
        ]
        .into_iter()
        .flat_map(|x| [(x, false), (x, true)])
        .map(|((root, rel), exact)| (root, rel, exact))
        {
            let mut c = a.id.connect(b.id.addr, b.id.key())?;
            c.read_timeout(10)?;
            c.put(&Request::Cluster(Ask::Open(Box::new(Open {
                job: "имена".into(),
                template: t.clone(),
                settings: BTreeMap::new(),
                n: 1,
                needs: Needs::default(),
                timeout: 10,
                ask: false,
            }))))?;
            assert!(matches!(reply(&mut c)?, Reply::Ready));
            c.put(&Step::Part {
                i: 1,
                input: Some(Bundle {
                    id: 1,
                    name: root.into(),
                    folder: true,
                    files: 1,
                    bytes: 4,
                    have: false,
                    keep: false,
                    exact,
                }),
            })?;
            assert!(matches!(reply(&mut c)?, Reply::Ready));
            let _ = if exact {
                c.put(&Entry {
                    rel: rel.into(),
                    size: 4,
                    ..Default::default()
                })
            } else {
                c.put(&(rel, 4u64))
            };
            let _ = c.send(b"evil");
            let _ = c.send(&[]);
            let got = c.get::<Reply>(65536);
            assert!(
                matches!(got, Ok(Reply::Error(_)) | Err(_)),
                "{root} {rel}: {got:?}"
            );
        }
        let mut stack = vec![bed.dir.path().to_owned()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(d)? {
                let p = e?.path();
                assert!(!p.display().to_string().contains("evil"), "{}", p.display());
                if p.is_dir() {
                    stack.push(p);
                }
            }
        }
        Ok(())
    }

    /// Настоящий замер, но внутри одного ПК: числа ничего не говорят о сети.
    #[test]
    fn links_are_measured_between_all_pairs() -> Result<()> {
        let bed = Bed::new()?;
        let a = bed.node("A", 0, &[])?;
        let b = bed.node("B", 0, &[])?;
        let c = bed.node("C", 0, &[])?;
        pair(&a, &b, "B");
        pair(&a, &c, "C");
        pair(&b, &c, "C");
        let notes = measure(&a)?;
        assert!(notes.is_empty(), "{notes:?}");
        let (ka, kb, kc) = (a.id.key(), b.id.key(), c.id.key());
        for (x, y) in [(ka, kb), (ka, kc), (kb, kc), (kc, kb)] {
            let m = a.cluster.metric(&x, &y).unwrap();
            assert!(m.up > 0. && m.down > 0. && m.rtt > 0. && !m.approx, "{m:?}");
            assert!(m.age() < 60);
        }
        let forward = a.cluster.metric(&kb, &kc).unwrap();
        let back = a.cluster.metric(&kc, &kb).unwrap();
        assert_eq!((forward.up, forward.down), (back.down, back.up));
        // Замеры переживают перезапуск, а устаревшие — нет.
        let again = ClusterState::open(ka, &a.profile);
        assert!(again.link(&kb).is_some());
        again.store(Metric {
            at: now() - (LINK_DAYS + 1) * 86400,
            ..forward
        });
        assert!(
            ClusterState::open(ka, &a.profile)
                .metric(&kb, &kc)
                .is_none()
        );
        Ok(())
    }

    /// Просьба приложения проходит тот же вопрос владельцу, что и запуск программы.
    #[test]
    fn app_request_needs_the_owner() -> Result<()> {
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 0, &[t.clone()])?;
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(2, 10)?];
        for allow in [false, true] {
            let (n, s) = (a.clone(), spec.clone());
            let asked = thread::spawn(move || submit_asked(&n, "Проверка", &s));
            until("нет запроса владельцу", 10, || {
                !a.prompts.lock().unwrap().is_empty()
            });
            assert!(a.cluster.jobs().is_empty());
            let q = a.prompts.lock().unwrap().pop_front().unwrap();
            assert!(q.request.contains("Run(\"sort.exe\""), "{}", q.request);
            assert!(q.source.contains("Проверка"), "{}", q.source);
            q.answer.send(allow.then_some(Access::Full))?;
            let r = asked.join().unwrap();
            assert_eq!(r.is_ok(), allow);
            if let Ok(job) = r {
                assert_eq!(settle(&job, 20).state, "done");
                bed.sorted(2, 10)?;
                assert_eq!(job_json(&job)["results_total"], 2);
            }
        }
        let s = status(&a);
        assert_eq!(s["jobs"][0]["state"], "done");
        Ok(())
    }

    /// Отвечает на запрос владельцу и проверяет, что он был.
    fn decide(n: &Node, allow: bool) {
        until("нет запроса владельцу", 15, || {
            !n.prompts.lock().unwrap().is_empty()
        });
        let q = n.prompts.lock().unwrap().pop_front().unwrap();
        assert!(q.request.contains("sort.exe"), "{}", q.request);
        q.answer.send(allow.then_some(Access::Full)).unwrap();
    }

    /// Локальный API и инструменты агента: настоящие HTTP-запросы к узлу теста.
    #[test]
    fn local_api_and_agent_tools_drive_a_job() -> Result<()> {
        use crate::agent::{
            http::{HttpRequest, send_bytes},
            mcp::call_endpoint,
        };
        let bed = Bed::new()?;
        let t = sort();
        let a = bed.node("A", 0, &[t.clone()])?;
        let ep = crate::integration::read_discovery_file(&bed.path("A").join("api-v1.dpapi"))?;
        let http = |method: &str, path: &str, body: &Value, token: &str| -> Result<(u16, Value)> {
            let url = format!("{}/api/v1/cluster{path}", ep.base_url.trim_end_matches('/'));
            let body = if method == "GET" {
                vec![]
            } else {
                serde_json::to_vec(body)?
            };
            let r = send_bytes(
                &HttpRequest {
                    method: if method == "GET" { "GET" } else { "POST" },
                    url: &url,
                    headers: &[
                        ("Authorization".into(), format!("Bearer {token}")),
                        ("Content-Type".into(), "application/json".into()),
                        ("X-OnePC-Client".into(), "test".into()),
                    ],
                    body: &body,
                    connect_timeout_ms: 5000,
                    receive_timeout_ms: 60_000,
                },
                None,
                1 << 20,
            )?;
            Ok((
                r.status,
                serde_json::from_slice(&r.body).unwrap_or_default(),
            ))
        };
        let mut spec = bed.spec(&t);
        spec.inputs = vec![bed.files(3, 10)?];
        let body = serde_json::to_value(&spec)?;
        let none = json!({});

        assert_eq!(http("GET", "", &none, "wrong")?.0, 401);
        let (code, v) = http("GET", "", &none, &ep.token)?;
        assert_eq!(code, 200);
        let known = v["templates"].as_array().unwrap();
        assert!(
            known
                .iter()
                .any(|x| x["id"] == "sort-lines" && x["allowed_here"] == true)
        );
        // Доступ приложений выключен: запрос не доходит даже до вопроса владельцу.
        let (code, v) = http("POST", "/jobs", &body, &ep.token)?;
        assert_eq!((code, &v["error"]["code"]), (403, &json!("MCP_DISABLED")));
        assert!(a.prompts.lock().unwrap().is_empty());

        a.set_agent_mcp(true)?;
        assert_eq!(http("POST", "/jobs", &json!({"x": 1}), &ep.token)?.0, 400);
        assert_eq!(http("GET", "/jobs/99", &none, &ep.token)?.0, 404);
        for (allow, want) in [(false, 409), (true, 202)] {
            let (code, v) = thread::scope(|s| {
                let h = s.spawn(|| http("POST", "/jobs", &body, &ep.token));
                decide(&a, allow);
                h.join().unwrap()
            })?;
            assert_eq!(code, want, "{v}");
        }
        let id = a.cluster.jobs()[0].id;
        settle(&a.cluster.job(id).unwrap(), 20);
        let (_, v) = http("GET", &format!("/jobs/{id}"), &none, &ep.token)?;
        assert_eq!(
            (&v["state"], &v["done"]),
            (&json!("done"), &json!(3)),
            "{v}"
        );
        bed.sorted(3, 10)?;

        // То же через инструменты агента.
        fs::remove_dir_all(bed.path("out"))?;
        let (ok, text) = call_endpoint(&ep, "cluster_status", &none)?;
        assert!(ok && text.contains("sort-lines"), "{text}");
        let (ok, text) = thread::scope(|s| {
            let h = s.spawn(|| call_endpoint(&ep, "cluster_submit", &body));
            decide(&a, true);
            h.join().unwrap()
        })?;
        assert!(ok, "{text}");
        let id = serde_json::from_str::<Value>(&text)?["id"].clone();
        let (ok, text) = call_endpoint(&ep, "cluster_job", &json!({"id": id, "wait_sec": 20}))?;
        assert!(ok && text.contains("\"state\": \"done\""), "{text}");
        let (ok, _) = call_endpoint(&ep, "cluster_cancel", &json!({"id": 12345}))?;
        assert!(!ok);
        bed.sorted(3, 10)
    }

    /// Готовые шаблоны с настоящими программами, если они стоят на этом ПК. Два узла в
    /// одном процессе делят один компьютер, поэтому время здесь ничего не показывает.
    #[test]
    fn builtin_templates_run_real_programs() -> Result<()> {
        let Ok(ffmpeg) = find("ffmpeg.exe") else {
            println!("Нет ffmpeg, проверка пропущена");
            return Ok(());
        };
        let bed = Bed::new()?;
        let here = crate::profile::Profile::sample_cheap();
        let tools: Vec<_> = builtin()
            .into_iter()
            .filter(|t| {
                ["ffmpeg-h264", "ffmpeg-nvenc", "7zip-folders"].contains(&t.id.as_str())
                    && find(&t.program).is_ok()
                    && (!t.nvidia || here.nvenc())
            })
            .collect();
        let a = bed.node("A", 0, &tools)?;
        let b = bed.node("B", 0, &tools)?;
        pair(&a, &b, "Второй");
        // Показатели узлов в тесте ещё не измерены.
        for n in [&a, &b] {
            n.stats.lock().unwrap().profile = here.clone();
        }
        for k in 0..4 {
            let folder = bed.path("src").join(format!("папка {k}"));
            fs::create_dir_all(folder.join("внутри"))?;
            fs::write(
                folder.join("внутри").join("текст.txt"),
                format!("{k}").repeat(5000),
            )?;
            let clip = bed.path("src").join(format!("клип {k}.mkv"));
            let made = std::process::Command::new(&ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=s=640x360:r=25:d=2",
                ])
                .args(["-c:v", "libx264", "-preset", "ultrafast"])
                .arg(&clip)
                .status()?;
            ensure!(made.success(), "ffmpeg");
        }
        for t in tools {
            let mut spec = bed.spec(&t);
            spec.tool = None;
            spec.out_dir = bed.path(&t.id).display().to_string();
            let pattern = if t.input == Input::Folder {
                "папка*"
            } else {
                "*.mkv"
            };
            spec.inputs = vec![bed.path("src").join(pattern).display().to_string()];
            let job = start(&a, prepare(&a, &spec)?)?;
            let s = settle(&job, 90);
            assert_eq!((s.state, s.done), ("done", 4), "{s:#?}");
            println!(
                "{} · этот {} · второй {}",
                t.id,
                done_by(&s, crate::i18n::tr("Этот ПК")),
                done_by(&s, "Второй")
            );
            for r in job.results() {
                let path = job.out.join(&r.file);
                assert!(path.metadata()?.len() > 100, "{}", r.file);
                assert_eq!(crate::cluster_tools::sha256(&path)?, r.sha256);
            }
        }
        Ok(())
    }

    #[test]
    fn job_file_is_checked_before_start() -> Result<()> {
        let bed = Bed::new()?;
        let t = wait();
        let a = bed.node("A", 0, &[t.clone()])?;
        let good = bed.spec(&t);
        let bad = |change: &dyn Fn(&mut Spec)| {
            let mut s = good.clone();
            s.count = 3;
            change(&mut s);
            prepare(&a, &s).is_err()
        };
        assert!(!bad(&|_| {}));
        assert!(bad(&|s| s.count = 0), "нет ни номеров, ни входов");
        assert!(bad(&|s| s.count = 10_001));
        assert!(bad(&|s| s.first = u32::MAX));
        assert!(bad(&|s| s.inputs = vec![r"C:\x.txt".into()]));
        assert!(bad(&|s| s.out_dir = r"relative\dir".into()));
        assert!(bad(&|s| s.out_dir.push_str(r"\two\levels")));
        assert!(bad(&|s| s.needs.cores = 5000));
        assert!(bad(&|s| s.needs.vram_gib = 5000.));
        assert!(bad(&|s| {
            s.params.insert("secs".into(), json!("1 & calc"));
        }));
        assert!(bad(&|s| s.devices = vec!["нет такого".into()]));
        assert!(bad(
            &|s| s.devices = vec!["local".into(), "нет такого".into()]
        ));
        assert!(Spec::parse(r#"{"template":"x","unknown":1}"#).is_err());
        // Примеры из руководства — рабочие.
        let guide = include_str!("../docs/CLUSTER_RU.md");
        let mut examples = guide
            .split("```json")
            .skip(1)
            .map(|s| s.split("```").next().unwrap());
        let spec = Spec::parse(examples.next().unwrap())?;
        assert_eq!(spec.settings()?["crf"], "22");
        serde_json::from_str::<Template>(examples.next().unwrap())?.validate()?;

        let w = |p: &str, n: &str| {
            wild(
                &p.chars().collect::<Vec<_>>(),
                &n.chars().collect::<Vec<_>>(),
            )
        };
        assert!(w("*.mkv", "a.b.mkv") && w("f??.txt", "f01.txt") && w("*", ""));
        assert!(!w("*.mkv", "a.mkv.txt") && !w("f?.txt", "f01.txt"));
        Ok(())
    }
}
