//! Профиль узла: VRAM всей видеокарты, батарея, полноэкранная игра, нагрев и
//! замеренная скорость по классам задач. Используется для автовыбора исполнителя
//! вместо старой формулы 0,65/0,35.
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// Замер скорости не чаще раза в сутки.
pub const SPEED_TTL_SECS: u64 = 24 * 60 * 60;
/// Референсные значения для нормировки скорости (типичный десктоп), чтобы
/// factor был около 1.0 на средней машине.
const REF_HASH_MBPS: f32 = 2000.;
const REF_COMPRESS_MBPS: f32 = 150.;

#[derive(Clone, Default, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Profile {
    /// VRAM по каждой видеокарте: занято / всего, байты.
    pub vram: Vec<Vram>,
    /// Батарея: None, если у узла нет батареи.
    pub battery: Option<Battery>,
    /// Идёт полноэкранное D3D-приложение (игра/презентация).
    pub fullscreen_game: bool,
    /// Нагрев, °C. None — нет данных (без драйвера и прав администратора
    /// Windows температуру публично не отдаёт).
    pub temperature_c: Option<f32>,
    /// Замеренная скорость по классам задач, с кэшем в профиле.
    pub speed: Speed,
}

#[derive(Clone, Default, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Vram {
    pub adapter: String,
    pub used: u64,
    pub total: u64,
}

#[derive(Clone, Default, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Battery {
    pub present: bool,
    pub percent: u8,
    pub ac_online: bool,
}

#[derive(Clone, Default, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Speed {
    pub hash_mbps: f32,
    pub compress_mbps: f32,
    /// Unix-секунды последнего замера; 0 — замера не было.
    pub measured_at: u64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Speed {
    /// Замер протух: пора мерить заново (не чаще раза в сутки по TTL).
    pub fn stale(&self) -> bool {
        self.measured_at == 0
            || now_secs().saturating_sub(self.measured_at) >= SPEED_TTL_SECS
    }
    /// 1.0, если замера нет (например, старый узел без профиля).
    pub fn factor(&self) -> f32 {
        if self.measured_at == 0 {
            return 1.;
        }
        let h = self.hash_mbps / REF_HASH_MBPS;
        let c = self.compress_mbps / REF_COMPRESS_MBPS;
        (0.5 * (h + c)).clamp(0.05, 8.)
    }
}

impl Profile {
    /// Узел можно выбирать исполнителем: не от батареи (без сети) и без
    /// полноэкранной игры.
    pub fn available(&self) -> bool {
        !self.fullscreen_game
            && !self
                .battery
                .as_ref()
                .is_some_and(|b| b.present && !b.ac_online)
    }
    /// Оценка узла для автовыбора. None — узел нельзя выбирать (батарея без
    /// сети или полноэкранная игра). Иначе: загрузка и свободная ОЗУ,
    /// умноженные на замеренную скорость.
    pub fn score(&self, load: f32, free_gib: f32) -> Option<f32> {
        if !self.available() {
            return None;
        }
        let idle = (1. - load.clamp(0., 100.) / 100.).max(0.);
        let ram = free_gib / (free_gib + 8.);
        Some((0.6 * idle + 0.4 * ram) * self.speed.factor())
    }
    /// Дешёвые поля профиля, безопасно опрашивать каждый такт.
    pub fn sample_cheap() -> Self {
        Self {
            vram: vram(),
            battery: battery(),
            fullscreen_game: fullscreen_game(),
            temperature_c: temperature(),
            speed: Speed::default(),
        }
    }
}

/// VRAM всей карты по каждому адаптеру DXGI: занято (CurrentUsage) и всего
/// (выделенная память адаптера).
fn vram() -> Vec<Vram> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, IDXGIAdapter3, IDXGIFactory1,
    };
    use windows::core::Interface;
    let mut out = vec![];
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return out;
    };
    for i in 0..16 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else {
            break;
        };
        let desc = unsafe { adapter.GetDesc1() };
        let (name, total) = match desc {
            Ok(d) => {
                let len = d
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(d.Description.len());
                (
                    String::from_utf16_lossy(&d.Description[..len]),
                    d.DedicatedVideoMemory as u64,
                )
            }
            Err(_) => (String::new(), 0),
        };
        let Ok(adapter3) = adapter.cast::<IDXGIAdapter3>() else {
            continue;
        };
        let mut info = windows::Win32::Graphics::Dxgi::DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let used = unsafe {
            adapter3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)
        }
        .map(|_| info.CurrentUsage)
        .unwrap_or(0);
        let budget = info.Budget;
        out.push(Vram {
            adapter: name,
            used,
            total: if total > 0 { total } else { budget },
        });
    }
    out
}

fn battery() -> Option<Battery> {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s) }.ok()?;
    // BatteryFlag 128 — батареи нет, 255 — неизвестно.
    let present = s.BatteryFlag != 128 && s.BatteryFlag != 255;
    Some(Battery {
        present,
        percent: if s.BatteryLifePercent == 255 {
            0
        } else {
            s.BatteryLifePercent
        },
        // ACLineStatus: 0 — от батареи, 1 — от сети, 255 — неизвестно (не считаем батареей).
        ac_online: s.ACLineStatus != 0,
    })
}

fn fullscreen_game() -> bool {
    use windows::Win32::UI::Shell::{
        QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
    };
    unsafe { SHQueryUserNotificationState() }
        .map(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN || s == QUNS_PRESENTATION_MODE)
        .unwrap_or(false)
}

/// Без драйвера (LibreHardwareMonitor и т.п.) и прав администратора Windows
/// температуру публичным API не отдаёт — честно «нет данных».
fn temperature() -> Option<f32> {
    None
}

/// Короткий замер по классам задач: CPU-хеш (SHA-256) и сжатие (deflate).
pub fn bench_speed() -> Speed {
    let hash_mbps = bench_hash();
    let compress_mbps = bench_compress();
    Speed {
        hash_mbps,
        compress_mbps,
        measured_at: now_secs(),
    }
}

fn bench_hash() -> f32 {
    use sha2::{Digest, Sha256};
    let chunk = vec![0xA5u8; 1024 * 1024];
    let total = 64u64 * 1024 * 1024;
    let start = Instant::now();
    let mut done = 0u64;
    while done < total {
        let _ = Sha256::digest(&chunk);
        done += chunk.len() as u64;
    }
    let secs = start.elapsed().as_secs_f32().max(0.001);
    total as f32 / 1048576. / secs
}

fn bench_compress() -> f32 {
    // Полусжимаемые данные: последовательный счётчик + шум.
    let mut data = vec![0u8; 16 * 1024 * 1024];
    let mut x: u32 = 0x12345678;
    for b in data.iter_mut() {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = ((x >> 16) as u8) / 4;
    }
    let start = Instant::now();
    let out = miniz_oxide::deflate::compress_to_vec(&data, 6);
    let secs = start.elapsed().as_secs_f32().max(0.001);
    let _ = out.len();
    data.len() as f32 / 1048576. / secs
}

fn speed_cache_path(dir: &Path) -> std::path::PathBuf {
    dir.join("node-profile.json")
}

/// Свежий кэш замера скорости из папки профиля; протухший или битый — как
/// отсутствие замера (вернёт `Speed::default()`, т.е. stale).
pub fn load_cached(dir: &Path) -> Speed {
    std::fs::read(speed_cache_path(dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Speed>(&bytes).ok())
        .filter(|s| !s.stale())
        .unwrap_or_default()
}

/// Best-effort сохранение замера в папку профиля (tmp + rename).
pub fn save(dir: &Path, s: &Speed) {
    if let Ok(bytes) = serde_json::to_vec_pretty(s) {
        let tmp = speed_cache_path(dir).with_extension("tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, speed_cache_path(dir));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::Stats;

    fn profile() -> Profile {
        Profile::default()
    }

    #[test]
    fn score_battery_without_ac_blocks() {
        let mut p = profile();
        p.battery = Some(Battery {
            present: true,
            percent: 40,
            ac_online: false,
        });
        assert!(!p.available());
        assert_eq!(p.score(10., 8.), None);
    }

    #[test]
    fn score_battery_on_ac_ok() {
        let mut p = profile();
        p.battery = Some(Battery {
            present: true,
            percent: 40,
            ac_online: true,
        });
        assert!(p.available());
        assert!(p.score(10., 8.).is_some());
    }

    #[test]
    fn score_fullscreen_game_blocks() {
        let mut p = profile();
        p.fullscreen_game = true;
        assert!(!p.available());
        assert_eq!(p.score(0., 16.), None);
    }

    #[test]
    fn score_decreases_with_load_and_grows_with_ram() {
        let p = profile();
        let low = p.score(0., 16.).unwrap();
        let high = p.score(90., 16.).unwrap();
        assert!(low > high);
        let more_ram = p.score(10., 32.).unwrap();
        let less_ram = p.score(10., 1.).unwrap();
        assert!(more_ram > less_ram);
    }

    #[test]
    fn score_uses_measured_speed() {
        let mut p = profile();
        p.speed = Speed {
            hash_mbps: REF_HASH_MBPS * 2.,
            compress_mbps: REF_COMPRESS_MBPS * 2.,
            measured_at: now_secs(),
        };
        let fast = p.score(50., 8.).unwrap();
        let plain = profile().score(50., 8.).unwrap();
        assert!(fast > plain * 1.5, "{fast} vs {plain}");
    }

    #[test]
    fn speed_factor_neutral_without_measurement() {
        assert_eq!(Speed::default().factor(), 1.);
    }

    #[test]
    fn old_node_stats_without_profile_field() {
        // Снимок старого узла: JSON без поля profile должен десериализоваться.
        let s = Stats::default();
        let mut v = serde_json::to_value(&s).unwrap();
        v.as_object_mut().unwrap().remove("profile");
        let back: Stats = serde_json::from_value(v).unwrap();
        assert!(back.profile.available());
        assert_eq!(back.profile.speed.factor(), 1.);
        // Круговой проход с новым полем.
        let s = Stats {
            profile: Profile {
                fullscreen_game: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let back: Stats = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(back.profile.fullscreen_game);
        assert!(!back.profile.available());
    }

    #[test]
    fn measure_local() {
        let p = Profile::sample_cheap();
        let s = bench_speed();
        println!("VRAM: {:?}", p.vram);
        println!("BATTERY: {:?}", p.battery);
        println!("FULLSCREEN_GAME: {}", p.fullscreen_game);
        println!("TEMP_C: {:?}", p.temperature_c);
        println!(
            "SPEED: hash {:.0} MB/s · compress {:.0} MB/s · factor {:.3}",
            s.hash_mbps,
            s.compress_mbps,
            s.factor()
        );
    }

    #[test]
    fn speed_cache_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = Speed {
            hash_mbps: 123.,
            compress_mbps: 45.,
            measured_at: now_secs(),
        };
        save(dir.path(), &fresh);
        let got = load_cached(dir.path());
        assert_eq!(got.hash_mbps, 123.);
        assert!(!got.stale());
        // Протухший кэш не подхватывается.
        save(
            dir.path(),
            &Speed {
                measured_at: 1,
                ..Default::default()
            },
        );
        assert!(load_cached(dir.path()).stale());
        // Битый файл — как отсутствие кэша.
        std::fs::write(speed_cache_path(dir.path()), b"nope").unwrap();
        assert!(load_cached(dir.path()).stale());
    }

    #[test]
    fn sample_reads_probe_without_bench() {
        use crate::metrics::Meter;
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let fresh = Speed {
            hash_mbps: 1.,
            compress_mbps: 1.,
            measured_at: now_secs(),
        };
        save(dir.path(), &fresh);
        let probe = Arc::new(Mutex::new(load_cached(dir.path())));
        let mut meter = Meter::new(probe);
        let t = Instant::now();
        let s = meter.sample();
        // sample() не ждёт замер: читает готовый результат из общего кэша.
        assert!(t.elapsed().as_secs() < 2, "sample() заблокирован замером");
        assert_eq!(s.profile.speed.measured_at, fresh.measured_at);
        assert_eq!(s.profile.speed.hash_mbps, 1.);
    }
}
