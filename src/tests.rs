use crate::{actions::*, jobs, node::*, wire::*};
use anyhow::{Result, bail};
use std::{fs, net::Ipv4Addr, sync::Arc, thread, time::Duration};

fn approve(
    a: &Arc<Node>,
    b: &Arc<Node>,
    p: Peer,
    r: Request,
    file: &str,
    allow: Option<Access>,
) -> Result<Reply> {
    thread::scope(|s| {
        let h = s.spawn(|| a.call(p, r, file));
        for _ in 0..500 {
            if let Some(q) = b.prompts.lock().unwrap().pop_front() {
                assert_eq!(q.key, a.id.key());
                q.answer.send(allow).unwrap();
                break;
            }
            if h.is_finished() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        h.join().unwrap()
    })
}
#[test]
#[ignore = "helper process only"]
fn sleeper() {
    thread::sleep(Duration::from_secs(40));
}

#[test]
fn loopback() -> Result<()> {
    fs::create_dir_all(std::env::current_dir()?.join("target"))?;
    let root = tempfile::Builder::new()
        .prefix("onepc-")
        .tempdir_in(std::env::current_dir()?.join("target"))?;
    let dir = root.path();
    let start = |name: &str| Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &dir.join(name));
    let (a, b, c) = (start("A")?, start("B")?, start("C")?);
    let peer = |n: &Node| Peer {
        addr: n.id.addr,
        key: n.id.key(),
    };
    let (pb, pc) = (peer(&b), peer(&c));
    println!("A {} B {} C {}", a.id.addr, pb.addr, pc.addr);
    let mut legacy = a.id.connect(pb.addr, pb.key)?;
    legacy.put(&Request::Pair)?;
    assert!(matches!(legacy.get::<Reply>(4096)?,Reply::Error(e) if e.contains("версия")));
    let mut legacy = a.id.connect(pb.addr, pb.key)?;
    legacy.put(&serde_json::json!({"Pair":null}))?;
    assert!(matches!(legacy.get::<Reply>(4096)?,Reply::Error(e) if e.contains("версия")));
    let mut legacy = a.id.connect(pb.addr, pb.key)?;
    legacy.put(&Request::PlusPair)?;
    assert!(matches!(legacy.get::<Reply>(4096)?,Reply::Error(e) if e.contains("обеих машинах")));
    let mut legacy = a.id.connect(pb.addr, pb.key)?;
    legacy.put(&serde_json::json!({"EasyPair":["v4",45000]}))?;
    assert!(matches!(legacy.get::<Reply>(4096)?,Reply::Error(e) if e.contains("v5")));
    assert!(b.prompts.lock().unwrap().is_empty());
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let std::net::SocketAddr::V4(addr) = listener.local_addr()? else {
        unreachable!()
    };
    let old = Identity::new(addr, 8)?;
    let endpoint = Peer {
        addr,
        key: old.key(),
    };
    let server = thread::spawn(move || -> Result<()> {
        let mut channel = old.handshake(listener.accept()?.0, None)?;
        assert!(matches!(
            channel.get::<Request>(4096)?,
            Request::EasyPair(..)
        ));
        channel.put(&Reply::Ok("Full".into()))
    });
    assert!(
        a.call(endpoint, Request::Pair, "")
            .unwrap_err()
            .to_string()
            .contains("версия")
    );
    server.join().unwrap()?;
    assert_eq!(decode(&code(&pb.key))?, pb.key);
    assert!(decode("bad").is_err());
    assert!(checked(&format!("{}\\NUL.txt", dir.display())).is_err());
    assert_eq!(a.id.discover(pb.key, pb.addr.port())?, pb.addr);
    assert!(!a.id.allows(Ipv4Addr::new(10, 0, 0, 1)));
    assert!(
        a.call(
            Peer {
                addr: pb.addr,
                key: pc.key
            },
            Request::Pair,
            ""
        )
        .is_err()
    );
    assert!(a.call(pb, Request::Monitor, "").is_err());
    assert!(approve(&a, &b, pb, Request::Pair, "", None).is_err());
    approve(&a, &b, pb, Request::Pair, "", Some(Access::Monitor))?;
    assert!(a.call(pb, Request::Processes, "").is_err());
    assert!(a.call(pb, Request::Programs, "").is_err());
    assert!(a.call(pb, Request::Windows, "").is_err());
    assert!(a.call(pb, Request::VideoTools, "").is_err());
    assert!(a.call(pb, Request::Monitors, "").is_err());
    b.revoke(a.id.key());
    for n in [&b, &c] {
        approve(&a, n, peer(n), Request::Pair, "", Some(Access::Full))?;
    }
    assert!(a.call(pb, Request::Monitors, "").is_err());
    let fake = crate::video::desktop::Monitor {
        name: "invalid".into(),
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };
    let stream = Request::Stream(
        crate::video::Target::Desktop(fake),
        crate::capture::Options {
            full: true,
            ..Default::default()
        },
        true,
    );
    assert!(a.call(pb, stream, "").is_err());
    assert!(b.prompts.lock().unwrap().is_empty());
    let denied = approve(&a, &b, pb, Request::Windows, "", None).unwrap_err();
    assert!(denied.to_string().contains("Отклонено"));
    let invalid = Request::Control(
        crate::capture::Window {
            handle: 0,
            pid: 0,
            title: "test".into(),
        },
        Default::default(),
    );
    assert!(a.call(pb, invalid.clone(), "").is_err());
    assert!(b.prompts.lock().unwrap().is_empty());
    let path = |f: &str| dir.join(f).display().to_string().replace('/', "\\");
    let src = path("A/исходник.bin");
    let dst = path("B/test.bin");
    let copy = path("A/copy.bin");
    let bytes = vec![87; BLOCK * 4 + 27];
    fs::write(&src, &bytes)?;
    let write = Request::Write(dst.clone(), bytes.len() as u64);
    approve(&a, &b, pb, write.clone(), &src, Some(Access::Full))?;
    assert!(approve(&a, &b, pb, write, &src, Some(Access::Full)).is_err());
    a.call(pb, Request::Read(dst.clone()), &copy)?;
    assert_eq!(fs::read(copy)?, bytes);
    let Reply::Entries(rows) = a.call(pb, Request::List(path("B")), "")? else {
        bail!("list")
    };
    assert!(rows.iter().any(|(p, _)| p.ends_with("test.bin")));
    assert!(checked(r"C:\..\bad").is_err() && checked(r"\\server\share").is_err());
    fs::create_dir_all(path("A/input/sub"))?;
    fs::write(path("A/input/sub/test.bin"), &bytes)?;
    thread::scope(|scope| -> Result<()> {
        let handle =
            scope.spawn(|| crate::tree::copy(&a, pb, path("A/input"), path("B/output"), true));
        while !handle.is_finished() {
            if let Some(q) = b.prompts.lock().unwrap().pop_front() {
                q.answer.send(Some(Access::Full)).unwrap();
            }
            thread::sleep(Duration::from_millis(5));
        }
        handle.join().unwrap()?;
        Ok(())
    })?;
    crate::tree::copy(&a, pb, path("A/result"), path("B/output"), false)?;
    assert_eq!(fs::read(path("A/result/sub/test.bin"))?, bytes);
    let progress = std::sync::Mutex::new(vec![]);
    thread::scope(|scope| -> Result<()> {
        let h = scope.spawn(|| {
            crate::tree::transfer(
                &a,
                (Some(pb), path("B/output")),
                (Some(pc), path("C/relay")),
                true,
                |_, _, n, size| progress.lock().unwrap().push((n, size)),
            )
        });
        while !h.is_finished() {
            if let Some(q) = c.prompts.lock().unwrap().pop_front() {
                q.answer.send(Some(Access::Full)).unwrap();
            }
            thread::sleep(Duration::from_millis(5));
        }
        h.join().unwrap()?;
        Ok(())
    })?;
    assert!(
        progress
            .lock()
            .unwrap()
            .iter()
            .any(|&(n, size)| n > 0 && n < size)
    );
    assert_eq!(fs::read(path("C/relay/sub/test.bin"))?, bytes);
    let empty = path("B/empty");
    fs::write(&empty, [])?;
    a.call(pb, Request::Read(empty), &path("A/empty"))?;
    assert_eq!(fs::metadata(path("A/empty"))?.len(), 0);
    let delete = Request::Delete(dst.clone());
    assert!(approve(&a, &b, pb, delete.clone(), "", None).is_err());
    assert!(Path::new(&dst).exists());
    approve(&a, &b, pb, delete, "", Some(Access::Full))?;
    assert!(!Path::new(&dst).exists());
    let helper = std::env::current_exe()?
        .display()
        .to_string()
        .replace('/', "\\");
    let console = Request::Console(helper.clone(), vec!["--list".into()]);
    assert!(approve(&a, &b, pb, console.clone(), "", None).is_err());
    let Reply::Output(output) = approve(&a, &b, pb, console, "", Some(Access::Full))? else {
        bail!("console")
    };
    assert!(
        output.contains("Код завершения 0") && output.contains("tests::loopback"),
        "{output}"
    );
    let bad_args = Request::Console(helper.clone(), vec!["--onepc-invalid-flag".into()]);
    let Reply::Output(error) = approve(&a, &b, pb, bad_args, "", Some(Access::Full))? else {
        bail!("stderr")
    };
    assert!(
        !error.contains("Код завершения 0") && error.contains("onepc-invalid-flag"),
        "{error}"
    );
    *b.tool.lock().unwrap() = Some((helper, vec!["--list".into()]));
    let Reply::Ok(status) = approve(
        &a,
        &b,
        pb,
        Request::Compute(Job::External, bytes.len() as u64),
        &src,
        Some(Access::Full),
    )?
    else {
        bail!("tool")
    };
    assert!(status.ends_with('0'), "{status}");
    let run = Request::Run(
        std::env::current_exe()?
            .display()
            .to_string()
            .replace('/', "\\"),
        vec![
            "--ignored".into(),
            "--exact".into(),
            "tests::sleeper".into(),
        ],
    );
    let Reply::Ok(pid) = approve(&a, &b, pb, run, "", Some(Access::Full))? else {
        bail!("run")
    };
    let id: u32 = pid.strip_prefix("PID ").unwrap().parse()?;
    thread::sleep(Duration::from_millis(250));
    let Reply::Processes(rows) = a.call(pb, Request::Processes, "")? else {
        bail!("processes")
    };
    let proc = rows.into_iter().find(|r| r.0 == id).unwrap();
    approve(&a, &b, pb, Request::Stop(proc), "", Some(Access::Full))?;
    thread::sleep(Duration::from_millis(250));
    assert!(!crate::metrics::processes()?.iter().any(|r| r.0 == id));
    for _ in 0..50 {
        if !b.stats.lock().unwrap().cores.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    thread::sleep(Duration::from_millis(1800));
    let Reply::Stats(s) = a.call(pb, Request::Monitor, "")? else {
        bail!("stats")
    };
    println!(
        "CPU {} RAM {} GPU {:?} disks {} nets {}",
        s.cores.len(),
        s.ram.1,
        s.gpu,
        s.disks.len(),
        s.net.len()
    );
    assert!(s.ram.1 > 0 && !s.cores.is_empty());
    let mut files = vec![];
    for i in 0..if cfg!(debug_assertions) { 4 } else { 120 } {
        let name = path(&format!("A/{i}.bin"));
        fs::write(&name, vec![i; 65536])?;
        files.push(name);
    }
    let mut app = crate::App::new();
    let ctx = eframe::egui::Context::default();
    let _ = ctx.run(Default::default(), |ctx| app.render(ctx));
    app.node = Some(a.clone());
    app.local.push_back(s.clone());
    app.remotes.push(crate::Remote {
        peer: pb,
        history: [s].into(),
        online: true,
        polling: false,
        worker: true,
        access: "Full".into(),
    });
    for tab in 0..6 {
        app.tab = tab;
        let output = ctx.run(Default::default(), |ctx| app.render(ctx));
        assert!(!output.shapes.is_empty());
    }
    crate::desktop::tests::render_all(&mut app, &ctx)?;
    let report = jobs::batch(a.clone(), vec![pb, pc], Job::Stress, files, true)?;
    println!("{}", report.lines().take(4).collect::<Vec<_>>().join("\n"));
    b.revoke(a.id.key());
    assert!(a.call(pb, Request::Monitor, "").is_err());
    assert!(a.call(pb, Request::Programs, "").is_err());
    assert!(a.call(pb, Request::Console(src, vec![]), "").is_err());
    assert!(
        a.call(pb, invalid, "")
            .unwrap_err()
            .to_string()
            .contains("сопряжение")
    );
    assert!(a.call(pc, Request::Monitor, "").is_ok());
    assert!(fs::read_to_string(path("B/audit.log"))?.contains("Отзыв"));
    Ok(())
}
use std::path::Path;

#[test]
fn easy_list_and_trust() -> Result<()> {
    fs::create_dir_all("target")?;
    let root = tempfile::tempdir_in("target")?;
    let start = |profile: &str| {
        Node::start(
            Addr::new(Ipv4Addr::LOCALHOST, 0),
            &root.path().join(profile),
        )
    };
    let (a, b, c) = (start("A")?, start("B")?, start("C")?);
    println!("Easy A {} B {} C {}", a.id.addr, b.id.addr, c.id.addr);
    let peer = |node: &Node| Peer {
        key: node.id.key(),
        addr: node.id.addr,
    };
    let pb = peer(&b);
    a.manual(pb.addr)?;
    a.search(Ipv4Addr::LOCALHOST, 32, pb.addr.port())?;
    a.search(Ipv4Addr::LOCALHOST, 32, c.id.addr.port())?;
    let list = a.devices();
    assert_eq!(list.len(), 2);
    assert!(list.iter().any(|d| d.peer == pb && d.name == b.name));
    assert!(a.known().1.is_empty() && b.known().0.is_empty());
    let attempt = |sender: &Arc<Node>, answer: Option<Access>, changed: bool| -> Result<String> {
        thread::scope(|scope| {
            let h = scope.spawn(|| sender.pair(pb, b.name.clone()));
            for _ in 0..500 {
                let prompt = b.prompts.lock().unwrap().pop_front();
                if let Some(q) = prompt {
                    assert!(q.pairing && q.request.contains(&sender.name));
                    assert_eq!(q.request.contains("изменился"), changed);
                    assert!(sender.call(pb, Request::Monitor, "").is_err());
                    q.answer.send(answer).unwrap();
                    return h.join().unwrap();
                }
                if h.is_finished() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            bail!("no pairing prompt")
        })
    };
    assert!(attempt(&a, None, false).is_err());
    assert!(a.known().1.is_empty() && b.known().0.is_empty());
    assert_eq!(attempt(&a, Some(Access::Monitor), false)?, "Monitor");
    assert!(a.changed(
        Peer {
            key: c.id.key(),
            ..pb
        },
        &b.name
    ));
    assert!(attempt(&c, None, true).is_err());
    assert!(c.call(pb, Request::Monitor, "").is_err());
    assert!(matches!(a.call(pb, Request::Monitor, "")?, Reply::Stats(_)));
    let saved = crate::store::Settings::open(&a.profile)?;
    assert_eq!(saved.outgoing[0].peer, pb);
    b.forget(a.id.key())?;
    assert!(a.call(pb, Request::Monitor, "").is_err());
    assert!(
        crate::store::Settings::open(&b.profile)?
            .incoming
            .is_empty()
    );
    a.forget(pb.key)?;
    assert!(
        crate::store::Settings::open(&a.profile)?
            .outgoing
            .is_empty()
    );
    for d in a.seen.lock().unwrap().iter_mut() {
        d.last -= Duration::from_secs(15);
    }
    assert!(a.devices().is_empty());
    assert!(!same_subnet(
        "192.168.1.1".parse()?,
        24,
        "192.168.2.3".parse()?
    ));
    assert!(!same_subnet(
        "172.31.1.1".parse()?,
        8,
        "172.32.0.2".parse()?
    ));
    Ok(())
}
