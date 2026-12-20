use crate::{
    actions::{Reply, Request, checked, standalone},
    node::{Node, Peer},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};

pub type Target = Option<Peer>;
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
    let mut count = 0;
    for (i, (a, b, dir, _)) in plan.into_iter().enumerate() {
        progress(i, total, 0, 0);
        if dir {
            query(node, to, Request::MakeDir(b))?;
            continue;
        }
        let tick = |n, size| progress(i, total, n, size);
        match (from, to) {
            (Some(p), None) => {
                node.transfer(p, Request::Read(a), &b, tick)?;
            }
            (Some(q), Some(p))
                if {
                    // B → C через хранилище по содержимому: только недостающие блоки,
                    // напрямую B↔C, если они сопряжены. Старый узел — прежний путь.
                    match crate::cas_net::copy(node, (q, a.clone()), (p, b.clone()), tick) {
                        Ok(done) => {
                            node.audit(&crate::i18n::trs(format!(
                                "CAS {b:?}: {} байт, блоков уже было {}, напрямую {}, через этот ПК {}",
                                done.size, done.reused, done.direct, done.relayed
                            )))?;
                            true
                        }
                        Err(e) if crate::cas_net::unsupported(&e) => false,
                        Err(e) => return Err(e),
                    }
                } => {}
            (src, Some(p)) => {
                // Stage one file at a time, never a whole tree.
                let mut temp = None;
                let local = if let Some(q) = src {
                    let dir = tempfile::tempdir_in(&node.profile)?;
                    let file = dir.path().join("relay.bin").display().to_string();
                    node.transfer(q, Request::Read(a), &file, |n, size| tick(n, size * 2))?;
                    temp = Some(dir);
                    file
                } else {
                    a
                };
                let len = checked(&local)?.metadata()?.len();
                node.transfer(p, Request::Write(b, len), &local, |n, size| {
                    if temp.is_some() {
                        tick(size + n, size * 2)
                    } else {
                        tick(n, size)
                    }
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
