//! Сетевая часть хранилища по содержимому: обслуживание запросов `Cas*` на узле и
//! копирование файла B → C. Сначала C сам забирает недостающие блоки у B (прямой
//! обмен, если C сопряжён с B), иначе блоки идут через A по одному — без временного
//! файла целиком на A.
use crate::{
    actions::{Reply, Request, checked, receive},
    cas::{CHUNK, Manifest, Store},
    node::{Node, Peer},
    wire::{Addr, BLOCK, Channel, Key},
};
use anyhow::{Result, bail, ensure};

/// Обслуживает `Cas*`; другой запрос возвращается вызывающему без изменений.
pub fn serve(
    node: &Node,
    c: &mut Channel,
    r: Request,
    check: &dyn Fn() -> Result<()>,
    session: bool,
    key: Key,
    addr: Addr,
) -> Result<std::result::Result<Reply, Request>> {
    let store = || Store::open(&node.profile);
    Ok(Ok(match r {
        Request::CasPublish(path) => {
            let p = checked(&path)?;
            ensure!(p.is_file(), "Это не файл");
            let m = store()?.ingest(&p)?;
            check()?;
            Reply::Manifest(m)
        }
        Request::CasHave(hashes) => Reply::Missing(store()?.missing(&hashes)?),
        Request::CasGet(hash) => {
            let data = store()?.get(&hash)?;
            check()?;
            c.put(&Reply::Size(data.len() as u64))?;
            for part in data.chunks(BLOCK) {
                c.send(part)?;
            }
            c.send(&[])?;
            Reply::Ok(crate::i18n::trs(format!("{} байт", data.len())))
        }
        Request::CasPut(hash, size) => {
            ensure!(size as usize <= CHUNK, "Блок больше 4 МиБ");
            let s = store()?;
            c.put(&Reply::Ready)?;
            let mut buf = Vec::with_capacity(size as usize);
            receive(
                c,
                size,
                |b| {
                    buf.extend_from_slice(b);
                    Ok(())
                },
                check,
            )?;
            s.put(&hash, &buf)?;
            Reply::Ok(crate::i18n::trs(format!("{size} байт")))
        }
        Request::CasFetch(source, hashes) => {
            ensure!(hashes.len() <= 1 << 16, "Слишком много блоков");
            ensure!(
                node.known().1.iter().any(|d| d.peer.key == source.key),
                "Этот ПК не сопряжён с источником напрямую"
            );
            let s = store()?;
            let mut bytes = 0;
            for h in s.missing(&hashes)? {
                check()?;
                let data = get_chunk(node, source, &h)?;
                bytes += data.len();
                s.put(&h, &data)?;
            }
            Reply::Ok(format!("{bytes}"))
        }
        Request::CasAssemble(m, dst) => {
            let req = Request::CasAssemble(m.clone(), dst.clone());
            if !session {
                node.ask(key, addr.to_string(), &req)?;
            }
            check()?;
            let n = store()?.assemble(&m, &dst)?;
            Reply::Ok(crate::i18n::trs(format!("{n} байт")))
        }
        other => return Ok(Err(other)),
    }))
}

fn reply(c: &mut Channel) -> Result<Reply> {
    match c.get(1 << 20)? {
        Reply::Error(e) => bail!("{e}"),
        v => Ok(v),
    }
}

pub fn get_chunk(node: &Node, p: Peer, hash: &str) -> Result<Vec<u8>> {
    let mut c = node.id.connect(p.addr, p.key)?;
    c.put(&Request::CasGet(hash.into()))?;
    let Reply::Size(size) = reply(&mut c)? else {
        bail!("Ожидался размер блока")
    };
    ensure!(size as usize <= CHUNK, "Блок больше 4 МиБ");
    let mut buf = Vec::with_capacity(size as usize);
    receive(
        &mut c,
        size,
        |b| {
            buf.extend_from_slice(b);
            Ok(())
        },
        || Ok(()),
    )?;
    reply(&mut c)?;
    Ok(buf)
}

pub fn put_chunk(node: &Node, p: Peer, hash: &str, data: &[u8]) -> Result<()> {
    let mut c = node.id.connect(p.addr, p.key)?;
    c.put(&Request::CasPut(hash.into(), data.len() as u64))?;
    let Reply::Ready = reply(&mut c)? else {
        bail!("Ожидалась готовность")
    };
    for part in data.chunks(BLOCK) {
        c.send(part)?;
    }
    c.send(&[])?;
    reply(&mut c)?;
    Ok(())
}

/// Старый узел без `Cas*` отвечает ошибкой версии протокола.
pub fn unsupported(e: &anyhow::Error) -> bool {
    let s = e.to_string();
    crate::i18n::contains_any(&s, "Несовместимая версия")
        || crate::i18n::contains_any(&s, "Неизвестная операция")
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Copied {
    pub size: u64,
    /// Блоки, которые уже были у получателя.
    pub reused: usize,
    /// Байты, которые получатель забрал у источника напрямую.
    pub direct: u64,
    /// Байты, прошедшие через этот узел.
    pub relayed: u64,
}

/// Копирует файл `src` с узла `from` в `dst` на узле `to`.
pub fn copy(
    node: &Node,
    (from, src): (Peer, String),
    (to, dst): (Peer, String),
    progress: impl Fn(u64, u64),
) -> Result<Copied> {
    let Reply::Manifest(m) = node.call(from, Request::CasPublish(src), "")? else {
        bail!("Ожидался манифест")
    };
    let missing = have(node, to, &m)?;
    let mut out = Copied {
        size: m.size,
        reused: m.chunks.len() - missing.len(),
        ..Default::default()
    };
    if !missing.is_empty() {
        let need: u64 = missing.iter().map(|h| chunk_len(&m, h)).sum();
        match node.call(to, Request::CasFetch(from, missing.clone()), "") {
            Ok(Reply::Ok(n)) => out.direct = n.parse().unwrap_or(need),
            Ok(other) => bail!("Неожиданный ответ {other:?}"),
            // Нет прямого сопряжения B↔C или старая версия: блоки через этот узел.
            Err(_) => {}
        }
        progress(out.direct, m.size);
        for h in have(node, to, &m)? {
            let data = get_chunk(node, from, &h)?;
            // Половина пути блока (B → этот ПК) пройдена.
            progress(out.direct + out.relayed + data.len() as u64 / 2, m.size);
            put_chunk(node, to, &h, &data)?;
            out.relayed += data.len() as u64;
            progress(out.direct + out.relayed, m.size);
        }
    }
    node.call(to, Request::CasAssemble(m.clone(), dst), "")?;
    progress(m.size, m.size);
    Ok(out)
}

fn have(node: &Node, to: Peer, m: &Manifest) -> Result<Vec<String>> {
    match node.call(to, Request::CasHave(m.chunks.clone()), "")? {
        Reply::Missing(v) => Ok(v),
        _ => bail!("Ожидался список недостающих блоков"),
    }
}

fn chunk_len(m: &Manifest, hash: &str) -> u64 {
    let i = m.chunks.iter().position(|h| h == hash).unwrap_or(0);
    if i + 1 == m.chunks.len() {
        m.size - (CHUNK as u64) * i as u64
    } else {
        CHUNK as u64
    }
}

/// Короткая строка для журнала: без полных списков хешей.
pub fn describe(r: &Request) -> Option<String> {
    Some(match r {
        Request::CasPublish(p) => format!("CasPublish({p:?})"),
        Request::CasHave(h) => crate::i18n::trs(format!("CasHave({} блоков)", h.len())),
        Request::CasGet(h) => format!("CasGet({})", &h[..h.len().min(12)]),
        Request::CasPut(h, n) => format!("CasPut({}, {n})", &h[..h.len().min(12)]),
        Request::CasFetch(p, h) => {
            crate::i18n::trs(format!("CasFetch({}, {} блоков)", p.addr, h.len()))
        }
        Request::CasAssemble(m, d) => {
            crate::i18n::trs(format!("CasAssemble({} байт → {d:?})", m.size))
        }
        _ => return None,
    })
}

#[cfg(test)]
mod net_tests {
    use super::*;
    use crate::node::Access;
    use std::{
        fs,
        net::Ipv4Addr,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::Duration,
    };

    /// Отвечает «Полный доступ» на все запросы узлов, пока не остановлен.
    fn approver(nodes: Vec<Arc<Node>>, stop: Arc<AtomicBool>) -> thread::JoinHandle<usize> {
        thread::spawn(move || {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                for node in &nodes {
                    if let Some(q) = node.prompts.lock().unwrap().pop_front() {
                        q.answer.send(Some(Access::Full)).unwrap();
                        n += 1;
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
            n
        })
    }

    #[test]
    fn copy_relay_then_direct_then_dedup() -> Result<()> {
        let base = std::env::current_dir()?.join("target");
        fs::create_dir_all(&base)?;
        let root = tempfile::Builder::new()
            .prefix("onepc-cas-")
            .tempdir_in(base)?;
        let dir = root.path();
        let start = |name: &str| Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &dir.join(name));
        let (a, b, c) = (start("A")?, start("B")?, start("C")?);
        let peer = |n: &Node| Peer {
            addr: n.id.addr,
            key: n.id.key(),
        };
        let (pb, pc) = (peer(&b), peer(&c));
        let stop = Arc::new(AtomicBool::new(false));
        let asked = approver(vec![b.clone(), c.clone()], stop.clone());
        a.pair(pb, "B".into())?;
        a.pair(pc, "C".into())?;

        let make = |name: &str, len: usize, seed: u8| -> Result<String> {
            let p = dir.join(name);
            // Неповторяющиеся данные (LCG), иначе одинаковые блоки внутри файла совпадут.
            let mut x = seed as u64 + 1;
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    x = x
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    (x >> 56) as u8
                })
                .collect();
            fs::write(&p, data)?;
            Ok(p.display().to_string())
        };
        let out = dir.join("out");
        fs::create_dir_all(&out)?;
        let dst = |name: &str| out.join(name).display().to_string();
        let one = make("one.bin", CHUNK * 2 + 777, 3)?;
        let two = make("two.bin", CHUNK + 5, 7)?;

        // C не сопряжён с B: блоки идут через A.
        let r = copy(&a, (pb, one.clone()), (pc, dst("one-a.bin")), |_, _| {})?;
        assert_eq!((r.reused, r.direct, r.relayed), (0, 0, r.size));
        assert_eq!(fs::read(dst("one-a.bin"))?, fs::read(&one)?);

        // C сопряжается с B: дальше C забирает блоки у B сам.
        c.pair(pb, "B".into())?;
        let r = copy(&a, (pb, two.clone()), (pc, dst("two.bin")), |_, _| {})?;
        assert_eq!((r.reused, r.direct, r.relayed), (0, r.size, 0));
        assert_eq!(fs::read(dst("two.bin"))?, fs::read(&two)?);

        // Повтор того же файла: всё уже есть у C, по сети идут только хеши.
        let r = copy(&a, (pb, one.clone()), (pc, dst("one-b.bin")), |_, _| {})?;
        assert_eq!((r.reused, r.direct, r.relayed), (3, 0, 0));
        assert_eq!(fs::read(dst("one-b.bin"))?, fs::read(&one)?);

        // Через обычное копирование дерева (tree::transfer) — тот же путь.
        crate::tree::transfer(
            &a,
            (Some(pb), two.clone()),
            (Some(pc), dst("two-tree.bin")),
            false,
            |_, _, _, _| {},
        )?;
        assert_eq!(fs::read(dst("two-tree.bin"))?, fs::read(&two)?);

        // Перезапись запрещена, чужой хеш отклоняется.
        assert!(copy(&a, (pb, one.clone()), (pc, dst("one-b.bin")), |_, _| {}).is_err());
        assert!(put_chunk(&a, pc, &"0".repeat(64), b"x").is_err());
        // Неизвестный источник для CasFetch: C не сопряжён с A как с исходящим.
        let fetch = a.call(pc, Request::CasFetch(peer(&a), vec!["0".repeat(64)]), "");
        assert!(fetch.unwrap_err().to_string().contains("не сопряжён"));

        stop.store(true, Ordering::Relaxed);
        let prompts = asked.join().unwrap();
        // 3 сопряжения + сборка файла на C на каждую копию (4 успешные + 1 отказ записи).
        assert!(prompts >= 7, "запросов: {prompts}");
        for n in [&a, &b, &c] {
            n.shutdown();
        }
        Ok(())
    }
}
