use crate::{
    actions::{receive, send_file},
    node::{Node, Peer},
    release::{Manifest, PUBLIC, VERSION, newer},
    wire::{Addr, Channel, Key, code},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

pub const TAG: &[u8; 4] = b"\xffUP1";
#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
pub struct Package {
    pub manifest: Manifest,
    pub data: Vec<u8>,
    key: Key,
    epoch: usize,
    manual: bool,
}
pub struct Updates {
    pub auto: AtomicBool,
    pub status: Mutex<String>,
    versions: Mutex<HashMap<Key, String>>,
    trusted: Mutex<HashMap<Key, usize>>,
    offers: Mutex<HashMap<Key, Addr>>,
    next: Mutex<Instant>,
    busy: AtomicBool,
    manual: AtomicBool,
    pending: Mutex<Option<Package>>,
    exe: PathBuf,
}
impl Updates {
    pub fn new(profile: &Path, settings: &crate::store::Settings) -> Result<Self> {
        Ok(Self {
            trusted: Mutex::new(
                settings
                    .incoming
                    .iter()
                    .chain(&settings.outgoing)
                    .map(|d| (d.peer.key, 0))
                    .collect(),
            ),
            offers: Mutex::default(),
            auto: AtomicBool::new(!profile.join("updates.off").try_exists()?),
            status: Mutex::default(),
            versions: Mutex::default(),
            next: Mutex::new(Instant::now()),
            busy: AtomicBool::new(false),
            manual: AtomicBool::new(false),
            pending: Mutex::default(),
            #[cfg(not(test))]
            exe: std::env::current_exe()?,
            #[cfg(test)]
            exe: profile.join("test.exe"),
        })
    }
    pub fn forget(&self, key: Key) {
        self.trusted.lock().unwrap().remove(&key);
        self.offers.lock().unwrap().remove(&key);
        self.versions.lock().unwrap().remove(&key);
    }
    pub fn trust(&self, key: Key, epoch: usize) {
        self.trusted.lock().unwrap().insert(key, epoch);
        self.wake()
    }
    pub fn wake(&self) {
        *self.next.lock().unwrap() = Instant::now()
    }
    pub fn version(&self, key: Key) -> Option<String> {
        self.versions.lock().unwrap().get(&key).cloned()
    }
    pub fn request(&self) {
        self.manual.store(true, Relaxed);
        self.wake()
    }
    pub fn report(&self, s: String) {
        *self.status.lock().unwrap() = s
    }
}
impl Node {
    pub fn advertisement(&self) -> String {
        format!("{}|{VERSION}", self.name)
    }
    pub fn set_auto(&self, on: bool) -> Result<()> {
        let path = self.profile.join("updates.off");
        if on {
            fs::remove_file(path)?
        } else {
            fs::File::create_new(path)?;
        }
        self.updates.auto.store(on, Relaxed);
        self.updates.wake();
        Ok(())
    }
    fn trusted(&self, key: Key, epoch: usize) -> Result<()> {
        ensure!(
            !self.stopped() && self.updates.trusted.lock().unwrap().get(&key) == Some(&epoch),
            "Обновление отклонено · нет доверия к {}",
            code(&key)
        );
        Ok(())
    }
    pub fn serve_update(&self, c: &mut Channel, addr: Addr) -> Result<()> {
        let key = c.peer;
        let epoch = self.epoch(key);
        self.trusted(key, epoch)?;
        let (version, port): (String, u16) = c.get(256)?;
        let offered = newer(&version, VERSION)?;
        ensure!(port != 0);
        self.trusted(key, epoch)?;
        self.updates
            .offers
            .lock()
            .unwrap()
            .insert(key, Addr::new(*addr.ip(), port));
        let previous = self
            .updates
            .versions
            .lock()
            .unwrap()
            .insert(key, version.clone());
        if offered && previous.as_ref() != Some(&version) {
            self.audit(&format!("Предложено обновление {version} от {addr}"))?;
            self.updates.wake();
        }
        c.put(&VERSION)?;
        if !c.get::<bool>(16)? {
            return Ok(());
        }
        ensure!(newer(VERSION, &version)?, "Отказ в откате версии");
        let exe = &self.updates.exe;
        let path = exe.with_extension("exe.sig");
        ensure!(fs::metadata(&path).context("Нет подписи сборки")?.len() < 4096);
        let m: Manifest = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(m.version == VERSION);
        let mut f = fs::File::open(exe)?;
        ensure!(m.size <= crate::release::MAX && f.metadata()?.len() == m.size as u64);
        self.audit(&format!("Передача обновления {VERSION} → {addr}"))?;
        c.put(&m)?;
        send_file(
            c,
            &mut f,
            m.size as u64,
            || self.trusted(key, epoch),
            |_, _| {},
        )
    }
    fn fetch(&self, p: Peer, manual: bool, current: &str, public: &str) -> Result<Option<Package>> {
        let epoch = self.epoch(p.key);
        self.trusted(p.key, epoch)?;
        let mut stream = self.id.dial(p.addr)?;
        stream.write_all(TAG)?;
        let mut c = self.id.update_channel(stream, Some(p.key))?;
        c.read_timeout(8)?;
        c.put(&(current, self.id.addr.port()))?;
        let version: String = c.get(256)?;
        let available = newer(&version, current)?;
        self.updates
            .versions
            .lock()
            .unwrap()
            .insert(p.key, version.clone());
        let get = available
            && (manual
                || (self.updates.auto.load(Relaxed)
                    && fs::read_to_string(self.profile.join("failed.version"))
                        .ok()
                        .as_ref()
                        != Some(&version)));
        c.put(&get)?;
        if !get {
            if available {
                self.updates.report(format!(
                    "Доступна версия {version} · нажмите «Обновить сейчас»"
                ));
            }
            return Ok(None);
        }
        let m: Manifest = c.get(4096).context("Нет подписанного пакета")?;
        m.verify(public)?;
        ensure!(
            newer(&m.version, current)? && m.version == version,
            "Откат или подмена версии"
        );
        self.updates
            .report(format!("Загрузка {} · {}", version, p.addr));
        let mut data = Vec::new();
        let start = Instant::now();
        receive(
            &mut c,
            m.size as u64,
            |b| {
                data.extend_from_slice(b);
                Ok(())
            },
            || {
                ensure!(
                    start.elapsed() < Duration::from_secs(120),
                    "Таймаут обновления"
                );
                self.trusted(p.key, epoch)
            },
        )?;
        m.check(&data)?;
        self.audit(&format!(
            "Проверена подпись {version} от {} {}",
            p.addr,
            code(&p.key)
        ))?;
        Ok(Some(Package {
            manifest: m,
            data,
            key: p.key,
            epoch,
            manual,
        }))
    }
    fn scan(&self, manual: bool) {
        let (a, b) = self.known();
        let mut peers = HashMap::new();
        for d in a.iter().chain(&b) {
            peers.insert(d.peer.key, d.peer);
        }
        for (key, addr) in self.updates.offers.lock().unwrap().drain() {
            if let Some(p) = peers.get_mut(&key) {
                p.addr = addr
            }
        }
        for d in self.devices() {
            if let Some(p) = peers.get_mut(&d.peer.key) {
                *p = d.peer
            }
        }
        let u = &self.updates;
        if manual {
            u.report(
                if peers.is_empty() {
                    "Нет сопряжённых устройств"
                } else {
                    "Проверка обновлений…"
                }
                .into(),
            )
        }
        let mut best: Option<Package> = None;
        let mut success = false;
        for p in peers.into_values() {
            if self.stopped() {
                return;
            }
            match self.fetch(p, manual, VERSION, PUBLIC) {
                Ok(Some(pkg)) => {
                    if best.as_ref().is_none_or(|old| {
                        newer(&pkg.manifest.version, &old.manifest.version).unwrap_or(false)
                    }) {
                        best = Some(pkg)
                    }
                }
                Ok(None) => success = true,
                Err(e) => {
                    let msg = format!("Обновление от {} отклонено · {e:#}", p.addr);
                    let _ = self.audit(&msg);
                    if manual
                        || u.version(p.key)
                            .is_some_and(|v| newer(&v, VERSION).unwrap_or(false))
                    {
                        u.report(msg)
                    }
                }
            }
        }
        if let Some(pkg) = best {
            u.report(format!(
                "Проверено {} · ожидается перезапуск",
                pkg.manifest.version
            ));
            *u.pending.lock().unwrap() = Some(pkg)
        } else if manual && success && *u.status.lock().unwrap() == "Проверка обновлений…"
        {
            u.report("Новых версий нет".into())
        }
    }
    pub fn poll_updates(self: &Arc<Self>) {
        let u = &self.updates;
        let mut next = u.next.lock().unwrap();
        if Instant::now() < *next
            || u.pending.lock().unwrap().is_some()
            || u.busy.swap(true, Relaxed)
        {
            return;
        }
        *next = Instant::now() + Duration::from_secs(20);
        let n = self.clone();
        let manual = u.manual.swap(false, Relaxed);
        thread::spawn(move || {
            n.scan(manual);
            n.updates.busy.store(false, Relaxed)
        });
    }
    pub fn take_update(&self) -> Option<Package> {
        let pkg = self.updates.pending.lock().unwrap().take()?;
        if (!pkg.manual && !self.updates.auto.load(Relaxed))
            || self.trusted(pkg.key, pkg.epoch).is_err()
        {
            let _ = self.audit("Установка отменена · доступ отозван или автообновление выключено");
            return None;
        }
        Some(pkg)
    }
}
