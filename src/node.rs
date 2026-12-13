use crate::{actions::*, metrics::*, wire::*};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::Write,
    net::{TcpListener, UdpSocket},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
const VERSION_ERROR: &str = "Несовместимая версия протокола. Обновите оба узла до OnePC Plus v3.";
pub fn admin() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    Monitor,
    Full,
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
    pub id: Identity,
    pub stats: Mutex<Stats>,
    epochs: Mutex<HashMap<Key, usize>>,
    pub grants: Mutex<HashMap<Key, (Access, String)>>,
    pub prompts: Mutex<VecDeque<Prompt>>,
    log: Mutex<File>,
    pub events: Mutex<VecDeque<String>>,
    active: AtomicUsize,
    pub(crate) profile: std::path::PathBuf,
    pub tool: Mutex<Option<(String, Vec<String>)>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Peer {
    pub addr: Addr,
    pub key: Key,
}
impl Node {
    pub fn start(addr: Addr, profile: &Path) -> Result<Arc<Self>> {
        let prefix = interfaces()
            .into_iter()
            .find(|(ip, _)| ip == addr.ip())
            .context("Выберите свой частный IPv4")?
            .1;
        ensure!(
            addr.ip().is_loopback() || admin(),
            "LAN требует локального запуска администратором"
        );
        let tcp = TcpListener::bind(addr)?;
        let std::net::SocketAddr::V4(addr) = tcp.local_addr()? else {
            bail!("IPv4")
        };
        let udp = UdpSocket::bind(addr)?;
        tcp.set_nonblocking(true)?;
        udp.set_read_timeout(Some(Duration::from_millis(250)))?;
        std::fs::create_dir_all(profile)?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(profile.join("audit.log"))?;
        let node = Arc::new(Self {
            id: Identity::new(addr, prefix)?,
            stats: Mutex::default(),
            epochs: Mutex::default(),
            grants: Mutex::default(),
            prompts: Mutex::default(),
            log: Mutex::new(log),
            events: Mutex::default(),
            active: AtomicUsize::new(0),
            profile: profile.to_owned(),
            tool: Mutex::default(),
        });
        node.audit(&format!("Старт {addr}"))?;
        let weak = Arc::downgrade(&node);
        thread::spawn(move || {
            let mut meter = Meter::new();
            while let Some(n) = weak.upgrade() {
                *n.stats.lock().unwrap() = meter.sample();
                drop(n);
                thread::sleep(Duration::from_secs(1));
            }
        });
        let weak = Arc::downgrade(&node);
        thread::spawn(move || {
            let mut buf = [0; 256];
            loop {
                let packet = udp.recv_from(&mut buf);
                let Some(n) = weak.upgrade() else { break };
                if let Ok((len, std::net::SocketAddr::V4(from))) = packet
                    && n.id.allows(*from.ip())
                    && let Ok(reply) = n.id.answer(&buf[..len])
                {
                    let _ = udp.send_to(&reply, from);
                }
            }
        });
        let weak = Arc::downgrade(&node);
        thread::spawn(move || {
            loop {
                let Some(n) = weak.upgrade() else { break };
                match tcp.accept() {
                    Ok((s, std::net::SocketAddr::V4(a)))
                        if n.id.allows(*a.ip()) && n.active.load(Ordering::Relaxed) < 24 =>
                    {
                        n.active.fetch_add(1, Ordering::Relaxed);
                        thread::spawn(move || {
                            if let Err(e) =
                                n.id.handshake(s, None).and_then(|mut c| n.serve(&mut c, a))
                            {
                                let _ = n.audit(&format!("{a} ошибка {e}"));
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
        Ok(node)
    }
    pub fn audit(&self, msg: &str) -> Result<()> {
        let line = format!(
            "{} {}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_secs(),
            msg.replace(['\r', '\n'], " ")
        );
        writeln!(self.log.lock().unwrap(), "{line}")?;
        let mut events = self.events.lock().unwrap();
        events.push_front(line);
        events.truncate(150);
        Ok(())
    }
    pub fn revoke(&self, key: Key) {
        self.grants.lock().unwrap().remove(&key);
        *self.epochs.lock().unwrap().entry(key).or_default() += 1;
        let _ = self.audit(&format!("Отзыв {}", code(&key)));
    }
    pub(crate) fn describe(r: &Request) -> String {
        match r {
            Request::Control(w) => format!("Управление окном PID {}", w.pid),
            Request::Batch(_) => "Очередь расчётов".into(),
            Request::Console(exe, args) => format!("Console({exe:?}, {} арг.)", args.len()),
            Request::Run(exe, args) => format!("Run({exe:?}, {} арг.)", args.len()),
            _ => format!("{r:?}"),
        }
    }
    fn ask(&self, key: Key, source: String, r: &Request) -> Result<Access> {
        let (answer, rx) = mpsc::channel();
        self.prompts.lock().unwrap().push_back(Prompt {
            key,
            source,
            request: match r {
                Request::Control(w)=>format!("ОТДЕЛЬНОЕ РАЗРЕШЕНИЕ · показ окна и управление мышью и клавиатурой до отключения (Ctrl+Alt+F10)\n{w:?}"),
                Request::Windows=>"Показать список заголовков доступных окон (без управления)".into(),
                Request::Batch(plan)=>format!("Разрешить обработку очереди до отключения? Только доверенные данные и программы.\n{plan:?}"),
                _=>format!("{r:?}")
            },
            pairing: matches!(r, Request::Pair),
            answer,
            since: Instant::now(),
        });
        rx.recv_timeout(Duration::from_secs(75))?
            .context("Отклонено владельцем")
    }
    fn serve(&self, c: &mut Channel, addr: Addr) -> Result<()> {
        let key = c.peer;
        // Reject both legacy representations before asking for any grant.
        let raw: serde_json::Value = c.get(65536)?;
        if raw == "Pair" || raw.get("Pair").is_some() {
            return c.put(&Reply::Error(VERSION_ERROR.into()));
        }
        let Ok(r) = serde_json::from_value::<Request>(raw) else {
            return c.put(&Reply::Error(VERSION_ERROR.into()));
        };
        let r = if matches!(r, Request::PlusPair) {
            Request::Pair
        } else {
            r
        };
        let label = format!("{} {}", addr.ip(), code(&key));
        let polling = matches!(r, Request::Monitor);
        if !polling {
            self.audit(&format!("{label} {}", Self::describe(&r)))?;
        }
        let result = (|| -> Result<Reply> {
            let access = || self.grants.lock().unwrap().get(&key).map(|g| g.0);
            if matches!(r, Request::Pair) {
                let a = if let Some(a) = access() {
                    a
                } else {
                    let a = self.ask(key, addr.to_string(), &r)?;
                    ensure!(
                        a != Access::Full || admin() || (cfg!(test) && addr.ip().is_loopback()),
                        "Требуются права администратора"
                    );
                    self.grants
                        .lock()
                        .unwrap()
                        .insert(key, (a, addr.ip().to_string()));
                    a
                };
                return Ok(Reply::Ok(format!("v3:{a:?}")));
            }
            ensure!(access().is_some(), "Сначала сопряжение");
            if polling {
                return Ok(Reply::Stats(self.stats.lock().unwrap().clone()));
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
            let check = || {
                ensure!(epoch == generation(), "Разрешения изменены");
                ensure!(access() == Some(Access::Full), "Полный доступ не разрешён");
                Ok(())
            };
            check()?;
            match &r {
                Request::VideoTools => {
                    crate::pool::tools()?;
                    return Ok(Reply::Ready);
                }
                Request::Control(_) | Request::Windows | Request::Batch(_) => {
                    if let Request::Control(w) = &r {
                        w.verify()?;
                    }
                    self.ask(key, addr.to_string(), &r)?;
                    check()?;
                    return match r {
                        Request::Windows => Ok(Reply::Windows(crate::capture::list())),
                        Request::Control(w) => {
                            self.audit(&format!(
                                "{label} · разрешено управление окном PID {}",
                                w.pid
                            ))?;
                            crate::capture::serve(c, w, check)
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
                    .context("Внешняя команда не настроена")?;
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
                    format!("{addr} · файл {size} байт последним аргументом"),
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
            if matches!(
                r,
                Request::MakeDir(_)
                    | Request::Delete(_)
                    | Request::Console(..)
                    | Request::Run(..)
                    | Request::Stop(_)
                    | Request::Write(..)
            ) {
                self.ask(key, addr.to_string(), &r)?;
            }
            execute(c, r, check)
        })();
        let reply = result.unwrap_or_else(|e| Reply::Error(e.to_string()));
        if !polling {
            let status = match &reply {
                Reply::Error(e) => format!("отказ {e}"),
                Reply::Ok(s) => s.clone(),
                _ => "OK".into(),
            };
            self.audit(&format!("{label} {status}"))?;
        }
        c.put(&reply)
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
        if !matches!(r, Request::Monitor) {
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
            _ => {}
        }
        if matches!(r, Request::Pair) {
            c.put(&Request::PlusPair)?;
        } else {
            c.put(&r)?;
        }
        let get = |c: &mut Channel| -> Result<Reply> {
            match c.get(32 * 1024 * 1024)? {
                Reply::Error(e) => bail!("{e}"),
                v => Ok(v),
            }
        };
        match (r, get(&mut c)?) {
            (Request::Pair, Reply::Ok(v)) => Ok(Reply::Ok(
                v.strip_prefix("v3:").context(VERSION_ERROR)?.into(),
            )),
            (Request::Read(_), Reply::Size(size)) => {
                save(&mut c, local, size, || Ok(()), progress)?;
                get(&mut c)
            }
            (Request::Write(_, size) | Request::Compute(_, size), Reply::Ready) => {
                let mut f = File::open(checked(local)?)?;
                send_file(&mut c, &mut f, size, || Ok(()), progress)?;
                get(&mut c)
            }
            (_, other) => Ok(other),
        }
    }
}
