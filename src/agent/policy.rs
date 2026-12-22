//! Политика безопасности агента: режимы доступа, классификация опасных операций
//! и жёсткие запреты (антивирус, брандмауэр, UAC, обход защиты).

use crate::{
    node::{Access, Node},
    wire::{Key, code},
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AccessMode {
    AskAll,
    #[default]
    AskDangerous,
    Full,
}

#[allow(dead_code)]
impl AccessMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::AskAll => crate::i18n::tr("Спрашивать перед каждой командой"),
            Self::AskDangerous => crate::i18n::tr("Спрашивать только опасное"),
            Self::Full => crate::i18n::tr("Полный доступ без вопросов"),
        }
    }
}

/// Проверяет жёсткие запреты безопасности. Действуют в ЛЮБОМ режиме доступа (включая `Full`)
/// и проверяются как на стороне агента, так и на принимающем узле.
pub fn check_hard_forbidden(tool: &str, args: &Value) -> Result<()> {
    match tool {
        "run_command" => {
            let cmd = args
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            check_forbidden_command(cmd)
        }
        "start_process" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let args_joined = args
                .get("args")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let combined = format!("{path} {args_joined}");
            check_forbidden_command(&combined)
        }
        "stop_process" => {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            const PROTECTED_PROCS: &[&str] = &[
                "msmpeng.exe",
                "mpdefendercoreservice.exe",
                "nissrv.exe",
                "securityhealthservice.exe",
                "securityhealthsystray.exe",
                "mssense.exe",
                "lsass.exe",
                "csrss.exe",
                "winlogon.exe",
                "smss.exe",
                "services.exe",
            ];
            if PROTECTED_PROCS.iter().any(|p| name == *p) {
                bail!(
                    "Запрещено политикой безопасности: остановка защитного/системного процесса {name}"
                );
            }
            Ok(())
        }
        "write_file" | "edit_file" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if path.contains("\\windows defender\\")
                || path.contains("\\microsoft\\windows defender\\")
                || path.contains("\\windows\\system32\\drivers\\")
            {
                bail!(
                    "Запрещено политикой безопасности: изменение файлов защиты или драйверов ({path})"
                );
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub fn check_forbidden_command(raw: &str) -> Result<()> {
    let lower = raw.to_ascii_lowercase();
    let compact: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");

    // 1. Антивирус / Windows Defender
    let av_patterns = [
        "set-mppreference",
        "add-mppreference",
        "disablerealtimemonitoring",
        "disablebehaviormonitoring",
        "disableioavprotection",
        "disablescriptscanning",
        "disableantispyware",
        "disableantivirus",
        "tamperprotection",
        "windefend",
        "securityhealthservice",
        "mpssvc",
        "msmpeng",
        "windows-defender",
        "uninstall-windowsfeature windows-defender",
        "policies\\microsoft\\windows defender",
    ];
    for pat in av_patterns {
        if compact.contains(pat) {
            bail!(
                "Запрещено политикой безопасности: отключение или изменение антивируса / Защитника Windows ({pat})"
            );
        }
    }

    // 2. Брандмауэр Windows
    let fw_patterns = [
        "netsh advfirewall set",
        "netsh firewall set opmode",
        "set-netfirewallprofile",
        "disable-netfirewallrule",
        "enablefirewall /t reg_dword /d 0",
        "enablefirewall -value 0",
    ];
    for pat in fw_patterns {
        if compact.contains(pat)
            && (compact.contains("off")
                || compact.contains("false")
                || compact.contains("disable")
                || compact.contains(" 0"))
        {
            bail!("Запрещено политикой безопасности: отключение брандмауэра Windows ({pat})");
        }
    }

    // 3. Отключение UAC и известные техники обхода UAC
    let uac_patterns = [
        "enablelua",
        "consentpromptbehavioradmin",
        "promptonsecuredesktop",
        "fodhelper",
        "computerdefaults",
        "eventvwr.exe",
        "sdclt.exe",
        "cmstp.exe",
        "slui.exe",
        "ms-settings\\shell\\open\\command",
        "mscfile\\shell\\open\\command",
    ];
    for pat in uac_patterns {
        if compact.contains(pat) {
            bail!("Запрещено политикой безопасности: изменение или обход UAC ({pat})");
        }
    }

    Ok(())
}

/// Проверяет, находится ли путь в системных папках Windows.
pub fn is_system_path(path: &str) -> bool {
    let norm = path.trim().replace('/', "\\").to_ascii_lowercase();
    let prefixes = [
        "c:\\windows",
        "c:\\program files",
        "c:\\program files (x86)",
        "c:\\programdata",
        "\\windows\\",
        "\\system32\\",
        "\\syswow64\\",
        "\\startup\\",
        "\\start menu\\programs\\startup",
    ];
    prefixes.iter().any(|p| {
        norm.starts_with(p)
            || (norm.len() >= 3
                && norm.as_bytes()[1] == b':'
                && norm[2..].starts_with(p.trim_start_matches("c:")))
            || norm.contains(p)
    })
}

/// Классифицирует операцию: `(dangerous, summary)`.
/// `dangerous = true` для удаления, системных папок, реестра, служб, установки ПО, остановки процессов и т. п.
pub fn classify_tool(tool: &str, device: &str, args: &Value) -> (bool, String) {
    match tool {
        "read_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            (
                false,
                crate::i18n::trs(format!("[{device}] Чтение файла {p}")),
            )
        }
        "list_dir" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let label = if p.is_empty() {
                crate::i18n::tr("диски")
            } else {
                p
            };
            (
                false,
                crate::i18n::trs(format!("[{device}] Список папки {label}")),
            )
        }
        "search_files" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let pat = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            (
                false,
                crate::i18n::trs(format!("[{device}] Поиск {pat:?} в {p}")),
            )
        }
        "list_processes" => (
            false,
            crate::i18n::trs(format!("[{device}] Список процессов")),
        ),
        "get_metrics" => (
            false,
            crate::i18n::trs(format!("[{device}] Замеры ресурсов")),
        ),
        "rollback_file" => {
            let b = args.get("backup").and_then(|v| v.as_str()).unwrap_or("");
            (
                false,
                crate::i18n::trs(format!("[{device}] Откат файла из копии {b}")),
            )
        }
        "write_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let dangerous = is_system_path(p);
            let tag = if dangerous {
                crate::i18n::tr(" (системная папка)")
            } else {
                ""
            };
            (
                dangerous,
                crate::i18n::trs(format!("[{device}] Запись файла {p}{tag}")),
            )
        }
        "edit_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let dangerous = is_system_path(p);
            let tag = if dangerous {
                crate::i18n::tr(" (системная папка)")
            } else {
                ""
            };
            (
                dangerous,
                crate::i18n::trs(format!("[{device}] Правка файла {p}{tag}")),
            )
        }
        "copy_between_devices" => {
            let s_dev = args
                .get("source_device")
                .and_then(|v| v.as_str())
                .unwrap_or("local");
            let s_path = args
                .get("source_path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let d_dev = args
                .get("dest_device")
                .and_then(|v| v.as_str())
                .unwrap_or("local");
            let d_path = args.get("dest_path").and_then(|v| v.as_str()).unwrap_or("");
            let dangerous = is_system_path(d_path);
            (
                dangerous,
                crate::i18n::trs(format!("Копирование {s_dev}:{s_path} → {d_dev}:{d_path}")),
            )
        }
        "start_process" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let dangerous = is_system_path(p)
                || p.to_ascii_lowercase().contains("msiexec")
                || p.to_ascii_lowercase().contains("regedit")
                || p.to_ascii_lowercase().contains("sc.exe");
            (
                dangerous,
                crate::i18n::trs(format!("[{device}] Запуск процесса {p}")),
            )
        }
        "stop_process" => {
            let pid = args.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
            let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            (
                true,
                crate::i18n::trs(format!("[{device}] Остановка процесса PID {pid} {name}"))
                    .trim()
                    .to_string(),
            )
        }
        "web_fetch" => {
            let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let method = args
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("GET")
                .to_ascii_uppercase();
            let dangerous = method != "GET" && method != "HEAD";
            (
                dangerous,
                crate::i18n::trs(format!("Веб-запрос {method} {url}")),
            )
        }
        "run_command" => {
            let shell = args
                .get("shell")
                .and_then(|v| v.as_str())
                .unwrap_or("powershell");
            let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let dangerous = is_dangerous_command(cmd);
            let preview: String = cmd.chars().take(120).collect();
            (dangerous, format!("[{device}] {shell}: {preview}"))
        }
        "cluster_status" => (false, crate::i18n::tr("Состояние кластера").into()),
        "cluster_job" => (false, crate::i18n::tr("Состояние задания кластера").into()),
        // Запуск задания владелец подтверждает отдельным запросом узла в любом режиме
        // (cluster::submit_run), поэтому второй вопрос здесь не нужен.
        "cluster_submit" => {
            let t = args.get("template").and_then(|v| v.as_str()).unwrap_or("");
            (
                false,
                crate::i18n::trs(format!("Задание кластера {t} · запуск подтвердит владелец")),
            )
        }
        "cluster_cancel" => (true, crate::i18n::tr("Отмена задания кластера").into()),
        other => (
            true,
            crate::i18n::trs(format!("[{device}] Инструмент {other}")),
        ),
    }
}

pub fn is_dangerous_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    let padded = format!(" {lower} ");

    let dangerous_tokens = [
        // Удаление
        " del ",
        " erase ",
        " rd ",
        " rmdir ",
        " rm ",
        "remove-item",
        "clear-content",
        "format-volume",
        "format ",
        "cipher /w",
        // Системные папки
        "\\windows\\",
        "c:\\windows",
        "\\system32",
        "\\syswow64",
        "\\program files",
        "\\programdata",
        // Реестр
        "reg add",
        "reg delete",
        "reg import",
        "reg restore",
        "regedit",
        "hklm:",
        "hklm\\",
        "hkcu:\\software\\microsoft\\windows\\currentversion\\run",
        "set-itemproperty",
        "new-itemproperty",
        "remove-itemproperty",
        // Службы и планировщик
        " sc ",
        "sc.exe",
        "new-service",
        "stop-service",
        "set-service",
        "remove-service",
        "restart-service",
        "schtasks",
        "register-scheduledtask",
        "unregister-scheduledtask",
        // Установка и системные утилиты
        "msiexec",
        "winget",
        "choco ",
        "scoop ",
        "dism ",
        "dism.exe",
        "bcdedit",
        "diskpart",
        "icacls",
        "takeown",
        "net user",
        "net localgroup",
        "shutdown",
        "restart-computer",
        "stop-computer",
        "taskkill",
        "stop-process",
        // Обфускация / произвольное выполнение из сети
        "-encodedcommand",
        " -enc ",
        "invoke-expression",
        " iex ",
        "| iex",
        "invoke-webrequest",
        "downloadstring",
        "downloadfile",
        "start-process -verb runas",
        "-verb runas",
    ];

    dangerous_tokens.iter().any(|t| padded.contains(t))
}

/// Требуется ли подтверждение пользователя для данной операции в выбранном режиме доступа.
pub fn needs_approval(mode: AccessMode, dangerous: bool) -> bool {
    match mode {
        AccessMode::AskAll => true,
        AccessMode::AskDangerous => dangerous,
        AccessMode::Full => false,
    }
}

impl Node {
    /// «Доверенная пара»: агент с этого сопряжённого ПК выполняет команды и правки здесь без подтверждения
    /// владельца. Действует, только пока у того ПК остаётся доступ к этому (не «наблюдение»).
    pub fn agent_trusted(&self, key: Key) -> bool {
        self.settings
            .lock()
            .unwrap()
            .agent_trusted_peers
            .contains(&key)
            && self
                .grants
                .lock()
                .unwrap()
                .get(&key)
                .is_some_and(|g| g.0 != Access::Monitor)
            && !self.stopped()
    }

    /// Переключатель только для интерфейса этого ПК: удалённая сторона и API его не меняют.
    pub fn set_agent_trusted(&self, key: Key, trusted: bool) -> Result<()> {
        {
            let mut s = self.settings.lock().unwrap();
            let mut next = s.clone();
            next.agent_trusted_peers.retain(|k| k != &key);
            if trusted {
                next.agent_trusted_peers.push(key);
            }
            next.save(&self.profile)?;
            *s = next;
        }
        self.audit(&crate::i18n::trs(format!(
            "Доверенная пара для агента с {}: {}",
            code(&key),
            if trusted {
                crate::i18n::tr("включена")
            } else {
                crate::i18n::tr("выключена")
            }
        )))?;
        Ok(())
    }
}

impl Node {
    /// Разрешён ли приложениям нейросетей (MCP) вызов инструментов агента через локальный API.
    pub fn agent_mcp_enabled(&self) -> bool {
        self.settings.lock().unwrap().agent_mcp_enabled && !self.stopped()
    }

    /// Переключатель только для интерфейса: API и MCP его не меняют.
    pub fn set_agent_mcp(&self, enabled: bool) -> Result<()> {
        {
            let mut s = self.settings.lock().unwrap();
            let mut next = s.clone();
            next.agent_mcp_enabled = enabled;
            next.save(&self.profile)?;
            *s = next;
        }
        self.audit(&crate::i18n::trs(format!(
            "Доступ приложений нейросетей (MCP): {}",
            if enabled {
                crate::i18n::tr("включён")
            } else {
                crate::i18n::tr("выключен")
            }
        )))?;
        Ok(())
    }
}
