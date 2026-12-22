//! Копирование и согласие владельца между узлами в одном процессе.
use crate::{
    actions::{Refused, Reply, Request},
    approval::CopyPlan,
    cas::{CHUNK, Manifest, Store},
    cas_net::{self, OLD_LIMIT},
    node::{Access, Node, Peer},
    tree,
    wire::Addr,
};
use anyhow::Result;
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

struct Bench {
    root: tempfile::TempDir,
    nodes: Vec<Arc<Node>>,
}
impl Bench {
    fn new(names: &[&str]) -> Result<Self> {
        let base = std::env::current_dir()?.join("target");
        fs::create_dir_all(&base)?;
        let root = tempfile::Builder::new()
            .prefix("onepc-copy-")
            .tempdir_in(base)?;
        let nodes = names
            .iter()
            .map(|n| Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &root.path().join(n)))
            .collect::<Result<_>>()?;
        Ok(Self { root, nodes })
    }
    /// Узлы `a` и `b`, где `a` имеет полный доступ к `b`.
    fn pair() -> Result<(Self, Arc<Node>, Arc<Node>, Peer)> {
        let bench = Self::new(&["A", "B"])?;
        let (a, b) = (bench.nodes[0].clone(), bench.nodes[1].clone());
        let owner = Owner::new(&b, true);
        a.pair(peer(&b), "ПК-Б".into())?;
        assert_eq!(owner.asked().len(), 1);
        let pb = peer(&b);
        Ok((bench, a, b, pb))
    }
    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name.replace('/', "\\"))
    }
    fn text(&self, name: &str) -> String {
        self.path(name).display().to_string()
    }
    /// Неповторяющиеся данные, иначе одинаковые блоки внутри файла совпали бы.
    fn file(&self, name: &str, len: usize, seed: u8) -> Result<String> {
        let mut x = seed as u64 + 1;
        let mut data = Vec::with_capacity(len + 8);
        while data.len() < len {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            data.extend_from_slice(&(x ^ (x >> 29)).to_le_bytes());
        }
        data.truncate(len);
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, data)?;
        Ok(path.display().to_string())
    }
}
impl Drop for Bench {
    fn drop(&mut self) {
        for n in &self.nodes {
            n.shutdown();
        }
    }
}
fn peer(n: &Node) -> Peer {
    Peer {
        addr: n.id.addr,
        key: n.id.key(),
    }
}
fn log(n: &Node) -> String {
    fs::read_to_string(n.profile.join("audit.log")).unwrap()
}
fn wait(f: impl Fn() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed().as_secs() < 30, "Истекло время ожидания");
        thread::sleep(Duration::from_millis(5));
    }
}
fn same(a: &str, b: &str) -> bool {
    fs::read(a).unwrap() == fs::read(b).unwrap()
}

/// Владелец ПК, который одинаково отвечает на все запросы, пока жив.
struct Owner {
    stop: Arc<AtomicBool>,
    asked: Arc<Mutex<Vec<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Owner {
    fn new(node: &Arc<Node>, allow: bool) -> Self {
        let (stop, asked) = (Arc::new(AtomicBool::new(false)), Arc::default());
        let thread = thread::spawn({
            let (node, stop, asked) = (node.clone(), stop.clone(), Arc::clone(&asked));
            move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(q) = node.prompts.lock().unwrap().pop_front() {
                        let asked: &Mutex<Vec<String>> = &asked;
                        asked.lock().unwrap().push(q.request);
                        let _ = q.answer.send(allow.then_some(Access::Full));
                    }
                    thread::sleep(Duration::from_millis(3));
                }
            }
        });
        Self {
            stop,
            asked,
            thread: Some(thread),
        }
    }
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn short_name(path: &str) -> String {
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let mut out = [0u16; 512];
    let n = unsafe { GetShortPathNameW(wide.as_ptr(), out.as_mut_ptr(), out.len() as u32) };
    String::from_utf16_lossy(&out[..n as usize])
}

fn copy(node: &Node, src: &str, to: Peer, dst: &str, folder: bool) -> Result<Reply> {
    tree::transfer(
        node,
        (None, src.into()),
        (Some(to), dst.into()),
        folder,
        |_, _, _, _| {},
    )
}

#[test]
fn folder_copy_asks_once_and_only_for_what_was_named() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    for i in 0..4 {
        t.file(&format!("src/f{i}.bin"), 1000 + i, i as u8)?;
    }
    t.file("src/sub/big.bin", CHUNK * 2 + 9, 9)?;
    fs::create_dir_all(t.path("src/empty"))?;
    let (src, dst) = (t.text("src"), t.text("dst"));
    {
        let owner = Owner::new(&b, true);
        copy(&a, &src, pb, &dst, true)?;
        let asked = owner.asked();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].contains("файлов: 5, папок: 3") && asked[0].ends_with(&dst));
    }
    for name in ["f0.bin", "f3.bin", "sub/big.bin"] {
        assert!(same(&format!("{src}/{name}"), &format!("{dst}/{name}")));
    }
    assert!(t.path("dst/empty").is_dir());

    let write = |path: String, size| {
        let local = t.file("small.bin", size as usize, 1).unwrap();
        a.call(pb, Request::Write(path, size), &local)
    };
    // Задание закончилось вместе с копированием.
    let owner = Owner::new(&b, false);
    assert!(write(t.text("dst/late.bin"), 5).is_err());
    assert_eq!(owner.asked().len(), 1);
    drop(owner);
    // Отказ приходит до передачи данных и ничего не создаёт.
    let owner = Owner::new(&b, false);
    let e = copy(&a, &src, pb, &t.text("no"), true).unwrap_err();
    assert!(e.to_string().contains("Отклонено"), "{e}");
    assert_eq!(owner.asked().len(), 1);
    assert!(!t.path("no").exists());
    drop(owner);

    // Согласие не распространяется дальше названного места, числа и размера.
    let plan = CopyPlan {
        dst: t.text("job"),
        files: 2,
        folders: 1,
        bytes: Some(100),
    };
    let begin = || a.call(pb, Request::CopyBegin(plan.clone()), "");
    {
        let _yes = Owner::new(&b, true);
        assert!(matches!(begin()?, Reply::CopyReady(_)));
    }
    let no = Owner::new(&b, false);
    a.call(pb, Request::MakeDir(t.text("job")), "")?;
    write(t.text("job/one"), 60)?;
    assert_eq!(no.asked().len(), 0);
    for (path, size) in [("job/two", 41), ("job2", 1), ("outside", 1)] {
        assert!(write(t.text(path), size).is_err());
    }
    assert_eq!(no.asked().len(), 3);
    write(t.text("job/two"), 40)?;
    assert!(write(t.text("job/three"), 0).is_err(), "лишний файл");
    // Другие действия разрешение на копирование не открывает.
    let gone = a.call(pb, Request::Delete(t.text("job/one")), "");
    assert!(gone.is_err() && t.path("job/one").exists());
    assert_eq!(no.asked().len(), 5);
    // Отзыв доверия закрывает и начатое задание.
    a.call(pb, Request::CopyEnd(t.text("job")), "")?;
    assert!(write(t.text("job/two2"), 0).is_err());
    assert_eq!(no.asked().len(), 6);
    Ok(())
}

#[test]
fn trusted_pair_covers_new_files_and_nothing_else() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let ka = a.id.key();
    let small = t.file("small.bin", 3000, 1)?;
    let big = t.file("tree/big.bin", CHUNK + 17, 2)?;
    let write = |path: String| a.call(pb, Request::Write(path, 3000), &small);
    let mkdir = |path: String| a.call(pb, Request::MakeDir(path), "");
    // Манифест одного и того же файла: блок уже у получателя.
    let data = fs::read(&small)?;
    let m = Manifest {
        size: 3000,
        chunks: vec![crate::cas::name(&data)],
    };
    cas_net::put_chunk(&a, pb, &m.chunks[0], &data)?;
    let assemble = |path: String| a.call(pb, Request::CasAssemble(m.clone(), path), "");

    // Без доверия каждый вопрос доходит до владельца, отказ ничего не создаёт.
    let no = Owner::new(&b, false);
    assert!(write(t.text("w0")).is_err());
    assert!(mkdir(t.text("d0")).is_err());
    assert!(assemble(t.text("c0")).is_err());
    assert_eq!(no.asked().len(), 3, "{:?}", no.asked());
    assert!(["w0", "d0", "c0"].iter().all(|n| !t.path(n).exists()));

    b.set_agent_trusted(ka, true)?;
    write(t.text("w1"))?;
    mkdir(t.text("d1"))?;
    assemble(t.text("c1"))?;
    copy(&a, &t.text("tree"), pb, &t.text("tree2"), true)?;
    assert!(same(&small, &t.text("w1")) && same(&small, &t.text("c1")));
    assert!(same(&big, &t.text("tree2/big.bin")));
    assert_eq!(no.asked().len(), 3, "доверенная пара не спрашивает");
    let journal = log(&b);
    for path in ["w1", "d1", "c1", "tree2"] {
        let line = format!("(доверенная пара) · {:?}", t.text(path));
        assert!(journal.contains(&line), "{path} нет в журнале");
    }
    assert!(write(t.text("w1")).is_err(), "перезапись запрещена и здесь");

    // Жёсткие запреты действуют в любом написании и отказывают без вопроса.
    let system = std::env::var("SystemRoot")?;
    // Короткое имя 8.3 ведёт в ту же запрещённую папку (на томе без таких имён совпадает
    // с длинным).
    fs::create_dir_all(t.path("Windows Defender"))?;
    let short = short_name(&t.text("Windows Defender"));
    for path in [
        format!(r"{system}\System32\drivers\onepc-test.sys"),
        format!(r"{system}\System32\\DRIVERS\onepc-test.sys"),
        format!(r"{system}\System32\drivers\onepc-test\deep"),
        format!(r"{short}\new"),
    ] {
        for r in [
            write(path.clone()),
            mkdir(path.clone()),
            assemble(path.clone()),
            copy(&a, &t.text("tree"), pb, &path, true),
        ] {
            let e = r.unwrap_err();
            assert!(e.is::<Refused>(), "{e}");
            assert!(e.to_string().contains("Запрещено политикой"), "{e}");
        }
        assert!(!Path::new(&path).exists());
    }
    assert_eq!(no.asked().len(), 3);

    // Всё остальное по-прежнему спрашивает.
    let victim = t.text("w1");
    for r in [
        Request::Delete(victim.clone()),
        Request::Recycle(victim.clone()),
        Request::Rename(victim.clone(), "w9".into()),
        Request::Shortcut(t.text("link.lnk"), victim.clone()),
        Request::OpenFile(victim.clone()),
        Request::Run("no-such.exe".into(), vec![]),
        Request::Console("no-such.exe".into(), vec![]),
        Request::Stop((u32::MAX, 0, "no-such".into())),
    ] {
        let before = no.asked().len();
        let text = format!("{r:?}");
        let e = a.call(pb, r, "").unwrap_err();
        assert!(e.to_string().contains("Отклонено"), "{text}: {e}");
        assert_eq!(no.asked().len(), before + 1, "{text}");
    }
    assert!(t.path("w1").exists());

    b.set_agent_trusted(ka, false)?;
    let before = no.asked().len();
    assert!(write(t.text("w2")).is_err());
    assert_eq!(no.asked().len(), before + 1);
    Ok(())
}

#[test]
fn owner_stop_interrupts_trusted_transfer() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    b.set_agent_trusted(a.id.key(), true)?;
    let len = 24 * 1024 * 1024;
    let src = t.file("src.bin", len, 5)?;
    let stop = |done: u64, total: u64| {
        if done * 4 > total && !b.agent.is_remote_killed(a.id.key()) {
            b.agent.stop_all();
        }
    };
    let e = a
        .transfer(pb, Request::Write(t.text("w"), len as u64), &src, stop)
        .unwrap_err();
    assert!(e.to_string().contains("остановлен"), "{e}");
    let e = cas_net::upload(&a, Path::new(&src), (pb, t.text("c")), stop).unwrap_err();
    assert!(e.to_string().contains("остановлен"), "{e}");
    assert!(!t.path("w").exists() && !t.path("c").exists());
    Ok(())
}

#[test]
fn switched_off_trust_interrupts_transfer() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let ka = a.id.key();
    b.set_agent_trusted(ka, true)?;
    let len = 24 * 1024 * 1024;
    let src = t.file("src.bin", len, 5)?;
    let off = |done: u64, total: u64| {
        if done * 4 > total && b.agent_trusted(ka) {
            b.set_agent_trusted(ka, false).unwrap();
        }
    };
    let e = a
        .transfer(pb, Request::Write(t.text("w"), len as u64), &src, off)
        .unwrap_err();
    assert!(e.to_string().contains("Разрешения изменены"), "{e}");
    assert!(!t.path("w").exists());
    Ok(())
}

/// Сборка файла из блоков прерывается так же, как обычный приём.
#[test]
fn assembly_stops_with_owner_and_with_sender() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let ka = a.id.key();
    b.set_agent_trusted(ka, true)?;
    let block = vec![7; CHUNK];
    let hash = crate::cas::name(&block);
    cas_net::put_chunk(&a, pb, &hash, &block)?;
    // Один и тот же блок много раз: гигабайты пишутся достаточно долго, чтобы успеть помешать.
    let m = Manifest {
        size: 512 * CHUNK as u64,
        chunks: vec![hash; 512],
    };
    let out = t.path("out");
    let files = || fs::read_dir(&out).unwrap().count();
    let revoke = || b.set_agent_trusted(ka, false).unwrap();
    let stop = || b.agent.stop_all();
    for (reason, act) in [
        ("Разрешения изменены", &revoke as &(dyn Fn() + Sync)),
        ("остановлен", &stop),
    ] {
        b.set_agent_trusted(ka, true)?;
        fs::create_dir_all(&out)?;
        let r = Request::CasAssemble(m.clone(), t.text("out/big"));
        let e = thread::scope(|scope| {
            let call = scope.spawn(|| a.call(pb, r, ""));
            wait(|| files() > 0);
            act();
            call.join().unwrap().unwrap_err().to_string()
        });
        assert!(e.contains(reason), "{e}");
        assert_eq!(files(), 0);
    }
    // Пропавший отправитель повторит запрос, поэтому начатая сборка не продолжается.
    b.agent.resume(ka);
    let mut c = a.id.connect(pb.addr, pb.key)?;
    c.put(&Request::CasAssemble(m, t.text("out/big")))?;
    wait(|| files() > 0);
    c.shutdown();
    wait(|| files() == 0);
    // запись в журнале появляется чуть позже, чем исчезает временный файл
    wait(|| log(&b).contains("Соединение закрыто инициатором"));
    Ok(())
}

#[test]
fn stopped_pair_asks_until_owner_trusts_it_again() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let ka = a.id.key();
    b.set_agent_trusted(ka, true)?;
    let small = t.file("small.bin", 3000, 1)?;
    let activity = |active| {
        let r = Request::AgentActivity {
            active,
            label: "агент".into(),
            ttl_sec: 60,
        };
        a.call(pb, r, "")
    };
    let actions = |n: &str| {
        [
            Request::Write(t.text(&format!("w{n}")), 3000),
            Request::MakeDir(t.text(&format!("d{n}"))),
            Request::AgentShell {
                shell: "cmd".into(),
                command: format!("echo 1 > {}", t.text(&format!("s{n}"))),
                cwd: None,
                timeout_sec: 20,
            },
            Request::AgentWriteFile {
                path: t.text(&format!("f{n}")),
                content: b"1".to_vec(),
                overwrite: false,
                backup_id: None,
            },
        ]
    };
    let done = |n: &str| ["w", "d", "s", "f"].map(|x| t.path(&format!("{x}{n}")).exists());
    activity(true)?;
    b.agent.stop_all();

    // Остановленный ПК не может отменить остановку сам, и владельца об этом не спрашивают.
    let no = Owner::new(&b, false);
    for active in [true, false, true] {
        activity(active)?;
        assert!(b.agent.is_remote_killed(ka) && !b.agent.is_active());
    }
    let rollback = Request::AgentRollback {
        backup_id: "no-such-copy".into(),
    };
    for r in actions("1").into_iter().chain([rollback]) {
        let e = a.call(pb, r, &small).unwrap_err().to_string();
        assert!(e.contains("остановлен"), "{e}");
    }
    assert_eq!((done("1"), no.asked().len()), ([false; 4], 0));

    // Первые секунды прошли: действия снова возможны, но каждое подтверждает владелец.
    wait(|| !b.agent.is_remote_killed(ka));
    activity(true)?;
    for r in actions("2") {
        let e = a.call(pb, r, &small).unwrap_err().to_string();
        assert!(e.contains("Отклонено"), "{e}");
    }
    assert_eq!((done("2"), no.asked().len()), ([false; 4], 4));
    drop(no);
    let yes = Owner::new(&b, true);
    for r in actions("3") {
        a.call(pb, r, &small)?;
    }
    assert_eq!((done("3"), yes.asked().len()), ([true; 4], 4));

    b.resume_trust(ka)?;
    for r in actions("4") {
        a.call(pb, r, &small)?;
    }
    assert_eq!((done("4"), yes.asked().len()), ([true; 4], 4));
    Ok(())
}

#[test]
fn owner_sees_the_whole_command_or_is_not_asked() -> Result<()> {
    let (_t, a, b, pb) = Bench::pair()?;
    let no = Owner::new(&b, false);
    let shell = |command: &str| {
        let r = Request::AgentShell {
            shell: "cmd".into(),
            command: command.into(),
            cwd: None,
            timeout_sec: 5,
        };
        a.call(pb, r, "").unwrap_err().to_string()
    };
    // Слово из каталога переводов внутри команды остаётся как есть.
    let command = format!("echo {}\necho Готово", "x".repeat(5000));
    assert!(shell(&command).contains("Отклонено"));
    let asked = no.asked();
    let (head, body) = asked[0].split_once('\n').unwrap();
    assert!(head.contains("символов: 5017, строк: 2"), "{head}");
    assert_eq!(body, command);
    assert!(log(&b).contains("символов: 5017"));

    let e = shell(&"y".repeat(crate::node::PROMPT));
    assert!(e.contains("не увидит запрос целиком"), "{e}");
    assert_eq!(no.asked().len(), 1);
    Ok(())
}

/// Перезапуск ради обновления ждёт любой начатой работы.
#[test]
fn work_in_progress_postpones_restart() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let _yes = Owner::new(&b, true);
    assert!(!a.occupied() && !b.occupied());
    let src = t.file("src.bin", 3 << 20, 1)?;
    let r = Request::Write(t.text("one"), 3 << 20);
    a.transfer(pb, r, &src, |n, all| assert!(n == all || b.occupied()))?;
    assert!(!b.occupied());
    // Между файлами разрешённого копирования запросов нет, но оно не закончено.
    let plan = CopyPlan {
        dst: t.text("job"),
        files: 1,
        folders: 1,
        bytes: None,
    };
    a.call(pb, Request::CopyBegin(plan), "")?;
    assert!(b.occupied());
    a.call(pb, Request::CopyEnd(t.text("job")), "")?;
    assert!(!b.occupied());
    // Работа кластера: здесь — замер каналов.
    let seen = thread::scope(|scope| -> Result<bool> {
        let work = scope.spawn(|| crate::cluster::measure(&a));
        let mut seen = false;
        while !work.is_finished() {
            seen |= a.occupied();
            thread::sleep(Duration::from_millis(1));
        }
        work.join().unwrap()?;
        Ok(seen)
    })?;
    assert!(seen && !a.occupied());
    Ok(())
}

#[test]
fn preparation_keeps_the_permission_alive() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let ka = a.id.key();
    let _yes = Owner::new(&b, true);
    let plan = CopyPlan {
        dst: t.text("job"),
        files: 1,
        folders: 1,
        bytes: None,
    };
    a.call(pb, Request::CopyBegin(plan), "")?;
    thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    let pings = || log(&b).matches("CasHave(0 блоков)").count();
    let out = crate::approval::keep_alive(&a, pb, Duration::from_millis(30), || {
        wait(|| pings() >= 3);
        7
    });
    assert_eq!(out, 7);
    assert!(b.approvals.idle(ka).unwrap() < start.elapsed());
    // Подготовка закончилась — напоминаний больше нет.
    let count = pings();
    thread::sleep(Duration::from_millis(150));
    assert_eq!(pings(), count);
    Ok(())
}

#[test]
fn caller_sees_whom_it_waits_for_and_why_it_failed() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let dir = |name: &str| Request::MakeDir(t.text(name));
    // Новый узел отвечает точно, у прежнего ожидание видно по задержке.
    for old in [false, true] {
        b.hooks.old.store(old, Ordering::Relaxed);
        thread::scope(|scope| -> Result<()> {
            let call = scope.spawn(|| a.call(pb, dir(&format!("d{old}")), ""));
            wait(|| a.waiting_text().is_some());
            let text = a.waiting_text().unwrap();
            assert!(
                text.contains("ПК-Б") && text.contains("Разрешить один раз"),
                "{text}"
            );
            let _yes = Owner::new(&b, true);
            call.join().unwrap()?;
            Ok(())
        })?;
        assert!(a.waiting_text().is_none());
    }
    assert!(log(&a).contains("Ждём владельца ПК ПК-Б"));
    assert!(!log(&b).contains("ApprovalPending"));

    // Запрос без вопроса владельцу ожиданием не считается.
    b.hooks.old.store(false, Ordering::Relaxed);
    b.hooks.impatient.store(true, Ordering::Relaxed);
    let e = a.call(pb, dir("late"), "").unwrap_err().to_string();
    assert!(
        e.contains(&b.name) && e.contains("не ответил") && e.contains("Разрешить один раз"),
        "{e}"
    );
    assert!(e.contains("Доверенная пара"));
    // «Доверенная пара» не поможет там, где она не действует.
    let e = a
        .call(pb, Request::Delete(t.text("dfalse")), "")
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("не ответил") && !e.contains("Доверенная пара"),
        "{e}"
    );
    // Прежний узел присылал внутреннюю ошибку канала.
    let raw = Refused("timed out waiting on channel".into()).into();
    let e = a.explain(pb, &dir("x"), raw).to_string();
    assert!(e.contains("ПК-Б") && e.contains("не ответил"), "{e}");
    Ok(())
}

#[test]
fn long_lists_reach_paired_nodes_only() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let hashes: Vec<String> = (0..2000).map(|i| format!("{i:064x}")).collect();
    assert!(serde_json::to_vec(&hashes)?.len() > 2 * 64 * 1024);
    let ask = || a.call(pb, Request::CasHave(hashes.clone()), "");
    assert!(matches!(ask()?, Reply::Missing(v) if v.len() == 2000));
    let m = Manifest {
        size: 2000 * CHUNK as u64,
        chunks: hashes.clone(),
    };
    let _yes = Owner::new(&b, true);
    let e = a
        .call(pb, Request::CasAssemble(m, t.text("big")), "")
        .unwrap_err();
    assert!(e.to_string().contains("Не хватает блоков: 2000"), "{e}");
    // Прежний узел такой запрос не прочтёт, поэтому списки и пачки режутся.
    b.hooks.old.store(true, Ordering::Relaxed);
    assert!(!ask().unwrap_err().is::<Refused>());
    assert_eq!(cas_net::have(&a, pb, &hashes)?.len(), 2000);
    b.hooks.old.store(false, Ordering::Relaxed);
    // Наблюдателю длинный запрос не положен.
    b.grants.lock().unwrap().get_mut(&a.id.key()).unwrap().0 = Access::Monitor;
    assert!(!ask().unwrap_err().is::<Refused>());
    let e = a.call(pb, Request::CasHave(vec![]), "").unwrap_err();
    assert!(e.is::<Refused>(), "{e}");
    Ok(())
}

#[test]
fn batches_fall_back_for_each_old_side() -> Result<()> {
    let t = Bench::new(&["A", "B", "C"])?;
    let [a, b, c] = &t.nodes[..] else {
        unreachable!()
    };
    let (_yes, _too) = (Owner::new(b, true), Owner::new(c, true));
    let (pb, pc) = (peer(b), peer(c));
    a.pair(pb, "B".into())?;
    a.pair(pc, "C".into())?;
    for (i, (old_b, old_c)) in [(false, false), (true, false), (false, true), (true, true)]
        .into_iter()
        .enumerate()
    {
        b.hooks.old.store(old_b, Ordering::Relaxed);
        c.hooks.old.store(old_c, Ordering::Relaxed);
        let src = t.file(&format!("src{i}"), CHUNK * 3 + 11, 20 + i as u8)?;
        let dst = t.text(&format!("dst{i}"));
        let (from, to) = (log(b).len(), log(c).len());
        let r = cas_net::copy(a, (pb, src.clone()), (pc, dst.clone()), u64::MAX, |_, _| {})?;
        assert_eq!((r.reused, r.direct, r.relayed), (0, 0, r.size));
        assert!(same(&src, &dst));
        let count = |n: &Node, at: usize, what: &str| log(n)[at..].matches(what).count();
        let single = |old| if old { 4 } else { 0 };
        assert_eq!(count(b, from, " CasGet("), single(old_b));
        assert_eq!(count(c, to, " CasPut("), single(old_c));
        // Папка целиком — тот же выбор на уровне копирования дерева.
        t.file(&format!("dir{i}/x"), CHUNK + 1, 40 + i as u8)?;
        t.file(&format!("dir{i}/y"), 77, 50 + i as u8)?;
        tree::transfer(
            a,
            (Some(pb), t.text(&format!("dir{i}"))),
            (Some(pc), t.text(&format!("out{i}"))),
            true,
            |_, _, _, _| {},
        )?;
        for name in ["x", "y"] {
            let (from, to) = (format!("dir{i}/{name}"), format!("out{i}/{name}"));
            assert!(same(&t.text(&from), &t.text(&to)));
        }
    }
    // Локальный файл старому узлу уходит прежним запросом Write.
    let src = t.file("local", CHUNK * 8 + 5, 70)?;
    let at = log(c).len();
    copy(a, &src, pc, &t.text("local2"), false)?;
    assert!(same(&src, &t.text("local2")) && !log(c)[at..].contains("Cas"));
    Ok(())
}

#[test]
fn damaged_source_block_is_replaced_not_delivered() -> Result<()> {
    let t = Bench::new(&["A", "B", "C"])?;
    let [a, b, c] = &t.nodes[..] else {
        unreachable!()
    };
    let (_yes, _too) = (Owner::new(b, true), Owner::new(c, true));
    let (pb, pc) = (peer(b), peer(c));
    a.pair(pb, "B".into())?;
    a.pair(pc, "C".into())?;
    let src = t.file("src", CHUNK * 2, 3)?;
    let Reply::Manifest(m) = a.call(pb, Request::CasPublish(src.clone()), "")? else {
        panic!()
    };
    let bad = |h: &str| fs::write(b.profile.join("cas").join(&h[..2]).join(h), b"broken");
    bad(&m.chunks[1])?;
    let to = |name: &str| (pc, t.text(name));
    cas_net::copy(a, (pb, src.clone()), to("relay"), u64::MAX, |_, _| {})?;
    assert!(same(&src, &t.text("relay")));
    // То же при прямом обмене.
    c.pair(pb, "B".into())?;
    fs::remove_dir_all(c.profile.join("cas"))?;
    bad(&m.chunks[0])?;
    let r = cas_net::copy(a, (pb, src.clone()), to("direct"), u64::MAX, |_, _| {})?;
    assert!(same(&src, &t.text("direct")));
    assert_eq!(r.reused + (r.direct + r.relayed) as usize / CHUNK, 2);
    Ok(())
}

/// Посредник, который один раз рвёт соединение, пропустив через него `cut` байт.
fn flaky(to: Addr, cut: usize) -> Result<(Addr, Arc<AtomicUsize>)> {
    proxy(to, move |sent| sent > cut, |_| false)
}
/// Посредник, который один раз теряет ответ узла, как только на диске появился `saved`.
fn lossy(to: Addr, saved: PathBuf) -> Result<(Addr, Arc<AtomicUsize>)> {
    proxy(to, |_| false, move |_| saved.exists())
}
/// `up` и `down` по числу байт к узлу и от него решают, не пора ли оборвать связь.
fn proxy(
    to: Addr,
    up: impl Fn(usize) -> bool + Send + Sync + 'static,
    down: impl Fn(usize) -> bool + Send + Sync + 'static,
) -> Result<(Addr, Arc<AtomicUsize>)> {
    let (up, down) = (Arc::new(up), Arc::new(down));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let SocketAddr::V4(addr) = listener.local_addr()? else {
        unreachable!()
    };
    let cuts = Arc::new(AtomicUsize::new(0));
    let seen = cuts.clone();
    thread::spawn(move || {
        while let Ok((client, _)) = listener.accept() {
            let Ok(server) = TcpStream::connect(to) else {
                break;
            };
            let (mut c, mut s) = (client.try_clone().unwrap(), server.try_clone().unwrap());
            let (cuts, down) = (seen.clone(), down.clone());
            thread::spawn(move || {
                let mut buf = vec![0; 1 << 16];
                let mut total = 0;
                while let Ok(n) = s.read(&mut buf)
                    && n > 0
                {
                    total += n;
                    if down(total) && cuts.fetch_max(1, Ordering::SeqCst) == 0 {
                        // Последнее сообщение приходит не целиком.
                        let _ = c.write_all(&buf[..n.saturating_sub(10)]);
                        let _ = c.shutdown(Shutdown::Both);
                        break;
                    }
                    if c.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = c.shutdown(Shutdown::Write);
            });
            let (cuts, up) = (seen.clone(), up.clone());
            thread::spawn(move || {
                let (mut client, mut server) = (client, server);
                let mut buf = vec![0; 1 << 16];
                let mut total = 0;
                while let Ok(n) = client.read(&mut buf)
                    && n > 0
                {
                    total += n;
                    if up(total) && cuts.fetch_max(1, Ordering::SeqCst) == 0 {
                        let _ = client.shutdown(Shutdown::Both);
                        break;
                    }
                    if server.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = server.shutdown(Shutdown::Write);
            });
        }
    });
    Ok((addr, cuts))
}

#[test]
fn local_upload_resumes_after_break_and_skips_known_blocks() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let _yes = Owner::new(&b, true);
    let src = t.file("src.bin", CHUNK * 8 + 100, 1)?;
    let (addr, cuts) = flaky(pb.addr, CHUNK * 5)?;
    let through = Peer { addr, ..pb };
    let sent = AtomicUsize::new(0);
    let r = cas_net::upload(&a, Path::new(&src), (through, t.text("one")), |n, total| {
        assert!(n <= total);
        sent.fetch_add(1, Ordering::Relaxed);
    })?;
    assert_eq!(cuts.load(Ordering::SeqCst), 1);
    assert!(same(&src, &t.text("one")));
    // Второй раз ушёл только остаток.
    assert!(r.reused >= 3 && r.relayed < r.size, "{r:?}");
    assert_eq!(r.reused as u64 * CHUNK as u64 + r.relayed, r.size, "{r:?}");
    assert!(log(&a).contains("повтор 1"));
    assert!(sent.load(Ordering::Relaxed) > 0);

    // Повтор того же файла по сети не идёт, изменённый хвост — один блок.
    let at = log(&b).len();
    copy(&a, &src, pb, &t.text("two"), false)?;
    let journal = log(&b)[at..].to_owned();
    assert!(journal.contains("CasAssemble") && !journal.contains("CasPut"));
    assert!(same(&src, &t.text("two")));
    let copy = |name: &str| cas_net::upload(&a, Path::new(&src), (pb, t.text(name)), |_, _| {});
    fs::OpenOptions::new()
        .append(true)
        .open(&src)?
        .write_all(b"!")?;
    let r = copy("three")?;
    assert_eq!((r.reused, r.relayed), (8, 101));
    assert!(same(&src, &t.text("three")));
    // Хранилище отправителя не растёт: блоки читаются прямо из файла.
    assert_eq!(
        Store::open(&a.profile)?
            .missing(&[crate::cas::name(&fs::read(&src)?[..CHUNK])])?
            .len(),
        1
    );
    // Одинаковые блоки внутри файла передаются один раз.
    fs::write(&src, vec![7; CHUNK * 3])?;
    let r = copy("zeros")?;
    assert_eq!((r.reused, r.relayed), (2, CHUNK as u64));
    assert!(same(&src, &t.text("zeros")));
    Ok(())
}

#[test]
fn break_inside_folder_repeats_one_file() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let owner = Owner::new(&b, true);
    for (name, len) in [("d/1", 70_000), ("d/2", 3 << 20), ("d/3", 80_000)] {
        t.file(name, len, 4)?;
    }
    let (addr, cuts) = flaky(pb.addr, 1 << 20)?;
    let through = Peer { addr, ..pb };
    copy(&a, &t.text("d"), through, &t.text("out"), true)?;
    assert_eq!(cuts.load(Ordering::SeqCst), 1);
    for name in ["1", "2", "3"] {
        assert!(same(
            &t.text(&format!("d/{name}")),
            &t.text(&format!("out/{name}"))
        ));
    }
    assert_eq!(owner.asked().len(), 1);
    assert_eq!(log(&a).matches("повтор 1").count(), 1);
    // Отказ повторять незачем.
    let at = log(&a).len();
    assert!(copy(&a, &t.text("d/1"), pb, &t.text("out/1"), false).is_err());
    assert!(!log(&a)[at..].contains("повтор"));
    Ok(())
}

/// Файл сохранён, а ответ об этом потерян: повтор не считает это ошибкой.
#[test]
fn lost_reply_does_not_stop_the_copy() -> Result<()> {
    let t = Bench::new(&["A", "B", "C"])?;
    let [a, b, c] = &t.nodes[..] else {
        unreachable!()
    };
    let (owner, _too) = (Owner::new(b, true), Owner::new(c, true));
    let (pb, pc) = (peer(b), peer(c));
    a.pair(pb, "B".into())?;
    a.pair(pc, "C".into())?;
    for (name, len) in [("d/1", 70_000), ("d/2", CHUNK * 8 + 5), ("d/3", 500)] {
        t.file(name, len, 4)?;
    }
    let lossy_to = |p: Peer, saved: &str| -> Result<(Peer, Arc<AtomicUsize>)> {
        let (addr, cuts) = lossy(p.addr, t.path(saved))?;
        Ok((Peer { addr, ..p }, cuts))
    };
    // Обычная передача и сборка из блоков внутри папки.
    for (n, name) in ["1", "2"].into_iter().enumerate() {
        let out = format!("out{n}");
        let (through, cuts) = lossy_to(pb, &format!("{out}/{name}"))?;
        let at = log(a).len();
        copy(a, &t.text("d"), through, &t.text(&out), true)?;
        assert_eq!(cuts.load(Ordering::SeqCst), 1);
        assert!(log(a)[at..].contains("повтор 1"));
        for x in ["1", "2", "3"] {
            assert!(same(
                &t.text(&format!("d/{x}")),
                &t.text(&format!("{out}/{x}"))
            ));
        }
    }
    // Одиночный файл: второй раз владельца не спрашивают.
    let before = owner.asked().len();
    let (through, cuts) = lossy_to(pb, "single")?;
    copy(a, &t.text("d/1"), through, &t.text("single"), false)?;
    assert_eq!(cuts.load(Ordering::SeqCst), 1);
    assert_eq!(owner.asked().len(), before + 1);
    // Между двумя другими ПК.
    let (through, cuts) = lossy_to(pc, "relay")?;
    let to = (through, t.text("relay"));
    cas_net::copy(a, (pb, t.text("d/2")), to, u64::MAX, |_, _| {})?;
    assert_eq!(cuts.load(Ordering::SeqCst), 1);
    assert!(same(&t.text("d/2"), &t.text("relay")));

    // Чужой файл того же размера за доставленный не принимается.
    let size = 70_000;
    t.file("other", size, 9)?;
    let deliver = |name: &str| {
        let chunks = || cas_net::chunks_of(&t.path("d/1"));
        let to = (pb, &*t.text(name));
        cas_net::deliver(a, 1, to, size as u64, &chunks, || {
            Err(Refused("Файл уже существует".into()).into())
        })
    };
    deliver("single")?;
    let e = deliver("other").unwrap_err();
    assert!(e.to_string().contains("уже существует"), "{e}");
    assert!(deliver("absent").is_err());
    Ok(())
}

/// Скачанный файл уже на месте, потерян только последний ответ источника.
#[test]
fn download_survives_lost_last_reply() -> Result<()> {
    let (t, a, b, pb) = Bench::pair()?;
    let src = t.file("src.bin", 200_000, 3)?;
    let all = Arc::new(AtomicUsize::new(0));
    let seen = all.clone();
    let count = move |total| {
        seen.fetch_max(total, Ordering::SeqCst);
        false
    };
    let read = |addr: Addr, name: &str| {
        let r = Request::Read(src.clone());
        a.transfer(Peer { addr, ..pb }, r, &t.text(name), |_, _| {})
    };
    let (addr, _) = proxy(pb.addr, |_| false, count)?;
    read(addr, "one")?;
    let whole = all.load(Ordering::SeqCst);
    assert!(whole > 200_000);
    let (addr, cuts) = proxy(pb.addr, |_| false, move |total| total >= whole)?;
    read(addr, "two")?;
    assert_eq!(cuts.load(Ordering::SeqCst), 1);
    assert!(same(&src, &t.text("two")));
    // Обрыв раньше конца по-прежнему ошибка и файла не оставляет.
    let (addr, _) = proxy(pb.addr, |_| false, |total| total > 100_000)?;
    assert!(read(addr, "three").is_err() && !t.path("three").exists());
    drop(b);
    Ok(())
}

#[test]
fn journal_survives_strangers_and_long_requests() -> Result<()> {
    let t = Bench::new(&["A", "B"])?;
    let (a, b) = (&t.nodes[0], &t.nodes[1]);
    let pb = peer(b);
    let at = log(b).len();
    for i in 0..10 {
        let path = format!("stranger{i}{}", "x".repeat(50_000));
        let e = a.call(pb, Request::Read(path), "").unwrap_err();
        assert!(e.to_string().contains("сопряжение"), "{e}");
    }
    let text = log(b)[at..].to_owned();
    assert_eq!(text.matches("Read · без сопряжения").count(), 1, "{text}");
    assert!(text.len() < 1000 && !text.contains("stranger"), "{text}");
    // Просьба о подключении видна всегда.
    let _yes = Owner::new(b, true);
    a.pair(pb, "B".into())?;
    assert!(log(b)[at..].contains("EasyPair("));
    // Запрос сопряжённого ПК записан, но не целиком.
    let at = log(b).len();
    let e = a.call(pb, Request::List("y".repeat(1 << 20)), "");
    assert!(e.is_err());
    let text = log(b)[at..].to_owned();
    assert!(text.len() < 4000, "{}", text.len());
    assert!(text.contains("List(\"yyy") && text.contains("(всего 1048"));
    let shown = b.events.lock().unwrap();
    assert!(shown.iter().all(|line| line.len() < 1200));
    Ok(())
}

#[test]
fn journal_keeps_actions_not_polling() -> Result<()> {
    let (_t, a, b, pb) = Bench::pair()?;
    for _ in 0..3 {
        let _ = a.call(pb, Request::Monitor, "");
        let _ = a.call(pb, Request::LinkState, "");
    }
    a.call(pb, Request::List(String::new()), "")?;
    for n in [&a, &b] {
        let text = log(n);
        assert!(
            !text.contains("LinkState") && !text.contains("Monitor"),
            "{text}"
        );
        assert!(text.contains("List"));
    }
    Ok(())
}

#[test]
fn block_store_limit_depends_on_room() {
    const G: u64 = 1024 * 1024 * 1024;
    let limit = |store, dst, coming| crate::approval::cas_limit(store, dst, coming, 4 * G);
    let (c, d) = (Path::new("c"), Path::new("d"));
    // Мало кому нужно больше половины квоты: остальное — место под другие копирования.
    assert_eq!(limit((100 * G, c), (100 * G, c), G), 2 * G);
    // Один диск вмещает и файл, и его блоки.
    assert_eq!(limit((4 * G, c), (4 * G, c), G), G);
    assert_eq!(limit((3 * G, c), (3 * G, c), G), 0);
    assert_eq!(limit((3 * G, c), (100 * G, d), G), G);
    assert!(OLD_LIMIT > 3 * G);
}
