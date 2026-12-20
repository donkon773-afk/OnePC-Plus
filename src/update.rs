use crate::{
    actions::{receive, send_file},
    node::{Node, Peer},
    release::{Manifest, PUBLIC, VERSION, newer},
    update_v2::{
        CHANNEL_STABLE, CatalogItem, MAX_FILES, MAX_METADATA_SIZE, ManifestV2, PRODUCT_LINK,
        PRODUCT_ONEPC, RootV2, UpdateCache, VerifyMode, hex_lower, rel_to_os_path, sha256_file_hex,
        unix_now, verify_files_dir, verify_manifest,
    },
    wire::{Addr, Channel, Key, code},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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
pub const TAG_V2: &[u8; 4] = b"\xffUP2";
const MAX_CONTROL_V2: usize = 16 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateHello {
    pub proto: u32,
    pub listen_port: u16,
    pub root_version: u64,
    pub features: Vec<String>,
    pub catalog: Vec<CatalogItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateInventory {
    pub proto: u32,
    pub root_version: u64,
    pub features: Vec<String>,
    pub catalog: Vec<CatalogItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UpdateRequest {
    GetRoots {
        from_version: u64,
    },
    GetManifest {
        product: String,
        channel: String,
    },
    GetFiles {
        product: String,
        channel: String,
        version: String,
        paths: Vec<String>,
    },
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UpdateReply {
    Roots { roots: Vec<RootV2> },
    Manifest(Box<ManifestV2>),
    SendingFiles { count: usize },
    Error(String),
    Ok,
}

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
    proto_caps: Mutex<HashMap<Key, u8>>,
    pub cache: Mutex<UpdateCache>,
    next: Mutex<Instant>,
    busy: AtomicBool,
    manual: AtomicBool,
    pending: Mutex<Option<Package>>,
    exe: PathBuf,
}
impl Updates {
    pub fn new(profile: &Path, settings: &crate::store::Settings) -> Result<Self> {
        #[cfg(not(test))]
        let exe = std::env::current_exe()?;
        #[cfg(test)]
        let exe = profile.join("test.exe");
        let mut cache = UpdateCache::open(profile, PUBLIC)?;
        // Index self manifest.v2.json next to EXE if available and valid.
        if let Some(parent) = exe.parent() {
            let m_path = parent.join("manifest.v2.json");
            if let Ok(bytes) = fs::read(&m_path)
                && let Ok(m) = ManifestV2::from_bytes(&bytes)
                && m.signed.product == PRODUCT_ONEPC
            {
                let _ = cache.import_package(&m, parent, unix_now());
            }
        }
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
            proto_caps: Mutex::default(),
            cache: Mutex::new(cache),
            auto: AtomicBool::new(!profile.join("updates.off").try_exists()?),
            status: Mutex::default(),
            versions: Mutex::default(),
            next: Mutex::new(Instant::now()),
            busy: AtomicBool::new(false),
            manual: AtomicBool::new(false),
            pending: Mutex::default(),
            exe,
        })
    }
    pub fn forget(&self, key: Key) {
        self.trusted.lock().unwrap().remove(&key);
        self.offers.lock().unwrap().remove(&key);
        self.versions.lock().unwrap().remove(&key);
        self.proto_caps.lock().unwrap().remove(&key);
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
    pub fn peer_supports_v2(&self, key: Key) -> bool {
        self.proto_caps.lock().unwrap().get(&key).copied() != Some(1)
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
            if path.try_exists()? {
                fs::remove_file(path)?;
            }
        } else if !path.try_exists()? {
            fs::File::create_new(path)?;
        }
        self.updates.auto.store(on, Relaxed);
        self.updates.wake();
        Ok(())
    }
    pub(crate) fn trusted(&self, key: Key, epoch: usize) -> Result<()> {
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
            self.audit(&crate::i18n::trs(format!(
                "Предложено обновление {version} от {addr}"
            )))?;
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
        self.audit(&crate::i18n::trs(format!(
            "Передача обновления {VERSION} → {addr}"
        )))?;
        c.put(&m)?;
        send_file(
            c,
            &mut f,
            m.size as u64,
            || self.trusted(key, epoch),
            |_, _| {},
        )
    }

    pub fn serve_update_v2(&self, c: &mut Channel, addr: Addr) -> Result<()> {
        let key = c.peer;
        let epoch = self.epoch(key);
        self.trusted(key, epoch)?;
        c.read_timeout(8)?;
        let hello: UpdateHello = c.get(MAX_CONTROL_V2)?;
        ensure!(hello.proto >= 2 && hello.listen_port != 0);
        self.trusted(key, epoch)?;
        self.updates.proto_caps.lock().unwrap().insert(key, 2);
        self.updates
            .offers
            .lock()
            .unwrap()
            .insert(key, Addr::new(*addr.ip(), hello.listen_port));

        let (root_version, catalog, should_wake) = {
            let cache = self.updates.cache.lock().unwrap();
            let my_catalog = cache.catalog();
            let mut wake = hello.root_version > cache.root_version();
            for item in &hello.catalog {
                if item.product == PRODUCT_ONEPC {
                    self.updates
                        .versions
                        .lock()
                        .unwrap()
                        .insert(key, item.version.clone());
                }
                let local_older = match my_catalog
                    .iter()
                    .find(|m| m.product == item.product && m.channel == item.channel)
                {
                    None => true,
                    Some(cur) => {
                        newer(&item.version, &cur.version).unwrap_or(false)
                            && item.release_seq > cur.release_seq
                    }
                };
                if local_older {
                    wake = true;
                }
            }
            (cache.root_version(), my_catalog, wake)
        };
        if should_wake {
            self.updates.wake();
        }
        c.put(&UpdateInventory {
            proto: 2,
            root_version,
            features: vec![
                "multi_file".into(),
                "root_chain".into(),
                "delta_skip".into(),
            ],
            catalog,
        })?;

        for _ in 0..16 {
            self.trusted(key, epoch)?;
            let req: UpdateRequest = c.get(MAX_CONTROL_V2)?;
            match req {
                UpdateRequest::Done => return Ok(()),
                UpdateRequest::GetRoots { from_version } => {
                    let roots = self.updates.cache.lock().unwrap().roots_since(from_version);
                    c.put(&UpdateReply::Roots { roots })?;
                }
                UpdateRequest::GetManifest { product, channel } => {
                    let reply = {
                        let cache = self.updates.cache.lock().unwrap();
                        match cache.get_manifest(&product, &channel) {
                            Ok(Some(m)) => {
                                let files_dir = cache.files_dir(&product, &channel);
                                let sizes_ok = m.signed.files.iter().all(|f| {
                                    rel_to_os_path(&files_dir, &f.path)
                                        .and_then(|p| Ok(fs::metadata(p)?.len() == f.size))
                                        .unwrap_or(false)
                                });
                                if sizes_ok {
                                    UpdateReply::Manifest(Box::new(m))
                                } else {
                                    UpdateReply::Error(
                                        crate::i18n::tr("Файлы пакета в кэше повреждены").into(),
                                    )
                                }
                            }
                            Ok(None) => {
                                UpdateReply::Error(crate::i18n::tr("Пакет не найден в кэше").into())
                            }
                            Err(e) => UpdateReply::Error(e.to_string()),
                        }
                    };
                    c.put(&reply)?;
                }
                UpdateRequest::GetFiles {
                    product,
                    channel,
                    version,
                    paths,
                } => {
                    ensure!(paths.len() <= MAX_FILES, "Слишком много запрошенных файлов");
                    let (files_dir, entries) = {
                        let cache = self.updates.cache.lock().unwrap();
                        let Some(m) = cache.get_manifest(&product, &channel)? else {
                            c.put(&UpdateReply::Error(
                                crate::i18n::tr("Пакет не найден").into(),
                            ))?;
                            continue;
                        };
                        if m.signed.version != version {
                            c.put(&UpdateReply::Error(
                                crate::i18n::tr("Версия пакета изменилась").into(),
                            ))?;
                            continue;
                        }
                        let dir = cache.files_dir(&product, &channel);
                        let mut list = Vec::with_capacity(paths.len());
                        let mut missing = None;
                        for rel in &paths {
                            if let Some(entry) = m.signed.files.iter().find(|f| &f.path == rel) {
                                list.push((rel_to_os_path(&dir, rel)?, entry.size));
                            } else {
                                missing = Some(rel.clone());
                                break;
                            }
                        }
                        if let Some(bad) = missing {
                            c.put(&UpdateReply::Error(crate::i18n::trs(format!(
                                "Файл отсутствует в манифесте: {bad}"
                            ))))?;
                            continue;
                        }
                        (dir, list)
                    };
                    let _ = files_dir;
                    self.audit(&crate::i18n::trs(format!(
                        "Передача v2 {product}/{channel} {version} ({} файл.) → {addr}",
                        entries.len()
                    )))?;
                    c.put(&UpdateReply::SendingFiles {
                        count: entries.len(),
                    })?;
                    for (path, expected_size) in entries {
                        let mut f = fs::File::open(&path)?;
                        ensure!(
                            f.metadata()?.len() == expected_size,
                            "Размер файла изменился при передаче"
                        );
                        send_file(
                            c,
                            &mut f,
                            expected_size,
                            || self.trusted(key, epoch),
                            |_, _| {},
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Fetches a signed v2 package for any supported product (`onepc-plus` or `blackfox-link`)
    /// from a trusted peer over `\xffUP2`, verifying root chain, Ed25519 signature, expiry,
    /// rollback rules, and streaming SHA-256 directly to staging before importing into `UpdateCache`.
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_v2_product(
        &self,
        p: Peer,
        product: &str,
        channel: &str,
        target_version: Option<&str>,
        mode: VerifyMode,
        existing_install_dir: Option<&Path>,
        now_unix: u64,
    ) -> Result<Option<ManifestV2>> {
        let epoch = self.epoch(p.key);
        self.trusted(p.key, epoch)?;
        let mut stream = self.id.dial(p.addr)?;
        stream.write_all(TAG_V2)?;
        let mut c = match self.id.update_v2_channel(stream, Some(p.key)) {
            Ok(ch) => ch,
            Err(e) => {
                self.updates.proto_caps.lock().unwrap().insert(p.key, 1);
                return Err(e);
            }
        };
        c.read_timeout(8)?;
        let (local_root_ver, my_catalog) = {
            let cache = self.updates.cache.lock().unwrap();
            (cache.root_version(), cache.catalog())
        };
        c.put(&UpdateHello {
            proto: 2,
            listen_port: self.id.addr.port(),
            root_version: local_root_ver,
            features: vec![
                "multi_file".into(),
                "root_chain".into(),
                "delta_skip".into(),
            ],
            catalog: my_catalog,
        })?;
        let inv: UpdateInventory = c.get(MAX_CONTROL_V2)?;
        self.updates.proto_caps.lock().unwrap().insert(p.key, 2);

        if let Some(onepc_item) = inv.catalog.iter().find(|i| i.product == PRODUCT_ONEPC) {
            self.updates
                .versions
                .lock()
                .unwrap()
                .insert(p.key, onepc_item.version.clone());
        }

        // Sync root.v2.json chain if peer has a newer root_version.
        if inv.root_version > local_root_ver {
            c.put(&UpdateRequest::GetRoots {
                from_version: local_root_ver + 1,
            })?;
            match c.get::<UpdateReply>(MAX_METADATA_SIZE)? {
                UpdateReply::Roots { roots } => {
                    let mut cache = self.updates.cache.lock().unwrap();
                    for r in roots {
                        cache.apply_root_upgrade(r, now_unix)?;
                    }
                }
                UpdateReply::Error(e) => bail!("Ошибка обновления root.v2.json: {e}"),
                _ => bail!("Неожиданный ответ на GetRoots"),
            }
        }

        let Some(candidate) = inv
            .catalog
            .iter()
            .find(|i| i.product == product && i.channel == channel)
        else {
            let _ = c.put(&UpdateRequest::Done);
            return Ok(None);
        };
        if let Some(tv) = target_version
            && candidate.version != tv
        {
            let _ = c.put(&UpdateRequest::Done);
            return Ok(None);
        }

        // Skip network fetch if our cache already holds an equal or newer verified package.
        let already_cached = {
            let cache = self.updates.cache.lock().unwrap();
            match cache.get_manifest(product, channel)? {
                Some(cur) => {
                    if let Some(tv) = target_version {
                        cur.signed.version == tv
                    } else {
                        !newer(&candidate.version, &cur.signed.version).unwrap_or(false)
                            || candidate.release_seq <= cur.signed.release_seq
                    }
                }
                None => false,
            }
        };
        if already_cached {
            let _ = c.put(&UpdateRequest::Done);
            return Ok(None);
        }

        c.put(&UpdateRequest::GetManifest {
            product: product.into(),
            channel: channel.into(),
        })?;
        let manifest = match c.get::<UpdateReply>(MAX_METADATA_SIZE)? {
            UpdateReply::Manifest(m) => *m,
            UpdateReply::Error(e) => bail!("Ошибка получения манифеста: {e}"),
            _ => bail!("Неожиданный ответ на GetManifest"),
        };
        ensure!(
            manifest.signed.version == candidate.version
                && manifest.signed.release_seq == candidate.release_seq,
            "Подмена метаданных между UpdateInventory и Manifest"
        );

        let (cache_root_dir, cache_files_dir) = {
            let cache = self.updates.cache.lock().unwrap();
            let root = cache.root().context(crate::i18n::tr(
                "Нет встроенного ключа владельца (root.v2.json)",
            ))?;
            verify_manifest(
                root,
                cache.product_state(product),
                &manifest,
                product,
                channel,
                now_unix,
                mode,
            )?;
            (cache.root_dir.clone(), cache.files_dir(product, channel))
        };

        // Stream directly to a temp directory on disk; dropped automatically on any failure/revocation.
        let staging = tempfile::tempdir_in(&cache_root_dir)?;
        let mut needed_paths = Vec::new();
        for entry in &manifest.signed.files {
            let mut reused = false;
            for base in [Some(cache_files_dir.as_path()), existing_install_dir]
                .into_iter()
                .flatten()
            {
                if let Ok(local_path) = rel_to_os_path(base, &entry.path)
                    && local_path.is_file()
                    && let Ok((sz, sha)) = sha256_file_hex(&local_path)
                    && sz == entry.size
                    && sha == entry.sha256
                {
                    let dst = rel_to_os_path(staging.path(), &entry.path)?;
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(&local_path, &dst)?;
                    reused = true;
                    break;
                }
            }
            if !reused {
                needed_paths.push(entry.path.clone());
            }
        }

        if !needed_paths.is_empty() {
            c.put(&UpdateRequest::GetFiles {
                product: product.into(),
                channel: channel.into(),
                version: manifest.signed.version.clone(),
                paths: needed_paths.clone(),
            })?;
            match c.get::<UpdateReply>(MAX_CONTROL_V2)? {
                UpdateReply::SendingFiles { count } => {
                    ensure!(count == needed_paths.len(), "Несовпадение числа файлов");
                }
                UpdateReply::Error(e) => bail!("Ошибка передачи файлов v2: {e}"),
                _ => bail!("Неожиданный ответ на GetFiles"),
            }

            let start = Instant::now();
            for rel in &needed_paths {
                let entry = manifest
                    .signed
                    .files
                    .iter()
                    .find(|f| &f.path == rel)
                    .context(crate::i18n::tr("Файл не найден в манифесте"))?;
                let dst = rel_to_os_path(staging.path(), rel)?;
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut f = fs::File::create(&dst)?;
                let mut hasher = Sha256::new();
                receive(
                    &mut c,
                    entry.size,
                    |chunk| {
                        f.write_all(chunk)?;
                        hasher.update(chunk);
                        Ok(())
                    },
                    || {
                        ensure!(
                            start.elapsed() < Duration::from_secs(300),
                            "Таймаут загрузки обновления v2"
                        );
                        self.trusted(p.key, epoch)
                    },
                )?;
                f.sync_all()?;
                let got_sha = hex_lower(&hasher.finalize());
                ensure!(
                    got_sha == entry.sha256,
                    "Неверный SHA-256 при потоковой загрузке {rel}"
                );
            }
        }

        let _ = c.put(&UpdateRequest::Done);
        verify_files_dir(staging.path(), &manifest)?;
        self.updates
            .cache
            .lock()
            .unwrap()
            .import_package(&manifest, staging.path(), now_unix)?;
        self.audit(&crate::i18n::trs(format!(
            "Проверен пакет v2 {product}/{channel} {} от {} {}",
            manifest.signed.version,
            p.addr,
            code(&p.key)
        )))?;
        Ok(Some(manifest))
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
                self.updates.report(crate::i18n::trs(format!(
                    "Доступна версия {version} · нажмите «Обновить сейчас»"
                )));
            }
            return Ok(None);
        }
        let m: Manifest = c
            .get(4096)
            .context(crate::i18n::tr("Нет подписанного пакета"))?;
        m.verify(public)?;
        ensure!(
            newer(&m.version, current)? && m.version == version,
            "Откат или подмена версии"
        );
        self.updates.report(crate::i18n::trs(format!(
            "Загрузка {} · {}",
            version, p.addr
        )));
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
        self.audit(&crate::i18n::trs(format!(
            "Проверена подпись {version} от {} {}",
            p.addr,
            code(&p.key)
        )))?;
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
                    crate::i18n::tr("Нет сопряжённых устройств")
                } else {
                    crate::i18n::tr("Проверка обновлений…")
                }
                .into(),
            )
        }
        let mut best: Option<Package> = None;
        let mut success = false;
        let now = unix_now();
        for p in peers.into_values() {
            if self.stopped() {
                return;
            }
            // Opportunistically cache/relay blackfox-link packages over \xffUP2 (Delivery Optimization).
            if u.peer_supports_v2(p.key) {
                let _ = self.fetch_v2_product(
                    p,
                    PRODUCT_LINK,
                    CHANNEL_STABLE,
                    None,
                    VerifyMode::CacheOnly,
                    None,
                    now,
                );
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
                    let msg =
                        crate::i18n::trs(format!("Обновление от {} отклонено · {e:#}", p.addr));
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
            u.report(crate::i18n::trs(format!(
                "Проверено {} · ожидается перезапуск",
                pkg.manifest.version
            )));
            *u.pending.lock().unwrap() = Some(pkg)
        } else if manual
            && success
            && *u.status.lock().unwrap() == crate::i18n::tr("Проверка обновлений…")
        {
            u.report(crate::i18n::tr("Новых версий нет").into())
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
            let _ = self.audit(crate::i18n::tr(
                "Установка отменена · доступ отозван или автообновление выключено",
            ));
            return None;
        }
        Some(pkg)
    }
}
