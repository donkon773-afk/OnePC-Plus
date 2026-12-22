//! Плашка активности агента на каждом устройстве (нативная поверх всех окон + горячая
//! клавиша `Ctrl+Alt+F8` + состояние для баннера в GUI OnePC) и немедленная остановка.

use crate::{
    agent::http::CancelToken,
    store::{private_acl, protect},
    wire::Key,
};
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use windows_sys::Win32::UI::WindowsAndMessaging::{WM_CLOSE, WM_HOTKEY, WM_LBUTTONDOWN, WM_QUIT};
#[cfg(not(test))]
use std::{ptr::null_mut, thread};

/// Что показывает плашка и чем она останавливает работу.
#[derive(Debug, Clone, PartialEq)]
enum Look {
    /// Действия агента: любой щелчок по плашке останавливает их.
    Agent,
    /// Только задания кластера, с их названиями. Они идут часами рядом с обычной работой
    /// владельца, поэтому плашку можно отодвинуть, а останавливает её отдельная кнопка.
    Cluster(String),
}

impl Look {
    fn stops(&self, message: u32, on_button: bool) -> bool {
        match message {
            WM_HOTKEY | WM_CLOSE | WM_QUIT => true,
            WM_LBUTTONDOWN => on_button || *self == Look::Agent,
            _ => false,
        }
    }
}

/// Окна плашки: общее, часть, за которую её двигают, и кнопка. У плашки агента окно одно.
#[cfg(not(test))]
struct Windows {
    frame: windows_sys::Win32::Foundation::HWND,
    grip: windows_sys::Win32::Foundation::HWND,
    button: windows_sys::Win32::Foundation::HWND,
}

#[cfg(not(test))]
impl Windows {
    unsafe fn open(look: &Look, (x, y): (i32, i32)) -> Self {
        use windows_sys::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};
        const SS_NOTIFY: u32 = 0x100;
        const SS_NOPREFIX: u32 = 0x80;
        const SS_CENTERIMAGE: u32 = 0x200;
        const SS_ENDELLIPSIS: u32 = 0x4000;
        let (button, label) = (windows_sys::w!("BUTTON"), windows_sys::w!("STATIC"));
        let window = |class, text: &str, style, (x, y, w, h): (i32, i32, i32, i32), parent| {
            let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
            let ex = if style & WS_CHILD == 0 {
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
            } else {
                0
            };
            let style = style | WS_VISIBLE;
            unsafe {
                CreateWindowExW(
                    ex,
                    class,
                    text.as_ptr(),
                    style,
                    x,
                    y,
                    w,
                    h,
                    parent,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            }
        };
        match look {
            Look::Agent => {
                let text = crate::i18n::tr("OnePC Plus · Работает агент · Стоп (Ctrl+Alt+F8)\0");
                let text = text.trim_end_matches('\0');
                let frame = window(button, text, WS_POPUP, (x, y, 500, 44), null_mut());
                Self {
                    frame,
                    grip: null_mut(),
                    button: frame,
                }
            }
            Look::Cluster(text) => {
                // Название задания прислал другой ПК.
                let text = format!("OnePC Plus · {}", text.replace(char::is_control, " "));
                let style = WS_POPUP | WS_BORDER | WS_CLIPCHILDREN;
                let frame = window(label, "", style, (x, y, 502, 34), null_mut());
                let style = WS_CHILD | SS_NOTIFY | SS_NOPREFIX | SS_CENTERIMAGE | SS_ENDELLIPSIS;
                let grip = window(label, &text, style, (8, 0, 320, 32), frame);
                let text = crate::i18n::tr("Стоп (Ctrl+Alt+F8)");
                let button = window(button, text, WS_CHILD, (332, 2, 166, 28), frame);
                for w in [grip, button] {
                    unsafe {
                        SendMessageW(w, WM_SETFONT, GetStockObject(DEFAULT_GUI_FONT) as usize, 1);
                    }
                }
                Self {
                    frame,
                    grip,
                    button,
                }
            }
        }
    }
}

struct NativeBanner {
    active: Arc<AtomicBool>,
    look: Arc<Mutex<Look>>,
}

impl Drop for NativeBanner {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

impl NativeBanner {
    fn set(&self, look: Look) {
        *self.look.lock().unwrap() = look;
    }

    fn show(look: Look, on_stop: impl Fn() + Send + 'static) -> Self {
        let active = Arc::new(AtomicBool::new(true));
        let look = Arc::new(Mutex::new(look));
        #[cfg(test)]
        {
            let _ = on_stop;
            Self { active, look }
        }
        #[cfg(not(test))]
        {
            let (flag, wanted) = (Arc::clone(&active), Arc::clone(&look));
            thread::spawn(move || unsafe {
                #[link(name = "imm32")]
                unsafe extern "system" {
                    fn ImmDisableIME(thread: u32) -> i32;
                }
                use windows_sys::Win32::{
                    Foundation::POINT,
                    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
                };
                const VK_F8: u32 = 0x77;
                const LEFT: usize = 1; // MK_LBUTTON
                // Ввод текста плашке не нужен, а его служба способна подвесить создание окна (так
                // было на отдельном рабочем столе): тогда не ответила бы и горячая клавиша.
                ImmDisableIME(0);
                let mut hotkey_ok = false;
                let mut at = (12, 120);
                let mut look = wanted.lock().unwrap().clone();
                let mut shown = Windows::open(&look, at);
                // Где внутри плашки её взяли мышью.
                let mut drag: Option<(i32, i32)> = None;
                let cursor = || {
                    let mut p = POINT::default();
                    GetCursorPos(&mut p);
                    (p.x, p.y)
                };
                while flag.load(Ordering::Acquire) {
                    // Предыдущая плашка отдаёт клавишу не мгновенно.
                    hotkey_ok = hotkey_ok
                        || RegisterHotKey(null_mut(), 88, MOD_CONTROL | MOD_ALT, VK_F8) != 0;
                    let want = wanted.lock().unwrap().clone();
                    if want != look {
                        DestroyWindow(shown.frame);
                        shown = Windows::open(&want, at);
                        (look, drag) = (want, None);
                    }
                    let mut msg = MSG::default();
                    let mut triggered = false;
                    while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                        if look.stops(msg.message, msg.hwnd == shown.button) {
                            triggered = true;
                            break;
                        }
                        match msg.message {
                            WM_LBUTTONDOWN if msg.hwnd == shown.grip => {
                                let (x, y) = cursor();
                                drag = Some((x - at.0, y - at.1));
                                SetCapture(shown.grip);
                            }
                            WM_MOUSEMOVE if msg.wParam & LEFT != 0 => {
                                if let Some((dx, dy)) = drag {
                                    let (x, y) = cursor();
                                    at = (x - dx, y - dy);
                                    let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
                                    SetWindowPos(shown.frame, null_mut(), at.0, at.1, 0, 0, flags);
                                }
                            }
                            WM_LBUTTONUP if drag.take().is_some() => {
                                ReleaseCapture();
                            }
                            _ => {
                                DispatchMessageW(&msg);
                            }
                        }
                    }
                    if triggered {
                        flag.store(false, Ordering::Release);
                        on_stop();
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                if !shown.frame.is_null() {
                    DestroyWindow(shown.frame);
                }
                if hotkey_ok {
                    UnregisterHotKey(null_mut(), 88);
                }
            });
            Self { active, look }
        }
    }
}

#[derive(Debug, Clone)]
struct RemoteLease {
    label: String,
    expires: Instant,
    in_flight: usize,
}

/// Работа, начатая на этом ПК: агент, вызов от нейросети или задание кластера.
struct LocalRun {
    id: u64,
    label: String,
    token: Arc<CancelToken>,
    cluster: bool,
}

#[derive(Default)]
struct Inner {
    local_sessions: Vec<LocalRun>,
    remote_leases: HashMap<Key, RemoteLease>,
    /// Остановленные ПК и до какого времени всё их отклоняется. Запись снимает только
    /// владелец: сам остановленный ПК вернуть себе «доверенную пару» не может.
    killed_peers: HashMap<Key, Instant>,
    /// Где список остановленных ПК переживает перезапуск и что там записано сейчас.
    file: Option<PathBuf>,
    /// Что лежит на диске. `None` — файл не прочитался, и его нужно записать заново.
    saved: Option<Vec<Key>>,
    banner: Option<NativeBanner>,
}

fn read_stopped(file: &Path) -> Result<Vec<Key>> {
    if !file.try_exists()? {
        return Ok(vec![]);
    }
    private_acl(file)?;
    Ok(serde_json::from_slice(&protect(
        std::fs::read(file)?,
        false,
    )?)?)
}

fn write_stopped(file: &Path, keys: &[Key]) -> Result<()> {
    let dir = file.parent().context(crate::i18n::tr("Нет папки"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    private_acl(tmp.path())?;
    tmp.write_all(&protect(serde_json::to_vec(keys)?, true)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(file)?;
    Ok(())
}

impl Inner {
    fn killed(&self, key: &Key) -> bool {
        self.killed_peers
            .get(key)
            .is_some_and(|until| *until > Instant::now())
    }

    /// Плашка агента нужна, если работает хоть что-то кроме заданий кластера.
    fn look(&self) -> Look {
        if self.remote_leases.is_empty() && self.local_sessions.iter().all(|s| s.cluster) {
            let labels: Vec<&str> = self.local_sessions.iter().map(|s| &*s.label).collect();
            Look::Cluster(labels.join(" · "))
        } else {
            Look::Agent
        }
    }

    /// Если диск откажет, остановка действует до выхода из программы, а запись повторится
    /// при следующем изменении.
    fn save_stopped(&mut self) {
        let Some(file) = &self.file else { return };
        let mut keys: Vec<Key> = self.killed_peers.keys().copied().collect();
        keys.sort_unstable();
        if self.saved.as_ref() != Some(&keys) && write_stopped(file, &keys).is_ok() {
            self.saved = Some(keys);
        }
    }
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
        g.local_sessions.retain(|s| s.id != self.id);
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

/// `by_owner` — остановил человек, а не выход из программы: только тогда другие ПК теряют
/// доверие.
fn stop_inner(inner: &Arc<Mutex<Inner>>, by_owner: bool) {
    let tokens: Vec<Arc<CancelToken>> = {
        let mut g = inner.lock().unwrap();
        if by_owner {
            let until = Instant::now() + Duration::from_secs(10);
            let keys: Vec<Key> = g.remote_leases.keys().copied().collect();
            for k in keys {
                g.killed_peers.insert(k, until);
            }
        }
        g.remote_leases.clear();
        g.banner = None;
        g.local_sessions
            .iter()
            .map(|s| Arc::clone(&s.token))
            .collect()
    };
    for tok in tokens {
        tok.cancel();
    }
    // Сначала остановка: диск может ответить не сразу.
    inner.lock().unwrap().save_stopped();
}

fn refresh_banner(g: &mut Inner, inner_arc: &Arc<Mutex<Inner>>) {
    if has_active_work(g) {
        let look = g.look();
        if let Some(banner) = &g.banner {
            banner.set(look);
        } else {
            let weak = Arc::downgrade(inner_arc);
            g.banner = Some(NativeBanner::show(look, move || {
                if let Some(strong) = weak.upgrade() {
                    stop_inner(&strong, true);
                }
            }));
        }
    } else {
        g.banner = None;
    }
}

impl AgentNodeState {
    /// Состояние узла с этим профилем. Остановка с плашки переживает перезапуск: программа
    /// перезапускается и сама, ради обновления, а доверие возвращает только владелец.
    pub fn open(profile: &Path, trusted: &[Key]) -> Self {
        let state = Self::default();
        {
            let mut g = state.inner.lock().unwrap();
            let file = profile.join("stopped.dat");
            let keys = match read_stopped(&file) {
                Ok(keys) => {
                    g.saved = Some(keys.clone());
                    keys
                }
                // Список не прочитался: пусть ответит владелец — обо всех, кому он доверял.
                Err(_) => trusted.to_vec(),
            };
            let now = Instant::now();
            g.killed_peers = keys.into_iter().map(|k| (k, now)).collect();
            g.file = Some(file);
        }
        state
    }

    pub fn begin_local_run(&self, label: &str, token: Arc<CancelToken>) -> LocalRunGuard {
        self.begin_run(label, token, false)
    }

    /// Задание кластера: своё по просьбе агента или сеанс другого ПК. Клавиша та же, а плашка
    /// называет задание и не останавливает его случайным щелчком.
    pub fn begin_cluster_run(&self, label: &str, token: Arc<CancelToken>) -> LocalRunGuard {
        self.begin_run(label, token, true)
    }

    fn begin_run(&self, label: &str, token: Arc<CancelToken>, cluster: bool) -> LocalRunGuard {
        self.local_stopped.store(false, Ordering::Release);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) as u64;
        let mut g = self.inner.lock().unwrap();
        g.local_sessions.push(LocalRun {
            id,
            label: label.to_string(),
            token,
            cluster,
        });
        refresh_banner(&mut g, &self.inner);
        LocalRunGuard {
            state_inner: Arc::clone(&self.inner),
            id,
        }
    }

    pub fn set_remote_activity(&self, key: Key, label: &str, ttl_sec: u32) {
        let mut g = self.inner.lock().unwrap();
        // Только что остановленному ПК плашку не возвращаем: он ничего не делает.
        if g.killed(&key) {
            return;
        }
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

    /// Тот ПК сообщил, что закончил. Начатые им операции остаются на плашке до своего конца:
    /// иначе владелец не увидел бы их и не смог бы остановить.
    pub fn clear_remote_activity(&self, key: Key) {
        let mut g = self.inner.lock().unwrap();
        if let Some(lease) = g.remote_leases.get_mut(&key) {
            lease.expires = Instant::now();
        }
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

    /// Сразу после остановки: отклоняется всё, даже одобренное владельцем.
    pub fn is_remote_killed(&self, key: Key) -> bool {
        self.inner.lock().unwrap().killed(&key)
    }

    /// После остановки «доверенная пара» не действует, пока владелец её не вернёт: иначе
    /// цикл агента продолжил бы работу, как только пройдут первые секунды.
    pub fn is_paused(&self, key: Key) -> bool {
        self.inner.lock().unwrap().killed_peers.contains_key(&key)
    }

    pub fn resume(&self, key: Key) {
        let mut g = self.inner.lock().unwrap();
        g.killed_peers.remove(&key);
        g.save_stopped();
    }

    pub fn is_local_stopped(&self) -> bool {
        self.local_stopped.load(Ordering::Acquire)
    }

    /// Останавливает все активные локальные и удалённые действия агента на этом узле.
    pub fn stop_all(&self) {
        self.local_stopped.store(true, Ordering::Release);
        stop_inner(&self.inner, true);
    }

    /// Прекращает всё при остановке узла. Доверие к другим ПК это не отменяет.
    pub fn shutdown(&self) {
        self.local_stopped.store(true, Ordering::Release);
        stop_inner(&self.inner, false);
    }

    /// Идут только задания кластера, без действий агента.
    pub fn only_cluster(&self) -> bool {
        matches!(self.inner.lock().unwrap().look(), Look::Cluster(_))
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
        if let Some(banner) = &g.banner {
            banner.set(g.look());
        }
        let mut parts: Vec<String> = g.local_sessions.iter().map(|s| s.label.clone()).collect();
        for lease in g.remote_leases.values() {
            parts.push(crate::i18n::trs(format!("удалённо: {}", lease.label)));
        }
        Some(parts.join(" · "))
    }

    pub fn is_active(&self) -> bool {
        self.active_summary().is_some()
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    const PC: Key = [7; 32];

    fn look(state: &AgentNodeState) -> Look {
        let g = state.inner.lock().unwrap();
        g.banner.as_ref().unwrap().look.lock().unwrap().clone()
    }

    /// Сообщение другого ПК «я закончил» не прячет его работающую команду от владельца.
    #[test]
    fn running_operation_stays_visible_and_stoppable() {
        let state = AgentNodeState::default();
        let op = state.begin_remote_op(PC, "команда");
        state.clear_remote_activity(PC);
        assert_eq!(look(&state), Look::Agent);
        assert!(state.is_active());
        state.stop_all();
        assert!(state.is_remote_killed(PC) && state.is_paused(PC));
        drop(op);

        state.resume(PC);
        let op = state.begin_remote_op(PC, "команда");
        state.clear_remote_activity(PC);
        drop(op);
        assert!(!state.is_active(), "после операции плашка снимается сразу");
        state.set_remote_activity(PC, "агент", 60);
        state.clear_remote_activity(PC);
        assert!(!state.is_active());
        state.stop_all();
        assert!(!state.is_paused(PC), "останавливать было нечего");
    }

    #[test]
    fn owner_stop_is_remembered_and_exit_is_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let open = || AgentNodeState::open(dir.path(), &[PC, [8; 32]]);
        let state = open();
        state.set_remote_activity(PC, "агент", 60);
        state.shutdown();
        assert!(!state.is_active() && !open().is_paused(PC));

        state.set_remote_activity(PC, "агент", 60);
        state.stop_all();
        let state = open();
        assert!(state.is_paused(PC) && !state.is_paused([8; 32]));
        assert!(!state.is_remote_killed(PC), "отказ без вопроса — только первые секунды");
        state.resume(PC);
        assert!(!open().is_paused(PC));

        // Испорченный список: снова спрашиваем обо всех, кому владелец доверял.
        std::fs::write(dir.path().join("stopped.dat"), b"?")?;
        let state = open();
        assert!(state.is_paused(PC) && state.is_paused([8; 32]));
        state.resume(PC);
        let state = open();
        assert!(!state.is_paused(PC) && state.is_paused([8; 32]));

        // И когда доверенный ПК один: пустой список тоже заменяет испорченный файл.
        std::fs::write(dir.path().join("stopped.dat"), b"?")?;
        let one = || AgentNodeState::open(dir.path(), &[PC]);
        let state = one();
        assert!(state.is_paused(PC));
        state.resume(PC);
        assert!(!one().is_paused(PC));
        Ok(())
    }

    #[test]
    fn cluster_banner_ignores_stray_clicks() {
        let state = AgentNodeState::default();
        let token = CancelToken::new();
        let job = state.begin_cluster_run("Кластер · «кадры»", token.clone());
        let cluster = Look::Cluster("Кластер · «кадры»".into());
        assert_eq!(look(&state), cluster);
        assert!(state.only_cluster());
        assert!(!cluster.stops(WM_LBUTTONDOWN, false));
        assert!(cluster.stops(WM_LBUTTONDOWN, true) && cluster.stops(WM_HOTKEY, false));

        // Начал работать агент — плашка агента, с прежним поведением.
        let run = state.begin_local_run("Агент", CancelToken::new());
        assert_eq!(look(&state), Look::Agent);
        assert!(!state.only_cluster() && Look::Agent.stops(WM_LBUTTONDOWN, false));
        drop(run);
        let op = state.begin_remote_op(PC, "команда");
        assert_eq!(look(&state), Look::Agent);
        drop(op);
        state.clear_remote_activity(PC);
        assert_eq!(look(&state), cluster);

        state.stop_all();
        assert!(token.is_stopped());
        drop(job);
        assert!(!state.is_active());
    }
}
