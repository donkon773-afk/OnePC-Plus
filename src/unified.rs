use super::*;
use anyhow::{Context, Result, bail, ensure};
use ring::{
    hmac, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU32,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

#[derive(Clone, Serialize, Deserialize)]
struct Credential {
    salt: Key,
    derived: Key,
}

fn random() -> Result<Key> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Ошибка генератора случайных чисел"))?;
    Ok(bytes)
}
const ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
impl Credential {
    fn new(password: &str) -> Result<Self> {
        ensure!(
            password.chars().count() >= 10 && password.len() <= 512,
            "Пароль от 10 символов до 512 байт"
        );
        let salt = random()?;
        let mut derived = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            &salt,
            password.as_bytes(),
            &mut derived,
        );
        Ok(Self { salt, derived })
    }
    fn signing_key(&self) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, &self.derived)
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Owner {
    pub peer: Key,
    credential: Credential,
    failures: u32,
    until: u64,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
impl Owner {
    fn available(&self) -> Result<()> {
        let wait = self.until.saturating_sub(now());
        ensure!(wait == 0, "Пауза после ошибок пароля, осталось {wait} с");
        Ok(())
    }
    fn record(&mut self, ok: bool) {
        if ok {
            self.failures = 0;
            self.until = 0;
        } else {
            self.failures = self.failures.saturating_add(1);
            if self.failures >= 5 {
                self.until = now() + (30u64 << (self.failures - 5).min(7));
            }
        }
    }
}
#[derive(Default)]
pub struct Mode {
    connecting: Mutex<()>,
    live: Mutex<Option<Session>>,
}
struct Session {
    key: Key,
    banner: capture::Banner,
    socket: Channel,
    incoming: Option<String>,
    outgoing: Option<String>,
    draft: String,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.cancel()
    }
}
impl Session {
    fn cancel(&self) {
        self.banner.0.store(false, Ordering::Release);
        self.socket.shutdown();
    }
}
impl Mode {
    pub fn busy(&self) -> bool {
        self.connecting.try_lock().is_err() || self.live.lock().unwrap().is_some()
    }
    pub fn stop(&self, key: Option<Key>) {
        let live = self.live.lock().unwrap();
        if let Some(s) = live.as_ref().filter(|s| key.is_none_or(|k| s.key == k)) {
            s.cancel();
        }
    }
    pub fn permit(&self, key: Key, r: &Request) -> Option<Arc<AtomicBool>> {
        if !matches!(
            r,
            Request::Windows
                | Request::MakeDir(_)
                | Request::Inbox(..)
                | Request::AgentShell { .. }
                | Request::AgentWriteFile { .. }
                | Request::AgentEditFile { .. }
                | Request::AgentRollback { .. }
        ) {
            return None;
        }
        let session = self.live.lock().unwrap();
        let s = session.as_ref()?;
        (s.key == key && s.banner.0.load(Ordering::Acquire)).then(|| s.banner.0.clone())
    }
}
// Secrets travel only inside the authenticated channel, never in Request or Reply debug output.
#[derive(Serialize, Deserialize)]
struct Login {
    proof: Vec<u8>,
    replacement: Option<Credential>,
}
fn ready(c: &mut Channel) -> Result<()> {
    match c.get::<Reply>(4096)? {
        Reply::Ready => Ok(()),
        Reply::Error(e) => bail!("{e}"),
        _ => bail!("Неверный ответ режима"),
    }
}
impl Node {
    pub fn inbox_path(&self, name: &str, size: u64) -> Result<String> {
        ensure!(
            size <= 1024 * 1024 * 1024,
            "Максимальный размер файла 1 ГиБ"
        );
        ensure!(
            !name.is_empty()
                && !name.contains(['/', '\\', ':'])
                && !name.chars().any(char::is_control),
            "Нужен только файл без пути"
        );
        let dir = self.profile.join("Inbox");
        let path = dir.join(name).display().to_string();
        checked(&path)?;
        std::fs::create_dir_all(dir)?;
        Ok(path)
    }
    pub fn mutual(&self, key: Key) -> bool {
        let s = self.settings.lock().unwrap();
        [&s.incoming, &s.outgoing].iter().all(|list| {
            list.iter()
                .any(|d| d.peer.key == key && d.access != Access::Monitor)
        }) && self
            .grants
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|g| g.0 != Access::Monitor)
            && !self.stopped()
    }
    fn owner(&self, key: Key) -> Option<Owner> {
        self.settings
            .lock()
            .unwrap()
            .owners
            .iter()
            .find(|o| o.peer == key)
            .cloned()
    }
    fn store_owner(&self, owner: Owner, epoch: usize) -> Result<()> {
        let mut s = self.settings.lock().unwrap();
        ensure!(
            !self.stopped() && self.epoch(owner.peer) == epoch,
            "Доверие отозвано"
        );
        let mut next = s.clone();
        next.owners.retain(|o| o.peer != owner.peer);
        next.owners.push(owner);
        next.save(&self.profile)?;
        *s = next;
        Ok(())
    }
    fn verify_owner(&self, mut owner: Owner, epoch: usize, ok: bool) -> Result<()> {
        let changed = !ok || owner.failures != 0;
        owner.record(ok);
        if changed {
            self.store_owner(owner.clone(), epoch)?;
        }
        if !ok {
            self.audit(&crate::i18n::trs(format!(
                "{} неверный пароль, попытка {}",
                code(&owner.peer),
                owner.failures
            )))?;
            owner.available()?;
            bail!("Неверный пароль")
        }
        Ok(())
    }
    fn activate(&self, c: &Channel, banner: capture::Banner, epoch: usize) -> Result<()> {
        let mut live = self.mode.live.lock().unwrap();
        ensure!(
            banner.0.load(Ordering::Acquire)
                && live.is_none()
                && self.epoch(c.peer) == epoch
                && !self.stopped()
                && self.grants.lock().unwrap().contains_key(&c.peer),
            "Включение отменено"
        );
        self.audit(&crate::i18n::trs(format!(
            "{} Единый компьютер включён",
            code(&c.peer)
        )))?;
        *live = Some(Session {
            key: c.peer,
            banner,
            socket: c.opposite()?,
            incoming: None,
            outgoing: None,
            draft: String::new(),
        });
        Ok(())
    }
    pub fn receive_mode(&self, c: &mut Channel, addr: Addr) -> Result<Reply> {
        let _lock = self
            .mode
            .connecting
            .try_lock()
            .map_err(|_| anyhow::anyhow!("Режим занят"))?;
        let key = c.peer;
        let epoch = self.epoch(key);
        ensure!(self.mutual(key), "Нужен взаимный полный доступ");
        ensure!(self.mode.live.lock().unwrap().is_none(), "Уже включено");
        let owner = self.owner(key);
        if let Some(o) = &owner {
            o.available()?;
        } else {
            self.ask(key, addr.to_string(), &Request::Unified)?;
        }
        c.read_timeout(5)?;
        let challenge = random()?;
        c.put(&Reply::Ready)?;
        c.put(&(challenge, owner.as_ref().map(|o| o.credential.salt)))?;
        let login: Login = c.get(2048)?;
        if let Some(o) = owner {
            let ok = hmac::verify(&o.credential.signing_key(), &challenge, &login.proof).is_ok();
            self.verify_owner(o, epoch, ok)?;
        } else {
            ensure!(login.replacement.is_some(), "Не задан пароль");
        }
        let banner = capture::Banner::show(true)?;
        if let Some(credential) = login.replacement {
            self.store_owner(
                Owner {
                    peer: key,
                    credential,
                    failures: 0,
                    until: 0,
                },
                epoch,
            )?;
            self.audit(&crate::i18n::trs(format!(
                "{} задан пароль пары",
                code(&key)
            )))?;
        }
        c.put(&Reply::Ready)?;
        ready(c)?;
        self.activate(c, banner, epoch)?;
        self.exchange(c, false);
        Ok(Reply::Ready)
    }
    pub(crate) fn start_mode(
        self: &Arc<Self>,
        p: Peer,
        password: String,
        new: String,
    ) -> Result<()> {
        let _lock = self
            .mode
            .connecting
            .try_lock()
            .map_err(|_| anyhow::anyhow!("Режим занят"))?;
        let epoch = self.epoch(p.key);
        ensure!(self.mutual(p.key), "Нужен взаимный полный доступ");
        ensure!(self.mode.live.lock().unwrap().is_none(), "Уже включено");
        let owner = self.owner(p.key);
        if let Some(o) = &owner {
            o.available()?;
            let ok = pbkdf2::verify(
                pbkdf2::PBKDF2_HMAC_SHA256,
                ROUNDS,
                &o.credential.salt,
                password.as_bytes(),
                &o.credential.derived,
            )
            .is_ok();
            self.verify_owner(o.clone(), epoch, ok)?;
        }
        let replacement = if owner.is_none() {
            Some(Credential::new(&password)?)
        } else if !new.is_empty() {
            Some(Credential::new(&new)?)
        } else {
            None
        };
        drop(password);
        drop(new);
        let mut c = self.id.connect(p.addr, p.key)?;
        c.put(&Request::Unified)?;
        ready(&mut c)?;
        c.read_timeout(5)?;
        let (challenge, salt): (Key, Option<Key>) = c.get(1024)?;
        ensure!(
            salt == owner.as_ref().map(|o| o.credential.salt),
            "Пароли пары рассинхронизированы. Забудьте устройство на обоих ПК и выполните сопряжение заново."
        );
        let proof = owner
            .map(|o| {
                hmac::sign(&o.credential.signing_key(), &challenge)
                    .as_ref()
                    .to_vec()
            })
            .unwrap_or_default();
        c.put(&Login {
            proof,
            replacement: replacement.clone(),
        })?;
        ready(&mut c)?;
        if let Some(credential) = replacement {
            self.store_owner(
                Owner {
                    peer: p.key,
                    credential,
                    failures: 0,
                    until: 0,
                },
                epoch,
            )?;
            self.audit(&crate::i18n::trs(format!(
                "{} задан пароль пары",
                code(&p.key)
            )))?;
        }
        let banner = capture::Banner::show(true)?;
        c.put(&Reply::Ready)?;
        ready(&mut c)?;
        self.activate(&c, banner, epoch)?;
        let node = self.clone();
        thread::spawn(move || node.exchange(&mut c, true));
        Ok(())
    }
    fn exchange(&self, c: &mut Channel, client: bool) {
        let mut run = || -> Result<()> {
            if !client {
                c.put(&Reply::Ready)?;
            }
            loop {
                let read = |c: &mut Channel| -> Result<()> {
                    if let Some(text) = c.get::<Option<String>>(100_000)? {
                        ensure!(text.len() <= 16384);
                        self.audit(&crate::i18n::trs(format!(
                            "{} получен текст, {} байт",
                            code(&c.peer),
                            text.len()
                        )))?;
                        self.mode
                            .live
                            .lock()
                            .unwrap()
                            .as_mut()
                            .context(crate::i18n::tr("Остановлено"))?
                            .incoming = Some(text);
                    }
                    Ok(())
                };
                if !client {
                    read(c)?;
                }
                let next = {
                    let mut live = self.mode.live.lock().unwrap();
                    let s = live.as_mut().context(crate::i18n::tr("Остановлено"))?;
                    ensure!(s.banner.0.load(Ordering::Acquire), "Режим выключен");
                    s.outgoing.take()
                };
                c.put(&next)?;
                if client {
                    read(c)?;
                    thread::sleep(Duration::from_millis(150));
                }
            }
        };
        let result = run();
        self.mode.live.lock().unwrap().take();
        let reason = result.err().map(|e| e.to_string()).unwrap_or_default();
        let _ = self.audit(&crate::i18n::trs(format!(
            "{} Единый компьютер выключен · {reason}",
            code(&c.peer)
        )));
    }
}

#[derive(Default)]
pub struct Panel {
    selected: Option<Key>,
    password: String,
    new: String,
}
impl App {
    pub fn mode_panel(&mut self, ui: &mut Ui, n: &Node, p: Peer) {
        let mut live = n.mode.live.lock().unwrap();
        if let Some(s) = live.as_mut() {
            if s.key == p.key {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(crate::i18n::tr("Единый компьютер включён"));
                    if ui.button(crate::i18n::tr("Выключить режим")).clicked() {
                        s.cancel();
                    }
                });
                ui.label(crate::i18n::trs(format!(
                    "Папка приёма · {}",
                    n.profile.join("Inbox").display()
                )));
                ui.label(crate::i18n::tr(
                    "Общий буфер текста · вставьте текст для отправки (до 16 КиБ)",
                ));
                ui.text_edit_multiline(&mut s.draft);
                if ui
                    .add_enabled(
                        !s.draft.is_empty() && s.draft.len() <= 16384 && s.outgoing.is_none(),
                        egui::Button::new(crate::i18n::tr("Отправить текст")),
                    )
                    .clicked()
                {
                    match n.audit(&crate::i18n::trs(format!(
                        "{} отправка текста, {} байт",
                        code(&p.key),
                        s.draft.len()
                    ))) {
                        Ok(()) => s.outgoing = Some(std::mem::take(&mut s.draft)),
                        Err(e) => self.status = e.to_string(),
                    }
                }
                if let Some(text) = &s.incoming {
                    ui.label(crate::i18n::tr("Получено от второго ПК"));
                    egui::ScrollArea::vertical().max_height(90.).show(ui, |ui| {
                        ui.monospace(text);
                    });
                    if ui
                        .button(crate::i18n::tr("Копировать в буфер Windows"))
                        .clicked()
                    {
                        ui.ctx().copy_text(text.clone());
                    }
                }
            }
            return;
        }
        drop(live);
        if self.mode_ui.selected != Some(p.key) {
            if ui.button(crate::i18n::tr("Единый компьютер…")).clicked() {
                self.mode_ui = Panel {
                    selected: Some(p.key),
                    ..Default::default()
                };
            }
            return;
        }
        ui.label(crate::i18n::tr("Без запросов доступны приём новых файлов в Inbox, создание папок, список окон и обмен текстом. Для запуска программ и других изменений нужно подтверждение."));
        self.service_row(ui);
        let first = n.owner(p.key).is_none();
        ui.label(if first {
            crate::i18n::tr("Задайте пароль этой пары (от 10 символов)")
        } else {
            crate::i18n::tr("Пароль этой пары")
        });
        ui.add(egui::TextEdit::singleline(&mut self.mode_ui.password).password(true));
        ui.label(if first {
            crate::i18n::tr("Повторите пароль")
        } else {
            crate::i18n::tr("Для смены введите новый пароль, иначе оставьте поле пустым")
        });
        ui.add(egui::TextEdit::singleline(&mut self.mode_ui.new).password(true));
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !self.busy,
                    egui::Button::new(crate::i18n::tr("Включить режим")),
                )
                .clicked()
            {
                let panel = std::mem::take(&mut self.mode_ui);
                if first && panel.password != panel.new {
                    self.status = crate::i18n::tr("Пароли не совпали").into();
                } else {
                    self.background(move |n| {
                        n.start_mode(p, panel.password, panel.new)?;
                        Ok(Event::Found)
                    });
                }
            }
            if ui.button(crate::i18n::tr("Отмена")).clicked() {
                self.mode_ui = Default::default();
            }
        });
    }
}

impl App {
    /// Служба «OnePC Plus Node»: установка и удаление через один запрос UAC.
    fn service_row(&mut self, ui: &mut Ui) {
        let installed = crate::service::installed();
        ui.horizontal_wrapped(|ui| {
            ui.label(if installed {
                crate::i18n::tr("Служба OnePC Plus Node установлена: в режиме программы запускаются с правами администратора без окна UAC.")
            } else {
                crate::i18n::tr("Служба не установлена: программы в режиме запускаются с обычными правами.")
            });
            let (text, flag) = if installed {
                (crate::i18n::tr("Удалить службу"), "--uninstall-service")
            } else {
                (crate::i18n::tr("Установить службу (UAC)"), "--install-service --autostart-ui")
            };
            if ui.add_enabled(!self.busy, egui::Button::new(text)).clicked() {
                self.background(move |_| {
                    crate::service::elevate(flag)?;
                    Ok(Event::Found)
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wait(f: impl Fn() -> bool) {
        for _ in 0..1500 {
            if f() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("Истекло время ожидания");
    }
    fn decision<T: Send>(
        n: &Node,
        allow: bool,
        work: impl FnOnce() -> Result<T> + Send,
    ) -> Result<T> {
        thread::scope(|scope| {
            let h = scope.spawn(work);
            wait(|| h.is_finished() || !n.prompts.lock().unwrap().is_empty());
            if let Some(prompt) = n.prompts.lock().unwrap().pop_front() {
                prompt.answer.send(allow.then_some(Access::Full)).unwrap();
            }
            h.join().unwrap()
        })
    }
    #[test]
    fn unified_loopback() -> Result<()> {
        let root = std::env::current_dir()?.join("target-v2");
        std::fs::create_dir_all(&root)?;
        let tmp = tempfile::tempdir_in(root)?;
        let start = |name: &str| Node::start("127.0.0.1:0".parse()?, &tmp.path().join(name));
        let a = start("a")?;
        let b = start("b")?;
        let peer = |n: &Node| Peer {
            key: n.id.key(),
            addr: n.id.addr,
        };
        let pa = peer(&a);
        let pb = peer(&b);
        println!("A {} B {}", pa.addr, pb.addr);
        let password = "example-password";
        let new = "changed-password";
        let begin = || a.start_mode(pb, password.into(), String::new());
        assert!(begin().is_err());
        decision(&b, true, || a.pair(pb, "B".into()))?;
        assert!(begin().is_err());
        decision(&a, true, || b.pair(pa, "A".into()))?;
        assert!(decision(&b, false, begin).is_err());
        assert!(a.owner(pb.key).is_none());
        decision(&b, true, begin)?;
        let active = || {
            a.mode.permit(pb.key, &Request::Windows).is_some()
                && b.mode.permit(pa.key, &Request::Windows).is_some()
        };
        let idle = || !a.mode.busy() && !b.mode.busy();
        wait(active);
        assert!(b.mode.permit([1; 32], &Request::Windows).is_none());
        let path = tmp.path().join("sample");
        let mkdir = || a.call(pb, Request::MakeDir(path.display().to_string()), "");
        mkdir()?;
        assert!(path.is_dir());
        let src = a.profile.join("пример.txt");
        std::fs::write(&src, b"123")?;
        let send = || {
            a.call(
                pb,
                Request::Inbox("пример.txt".into(), 3),
                src.to_str().unwrap(),
            )
        };
        send()?;
        assert!(send().is_err());
        assert_eq!(std::fs::read(b.profile.join("Inbox/пример.txt"))?, b"123");
        assert!(b.inbox_path("..\\outside", 1).is_err());
        assert!(b.inbox_path("CON", 1).is_err());
        assert!(a.prompts.lock().unwrap().is_empty() && b.prompts.lock().unwrap().is_empty());
        let text = "секрет буфера";
        b.mode.live.lock().unwrap().as_mut().unwrap().outgoing = Some(text.into());
        wait(|| {
            a.mode
                .live
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| s.incoming.as_deref() == Some(text))
        });
        b.mode.stop(None);
        wait(idle);
        assert!(
            decision(&b, false, mkdir)
                .unwrap_err()
                .to_string()
                .contains("Отклонено")
        );
        assert!(send().is_err());
        let mut bad = a.id.connect(pb.addr, pb.key)?;
        bad.put(&Request::Unified)?;
        ready(&mut bad)?;
        let _: (Key, Option<Key>) = bad.get(1024)?;
        bad.put(&Login {
            proof: vec![0; 32],
            replacement: None,
        })?;
        assert!(ready(&mut bad).unwrap_err().to_string().contains("пароль"));
        wait(idle);
        assert_eq!(b.owner(pa.key).unwrap().failures, 1);
        begin()?;
        wait(active);
        let flag = a.mode.permit(pb.key, &Request::Windows).unwrap();
        flag.store(false, Ordering::Release);
        assert!(a.mode.permit(pb.key, &Request::Windows).is_none());
        wait(idle);
        b.start_mode(pa, password.into(), new.into())?;
        wait(active);
        b.mode.stop(None);
        wait(idle);
        assert!(begin().is_err());
        a.start_mode(pb, new.into(), String::new())?;
        wait(active);
        a.mode.stop(None);
        wait(idle);
        for _ in 0..5 {
            assert!(begin().is_err());
        }
        assert!(
            a.start_mode(pb, new.into(), String::new())
                .unwrap_err()
                .to_string()
                .contains("Пауза")
        );
        let stored = store::Settings::open(&a.profile)?.owners.remove(0);
        assert_eq!(stored.failures, 5);
        assert!(stored.available().is_err());
        let mut changed = stored.clone();
        changed.record(false);
        assert!(changed.until >= stored.until + 30);
        changed.record(true);
        assert!(changed.available().is_ok());
        a.store_owner(changed, a.epoch(pb.key))?;
        b.start_mode(pa, new.into(), String::new())?;
        wait(active);
        a.forget(pb.key)?;
        wait(idle);
        assert!(a.owner(pb.key).is_none());
        for n in [&a, &b] {
            let log = std::fs::read_to_string(n.profile.join("audit.log"))?;
            assert!(
                log.contains("Единый компьютер включён")
                    && log.contains("Единый компьютер выключен")
            );
            assert!(!log.contains(password) && !log.contains(new) && !log.contains(text));
            n.shutdown();
        }
        Ok(())
    }
}
