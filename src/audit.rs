//! Журнал `audit.log` с предельным размером: прежние части остаются рядом под именами
//! `audit.1.log` и `audit.2.log`, более старые удаляются.
use anyhow::Result;
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

const LIMIT: u64 = 8 * 1024 * 1024;
/// Предел одной записи. Текст запроса выбирает другой ПК: длинными строками он вытеснил бы
/// из журнала всё остальное.
const LINE: usize = 1024;
/// Незнакомый адрес попадает в журнал не чаще раза в `PAUSE`, все вместе — не больше
/// `STRANGERS` раз за это время: иначе журнал вытеснили бы короткие запросы.
const PAUSE: Duration = Duration::from_secs(10);
const STRANGERS: usize = 32;

/// Обрезает длинную запись и дописывает её полный размер.
pub fn clip(msg: &str) -> Cow<'_, str> {
    if msg.len() <= LINE {
        return msg.into();
    }
    let kept = &msg[..msg.floor_char_boundary(LINE)];
    let full = crate::i18n::trs(format!("… (всего {} байт)", msg.len()));
    format!("{kept}{full}").into()
}

/// Когда о каком адресе без сопряжения была запись.
#[derive(Default)]
pub struct Strangers(Mutex<HashMap<Ipv4Addr, Instant>>);
impl Strangers {
    pub fn allows(&self, ip: Ipv4Addr) -> bool {
        let mut seen = self.0.lock().unwrap();
        seen.retain(|_, at| at.elapsed() < PAUSE);
        if seen.len() >= STRANGERS || seen.contains_key(&ip) {
            return false;
        }
        seen.insert(ip, Instant::now());
        true
    }
}

pub struct Log {
    dir: PathBuf,
    file: File,
    size: u64,
    limit: u64,
}
impl Log {
    pub fn open(dir: &Path) -> Result<Self> {
        Self::with_limit(dir, LIMIT)
    }
    fn with_limit(dir: &Path, limit: u64) -> Result<Self> {
        let file = open(dir)?;
        Ok(Self {
            dir: dir.to_owned(),
            size: file.metadata()?.len(),
            file,
            limit,
        })
    }
    pub fn line(&mut self, line: &str) -> Result<()> {
        if self.size >= self.limit {
            self.rotate();
        }
        writeln!(self.file, "{line}")?;
        self.size += line.len() as u64 + 1;
        Ok(())
    }
    /// Если журнал держит другая программа, запись продолжается в прежний файл, а
    /// следующая попытка будет ещё через `limit`: терять записи нельзя.
    fn rotate(&mut self) {
        self.size = 0;
        let part = |n: u8| self.dir.join(format!("audit.{n}.log"));
        let _ = fs::rename(part(1), part(2));
        if fs::rename(self.dir.join("audit.log"), part(1)).is_ok()
            && let Ok(file) = open(&self.dir)
        {
            self.file = file;
        }
    }
}
fn open(dir: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("audit.log"))?)
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn log_rotates_without_losing_recent_lines() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let read = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap_or_default();
        let mut log = Log::with_limit(dir.path(), 100)?;
        for i in 0..100 {
            log.line(&format!("строка {i:03}"))?;
        }
        let all = read("audit.2.log") + &read("audit.1.log") + &read("audit.log");
        let lines: Vec<&str> = all.lines().collect();
        assert_eq!(*lines.last().unwrap(), "строка 099");
        // Подряд идущие последние записи, без пропусков на стыках частей.
        for (line, i) in lines.iter().rev().zip((0..100).rev()) {
            assert_eq!(*line, format!("строка {i:03}"));
        }
        assert!(lines.len() > 10 && all.len() < 400, "{}", all.len());
        // Размер прежнего запуска учитывается.
        drop(log);
        let mut log = Log::with_limit(dir.path(), 1)?;
        log.line("новый запуск")?;
        assert_eq!(read("audit.log"), "новый запуск\n");
        Ok(())
    }

    #[test]
    fn long_line_is_cut_with_its_size() {
        assert_eq!(clip("строка"), "строка");
        let exact = "x".repeat(LINE);
        assert_eq!(clip(&exact), exact);
        // Граница предела попадает внутрь двухбайтовой буквы.
        let long = format!("x{}", "я".repeat(LINE));
        let cut = clip(&long);
        assert!(cut.len() < LINE + 64, "{}", cut.len());
        assert!(cut.starts_with("xяя") && cut.ends_with(&format!("(всего {} байт)", long.len())));
    }

    #[test]
    fn strangers_cannot_flood() {
        let log = Strangers::default();
        let ip = |n: u32| Ipv4Addr::from(0x0a00_0000 + n);
        assert!(log.allows(ip(1)));
        assert!(!log.allows(ip(1)));
        let more = (0..1000).filter(|n| log.allows(ip(100 + n))).count();
        assert_eq!(more, STRANGERS - 1);
    }
}
