//! Профили нейросетей: шаблоны (OpenAI-совместимый, LM Studio, Ollama, llama.cpp, vLLM,
//! хаб BlackFox, Anthropic, OpenAI, Mistral, Google Gemini, OpenRouter, а также CLI по подписке —
//! Claude Code и Codex), хранение ключей под Windows DPAPI + приватный NTFS ACL и автопроверка
//! «подключено / модель / ошибка».

use crate::{
    agent::http::{CancelToken, HttpRequest, parse_url, send_bytes},
    store::{is_reparse_point, private_acl, protect_with_entropy},
};
use anyhow::{Context, Result, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

const PROFILES_FILE: &str = "agent-profiles.dpapi";
const DPAPI_ENTROPY: &[u8] = b"OnePC-Plus/AgentProfiles/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenAiCompat,
    OpenAi,
    Anthropic,
    Mistral,
    Gemini,
    OpenRouter,
    /// Claude Code CLI (`claude`) по подписке, без API-ключа.
    ClaudeCli,
    /// Codex CLI (`codex`) по подписке ChatGPT, без API-ключа.
    CodexCli,
    /// Mistral Vibe CLI (`vibe`) по подписке Mistral.
    VibeCli,
}

impl ProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiCompat => crate::i18n::tr("OpenAI-совместимый"),
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::Mistral => "Mistral",
            Self::Gemini => "Google Gemini",
            Self::OpenRouter => "OpenRouter",
            Self::ClaudeCli => "Claude Code CLI",
            Self::CodexCli => "Codex CLI",
            Self::VibeCli => "Mistral Vibe CLI",
        }
    }

    /// Провайдер — локальная программа CLI, а не HTTP API: адреса и ключа у него нет.
    pub fn is_cli(self) -> bool {
        matches!(self, Self::ClaudeCli | Self::CodexCli | Self::VibeCli)
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct TemplateInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub kind: ProviderKind,
    pub default_base_url: &'static str,
    pub default_model: &'static str,
    pub needs_key: bool,
    pub is_local: bool,
    pub hint: &'static str,
}

const TEMPLATES: &[TemplateInfo] = &[
    TemplateInfo {
        id: "lm_studio",
        label: "LM Studio (локально)",
        kind: ProviderKind::OpenAiCompat,
        default_base_url: "http://127.0.0.1:1234/v1",
        default_model: "",
        needs_key: false,
        is_local: true,
        hint: "Локальный сервер LM Studio на порту 1234",
    },
    TemplateInfo {
        id: "ollama",
        label: "Ollama (локально)",
        kind: ProviderKind::OpenAiCompat,
        default_base_url: "http://127.0.0.1:11434/v1",
        default_model: "",
        needs_key: false,
        is_local: true,
        hint: "Локальный сервер Ollama на порту 11434",
    },
    TemplateInfo {
        id: "llama_cpp",
        label: "llama.cpp server (локально)",
        kind: ProviderKind::OpenAiCompat,
        default_base_url: "http://127.0.0.1:8080/v1",
        default_model: "",
        needs_key: false,
        is_local: true,
        hint: "Локальный llama-server на порту 8080",
    },
    TemplateInfo {
        id: "vllm",
        label: "vLLM (локально / LAN)",
        kind: ProviderKind::OpenAiCompat,
        default_base_url: "http://127.0.0.1:8000/v1",
        default_model: "",
        needs_key: false,
        is_local: true,
        hint: "OpenAI-совместимый сервер vLLM на порту 8000",
    },
    TemplateInfo {
        id: "blackfox_hub",
        label: "Хаб BlackFox",
        kind: ProviderKind::OpenAiCompat,
        default_base_url: "http://127.0.0.1:50060/v1",
        default_model: "",
        needs_key: false,
        is_local: true,
        hint: "Локальный или сетевой хаб BlackFox",
    },
    TemplateInfo {
        id: "openai_compat",
        label: "OpenAI-совместимый (свой адрес)",
        kind: ProviderKind::OpenAiCompat,
        default_base_url: "http://127.0.0.1:8080/v1",
        default_model: "",
        needs_key: false,
        is_local: true,
        hint: "Любой сервер с API /v1/chat/completions",
    },
    TemplateInfo {
        id: "anthropic",
        label: "Anthropic (Claude)",
        kind: ProviderKind::Anthropic,
        default_base_url: "https://api.anthropic.com/v1",
        default_model: "claude-sonnet-4-20250514",
        needs_key: true,
        is_local: false,
        hint: "Облачный API Anthropic (ключ sk-ant-...)",
    },
    TemplateInfo {
        id: "openai",
        label: "OpenAI",
        kind: ProviderKind::OpenAi,
        default_base_url: "https://api.openai.com/v1",
        default_model: "gpt-4o",
        needs_key: true,
        is_local: false,
        hint: "Облачный API OpenAI (ключ sk-...)",
    },
    TemplateInfo {
        id: "mistral",
        label: "Mistral AI",
        kind: ProviderKind::Mistral,
        default_base_url: "https://api.mistral.ai/v1",
        default_model: "mistral-large-latest",
        needs_key: true,
        is_local: false,
        hint: "Облачный API Mistral AI",
    },
    TemplateInfo {
        id: "gemini",
        label: "Google Gemini",
        kind: ProviderKind::Gemini,
        default_base_url: "https://generativelanguage.googleapis.com/v1beta",
        default_model: "gemini-2.5-flash",
        needs_key: true,
        is_local: false,
        hint: "Облачный API Google Gemini",
    },
    TemplateInfo {
        id: "openrouter",
        label: "OpenRouter",
        kind: ProviderKind::OpenRouter,
        default_base_url: "https://openrouter.ai/api/v1",
        default_model: "anthropic/claude-sonnet-4",
        needs_key: true,
        is_local: false,
        hint: "Шлюз OpenRouter (ключ sk-or-...)",
    },
    TemplateInfo {
        id: "claude_cli",
        label: "Claude Code CLI (подписка)",
        kind: ProviderKind::ClaudeCli,
        default_base_url: "cli:claude",
        default_model: "",
        needs_key: false,
        is_local: false,
        hint: "Программа claude на этом ПК: работает по подписке Claude без API-ключа (вход: claude auth login)",
    },
    TemplateInfo {
        id: "codex_cli",
        label: "Codex CLI (подписка)",
        kind: ProviderKind::CodexCli,
        default_base_url: "cli:codex",
        default_model: "",
        needs_key: false,
        is_local: false,
        hint: "Программа codex на этом ПК: работает по подписке ChatGPT без API-ключа (вход: codex login)",
    },
    TemplateInfo {
        id: "vibe_cli",
        label: "Mistral Vibe CLI (подписка)",
        kind: ProviderKind::VibeCli,
        default_base_url: "cli:vibe",
        default_model: "",
        needs_key: false,
        is_local: false,
        hint: "Программа vibe на этом ПК: работает по подписке Mistral без ключа в OnePC (вход: vibe --setup)",
    },
];

pub fn templates() -> &'static [TemplateInfo] {
    TEMPLATES
}

pub fn find_template(template_id: &str) -> Option<&'static TemplateInfo> {
    TEMPLATES.iter().find(|t| t.id == template_id)
}

/// Безопасное представление профиля для GUI и внешнего кода — без API-ключа.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub id: String,
    pub name: String,
    pub template_id: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub model: String,
    pub has_key: bool,
    pub allow_web: bool,
}

/// Внутренняя запись профиля с ключом (хранится только под DPAPI, не раскрывается в UI/Debug).
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct StoredProfile {
    pub id: String,
    pub name: String,
    pub template_id: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub allow_web: bool,
}

impl fmt::Debug for StoredProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredProfile")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("template_id", &self.template_id)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field(
                "api_key",
                &if self.api_key.is_empty() {
                    "<empty>"
                } else {
                    "[REDACTED]"
                },
            )
            .field("allow_web", &self.allow_web)
            .finish()
    }
}

impl StoredProfile {
    pub(crate) fn to_info(&self) -> ProfileInfo {
        ProfileInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            template_id: self.template_id.clone(),
            kind: self.kind,
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            has_key: !self.api_key.is_empty(),
            allow_web: self.allow_web,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct ProfileStore {
    #[serde(default)]
    profiles: Vec<StoredProfile>,
}

/// Убирает любые известные секреты (API-ключи) из строки перед записью в журнал или выдачей в UI.
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        let s = secret.trim();
        if s.len() >= 4 {
            out = out.replace(s, "[REDACTED]");
        }
    }
    out
}

fn store_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join(PROFILES_FILE)
}

fn load_store(profile_dir: &Path) -> Result<ProfileStore> {
    let path = store_path(profile_dir);
    if !path.try_exists()? {
        return Ok(ProfileStore::default());
    }
    ensure!(
        !is_reparse_point(&path)?,
        "Файл профилей нейросетей не может быть ссылкой"
    );
    private_acl(&path)?;
    let raw = std::fs::read(&path)?;
    let plain = protect_with_entropy(raw, Some(DPAPI_ENTROPY), false).context(crate::i18n::tr(
        "Не удалось расшифровать профили нейросетей (DPAPI)",
    ))?;
    serde_json::from_slice(&plain).context(crate::i18n::tr("Повреждён файл профилей нейросетей"))
}

fn save_store(profile_dir: &Path, store: &ProfileStore) -> Result<()> {
    std::fs::create_dir_all(profile_dir)?;
    let path = store_path(profile_dir);
    ensure!(
        !is_reparse_point(&path)?,
        "Файл профилей нейросетей не может быть ссылкой"
    );
    let plain = serde_json::to_vec(store)?;
    let protected = protect_with_entropy(plain, Some(DPAPI_ENTROPY), true).context(
        crate::i18n::tr("Не удалось зашифровать профили нейросетей (DPAPI)"),
    )?;
    let mut tmp = tempfile::NamedTempFile::new_in(profile_dir)?;
    private_acl(tmp.path()).context(crate::i18n::tr(
        "Не удалось ограничить доступ к профилям нейросетей",
    ))?;
    tmp.write_all(&protected)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path)?;
    Ok(())
}

fn new_id() -> Result<String> {
    let mut bytes = [0u8; 8];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Ошибка генератора случайных чисел"))?;
    Ok(format!("ai-{:016x}", u64::from_le_bytes(bytes)))
}

fn normalize_base_url(url: &str) -> Result<String> {
    let trimmed = url.trim().trim_end_matches('/');
    parse_url(trimmed)?;
    Ok(trimmed.to_string())
}

pub fn list(profile_dir: &Path) -> Result<Vec<ProfileInfo>> {
    Ok(load_store(profile_dir)?
        .profiles
        .iter()
        .map(StoredProfile::to_info)
        .collect())
}

#[allow(dead_code)]
pub fn get_info(profile_dir: &Path, id: &str) -> Result<ProfileInfo> {
    Ok(load_profile(profile_dir, id)?.to_info())
}

pub(crate) fn load_profile(profile_dir: &Path, id: &str) -> Result<StoredProfile> {
    load_store(profile_dir)?
        .profiles
        .into_iter()
        .find(|p| p.id == id)
        .with_context(|| crate::i18n::trs(format!("Профиль нейросети {id:?} не найден")))
}

/// Добавление профиля в 1–2 клика по шаблону: достаточно выбрать шаблон и ввести ключ или адрес.
pub fn create_from_template(
    profile_dir: &Path,
    template_id: &str,
    name: Option<&str>,
    base_url: Option<&str>,
    model: Option<&str>,
    api_key: Option<&str>,
) -> Result<ProfileInfo> {
    let tpl = find_template(template_id).with_context(|| {
        crate::i18n::trs(format!("Неизвестный шаблон нейросети {template_id:?}"))
    })?;
    // У CLI нет адреса: «адрес» — фиксированная метка программы.
    let final_url = if tpl.kind.is_cli() {
        tpl.default_base_url.to_string()
    } else {
        normalize_base_url(
            base_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(tpl.default_base_url),
        )?
    };
    let final_name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(tpl.label)
        .to_string();
    let final_model = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(tpl.default_model)
        .to_string();
    if tpl.kind.is_cli() {
        crate::agent::cli::validate_model(&final_model)?;
    }
    // CLI работает по подписке: ключ не нужен и не сохраняется.
    let final_key = if tpl.kind.is_cli() {
        String::new()
    } else {
        api_key.unwrap_or("").trim().to_string()
    };
    if tpl.needs_key {
        ensure!(
            !final_key.is_empty(),
            "Для провайдера {} требуется API-ключ",
            tpl.label
        );
    }

    let mut store = load_store(profile_dir)?;
    let profile = StoredProfile {
        id: new_id()?,
        name: final_name,
        template_id: tpl.id.to_string(),
        kind: tpl.kind,
        base_url: final_url,
        model: final_model,
        api_key: final_key,
        allow_web: false,
    };
    let info = profile.to_info();
    store.profiles.push(profile);
    save_store(profile_dir, &store)?;
    Ok(info)
}

pub fn update(
    profile_dir: &Path,
    id: &str,
    name: Option<&str>,
    base_url: Option<&str>,
    model: Option<&str>,
    new_api_key: Option<&str>,
    allow_web: Option<bool>,
) -> Result<ProfileInfo> {
    let mut store = load_store(profile_dir)?;
    let p = store
        .profiles
        .iter_mut()
        .find(|p| p.id == id)
        .with_context(|| crate::i18n::trs(format!("Профиль нейросети {id:?} не найден")))?;
    if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
        p.name = n.to_string();
    }
    if let Some(u) = base_url.map(str::trim).filter(|s| !s.is_empty())
        && !p.kind.is_cli()
    {
        p.base_url = normalize_base_url(u)?;
    }
    if let Some(m) = model {
        if p.kind.is_cli() {
            crate::agent::cli::validate_model(m)?;
        }
        p.model = m.trim().to_string();
    }
    if let Some(k) = new_api_key
        && !p.kind.is_cli()
    {
        p.api_key = k.trim().to_string();
    }
    if let Some(w) = allow_web {
        p.allow_web = w;
    }
    let info = p.to_info();
    save_store(profile_dir, &store)?;
    Ok(info)
}

pub fn delete(profile_dir: &Path, id: &str) -> Result<()> {
    let mut store = load_store(profile_dir)?;
    let before = store.profiles.len();
    store.profiles.retain(|p| p.id != id);
    ensure!(
        store.profiles.len() != before,
        "Профиль нейросети {id:?} не найден"
    );
    save_store(profile_dir, &store)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Connected,
    Error,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CheckResult {
    pub ok: bool,
    pub status: CheckStatus,
    pub model: Option<String>,
    pub models: Vec<String>,
    pub message: String,
}

/// Проверяет сохранённый профиль и возвращает статус «подключено / модель / ошибка».
/// Если в профиле модель ещё не была указана, а сервер вернул список моделей — запоминает первую.
pub fn check(profile_dir: &Path, id: &str) -> CheckResult {
    let profile = match load_profile(profile_dir, id) {
        Ok(p) => p,
        Err(e) => {
            return CheckResult {
                ok: false,
                status: CheckStatus::Error,
                model: None,
                models: vec![],
                message: crate::i18n::trs(format!("Ошибка: {e}")),
            };
        }
    };
    let res = check_connection(
        profile.kind,
        &profile.base_url,
        &profile.model,
        &profile.api_key,
        None,
    );
    if res.ok
        && profile.model.is_empty()
        && let Some(ref detected) = res.model
    {
        let _ = update(profile_dir, id, None, None, Some(detected), None, None);
    }
    res
}

/// Проверяет подключение по параметрам (используется до сохранения или для сохранённого профиля).
pub fn check_connection(
    kind: ProviderKind,
    base_url: &str,
    model: &str,
    api_key: &str,
    cancel: Option<&Arc<CancelToken>>,
) -> CheckResult {
    if kind.is_cli() {
        return crate::agent::cli::check(kind, model);
    }
    let secret = api_key.trim();
    let clean_err = |msg: String| redact_secrets(&msg, &[secret]);
    let base = match normalize_base_url(base_url) {
        Ok(u) => u,
        Err(e) => {
            return CheckResult {
                ok: false,
                status: CheckStatus::Error,
                model: None,
                models: vec![],
                message: clean_err(crate::i18n::trs(format!("Ошибка адреса: {e}"))),
            };
        }
    };

    let mut headers = vec![("Accept".to_string(), "application/json".to_string())];
    let url = match kind {
        ProviderKind::OpenAiCompat
        | ProviderKind::OpenAi
        | ProviderKind::Mistral
        | ProviderKind::OpenRouter => {
            if !secret.is_empty() {
                headers.push(("Authorization".into(), format!("Bearer {secret}")));
            }
            if kind == ProviderKind::OpenRouter {
                headers.push(("X-Title".into(), "OnePC Plus".into()));
            }
            format!("{base}/models")
        }
        ProviderKind::Anthropic => {
            if !secret.is_empty() {
                headers.push(("x-api-key".into(), secret.to_string()));
            }
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
            format!("{base}/models")
        }
        ProviderKind::Gemini => {
            if !secret.is_empty() {
                headers.push(("x-goog-api-key".into(), secret.to_string()));
            }
            format!("{base}/models")
        }
        ProviderKind::ClaudeCli | ProviderKind::CodexCli | ProviderKind::VibeCli => {
            unreachable!("CLI проверяется выше")
        }
    };

    let req = HttpRequest {
        method: "GET",
        url: &url,
        headers: &headers,
        body: &[],
        connect_timeout_ms: 5_000,
        receive_timeout_ms: 10_000,
    };
    let resp = match send_bytes(&req, cancel, 512 * 1024) {
        Ok(r) => r,
        Err(e) => {
            return CheckResult {
                ok: false,
                status: CheckStatus::Error,
                model: None,
                models: vec![],
                message: clean_err(crate::i18n::trs(format!("Ошибка подключения: {e:#}"))),
            };
        }
    };

    if !(200..300).contains(&resp.status) {
        let preview = String::from_utf8_lossy(&resp.body);
        let snippet: String = preview.chars().take(180).collect();
        return CheckResult {
            ok: false,
            status: CheckStatus::Error,
            model: None,
            models: vec![],
            message: clean_err(crate::i18n::trs(format!(
                "Ошибка HTTP {}: {}",
                resp.status,
                snippet.trim()
            ))),
        };
    }

    let mut models = Vec::new();
    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
        match kind {
            ProviderKind::Gemini => {
                if let Some(arr) = json.get("models").and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                            models.push(name.strip_prefix("models/").unwrap_or(name).to_string());
                        }
                    }
                }
            }
            _ => {
                if let Some(arr) = json.get("data").and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                            models.push(id.to_string());
                        }
                    }
                } else if let Some(arr) = json.get("models").and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(id) = item
                            .get("id")
                            .or_else(|| item.get("name"))
                            .and_then(|v| v.as_str())
                        {
                            models.push(id.to_string());
                        }
                    }
                }
            }
        }
    }

    let chosen = if !model.trim().is_empty() {
        Some(model.trim().to_string())
    } else {
        models.first().cloned()
    };

    let message = match &chosen {
        Some(m) => crate::i18n::trs(format!("Подключено · модель {m}")),
        None => crate::i18n::tr("Подключено · модель не указана").to_string(),
    };

    CheckResult {
        ok: true,
        status: CheckStatus::Connected,
        model: chosen,
        models,
        message,
    }
}
