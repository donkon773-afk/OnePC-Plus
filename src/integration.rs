//! Local Integration state, DPAPI endpoint discovery, BlackFox Link agent lifecycle,
//! device inventory DTOs, SSE event ring buffer, and background job manager.

use crate::{
    actions::{LinkAgentMode, LinkDeploySpec, LinkRemoteState, Reply, Request},
    metrics::Stats,
    node::{Access, Node, Peer, admin},
    release::{VERSION, newer},
    store::{is_reparse_point, private_acl, protect_with_entropy},
    update_v2::{
        ManifestV2, PRODUCT_LINK, VerifyMode, hex_lower, rel_to_os_path, stage_and_replace_dir,
        unix_now, validate_channel, verify_manifest,
    },
    wire::{Addr, Key, code},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    env, fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub const API_VERSION: u32 = 1;
pub const MIN_API_VERSION: u32 = 1;
pub const PROTOCOL_VERSION: u32 = 6;
pub const ENDPOINT_SCHEMA: &str = "onepc.integration.endpoint.v1";
pub const DPAPI_ENTROPY: &[u8] = b"OnePC-Plus/IntegrationAPI/v1";
pub const MAX_DISCOVERY_BYTES: usize = 16 * 1024;
pub const MAX_SSE_CLIENTS: usize = 8;
pub const MAX_HTTP_CLIENTS: usize = 16;
pub const EVENT_BUFFER_SIZE: usize = 256;
pub const ACTIVITY_LEASE_TTL_SEC: u32 = 30;
pub const MAX_JOBS_RETAINED: usize = 128;
pub const JOB_RETENTION_SEC: u64 = 15 * 60;
pub const IDEMPOTENCY_TTL_SEC: u64 = 10 * 60;
pub const START_AGENT_RATE_LIMIT_SEC: u64 = 10;
pub const DEPLOY_RATE_LIMIT_SEC: u64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryEndpoint {
    pub schema: String,
    pub api_version: u32,
    pub min_api_version: u32,
    pub base_url: String,
    pub token: String,
    pub session_id: String,
    pub pid: u32,
    pub started_at_unix: u64,
    pub profile: String,
    pub onepc_version: String,
    pub node_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWorkload {
    pub engine: String,
    pub model_label: String,
    pub layers: String,
    pub started_at_unix: u64,
    pub expires_at_unix: u64,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub client: String,
}

#[derive(Debug, Clone)]
pub struct LinkStubConfig {
    pub exe_path: PathBuf,
    pub fixed_args: Vec<String>,
    pub agent_port: u16,
    pub version: String,
    pub install_kind: String,
}

pub struct ManagedAgent {
    pub child: Child,
    pub pid: u32,
    pub mode: LinkAgentMode,
    pub port: u16,
}

#[derive(Debug, Clone)]
pub struct CachedRemote {
    pub stats: Option<Stats>,
    pub link: Option<LinkRemoteState>,
    pub online: bool,
    pub last_seen_unix: u64,
}

#[derive(Debug, Clone)]
pub struct StoredEvent {
    pub seq: u64,
    pub event_type: String,
    pub data_json: String,
    pub is_metrics_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: String,
    pub device_id: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    pub state: String,
    pub progress_percent: u8,
    pub message: String,
    pub started_at_unix: u64,
    pub updated_at_unix: u64,
    pub result: Option<Value>,
    pub error: Option<Value>,
    #[serde(skip)]
    pub device_key: Key,
    #[serde(skip)]
    pub cancel: Arc<AtomicBool>,
}

impl JobRecord {
    pub fn is_active(&self) -> bool {
        !matches!(
            self.state.as_str(),
            "succeeded" | "failed" | "rejected_by_user" | "cancelled"
        )
    }
}

#[derive(Debug, Clone)]
pub struct CachedIdempotency {
    pub status: u16,
    pub body: String,
    pub created_at_unix: u64,
}

pub struct Integration {
    pub token: String,
    token_hmac_key: ring::hmac::Key,
    token_hmac_tag: Vec<u8>,
    pub session_id: String,
    pub started_at_unix: u64,
    pub bound_port: AtomicU64,
    pub shutting_down: AtomicBool,
    pub discovery_paths: Mutex<Vec<PathBuf>>,
    pub active_http: AtomicUsize,
    pub active_sse: AtomicUsize,
    seq: AtomicU64,
    events: Mutex<VecDeque<StoredEvent>>,
    subscribers: Mutex<Vec<mpsc::SyncSender<StoredEvent>>>,
    pub remotes: Mutex<HashMap<Key, CachedRemote>>,
    pub workloads: Mutex<HashMap<Key, ActiveWorkload>>,
    pub managed_agent: Mutex<Option<ManagedAgent>>,
    pub link_stub: Mutex<Option<LinkStubConfig>>,
    pub jobs: Mutex<VecDeque<JobRecord>>,
    pub rate_limits: Mutex<HashMap<(Key, String), Instant>>,
    pub idempotency: Mutex<HashMap<String, CachedIdempotency>>,
    /// Скорость последней объёмной передачи с каждым ПК.
    pub lan: Mutex<HashMap<Key, LanSpeed>>,
    link_polled: Mutex<HashMap<Key, Instant>>,
}

/// Измерено на настоящем копировании, отдельного замера сети нет.
#[derive(Clone, Copy)]
pub struct LanSpeed {
    pub mib_per_sec: f64,
    pub measured_at_unix: u64,
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0u8; N];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow!("Ошибка генератора случайных чисел"))?;
    Ok(buf)
}

pub fn random_id(prefix: &str) -> String {
    let bytes = random_bytes::<8>().unwrap_or([0; 8]);
    format!("{prefix}_{}", hex_lower(&bytes))
}

pub fn sanitize_label(input: &str, max_chars: usize) -> Result<String> {
    let trimmed = input.trim();
    ensure!(
        trimmed.chars().count() <= max_chars,
        "Строка превышает ограничение {max_chars} символов"
    );
    ensure!(
        !trimmed.chars().any(char::is_control),
        "Управляющие символы запрещены"
    );
    Ok(trimmed.to_owned())
}

impl Integration {
    pub fn new() -> Result<Self> {
        let token = code(&random_bytes::<32>()?);
        let hmac_secret = random_bytes::<32>()?;
        let token_hmac_key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &hmac_secret);
        let token_hmac_tag = ring::hmac::sign(&token_hmac_key, token.as_bytes())
            .as_ref()
            .to_vec();
        let session_id = hex_lower(&random_bytes::<16>()?);
        Ok(Self {
            token,
            token_hmac_key,
            token_hmac_tag,
            session_id,
            started_at_unix: unix_now(),
            bound_port: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            discovery_paths: Mutex::default(),
            active_http: AtomicUsize::new(0),
            active_sse: AtomicUsize::new(0),
            seq: AtomicU64::new(1),
            events: Mutex::new(VecDeque::with_capacity(EVENT_BUFFER_SIZE)),
            subscribers: Mutex::default(),
            remotes: Mutex::default(),
            workloads: Mutex::default(),
            managed_agent: Mutex::default(),
            link_stub: Mutex::default(),
            jobs: Mutex::default(),
            rate_limits: Mutex::default(),
            idempotency: Mutex::default(),
            lan: Mutex::default(),
            link_polled: Mutex::default(),
        })
    }

    pub fn port(&self) -> u16 {
        self.bound_port.load(Ordering::Acquire) as u16
    }

    /// Verifies a Bearer token in constant time (via per-session HMAC-SHA256).
    pub fn verify_token(&self, candidate: &str) -> bool {
        ring::hmac::verify(
            &self.token_hmac_key,
            candidate.as_bytes(),
            &self.token_hmac_tag,
        )
        .is_ok()
    }

    pub fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub fn emit(&self, event_type: &str, mut payload: Value, is_metrics_only: bool) -> u64 {
        let next_seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("seq".into(), json!(next_seq));
        }
        let ev = StoredEvent {
            seq: next_seq,
            event_type: event_type.to_owned(),
            data_json: payload.to_string(),
            is_metrics_only,
        };
        {
            let mut ring = self.events.lock().unwrap();
            if ring.len() >= EVENT_BUFFER_SIZE {
                ring.pop_front();
            }
            ring.push_back(ev.clone());
        }
        let mut subs = self.subscribers.lock().unwrap();
        subs.retain(|tx| match tx.try_send(ev.clone()) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => true,
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        });
        next_seq
    }

    pub fn subscribe(&self) -> mpsc::Receiver<StoredEvent> {
        let (tx, rx) = mpsc::sync_channel(128);
        self.subscribers.lock().unwrap().push(tx);
        rx
    }

    /// Returns missed events if `last_event_id` matches this session and is still in the ring buffer.
    /// Returns `None` if the client needs a fresh `snapshot`.
    pub fn replay_since(&self, last_event_id: &str) -> Option<Vec<StoredEvent>> {
        let (sess, seq_str) = last_event_id.trim().split_once(':')?;
        if sess != self.session_id {
            return None;
        }
        let last_seq: u64 = seq_str.parse().ok()?;
        let current = self.current_seq();
        if last_seq > current {
            return None;
        }
        let ring = self.events.lock().unwrap();
        if last_seq == current {
            return Some(vec![]);
        }
        let oldest = ring.front()?.seq;
        if last_seq + 1 < oldest {
            return None;
        }
        Some(ring.iter().filter(|e| e.seq > last_seq).cloned().collect())
    }

    #[cfg(test)]
    pub fn configure_link_stub(&self, stub: LinkStubConfig) {
        *self.link_stub.lock().unwrap() = Some(stub);
    }

    pub fn active_workload(&self, key: Key) -> Option<ActiveWorkload> {
        let now = unix_now();
        let mut map = self.workloads.lock().unwrap();
        map.retain(|_, w| w.expires_at_unix >= now);
        map.get(&key).cloned()
    }

    pub fn has_any_active_workload(&self) -> bool {
        let now = unix_now();
        let mut map = self.workloads.lock().unwrap();
        map.retain(|_, w| w.expires_at_unix >= now);
        !map.is_empty()
    }

    pub fn set_workload(&self, key: Key, workload: Option<ActiveWorkload>) {
        let mut map = self.workloads.lock().unwrap();
        if let Some(w) = workload {
            map.insert(key, w);
        } else {
            map.remove(&key);
        }
    }

    pub fn update_remote_stats(&self, key: Key, stats: Option<Stats>) {
        let now = unix_now();
        let mut map = self.remotes.lock().unwrap();
        let entry = map.entry(key).or_insert(CachedRemote {
            stats: None,
            link: None,
            online: false,
            last_seen_unix: now,
        });
        entry.online = stats.is_some();
        if let Some(s) = stats {
            entry.stats = Some(s);
            entry.last_seen_unix = now;
        }
    }

    pub fn update_remote_link(&self, key: Key, link: LinkRemoteState) {
        let now = unix_now();
        let mut map = self.remotes.lock().unwrap();
        let entry = map.entry(key).or_insert(CachedRemote {
            stats: None,
            link: None,
            online: true,
            last_seen_unix: now,
        });
        entry.link = Some(link);
        entry.online = true;
        entry.last_seen_unix = now;
    }

    pub fn managed_agent_running(&self) -> Option<(u32, LinkAgentMode, u16)> {
        let mut guard = self.managed_agent.lock().unwrap();
        if let Some(ref mut agent) = *guard {
            match agent.child.try_wait() {
                Ok(None) => return Some((agent.pid, agent.mode, agent.port)),
                _ => {
                    *guard = None;
                }
            }
        }
        None
    }

    pub fn stop_managed_agent(&self) -> bool {
        let mut guard = self.managed_agent.lock().unwrap();
        if let Some(mut agent) = guard.take() {
            let _ = agent.child.kill();
            let _ = agent.child.wait();
            return true;
        }
        false
    }

    pub fn cancel_jobs_for_device(&self, key: Key, reason: &str) {
        let mut jobs = self.jobs.lock().unwrap();
        let now = unix_now();
        let mut cancelled = Vec::new();
        for j in jobs.iter_mut() {
            if j.device_key == key && j.is_active() {
                j.cancel.store(true, Ordering::Release);
                j.state = "cancelled".into();
                j.message = reason.to_owned();
                j.updated_at_unix = now;
                cancelled.push((j.job_id.clone(), j.device_id.clone(), j.kind.clone()));
            }
        }
        drop(jobs);
        for (job_id, device_id, kind) in cancelled {
            self.emit(
                "job_updated",
                json!({
                    "job_id": job_id,
                    "device_id": device_id,
                    "kind": kind,
                    "state": "cancelled",
                    "progress_percent": 0,
                    "message": reason,
                }),
                false,
            );
        }
    }

    pub fn write_discovery(&self, profile_dir: &Path, node_id: &str, port: u16) -> Result<()> {
        let profile_name = profile_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("default")
            .to_owned();
        let endpoint = DiscoveryEndpoint {
            schema: ENDPOINT_SCHEMA.into(),
            api_version: API_VERSION,
            min_api_version: MIN_API_VERSION,
            base_url: format!("http://127.0.0.1:{port}"),
            token: self.token.clone(),
            session_id: self.session_id.clone(),
            pid: std::process::id(),
            started_at_unix: self.started_at_unix,
            profile: profile_name.clone(),
            onepc_version: VERSION.into(),
            node_id: node_id.to_owned(),
        };
        let plain = serde_json::to_vec(&endpoint)?;
        let protected = protect_with_entropy(plain, Some(DPAPI_ENTROPY), true)?;
        let targets = discovery_target_paths(profile_dir, &profile_name)?;
        let mut written = Vec::new();
        for target in targets {
            let parent = target
                .parent()
                .context(crate::i18n::tr("Нет родительского каталога API"))?;
            fs::create_dir_all(parent)?;
            let _ = private_acl(parent);
            ensure!(
                !is_reparse_point(&target)?,
                "Файл обнаружения API является reparse point"
            );
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            private_acl(tmp.path())?;
            tmp.write_all(&protected)?;
            tmp.as_file().sync_all()?;
            tmp.persist(&target)?;
            written.push(target);
        }
        *self.discovery_paths.lock().unwrap() = written;
        Ok(())
    }

    pub fn cleanup_discovery(&self) {
        let paths: Vec<PathBuf> = self.discovery_paths.lock().unwrap().drain(..).collect();
        let my_pid = std::process::id();
        for path in paths {
            if path.file_name().and_then(|s| s.to_str()) == Some("active.dpapi")
                && let Ok(ep) = read_discovery_file(&path)
                && ep.pid != my_pid
            {
                continue;
            }
            let _ = fs::remove_file(path);
        }
    }

    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.stop_managed_agent();
        self.cleanup_discovery();
        // Dropping subscriber senders closes active SSE loops promptly.
        self.subscribers.lock().unwrap().clear();
    }

    pub fn prune_jobs_locked(jobs: &mut VecDeque<JobRecord>) {
        let now = unix_now();
        while jobs.len() > MAX_JOBS_RETAINED {
            if let Some(pos) = jobs.iter().position(|j| !j.is_active()) {
                jobs.remove(pos);
            } else {
                break;
            }
        }
        jobs.retain(|j| {
            j.is_active() || now.saturating_sub(j.updated_at_unix) <= JOB_RETENTION_SEC
        });
    }

    pub fn active_job_for(&self, key: Key) -> Option<String> {
        let jobs = self.jobs.lock().unwrap();
        jobs.iter()
            .find(|j| j.device_key == key && j.is_active())
            .map(|j| j.job_id.clone())
    }

    pub fn get_job(&self, job_id: &str) -> Option<JobRecord> {
        let mut jobs = self.jobs.lock().unwrap();
        Self::prune_jobs_locked(&mut jobs);
        jobs.iter().find(|j| j.job_id == job_id).cloned()
    }

    pub fn insert_job(&self, job: JobRecord) {
        let mut jobs = self.jobs.lock().unwrap();
        Self::prune_jobs_locked(&mut jobs);
        jobs.push_back(job);
    }

    pub fn update_job(
        &self,
        job_id: &str,
        state: &str,
        progress: u8,
        message: String,
        result: Option<Value>,
        error: Option<Value>,
    ) {
        let mut info = None;
        {
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(j) = jobs.iter_mut().find(|j| j.job_id == job_id) {
                if j.state == "cancelled" && state != "cancelled" {
                    return;
                }
                j.state = state.into();
                j.progress_percent = progress;
                j.message = message.clone();
                j.updated_at_unix = unix_now();
                if result.is_some() {
                    j.result = result;
                }
                if error.is_some() {
                    j.error = error;
                }
                info = Some((j.device_id.clone(), j.kind.clone()));
            }
        }
        if let Some((device_id, kind)) = info {
            self.emit(
                "job_updated",
                json!({
                    "job_id": job_id,
                    "device_id": device_id,
                    "kind": kind,
                    "state": state,
                    "progress_percent": progress,
                    "message": message,
                }),
                false,
            );
        }
    }

    pub fn check_rate_limit(&self, key: Key, op: &str, limit_sec: u64) -> Option<u64> {
        let mut rl = self.rate_limits.lock().unwrap();
        let now = Instant::now();
        if let Some(prev) = rl.get(&(key, op.to_owned())) {
            let elapsed = now.duration_since(*prev).as_secs();
            if elapsed < limit_sec {
                return Some(limit_sec - elapsed);
            }
        }
        rl.insert((key, op.to_owned()), now);
        None
    }

    pub fn check_idempotency(&self, key: &str) -> Option<CachedIdempotency> {
        let now = unix_now();
        let mut map = self.idempotency.lock().unwrap();
        map.retain(|_, v| now.saturating_sub(v.created_at_unix) <= IDEMPOTENCY_TTL_SEC);
        map.get(key).cloned()
    }

    pub fn store_idempotency(&self, key: String, status: u16, body: String) {
        let mut map = self.idempotency.lock().unwrap();
        map.insert(
            key,
            CachedIdempotency {
                status,
                body,
                created_at_unix: unix_now(),
            },
        );
    }
}

fn discovery_target_paths(profile_dir: &Path, profile_name: &str) -> Result<Vec<PathBuf>> {
    if let Ok(custom) = env::var("ONEPC_API_FILE")
        && !custom.trim().is_empty()
    {
        return Ok(vec![PathBuf::from(custom)]);
    }
    #[cfg(test)]
    {
        let _ = profile_name;
        Ok(vec![profile_dir.join("api-v1.dpapi")])
    }
    #[cfg(not(test))]
    {
        let local_app = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| profile_dir.to_path_buf());
        let dir = local_app.join("OnePC-Plus").join("api").join("v1");
        Ok(vec![
            dir.join(format!("{profile_name}.dpapi")),
            dir.join("active.dpapi"),
        ])
    }
}

/// Reads and decrypts a DPAPI discovery file using the v1 entropy, enforcing reparse-point and size limits.
pub fn read_discovery_file(path: &Path) -> Result<DiscoveryEndpoint> {
    ensure!(
        !is_reparse_point(path)?,
        "Файл обнаружения является reparse point"
    );
    let meta = fs::metadata(path)?;
    ensure!(
        meta.len() <= MAX_DISCOVERY_BYTES as u64,
        "Файл обнаружения превышает 16 КиБ"
    );
    let raw = fs::read(path)?;
    let plain = protect_with_entropy(raw, Some(DPAPI_ENTROPY), false)?;
    let ep: DiscoveryEndpoint = serde_json::from_slice(&plain)?;
    ensure!(ep.schema == ENDPOINT_SCHEMA, "Неверная схема discovery");
    ensure!(
        ep.base_url.starts_with("http://127.0.0.1:"),
        "Discovery base_url должен указывать строго на 127.0.0.1"
    );
    Ok(ep)
}

/// Probes a local Link agent `/ping` endpoint on `127.0.0.1:<port>` with short timeout.
pub fn probe_local_link_ping(port: u16, timeout_ms: u64) -> Option<String> {
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let mut stream =
        TcpStream::connect_timeout(&addr.into(), Duration::from_millis(timeout_ms)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(timeout_ms)));
    let req = format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::with_capacity(1024);
    stream.take(4096).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let (_, body) = text.split_once("\r\n\r\n")?;
    let v: Value = serde_json::from_str(body.trim()).ok()?;
    if v.get("app").and_then(Value::as_str) == Some("bflink-agent") {
        Some(
            v.get("version")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )
    } else {
        None
    }
}

fn infer_gpu_vendor(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("nvidia")
        || lower.contains("geforce")
        || lower.contains("rtx")
        || lower.contains("gtx")
    {
        "nvidia"
    } else if lower.contains("amd") || lower.contains("radeon") {
        "amd"
    } else if lower.contains("intel") {
        "intel"
    } else {
        "unknown"
    }
}

/// Память видеокарты из профиля узла. Занятое отдаётся, только если это вся карта:
/// DXGI сообщает память одного процесса, и по ней карта всегда выглядела бы свободной.
fn vram_json(stats: &Stats, name: &str, nth: usize, total: Option<u64>) -> (Value, Value, u64) {
    let card = stats
        .profile
        .vram
        .iter()
        .filter(|v| v.adapter == name)
        .nth(nth)
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or_default();
    let total = card["total"].as_u64().or(total).unwrap_or(0);
    match (card["whole"].as_bool(), card["used"].as_u64()) {
        (Some(true), Some(used)) => (json!(used), json!(total.saturating_sub(used)), total),
        _ => (Value::Null, Value::Null, total),
    }
}

fn hardware_json(stats: &Stats) -> Value {
    let gpus: Vec<Value> = stats
        .gpu
        .iter()
        .enumerate()
        .map(|(index, (name, usage, _, total))| {
            // Одинаковые карты различаются только порядком.
            let nth = stats.gpu[..index].iter().filter(|g| g.0 == *name).count();
            let (used, free, total) = vram_json(stats, name, nth, *total);
            json!({
                "index": index,
                "name": name,
                "vendor": infer_gpu_vendor(name),
                "vram_total_bytes": total,
                "vram_source": if used.is_null() { "total_only" } else { "driver" },
                "vram_used_bytes": used,
                "vram_free_bytes": free,
                "util_percent": usage,
                "temp_c": Value::Null,
                "power_w": Value::Null,
            })
        })
        .collect();
    let battery = stats.profile.battery.as_ref().filter(|b| b.present);
    json!({
        "cpu": {
            "model": stats.cpu,
            "logical_cores": stats.cores.len(),
            "load_percent": stats.load,
        },
        "ram": {
            "total_bytes": stats.ram.1,
            "used_bytes": stats.ram.0,
            "free_bytes": stats.ram.1.saturating_sub(stats.ram.0),
        },
        "gpus": gpus,
        "disks": stats.disks.iter().map(|(name, used, total)| json!({
            "name": name,
            "free_bytes": total.saturating_sub(*used),
            "total_bytes": total,
        })).collect::<Vec<_>>(),
        "power": {
            // Без батареи ПК всегда питается от сети. Старый узел профиля не присылает.
            "on_ac": (!stats.profile.vram.is_empty())
                .then(|| battery.is_none_or(|b| b.ac_online)),
            "battery_percent": battery.map(|b| b.percent),
        },
        "temperature_c": stats.profile.temperature_c,
        "busy": {
            "fullscreen_game": stats.profile.fullscreen_game,
            // Windows не сообщает об этом без драйвера: неизвестно, а не «нет».
            "thermal_throttling": Value::Null,
        }
    })
}

/// Замеры узла и скорость канала до него. Чего не мерили, то null.
fn speed_json(stats: Option<&Stats>, lan: Option<LanSpeed>) -> Value {
    let speed = stats
        .map(|s| &s.profile.speed)
        .filter(|s| s.measured_at != 0);
    json!({
        "available": speed.is_some(),
        "measured_at_unix": speed.map(|s| s.measured_at),
        // 1.0 — обычный настольный ПК.
        "cpu_score": speed.map(|s| s.factor()),
        "cpu": speed,
        "gpu_compute_score": Value::Null,
        "gpu_nvenc_fps_1080p": Value::Null,
        "lan_rtt_ms": Value::Null,
        "lan_bandwidth_mbps": lan.map(|l| (l.mib_per_sec * 8.388608).round()),
        "lan_measured_at_unix": lan.map(|l| l.measured_at_unix),
    })
}

/// Одно слово о том, можно ли сейчас работать с устройством.
fn state_json(online: bool, waiting: bool, stats: Option<&Stats>) -> &'static str {
    match stats {
        _ if !online => "offline",
        _ if waiting => "waiting_owner",
        Some(s) if s.profile.fullscreen_game => "game",
        Some(s) if !s.profile.available() => "on_battery",
        Some(_) => "ready",
        // Узел виден в сети, но данных о нагрузке ещё не присылал.
        None => "online",
    }
}

impl Node {
    /// GUI-only toggle for allowing BlackFox Link on THIS PC. Never exposed as a write endpoint in API.
    pub fn set_allow_link_self(&self, allow: bool) -> Result<()> {
        {
            let mut s = self.settings.lock().unwrap();
            let mut next = s.clone();
            next.allow_link_local = allow;
            next.save(&self.profile)?;
            *s = next;
        }
        let self_key = self.id.key();
        let self_id = code(&self_key);
        self.audit(&crate::i18n::trs(format!(
            "Переключатель BlackFox Link (этот ПК): {}",
            if allow {
                crate::i18n::tr("включён")
            } else {
                crate::i18n::tr("выключен")
            }
        )))?;
        if !allow {
            self.integration
                .cancel_jobs_for_device(self_key, "disabled_by_user_local");
            self.integration.set_workload(self_key, None);
            if self.integration.stop_managed_agent() {
                let _ = self.audit(crate::i18n::tr(
                    "Остановлен агент BlackFox Link после отзыва разрешения",
                ));
            }
        }
        self.integration.emit(
            "link_permission_changed",
            json!({
                "device_id": self_id,
                "allowed": allow,
                "allowed_local": allow,
                "allowed_remote": allow,
                "reason": if allow { "enabled_by_user_local" } else { "disabled_by_user_local" },
            }),
            false,
        );
        Ok(())
    }

    /// GUI-only toggle for allowing BlackFox Link to use a trusted remote peer.
    pub fn set_allow_link_peer(&self, key: Key, allow: bool) -> Result<()> {
        {
            let mut s = self.settings.lock().unwrap();
            let mut next = s.clone();
            if allow {
                if !next.link_allowed_peers.contains(&key) {
                    next.link_allowed_peers.push(key);
                }
            } else {
                next.link_allowed_peers.retain(|k| k != &key);
            }
            next.save(&self.profile)?;
            *s = next;
        }
        let dev_id = code(&key);
        self.audit(&crate::i18n::trs(format!(
            "Переключатель BlackFox Link для {dev_id}: {}",
            if allow {
                crate::i18n::tr("включён")
            } else {
                crate::i18n::tr("выключен")
            }
        )))?;
        if !allow {
            self.integration
                .cancel_jobs_for_device(key, "disabled_by_user_local");
            self.integration.set_workload(key, None);
        }
        let allowed_remote = self
            .integration
            .remotes
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|r| r.link.as_ref())
            .is_some_and(|l| l.allow_link);
        self.integration.emit(
            "link_permission_changed",
            json!({
                "device_id": dev_id,
                "allowed": allow && allowed_remote,
                "allowed_local": allow,
                "allowed_remote": allowed_remote,
                "reason": if allow { "enabled_by_user_local" } else { "disabled_by_user_local" },
            }),
            false,
        );
        Ok(())
    }

    pub fn allow_link_self(&self) -> bool {
        self.settings.lock().unwrap().allow_link_local
    }

    pub fn allow_link_peer_local(&self, key: Key) -> bool {
        self.settings
            .lock()
            .unwrap()
            .link_allowed_peers
            .contains(&key)
    }

    pub fn link_install_dir(&self) -> PathBuf {
        let configured = self.settings.lock().unwrap().link_install_dir.clone();
        configured
            .map(PathBuf::from)
            .unwrap_or_else(|| self.profile.join("blackfox-link"))
    }

    fn resolve_local_link_binary(
        &self,
        mode: LinkAgentMode,
    ) -> Result<(PathBuf, Vec<String>, u16, String)> {
        if let Some(stub) = self.integration.link_stub.lock().unwrap().clone() {
            ensure!(
                !is_reparse_point(&stub.exe_path)? && stub.exe_path.is_file(),
                "Заглушка агента Link недоступна"
            );
            return Ok((
                stub.exe_path,
                stub.fixed_args,
                stub.agent_port,
                stub.version,
            ));
        }
        let dir = self.link_install_dir();
        let manifest_path = dir.join("manifest.v2.json");
        ensure!(
            manifest_path.is_file(),
            "LINK_NOT_INSTALLED: BlackFox Link не установлен на этом устройстве"
        );
        let manifest = ManifestV2::from_bytes(&fs::read(&manifest_path)?)?;
        ensure!(
            manifest.signed.product == PRODUCT_LINK,
            "Неверный продукт в каталоге BlackFox Link"
        );
        let (rel, args, port) = match mode {
            LinkAgentMode::Agent => (
                manifest.signed.entrypoint.clone(),
                vec!["--agent".into()],
                50060u16,
            ),
            LinkAgentMode::BfmoeWorker => {
                let comp = manifest
                    .signed
                    .files
                    .iter()
                    .find(|f| f.role == "companion_exe")
                    .map(|f| f.path.clone())
                    .context(crate::i18n::tr(
                        "LINK_NOT_INSTALLED: bfmoe.exe не найден в пакете Link",
                    ))?;
                (comp, vec!["worker".into()], 7070u16)
            }
        };
        let exe = rel_to_os_path(&dir, &rel)?;
        ensure!(
            !is_reparse_point(&exe)? && exe.is_file(),
            "Бинарник BlackFox Link не найден"
        );
        Ok((exe, args, port, manifest.signed.version))
    }

    pub fn local_link_state(&self) -> LinkRemoteState {
        let allow_link = self.allow_link_self();
        let stub = self.integration.link_stub.lock().unwrap().clone();
        let (installed, install_kind, link_version, probe_port) = if let Some(s) = stub {
            (
                true,
                Some(s.install_kind),
                Some(s.version),
                Some(s.agent_port),
            )
        } else {
            let dir = self.link_install_dir();
            let mp = dir.join("manifest.v2.json");
            if let Ok(bytes) = fs::read(&mp)
                && let Ok(m) = ManifestV2::from_bytes(&bytes)
                && m.signed.product == PRODUCT_LINK
                && rel_to_os_path(&dir, &m.signed.entrypoint).is_ok_and(|p| p.is_file())
            {
                #[cfg(not(test))]
                let default_port = Some(50060u16);
                #[cfg(test)]
                let default_port = None;
                (
                    true,
                    Some("native_exe".into()),
                    Some(m.signed.version),
                    default_port,
                )
            } else {
                (false, None, None, None)
            }
        };

        let managed = self.integration.managed_agent_running();
        let ping_version = probe_port.and_then(|port| probe_local_link_ping(port, 150));
        let agent_running = ping_version.is_some()
            || managed.is_some_and(|(_, mode, _)| mode == LinkAgentMode::Agent);
        let bfmoe_running = managed.is_some_and(|(_, mode, _)| mode == LinkAgentMode::BfmoeWorker);
        let agent_port = managed
            .filter(|(_, m, _)| *m == LinkAgentMode::Agent)
            .map(|(_, _, p)| p)
            .or(probe_port);

        LinkRemoteState {
            allow_link,
            is_admin: admin() || cfg!(test),
            onepc_version: VERSION.into(),
            update_v2_capable: true,
            installed,
            install_kind,
            link_version: ping_version.filter(|v| !v.is_empty()).or(link_version),
            agent_running,
            agent_port,
            rpc_running: false,
            rpc_port: Some(50052),
            bfmoe_worker_running: bfmoe_running,
            bfmoe_worker_port: managed
                .filter(|(_, m, _)| *m == LinkAgentMode::BfmoeWorker)
                .map(|(_, _, p)| p),
        }
    }

    /// Starts the local registered BlackFox Link agent binary (never accepting caller-supplied paths/args).
    pub fn start_local_link_agent(
        &self,
        mode: LinkAgentMode,
        wait_ready_sec: u16,
    ) -> Result<(bool, u16, String)> {
        ensure!(
            self.allow_link_self(),
            "LINK_NOT_ALLOWED: разрешение BlackFox Link выключено на этом устройстве"
        );
        let (exe, args, port, version) = self.resolve_local_link_binary(mode)?;
        if mode == LinkAgentMode::Agent
            && let Some(v) = probe_local_link_ping(port, 150)
        {
            return Ok((true, port, if v.is_empty() { version } else { v }));
        }
        if let Some((_, m, p)) = self.integration.managed_agent_running()
            && m == mode
        {
            return Ok((true, p, version));
        }

        let child = Command::new(&exe).args(&args).spawn().with_context(|| {
            crate::i18n::trs(format!(
                "Не удалось запустить агент Link ({})",
                exe.display()
            ))
        })?;
        let pid = child.id();
        self.audit(&crate::i18n::trs(format!(
            "Запущен агент BlackFox Link ({mode:?}, PID {pid}, порт {port})"
        )))?;
        *self.integration.managed_agent.lock().unwrap() = Some(ManagedAgent {
            child,
            pid,
            mode,
            port,
        });

        let wait_secs = wait_ready_sec.clamp(5, 30) as u64;
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        if mode == LinkAgentMode::Agent {
            loop {
                if !self.allow_link_self() || self.stopped() {
                    self.integration.stop_managed_agent();
                    bail!("LINK_NOT_ALLOWED: запуск отменён после отзыва разрешения");
                }
                if let Some(v) = probe_local_link_ping(port, 150) {
                    let final_v = if v.is_empty() { version } else { v };
                    self.integration.emit(
                        "device_updated",
                        json!({
                            "device_id": code(&self.id.key()),
                            "changed_fields": ["link.agent_running"],
                            "device": self.build_self_device_json(),
                        }),
                        false,
                    );
                    return Ok((false, port, final_v));
                }
                if self.integration.managed_agent_running().is_none() {
                    bail!("Агент Link завершился до готовности");
                }
                if Instant::now() >= deadline {
                    bail!("AGENT_START_TIMEOUT: агент Link не ответил на /ping за {wait_secs} с");
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        Ok((false, port, version))
    }

    /// Installs or updates `blackfox-link` locally from our verified `UpdateCache` (or fetched via `\xffUP2`).
    pub fn deploy_local_link(
        &self,
        spec: &LinkDeploySpec,
        source_peer: Option<Peer>,
        require_user_prompt: Option<(Key, String)>,
    ) -> Result<(String, bool, u16)> {
        ensure!(
            self.allow_link_self(),
            "LINK_NOT_ALLOWED: разрешение BlackFox Link выключено на этом устройстве"
        );
        validate_channel(&spec.channel)?;
        ensure!(
            matches!(spec.action.as_str(), "install" | "update" | "ensure"),
            "BAD_REQUEST: неизвестное действие deploy"
        );
        let local_state = self.local_link_state();
        let installed = local_state.installed;
        match spec.action.as_str() {
            "install" if installed => bail!("ALREADY_INSTALLED: BlackFox Link уже установлен"),
            "update" if !installed => bail!("LINK_NOT_INSTALLED: BlackFox Link не установлен"),
            _ => {}
        }

        let need_prompt = !installed || !self.updates.auto.load(Ordering::Relaxed);
        if need_prompt && let Some((caller_key, caller_src)) = require_user_prompt {
            self.ask(caller_key, caller_src, &Request::LinkDeploy(spec.clone()))
                .map_err(|_| anyhow!("USER_REJECTED: отклонено владельцем"))?;
        }

        let now = unix_now();
        let install_dir = self.link_install_dir();
        let verify_mode = if installed {
            VerifyMode::Update
        } else {
            VerifyMode::Install
        };

        // Ensure package is in local UpdateCache; if missing or older, pull from trusted peer via \xffUP2.
        let have_suitable = {
            let cache = self.updates.cache.lock().unwrap();
            match cache.get_manifest(PRODUCT_LINK, &spec.channel)? {
                Some(m) => {
                    if let Some(ref tv) = spec.target_version {
                        &m.signed.version == tv
                    } else if let Some(ref cur) = local_state.link_version {
                        newer(&m.signed.version, cur).unwrap_or(false)
                    } else {
                        true
                    }
                }
                None => false,
            }
        };
        if !have_suitable {
            let mut candidates = Vec::new();
            if let Some(p) = source_peer {
                candidates.push(p);
            }
            let (inc, out) = self.known();
            for d in inc.into_iter().chain(out) {
                if !candidates.iter().any(|c| c.key == d.peer.key) {
                    candidates.push(d.peer);
                }
            }
            let mut fetched = false;
            let mut last_err = None;
            for peer in candidates {
                match self.fetch_v2_product(
                    peer,
                    PRODUCT_LINK,
                    &spec.channel,
                    spec.target_version.as_deref(),
                    VerifyMode::CacheOnly,
                    installed.then_some(install_dir.as_path()),
                    now,
                ) {
                    Ok(Some(_)) => {
                        fetched = true;
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => last_err = Some(e),
                }
            }
            if !fetched {
                if let Some(e) = last_err {
                    let msg = e.to_string();
                    if crate::i18n::contains_any(&msg, "подпис")
                        || msg.contains("manifest_expired")
                        || crate::i18n::contains_any(&msg, "откат")
                        || msg.contains("SHA-256")
                    {
                        bail!("UPDATE_VERIFICATION_FAILED: {msg}");
                    }
                }
                bail!("PACKAGE_UNAVAILABLE: нет подписанного пакета blackfox-link в кэше или LAN");
            }
        }

        let (manifest, files_dir) = {
            let cache = self.updates.cache.lock().unwrap();
            let Some(m) = cache.get_manifest(PRODUCT_LINK, &spec.channel)? else {
                bail!("PACKAGE_UNAVAILABLE: пакет blackfox-link отсутствует в кэше");
            };
            if let Some(ref tv) = spec.target_version {
                ensure!(
                    &m.signed.version == tv,
                    "PACKAGE_UNAVAILABLE: версия {tv} недоступна"
                );
            }
            if installed
                && let Some(ref cur) = local_state.link_version
                && !newer(&m.signed.version, cur).unwrap_or(false)
                && spec.action == "ensure"
            {
                return Ok((
                    cur.clone(),
                    local_state.agent_running,
                    local_state.agent_port.unwrap_or(50060),
                ));
            }
            let root = cache.root().context(crate::i18n::tr(
                "UPDATE_VERIFICATION_FAILED: нет root.v2.json",
            ))?;
            verify_manifest(
                root,
                cache.product_state(PRODUCT_LINK),
                &m,
                PRODUCT_LINK,
                &spec.channel,
                now,
                verify_mode,
            )
            .map_err(|e| anyhow!("UPDATE_VERIFICATION_FAILED: {e:#}"))?;
            (m, cache.files_dir(PRODUCT_LINK, &spec.channel))
        };

        let was_running = self.integration.stop_managed_agent();
        let apply = stage_and_replace_dir(&install_dir, &files_dir, &manifest, |_| Ok(()));
        if let Err(e) = apply {
            let _ = self
                .updates
                .cache
                .lock()
                .unwrap()
                .record_failed_version(PRODUCT_LINK, &manifest.signed.version);
            return Err(e);
        }
        {
            let mut s = self.settings.lock().unwrap();
            let mut next = s.clone();
            next.link_install_dir = Some(install_dir.display().to_string());
            let _ = next.save(&self.profile);
            *s = next;
        }
        self.updates.cache.lock().unwrap().record_verified_install(
            PRODUCT_LINK,
            &manifest.signed.channel,
            &manifest.signed.version,
            manifest.signed.release_seq,
            now,
        )?;
        self.audit(&crate::i18n::trs(format!(
            "Установлен/обновлён blackfox-link {} ({})",
            manifest.signed.version, manifest.signed.channel
        )))?;

        let mut agent_running = false;
        let mut agent_port = 50060u16;
        if spec.start_agent_after || was_running {
            match self.start_local_link_agent(LinkAgentMode::Agent, 15) {
                Ok((_, port, _)) => {
                    agent_running = true;
                    agent_port = port;
                }
                Err(_) => {
                    agent_running = false;
                }
            }
        }
        self.integration.emit(
            "device_updated",
            json!({
                "device_id": code(&self.id.key()),
                "changed_fields": ["versions.link", "link.installed", "link.agent_running"],
                "device": self.build_self_device_json(),
            }),
            false,
        );
        Ok((manifest.signed.version, agent_running, agent_port))
    }

    pub fn handle_link_rpc(&self, key: Key, addr: Addr, r: Request) -> Result<Reply> {
        match r {
            Request::LinkState => Ok(Reply::LinkInfo(self.local_link_state())),
            Request::LinkActivity(notice) => {
                ensure!(
                    self.allow_link_self(),
                    "LINK_NOT_ALLOWED: использование устройства для BlackFox Link выключено"
                );
                let self_key = self.id.key();
                if notice.active {
                    let engine = sanitize_label(&notice.engine, 64)?;
                    let model_label = sanitize_label(&notice.model_label, 64)?;
                    let layers = sanitize_label(&notice.layers, 64)?;
                    let ttl = notice.ttl_sec.clamp(1, ACTIVITY_LEASE_TTL_SEC) as u64;
                    let now = unix_now();
                    let w = ActiveWorkload {
                        engine,
                        model_label,
                        layers,
                        started_at_unix: now,
                        expires_at_unix: now.saturating_add(ttl),
                        client: format!("peer:{}", code(&key)),
                    };
                    self.integration.set_workload(self_key, Some(w));
                    Ok(Reply::Ok(format!("expires:{}", now.saturating_add(ttl))))
                } else {
                    self.integration.set_workload(self_key, None);
                    Ok(Reply::Ok("cleared".into()))
                }
            }
            Request::LinkStartAgent(mode, wait_ready_sec) => {
                let (already, port, version) = self.start_local_link_agent(mode, wait_ready_sec)?;
                let tag = if already {
                    "already_running"
                } else {
                    "started"
                };
                Ok(Reply::Ok(format!("{tag}:{port}:{version}")))
            }
            Request::LinkDeploy(spec) => {
                let source_peer = (spec.source_port > 0).then_some(Peer {
                    key,
                    addr: Addr::new(*addr.ip(), spec.source_port),
                });
                let (ver, running, port) =
                    self.deploy_local_link(&spec, source_peer, Some((key, addr.to_string())))?;
                Ok(Reply::Ok(format!("deployed:{ver}:{running}:{port}")))
            }
            _ => bail!("Неизвестный запрос Link"),
        }
    }

    /// Состояние BlackFox Link меняется редко: секундный опрос окна узнаёт его раз в 10 с.
    pub fn poll_peer_link_state(&self, peer: Peer) {
        {
            let mut polled = self.integration.link_polled.lock().unwrap();
            if polled
                .get(&peer.key)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(10))
            {
                return;
            }
            polled.insert(peer.key, Instant::now());
        }
        self.refresh_peer_link_state(peer);
    }

    pub(crate) fn note_speed(&self, key: Key, bytes: u64, took: Duration) {
        // На коротких файлах измерялось бы соединение, а не сеть.
        if bytes < 8 * 1024 * 1024 {
            return;
        }
        self.integration.lan.lock().unwrap().insert(
            key,
            LanSpeed {
                mib_per_sec: bytes as f64 / 1048576. / took.as_secs_f64().max(1e-6),
                measured_at_unix: unix_now(),
            },
        );
    }

    pub fn refresh_peer_link_state(&self, peer: Peer) -> Option<LinkRemoteState> {
        match self.call(peer, Request::LinkState, "") {
            Ok(Reply::LinkInfo(info)) => {
                self.integration.update_remote_link(peer.key, info.clone());
                Some(info)
            }
            _ => None,
        }
    }

    pub fn build_self_device_json(&self) -> Value {
        let now = unix_now();
        let self_key = self.id.key();
        let stats = self.stats.lock().unwrap().clone();
        let link = self.local_link_state();
        let workload = self.integration.active_workload(self_key);
        let addresses: Vec<Value> = self
            .id
            .nets()
            .iter()
            .enumerate()
            .map(|(idx, (ip, prefix))| {
                json!({
                    "ip": ip.to_string(),
                    "prefix": prefix,
                    "onepc_port": self.id.addr.port(),
                    "primary": idx == 0,
                })
            })
            .collect();
        json!({
            "device_id": code(&self_key),
            "self": true,
            "name": self.name,
            "online": true,
            "last_seen_unix": now,
            "addresses": addresses,
            "trust": {
                "direction": "self",
                "access_outgoing": "Control",
                "access_incoming": "Control",
                "remote_is_admin": admin() || cfg!(test),
                "key_changed_warning": false,
            },
            "versions": {
                "onepc": VERSION,
                "onepc_update_capable": true,
                "link": link.link_version,
                "link_agent": link.link_version,
            },
            "state": state_json(true, false, Some(&stats)),
            // Запросы других ПК, на которые владелец этого ПК ещё не ответил.
            "pending_approvals": self.prompts.lock().unwrap().len(),
            "hardware": hardware_json(&stats),
            "speed_profile": speed_json(Some(&stats), None),
            "link": {
                "allowed": link.allow_link,
                "allowed_local": link.allow_link,
                "allowed_remote": link.allow_link,
                "installed": link.installed,
                "install_kind": link.install_kind,
                "agent_running": link.agent_running,
                "agent_port": link.agent_port,
                "rpc_running": link.rpc_running,
                "rpc_port": link.rpc_port,
                "bfmoe_worker_running": link.bfmoe_worker_running,
                "bfmoe_worker_port": link.bfmoe_worker_port,
                "active_workload": workload,
            }
        })
    }

    pub fn build_peer_device_json(&self, key: Key) -> Option<Value> {
        let (incoming, outgoing) = self.known();
        let inc = incoming.iter().find(|d| d.peer.key == key);
        let out = outgoing.iter().find(|d| d.peer.key == key);
        let primary = out.or(inc)?;
        let direction = match (inc.is_some(), out.is_some()) {
            (true, true) => "bidirectional",
            (false, true) => "outgoing",
            (true, false) => "incoming",
            (false, false) => return None,
        };

        let seen = self.devices();
        let seen_entry = seen.iter().find(|s| s.peer.key == key);
        let addr = seen_entry.map_or(primary.peer.addr, |s| s.peer.addr);
        let cached = self.integration.remotes.lock().unwrap().get(&key).cloned();
        let online = cached.as_ref().is_some_and(|c| c.online)
            || seen_entry.is_some()
            || self.receiving(key);
        let last_seen_unix = cached
            .as_ref()
            .map(|c| c.last_seen_unix)
            .unwrap_or_else(unix_now);
        let stats = cached.as_ref().and_then(|c| c.stats.as_ref());
        let lan = self.integration.lan.lock().unwrap().get(&key).copied();
        let waiting = self.approvals.waiting().iter().any(|w| w.key == key);
        let remote_link = cached.as_ref().and_then(|c| c.link.clone());
        let allowed_local = self.allow_link_peer_local(key);
        let allowed_remote = remote_link.as_ref().is_some_and(|l| l.allow_link);
        let workload = self.integration.active_workload(key);
        let onepc_ver = remote_link
            .as_ref()
            .map(|l| l.onepc_version.clone())
            .or_else(|| seen_entry.and_then(|s| s.version.clone()))
            .or_else(|| self.updates.version(key));
        let prefix = self
            .id
            .nets()
            .iter()
            .find(|(ip, p)| crate::wire::same_subnet(*ip, *p, *addr.ip()))
            .map_or(24, |(_, p)| *p);

        Some(json!({
            "device_id": code(&key),
            "self": false,
            "name": primary.name,
            "online": online,
            "last_seen_unix": last_seen_unix,
            "addresses": [
                {
                    "ip": addr.ip().to_string(),
                    "prefix": prefix,
                    "onepc_port": addr.port(),
                    "primary": true,
                }
            ],
            "trust": {
                "direction": direction,
                "access_outgoing": out.map(|d| format!("{:?}", d.access)),
                "access_incoming": inc.map(|d| format!("{:?}", d.access)),
                "remote_is_admin": remote_link.as_ref().map(|l| l.is_admin),
                "key_changed_warning": self.changed(primary.peer, &primary.name),
            },
            "versions": {
                "onepc": onepc_ver,
                "onepc_update_capable": remote_link.as_ref().map_or_else(
                    || self.updates.peer_supports_v2(key),
                    |l| l.update_v2_capable,
                ),
                "link": remote_link.as_ref().and_then(|l| l.link_version.clone()),
                "link_agent": remote_link.as_ref().and_then(|l| l.link_version.clone()),
            },
            "state": state_json(online, waiting, stats),
            // Операция этого ПК ждёт, пока владелец того ПК нажмёт «Разрешить один раз».
            "waiting_owner": waiting,
            "unified_mode": self.mode.active(key),
            "hardware": stats.map(hardware_json),
            "speed_profile": speed_json(stats, lan),
            "link": {
                "allowed": allowed_local && allowed_remote,
                "allowed_local": allowed_local,
                "allowed_remote": allowed_remote,
                "installed": remote_link.as_ref().is_some_and(|l| l.installed),
                "install_kind": remote_link.as_ref().and_then(|l| l.install_kind.clone()),
                "agent_running": remote_link.as_ref().is_some_and(|l| l.agent_running),
                "agent_port": remote_link.as_ref().and_then(|l| l.agent_port),
                "rpc_running": remote_link.as_ref().is_some_and(|l| l.rpc_running),
                "rpc_port": remote_link.as_ref().and_then(|l| l.rpc_port),
                "bfmoe_worker_running": remote_link.as_ref().is_some_and(|l| l.bfmoe_worker_running),
                "bfmoe_worker_port": remote_link.as_ref().and_then(|l| l.bfmoe_worker_port),
                "active_workload": workload,
            }
        }))
    }

    /// Lists ONLY self (if `include_self`) and trusted (paired) devices from `trust.dat`.
    /// Never leaks unpaired multicast `Seen` peers!
    pub fn list_trusted_devices_json(
        &self,
        include_self: bool,
        only_link_allowed: bool,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        if include_self {
            let me = self.build_self_device_json();
            if !only_link_allowed || me["link"]["allowed"].as_bool() == Some(true) {
                out.push(me);
            }
        }
        let (incoming, outgoing) = self.known();
        let mut seen_keys = HashSet::new();
        for d in outgoing.iter().chain(&incoming) {
            if seen_keys.insert(d.peer.key)
                && let Some(dev) = self.build_peer_device_json(d.peer.key)
                && (!only_link_allowed || dev["link"]["allowed"].as_bool() == Some(true))
            {
                out.push(dev);
            }
        }
        out
    }

    pub fn lookup_trusted_peer(
        &self,
        device_id: &str,
    ) -> Option<(bool, Key, Option<Peer>, Option<Access>)> {
        if device_id == code(&self.id.key()) {
            return Some((true, self.id.key(), None, Some(Access::Control)));
        }
        let (incoming, outgoing) = self.known();
        let out = outgoing.iter().find(|d| code(&d.peer.key) == device_id);
        let inc = incoming.iter().find(|d| code(&d.peer.key) == device_id);
        let dev = out.or(inc)?;
        let seen = self.devices();
        let addr = seen
            .iter()
            .find(|s| s.peer.key == dev.peer.key)
            .map_or(dev.peer.addr, |s| s.peer.addr);
        Some((
            false,
            dev.peer.key,
            Some(Peer {
                key: dev.peer.key,
                addr,
            }),
            out.map(|d| d.access),
        ))
    }
}
