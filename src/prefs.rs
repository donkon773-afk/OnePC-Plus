//! Program settings the owner can change in the «Настройки» tab.
//!
//! Stored as plain JSON in `profiles-plus\settings.json` next to the EXE. Keys,
//! pairings and permissions stay in the DPAPI store (`store.rs`); nothing here
//! is secret. Every value is clamped to a safe range when loaded or changed,
//! so a hand-edited file can't break the program. Until `load` is called the
//! defaults are used, which keeps tests independent of the user's file.

use serde::{Deserialize, Serialize};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Dark,
    Light,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    // Interface
    pub theme: Theme,
    /// Interface scale, 0.8–2.0.
    pub zoom: f32,

    // Network
    /// Default node port (TCP and UDP) for a new start and for «Добавить по адресу».
    pub port: u16,

    // Remote screen defaults
    pub video_fps: u32,
    pub video_mbps: u32,
    /// NVENC H.264 through FFmpeg on both PCs.
    pub video_hardware: bool,
    /// D3D11 window with NVENC and hardware decoding.
    pub video_native: bool,
    /// Force PrintWindow instead of WGC.
    pub video_print: bool,

    // Agent
    pub agent_max_steps: u32,
    /// An AI CLI that prints nothing for this long is stopped.
    pub cli_silence_minutes: u32,
    pub agent_read_limit_mib: u32,
    pub agent_output_limit_kib: u32,
    pub agent_web_limit_kib: u32,
    pub attach_limit_mib: u32,

    // Storage
    /// Content-addressed store (shared files cache) quota.
    pub cas_quota_gib: u32,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            theme: Theme::Dark,
            zoom: 1.1,
            port: 45331,
            video_fps: 60,
            video_mbps: 20,
            video_hardware: false,
            video_native: false,
            video_print: false,
            agent_max_steps: 24,
            cli_silence_minutes: 10,
            agent_read_limit_mib: 2,
            agent_output_limit_kib: 64,
            agent_web_limit_kib: 256,
            attach_limit_mib: 20,
            cas_quota_gib: 4,
        }
    }
}

pub const FPS_CHOICES: [u32; 4] = [30, 60, 120, 144];

impl Prefs {
    /// Bring every value into its allowed range.
    pub fn clamped(mut self) -> Self {
        if !self.zoom.is_finite() {
            self.zoom = 1.1;
        }
        self.zoom = self.zoom.clamp(0.8, 2.0);
        if self.port < 1024 {
            self.port = 45331;
        }
        if !FPS_CHOICES.contains(&self.video_fps) {
            self.video_fps = 60;
        }
        self.video_mbps = self.video_mbps.clamp(1, 120);
        self.agent_max_steps = self.agent_max_steps.clamp(4, 200);
        self.cli_silence_minutes = self.cli_silence_minutes.clamp(1, 240);
        self.agent_read_limit_mib = self.agent_read_limit_mib.clamp(1, 64);
        self.agent_output_limit_kib = self.agent_output_limit_kib.clamp(16, 4096);
        self.agent_web_limit_kib = self.agent_web_limit_kib.clamp(32, 8192);
        self.attach_limit_mib = self.attach_limit_mib.clamp(1, 200);
        self.cas_quota_gib = self.cas_quota_gib.clamp(1, 2048);
        self
    }

    pub fn cli_silence(&self) -> Duration {
        Duration::from_secs(u64::from(self.cli_silence_minutes) * 60)
    }
    pub fn read_limit(&self) -> usize {
        self.agent_read_limit_mib as usize * 1024 * 1024
    }
    pub fn output_limit(&self) -> usize {
        self.agent_output_limit_kib as usize * 1024
    }
    pub fn web_limit(&self) -> usize {
        self.agent_web_limit_kib as usize * 1024
    }
    pub fn attach_limit(&self) -> usize {
        self.attach_limit_mib as usize * 1024 * 1024
    }
    pub fn cas_quota(&self) -> u64 {
        u64::from(self.cas_quota_gib) * 1024 * 1024 * 1024
    }
}

fn cell() -> &'static RwLock<Prefs> {
    static CELL: OnceLock<RwLock<Prefs>> = OnceLock::new();
    CELL.get_or_init(|| RwLock::new(Prefs::default()))
}

pub fn path() -> Option<std::path::PathBuf> {
    Some(std::env::current_exe().ok()?.with_file_name("profiles-plus").join("settings.json"))
}

/// Current settings (a copy).
pub fn get() -> Prefs {
    cell().read().map(|p| p.clone()).unwrap_or_default()
}

/// Read the file once at start. A missing or broken file means defaults.
pub fn load() {
    let loaded = path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Prefs>(&s).ok())
        .unwrap_or_default()
        .clamped();
    if let Ok(mut p) = cell().write() {
        *p = loaded;
    }
}

/// Apply and save. Returns the value actually stored (after clamping).
pub fn set(next: Prefs) -> anyhow::Result<Prefs> {
    let next = next.clamped();
    if let Some(p) = path() {
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&p, serde_json::to_vec_pretty(&next)?)?;
    }
    if let Ok(mut p) = cell().write() {
        *p = next.clone();
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broken_values_are_clamped() {
        let p: Prefs = serde_json::from_str(r#"{"zoom": 9, "port": 80, "video_fps": 7, "agent_max_steps": 0}"#).unwrap();
        let p = p.clamped();
        assert_eq!((p.zoom, p.port, p.video_fps, p.agent_max_steps), (2.0, 45331, 60, 4));
        // missing keys take defaults
        assert_eq!(p.cas_quota_gib, 4);
    }

    #[test]
    fn defaults_match_the_old_constants() {
        let p = Prefs::default();
        assert_eq!(p.read_limit(), 2 * 1024 * 1024);
        assert_eq!(p.output_limit(), 64 * 1024);
        assert_eq!(p.web_limit(), 256 * 1024);
        assert_eq!(p.attach_limit(), 20 * 1024 * 1024);
        assert_eq!(p.cas_quota(), 4 * 1024 * 1024 * 1024);
        assert_eq!(p.cli_silence(), Duration::from_secs(600));
    }
}
