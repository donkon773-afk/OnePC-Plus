//! Хранилище по содержимому: файл режется на блоки по 4 МиБ, блок лежит под именем
//! своего SHA-256 в `<профиль>\cas\<2 hex>\<64 hex>`. Узлы передают друг другу только
//! недостающие блоки («дай недостающее»), а повторная передача того же файла почти
//! ничего не стоит.
use crate::actions::checked;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

pub const CHUNK: usize = 4 * 1024 * 1024;
/// Предел хранилища; старые блоки вытесняются по времени последнего использования.
pub const QUOTA: u64 = 4 * 1024 * 1024 * 1024;
/// Предел одного файла, передаваемого через хранилище (как у Inbox).
pub const MAX_FILE: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub size: u64,
    pub chunks: Vec<String>,
}

pub fn valid(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn open(profile: &Path) -> Result<Self> {
        let root = profile.join("cas");
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }
    fn path(&self, hash: &str) -> Result<PathBuf> {
        ensure!(valid(hash), "Неверный хеш блока");
        Ok(self.root.join(&hash[..2]).join(hash))
    }
    pub fn has(&self, hash: &str) -> bool {
        self.path(hash).is_ok_and(|p| p.is_file())
    }
    pub fn missing(&self, hashes: &[String]) -> Result<Vec<String>> {
        ensure!(hashes.len() <= 1 << 16, "Слишком много блоков");
        let mut out = vec![];
        for h in hashes {
            ensure!(valid(h), "Неверный хеш блока");
            if !self.has(h) && !out.contains(h) {
                out.push(h.clone());
            }
        }
        Ok(out)
    }
    /// Кладёт блок, сверяя хеш с содержимым. Повтор того же блока — не ошибка.
    pub fn put(&self, hash: &str, data: &[u8]) -> Result<()> {
        let path = self.path(hash)?;
        ensure!(data.len() <= CHUNK, "Блок больше 4 МиБ");
        ensure!(
            format!("{:x}", Sha256::digest(data)) == hash,
            "Хеш блока не совпал с содержимым"
        );
        if path.is_file() {
            return touch(&path);
        }
        let dir = path.parent().context(crate::i18n::tr("Нет папки блока"))?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(data)?;
        match tmp.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(_) if path.is_file() => Ok(()), // параллельная запись того же блока
            Err(e) => Err(e.error.into()),
        }
    }
    pub fn get(&self, hash: &str) -> Result<Vec<u8>> {
        let path = self.path(hash)?;
        let data = fs::read(&path).context(crate::i18n::tr("Блока нет в хранилище"))?;
        // Повреждённый блок не раздаём: удаляем, чтобы его перекачали.
        if format!("{:x}", Sha256::digest(&data)) != hash {
            let _ = fs::remove_file(&path);
            anyhow::bail!("Блок повреждён и удалён");
        }
        touch(&path)?;
        Ok(data)
    }
    /// Режет локальный файл на блоки и кладёт их в хранилище.
    pub fn ingest(&self, file: &Path) -> Result<Manifest> {
        let mut f = File::open(file)?;
        let size = f.metadata()?.len();
        ensure!(size <= MAX_FILE, "Файл больше 64 ГиБ");
        let mut chunks = vec![];
        let mut buf = vec![0; CHUNK];
        loop {
            let n = fill(&mut f, &mut buf)?;
            if n == 0 {
                break;
            }
            let hash = format!("{:x}", Sha256::digest(&buf[..n]));
            self.put(&hash, &buf[..n])?;
            chunks.push(hash);
        }
        self.gc(QUOTA, &chunks)?;
        Ok(Manifest { size, chunks })
    }
    /// Собирает файл по манифесту; файл назначения не должен существовать.
    pub fn assemble(&self, m: &Manifest, dst: &str) -> Result<u64> {
        ensure!(m.size <= MAX_FILE, "Файл больше 64 ГиБ");
        let expected = m.size.div_ceil(CHUNK as u64);
        ensure!(
            m.chunks.len() as u64 == expected,
            "Манифест не совпадает с размером"
        );
        let missing = self.missing(&m.chunks)?;
        ensure!(missing.is_empty(), "Не хватает блоков: {}", missing.len());
        let p = checked(dst)?;
        ensure!(!p.try_exists()?, "Файл уже существует");
        let mut out =
            tempfile::NamedTempFile::new_in(p.parent().context(crate::i18n::tr("Нет папки"))?)?;
        let mut written = 0u64;
        for (i, h) in m.chunks.iter().enumerate() {
            let data = self.get(h)?;
            let last = i + 1 == m.chunks.len();
            ensure!(
                data.len() == CHUNK || (last && !data.is_empty()),
                "Неверный размер блока"
            );
            out.write_all(&data)?;
            written += data.len() as u64;
        }
        ensure!(written == m.size, "Размер собранного файла не совпал");
        out.as_file().sync_all()?;
        out.persist_noclobber(p)?;
        Ok(written)
    }
    /// Вытесняет самые давно использованные блоки сверх квоты, кроме `keep`.
    pub fn gc(&self, quota: u64, keep: &[String]) -> Result<u64> {
        let mut all = vec![];
        let mut total = 0;
        for dir in fs::read_dir(&self.root)? {
            let dir = dir?;
            if !dir.file_type()?.is_dir() {
                continue;
            }
            for e in fs::read_dir(dir.path())? {
                let e = e?;
                let meta = e.metadata()?;
                if !meta.is_file() {
                    continue;
                }
                total += meta.len();
                let name = e.file_name().to_string_lossy().into_owned();
                let at = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                all.push((at, meta.len(), name, e.path()));
            }
        }
        all.sort();
        let mut freed = 0;
        for (_, len, name, path) in all {
            if total - freed <= quota {
                break;
            }
            if keep.contains(&name) {
                continue;
            }
            if fs::remove_file(path).is_ok() {
                freed += len;
            }
        }
        Ok(freed)
    }
}

fn touch(path: &Path) -> Result<()> {
    File::options()
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now())?;
    Ok(())
}

fn fill(f: &mut File, buf: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

#[cfg(test)]
mod unit {
    use super::*;

    fn dir() -> tempfile::TempDir {
        let base = std::env::current_dir().unwrap().join("target");
        fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new()
            .prefix("cas-")
            .tempdir_in(base)
            .unwrap()
    }

    #[test]
    fn roundtrip_dedup_and_checks() -> Result<()> {
        let d = dir();
        let s = Store::open(d.path())?;
        let src = d.path().join("src.bin");
        let data: Vec<u8> = (0..(CHUNK * 2 + 123))
            .map(|i| (i * 7 % 251) as u8)
            .collect();
        fs::write(&src, &data)?;
        let m = s.ingest(&src)?;
        assert_eq!(m.size, data.len() as u64);
        assert_eq!(m.chunks.len(), 3);
        assert!(s.missing(&m.chunks)?.is_empty());
        let dst = d.path().join("dst.bin").display().to_string();
        assert_eq!(s.assemble(&m, &dst)?, m.size);
        assert_eq!(fs::read(&dst)?, data);
        assert!(s.assemble(&m, &dst).is_err(), "перезапись запрещена");
        // повтор ingest ничего не добавляет
        assert_eq!(s.ingest(&src)?, m);
        // неверный хеш и путь
        assert!(s.put(&m.chunks[0], b"other").is_err());
        assert!(s.put("../x", b"").is_err());
        assert!(!valid(&"A".repeat(64)));
        // повреждённый блок удаляется и считается недостающим
        fs::write(s.path(&m.chunks[1])?, b"broken")?;
        assert!(s.get(&m.chunks[1]).is_err());
        assert_eq!(s.missing(&m.chunks)?, vec![m.chunks[1].clone()]);
        // манифест с подменённым размером
        let bad = Manifest {
            size: 1,
            chunks: m.chunks.clone(),
        };
        assert!(
            s.assemble(&bad, &d.path().join("x.bin").display().to_string())
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn gc_keeps_quota_and_pinned() -> Result<()> {
        let d = dir();
        let s = Store::open(d.path())?;
        let mut hashes = vec![];
        for i in 0..4u8 {
            let data = vec![i; 1000];
            let h = format!("{:x}", Sha256::digest(&data));
            s.put(&h, &data)?;
            hashes.push(h);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let freed = s.gc(2000, &hashes[..1])?;
        assert_eq!(freed, 2000);
        assert!(s.has(&hashes[0]), "закреплённый блок остаётся");
        assert!(!s.has(&hashes[1]) && !s.has(&hashes[2]));
        assert!(s.has(&hashes[3]));
        Ok(())
    }
}
