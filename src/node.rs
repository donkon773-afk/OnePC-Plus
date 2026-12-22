use crate::store::{Device, Settings};
use crate::{actions::*, metrics::*, wire::*};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::Write,
    net::{TcpListener, UdpSocket},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
pub const VERSION_ERROR: &str =
    "Несовместимая версия протокола. Обновите программу на обеих машинах до OnePC Plus v5.";
/// Одновременных входящих соединений. Копирование, опрос и сеансы нескольких ПК идут
/// каждый своим соединением.
const CONNECTIONS: usize = 64;
/// Предел запроса: незнакомому ПК хватает короткого, а список блоков большого файла от ПК
/// с полным доступом занимает мегабайты.
const REQUEST: usize = 64 * 1024;
const PAIRED_REQUEST: usize = 8 * 1024 * 1024;
/// Предел текста в запросе владельцу, в символах. Более длинный отклоняется, а не режется:
/// согласие действует только на то, что владелец мог прочесть.
pub(crate) const PROMPT: usize = 20_000;
pub fn admin() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Access {
    Monitor,
    Full,
    Control,
}
pub struct Prompt {
    pub key: Key,
    pub source: String,
    pub request: String,
    pub pairing: bool,
    pub answer: mpsc::Sender<Option<Access>>,
    pub since: Instant,
}
pub struct Node {
    pub updates: crate::update::Updates,
    pub integration: crate::integration::Integration,
    pub agent: crate::agent::AgentNodeState,
    pub cluster: crate::cluster::ClusterState,
    pub selected_ip: Option<std::net::Ipv4Addr>,
    pub id: Identity,
    recent: Mutex<HashMap<Key, Instant>>,
    pub name: String,
    pub seen: Mutex<Vec<crate::discovery::Seen>>,
    pub(crate) settings: Mutex<Settings>,
    pub mode: crate::unified::Mode,
    _lock: File,
    pub network: Mutex<String>,
    pub stats: Mutex<Stats>,
    /// Последний снимок Monitor по каждому пиру — кэш для выбора исполнителя.
    pub peer_stats: Mutex<HashMap<Key, Stats>>,
    epochs: Mutex<HashMap<Key, usize>>,
    pub grants: Mutex<HashMap<Key, (Access, String)>>,
    pub prompts: Mutex<VecDeque<Prompt>>,
    log: Mutex<crate::audit::Log>,
    pub(crate) approvals: crate::approval::Approvals,
    #[cfg(test)]
    pub(crate) hooks: Hooks,
    pub events: Mutex<VecDeque<String>>,
    stopped: AtomicBool,
    active: AtomicUsize,
    /// Сколько запросов сопряжённых ПК выполняется сейчас, без опроса.
    running: AtomicUsize,
    strangers: crate::audit::Strangers,
    pub(crate) profile: std::path::PathBuf,
    pub tool: Mutex<Option<(String, Vec<String>)>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Serialize, Deserialize)]
pub struct Peer {
    pub addr: Addr,
    pub key: Key,
}
/// Поведение, которое в тестах нельзя получить от настоящего узла.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Hooks {
    /// Узел прежней версии: короткий предел запроса и ни одного нового запроса.
    pub old: AtomicBool,
    /// Владелец «не отвечает» уже через секунду.
    pub impatient: AtomicBool,
    /// Связь обрывается после следующей созданной папки, до ответа о ней.
    pub mute: AtomicBool,
}
#[cfg(test)]
impl Hooks {
    fn loses(&self, kind: &str, reply: &Reply) -> bool {
        kind == "MakeDir"
            && matches!(reply, Reply::Ok(_))
            && self.mute.swap(false, Ordering::Relaxed)
    }
    fn rejects(&self, r: &Request) -> bool {
        self.old.load(Ordering::Relaxed)
            && matches!(
                r,
                Request::CopyBegin(_)
                    | Request::CopyEnd(_)
                    | Request::ApprovalPending
                    | Request::CasGetBatch(_)
                    | Request::CasPutBatch(_)
            )
    }
}
/// Снимает отметку при любом выходе из операции.
struct Running<'a>(&'a AtomicUsize);
impl<'a> Running<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(count)
    }
}
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
/// Опрос раз в секунду: в журнале он вытеснил бы действия.
fn quiet(r: &Request) -> bool {
    matches!(
        r,
        Request::Monitor | Request::LinkState | Request::ApprovalPending
    )
}
/// Ожидание ответа, который зависит от размера: диск может отдавать и по 8 МиБ/с.
/// Пропавший ПК при этом замечает keepalive, а не таймаут.
fn patient(c: &Channel, bytes: u64) -> Result<()> {
    c.keepalive();
    c.read_timeout(100 + bytes / (8 * 1024 * 1024))
}
/// TCP и UDP на одном порту. При порте 0 система подбирает свободный только для TCP; если он
/// занят для UDP, берётся другой. Заданный порт менять нельзя: по нему узел ищут другие ПК.
fn sockets(
    ip: std::net::Ipv4Addr,
    port: u16,
    mut udp: impl FnMut(std::net::Ipv4Addr, u16) -> std::io::Result<UdpSocket>,
) -> std::io::Result<(TcpListener, UdpSocket)> {
    let mut left = if port == 0 { 20 } else { 1 };
    loop {
        left -= 1;
        let tcp = TcpListener::bind((ip, port))?;
        match udp(ip, tcp.local_addr()?.port()) {
            Ok(udp) => return Ok((tcp, udp)),
            Err(e) if left == 0 => return Err(e),
            Err(_) => {}
        }
    }
}
const NETWORK_CHECK: Duration = Duration::from_secs(3);
/// Адрес, на котором узел слушает.
struct Bound {
    net: (std::net::Ipv4Addr, u8),
    /// Снят — потоки этого адреса завершаются и освобождают порт.
    alive: Arc<AtomicBool>,
    /// Сколько проверок подряд адреса нет: одна неудачная проверка связь не рвёт.
    missed: u8,
}
impl Node {
    #[cfg(test)]
    pub fn start(addr: Addr, profile: &Path) -> Result<Arc<Self>> {
        Self::bind(Some(*addr.ip()), addr.port(), profile)
    }
    pub fn bind(
        selected: Option<std::net::Ipv4Addr>,
        mut port: u16,
        profile: &Path,
    ) -> Result<Arc<Self>> {
        let mut nets = interfaces();
        nets.sort();
        nets.dedup();
        nets.retain(|(ip, _)| selected.map_or(!ip.is_loopback(), |v| v == *ip));
        if selected.is_none() && nets.is_empty() {
            nets.push((std::net::Ipv4Addr::LOCALHOST, 32))
        }
        ensure!(!nets.is_empty(), "Выберите свой частный IPv4");
        let mut listeners = vec![];
        let mut errors = vec![];
        for (ip, prefix) in nets {
            let pair = (|| -> Result<_> {
                let (tcp, udp) = sockets(ip, port, |ip, port| UdpSocket::bind((ip, port)))?;
                tcp.set_nonblocking(true)?;
                udp.set_read_timeout(Some(Duration::from_millis(250)))?;
                port = tcp.local_addr()?.port();
                Ok((ip, prefix, tcp, udp))
            })();
            match pair {
                Ok(pair) => listeners.push(pair),
                Err(e) => errors.push(format!("{ip}:{port} · {e}")),
            }
        }
        let warning = errors.join("\n");
        ensure!(
            !listeners.is_empty(),
            "Порт занят или недоступен. {warning}"
        );
        let addr = Addr::new(listeners[0].0, port);
        let nets = listeners.iter().map(|l| (l.0, l.1)).collect();
        std::fs::create_dir_all(profile)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(profile.join("node.lock"))?;
        lock.try_lock()
            .context(crate::i18n::tr("Профиль уже открыт"))?;
        let settings = Settings::open(profile)?;
        let grants = settings
            .incoming
            .iter()
            .map(|d| (d.peer.key, (d.access, d.peer.addr.to_string())))
            .collect();
        let log = crate::audit::Log::open(profile)?;
        let node = Arc::new(Self {
            updates: crate::update::Updates::new(profile, &settings)?,
            integration: crate::integration::Integration::new()?,
            agent: crate::agent::AgentNodeState::open(profile, &settings.agent_trusted_peers),
            cluster: crate::cluster::ClusterState::open(settings.public, profile),
            selected_ip: selected,
            recent: Mutex::default(),
            id: Identity::load(addr, nets, &settings),
            settings: Mutex::new(settings),
            mode: Default::default(),
            _lock: lock,
            seen: Mutex::default(),
            network: Mutex::new(warning),
            name: sysinfo::System::host_name()
                .ok()
                .filter(|s| crate::discovery::valid(s))
                .unwrap_or_else(|| "PC".into()),
            stats: Mutex::default(),
            peer_stats: Mutex::default(),
            epochs: Mutex::default(),
            grants: Mutex::new(grants),
            prompts: Mutex::default(),
            log: Mutex::new(log),
            approvals: Default::default(),
            #[cfg(test)]
            hooks: Default::default(),
            events: Mutex::default(),
            stopped: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            strangers: Default::default(),
            profile: profile.to_owned(),
            tool: Mutex::default(),
        });
        node.audit(&crate::i18n::trs(format!("Старт {addr}")))?;
        crate::integration_http::start_server(&node)?;
        // Общий результат замера скорости: Meter его читает, а отдельный поток
        // меряет (один раз при старте, если кэш протух, и далее не чаще раза в
        // сутки) и складывает в папку профиля.
        let speed = Arc::new(Mutex::new(crate::profile::load_cached(profile)));
        {
            let speed = speed.clone();
            let dir = profile.to_owned();
            let weak = Arc::downgrade(&node);
            thread::spawn(move || {
                while weak.upgrade().is_some() {
                    // Замер — без удержания блокировки: sample() читает этот кэш
                    // и не должен ждать окончания замера. В тестах замер не
                    // запускаем: он не нужен и нагружает CPU параллельных тестов.
                    // Многопоточный замер на долю секунды занимает весь процессор, поэтому
                    // во время полноэкранной игры он откладывается.
                    if !cfg!(test)
                        && speed.lock().unwrap().outdated()
                        && !crate::profile::fullscreen_game()
                    {
                        let fresh = crate::profile::bench_speed();
                        let mut s = speed.lock().unwrap();
                        *s = fresh;
                        crate::profile::save(&dir, &s);
                    }
                    for _ in 0..60 {
                        if weak.upgrade().is_none() {
                            return;
                        }
                        thread::sleep(Duration::from_secs(1));
                    }
                }
            });
        }
        let weak = Arc::downgrade(&node);
        thread::spawn(move || {
            let mut meter = Meter::new(speed);
            while let Some(n) = weak.upgrade() {
                *n.stats.lock().unwrap() = meter.sample();
                drop(n);
                thread::sleep(Duration::from_secs(1));
            }
        });
        let mut bound: Vec<Bound> = listeners
            .into_iter()
            .map(|(ip, prefix, tcp, udp)| node.attend(ip, prefix, tcp, udp))
            .collect();
        // Выбранный вручную адрес не меняем; при автоматическом выборе следим за сетью. Без этого узел,
        // запущенный раньше сети (автозапуск после перезагрузки), навсегда остался бы на 127.0.0.1.
        if selected.is_none() {
            let weak = Arc::downgrade(&node);
            thread::spawn(move || {
                loop {
                    thread::sleep(NETWORK_CHECK);
                    let Some(n) = weak.upgrade() else { break };
                    if n.stopped() {
                        break;
                    }
                    let mut found = interfaces();
                    found.retain(|(ip, _)| !ip.is_loopback());
                    n.follow_network(&found, &mut bound);
                }
            });
        }
        Ok(node)
    }
    /// Приём соединений и поиск на одном адресе, пока узел работает и адрес не отпущен.
    fn attend(
        self: &Arc<Self>,
        ip: std::net::Ipv4Addr,
        prefix: u8,
        tcp: TcpListener,
        udp: UdpSocket,
    ) -> Bound {
        let alive = Arc::new(AtomicBool::new(true));
        self.listen(udp, ip, prefix, &alive);
        let weak = Arc::downgrade(self);
        let open = alive.clone();
        thread::spawn(move || {
            loop {
                let Some(n) = weak.upgrade() else { break };
                if n.stopped() || !open.load(Ordering::Acquire) {
                    break;
                }
                match tcp.accept() {
                    Ok((s, std::net::SocketAddr::V4(a)))
                        if same_subnet(ip, prefix, *a.ip())
                            && n.active.load(Ordering::Relaxed) < CONNECTIONS =>
                    {
                        n.active.fetch_add(1, Ordering::Relaxed);
                        thread::spawn(move || {
                            if let Err(e) = n.accept(s, a)
                                && (n.acquainted(*a.ip()) || n.strangers.allows(*a.ip()))
                            {
                                let _ = n.audit(&crate::i18n::trs(format!("{a} ошибка {e}")));
                            }
                            n.active.fetch_sub(1, Ordering::Relaxed);
                        });
                    }
                    _ => {
                        drop(n);
                        thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        });
        Bound {
            net: (ip, prefix),
            alive,
            missed: 0,
        }
    }
    /// Подключает появившиеся адреса и отпускает пропавшие. Установленные соединения не трогает.
    fn follow_network(
        self: &Arc<Self>,
        found: &[(std::net::Ipv4Addr, u8)],
        bound: &mut Vec<Bound>,
    ) {
        let port = self.id.addr.port();
        let before = self.id.nets();
        for &(ip, prefix) in found {
            if bound.iter().any(|b| b.net == (ip, prefix)) {
                continue;
            }
            // Адрес ещё проверяется системой или порт занят: повторим при следующей проверке.
            let Ok((tcp, udp)) = sockets(ip, port, |ip, port| UdpSocket::bind((ip, port))) else {
                continue;
            };
            if tcp.set_nonblocking(true).is_err()
                || udp.set_read_timeout(Some(Duration::from_millis(250))).is_err()
            {
                continue;
            }
            bound.push(self.attend(ip, prefix, tcp, udp));
            let failed = format!("{ip}:{port} · ");
            let mut warning = self.network.lock().unwrap();
            *warning = warning
                .lines()
                .filter(|l| !l.starts_with(&failed))
                .collect::<Vec<_>>()
                .join("\n");
        }
        // 127.0.0.1 — временная замена, пока сети нет.
        let real = bound.iter().any(|b| found.contains(&b.net));
        bound.retain_mut(|b| {
            b.missed = if found.contains(&b.net) { 0 } else { b.missed + 1 };
            let fallback = b.net.0 == std::net::Ipv4Addr::LOCALHOST;
            let keep = if fallback { !real } else { b.missed < 3 };
            if !keep {
                b.alive.store(false, Ordering::Release);
            }
            keep
        });
        let now: Vec<_> = bound.iter().map(|b| b.net).collect();
        if now != before {
            let list: Vec<_> = now.iter().map(|n| format!("{}:{port}", n.0)).collect();
            self.id.set_nets(now);
            let _ = self.audit(&crate::i18n::trs(format!("Адреса узла: {}", list.join(", "))));
        }
    }
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    pub fn shutdown(&self) {
        // Serialize against persistence. A late approval must not restore access.
        let _settings = self.settings.lock().unwrap();
        self.mode.stop(None);
        self.agent.shutdown();
        self.stopped.store(true, Ordering::Release);
        self.integration.shutdown();
        self.grants.lock().unwrap().clear();
        self.prompts.lock().unwrap().clear();
    }
    /// Есть ли работа, которую оборвал бы перезапуск ради обновления: своя, другого ПК или
    /// ждущая ответа владельца.
    pub fn occupied(&self) -> bool {
        self.mode.busy()
            || self.integration.has_any_active_workload()
            || self.agent.is_active()
            || self.cluster.active()
            || self.approvals.busy()
            || self.running.load(Ordering::Acquire) > 0
            || !self.prompts.lock().unwrap().is_empty()
    }
    /// Принадлежит ли адрес сопряжённому ПК.
    fn acquainted(&self, ip: std::net::Ipv4Addr) -> bool {
        let s = self.settings.lock().unwrap();
        let mut all = s.incoming.iter().chain(&s.outgoing);
        all.any(|d| *d.peer.addr.ip() == ip)
    }
    pub fn receiving(&self, key: Key) -> bool {
        self.recent
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|at| at.elapsed().as_secs() < 5)
    }
    pub fn audit(&self, msg: &str) -> Result<()> {
        let line = format!(
            "{} {}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_secs(),
            crate::audit::clip(msg).replace(['\r', '\n'], " ")
        );
        self.log.lock().unwrap().line(&line)?;
        let mut events = self.events.lock().unwrap();
        events.push_front(line);
        events.truncate(150);
        Ok(())
    }
    pub fn known(&self) -> (Vec<Device>, Vec<Device>) {
        let s = self.settings.lock().unwrap();
        (s.incoming.clone(), s.outgoing.clone())
    }
    pub fn changed(&self, p: Peer, name: &str) -> bool {
        let s = self.settings.lock().unwrap();
        let all = s.incoming.iter().chain(&s.outgoing);
        !all.clone().any(|d| d.peer.key == p.key)
            && all
                .into_iter()
                .any(|d| d.peer.addr == p.addr || d.name.eq_ignore_ascii_case(name))
    }
    fn remember(&self, device: Device, incoming: bool, epoch: usize) -> Result<()> {
        let mut s = self.settings.lock().unwrap();
        ensure!(!self.stopped(), "Узел остановлен");
        let key = device.peer.key;
        ensure!(self.epoch(key) == epoch, "Разрешение отозвано");
        let mut update = s.clone();
        let list = if incoming {
            &mut update.incoming
        } else {
            &mut update.outgoing
        };
        list.retain(|d| d.peer.key != key);
        list.push(device.clone());
        update.save(&self.profile)?;
        *s = update;
        self.updates.trust(key, epoch);
        if incoming {
            self.grants
                .lock()
                .unwrap()
                .insert(key, (device.access, device.peer.addr.to_string()));
        }
        drop(s);
        if let Some(dev_json) = self.build_peer_device_json(key) {
            self.integration.emit(
                "device_added",
                serde_json::json!({
                    "device_id": code(&key),
                    "device": dev_json,
                }),
                false,
            );
        }
        Ok(())
    }
    pub(crate) fn epoch(&self, key: Key) -> usize {
        self.epochs
            .lock()
            .unwrap()
            .get(&key)
            .copied()
            .unwrap_or_default()
    }
    pub fn forget(&self, key: Key) -> Result<()> {
        let mut s = self.settings.lock().unwrap();
        self.mode.stop(Some(key));
        self.grants.lock().unwrap().remove(&key);
        self.updates.forget(key);
        *self.epochs.lock().unwrap().entry(key).or_default() += 1;
        // Revoke immediately. On I/O failure keep a visible row for retry.
        let mut update = s.clone();
        update.owners.retain(|o| o.peer != key);
        update.incoming.retain(|d| d.peer.key != key);
        update.outgoing.retain(|d| d.peer.key != key);
        update.link_allowed_peers.retain(|k| k != &key);
        update.agent_trusted_peers.retain(|k| k != &key);
        self.integration
            .cancel_jobs_for_device(key, "trust_revoked");
        self.integration.set_workload(key, None);
        self.integration.remotes.lock().unwrap().remove(&key);
        self.integration.lan.lock().unwrap().remove(&key);
        self.agent.clear_remote_activity(key);
        self.prompts.lock().unwrap().retain(|q| q.key != key);
        self.approvals.forget(key);
        let log = self.audit(&crate::i18n::trs(format!("Отзыв {}", code(&key))));
        update.save(&self.profile).context(crate::i18n::tr(
            "Отзыв не записан на диск. Повторите перед выходом",
        ))?;
        *s = update;
        drop(s);
        // Доверия больше нет и на диске, помнить об остановке незачем.
        self.agent.resume(key);
        self.integration.emit(
            "device_removed",
            serde_json::json!({
                "device_id": code(&key),
                "reason": "trust_revoked",
            }),
            false,
        );
        log
    }
    #[cfg(test)]
    pub fn revoke(&self, key: Key) {
        self.forget(key).unwrap()
    }
    pub fn pair(&self, p: Peer, name: String) -> Result<String> {
        let epoch = self.epoch(p.key);
        let Reply::Ok(answer) = self.call(p, Request::Pair, "")? else {
            bail!(VERSION_ERROR)
        };
        let access = match answer.as_str() {
            "Monitor" => Access::Monitor,
            "Full" => Access::Full,
            "Control" => Access::Control,
            _ => bail!(VERSION_ERROR),
        };
        self.remember(
            Device {
                peer: p,
                name,
                access,
            },
            false,
            epoch,
        )?;
        Ok(answer)
    }
    pub(crate) fn describe(r: &Request) -> String {
        match r {
            Request::Control(w, o) => crate::i18n::trs(format!(
                "Управление окном PID {} · системный ввод {}",
                w.pid, o.full
            )),
            Request::Stream(t, o, _) => crate::i18n::trs(format!(
                "Видеосеанс · {} · системный ввод {}",
                t.label(),
                o.full
            )),
            Request::Batch(_) => crate::i18n::tr("Очередь расчётов").into(),
            Request::Cluster(ask) => ask.describe(),
            Request::Icons(paths) => crate::i18n::trs(format!("Значки · {} объектов", paths.len())),
            Request::Restore(path) => crate::i18n::trs(format!("Восстановить из корзины {path:?}")),
            Request::Recycle(path) => crate::i18n::trs(format!("Переместить в корзину {path:?}")),
            Request::Rename(path, name) => {
                crate::i18n::trs(format!("Переименовать {path:?} в {name:?}"))
            }
            Request::Shortcut(path, target) => {
                crate::i18n::trs(format!("Создать ярлык {path:?} → {target:?}"))
            }
            Request::OpenFile(path) => crate::i18n::trs(format!("Открыть файл в Windows {path:?}")),
            Request::Console(exe, args) => {
                crate::i18n::trs(format!("Console({exe:?}, {} арг.)", args.len()))
            }
            Request::Run(exe, args) => {
                crate::i18n::trs(format!("Run({exe:?}, {} арг.)", args.len()))
            }
            Request::CopyBegin(p) => format!(
                "CopyBegin({:?}, {} + {}, {:?})",
                p.dst, p.files, p.folders, p.bytes
            ),
            Request::LinkState => "LinkState".into(),
            Request::LinkStartAgent(mode, wait) => {
                format!("LinkStartAgent({mode:?}, wait={wait}s)")
            }
            Request::LinkDeploy(spec) => {
                format!("LinkDeploy({}, {})", spec.action, spec.channel)
            }
            Request::LinkActivity(n) => format!("LinkActivity(active={})", n.active),
            Request::AgentShell { shell, command, .. } => crate::i18n::trs(format!(
                "AgentShell({shell}, {:?}, символов: {})",
                command.chars().take(80).collect::<String>(),
                command.chars().count()
            )),
            Request::AgentWriteFile { path, content, .. } => {
                crate::i18n::trs(format!("AgentWriteFile({path:?}, {} байт)", content.len()))
            }
            Request::AgentEditFile { path, .. } => format!("AgentEditFile({path:?})"),
            Request::AgentSearch { path, pattern, .. } => {
                format!("AgentSearch({path:?}, {pattern:?})")
            }
            Request::AgentRollback { backup_id } => format!("AgentRollback({backup_id})"),
            Request::AgentActivity { active, label, .. } => {
                format!("AgentActivity(active={active}, {label:?})")
            }
            _ => crate::cas_net::describe(r).unwrap_or_else(|| format!("{r:?}")),
        }
    }
    pub(crate) fn ask(&self, key: Key, source: String, r: &Request) -> Result<Access> {
        let (answer, rx) = mpsc::channel();
        // Never hold the prompt queue while reading settings (forget takes both).
        let request = match r {
            Request::EasyPair(name, port) => {
                let peer = Peer {
                    key,
                    addr: Addr::new(source.parse()?, *port),
                };
                let warning = if self.changed(peer, name) {
                    crate::i18n::tr("ВНИМАНИЕ! Ключ знакомого устройства изменился. Проверьте замену на втором ПК. Старые права отзовите отдельно.\n")
                } else {
                    ""
                };
                crate::i18n::trs(format!(
                    "{warning}ПК {name} ({source}:{port}) хочет подключиться. Разрешайте только свой ожидаемый запрос."
                ))
            }
            Request::Control(w, o) => crate::i18n::trs(format!(
                "ОТДЕЛЬНОЕ РАЗРЕШЕНИЕ · показ окна · {} до отключения (Ctrl+Alt+F10)\n{w:?}",
                if o.game {
                    crate::i18n::tr("ПОЛНОЕ УПРАВЛЕНИЕ: системные мышь и клавиатура · игровой режим")
                } else if o.full {
                    crate::i18n::tr("ПОЛНОЕ УПРАВЛЕНИЕ: системные мышь и клавиатура")
                } else {
                    crate::i18n::tr("мягкое управление")
                }
            )),
            Request::Unified => crate::i18n::tr("Первое включение единого компьютера. Разрешить этому ПК задать пароль пары? С этим паролем без отдельных запросов будут доступны обмен текстом, передача новых файлов в Inbox, создание папок, списки окон и мониторов. Команды, запуск программ и правка файлов по-прежнему потребуют подтверждения.").into(),
            Request::Monitors => crate::i18n::tr("Показать список мониторов без доступа к изображению").into(),
            Request::Stream(t,o,_) => crate::i18n::trs(format!("ОТДЕЛЬНОЕ РАЗРЕШЕНИЕ · {} · {} · остановка Ctrl+Alt+F10{}",
                t.label(), if o.full {crate::i18n::tr("ПОЛНОЕ УПРАВЛЕНИЕ · SendInput, мышь и клавиатура")}else{crate::i18n::tr("мягкое управление")},
                if t.is_desktop(){crate::i18n::tr(" · весь монитор и обмен текстом буфера в обе стороны по команде. В едином режиме доступны системные сочетания.")}else{""})),
            Request::Windows => crate::i18n::tr("Показать список заголовков доступных окон (без управления)").into(),
            Request::Batch(plan) => crate::i18n::trs(format!(
                "Разрешить обработку очереди до отключения? Только доверенные данные и программы.\n{plan:?}"
            )),
            Request::Cluster(ask) => ask.prompt(),
            Request::LinkDeploy(spec) => crate::i18n::trs(format!(
                "Установить/обновить BlackFox Link (действие: {}, канал: {}, версия: {})? Пакет будет проверен подписью владельца Ed25519.",
                spec.action,
                spec.channel,
                spec.target_version.as_deref().unwrap_or(crate::i18n::tr("последняя"))
            )),
            Request::AgentShell {
                shell,
                command,
                cwd,
                ..
            } => {
                // Размер — в первой строке: конец длинной команды виден только прокруткой. Сама
                // команда показывается дословно, без перевода. Папку тоже прислал другой ПК:
                // переводы строк в ней отодвинули бы команду за край окна.
                let mut text = crate::i18n::trs(format!(
                    "Агент · выполнить команду ({shell}) · символов: {}, строк: {}",
                    command.chars().count(),
                    command.lines().count()
                ));
                if let Some(dir) = cwd.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
                    text += "\n";
                    text += &crate::i18n::trs(format!("Рабочая папка: {dir:?}"));
                }
                text + "\n" + command
            }
            Request::AgentWriteFile {
                path,
                content,
                overwrite,
                ..
            } => crate::i18n::trs(format!(
                "Агент · записать файл {path} ({} байт, перезапись: {overwrite}). Будет создана резервная копия.",
                content.len()
            )),
            Request::AgentEditFile { path, .. } => crate::i18n::trs(format!(
                "Агент · отредактировать файл {path}. Будет создана резервная копия."
            )),
            Request::AgentRollback { backup_id } => {
                crate::i18n::trs(format!("Агент · откатить файл из резервной копии {backup_id}"))
            }
            Request::Restore(_) | Request::OpenFile(_) | Request::Recycle(_) | Request::Rename(..) | Request::Shortcut(..) => Self::describe(r),
            _ => crate::approval::question(r).unwrap_or_else(|| format!("{r:?}")),
        };
        let length = request.chars().count();
        ensure!(
            length <= PROMPT,
            "Владелец не увидит запрос целиком: символов {length}, предел {PROMPT}. Разделите его или передайте команду файлом"
        );
        let mut queue = self.prompts.lock().unwrap();
        ensure!(!self.stopped(), "Узел остановлен");
        queue.push_back(Prompt {
            key,
            source,
            request,
            pairing: matches!(r, Request::EasyPair(..)),
            answer,
            since: Instant::now(),
        });
        drop(queue);
        let answer = crate::approval::ANSWER;
        #[cfg(test)]
        let answer = if self.hooks.impatient.load(Ordering::Relaxed) {
            Duration::from_secs(1)
        } else {
            answer
        };
        match rx.recv_timeout(answer) {
            Ok(answer) => answer.context(crate::i18n::tr("Отклонено владельцем")),
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("{}", self.no_answer(key, r)),
            // Окно запроса закрыто вместе с узлом или с отзывом доверия.
            Err(_) => bail!("Запрос отменён на том ПК"),
        }
    }
    pub(crate) fn serve(&self, c: &mut Channel, addr: Addr) -> Result<()> {
        let key = c.peer;
        // Reject both legacy representations before asking for any grant.
        let granted = self.grants.lock().unwrap().get(&key).map(|g| g.0);
        let known = granted.is_some_and(|a| a != Access::Monitor);
        #[cfg(test)]
        let known = known && !self.hooks.old.load(Ordering::Relaxed);
        let raw: serde_json::Value = c.get(if known { PAIRED_REQUEST } else { REQUEST })?;
        if raw == "Pair" || raw.get("Pair").is_some() {
            return c.put(&Reply::Error(VERSION_ERROR.into()));
        }
        let kind = match &raw {
            serde_json::Value::String(name) => name.clone(),
            other => other
                .as_object()
                .and_then(|o| o.keys().next().cloned())
                .unwrap_or_default(),
        };
        let Ok(r) = serde_json::from_value::<Request>(raw) else {
            return c.put(&Reply::Error(VERSION_ERROR.into()));
        };
        if matches!(r, Request::PlusPair | Request::Pair) {
            return c.put(&Reply::Error(VERSION_ERROR.into()));
        }
        #[cfg(test)]
        if self.hooks.rejects(&r) {
            return c.put(&Reply::Error(VERSION_ERROR.into()));
        }
        let label = format!("{} {}", addr.ip(), code(&key));
        let unified = matches!(r, Request::Unified);
        let polling = quiet(&r);
        // Отказ может прийти раньше, чем та сторона дошлёт данные.
        let upload = matches!(
            r,
            Request::Write(..)
                | Request::Inbox(..)
                | Request::Compute(..)
                | Request::CasPut(..)
                | Request::CasPutBatch(_)
        );
        // Число и текст запросов ПК без сопряжения ничем не ограничены, поэтому о них — короткая
        // и редкая запись. Просьба о подключении ждёт владельца, частой она не бывает.
        let pairing = matches!(&r, Request::EasyPair(name, port)
            if *port > 0 && crate::discovery::valid(name));
        let logged =
            !polling && (granted.is_some() || pairing || self.strangers.allows(*addr.ip()));
        if logged && (granted.is_some() || pairing) {
            self.audit(&format!("{label} {}", Self::describe(&r)))?;
        } else if logged {
            self.audit(&crate::i18n::trs(format!(
                "{label} {kind} · без сопряжения"
            )))?;
        }
        let result = (|| -> Result<Reply> {
            ensure!(!self.stopped(), "Узел остановлен");
            let access = || self.grants.lock().unwrap().get(&key).map(|g| g.0);
            if let Request::EasyPair(ref name, port) = r {
                ensure!(
                    port > 0 && crate::discovery::valid(name),
                    "Неверное имя или порт"
                );
                let peer = Peer {
                    key,
                    addr: Addr::new(*addr.ip(), port),
                };
                let epoch = self.epoch(key);
                let a = if let Some(a) = access() {
                    a
                } else {
                    let a = self.ask(key, addr.ip().to_string(), &r)?;
                    ensure!(
                        a == Access::Monitor || admin() || (cfg!(test) && addr.ip().is_loopback()),
                        "Требуются права администратора"
                    );
                    self.remember(
                        Device {
                            peer,
                            name: name.clone(),
                            access: a,
                        },
                        true,
                        epoch,
                    )?;
                    a
                };
                return Ok(Reply::Ok(format!("v5:{a:?}")));
            }
            ensure!(access().is_some(), "Сначала сопряжение");
            if matches!(r, Request::ApprovalPending) {
                return Ok(Reply::Size(self.pending_for(key)));
            }
            if polling {
                self.recent.lock().unwrap().insert(key, Instant::now());
                if matches!(r, Request::LinkState) {
                    return self.handle_link_rpc(key, addr, r);
                }
                return Ok(Reply::Stats(self.stats.lock().unwrap().clone()));
            }
            let _running = Running::new(&self.running);
            if matches!(r, Request::LinkActivity(_)) {
                return self.handle_link_rpc(key, addr, r);
            }
            if matches!(r, Request::Unified) {
                return self.receive_mode(c, addr);
            }
            let generation = || {
                self.epochs
                    .lock()
                    .unwrap()
                    .get(&key)
                    .copied()
                    .unwrap_or_default()
            };
            let epoch = generation();
            let session = self.mode.permit(key, &r);
            let check = || {
                if let Some(ref flag) = session {
                    ensure!(flag.alive(), "Единый компьютер выключен");
                }
                ensure!(!self.stopped(), "Узел остановлен");
                ensure!(epoch == generation(), "Разрешения изменены");
                let level = access();
                ensure!(
                    matches!(level, Some(Access::Full | Access::Control)),
                    "Полный доступ не разрешён"
                );
                ensure!(
                    admin() || (cfg!(test) && addr.ip().is_loopback()),
                    "Перезапустите принимающий узел от администратора"
                );
                Ok(())
            };
            check()?;
            match &r {
                Request::Inbox(name, size) => {
                    ensure!(session.is_some(), "Сначала включите единый компьютер");
                    let path = self.inbox_path(name, *size)?;
                    return execute(c, Request::Write(path, *size), check);
                }
                Request::VideoTools => {
                    crate::pool::tools()?;
                    return Ok(Reply::Ready);
                }
                Request::LinkStartAgent(..) | Request::LinkDeploy(_) => {
                    return self.handle_link_rpc(key, addr, r);
                }
                Request::Monitors | Request::Stream(..) => {
                    use crate::video;
                    ensure!(
                        access() == Some(Access::Control),
                        "Управление окнами не разрешено"
                    );
                    ensure!(crate::capture::unlocked(), "Рабочий стол заблокирован");
                    if let Request::Stream(t, o, _) = &r {
                        t.validate(*o)?;
                    }
                    let mode = self.mode.permit(key, &Request::Windows);
                    if matches!(r, Request::Stream(..)) || mode.is_none() {
                        self.ask(key, addr.to_string(), &r)?;
                    }
                    let authorized = || {
                        check()?;
                        ensure!(access() == Some(Access::Control));
                        if let Some(flag) = &mode {
                            ensure!(flag.alive(), "Единый компьютер выключен");
                        }
                        Ok(())
                    };
                    authorized()?;
                    if let Request::Stream(t, o, udp) = r {
                        self.audit(&crate::i18n::trs(format!(
                            "{label} · разрешено · {}",
                            t.label()
                        )))?;
                        return video::serve(&self.id, c, t, o, udp, mode.is_some(), authorized);
                    }
                    return Ok(Reply::Monitors(video::desktop::list()?));
                }
                Request::Control(..) | Request::Windows | Request::Batch(_) => {
                    if let Request::Control(w, _) = &r {
                        ensure!(
                            access() == Some(Access::Control),
                            "Управление окнами не разрешено"
                        );
                        w.verify()?;
                    }
                    if session.is_none() {
                        self.ask(key, addr.to_string(), &r)?;
                    }
                    check()?;
                    return match r {
                        Request::Windows => Ok(Reply::Windows(crate::capture::list())),
                        Request::Control(w, o) => {
                            self.audit(&crate::i18n::trs(format!(
                                "{label} · разрешено управление окном PID {}",
                                w.pid
                            )))?;
                            crate::capture::serve(c, w, o, check)
                        }
                        Request::Batch(plan) => crate::pool::serve(self, c, plan, check),
                        _ => unreachable!(),
                    };
                }
                _ => (),
            }
            if let Request::Compute(Job::External, size) = r {
                let (exe, args) = self
                    .tool
                    .lock()
                    .unwrap()
                    .clone()
                    .context(crate::i18n::tr("Внешняя команда не настроена"))?;
                let path = checked(&exe)?;
                ensure!(
                    path.is_file()
                        && path
                            .extension()
                            .is_some_and(|x| x.eq_ignore_ascii_case("exe"))
                );
                ensure!(
                    size <= 1024 * 1024 * 1024,
                    "Вход внешней команды больше 1 ГиБ"
                );
                let run = Request::Run(exe, args.clone());
                self.audit(&format!("{label} {} + input.bin", Self::describe(&run)))?;
                self.ask(
                    key,
                    crate::i18n::trs(format!("{addr} · файл {size} байт последним аргументом")),
                    &run,
                )?;
                check()?;
                let dir = tempfile::tempdir_in(&self.profile)?;
                let input = dir.path().join("input.bin");
                let mut file = File::create_new(&input)?;
                c.put(&Reply::Ready)?;
                receive(c, size, |b| Ok(file.write_all(b)?), check)?;
                drop(file);
                check()?;
                let mut child = std::process::Command::new(path)
                    .args(args)
                    .arg(&input)
                    .spawn()?;
                let start = Instant::now();
                loop {
                    if let Some(status) = child.try_wait()? {
                        return Ok(Reply::Ok(status.to_string()));
                    }
                    if start.elapsed().as_secs() >= 60 || check().is_err() {
                        child.kill()?;
                        child.wait()?;
                        bail!("Время истекло или доступ отозван");
                    }
                    thread::sleep(Duration::from_millis(40));
                }
            }
            match r {
                Request::CopyBegin(plan) => return self.copy_begin(key, addr, plan),
                Request::CopyEnd(dst) => return self.copy_end(key, &dst),
                _ => {}
            }
            let r = match crate::cas_net::serve(self, c, r, &check, session.is_some(), key, addr)? {
                Ok(reply) => return Ok(reply),
                Err(r) => r,
            };
            let r = match crate::cluster::serve(self, c, r, &check, addr.to_string())? {
                Ok(reply) => return Ok(reply),
                Err(r) => r,
            };
            // Команды и правки агента на этом ПК — как Console/Write: владелец подтверждает
            // каждую, и в режиме единого компьютера тоже (режимы доступа агента действуют только
            // на стороне того, кто его запустил, и не заменяют согласия владельца этого ПК).
            // «Доверенная пара» (включается владельцем этого ПК в его интерфейсе) снимает подтверждение;
            // жёсткие запреты агента проверяются в serve_agent_rpc в любом случае.
            let mut by_trust = false;
            if matches!(
                r,
                Request::AgentShell { .. }
                    | Request::AgentWriteFile { .. }
                    | Request::AgentEditFile { .. }
                    | Request::AgentRollback { .. }
            ) {
                // Проверка и до вопроса (незачем спрашивать об отклонённом), и после ответа.
                let not_killed = || -> Result<()> {
                    ensure!(
                        !self.agent.is_remote_killed(key),
                        "Агент остановлен пользователем на этом устройстве"
                    );
                    Ok(())
                };
                not_killed()?;
                by_trust = self.trusts(key);
                if by_trust {
                    let kind = match &r {
                        Request::AgentShell { .. } => crate::i18n::tr("команда"),
                        Request::AgentWriteFile { .. } => crate::i18n::tr("запись файла"),
                        Request::AgentEditFile { .. } => crate::i18n::tr("правка файла"),
                        _ => crate::i18n::tr("откат правки"),
                    };
                    self.audit(&crate::i18n::trs(format!(
                        "{} агент · {kind} без подтверждения (доверенная пара)",
                        code(&key)
                    )))?;
                } else {
                    self.ask(key, addr.to_string(), &r)?;
                }
                not_killed()?;
                check()?;
            }
            // Команда, начатая без вопроса, идёт, только пока действует «доверенная пара».
            let allowed = || {
                if by_trust {
                    self.not_stopped(key, true)?;
                }
                check()
            };
            let r = match crate::agent::tools::serve_agent_rpc(self, c, r, &allowed, key, addr)? {
                Ok(reply) => return Ok(reply),
                Err(r) => r,
            };
            if session.is_none() && matches!(r, Request::MakeDir(_) | Request::Write(..)) {
                let shown = self.allow_new(key, addr, &r)?;
                return execute(c, r, || {
                    self.not_stopped(key, shown.is_some())?;
                    self.approvals.touch(key);
                    check()
                });
            }
            if session.is_none()
                && matches!(
                    r,
                    Request::Delete(_)
                        | Request::Rename(..)
                        | Request::Recycle(_)
                        | Request::Shortcut(..)
                        | Request::Restore(_)
                        | Request::OpenFile(_)
                        | Request::Console(..)
                        | Request::Run(..)
                        | Request::Stop(_)
                )
            {
                self.ask(key, addr.to_string(), &r)?;
            }
            execute(c, r, check)
        })();
        let reply = result.unwrap_or_else(|e| Reply::Error(e.to_string()));
        if logged {
            let status = match &reply {
                Reply::Error(e) => crate::i18n::trs(format!("отказ {e}")),
                Reply::Ok(s) => s.clone(),
                _ => "OK".into(),
            };
            self.audit(&format!("{label} {status}"))?;
        }
        if unified && matches!(reply, Reply::Ready) {
            return Ok(());
        }
        #[cfg(test)]
        if self.hooks.loses(&kind, &reply) {
            c.shutdown();
            return Ok(());
        }
        c.put(&reply)?;
        if upload && matches!(reply, Reply::Error(_)) {
            c.drain();
        }
        Ok(())
    }
    pub fn call(&self, p: Peer, r: Request, local: &str) -> Result<Reply> {
        self.transfer(p, r, local, |_, _| {})
    }
    pub fn transfer(
        &self,
        p: Peer,
        r: Request,
        local: &str,
        progress: impl Fn(u64, u64),
    ) -> Result<Reply> {
        if !quiet(&r) {
            self.audit(&format!(
                "→ {} {} {}",
                p.addr,
                code(&p.key),
                Self::describe(&r)
            ))?;
        }
        let mut c = self.id.connect(p.addr, p.key)?;
        match r {
            Request::Monitor => c.read_timeout(3)?,
            Request::Console(..) => c.read_timeout(145)?, // 75s approval + 60s execution + pipe drains
            Request::AgentShell { timeout_sec, .. } => {
                c.read_timeout(u64::from(timeout_sec.clamp(1, 300)) + 85)?
            }
            Request::CasAssemble(ref m, _) => patient(&c, m.size)?,
            Request::CasFetch(_, ref h) => patient(&c, (h.len() * crate::cas::CHUNK) as u64)?,
            _ => {}
        }
        if matches!(r, Request::Pair) {
            c.put(&Request::EasyPair(self.name.clone(), self.id.addr.port()))?;
        } else {
            c.put(&r)?;
        }
        let get = |c: &mut Channel| -> Result<Reply> {
            match c.get(32 * 1024 * 1024)? {
                Reply::Error(e) => Err(Refused(e).into()),
                v => Ok(v),
            }
        };
        // Большой файл та сторона режет на блоки минутами. Его размер узнаём, только когда
        // ответа нет сразу: мелким файлам лишний запрос ни к чему.
        if let Request::CasPublish(path) = &r
            && !c.answered(Duration::from_secs(5))
            && let Ok(Reply::FileInfo(size, ..)) = self.call(p, Request::Inspect(path.clone()), "")
        {
            patient(&c, size)?;
        }
        let waiting = self.watch_answer(&c, p, &r);
        let first = get(&mut c).map_err(|e| self.explain(p, &r, e))?;
        drop(waiting);
        let start = Instant::now();
        match (r, first) {
            (Request::Pair, Reply::Ok(v)) => Ok(Reply::Ok(
                v.strip_prefix("v5:").context(VERSION_ERROR)?.into(),
            )),
            (Request::Read(_), Reply::Size(size)) => {
                c.bulk()?;
                save(&mut c, local, size, || Ok(()), progress)?;
                self.note_speed(p.key, size, start.elapsed());
                // Файл принят до конца и уже на месте: обрыв перед последним ответом — не ошибка.
                match get(&mut c) {
                    Err(e) if !e.is::<Refused>() => {
                        Ok(Reply::Ok(crate::i18n::trs(format!("{size} байт"))))
                    }
                    done => done,
                }
            }
            (
                Request::Write(_, size) | Request::Inbox(_, size) | Request::Compute(_, size),
                Reply::Ready,
            ) => {
                let mut f = File::open(checked(local)?)?;
                c.bulk()?;
                send_file(&mut c, &mut f, size, || Ok(()), progress)?;
                // Последние мегабайты ещё пишутся на диск той стороны.
                patient(&c, size)?;
                let done = get(&mut c)?;
                self.note_speed(p.key, size, start.elapsed());
                Ok(done)
            }
            (_, other) => Ok(other),
        }
    }
    /// Вариант `call` с мгновенной отменой через `CancelToken` (закрывает сокет при «Стоп»).
    #[allow(dead_code)]
    pub fn call_cancellable(
        &self,
        p: Peer,
        r: Request,
        cancel: Option<&Arc<crate::agent::http::CancelToken>>,
    ) -> Result<Reply> {
        if cancel.is_some_and(|c| c.is_stopped()) {
            bail!("Остановлено пользователем");
        }
        self.audit(&format!(
            "→ {} {} {}",
            p.addr,
            code(&p.key),
            Self::describe(&r)
        ))?;
        let mut c = self.id.connect(p.addr, p.key)?;
        if let Request::AgentShell { timeout_sec, .. } = &r {
            c.read_timeout(u64::from((*timeout_sec).clamp(1, 300)) + 85)?;
        }
        let _guard = cancel.and_then(|tok| {
            c.opposite()
                .ok()
                .map(|ch| tok.register(move || ch.shutdown()))
        });
        c.put(&r)?;
        let _waiting = self.watch_answer(&c, p, &r);
        match c.get(32 * 1024 * 1024) {
            Ok(Reply::Error(e)) => Err(self.explain(p, &r, Refused(e).into())),
            Ok(v) => Ok(v),
            Err(e) => {
                if cancel.is_some_and(|tok| tok.is_stopped()) {
                    bail!("Остановлено пользователем");
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod unit {
    use super::*;
    use std::net::Ipv4Addr;

    /// Чужая программа держит UDP-порт, который система выдала нам только для TCP.
    #[test]
    fn random_port_is_replaced_and_fixed_one_is_not() -> Result<()> {
        let ip = Ipv4Addr::LOCALHOST;
        let bind = |ip, port| UdpSocket::bind((ip, port));
        let mut busy = vec![];
        let (tcp, udp) = sockets(ip, 0, |ip, port| {
            if busy.len() < 3 {
                busy.push(bind(ip, port)?);
            }
            bind(ip, port)
        })?;
        assert_eq!(busy.len(), 3);
        assert_eq!(tcp.local_addr()?.port(), udp.local_addr()?.port());

        let port = busy[0].local_addr()?.port();
        let mut tries = 0;
        let taken = sockets(ip, port, |ip, port| {
            tries += 1;
            bind(ip, port)
        });
        assert!(taken.is_err());
        assert_eq!(tries, 1);
        Ok(())
    }
}
#[test]
fn follows_network_that_appears_later() -> Result<()> {
    use std::net::Ipv4Addr;
    let tmp = tempfile::tempdir()?;
    // Запуск без сети: узел доступен только сам себе. 127.0.0.2 играет роль появившегося адреса.
    let n = Node::bind(Some(Ipv4Addr::LOCALHOST), 0, tmp.path())?;
    let (port, late) = (n.id.addr.port(), (Ipv4Addr::new(127, 0, 0, 2), 32));
    let mut bound = vec![Bound {
        net: (Ipv4Addr::LOCALHOST, 32),
        alive: Arc::new(AtomicBool::new(true)),
        missed: 0,
    }];
    let reach = || n.id.connect(Addr::new(late.0, port), n.id.key()).is_ok();
    n.follow_network(&[], &mut bound);
    assert!(n.id.current().ip().is_loopback() && !reach());
    n.follow_network(&[late], &mut bound);
    assert_eq!(n.id.nets(), [late]);
    assert_eq!(n.id.current(), Addr::new(late.0, port));
    assert!(reach());
    // Короткий сбой адрес не отпускает, долгий отпускает; вернувшийся подключается снова.
    n.follow_network(&[], &mut bound);
    assert_eq!(n.id.nets(), [late]);
    n.follow_network(&[], &mut bound);
    n.follow_network(&[], &mut bound);
    assert!(n.id.nets().is_empty() && !reach());
    let end = Instant::now() + Duration::from_secs(20);
    while n.id.nets().is_empty() && Instant::now() < end {
        n.follow_network(&[late], &mut bound);
        thread::sleep(Duration::from_millis(50));
    }
    assert!(reach());
    n.shutdown();
    Ok(())
}
