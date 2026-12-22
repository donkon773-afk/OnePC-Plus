//! Хеш-задания и внешняя команда по списку файлов. Файлы раздаёт общая очередь (lan.rs):
//! каждый ПК берёт следующий, когда освободился, этот ПК работает наравне с остальными.
use crate::{
    actions::*,
    agent::http::CancelToken,
    lan::{Piece, Queue, Sample, Take, Worker, priors},
    node::*,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

struct State {
    queue: Queue,
    hashes: Vec<String>,
    notes: Vec<String>,
}

pub fn batch(
    node: Arc<Node>,
    peers: Vec<Peer>,
    job: Job,
    files: Vec<String>,
    baseline: bool,
) -> Result<String> {
    ensure!(
        !files.is_empty() && !peers.is_empty(),
        "Нужны файлы и исполнители"
    );
    ensure!(
        !baseline || job != Job::External,
        "Для внешних команд сравнение отключено"
    );
    let mut sizes = vec![];
    for path in &files {
        let p = checked(path)?;
        ensure!(p.is_file(), "Не файл: {path}");
        sizes.push(p.metadata()?.len());
    }
    let start = Instant::now();
    let mut reference = vec![];
    if baseline {
        for f in &files {
            reference.push(local(job, Path::new(f))?);
        }
    }
    let serial = start.elapsed().as_secs_f64();

    let mut report = String::new();
    // Внешняя команда назначается владельцем каждого исполнителя, на этом ПК её нет.
    let mut crew: Vec<(Option<Peer>, crate::metrics::Stats)> = vec![];
    if job != Job::External {
        crew.push((None, node.stats.lock().unwrap().clone()));
    }
    for &p in &peers {
        let Reply::Stats(s) = node.call(p, Request::Monitor, "")? else {
            bail!("Нет метрик")
        };
        crew.push((Some(p), s));
    }
    let name = |p: Option<Peer>| {
        p.map_or(crate::i18n::tr("Этот ПК").to_owned(), |p| {
            p.addr.to_string()
        })
    };
    crew.retain(|(p, s)| {
        if !s.profile.available() {
            report.push_str(&crate::i18n::trs(format!(
                "{} пропущен · батарея без сети или полноэкранная игра\n",
                name(*p)
            )));
        }
        s.profile.available()
    });
    ensure!(
        !crew.is_empty(),
        "Нет доступных исполнителей (батарея без сети или полноэкранная игра)"
    );
    let relative = priors(&crew.iter().map(|c| Some(c.1.clone())).collect::<Vec<_>>());
    let workers = crew
        .iter()
        .zip(relative)
        .enumerate()
        .map(|(pc, ((peer, s), prior))| Worker {
            name: name(*peer),
            pc,
            local: peer.is_none(),
            link: peer.and_then(|p| node.cluster.link(&p.key)),
            prior,
            // SHA-256 меряется при старте узла, поэтому время расчёта известно заранее и
            // файлы не уходят туда, где передача дольше самого хеша.
            rate: (job == Job::Sha256 && s.profile.speed.measured_at > 0)
                .then_some(f64::from(s.profile.speed.hash_mbps) * 1048576.),
        })
        .collect();
    // 100 000 раундов по 64 байта весят больше, чем чтение небольшого файла.
    let extra = if job == Job::Stress { 6_400_000. } else { 1. };
    let pieces = sizes
        .iter()
        .map(|&size| Piece {
            work: size as f64 + extra,
            input: size,
            output: Some(0),
        })
        .collect();
    let queue = Queue::new(pieces, workers).duplicate(job != Job::External);
    let state = Mutex::new(State {
        queue,
        hashes: vec![String::new(); files.len()],
        notes: vec![],
    });
    let start = Instant::now();
    // Когда всё готово, опоздавшие повторы обрываются, а не дослушиваются до тайм-аута.
    let over = CancelToken::new();
    thread::scope(|scope| {
        for (w, (peer, _)) in crew.iter().enumerate() {
            let (node, files, sizes, state, over) = (&node, &files, &sizes, &state, &over);
            scope.spawn(move || {
                loop {
                    let take = state
                        .lock()
                        .unwrap()
                        .queue
                        .take(w, start.elapsed().as_secs_f64());
                    let (i, attempt) = match take {
                        Take::Piece { index, attempt, .. } => (index, attempt),
                        Take::Wait => {
                            thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                        Take::Stop => break,
                    };
                    let mut sample = Sample::default();
                    let result = match peer {
                        None => {
                            let t = Instant::now();
                            let r = local(job, Path::new(&files[i]));
                            sample.work_secs = t.elapsed().as_secs_f64();
                            r
                        }
                        Some(p) => remote(node, *p, job, &files[i], sizes[i], &mut sample, over),
                    };
                    let mut g = state.lock().unwrap();
                    match result {
                        Ok(hash) => {
                            let now = start.elapsed().as_secs_f64();
                            if g.queue.complete(i, attempt, w, sample, now) {
                                g.hashes[i] = hash;
                            }
                            if g.queue.finished() {
                                over.cancel();
                            }
                        }
                        Err(_) if over.is_stopped() => break,
                        Err(e) => {
                            let who = g.queue.worker(w).name.clone();
                            g.queue.lost(w, &format!("{e:#}"));
                            g.notes
                                .push(crate::i18n::trs(format!("{who} отключён · {e:#}\n")));
                            break;
                        }
                    }
                }
            });
        }
    });
    let parallel = start.elapsed().as_secs_f64();
    let State {
        queue,
        hashes,
        notes,
    } = state.into_inner().unwrap();
    notes.iter().for_each(|n| report.push_str(n));
    ensure!(
        queue.finished(),
        "{}Не осталось исполнителей",
        notes.concat()
    );
    for w in 0..queue.len_workers() {
        let who = &queue.worker(w).name;
        let n = queue.tally(w).done;
        report.push_str(&if n == 0 && queue.gone(w).is_none() {
            crate::i18n::trs(format!(
                "{who} · 0 файлов: с ним задание закончилось бы позже\n"
            ))
        } else {
            crate::i18n::trs(format!("{who} · {n} файлов\n"))
        });
    }
    report.push_str(&crate::i18n::trs(format!("По сети {parallel:.4} с\n")));
    if baseline {
        ensure!(hashes == reference, "Результаты различаются");
        report.push_str(&crate::i18n::trs(format!(
            "Локально последовательно {serial:.4} с · ускорение {:.3}× · совпадение\n",
            serial / parallel
        )));
    }
    for (h, f) in hashes.iter().zip(files) {
        report.push_str(&format!("{h}  {f}\n"));
    }
    Ok(report)
}

fn remote(
    node: &Node,
    p: Peer,
    job: Job,
    path: &str,
    size: u64,
    m: &mut Sample,
    over: &Arc<CancelToken>,
) -> Result<String> {
    let request = Request::Compute(job, size);
    node.audit(&format!("→ {} {}", p.addr, Node::describe(&request)))?;
    let mut c = node.id.connect(p.addr, p.key)?;
    let other = c.opposite()?;
    let _guard = over.register(move || other.shutdown());
    let reply = |c: &mut crate::wire::Channel| match c.get(65536)? {
        Reply::Error(e) => bail!("{e}"),
        v => Ok(v),
    };
    c.put(&request)?;
    ensure!(matches!(reply(&mut c)?, Reply::Ready), "Нет результата");
    let t = Instant::now();
    let mut f = File::open(checked(path)?)?;
    send_file(&mut c, &mut f, size, || Ok(()), |_, _| {})?;
    m.sent = size;
    m.send_secs = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let Reply::Ok(hash) = reply(&mut c).context(p.addr.to_string())? else {
        bail!("Нет результата")
    };
    m.work_secs = t.elapsed().as_secs_f64().max(1e-6);
    Ok(hash)
}

/// Три узла в одном процессе: один пропадает посреди задания, результаты всё равно полные.
#[test]
fn batch_survives_a_lost_pc() -> Result<()> {
    let base = std::env::current_dir()?.join("target");
    std::fs::create_dir_all(&base)?;
    let tmp = tempfile::tempdir_in(base)?;
    let dir = tmp.path();
    let start = |name: &str| Node::start("127.0.0.1:0".parse()?, &dir.join(name));
    let (a, b) = (start("A")?, start("B")?);
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Full, "test".into()));
    let good = Peer {
        addr: b.id.addr,
        key: b.id.key(),
    };
    // Этот «ПК» отвечает на метрики, а на первой же части обрывает связь.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let std::net::SocketAddr::V4(addr) = listener.local_addr()? else {
        unreachable!()
    };
    let broken = crate::wire::Identity::new(addr, 8)?;
    let bad = Peer {
        addr,
        key: broken.key(),
    };
    let gone = thread::spawn(move || -> Result<bool> {
        loop {
            let mut c = broken.handshake(listener.accept()?.0, None)?;
            match c.get::<Request>(65536)? {
                Request::Monitor => c.put(&Reply::Stats(Default::default()))?,
                Request::Compute(..) => {
                    c.put(&Reply::Ready)?;
                    let _ = c.recv()?;
                    c.shutdown();
                    return Ok(true);
                }
                r => bail!("{r:?}"),
            }
        }
    });
    let mut files = vec![];
    for i in 0..8u8 {
        let p = dir.join(format!("{i}.bin"));
        std::fs::write(&p, vec![i; 200_000])?;
        files.push(p.display().to_string());
    }
    // Состояние этого ПК не должно влиять на тест: идущая игра исключила бы его из очереди.
    if !a.stats.lock().unwrap().profile.available() || !b.stats.lock().unwrap().profile.available()
    {
        println!("ПК занят игрой или работает от батареи, тест пропущен");
        return Ok(());
    }
    let report = batch(a.clone(), vec![good, bad], Job::Stress, files.clone(), true)?;
    println!("{report}");
    assert!(gone.join().unwrap()?);
    assert!(report.contains(&format!("{addr} отключён")), "{report}");
    assert!(report.contains("совпадение"));
    for f in &files {
        assert!(report.contains(f));
    }
    Ok(())
}
