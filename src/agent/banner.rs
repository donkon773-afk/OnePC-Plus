//! Плашка активности агента на каждом устройстве (нативная поверх всех окон + горячая
//! клавиша `Ctrl+Alt+F8` + состояние для баннера в GUI OnePC) и немедленная остановка.

use crate::{agent::http::CancelToken, wire::Key};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(not(test))]
use std::{ptr::null_mut, thread};

struct NativeBanner {
    active: Arc<AtomicBool>,
}

impl Drop for NativeBanner {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

impl NativeBanner {
    fn show(on_stop: impl Fn() + Send + 'static) -> Self {
        let active = Arc::new(AtomicBool::new(true));
        #[cfg(test)]
        {
            let _ = on_stop;
            Self { active }
        }
        #[cfg(not(test))]
        {
            let flag = Arc::clone(&active);
            thread::spawn(move || unsafe {
                use windows_sys::Win32::UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*};
                const VK_F8: u32 = 0x77;
                let hotkey_ok = RegisterHotKey(null_mut(), 88, MOD_CONTROL | MOD_ALT, VK_F8) != 0;
                let title: Vec<u16> = crate::i18n::tr("OnePC Plus · Работает агент · Стоп (Ctrl+Alt+F8)\0")
                    .encode_utf16()
                    .collect();
                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    windows_sys::w!("BUTTON"),
                    title.as_ptr(),
                    WS_POPUP | WS_VISIBLE,
                    12,
                    120,
                    500,
                    44,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                );
                while flag.load(Ordering::Acquire) {
                    let mut msg = MSG::default();
                    let mut triggered = false;
                    while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                        if matches!(msg.message, WM_HOTKEY | WM_LBUTTONDOWN | WM_CLOSE | WM_QUIT) {
                            triggered = true;
                            break;
                        }
                        DispatchMessageW(&msg);
                    }
                    if triggered {
                        flag.store(false, Ordering::Release);
                        on_stop();
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                if !hwnd.is_null() {
                    DestroyWindow(hwnd);
                }
                if hotkey_ok {
                    UnregisterHotKey(null_mut(), 88);
                }
            });
            Self { active }
        }
    }
}

#[derive(Debug, Clone)]
struct RemoteLease {
    label: String,
    expires: Instant,
    in_flight: usize,
}

#[derive(Default)]
struct Inner {
    local_sessions: Vec<(u64, String, Arc<CancelToken>)>,
    remote_leases: HashMap<Key, RemoteLease>,
    killed_peers: HashMap<Key, Instant>,
    banner: Option<NativeBanner>,
}

/// Состояние агента на узле OnePC: управляет плашкой, горячей клавишей `Ctrl+Alt+F8`
/// и немедленной остановкой всех локальных и удалённых операций агента.
pub struct AgentNodeState {
    next_id: AtomicUsize,
    local_stopped: AtomicBool,
    inner: Arc<Mutex<Inner>>,
}

impl Default for AgentNodeState {
    fn default() -> Self {
        Self {
            next_id: AtomicUsize::new(1),
            local_stopped: AtomicBool::new(false),
            inner: Arc::new(Mutex::new(Inner::default())),
        }
    }
}

pub struct LocalRunGuard {
    state_inner: Arc<Mutex<Inner>>,
    id: u64,
}

impl Drop for LocalRunGuard {
    fn drop(&mut self) {
        let mut g = self.state_inner.lock().unwrap();
        g.local_sessions.retain(|(sid, _, _)| *sid != self.id);
        refresh_banner(&mut g, &self.state_inner);
    }
}

pub struct RemoteOpGuard {
    state_inner: Arc<Mutex<Inner>>,
    key: Key,
}

impl Drop for RemoteOpGuard {
    fn drop(&mut self) {
        let mut g = self.state_inner.lock().unwrap();
        if let Some(lease) = g.remote_leases.get_mut(&self.key) {
            lease.in_flight = lease.in_flight.saturating_sub(1);
            if lease.in_flight == 0 && lease.expires <= Instant::now() {
                g.remote_leases.remove(&self.key);
            }
        }
        refresh_banner(&mut g, &self.state_inner);
    }
}

fn has_active_work(g: &mut Inner) -> bool {
    let now = Instant::now();
    g.remote_leases
        .retain(|_, v| v.in_flight > 0 || v.expires > now);
    !g.local_sessions.is_empty() || !g.remote_leases.is_empty()
}

fn stop_inner(inner: &Arc<Mutex<Inner>>) {
    let tokens: Vec<Arc<CancelToken>> = {
        let mut g = inner.lock().unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        let keys: Vec<Key> = g.remote_leases.keys().copied().collect();
        for k in keys {
            g.killed_peers.insert(k, until);
        }
        g.remote_leases.clear();
        g.banner = None;
        g.local_sessions
            .iter()
            .map(|(_, _, tok)| Arc::clone(tok))
            .collect()
    };
    for tok in tokens {
        tok.cancel();
    }
}

fn refresh_banner(g: &mut Inner, inner_arc: &Arc<Mutex<Inner>>) {
    if has_active_work(g) {
        if g.banner.is_none() {
            let weak = Arc::downgrade(inner_arc);
            g.banner = Some(NativeBanner::show(move || {
                if let Some(strong) = weak.upgrade() {
                    stop_inner(&strong);
                }
            }));
        }
    } else {
        g.banner = None;
    }
}

impl AgentNodeState {
    pub fn begin_local_run(&self, label: &str, token: Arc<CancelToken>) -> LocalRunGuard {
        self.local_stopped.store(false, Ordering::Release);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) as u64;
        let mut g = self.inner.lock().unwrap();
        g.local_sessions.push((id, label.to_string(), token));
        refresh_banner(&mut g, &self.inner);
        LocalRunGuard {
            state_inner: Arc::clone(&self.inner),
            id,
        }
    }

    pub fn set_remote_activity(&self, key: Key, label: &str, ttl_sec: u32) {
        let mut g = self.inner.lock().unwrap();
        g.killed_peers.remove(&key);
        let expires = Instant::now() + Duration::from_secs(u64::from(ttl_sec.clamp(5, 300)));
        let entry = g.remote_leases.entry(key).or_insert_with(|| RemoteLease {
            label: label.to_string(),
            expires,
            in_flight: 0,
        });
        entry.label = label.to_string();
        entry.expires = expires;
        refresh_banner(&mut g, &self.inner);
    }

    pub fn clear_remote_activity(&self, key: Key) {
        let mut g = self.inner.lock().unwrap();
        g.remote_leases.remove(&key);
        g.killed_peers.remove(&key);
        refresh_banner(&mut g, &self.inner);
    }

    pub fn begin_remote_op(&self, key: Key, label: &str) -> RemoteOpGuard {
        let mut g = self.inner.lock().unwrap();
        let expires = Instant::now() + Duration::from_secs(30);
        let entry = g.remote_leases.entry(key).or_insert_with(|| RemoteLease {
            label: label.to_string(),
            expires,
            in_flight: 0,
        });
        entry.label = label.to_string();
        entry.in_flight += 1;
        if entry.expires < expires {
            entry.expires = expires;
        }
        refresh_banner(&mut g, &self.inner);
        RemoteOpGuard {
            state_inner: Arc::clone(&self.inner),
            key,
        }
    }

    pub fn is_remote_killed(&self, key: Key) -> bool {
        let mut g = self.inner.lock().unwrap();
        let now = Instant::now();
        g.killed_peers.retain(|_, until| *until > now);
        g.killed_peers.contains_key(&key)
    }

    pub fn is_local_stopped(&self) -> bool {
        self.local_stopped.load(Ordering::Acquire)
    }

    /// Останавливает все активные локальные и удалённые действия агента на этом узле.
    pub fn stop_all(&self) {
        self.local_stopped.store(true, Ordering::Release);
        stop_inner(&self.inner);
    }

    /// Возвращает текст для плашки в шапке GUI OnePC, если на этом устройстве сейчас работает агент.
    pub fn active_summary(&self) -> Option<String> {
        let mut g = self.inner.lock().unwrap();
        let now = Instant::now();
        g.remote_leases
            .retain(|_, v| v.in_flight > 0 || v.expires > now);
        if g.local_sessions.is_empty() && g.remote_leases.is_empty() {
            g.banner = None;
            return None;
        }
        let mut parts = Vec::new();
        for (_, label, _) in &g.local_sessions {
            parts.push(label.clone());
        }
        for lease in g.remote_leases.values() {
            parts.push(crate::i18n::trs(format!("удалённо: {}", lease.label)));
        }
        Some(parts.join(" · "))
    }

    pub fn is_active(&self) -> bool {
        self.active_summary().is_some()
    }
}
