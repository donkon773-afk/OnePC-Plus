use crate::{
    actions::{Refused, Reply, Request, checked, standalone},
    approval::{CopyPlan, KEEP, keep_alive},
    cas::CHUNK,
    cas_net::{self, OLD_LIMIT, persist},
    node::{Node, Peer},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};

pub type Target = Option<Peer>;
/// Файл между двумя другими ПК, который не идёт блоками, сначала целиком ложится сюда.
fn relay_room(profile: &Path, size: u64) -> Result<()> {
    ensure!(
        crate::approval::fits(profile, size),
        "На этом ПК не хватает места для временной копии файла ({}). Освободите место или задайте в настройках принимающего ПК «Кэш общих файлов» вдвое больше файла: тогда временная копия не нужна",
        crate::approval::size_text(size)
    );
    Ok(())
}
/// Файл этого ПК крупнее идёт блоками, чтобы после обрыва дослать остаток. Меньший быстрее
/// передать заново: блоки получатель пишет на диск дважды.
const RESUME: u64 = 8 * CHUNK as u64;
pub fn query(node: &Node, peer: Target, r: Request) -> Result<Reply> {
    if let Some(p) = peer {
        return node.call(p, r, "");
    }
    node.audit(&crate::i18n::trs(format!(
        "Локально {}",
        Node::describe(&r)
    )))?;
    standalone(r, || Ok(()))
}

/// Папка у получателя. Ответ мог потеряться, когда она уже создана, и повтор получил бы отказ
/// «уже существует». Поэтому при повторе пустая папка считается созданной.
fn make_dir(node: &Node, to: Target, path: &str) -> Result<()> {
    let made = || {
        let r = Request::List(path.into());
        matches!(query(node, to, r), Ok(Reply::Entries(rows)) if rows.is_empty())
    };
    persist(node, |attempt| {
        match query(node, to, Request::MakeDir(path.into())) {
            Err(e) if attempt > 0 && e.is::<Refused>() && made() => Ok(()),
            other => other.map(|_| ()),
        }
    })
}

pub fn copy(node: &Node, peer: Peer, local: String, remote: String, upload: bool) -> Result<Reply> {
    let (src, dst) = if upload {
        ((None, local), (Some(peer), remote))
    } else {
        ((Some(peer), remote), (None, local))
    };
    transfer(node, src, dst, true, |_, _, _, _| {})
}

// Snapshot before writing, including on loopback where volumes may overlap.
pub fn transfer(
    node: &Node,
    (from, src): (Target, String),
    (to, dst): (Target, String),
    folder: bool,
    progress: impl Fn(usize, usize, u64, u64),
) -> Result<Reply> {
    ensure!(!src.is_empty() && !dst.is_empty(), "Нужны оба пути");
    node.audit(&crate::i18n::trs(format!("Копирование {src:?} → {dst:?}")))?;
    let mut plan = vec![(src, dst, folder, 0usize)];
    let mut index = 0;
    while index < plan.len() {
        let (a, b, dir, depth) = plan[index].clone();
        index += 1;
        if !dir {
            continue;
        }
        ensure!(depth < 64, "Глубина папок превышает 64");
        let Reply::Entries(rows) = query(node, from, Request::List(a.clone()))? else {
            bail!("Ожидался каталог")
        };
        for (child, folder) in rows {
            let path = Path::new(&child);
            let name = path
                .file_name()
                .context(crate::i18n::tr("Некорректное имя файла"))?;
            ensure!(
                path.parent() == Some(Path::new(&a)) && !name.to_string_lossy().contains(':'),
                "Недопустимый дочерний путь"
            );
            ensure!(plan.len() < 10000, "Лимит 10 000 записей");
            let join = |base: &str| Path::new(base).join(name).display().to_string();
            plan.push((join(&a), join(&b), folder, depth + 1));
        }
    }
    let total = plan.len();
    let single = !plan[0].2;
    let size_of = |path: &str| -> Result<Option<u64>> {
        match from {
            None => Ok(Some(checked(path)?.metadata()?.len())),
            Some(q) => match node.call(q, Request::Inspect(path.into()), "") {
                Ok(Reply::FileInfo(size, ..)) => Ok(Some(size)),
                // Старый источник размер не назовёт. Остальное сообщит сама передача.
                _ => Ok(None),
            },
        }
    };
    let blocks = if from.is_some() { CHUNK as u64 } else { RESUME };
    // Владелец получателя соглашается один раз на всё копирование и до передачи данных.
    // Одиночному небольшому файлу хватает согласия на саму запись.
    let mut job = None;
    let mut known = None;
    if let Some(p) = to {
        if single {
            known = size_of(&plan[0].0)?;
        }
        if total > 1 || known.is_none_or(|n| single && n > blocks) {
            let bytes = match from {
                _ if single => known,
                Some(_) => None,
                None => plan
                    .iter()
                    .filter(|x| !x.2)
                    .map(|x| Ok(checked(&x.0)?.metadata()?.len()))
                    .sum::<Result<u64>>()
                    .map(Some)?,
            };
            let folders = plan.iter().filter(|x| x.2).count();
            job = node.request_copy(
                p,
                CopyPlan {
                    dst: plan[0].1.clone(),
                    files: (total - folders) as u32,
                    folders: folders as u32,
                    bytes,
                },
            )?;
        }
    }
    let limit = job.as_ref().map_or(OLD_LIMIT, |j| j.grant.cas_limit);
    let mut count = 0;
    for (i, (a, b, dir, _)) in plan.into_iter().enumerate() {
        progress(i, total, 0, 0);
        if dir {
            make_dir(node, to, &b)?;
            continue;
        }
        let tick = |n, size| progress(i, total, n, size);
        let size = match to {
            None => None,
            _ if single => known,
            _ => size_of(&a)?,
        };
        if let Some(p) = to {
            // Блоки дают продолжение после обрыва и пропуск уже переданного. Старый
            // получатель берёт их только от третьего ПК.
            let done = match (from, size) {
                (Some(q), size) if size.is_none_or(|n| n > blocks && n <= limit) => {
                    Some(keep_alive(node, p, KEEP, || {
                        cas_net::copy(node, (q, a.clone()), (p, b.clone()), limit, tick)
                    }))
                }
                (None, Some(n)) if job.is_some() && n > blocks && n <= limit => {
                    Some(cas_net::upload(node, &checked(&a)?, (p, b.clone()), tick))
                }
                _ => None,
            };
            match done {
                Some(Ok(done)) => {
                    node.audit(&crate::i18n::trs(format!(
                        "CAS {b:?}: {} байт, блоков уже было {}, напрямую {}, через этот ПК {}",
                        done.size, done.reused, done.direct, done.relayed
                    )))?;
                    count += 1;
                    continue;
                }
                // Старый узел или мало места под блоки — обычная передача файла.
                Some(Err(e)) if !cas_net::plain_only(&e) => return Err(e),
                _ => {}
            }
        }
        match (from, to) {
            (Some(p), None) => {
                persist(node, |_| {
                    node.transfer(p, Request::Read(a.clone()), &b, tick)
                })?;
            }
            (src, Some(p)) => {
                // Stage one file at a time, never a whole tree.
                let mut temp = None;
                let local = if let Some(q) = src {
                    relay_room(&node.profile, size.unwrap_or(0))?;
                    let dir = tempfile::tempdir_in(&node.profile)?;
                    let file = dir.path().join("relay.bin").display().to_string();
                    keep_alive(node, p, KEEP, || {
                        persist(node, |_| {
                            node.transfer(q, Request::Read(a.clone()), &file, |n, size| {
                                tick(n, size * 2)
                            })
                        })
                    })?;
                    temp = Some(dir);
                    file
                } else {
                    a
                };
                let file = checked(&local)?;
                let len = file.metadata()?.len();
                persist(node, |attempt| {
                    let chunks = || cas_net::chunks_of(&file);
                    cas_net::deliver(node, attempt, (p, &b), len, &chunks, || {
                        node.transfer(p, Request::Write(b.clone(), len), &local, |n, size| {
                            if temp.is_some() {
                                tick(size + n, size * 2)
                            } else {
                                tick(n, size)
                            }
                        })
                    })
                })?;
            }
            (None, None) => {
                let mut f = fs::File::open(checked(&a)?)?;
                let size = f.metadata()?.len();
                let dst = checked(&b)?;
                let mut out = tempfile::NamedTempFile::new_in(
                    dst.parent().context(crate::i18n::tr("Нет папки"))?,
                )?;
                let mut buf = vec![0; crate::wire::BLOCK];
                let mut done = 0;
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n])?;
                    done += n as u64;
                    tick(done, size)
                }
                out.persist_noclobber(dst)?;
            }
        }
        count += 1;
    }
    progress(total, total, 0, 0);
    Ok(Reply::Ok(crate::i18n::trs(format!(
        "Скопировано файлов: {count}"
    ))))
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn relay_copy_needs_room_here() -> Result<()> {
        let dir = std::env::current_dir()?;
        relay_room(&dir, 1)?;
        let e = relay_room(&dir, 1 << 60).unwrap_err().to_string();
        assert!(e.contains("не хватает места") && e.contains("ГиБ"), "{e}");
        Ok(())
    }
}
