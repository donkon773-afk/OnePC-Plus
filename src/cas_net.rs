//! Сетевая часть хранилища по содержимому: обслуживание запросов `Cas*` на узле и
//! копирование файлов блоками.
//!
//! - B → C: C сам забирает недостающие блоки у B, если сопряжён с ним; иначе блоки идут
//!   через этот ПК конвейером, без временного файла целиком.
//! - Этот ПК → C: блоки читаются прямо из файла, копия в своём хранилище не заводится.
//! - Блоки идут пачками в одном соединении (`CasGetBatch`/`CasPutBatch`). Старый узел
//!   таких запросов не знает, ему — по одному, и источник с получателем проверяются
//!   независимо друг от друга.
//! - Получатель сверяет хеш каждого блока. После обрыва досылается только недостающее.
use crate::{
    actions::{Refused, Reply, Request, checked, receive},
    cas::{CHUNK, Manifest, Store},
    node::{Node, Peer},
    wire::{Addr, BLOCK, Channel, Key},
};
use anyhow::{Result, bail, ensure};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fs::File,
    io::{Seek, SeekFrom},
    path::Path,
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

/// Блок в пачке: флаг, длина (u32), данные частями и пустой терминатор. Блоки уходят как
/// есть: на гигабитной сети сжатие обходится дороже передачи. Сжатые при этом принимаются.
const RAW: u8 = 0;
const DEFLATE: u8 = 1;
/// Продолжения не будет, причина — в ответе после пачки.
const STOP: u8 = 0xFF;
/// Блоков в одной пачке: запрос с их хешами меньше прежнего предела в 64 КиБ.
const BATCH: usize = 256;
/// Хешей в одном `CasHave`: тоже меньше прежнего предела.
const HAVE: usize = 512;
/// Блоков в одном `CasFetch`: между порциями обновляется прогресс.
const FETCH: usize = 64;
/// Блоков файла в одной порции отправки: пока порция уходит, считаются хеши следующей.
const SLICE: usize = 16;
/// Блоков в памяти между чтением и записью.
const QUEUE: usize = 3;
const ATTEMPTS: usize = 3;
/// Старый узел не прочтёт манифест длиннее: запрос не влезет в 64 КиБ.
pub const OLD_LIMIT: u64 = 900 * CHUNK as u64;
const NO_ROOM: &str = "Файл велик для хранилища блоков";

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
    // Блоки доверенной пары принимаются без вопросов, поэтому приём виден на плашке и
    // прерывается с неё.
    let shown = matches!(
        r,
        Request::CasPut(..) | Request::CasPutBatch(_) | Request::CasFetch(..)
    )
    .then(|| node.show_trusted(key))
    .flatten();
    let by_trust = Cell::new(shown.is_some());
    let check = &|| -> Result<()> {
        node.not_stopped(key, by_trust.get())?;
        node.approvals.touch(key);
        check()
    };
    Ok(Ok(match r {
        Request::CasPublish(path) => {
            let p = checked(&path)?;
            ensure!(p.is_file(), "Это не файл");
            ensure!(
                crate::approval::fits(&node.profile, p.metadata()?.len()),
                NO_ROOM
            );
            let m = store()?.ingest(&p)?;
            check()?;
            Reply::Manifest(m)
        }
        Request::CasHave(hashes) => {
            // Пустым списком та сторона напоминает, что копирование ещё идёт.
            check()?;
            Reply::Missing(store()?.reserve(&hashes)?)
        }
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
        Request::CasGetBatch(hashes) => {
            ensure!(hashes.len() <= 1 << 16, "Слишком много блоков");
            let s = store()?;
            c.put(&Reply::Ready)?;
            c.bulk()?;
            let mut bytes = 0;
            let sent = ahead(
                |push| hashes.iter().try_for_each(|h| push(s.read(h)?)),
                || (),
                |data: Vec<u8>| {
                    check()?;
                    bytes += data.len();
                    send_chunk(c, &data)
                },
            );
            if let Err(e) = sent {
                let _ = c.send(&[STOP, 0, 0, 0, 0]);
                return Err(e);
            }
            Reply::Ok(crate::i18n::trs(format!("{bytes} байт")))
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
        Request::CasPutBatch(items) => {
            ensure!(items.len() <= 1 << 16, "Слишком много блоков");
            let s = store()?;
            c.put(&Reply::Ready)?;
            c.bulk()?;
            let bytes = thread::scope(|scope| -> Result<u64> {
                let (tx, rx) = mpsc::sync_channel::<(&str, Vec<u8>)>(QUEUE);
                // Хеш и запись на диск идут рядом с приёмом следующего блока.
                let s = &s;
                let disk = scope.spawn(move || rx.into_iter().try_for_each(|(h, d)| s.put(h, &d)));
                let mut bytes = 0;
                let got = items.iter().try_for_each(|(hash, size)| -> Result<()> {
                    let data = recv_chunk(c, check)?;
                    ensure!(data.len() as u64 == *size, "Неверный размер блока");
                    bytes += size;
                    tx.send((hash, data))
                        .map_err(|_| anyhow::anyhow!("Запись блоков прервана"))
                });
                drop(tx);
                // Ошибка диска обрывает и приём: сообщаем её, а не следствие.
                disk.join().unwrap()?;
                got?;
                Ok(bytes)
            })?;
            s.trim(&items.into_iter().map(|(h, _)| h).collect::<Vec<_>>())?;
            Reply::Ok(crate::i18n::trs(format!("{bytes} байт")))
        }
        Request::CasFetch(source, hashes) => {
            ensure!(hashes.len() <= 1 << 16, "Слишком много блоков");
            ensure!(
                node.known().1.iter().any(|d| d.peer.key == source.key),
                "Этот ПК не сопряжён с источником напрямую"
            );
            let s = store()?;
            let mut bytes = 0;
            pull(node, source, &s.missing(&hashes)?, true, |h, data| {
                check()?;
                bytes += data.len();
                if s.put(h, &data).is_ok() {
                    return Ok(());
                }
                // Одиночный запрос источник сверяет сам и удаляет у себя испорченный блок.
                s.put(h, &get_chunk(node, source, h)?)
            })?;
            s.trim(&hashes)?;
            Reply::Ok(format!("{bytes}"))
        }
        Request::CasAssemble(m, dst) => {
            let req = Request::CasAssemble(m, dst);
            let shown = if session {
                None
            } else {
                node.allow_new(key, addr, &req)?
            };
            by_trust.set(shown.is_some());
            check()?;
            let Request::CasAssemble(m, dst) = req else {
                unreachable!()
            };
            let s = store()?;
            let n = s.assemble(&m, &dst, &|| {
                // Отправитель, потерявший связь, пришлёт запрос заново: две сборки сразу
                // помешали бы друг другу.
                ensure!(!c.peer_disconnected(), "Соединение закрыто инициатором");
                check()
            })?;
            s.trim(&[])?;
            Reply::Ok(crate::i18n::trs(format!("{n} байт")))
        }
        other => return Ok(Err(other)),
    }))
}

fn reply(c: &mut Channel) -> Result<Reply> {
    match c.get(1 << 20)? {
        Reply::Error(e) => Err(Refused(e).into()),
        v => Ok(v),
    }
}

fn send_chunk(c: &mut Channel, data: &[u8]) -> Result<()> {
    let mut head = [RAW; 5];
    head[1..].copy_from_slice(&u32::try_from(data.len())?.to_be_bytes());
    c.send(&head)?;
    for part in data.chunks(BLOCK) {
        c.send(part)?;
    }
    c.send(&[])
}

fn recv_chunk(c: &mut Channel, check: &dyn Fn() -> Result<()>) -> Result<Vec<u8>> {
    let head = c.recv()?;
    let &[flag, a, b, d, e] = head.as_slice() else {
        bail!("Неверный заголовок блока")
    };
    if flag == STOP {
        reply(c)?;
        bail!("Передача прервана другой стороной");
    }
    let size = u32::from_be_bytes([a, b, d, e]) as usize;
    ensure!(size <= CHUNK, "Блок больше 4 МиБ");
    let mut data = Vec::with_capacity(size);
    receive(
        c,
        size as u64,
        |b| {
            data.extend_from_slice(b);
            Ok(())
        },
        check,
    )?;
    match flag {
        RAW => Ok(data),
        DEFLATE => miniz_oxide::inflate::decompress_to_vec_with_limit(&data, CHUNK)
            .map_err(|_| anyhow::anyhow!("Неверный сжатый блок")),
        _ => bail!("Неизвестный формат блока"),
    }
}

/// `make` готовит блоки в отдельном потоке, на несколько впереди `take`. Если `take` не
/// справился, `stop` должен прервать ожидание внутри `make`.
fn ahead<T: Send>(
    make: impl FnOnce(&dyn Fn(T) -> Result<()>) -> Result<()> + Send,
    stop: impl Fn(),
    take: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let maker = scope.spawn(move || {
            make(&|v| {
                tx.send(v)
                    .map_err(|_| anyhow::anyhow!("Запись блоков прервана"))
            })
        });
        let taken = rx.into_iter().try_for_each(take);
        if taken.is_err() {
            stop();
        }
        let made = maker.join().unwrap();
        taken.and(made)
    })
}

/// Забирает блоки с узла `from` по порядку; `sink` работает параллельно с приёмом.
fn pull(
    node: &Node,
    from: Peer,
    hashes: &[String],
    batch: bool,
    mut sink: impl FnMut(&str, Vec<u8>) -> Result<()>,
) -> Result<()> {
    let line = Mutex::new(None::<Channel>);
    ahead(
        |push| {
            let mut batch = batch;
            for part in hashes.chunks(BATCH) {
                if batch {
                    match pull_batch(node, from, part, &line, &|h, data| push((h, data))) {
                        Err(e) if unsupported(&e) => batch = false,
                        done => {
                            done?;
                            continue;
                        }
                    }
                }
                for h in part {
                    push((h, get_chunk(node, from, h)?))?;
                }
            }
            Ok(())
        },
        || {
            if let Some(c) = line.lock().unwrap().take() {
                c.shutdown();
            }
        },
        |(h, data): (&String, Vec<u8>)| sink(h, data),
    )
}

fn pull_batch<'a>(
    node: &Node,
    from: Peer,
    hashes: &'a [String],
    line: &Mutex<Option<Channel>>,
    push: &dyn Fn(&'a String, Vec<u8>) -> Result<()>,
) -> Result<()> {
    let mut c = node.id.connect(from.addr, from.key)?;
    *line.lock().unwrap() = Some(c.opposite()?);
    c.put(&Request::CasGetBatch(hashes.to_vec()))?;
    let Reply::Ready = reply(&mut c)? else {
        bail!("Ожидалась готовность")
    };
    c.bulk()?;
    for h in hashes {
        push(h, recv_chunk(&mut c, &|| Ok(()))?)?;
    }
    reply(&mut c)?;
    Ok(())
}

/// Передача пачки блоков получателю в одном соединении, старому узлу — по одному.
struct Push<'a> {
    node: &'a Node,
    to: Peer,
    line: Option<Channel>,
}
impl<'a> Push<'a> {
    fn open(node: &'a Node, to: Peer, items: Vec<(String, u64)>, batch: bool) -> Result<Self> {
        let mut line = None;
        if batch {
            let mut c = node.id.connect(to.addr, to.key)?;
            c.put(&Request::CasPutBatch(items))?;
            match reply(&mut c) {
                Ok(Reply::Ready) => {
                    c.bulk()?;
                    line = Some(c);
                }
                Ok(_) => bail!("Ожидалась готовность"),
                Err(e) if unsupported(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Self { node, to, line })
    }
    fn send(&mut self, hash: &str, data: &[u8]) -> Result<()> {
        let Some(c) = &mut self.line else {
            return put_chunk(self.node, self.to, hash, data);
        };
        // Ответ до конца пачки — это отказ. Его причина важнее ошибки записи в сокет.
        if !c.peer_disconnected() {
            match send_chunk(c, data) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    return Err(reply(c).err().filter(|r| r.is::<Refused>()).unwrap_or(e));
                }
            }
        }
        reply(c)?;
        bail!("Передача прервана другой стороной")
    }
    fn finish(self) -> Result<()> {
        if let Some(mut c) = self.line {
            reply(&mut c)?;
        }
        Ok(())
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
/// Файл надо передать обычным путём: узел старый или хранилищу не хватает места.
pub fn plain_only(e: &anyhow::Error) -> bool {
    unsupported(e) || crate::i18n::contains_any(&e.to_string(), NO_ROOM)
}
/// Имеет смысл повторить: оборвалась связь или блок испорчен либо вытеснен. Остальное
/// (отказ другого ПК, нет места, нет файла) повтор не изменит.
fn worth_retry(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::*;
    e.downcast_ref::<std::io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            TimedOut
                | WouldBlock
                | UnexpectedEof
                | BrokenPipe
                | NotConnected
                | ConnectionReset
                | ConnectionAborted
                | ConnectionRefused
                | HostUnreachable
                | NetworkUnreachable
        )
    }) || [
        "Хеш блока не совпал с содержимым",
        "Неверный размер блока",
        "Блок повреждён и удалён",
        "Блока нет в хранилище",
        "Не хватает блоков",
    ]
    .iter()
    .any(|s| crate::i18n::contains_any(&e.to_string(), s))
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

/// Повторяет шаг копирования после обрыва связи. Принятые блоки получатель хранит, и
/// досылается остаток, а файл, переданный целиком, идёт заново.
pub fn persist<T>(node: &Node, mut step: impl FnMut(usize) -> Result<T>) -> Result<T> {
    let mut attempt = 0;
    loop {
        match step(attempt) {
            Err(e) if attempt + 1 < ATTEMPTS && worth_retry(&e) => {
                attempt += 1;
                node.audit(&crate::i18n::trs(format!(
                    "Копирование прервано, повтор {attempt}: {e}"
                )))?;
                thread::sleep(Duration::from_millis(400 * attempt as u64));
            }
            done => return done,
        }
    }
}

/// Последний шаг копирования: `send` создаёт файл `dst` у получателя. Связь могла оборваться
/// уже после этого, и повтор получил бы отказ «Файл уже существует». Поэтому при повторе
/// файл с тем же содержимым считается доставленным.
pub fn deliver(
    node: &Node,
    attempt: usize,
    (to, dst): (Peer, &str),
    size: u64,
    chunks: &dyn Fn() -> Result<Vec<String>>,
    send: impl FnOnce() -> Result<Reply>,
) -> Result<()> {
    let same = || -> Result<bool> {
        let Reply::FileInfo(n, ..) = node.call(to, Request::Inspect(dst.into()), "")? else {
            return Ok(false);
        };
        if n != size {
            return Ok(false);
        }
        let Reply::Manifest(m) = node.call(to, Request::CasPublish(dst.into()), "")? else {
            return Ok(false);
        };
        Ok(m.chunks == chunks()?)
    };
    let done = || attempt > 0 && same().unwrap_or(false);
    if done() {
        return Ok(());
    }
    match send() {
        Err(e) if e.is::<Refused>() && done() => Ok(()),
        other => other.map(|_| ()),
    }
}

/// Хеши блоков файла этого ПК, без записи в хранилище.
pub fn chunks_of(file: &Path) -> Result<Vec<String>> {
    let all = RefCell::new(vec![]);
    scan(file, &|slice| {
        all.borrow_mut().extend(slice.into_iter().map(|(h, ..)| h));
        Ok(())
    })?;
    Ok(all.into_inner())
}

/// Копирует файл `src` с узла `from` в `dst` на узле `to`, если он не больше `limit`.
pub fn copy(
    node: &Node,
    (from, src): (Peer, String),
    (to, dst): (Peer, String),
    limit: u64,
    progress: impl Fn(u64, u64),
) -> Result<Copied> {
    persist(node, |attempt| {
        let Reply::Manifest(m) = node.call(from, Request::CasPublish(src.clone()), "")? else {
            bail!("Ожидался манифест")
        };
        ensure!(m.size <= limit, NO_ROOM);
        let missing = have(node, to, &m.chunks)?;
        let mut out = Copied {
            size: m.size,
            reused: m.chunks.len() - missing.len(),
            ..Default::default()
        };
        let mut left = missing.as_slice();
        while !left.is_empty() {
            let (part, rest) = left.split_at(left.len().min(FETCH));
            match node.call(to, Request::CasFetch(from, part.to_vec()), "") {
                Ok(Reply::Ok(n)) => out.direct += n.parse().unwrap_or(0),
                Ok(other) => bail!("Неожиданный ответ {other:?}"),
                // Нет прямого сопряжения B↔C или старая версия: блоки через этот узел.
                Err(e) if e.is::<Refused>() => {
                    node.audit(&crate::i18n::trs(format!(
                        "Блоки идут через этот ПК, напрямую нельзя: {e}"
                    )))?;
                    break;
                }
                Err(e) => return Err(e),
            }
            progress(out.direct, m.size);
            left = rest;
        }
        // Часть прерванной порции получатель мог забрать напрямую.
        let left = if left.is_empty() {
            vec![]
        } else {
            have(node, to, left)?
        };
        let sizes = sizes(&m);
        for part in left.chunks(BATCH) {
            let items = part.iter().map(|h| (h.clone(), sizes[h.as_str()]));
            // Повтор — по одному блоку: их источник сверяет перед отправкой, и
            // испорченный удаляет, чтобы следующая попытка прочла его из файла заново.
            let batch = attempt == 0;
            let start = Instant::now();
            let before = out.relayed;
            let mut push = Push::open(node, to, items.collect(), batch)?;
            pull(node, from, part, batch, |h, data| {
                // Половина пути блока (B → этот ПК) пройдена.
                progress(out.direct + out.relayed + data.len() as u64 / 2, m.size);
                push.send(h, &data)?;
                out.relayed += data.len() as u64;
                progress(out.direct + out.relayed, m.size);
                Ok(())
            })?;
            push.finish()?;
            node.note_speed(to.key, out.relayed - before, start.elapsed());
        }
        let chunks = || Ok(m.chunks.clone());
        deliver(node, attempt, (to, &dst), m.size, &chunks, || {
            node.call(to, Request::CasAssemble(m.clone(), dst.clone()), "")
        })?;
        progress(m.size, m.size);
        Ok(out)
    })
}

/// Порция локального файла: хеш, длина и место каждого блока.
type Slice = Vec<(String, u64, u64)>;

/// Отправляет файл этого ПК блоками: получателю уходит только то, чего у него ещё нет.
pub fn upload(
    node: &Node,
    src: &Path,
    (to, dst): (Peer, String),
    progress: impl Fn(u64, u64),
) -> Result<Copied> {
    persist(node, |attempt| {
        let size = src.metadata()?.len();
        let mut out = Copied {
            size,
            ..Default::default()
        };
        let mut m = Manifest {
            size: 0,
            chunks: vec![],
        };
        let mut file = File::open(src)?;
        ahead(
            |push| scan(src, push),
            || (),
            |slice: Slice| {
                let hashes: Vec<String> = slice.iter().map(|(h, ..)| h.clone()).collect();
                let missing = have(node, to, &hashes)?;
                out.reused += slice.len() - missing.len();
                let mut done = m.size;
                m.size += slice.iter().map(|(_, n, _)| n).sum::<u64>();
                m.chunks.extend(hashes);
                if !missing.is_empty() {
                    let mut seen: HashSet<String> = missing.into_iter().collect();
                    let send: Slice = slice.into_iter().filter(|x| seen.remove(&x.0)).collect();
                    let items = send.iter().map(|(h, n, _)| (h.clone(), *n)).collect();
                    let start = Instant::now();
                    let before = out.relayed;
                    let mut push = Push::open(node, to, items, attempt == 0)?;
                    let mut buf = vec![0; CHUNK];
                    for (h, n, at) in send {
                        file.seek(SeekFrom::Start(at))?;
                        let got = crate::cas::fill(&mut file, &mut buf[..n as usize])?;
                        push.send(&h, &buf[..got])?;
                        out.relayed += n;
                        done += n;
                        progress(done.min(size), size);
                    }
                    push.finish()?;
                    node.note_speed(to.key, out.relayed - before, start.elapsed());
                }
                progress(m.size.min(size), size);
                Ok(())
            },
        )?;
        // Файл мог вырасти, пока его читали: собираем ровно то, что прочли и передали.
        out.size = m.size;
        let chunks = || Ok(m.chunks.clone());
        deliver(node, attempt, (to, &dst), m.size, &chunks, || {
            node.call(to, Request::CasAssemble(m.clone(), dst.clone()), "")
        })?;
        Ok(out)
    })
}

fn scan(src: &Path, push: &dyn Fn(Slice) -> Result<()>) -> Result<()> {
    let mut f = File::open(src)?;
    let mut buf = vec![0; CHUNK];
    let mut at = 0;
    let mut slice = vec![];
    loop {
        let n = crate::cas::fill(&mut f, &mut buf)?;
        if n > 0 {
            slice.push((crate::cas::name(&buf[..n]), n as u64, at));
            at += n as u64;
        }
        let last = n < CHUNK;
        if slice.len() == SLICE || (last && !slice.is_empty()) {
            push(std::mem::take(&mut slice))?;
        }
        if last {
            return Ok(());
        }
    }
}

/// Каких блоков из списка нет у получателя, без повторов.
pub fn have(node: &Node, to: Peer, hashes: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let all: Vec<String> = hashes.iter().filter(|h| seen.insert(*h)).cloned().collect();
    let mut out = vec![];
    for part in all.chunks(HAVE) {
        match node.call(to, Request::CasHave(part.to_vec()), "")? {
            Reply::Missing(v) => out.extend(v),
            _ => bail!("Ожидался список недостающих блоков"),
        }
    }
    Ok(out)
}

fn sizes(m: &Manifest) -> HashMap<&str, u64> {
    let mut left = m.size;
    m.chunks
        .iter()
        .map(|h| {
            let n = left.min(CHUNK as u64);
            left -= n;
            (h.as_str(), n)
        })
        .collect()
}

/// Короткая строка для журнала: без полных списков хешей.
pub fn describe(r: &Request) -> Option<String> {
    Some(match r {
        Request::CasPublish(p) => format!("CasPublish({p:?})"),
        Request::CasHave(h) => crate::i18n::trs(format!("CasHave({} блоков)", h.len())),
        Request::CasGetBatch(h) => crate::i18n::trs(format!("CasGetBatch({} блоков)", h.len())),
        Request::CasPutBatch(h) => crate::i18n::trs(format!("CasPutBatch({} блоков)", h.len())),
        Request::CasGet(h) => format!("CasGet({})", short(h)),
        Request::CasPut(h, n) => format!("CasPut({}, {n})", short(h)),
        Request::CasFetch(p, h) => {
            crate::i18n::trs(format!("CasFetch({}, {} блоков)", p.addr, h.len()))
        }
        Request::CasAssemble(m, d) => {
            crate::i18n::trs(format!("CasAssemble({} байт → {d:?})", m.size))
        }
        _ => return None,
    })
}
/// Хеш прислан другим ПК и может оказаться любой строкой.
fn short(hash: &str) -> String {
    hash.chars().take(12).collect()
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
        let r = copy(
            &a,
            (pb, one.clone()),
            (pc, dst("one-a.bin")),
            u64::MAX,
            |_, _| {},
        )?;
        assert_eq!((r.reused, r.direct, r.relayed), (0, 0, r.size));
        assert_eq!(fs::read(dst("one-a.bin"))?, fs::read(&one)?);

        // C сопряжается с B: дальше C забирает блоки у B сам.
        c.pair(pb, "B".into())?;
        let r = copy(
            &a,
            (pb, two.clone()),
            (pc, dst("two.bin")),
            u64::MAX,
            |_, _| {},
        )?;
        assert_eq!((r.reused, r.direct, r.relayed), (0, r.size, 0));
        assert_eq!(fs::read(dst("two.bin"))?, fs::read(&two)?);

        // Повтор того же файла: всё уже есть у C, по сети идут только хеши.
        let r = copy(
            &a,
            (pb, one.clone()),
            (pc, dst("one-b.bin")),
            u64::MAX,
            |_, _| {},
        )?;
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
        assert!(
            copy(
                &a,
                (pb, one.clone()),
                (pc, dst("one-b.bin")),
                u64::MAX,
                |_, _| {}
            )
            .is_err()
        );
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
