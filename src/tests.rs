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
    b.revoke(a.id.key());
    for n in [&b, &c] {
        approve(&a, n, peer(n), Request::Pair, "", Some(Access::Full))?;
    }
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
    let report = jobs::batch(a.clone(), vec![pb, pc], Job::Stress, files, true)?;
    println!("{}", report.lines().take(4).collect::<Vec<_>>().join("\n"));
    b.revoke(a.id.key());
    assert!(a.call(pb, Request::Monitor, "").is_err());
    assert!(a.call(pc, Request::Monitor, "").is_ok());
    assert!(fs::read_to_string(path("B/audit.log"))?.contains("Отзыв"));
    Ok(())
}
use std::path::Path;
