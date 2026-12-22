//! Инструменты агента с параметром `device`, локальное/удалённое выполнение через RPC OnePC,
//! резервные копии до изменения и откат правок, описание среды OnePC для модели.

use crate::{
    actions::{Reply, Request, checked},
    agent::{
        http::{CancelToken, HttpRequest, send_bytes},
        policy::check_forbidden_command,
    },
    metrics::{self, Stats},
    node::{Node, Peer},
    tree,
    wire::{Addr, code},
};
use anyhow::{Context, Result, bail, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::c_void,
    fs,
    io::{Read, Write},
    os::windows::{io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// --- Windows Job Object FFI для надёжного завершения дерева процессов по «Стоп» ---

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(
        h_job: *mut c_void,
        job_object_information_class: u32,
        lp_job_object_information: *const c_void,
        cb_job_object_information_length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
    fn TerminateJobObject(h_job: *mut c_void, u_exit_code: u32) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
}

pub(crate) struct ProcessJob(*mut c_void);

unsafe impl Send for ProcessJob {}

impl ProcessJob {
    pub(crate) fn create_kill_on_close() -> Option<Self> {
        unsafe {
            let h = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if h.is_null() {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                h,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&info as *const JobObjectExtendedLimitInformation).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                CloseHandle(h);
                return None;
            }
            Some(Self(h))
        }
    }

    pub(crate) fn assign(&self, child: &std::process::Child) {
        unsafe {
            let _ = AssignProcessToJobObject(self.0, child.as_raw_handle().cast());
        }
    }

    pub(crate) fn terminate(&self) {
        unsafe {
            let _ = TerminateJobObject(self.0, 1);
        }
    }
}

impl Drop for ProcessJob {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// Описание JSON-схемы всех инструментов агента для LLM.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

pub fn tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "run_command",
            description: crate::i18n::tr(
                "Выполнить команду PowerShell или cmd на выбранном устройстве OnePC и вернуть код выхода, stdout и stderr.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Имя, адрес или код устройства OnePC; \"local\" (по умолчанию) — этот ПК." },
                    "shell": { "type": "string", "enum": ["powershell", "cmd"], "description": "Оболочка: powershell (по умолчанию) или cmd." },
                    "command": { "type": "string", "description": "Текст команды для выполнения." },
                    "cwd": { "type": "string", "description": "Необязательная рабочая папка (полный путь с буквой диска)." },
                    "timeout_sec": { "type": "integer", "description": "Таймаут в секундах (по умолчанию 60, максимум 300)." }
                },
                "required": ["command"]
            }),
        },
        ToolSpec {
            name: "read_file",
            description: crate::i18n::tr(
                "Прочитать текстовый файл на выбранном устройстве OnePC (с необязательным диапазоном строк).",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." },
                    "path": { "type": "string", "description": "Полный локальный путь файла на устройстве (например C:\\work\\notes.txt)." },
                    "offset_lines": { "type": "integer", "description": "Начальная строка (с 1)." },
                    "limit_lines": { "type": "integer", "description": "Максимум строк для возврата." }
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "write_file",
            description: crate::i18n::tr(
                "Создать или перезаписать файл на выбранном устройстве OnePC. Перед изменением автоматически сохраняется резервная копия для отката.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." },
                    "path": { "type": "string", "description": "Полный путь файла." },
                    "content": { "type": "string", "description": "Полное содержимое файла." },
                    "overwrite": { "type": "boolean", "description": "Разрешить перезапись существующего файла (по умолчанию true)." }
                },
                "required": ["path", "content"]
            }),
        },
        ToolSpec {
            name: "edit_file",
            description: crate::i18n::tr(
                "Точечно отредактировать файл на выбранном устройстве OnePC (замена фрагмента old_text на new_text). Перед правкой автоматически создаётся резервная копия для отката.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." },
                    "path": { "type": "string", "description": "Полный путь файла." },
                    "old_text": { "type": "string", "description": "Точный фрагмент текста для замены." },
                    "new_text": { "type": "string", "description": "Новый текст." },
                    "replace_all": { "type": "boolean", "description": "Заменить все вхождения (по умолчанию false — требуется ровно одно совпадение)." }
                },
                "required": ["path", "old_text", "new_text"]
            }),
        },
        ToolSpec {
            name: "list_dir",
            description: crate::i18n::tr(
                "Показать список файлов и папок (или список дисков при пустом path) на выбранном устройстве OnePC.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." },
                    "path": { "type": "string", "description": "Полный путь к папке или пустая строка для списка дисков." }
                }
            }),
        },
        ToolSpec {
            name: "search_files",
            description: crate::i18n::tr(
                "Поиск по именам файлов и тексту внутри файлов в указанной папке на выбранном устройстве OnePC.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." },
                    "path": { "type": "string", "description": "Корневая папка поиска." },
                    "pattern": { "type": "string", "description": "Подстрока для поиска в тексте или имени файла (без учёта регистра)." },
                    "name_glob": { "type": "string", "description": "Необязательный фильтр по расширению/подстроке имени (например .rs или *.txt)." },
                    "max_results": { "type": "integer", "description": "Максимум результатов (по умолчанию 50, предел 200)." }
                },
                "required": ["path", "pattern"]
            }),
        },
        ToolSpec {
            name: "list_processes",
            description: crate::i18n::tr(
                "Получить список запущенных процессов на выбранном устройстве OnePC.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." },
                    "filter": { "type": "string", "description": "Необязательный фильтр по имени процесса." }
                }
            }),
        },
        ToolSpec {
            name: "start_process",
            description: crate::i18n::tr(
                "Запустить исполняемый файл (.exe) на выбранном устройстве OnePC (без обхода UAC).",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." },
                    "path": { "type": "string", "description": "Полный путь к EXE-файлу." },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "Аргументы запуска." }
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "stop_process",
            description: crate::i18n::tr("Завершить процесс по PID на выбранном устройстве OnePC."),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." },
                    "pid": { "type": "integer", "description": "PID процесса." },
                    "name": { "type": "string", "description": "Имя процесса (опционально, подтягивается автоматически)." },
                    "start_time": { "type": "integer", "description": "Время старта процесса (опционально)." }
                },
                "required": ["pid"]
            }),
        },
        ToolSpec {
            name: "copy_between_devices",
            description: crate::i18n::tr(
                "Скопировать файл или папку между устройствами OnePC (через tree::transfer и хранилище по содержимому CAS).",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "source_device": { "type": "string", "description": "Устройство-источник (\"local\" или имя/адрес/код)." },
                    "source_path": { "type": "string", "description": "Полный путь источника." },
                    "dest_device": { "type": "string", "description": "Устройство-получатель (\"local\" или имя/адрес/код)." },
                    "dest_path": { "type": "string", "description": "Полный путь назначения (файл не должен существовать)." },
                    "folder": { "type": "boolean", "description": "true если копируется папка (по умолчанию false)." }
                },
                "required": ["source_device", "source_path", "dest_device", "dest_path"]
            }),
        },
        ToolSpec {
            name: "web_fetch",
            description: crate::i18n::tr(
                "Выполнить HTTP/HTTPS-запрос (только если веб-запросы разрешены в настройках профиля/сессии).",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Полный URL (http:// или https://)." },
                    "method": { "type": "string", "enum": ["GET", "POST", "HEAD"], "description": "HTTP-метод (по умолчанию GET)." },
                    "body": { "type": "string", "description": "Необязательное тело запроса." }
                },
                "required": ["url"]
            }),
        },
        ToolSpec {
            name: "get_metrics",
            description: crate::i18n::tr(
                "Получить текущие замеры ресурсов (CPU, RAM, диски, GPU, сеть) на выбранном устройстве OnePC.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." }
                }
            }),
        },
        ToolSpec {
            name: "rollback_file",
            description: crate::i18n::tr(
                "Откатить файл к резервной копии, созданной ранее инструментом write_file или edit_file.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Устройство OnePC (\"local\" по умолчанию)." },
                    "backup": { "type": "string", "description": "Идентификатор резервной копии из события FileChanged." }
                },
                "required": ["backup"]
            }),
        },
        ToolSpec {
            name: "cluster_status",
            description: crate::i18n::tr(
                "Кластер OnePC: ПК, каналы между ними, шаблоны программ и задания. Вызови перед cluster_submit.",
            ),
            parameters: json!({ "type": "object", "properties": {} }),
        },
        ToolSpec {
            name: "cluster_submit",
            description: crate::i18n::tr(
                "Раздать работу внешней программы нескольким ПК: каждый файл, кадр или группа тестов целиком считается на одном ПК. Запуск подтверждает владелец. Одну программу на несколько ПК разделить нельзя.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Название задания." },
                    "template": { "type": "string", "description": "Имя шаблона из cluster_status." },
                    "tool": { "type": "object", "description": "Собственный шаблон вместо template: id, program, args ({in} {out} {i} {n}), ext, input (file, folder или none), capture, params. Работает там, где он разрешён." },
                    "inputs": { "type": "array", "items": { "type": "string" }, "description": "Полные пути файлов или папок этого ПК; в конце пути можно * и ?." },
                    "count": { "type": "integer", "description": "Число частей по номерам (кадры, группы тестов); 0 — по одной части на вход." },
                    "first": { "type": "integer", "description": "Первый номер (по умолчанию 1)." },
                    "out_dir": { "type": "string", "description": "Папка результатов на этом ПК." },
                    "params": { "type": "object", "description": "Настройки шаблона." },
                    "needs": { "type": "object", "description": "Требования к ПК: cores, ram_gib, vram_gib." },
                    "timeout_sec": { "type": "integer", "description": "Предел времени одной части." },
                    "retries": { "type": "integer", "description": "Повторов части при ошибке (по умолчанию 2)." },
                    "devices": { "type": "array", "items": { "type": "string" }, "description": "Имена или коды ПК; \"local\" — этот; пусто — все." },
                    "budget_mib": { "type": "integer", "description": "Предел передачи по сети; 0 — без предела." },
                    "duplicate": { "type": "boolean", "description": "Повторять затянувшуюся часть на свободном ПК (по умолчанию true)." },
                    "resume": { "type": "boolean", "description": "Пропустить части, результат которых уже есть." },
                    "ask": { "type": "boolean", "description": "Спросить владельцев ПК, где шаблон не разрешён заранее." }
                },
                "required": ["out_dir"]
            }),
        },
        ToolSpec {
            name: "cluster_job",
            description: crate::i18n::tr(
                "Состояние задания кластера: части по ПК, остаток времени, сравнение с одним лучшим ПК, сообщения и результаты. with_errors — у скольких частей программа сообщила об ошибке (например, упали тесты), unchecked — сколько готовых раньше результатов не проверено после resume: такое задание не успешно, даже если state = done.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Номер задания." },
                    "wait_sec": { "type": "integer", "description": "Подождать завершения не дольше стольких секунд (до 120)." }
                },
                "required": ["id"]
            }),
        },
        ToolSpec {
            name: "cluster_cancel",
            description: crate::i18n::tr(
                "Отменить задание кластера: программы останавливаются на всех ПК, готовые результаты остаются.",
            ),
            parameters: json!({
                "type": "object",
                "properties": { "id": { "type": "integer", "description": "Номер задания." } },
                "required": ["id"]
            }),
        },
    ]
}

/// Разрешает параметр `device` в `(метка_устройства, Option<Peer>)` (`None` = этот ПК).
pub fn resolve_device(node: &Node, raw: Option<&str>) -> Result<(String, Option<Peer>)> {
    let q = raw.unwrap_or("local").trim();
    if q.is_empty()
        || q.eq_ignore_ascii_case("local")
        || q.eq_ignore_ascii_case("self")
        || q.eq_ignore_ascii_case(&node.name)
        || q == code(&node.id.key())
        || q == node.id.current().to_string()
    {
        return Ok((format!("{} (local)", node.name), None));
    }

    let (_, outgoing) = node.known();
    if let Some(d) = outgoing.iter().find(|d| {
        d.name.eq_ignore_ascii_case(q)
            || code(&d.peer.key) == q
            || d.peer.addr.to_string() == q
            || d.peer.addr.ip().to_string() == q
    }) {
        return Ok((d.name.clone(), Some(d.peer)));
    }

    // Проверяем также входящие (если адрес совпадает) — но только среди сопряжённых
    let (incoming, _) = node.known();
    if let Some(d) = incoming.iter().find(|d| {
        d.name.eq_ignore_ascii_case(q) || code(&d.peer.key) == q || d.peer.addr.to_string() == q
    }) {
        return Ok((d.name.clone(), Some(d.peer)));
    }

    bail!("Устройство {q:?} не найдено среди подключённых устройств OnePC")
}

/// Строит описание среды OnePC (устройства, ОС, диски, ресурсы) для системного промпта модели.
pub fn describe_environment(node: &Node) -> String {
    let os = sysinfo::System::long_os_version().unwrap_or_else(|_| "Windows".into());
    let local_stats = node.stats.lock().unwrap().clone();
    let mut out = String::new();
    out.push_str(crate::i18n::tr(
        "Среда OnePC Plus (доступные устройства):\n",
    ));
    out.push_str(&crate::i18n::trs(format!(
        "- Устройство \"local\" (имя: {}, код: {}, адрес: {}): ОС={}, {}\n",
        node.name,
        code(&node.id.key()),
        node.id.current(),
        os,
        format_stats_short(&local_stats)
    )));

    let (_, outgoing) = node.known();
    if outgoing.is_empty() {
        out.push_str(crate::i18n::tr("- Удалённых сопряжённых устройств нет.\n"));
    } else {
        for dev in outgoing {
            let stats_str = match node.call(dev.peer, Request::Monitor, "") {
                Ok(Reply::Stats(s)) => format_stats_short(&s),
                _ => crate::i18n::tr("не в сети или нет данных мониторинга").to_string(),
            };
            out.push_str(&crate::i18n::trs(format!(
                "- Устройство {:?} (код: {}, адрес: {}, права: {:?}): {}\n",
                dev.name,
                code(&dev.peer.key),
                dev.peer.addr,
                dev.access,
                stats_str
            )));
        }
    }
    out
}

fn format_stats_short(s: &Stats) -> String {
    let ram_used = s.ram.0 as f64 / (1024.0 * 1024.0 * 1024.0);
    let ram_tot = s.ram.1 as f64 / (1024.0 * 1024.0 * 1024.0);
    let disks: Vec<String> = s
        .disks
        .iter()
        .map(|(m, used, tot)| {
            let free_gb = tot.saturating_sub(*used) as f64 / (1024.0 * 1024.0 * 1024.0);
            let tot_gb = *tot as f64 / (1024.0 * 1024.0 * 1024.0);
            crate::i18n::trs(format!("{m} свободно {free_gb:.1}/{tot_gb:.1} ГБ"))
        })
        .collect();
    let gpus: Vec<String> = s.gpu.iter().map(|g| g.0.clone()).collect();
    crate::i18n::trs(format!(
        "CPU: {} ({:.0}%), RAM: {:.1}/{:.1} ГБ, диски: [{}], GPU: [{}]",
        if s.cpu.is_empty() { "—" } else { &s.cpu },
        s.load,
        ram_used,
        ram_tot,
        disks.join("; "),
        gpus.join(", ")
    ))
}

// --- Резервные копии файлов до изменения и откат ---

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupMeta {
    id: String,
    path: String,
    existed: bool,
    created_unix: u64,
}

fn backups_dir(profile: &Path) -> PathBuf {
    profile.join("agent-backups")
}

fn valid_backup_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn new_backup_id() -> Result<String> {
    let mut rnd = [0u8; 8];
    SystemRandom::new()
        .fill(&mut rnd)
        .map_err(|_| anyhow::anyhow!("Ошибка генератора случайных чисел"))?;
    let ts = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(format!("bk-{ts}-{:016x}", u64::from_le_bytes(rnd)))
}

fn create_backup(profile: &Path, path: &Path, requested_id: Option<&str>) -> Result<String> {
    let dir = backups_dir(profile);
    fs::create_dir_all(&dir)?;
    let id = match requested_id {
        Some(custom) if valid_backup_id(custom) => custom.to_string(),
        _ => new_backup_id()?,
    };
    let existed = path.try_exists()?;
    if existed {
        let data = fs::read(path)?;
        fs::write(dir.join(format!("{id}.bin")), data)?;
    }
    let meta = BackupMeta {
        id: id.clone(),
        path: path.display().to_string(),
        existed,
        created_unix: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    };
    fs::write(dir.join(format!("{id}.json")), serde_json::to_vec(&meta)?)?;
    Ok(id)
}

pub fn local_rollback(profile: &Path, backup_id: &str) -> Result<String> {
    ensure!(
        valid_backup_id(backup_id),
        "Некорректный идентификатор копии"
    );
    let dir = backups_dir(profile);
    let meta_path = dir.join(format!("{backup_id}.json"));
    let meta: BackupMeta =
        serde_json::from_slice(&fs::read(&meta_path).with_context(|| {
            crate::i18n::trs(format!("Резервная копия {backup_id} не найдена"))
        })?)?;
    let target = checked(&meta.path)?;
    if meta.existed {
        let bin = fs::read(dir.join(format!("{backup_id}.bin")))?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(
            target.parent().context(crate::i18n::tr("Нет папки"))?,
        )?;
        tmp.write_all(&bin)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&target)?;
        Ok(crate::i18n::trs(format!(
            "Файл {} восстановлен из копии {backup_id}",
            meta.path
        )))
    } else {
        if target.try_exists()? {
            fs::remove_file(&target)?;
        }
        Ok(crate::i18n::trs(format!(
            "Новый файл {} удалён (откат копии {backup_id})",
            meta.path
        )))
    }
}

/// Откатывает правку файла на локальном или удалённом устройстве.
pub fn rollback(node: &Node, device: &str, backup_id: &str) -> Result<String> {
    let (_, peer) = resolve_device(node, Some(device))?;
    node.audit(&crate::i18n::trs(format!(
        "Агент откат [{device}] копия {backup_id}"
    )))?;
    match peer {
        None => local_rollback(&node.profile, backup_id),
        Some(p) => match node.call(
            p,
            Request::AgentRollback {
                backup_id: backup_id.to_string(),
            },
            "",
        )? {
            Reply::Ok(msg) => Ok(msg),
            other => bail!("Неожиданный ответ на откат: {other:?}"),
        },
    }
}

pub fn simple_diff(path: &str, before: &str, after: &str) -> String {
    if before == after {
        return crate::i18n::trs(format!("--- {path}\n+++ {path}\n(без изменений)"));
    }
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_lines.len().saturating_sub(prefix)
        && suffix < new_lines.len().saturating_sub(prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_end = old_lines.len() - suffix;
    let new_end = new_lines.len() - suffix;

    let mut out = format!(
        "--- {path}\n+++ {path}\n@@ -{},{} +{},{} @@\n",
        prefix + 1,
        old_end - prefix,
        prefix + 1,
        new_end - prefix
    );
    let mut emitted = 0usize;
    for l in &old_lines[prefix..old_end] {
        if emitted >= 120 {
            out.push_str(crate::i18n::tr("... [дифф сокращён]\n"));
            break;
        }
        out.push('-');
        out.push_str(l);
        out.push('\n');
        emitted += 1;
    }
    for l in &new_lines[prefix..new_end] {
        if emitted >= 240 {
            out.push_str(crate::i18n::tr("... [дифф сокращён]\n"));
            break;
        }
        out.push('+');
        out.push_str(l);
        out.push('\n');
        emitted += 1;
    }
    out
}

pub fn local_write_file(
    profile: &Path,
    path: &str,
    content: &[u8],
    overwrite: bool,
    backup_id: Option<&str>,
) -> Result<(String, String, String)> {
    ensure!(content.len() <= 16 * 1024 * 1024, "Файл больше 16 МиБ");
    let target = checked(path)?;
    let existed = target.try_exists()?;
    if existed && !overwrite {
        bail!("Файл уже существует и overwrite=false");
    }
    let before = if existed {
        fs::read(&target)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let backup = create_backup(profile, &target, backup_id)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp =
        tempfile::NamedTempFile::new_in(target.parent().context(crate::i18n::tr("Нет папки"))?)?;
    tmp.write_all(content)?;
    tmp.as_file().sync_all()?;
    if existed {
        tmp.persist(&target)?;
    } else {
        tmp.persist_noclobber(&target)?;
    }
    let after = String::from_utf8_lossy(content);
    let diff = simple_diff(path, &before, &after);
    Ok((target.display().to_string(), diff, backup))
}

pub fn local_edit_file(
    profile: &Path,
    path: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
    backup_id: Option<&str>,
) -> Result<(String, String, String)> {
    ensure!(
        !old_text.is_empty(),
        "Параметр old_text не может быть пустым"
    );
    let target = checked(path)?;
    ensure!(target.is_file(), "Файл не найден: {path}");
    let raw = fs::read(&target)?;
    ensure!(raw.len() <= 16 * 1024 * 1024, "Файл больше 16 МиБ");
    let before = String::from_utf8(raw).context(crate::i18n::tr("Файл не в кодировке UTF-8"))?;
    let count = before.matches(old_text).count();
    ensure!(count > 0, "Фрагмент old_text не найден в файле");
    if !replace_all && count > 1 {
        bail!(
            "Фрагмент old_text найден {count} раз; уточните контекст или задайте replace_all=true"
        );
    }
    let after = if replace_all {
        before.replace(old_text, new_text)
    } else {
        before.replacen(old_text, new_text, 1)
    };
    let backup = create_backup(profile, &target, backup_id)?;
    let mut tmp =
        tempfile::NamedTempFile::new_in(target.parent().context(crate::i18n::tr("Нет папки"))?)?;
    tmp.write_all(after.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&target)?;
    let diff = simple_diff(path, &before, &after);
    Ok((target.display().to_string(), diff, backup))
}

pub fn local_search(
    path: &str,
    pattern: &str,
    name_glob: Option<&str>,
    max_results: u32,
) -> Result<Vec<String>> {
    let root = checked(path)?;
    ensure!(root.exists(), "Путь не найден: {path}");
    let pat_lower = pattern.to_ascii_lowercase();
    let glob_clean = name_glob
        .map(|g| g.trim().trim_start_matches('*').to_ascii_lowercase())
        .filter(|g| !g.is_empty());
    let limit = max_results.clamp(1, 200) as usize;

    let mut hits = Vec::new();
    let mut stack = vec![(root, 0usize)];
    let mut visited = 0usize;

    while let Some((dir, depth)) = stack.pop() {
        if hits.len() >= limit || visited >= 5000 {
            break;
        }
        if dir.is_file() {
            visited += 1;
            search_single_file(&dir, &pat_lower, glob_clean.as_deref(), limit, &mut hits);
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if hits.len() >= limit || visited >= 5000 {
                break;
            }
            visited += 1;
            let p = entry.path();
            if checked(&p.to_string_lossy()).is_err() {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if depth < 16 {
                    stack.push((p, depth + 1));
                }
            } else if ft.is_file() {
                search_single_file(&p, &pat_lower, glob_clean.as_deref(), limit, &mut hits);
            }
        }
    }
    Ok(hits)
}

fn search_single_file(
    path: &Path,
    pat_lower: &str,
    glob_clean: Option<&str>,
    limit: usize,
    hits: &mut Vec<String>,
) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if let Some(g) = glob_clean
        && !name.contains(g)
    {
        return;
    }
    if !pat_lower.is_empty() && name.contains(pat_lower) && hits.len() < limit {
        hits.push(format!("FILE: {}", path.display()));
    }
    if pat_lower.is_empty() || hits.len() >= limit {
        return;
    }
    let Ok(meta) = path.metadata() else {
        return;
    };
    if meta.len() > crate::prefs::get().read_limit() as u64 {
        return;
    }
    let Ok(bytes) = fs::read(path) else {
        return;
    };
    if bytes.contains(&0) {
        return;
    }
    let text = String::from_utf8_lossy(&bytes);
    for (idx, line) in text.lines().enumerate() {
        if hits.len() >= limit {
            break;
        }
        if line.to_ascii_lowercase().contains(pat_lower) {
            let trimmed: String = line.trim().chars().take(200).collect();
            hits.push(format!("{}:{}: {}", path.display(), idx + 1, trimmed));
        }
    }
}

fn drain_pipe(mut stream: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut data = Vec::new();
        let mut block = [0u8; 8192];
        let mut truncated = false;
        while let Ok(n) = stream.read(&mut block) {
            if n == 0 {
                break;
            }
            let keep = n.min(crate::prefs::get().output_limit().saturating_sub(data.len()));
            data.extend_from_slice(&block[..keep]);
            truncated |= keep < n;
        }
        let mut text = String::from_utf8(data).unwrap_or_else(|err| {
            use windows_sys::Win32::Globalization::{CP_OEMCP, MultiByteToWideChar};
            let bytes = err.into_bytes();
            let mut wide = vec![0u16; bytes.len()];
            let n = unsafe {
                MultiByteToWideChar(
                    CP_OEMCP,
                    0,
                    bytes.as_ptr(),
                    bytes.len() as i32,
                    wide.as_mut_ptr(),
                    wide.len() as i32,
                )
            };
            String::from_utf16_lossy(&wide[..n.max(0) as usize])
        });
        if truncated {
            text.push_str(crate::i18n::tr("\n[вывод сокращён]"));
        }
        let _ = tx.send(text);
    });
    rx
}

#[derive(Debug, Clone)]
pub struct ShellOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub stopped: bool,
}

/// Выполняет команду PowerShell или cmd с мгновенным прерыванием через `stop_check`.
pub fn exec_shell(
    shell: &str,
    command: &str,
    cwd: Option<&str>,
    timeout_sec: u32,
    stop_check: impl Fn() -> bool,
) -> Result<ShellOutput> {
    check_forbidden_command(command)?;
    let sys_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let (exe, args): (PathBuf, Vec<String>) = match shell.to_ascii_lowercase().as_str() {
        "cmd" | "cmd.exe" => (
            Path::new(&sys_root).join(r"System32\cmd.exe"),
            vec!["/D".into(), "/C".into(), command.to_string()],
        ),
        "powershell" | "ps" | "pwsh" | "" => (
            Path::new(&sys_root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                command.to_string(),
            ],
        ),
        other => bail!("Неподдерживаемая оболочка {other:?} (используйте powershell или cmd)"),
    };

    let mut cmd = Command::new(&exe);
    cmd.args(&args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        let valid_dir = checked(dir)?;
        ensure!(valid_dir.is_dir(), "Рабочая папка не найдена: {dir}");
        cmd.current_dir(valid_dir);
    }

    if stop_check() {
        return Ok(ShellOutput {
            exit_code: -1,
            stdout: String::new(),
            stderr: crate::i18n::tr("Остановлено до запуска").into(),
            timed_out: false,
            stopped: true,
        });
    }

    let job = ProcessJob::create_kill_on_close();
    let mut child = cmd
        .spawn()
        .context(crate::i18n::tr("Не удалось запустить оболочку"))?;
    if let Some(ref j) = job {
        j.assign(&child);
    }
    let stdout_rx = drain_pipe(child.stdout.take().unwrap());
    let stderr_rx = drain_pipe(child.stderr.take().unwrap());

    let limit = Duration::from_secs(timeout_sec.clamp(1, 300) as u64);
    let started = Instant::now();
    let mut timed_out = false;
    let mut stopped = false;

    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(-1);
        }
        if stop_check() {
            stopped = true;
            if let Some(ref j) = job {
                j.terminate();
            }
            let _ = child.kill();
            let _ = child.wait();
            break -1;
        }
        if started.elapsed() >= limit {
            timed_out = true;
            if let Some(ref j) = job {
                j.terminate();
            }
            let _ = child.kill();
            let _ = child.wait();
            break -1;
        }
        thread::sleep(Duration::from_millis(25));
    };

    drop(job);
    let read_pipe = |rx: mpsc::Receiver<String>| {
        rx.recv_timeout(Duration::from_millis(800))
            .unwrap_or_default()
    };

    Ok(ShellOutput {
        exit_code,
        stdout: read_pipe(stdout_rx),
        stderr: read_pipe(stderr_rx),
        timed_out,
        stopped,
    })
}

/// Результат выполнения одного инструмента агента.
#[derive(Debug, Clone)]
pub struct ToolExecution {
    pub ok: bool,
    pub output: String,
    pub file_changed: Option<FileChangeRecord>,
    pub stopped: bool,
}

#[derive(Debug, Clone)]
pub struct FileChangeRecord {
    pub device: String,
    pub path: String,
    pub diff: String,
    pub backup: String,
}

pub struct ToolContext<'a> {
    pub node: &'a Arc<Node>,
    pub allow_web: bool,
    pub cancel: &'a Arc<CancelToken>,
    pub remote_peers_touched: &'a std::sync::Mutex<Vec<Peer>>,
}

/// Выполняет инструмент агента на указанном устройстве (локальном или удалённом через RPC OnePC).
pub fn execute_tool(ctx: &ToolContext<'_>, tool: &str, args: &Value) -> ToolExecution {
    match execute_tool_inner(ctx, tool, args) {
        Ok(res) => res,
        Err(e) => ToolExecution {
            ok: false,
            output: crate::i18n::trs(format!("Ошибка: {e:#}")),
            file_changed: None,
            stopped: ctx.cancel.is_stopped(),
        },
    }
}

fn mark_remote_active(ctx: &ToolContext<'_>, peer: Peer, label: &str) {
    let mut touched = ctx.remote_peers_touched.lock().unwrap();
    if !touched.contains(&peer) {
        touched.push(peer);
    }
    drop(touched);
    let _ = ctx.node.call(
        peer,
        Request::AgentActivity {
            active: true,
            label: label.to_string(),
            ttl_sec: 120,
        },
        "",
    );
}

/// Задания кластера ведёт этот ПК, поэтому параметра `device` у инструментов нет.
fn exec_cluster(ctx: &ToolContext<'_>, tool: &str, args: &Value) -> Result<ToolExecution> {
    let job = || {
        let id = args
            .get("id")
            .and_then(Value::as_u64)
            .context(crate::i18n::tr("Отсутствует параметр id"))?;
        ctx.node
            .cluster
            .job(id)
            .context(crate::i18n::tr("Задание не найдено"))
    };
    let out = match tool {
        "cluster_status" => crate::cluster::status(ctx.node),
        "cluster_submit" => {
            let spec = serde_json::from_value(args.clone())
                .context(crate::i18n::tr("Задание не разобрано"))?;
            let who = crate::i18n::tr("Агент");
            let job = crate::cluster::submit_run(ctx.node, who, &spec, ctx.cancel)?;
            crate::cluster::job_json(&job)
        }
        "cluster_job" => {
            let job = job()?;
            let wait = args.get("wait_sec").and_then(Value::as_u64).unwrap_or(0);
            let end = Instant::now() + Duration::from_secs(wait.min(120));
            while job.running() && Instant::now() < end && !ctx.cancel.is_stopped() {
                thread::sleep(Duration::from_millis(100));
            }
            crate::cluster::job_json(&job)
        }
        "cluster_cancel" => {
            let job = job()?;
            job.cancel();
            ctx.node.audit(&crate::i18n::trs(format!(
                "Кластер · задание «{}» отменено приложением",
                job.name
            )))?;
            json!({ "id": job.id, "cancelled": true })
        }
        other => bail!("Неизвестный инструмент {other}"),
    };
    Ok(ToolExecution {
        ok: true,
        output: serde_json::to_string_pretty(&out)?,
        file_changed: None,
        stopped: false,
    })
}

fn execute_tool_inner(ctx: &ToolContext<'_>, tool: &str, args: &Value) -> Result<ToolExecution> {
    if ctx.cancel.is_stopped() {
        return Ok(ToolExecution {
            ok: false,
            output: crate::i18n::tr("Остановлено пользователем").into(),
            file_changed: None,
            stopped: true,
        });
    }

    if tool == "copy_between_devices" {
        return exec_copy_between_devices(ctx, args);
    }
    if tool == "web_fetch" {
        return exec_web_fetch(ctx, args);
    }
    if tool.starts_with("cluster_") {
        return exec_cluster(ctx, tool, args);
    }

    let device_arg = args.get("device").and_then(|v| v.as_str());
    let (device_label, peer) = resolve_device(ctx.node, device_arg)?;
    if let Some(p) = peer {
        mark_remote_active(ctx, p, &crate::i18n::trs(format!("Агент · {tool}")));
    }

    match tool {
        "run_command" => {
            let shell = args
                .get("shell")
                .and_then(|v| v.as_str())
                .unwrap_or("powershell")
                .to_string();
            let command = args
                .get("command")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр command"))?
                .to_string();
            let cwd = args.get("cwd").and_then(|v| v.as_str()).map(String::from);
            let timeout_sec = args
                .get("timeout_sec")
                .and_then(|v| v.as_u64())
                .unwrap_or(60)
                .clamp(1, 300) as u32;

            ctx.node.audit(&crate::i18n::trs(format!(
                "Агент run_command [{device_label}] {shell}: {}",
                command.chars().take(120).collect::<String>()
            )))?;

            let out = match peer {
                None => exec_shell(&shell, &command, cwd.as_deref(), timeout_sec, || {
                    ctx.cancel.is_stopped() || ctx.node.agent.is_local_stopped()
                })?,
                Some(p) => {
                    let req = Request::AgentShell {
                        shell,
                        command,
                        cwd,
                        timeout_sec,
                    };
                    match ctx.node.call_cancellable(p, req, Some(ctx.cancel))? {
                        Reply::AgentShellResult {
                            exit_code,
                            stdout,
                            stderr,
                            timed_out,
                            stopped,
                        } => ShellOutput {
                            exit_code,
                            stdout,
                            stderr,
                            timed_out,
                            stopped,
                        },
                        other => bail!("Неожиданный ответ на AgentShell: {other:?}"),
                    }
                }
            };
            let ok = !out.stopped && !out.timed_out && out.exit_code == 0;
            let text = format!(
                "exit_code: {}\ntimed_out: {}\nstopped: {}\nstdout:\n{}\nstderr:\n{}",
                out.exit_code, out.timed_out, out.stopped, out.stdout, out.stderr
            );
            Ok(ToolExecution {
                ok,
                output: text,
                file_changed: None,
                stopped: out.stopped || ctx.cancel.is_stopped(),
            })
        }
        "read_file" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр path"))?;
            let offset = args
                .get("offset_lines")
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .max(1) as usize;
            let limit = args
                .get("limit_lines")
                .and_then(|v| v.as_u64())
                .unwrap_or(400)
                .clamp(1, 2000) as usize;

            ctx.node.audit(&crate::i18n::trs(format!(
                "Агент read_file [{device_label}] {path}"
            )))?;

            let bytes = match peer {
                None => {
                    let p = checked(path)?;
                    let meta = p.metadata()?;
                    ensure!(meta.len() <= crate::prefs::get().read_limit() as u64, "Файл больше {} МиБ", crate::prefs::get().agent_read_limit_mib);
                    fs::read(p)?
                }
                Some(p) => {
                    let dir = tempfile::tempdir_in(&ctx.node.profile)?;
                    let tmp_path = dir.path().join("read.tmp");
                    let tmp_str = tmp_path.display().to_string();
                    ctx.node
                        .call(p, Request::Read(path.to_string()), &tmp_str)?;
                    let meta = tmp_path.metadata()?;
                    ensure!(meta.len() <= crate::prefs::get().read_limit() as u64, "Файл больше {} МиБ", crate::prefs::get().agent_read_limit_mib);
                    fs::read(&tmp_path)?
                }
            };
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            let start = offset.saturating_sub(1).min(lines.len());
            let end = (start + limit).min(lines.len());
            let mut body = String::new();
            for (i, line) in lines[start..end].iter().enumerate() {
                body.push_str(&format!("{:>5} | {line}\n", start + i + 1));
            }
            if end < lines.len() {
                body.push_str(&crate::i18n::trs(format!(
                    "... (всего строк: {})\n",
                    lines.len()
                )));
            }
            Ok(ToolExecution {
                ok: true,
                output: body,
                file_changed: None,
                stopped: false,
            })
        }
        "write_file" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр path"))?;
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр content"))?;
            let overwrite = args
                .get("overwrite")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            ctx.node.audit(&crate::i18n::trs(format!(
                "Агент write_file [{device_label}] {path} ({} байт)",
                content.len()
            )))?;

            let (saved_path, diff, backup) = match peer {
                None => {
                    local_write_file(&ctx.node.profile, path, content.as_bytes(), overwrite, None)?
                }
                Some(p) => match ctx.node.call(
                    p,
                    Request::AgentWriteFile {
                        path: path.to_string(),
                        content: content.as_bytes().to_vec(),
                        overwrite,
                        backup_id: None,
                    },
                    "",
                )? {
                    Reply::AgentFileEdited { path, diff, backup } => (path, diff, backup),
                    other => bail!("Неожиданный ответ на AgentWriteFile: {other:?}"),
                },
            };
            Ok(ToolExecution {
                ok: true,
                output: crate::i18n::trs(format!(
                    "Файл записан: {saved_path}\nbackup: {backup}\n{diff}"
                )),
                file_changed: Some(FileChangeRecord {
                    device: device_label,
                    path: saved_path,
                    diff,
                    backup,
                }),
                stopped: false,
            })
        }
        "edit_file" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр path"))?;
            let old_text = args
                .get("old_text")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр old_text"))?;
            let new_text = args
                .get("new_text")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр new_text"))?;
            let replace_all = args
                .get("replace_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            ctx.node.audit(&crate::i18n::trs(format!(
                "Агент edit_file [{device_label}] {path}"
            )))?;

            let (saved_path, diff, backup) = match peer {
                None => local_edit_file(
                    &ctx.node.profile,
                    path,
                    old_text,
                    new_text,
                    replace_all,
                    None,
                )?,
                Some(p) => match ctx.node.call(
                    p,
                    Request::AgentEditFile {
                        path: path.to_string(),
                        old_text: old_text.to_string(),
                        new_text: new_text.to_string(),
                        replace_all,
                        backup_id: None,
                    },
                    "",
                )? {
                    Reply::AgentFileEdited { path, diff, backup } => (path, diff, backup),
                    other => bail!("Неожиданный ответ на AgentEditFile: {other:?}"),
                },
            };
            Ok(ToolExecution {
                ok: true,
                output: crate::i18n::trs(format!(
                    "Файл изменён: {saved_path}\nbackup: {backup}\n{diff}"
                )),
                file_changed: Some(FileChangeRecord {
                    device: device_label,
                    path: saved_path,
                    diff,
                    backup,
                }),
                stopped: false,
            })
        }
        "list_dir" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let Reply::Entries(entries) = tree::query(ctx.node, peer, Request::List(path))? else {
                bail!("Ожидался список записей")
            };
            let mut out = String::new();
            for (name, is_dir) in entries.iter().take(500) {
                out.push_str(&format!(
                    "{} {name}\n",
                    if *is_dir { "[DIR]" } else { "     " }
                ));
            }
            if entries.len() > 500 {
                out.push_str(&crate::i18n::trs(format!(
                    "... всего записей: {}\n",
                    entries.len()
                )));
            }
            Ok(ToolExecution {
                ok: true,
                output: out,
                file_changed: None,
                stopped: false,
            })
        }
        "search_files" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр path"))?;
            let pattern = args
                .get("pattern")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр pattern"))?;
            let name_glob = args.get("name_glob").and_then(|v| v.as_str());
            let max_results = args
                .get("max_results")
                .and_then(|v| v.as_u64())
                .unwrap_or(50)
                .clamp(1, 200) as u32;

            ctx.node.audit(&crate::i18n::trs(format!(
                "Агент search_files [{device_label}] {path} ({pattern:?})"
            )))?;

            let hits = match peer {
                None => local_search(path, pattern, name_glob, max_results)?,
                Some(p) => match ctx.node.call(
                    p,
                    Request::AgentSearch {
                        path: path.to_string(),
                        pattern: pattern.to_string(),
                        name_glob: name_glob.map(String::from),
                        max_results,
                    },
                    "",
                )? {
                    Reply::AgentSearchHits(v) => v,
                    other => bail!("Неожиданный ответ на AgentSearch: {other:?}"),
                },
            };
            let output = if hits.is_empty() {
                crate::i18n::tr("Совпадений не найдено.").to_string()
            } else {
                hits.join("\n")
            };
            Ok(ToolExecution {
                ok: true,
                output,
                file_changed: None,
                stopped: false,
            })
        }
        "list_processes" => {
            let filter = args
                .get("filter")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let procs = match peer {
                None => metrics::processes()?,
                Some(p) => match ctx.node.call(p, Request::Processes, "")? {
                    Reply::Processes(v) => v,
                    other => bail!("Неожиданный ответ на Processes: {other:?}"),
                },
            };
            let mut out = String::new();
            let mut shown = 0usize;
            for (pid, start, name) in procs {
                if !filter.is_empty() && !name.to_ascii_lowercase().contains(&filter) {
                    continue;
                }
                if shown >= 300 {
                    out.push_str(crate::i18n::tr("... [список сокращён]\n"));
                    break;
                }
                out.push_str(&format!("{pid:>7}  start={start}  {name}\n"));
                shown += 1;
            }
            Ok(ToolExecution {
                ok: true,
                output: out,
                file_changed: None,
                stopped: false,
            })
        }
        "start_process" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр path"))?
                .to_string();
            let proc_args: Vec<String> = args
                .get("args")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let Reply::Ok(msg) = tree::query(ctx.node, peer, Request::Run(path, proc_args))? else {
                bail!("Неожиданный ответ при запуске процесса")
            };
            Ok(ToolExecution {
                ok: true,
                output: msg,
                file_changed: None,
                stopped: false,
            })
        }
        "stop_process" => {
            let pid = args
                .get("pid")
                .and_then(|v| v.as_u64())
                .context(crate::i18n::tr("Отсутствует параметр pid"))? as u32;
            let mut start_time = args.get("start_time").and_then(|v| v.as_u64());
            let mut name = args.get("name").and_then(|v| v.as_str()).map(String::from);
            if start_time.is_none() || name.is_none() {
                let procs = match peer {
                    None => metrics::processes()?,
                    Some(p) => match ctx.node.call(p, Request::Processes, "")? {
                        Reply::Processes(v) => v,
                        other => bail!("Неожиданный ответ на Processes: {other:?}"),
                    },
                };
                let found = procs
                    .into_iter()
                    .find(|(p, _, _)| *p == pid)
                    .with_context(|| crate::i18n::trs(format!("Процесс PID {pid} не найден")))?;
                start_time = Some(found.1);
                name = Some(found.2);
            }
            let Reply::Ok(msg) = tree::query(
                ctx.node,
                peer,
                Request::Stop((pid, start_time.unwrap(), name.unwrap())),
            )?
            else {
                bail!("Неожиданный ответ при остановке процесса")
            };
            Ok(ToolExecution {
                ok: true,
                output: msg,
                file_changed: None,
                stopped: false,
            })
        }
        "get_metrics" => {
            let stats = match peer {
                None => ctx.node.stats.lock().unwrap().clone(),
                Some(p) => match ctx.node.call(p, Request::Monitor, "")? {
                    Reply::Stats(s) => s,
                    other => bail!("Неожиданный ответ на Monitor: {other:?}"),
                },
            };
            Ok(ToolExecution {
                ok: true,
                output: serde_json::to_string_pretty(&stats)?,
                file_changed: None,
                stopped: false,
            })
        }
        "rollback_file" => {
            let backup = args
                .get("backup")
                .and_then(|v| v.as_str())
                .context(crate::i18n::tr("Отсутствует параметр backup"))?;
            let msg = match peer {
                None => local_rollback(&ctx.node.profile, backup)?,
                Some(p) => match ctx.node.call(
                    p,
                    Request::AgentRollback {
                        backup_id: backup.to_string(),
                    },
                    "",
                )? {
                    Reply::Ok(m) => m,
                    other => bail!("Неожиданный ответ на AgentRollback: {other:?}"),
                },
            };
            Ok(ToolExecution {
                ok: true,
                output: msg,
                file_changed: None,
                stopped: false,
            })
        }
        other => bail!("Неизвестный инструмент {other:?}"),
    }
}

fn exec_copy_between_devices(ctx: &ToolContext<'_>, args: &Value) -> Result<ToolExecution> {
    let s_dev = args
        .get("source_device")
        .and_then(|v| v.as_str())
        .context(crate::i18n::tr("Отсутствует source_device"))?;
    let s_path = args
        .get("source_path")
        .and_then(|v| v.as_str())
        .context(crate::i18n::tr("Отсутствует source_path"))?
        .to_string();
    let d_dev = args
        .get("dest_device")
        .and_then(|v| v.as_str())
        .context(crate::i18n::tr("Отсутствует dest_device"))?;
    let d_path = args
        .get("dest_path")
        .and_then(|v| v.as_str())
        .context(crate::i18n::tr("Отсутствует dest_path"))?
        .to_string();
    let folder = args
        .get("folder")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let (_, from_peer) = resolve_device(ctx.node, Some(s_dev))?;
    let (_, to_peer) = resolve_device(ctx.node, Some(d_dev))?;
    if let Some(p) = from_peer {
        mark_remote_active(ctx, p, crate::i18n::tr("Агент · копирование"));
    }
    if let Some(p) = to_peer {
        mark_remote_active(ctx, p, crate::i18n::tr("Агент · копирование"));
    }

    let Reply::Ok(msg) = tree::transfer(
        ctx.node,
        (from_peer, s_path),
        (to_peer, d_path),
        folder,
        |_, _, _, _| {},
    )?
    else {
        bail!("Неожиданный ответ tree::transfer")
    };
    Ok(ToolExecution {
        ok: true,
        output: msg,
        file_changed: None,
        stopped: false,
    })
}

fn exec_web_fetch(ctx: &ToolContext<'_>, args: &Value) -> Result<ToolExecution> {
    ensure!(
        ctx.allow_web,
        "Веб-запросы отключены в настройках профиля/сессии агента"
    );
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .context(crate::i18n::tr("Отсутствует параметр url"))?;
    let method = args
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let body = args.get("body").and_then(|v| v.as_str()).unwrap_or("");
    ctx.node.audit(&crate::i18n::trs(format!(
        "Агент web_fetch {method} {}",
        url.split('?').next().unwrap_or(url)
    )))?;

    let headers = vec![("Accept".to_string(), "*/*".to_string())];
    let req = HttpRequest {
        method: &method,
        url,
        headers: &headers,
        body: body.as_bytes(),
        connect_timeout_ms: 8_000,
        receive_timeout_ms: 20_000,
    };
    let resp = send_bytes(&req, Some(ctx.cancel), crate::prefs::get().web_limit())?;
    let text = String::from_utf8_lossy(&resp.body);
    Ok(ToolExecution {
        ok: (200..400).contains(&resp.status),
        output: format!(
            "HTTP {} ({})\n{}",
            resp.status,
            resp.content_type,
            text.chars().take(32_000).collect::<String>()
        ),
        file_changed: None,
        stopped: ctx.cancel.is_stopped(),
    })
}

/// Обрабатывает RPC-запросы `Request::Agent*` на принимающем узле OnePC.
/// Вызывается из `Node::serve` СТРОГО ПОСЛЕ проверки `check()?` (сопряжение + Full/Control + admin).
pub fn serve_agent_rpc(
    node: &Node,
    c: &mut crate::wire::Channel,
    r: Request,
    check: &dyn Fn() -> Result<()>,
    key: crate::wire::Key,
    _addr: Addr,
) -> Result<std::result::Result<Reply, Request>> {
    match r {
        Request::AgentActivity {
            active,
            label,
            ttl_sec,
        } => {
            if active {
                node.agent
                    .set_remote_activity(key, &label, ttl_sec.clamp(5, 300));
            } else {
                node.agent.clear_remote_activity(key);
            }
            Ok(Ok(Reply::Ok("OK".into())))
        }
        Request::AgentShell {
            shell,
            command,
            cwd,
            timeout_sec,
        } => {
            check_forbidden_command(&command)?;
            ensure!(
                !node.agent.is_remote_killed(key),
                "Агент остановлен пользователем на этом устройстве"
            );
            ensure!(!c.peer_disconnected(), "Соединение закрыто инициатором");
            let _guard = node.agent.begin_remote_op(
                key,
                &crate::i18n::trs(format!(
                    "Команда {shell}: {}",
                    command.chars().take(60).collect::<String>()
                )),
            );
            let out = exec_shell(&shell, &command, cwd.as_deref(), timeout_sec, || {
                check().is_err() || node.agent.is_remote_killed(key) || c.peer_disconnected()
            })?;
            Ok(Ok(Reply::AgentShellResult {
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
                timed_out: out.timed_out,
                stopped: out.stopped,
            }))
        }
        Request::AgentWriteFile {
            path,
            content,
            overwrite,
            backup_id,
        } => {
            ensure!(
                !node.agent.is_remote_killed(key),
                "Агент остановлен пользователем на этом устройстве"
            );
            crate::agent::policy::check_hard_forbidden("write_file", &json!({ "path": path }))?;
            let _guard = node
                .agent
                .begin_remote_op(key, &crate::i18n::trs(format!("Запись {path}")));
            let (saved, diff, backup) = local_write_file(
                &node.profile,
                &path,
                &content,
                overwrite,
                backup_id.as_deref(),
            )?;
            Ok(Ok(Reply::AgentFileEdited {
                path: saved,
                diff,
                backup,
            }))
        }
        Request::AgentEditFile {
            path,
            old_text,
            new_text,
            replace_all,
            backup_id,
        } => {
            ensure!(
                !node.agent.is_remote_killed(key),
                "Агент остановлен пользователем на этом устройстве"
            );
            crate::agent::policy::check_hard_forbidden("edit_file", &json!({ "path": path }))?;
            let _guard = node
                .agent
                .begin_remote_op(key, &crate::i18n::trs(format!("Правка {path}")));
            let (saved, diff, backup) = local_edit_file(
                &node.profile,
                &path,
                &old_text,
                &new_text,
                replace_all,
                backup_id.as_deref(),
            )?;
            Ok(Ok(Reply::AgentFileEdited {
                path: saved,
                diff,
                backup,
            }))
        }
        Request::AgentSearch {
            path,
            pattern,
            name_glob,
            max_results,
        } => {
            let _guard = node
                .agent
                .begin_remote_op(key, &crate::i18n::trs(format!("Поиск в {path}")));
            let hits = local_search(&path, &pattern, name_glob.as_deref(), max_results)?;
            Ok(Ok(Reply::AgentSearchHits(hits)))
        }
        Request::AgentRollback { backup_id } => {
            let _guard = node
                .agent
                .begin_remote_op(key, &crate::i18n::trs(format!("Откат копии {backup_id}")));
            let msg = local_rollback(&node.profile, &backup_id)?;
            Ok(Ok(Reply::Ok(msg)))
        }
        other => Ok(Err(other)),
    }
}
