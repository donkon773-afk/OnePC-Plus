//! TUF-inspired multi-product update verification, root rotation, package cache,
//! and transactional multi-file installation for OnePC Plus and BlackFox Link.
//!
//! Designed to be self-contained (no `egui`, `snow`, or network dependencies) so
//! BlackFox Link can reuse the same logic 1-to-1.

use crate::{
    release::number,
    store::{is_reparse_point, private_acl},
    wire::code,
};
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{self, Ed25519KeyPair, KeyPair},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const MANIFEST_SCHEMA: &str = "blackfox.update.manifest.v2";
pub const ROOT_SCHEMA: &str = "blackfox.update.root.v2";
pub const STATE_SCHEMA: &str = "blackfox.update.state.v2";
pub const PLATFORM_WIN_X64: &str = "windows-x64";
pub const PRODUCT_ONEPC: &str = "onepc-plus";
pub const PRODUCT_LINK: &str = "blackfox-link";
pub const CHANNEL_STABLE: &str = "stable";
pub const CHANNEL_BETA: &str = "beta";

pub const MAX_METADATA_SIZE: usize = 64 * 1024;
pub const MAX_FILES: usize = 64;
pub const MAX_ONEPC_PACKAGE_SIZE: u64 = 128 * 1024 * 1024;
pub const MAX_LINK_PACKAGE_SIZE: u64 = 256 * 1024 * 1024;
pub const MAX_CACHE_QUOTA_BYTES: u64 = 512 * 1024 * 1024;
pub const CLOCK_SKEW_GRACE_SEC: u64 = 300;
pub const MAX_MANIFEST_TTL_SEC: u64 = 366 * 86_400;
pub const DEFAULT_STABLE_TTL_SEC: u64 = 90 * 86_400;
pub const DEFAULT_BETA_TTL_SEC: u64 = 30 * 86_400;
pub const MAX_ROOT_TTL_SEC: u64 = 5 * 366 * 86_400;

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn max_package_size(product: &str) -> u64 {
    match product {
        PRODUCT_LINK => MAX_LINK_PACKAGE_SIZE,
        _ => MAX_ONEPC_PACKAGE_SIZE,
    }
}

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn key_id_from_public(public_bytes: &[u8]) -> String {
    let digest = Sha256::digest(public_bytes);
    format!("sha256:{}", hex_lower(&digest[..16]))
}

pub fn is_lower_hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn check_canonical_field(name: &str, value: &str) -> Result<()> {
    ensure!(
        !value
            .bytes()
            .any(|b| matches!(b, b'\n' | b'\r' | b'\t' | 0)),
        "Недопустимый управляющий символ в поле {name}"
    );
    Ok(())
}

pub fn validate_product(product: &str) -> Result<()> {
    ensure!(
        (3..=32).contains(&product.len())
            && product
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "Недопустимый идентификатор продукта: {product}"
    );
    Ok(())
}

pub fn validate_channel(channel: &str) -> Result<()> {
    ensure!(
        matches!(channel, CHANNEL_STABLE | CHANNEL_BETA),
        "Недопустимый канал обновления: {channel}"
    );
    Ok(())
}

/// Validates a relative POSIX-style manifest path against Zip Slip, Windows drive letters,
/// reserved device names, trailing dots/spaces, and control characters.
pub fn validate_rel_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty() && path.len() <= 240,
        "Недопустимая длина относительного пути"
    );
    ensure!(
        !path.starts_with('/') && !path.ends_with('/'),
        "Относительный путь не должен начинаться или заканчиваться на '/'"
    );
    ensure!(
        !path.contains('\\') && !path.contains(':') && !path.contains("//"),
        "Недопустимые разделители или буква диска в пути: {path}"
    );
    ensure!(
        !path.bytes().any(|b| b < 0x20 || b == 0x7f),
        "Управляющие символы запрещены в пути"
    );
    for seg in path.split('/') {
        ensure!(
            !seg.is_empty() && seg != "." && seg != "..",
            "Запрещённый сегмент пути: {path}"
        );
        ensure!(
            !seg.ends_with(['.', ' ']),
            "Сегмент пути не может оканчиваться точкой или пробелом: {path}"
        );
        let device = seg
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        let reserved = matches!(
            device.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].iter().any(|prefix| {
            device.strip_prefix(prefix).is_some_and(|suffix| {
                suffix.len() == 1 && suffix.bytes().all(|b| b.is_ascii_digit())
            })
        });
        ensure!(!reserved, "Зарезервированное имя Windows в пути: {path}");
    }
    Ok(())
}

pub fn rel_to_os_path(base: &Path, rel: &str) -> Result<PathBuf> {
    validate_rel_path(rel)?;
    let mut out = base.to_path_buf();
    for seg in rel.split('/') {
        out.push(seg);
    }
    Ok(out)
}

pub fn sha256_file_hex(path: &Path) -> Result<(u64, String)> {
    ensure!(
        !is_reparse_point(path)?,
        "Переход через reparse point запрещён: {}",
        path.display()
    );
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex_lower(&hasher.finalize())))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub role: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureEntry {
    pub key_id: String,
    pub alg: String,
    pub sig: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedManifest {
    pub product: String,
    pub platform: String,
    pub channel: String,
    pub version: String,
    pub release_seq: u64,
    pub root_version: u64,
    pub issued_at_unix: u64,
    pub expires_at_unix: u64,
    #[serde(default)]
    pub min_upgradable_version: Option<String>,
    pub install_layout: String,
    pub entrypoint: String,
    pub ready_check: String,
    pub files: Vec<FileEntry>,
    pub total_size: u64,
}

impl SignedManifest {
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        check_canonical_field("product", &self.product)?;
        check_canonical_field("platform", &self.platform)?;
        check_canonical_field("channel", &self.channel)?;
        check_canonical_field("version", &self.version)?;
        if let Some(ref min_v) = self.min_upgradable_version {
            check_canonical_field("min_upgradable_version", min_v)?;
        }
        check_canonical_field("install_layout", &self.install_layout)?;
        check_canonical_field("entrypoint", &self.entrypoint)?;
        check_canonical_field("ready_check", &self.ready_check)?;

        let mut sorted = self.files.clone();
        sorted.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));

        let mut out = String::with_capacity(512);
        use std::fmt::Write;
        writeln!(&mut out, "BlackFox/UpdateManifest/v2")?;
        writeln!(&mut out, "product={}", self.product)?;
        writeln!(&mut out, "platform={}", self.platform)?;
        writeln!(&mut out, "channel={}", self.channel)?;
        writeln!(&mut out, "version={}", self.version)?;
        writeln!(&mut out, "release_seq={}", self.release_seq)?;
        writeln!(&mut out, "root_version={}", self.root_version)?;
        writeln!(&mut out, "issued_at_unix={}", self.issued_at_unix)?;
        writeln!(&mut out, "expires_at_unix={}", self.expires_at_unix)?;
        writeln!(
            &mut out,
            "min_upgradable_version={}",
            self.min_upgradable_version.as_deref().unwrap_or("")
        )?;
        writeln!(&mut out, "install_layout={}", self.install_layout)?;
        writeln!(&mut out, "entrypoint={}", self.entrypoint)?;
        writeln!(&mut out, "ready_check={}", self.ready_check)?;
        writeln!(&mut out, "total_size={}", self.total_size)?;
        writeln!(&mut out, "files_count={}", sorted.len())?;
        for f in &sorted {
            check_canonical_field("file.path", &f.path)?;
            check_canonical_field("file.role", &f.role)?;
            check_canonical_field("file.sha256", &f.sha256)?;
            writeln!(
                &mut out,
                "file\t{}\t{}\t{}\t{}",
                f.path, f.role, f.size, f.sha256
            )?;
        }
        Ok(out.into_bytes())
    }

    pub fn validate_structure(&self) -> Result<()> {
        validate_product(&self.product)?;
        ensure!(
            self.platform == PLATFORM_WIN_X64,
            "Неподдерживаемая платформа: {}",
            self.platform
        );
        validate_channel(&self.channel)?;
        number(&self.version).context(crate::i18n::tr("Неверный формат версии"))?;
        if let Some(ref min_v) = self.min_upgradable_version {
            number(min_v).context(crate::i18n::tr("Неверный формат min_upgradable_version"))?;
        }
        ensure!(self.release_seq >= 1, "release_seq должен быть >= 1");
        ensure!(self.root_version >= 1, "root_version должен быть >= 1");
        ensure!(
            self.issued_at_unix < self.expires_at_unix
                && self.expires_at_unix - self.issued_at_unix <= MAX_MANIFEST_TTL_SEC,
            "Недопустимый срок действия манифеста"
        );
        ensure!(
            matches!(self.install_layout.as_str(), "single_exe" | "directory"),
            "Недопустимый install_layout: {}",
            self.install_layout
        );
        ensure!(
            (1..=MAX_FILES).contains(&self.files.len()),
            "Недопустимое количество файлов в манифесте: {}",
            self.files.len()
        );
        let mut seen_ci = HashSet::new();
        let mut prev_path: Option<&[u8]> = None;
        let mut sum_size = 0u64;
        let mut main_exe_matches = 0usize;
        for f in &self.files {
            validate_rel_path(&f.path)?;
            if let Some(prev) = prev_path {
                ensure!(
                    prev < f.path.as_bytes(),
                    "Файлы в манифесте должны быть уникальны и отсортированы по ASCII"
                );
            }
            prev_path = Some(f.path.as_bytes());
            let lower = f.path.to_ascii_lowercase();
            ensure!(
                seen_ci.insert(lower),
                "Конфликт имён файлов без учёта регистра (NTFS): {}",
                f.path
            );
            ensure!(f.size > 0, "Пустой файл запрещён: {}", f.path);
            ensure!(
                is_lower_hex_sha256(&f.sha256),
                "Некорректный SHA-256 hex в манифесте для {}",
                f.path
            );
            sum_size = sum_size
                .checked_add(f.size)
                .ok_or_else(|| anyhow!("Переполнение total_size"))?;
            if f.role == "main_exe" && f.path == self.entrypoint {
                main_exe_matches += 1;
            }
        }
        ensure!(
            sum_size == self.total_size && self.total_size <= max_package_size(&self.product),
            "Недопустимый общий размер пакета"
        );
        ensure!(
            main_exe_matches == 1,
            "entrypoint должен совпадать ровно с одним файлом role=main_exe"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestV2 {
    pub schema: String,
    pub signed: SignedManifest,
    pub signatures: Vec<SignatureEntry>,
}

impl ManifestV2 {
    pub fn sign(key: &Ed25519KeyPair, mut signed: SignedManifest) -> Result<Self> {
        signed
            .files
            .sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        signed.total_size = signed.files.iter().map(|f| f.size).sum();
        signed.validate_structure()?;
        let preimage = signed.canonical_bytes()?;
        let sig = code(key.sign(&preimage).as_ref());
        let key_id = key_id_from_public(key.public_key().as_ref());
        Ok(Self {
            schema: MANIFEST_SCHEMA.into(),
            signed,
            signatures: vec![SignatureEntry {
                key_id,
                alg: "ed25519".into(),
                sig,
            }],
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_METADATA_SIZE,
            "Манифест превышает лимит 64 КиБ"
        );
        let m: Self =
            serde_json::from_slice(bytes).context(crate::i18n::tr("Ошибка JSON манифеста v2"))?;
        ensure!(m.schema == MANIFEST_SCHEMA, "Неверная схема манифеста v2");
        Ok(m)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootKey {
    pub key_id: String,
    pub alg: String,
    pub public: String,
    pub products: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRoot {
    pub root_version: u64,
    pub issued_at_unix: u64,
    pub expires_at_unix: u64,
    pub threshold: u32,
    pub keys: Vec<RootKey>,
    #[serde(default)]
    pub revoked_key_ids: Vec<String>,
}

impl SignedRoot {
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        let mut keys = self.keys.clone();
        keys.sort_by(|a, b| a.key_id.as_bytes().cmp(b.key_id.as_bytes()));
        let mut revoked = self.revoked_key_ids.clone();
        revoked.sort();
        revoked.dedup();

        let mut out = String::with_capacity(512);
        use std::fmt::Write;
        writeln!(&mut out, "BlackFox/UpdateRoot/v2")?;
        writeln!(&mut out, "root_version={}", self.root_version)?;
        writeln!(&mut out, "issued_at_unix={}", self.issued_at_unix)?;
        writeln!(&mut out, "expires_at_unix={}", self.expires_at_unix)?;
        writeln!(&mut out, "threshold={}", self.threshold)?;
        writeln!(&mut out, "keys_count={}", keys.len())?;
        for k in &keys {
            check_canonical_field("key.key_id", &k.key_id)?;
            check_canonical_field("key.alg", &k.alg)?;
            check_canonical_field("key.public", &k.public)?;
            let mut prods = k.products.clone();
            prods.sort();
            for p in &prods {
                check_canonical_field("key.product", p)?;
            }
            writeln!(
                &mut out,
                "key\t{}\t{}\t{}\t{}",
                k.key_id,
                k.alg,
                k.public,
                prods.join(",")
            )?;
        }
        writeln!(&mut out, "revoked_count={}", revoked.len())?;
        for r in &revoked {
            check_canonical_field("revoked_key_id", r)?;
            writeln!(&mut out, "revoked\t{r}")?;
        }
        Ok(out.into_bytes())
    }

    pub fn validate_structure(&self) -> Result<()> {
        ensure!(self.root_version >= 1, "root_version должен быть >= 1");
        ensure!(self.threshold >= 1, "threshold должен быть >= 1");
        ensure!(!self.keys.is_empty(), "root.v2.json не содержит ключей");
        ensure!(
            self.issued_at_unix < self.expires_at_unix
                && self.expires_at_unix - self.issued_at_unix <= MAX_ROOT_TTL_SEC,
            "Недопустимый срок действия root.v2.json"
        );
        let mut seen = HashSet::new();
        for k in &self.keys {
            ensure!(k.alg == "ed25519", "Неподдерживаемый алгоритм ключа");
            let pub_bytes = B64
                .decode(&k.public)
                .context(crate::i18n::tr("Некорректный base64 открытого ключа"))?;
            ensure!(
                pub_bytes.len() == 32,
                "Открытый ключ Ed25519 должен быть 32 байта"
            );
            let expected_id = key_id_from_public(&pub_bytes);
            ensure!(
                k.key_id == expected_id,
                "key_id не соответствует открытому ключу"
            );
            ensure!(seen.insert(k.key_id.clone()), "Дубликат key_id в root");
            ensure!(!k.products.is_empty(), "Список продуктов ключа пуст");
            for p in &k.products {
                validate_product(p)?;
            }
        }
        Ok(())
    }

    fn active_keys_for(&self, product: Option<&str>) -> Vec<&RootKey> {
        self.keys
            .iter()
            .filter(|k| {
                !self.revoked_key_ids.iter().any(|r| r == &k.key_id)
                    && product.is_none_or(|p| k.products.iter().any(|kp| kp == p))
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootV2 {
    pub schema: String,
    pub signed: SignedRoot,
    pub signatures: Vec<SignatureEntry>,
}

impl RootV2 {
    #[allow(dead_code)]
    pub fn sign(keys: &[&Ed25519KeyPair], signed: SignedRoot) -> Result<Self> {
        signed.validate_structure()?;
        let preimage = signed.canonical_bytes()?;
        let mut signatures = Vec::with_capacity(keys.len());
        for key in keys {
            signatures.push(SignatureEntry {
                key_id: key_id_from_public(key.public_key().as_ref()),
                alg: "ed25519".into(),
                sig: code(key.sign(&preimage).as_ref()),
            });
        }
        Ok(Self {
            schema: ROOT_SCHEMA.into(),
            signed,
            signatures,
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_METADATA_SIZE,
            "root.v2.json превышает лимит 64 КиБ"
        );
        let r: Self =
            serde_json::from_slice(bytes).context(crate::i18n::tr("Ошибка JSON root.v2.json"))?;
        ensure!(r.schema == ROOT_SCHEMA, "Неверная схема root.v2.json");
        r.signed.validate_structure()?;
        Ok(r)
    }

    /// Creates a trusted root v1 anchor from the embedded Stage-1 `PUBLIC` base64url key.
    pub fn bootstrap_from_public(public_b64: &str) -> Result<Self> {
        ensure!(!public_b64.is_empty(), "Нет встроенного ключа владельца");
        let pub_bytes = B64
            .decode(public_b64)
            .context(crate::i18n::tr("Некорректный встроенный открытый ключ"))?;
        ensure!(pub_bytes.len() == 32, "Неверная длина встроенного ключа");
        let key_id = key_id_from_public(&pub_bytes);
        Ok(Self {
            schema: ROOT_SCHEMA.into(),
            signed: SignedRoot {
                root_version: 1,
                issued_at_unix: 1,
                expires_at_unix: 1 + MAX_ROOT_TTL_SEC,
                threshold: 1,
                keys: vec![RootKey {
                    key_id,
                    alg: "ed25519".into(),
                    public: public_b64.to_owned(),
                    products: vec![PRODUCT_ONEPC.into(), PRODUCT_LINK.into()],
                }],
                revoked_key_ids: vec![],
            },
            signatures: vec![],
        })
    }
}

fn verify_threshold_sigs(
    allowed_keys: &[&RootKey],
    threshold: u32,
    preimage: &[u8],
    signatures: &[SignatureEntry],
) -> Result<()> {
    let mut valid_ids = HashSet::new();
    for s in signatures {
        if s.alg != "ed25519" {
            continue;
        }
        let Some(k) = allowed_keys.iter().find(|k| k.key_id == s.key_id) else {
            continue;
        };
        let Ok(pub_bytes) = B64.decode(&k.public) else {
            continue;
        };
        let Ok(sig_bytes) = B64.decode(&s.sig) else {
            continue;
        };
        if signature::UnparsedPublicKey::new(&signature::ED25519, &pub_bytes)
            .verify(preimage, &sig_bytes)
            .is_ok()
        {
            valid_ids.insert(k.key_id.clone());
        }
    }
    ensure!(
        valid_ids.len() >= threshold as usize,
        "Недостаточно действительных подписей Ed25519 ({} < {})",
        valid_ids.len(),
        threshold
    );
    Ok(())
}

/// Verifies TUF-style step-by-step root key rotation (`root_version = N -> N + 1`).
pub fn verify_root_upgrade(current: &RootV2, next: &RootV2, now_unix: u64) -> Result<()> {
    ensure!(next.schema == ROOT_SCHEMA, "Неверная схема root.v2.json");
    next.signed.validate_structure()?;
    ensure!(
        next.signed.root_version == current.signed.root_version + 1,
        "Обновление root должно идти строго шагом +1 ({} -> {})",
        current.signed.root_version,
        next.signed.root_version
    );
    ensure!(
        next.signed.issued_at_unix <= now_unix.saturating_add(CLOCK_SKEW_GRACE_SEC),
        "root.v2.json выпущен в будущем"
    );
    ensure!(
        now_unix <= next.signed.expires_at_unix,
        "Срок действия root.v2.json истёк"
    );
    let preimage = next.signed.canonical_bytes()?;
    // Must be signed by current active keys (continuity) AND new active keys (possession).
    let current_active = current.signed.active_keys_for(None);
    verify_threshold_sigs(
        &current_active,
        current.signed.threshold,
        &preimage,
        &next.signatures,
    )
    .context(crate::i18n::tr(
        "Новый root не подтверждён действующим ключом",
    ))?;
    let next_active = next.signed.active_keys_for(None);
    verify_threshold_sigs(
        &next_active,
        next.signed.threshold,
        &preimage,
        &next.signatures,
    )
    .context(crate::i18n::tr("Новый root не подтверждён новым ключом"))?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductState {
    pub channel: String,
    #[serde(default)]
    pub installed_version: Option<String>,
    #[serde(default)]
    pub high_water_seq: u64,
    #[serde(default)]
    pub high_water_version: Option<String>,
    #[serde(default)]
    pub last_verified_unix: u64,
    #[serde(default)]
    pub failed_version: Option<String>,
}

impl Default for ProductState {
    fn default() -> Self {
        Self {
            channel: CHANNEL_STABLE.into(),
            installed_version: None,
            high_water_seq: 0,
            high_water_version: None,
            last_verified_unix: 0,
            failed_version: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    pub schema: String,
    pub root_version: u64,
    #[serde(default)]
    pub products: HashMap<String, ProductState>,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            schema: STATE_SCHEMA.into(),
            root_version: 1,
            products: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyMode {
    Install,
    Update,
    CacheOnly,
}

/// Full TUF-style verification of a manifest v2:
/// signature, product/channel binding, expiry/freeze + monotonic clock, rollback, and paths.
pub fn verify_manifest(
    root: &RootV2,
    state: Option<&ProductState>,
    manifest: &ManifestV2,
    expected_product: &str,
    expected_channel: &str,
    now_unix: u64,
    mode: VerifyMode,
) -> Result<()> {
    ensure!(
        manifest.schema == MANIFEST_SCHEMA,
        "Неверная схема манифеста"
    );
    manifest.signed.validate_structure()?;
    ensure!(
        manifest.signed.product == expected_product,
        "Несовпадение продукта манифеста: ожидался {expected_product}, получен {}",
        manifest.signed.product
    );
    ensure!(
        manifest.signed.channel == expected_channel,
        "Несовпадение канала: ожидался {expected_channel}, получен {}",
        manifest.signed.channel
    );
    ensure!(
        manifest.signed.root_version <= root.signed.root_version,
        "Манифест требует более новый root_version ({} > {})",
        manifest.signed.root_version,
        root.signed.root_version
    );
    ensure!(
        manifest.signed.issued_at_unix <= now_unix.saturating_add(CLOCK_SKEW_GRACE_SEC),
        "Манифест выпущен в будущем (проверьте системные часы)"
    );
    // Monotonic clock protection against rolling back the system clock to bypass expiry.
    let effective_now = state.map_or(now_unix, |st| now_unix.max(st.last_verified_unix));
    ensure!(
        effective_now <= manifest.signed.expires_at_unix,
        "manifest_expired: срок действия манифеста истёк"
    );
    let preimage = manifest.signed.canonical_bytes()?;
    let keys = root.signed.active_keys_for(Some(expected_product));
    ensure!(
        !keys.is_empty(),
        "Нет активных ключей root для продукта {expected_product}"
    );
    verify_threshold_sigs(
        &keys,
        root.signed.threshold,
        &preimage,
        &manifest.signatures,
    )
    .context(crate::i18n::tr("Неверная подпись манифеста v2"))?;

    if mode != VerifyMode::CacheOnly
        && let Some(st) = state
    {
        if st.installed_version.is_some() {
            ensure!(
                st.channel == expected_channel,
                "Переключение канала {} -> {} требует явного согласия",
                st.channel,
                expected_channel
            );
        }
        ensure!(
            manifest.signed.release_seq > st.high_water_seq,
            "Запрещён откат release_seq ({} <= {})",
            manifest.signed.release_seq,
            st.high_water_seq
        );
        let cand_ver = number(&manifest.signed.version)?;
        if let Some(ref hwv) = st.high_water_version {
            ensure!(
                cand_ver > number(hwv)?,
                "Запрещён откат относительно high_water_version ({} <= {hwv})",
                manifest.signed.version
            );
        }
        if mode == VerifyMode::Update {
            let installed = st
                .installed_version
                .as_deref()
                .context(crate::i18n::tr("Продукт ещё не установлен"))?;
            let inst_ver = number(installed)?;
            ensure!(
                cand_ver > inst_ver,
                "Запрещён откат версии ({} <= {installed})",
                manifest.signed.version
            );
            if let Some(ref min_up) = manifest.signed.min_upgradable_version {
                ensure!(
                    inst_ver >= number(min_up)?,
                    "Текущая версия {installed} ниже минимальной для автообновления ({min_up})"
                );
            }
        }
    }
    Ok(())
}

/// Verifies every file listed in `manifest` inside `files_dir` by size and SHA-256.
pub fn verify_files_dir(files_dir: &Path, manifest: &ManifestV2) -> Result<()> {
    for entry in &manifest.signed.files {
        let full = rel_to_os_path(files_dir, &entry.path)?;
        ensure!(full.is_file(), "Отсутствует файл пакета: {}", entry.path);
        let (size, sha) = sha256_file_hex(&full)?;
        ensure!(
            size == entry.size && sha == entry.sha256,
            "Неверный размер или SHA-256 файла {}",
            entry.path
        );
    }
    Ok(())
}

/// Scans a release directory and builds a `SignedManifest` ready to sign.
#[allow(clippy::too_many_arguments)]
pub fn build_signed_manifest_from_dir(
    dir: &Path,
    product: &str,
    channel: &str,
    version: &str,
    release_seq: u64,
    root_version: u64,
    ttl_sec: u64,
    install_layout: &str,
    entrypoint: &str,
    ready_check: &str,
    min_upgradable_version: Option<String>,
) -> Result<SignedManifest> {
    validate_product(product)?;
    validate_channel(channel)?;
    number(version)?;
    let mut files = Vec::new();
    collect_files(dir, dir, entrypoint, &mut files)?;
    files.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    let total_size = files.iter().map(|f| f.size).sum();
    let now = unix_now();
    let signed = SignedManifest {
        product: product.into(),
        platform: PLATFORM_WIN_X64.into(),
        channel: channel.into(),
        version: version.into(),
        release_seq,
        root_version,
        issued_at_unix: now,
        expires_at_unix: now.saturating_add(ttl_sec),
        min_upgradable_version,
        install_layout: install_layout.into(),
        entrypoint: entrypoint.into(),
        ready_check: ready_check.into(),
        files,
        total_size,
    };
    signed.validate_structure()?;
    Ok(signed)
}

fn collect_files(
    root: &Path,
    cur: &Path,
    entrypoint: &str,
    out: &mut Vec<FileEntry>,
) -> Result<()> {
    for item in fs::read_dir(cur)? {
        let item = item?;
        let path = item.path();
        ensure!(
            !is_reparse_point(&path)?,
            "Reparse point в папке релиза запрещён: {}",
            path.display()
        );
        let name = item.file_name().to_string_lossy().into_owned();
        if name == "manifest.v2.json" || name.ends_with(".sig") || name.starts_with(".update-") {
            continue;
        }
        if path.is_dir() {
            collect_files(root, &path, entrypoint, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            validate_rel_path(&rel)?;
            let (size, sha256) = sha256_file_hex(&path)?;
            let role = if rel == entrypoint {
                "main_exe"
            } else if rel.to_ascii_lowercase().ends_with(".exe") {
                "companion_exe"
            } else if rel.starts_with("docs/") {
                "doc"
            } else {
                "asset"
            };
            out.push(FileEntry {
                path: rel,
                role: role.into(),
                size,
                sha256,
            });
        }
    }
    Ok(())
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow!("Ошибка генератора случайных чисел"))?;
    Ok(hex_lower(&buf))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpdateTx {
    version: String,
    backup_dir: String,
    stage_dir: String,
    files: Vec<String>,
    had_manifest: bool,
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context(crate::i18n::tr("Нет родительского каталога"))?;
    fs::create_dir_all(parent)?;
    ensure!(
        !is_reparse_point(path)?,
        "Целевой файл является reparse point: {}",
        path.display()
    );
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    let _ = private_acl(tmp.path());
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

/// Recovers any incomplete multi-file directory transaction left after a crash/power loss.
pub fn recover_incomplete_tx(install_dir: &Path) -> Result<bool> {
    let tx_path = install_dir.join(".update-tx.json");
    if !tx_path.try_exists()? {
        return Ok(false);
    }
    let tx: UpdateTx = serde_json::from_slice(&fs::read(&tx_path)?)?;
    let backup = install_dir.join(&tx.backup_dir);
    for rel in &tx.files {
        let dst = rel_to_os_path(install_dir, rel)?;
        let bak = rel_to_os_path(&backup, rel)?;
        if bak.exists() {
            if dst.exists() {
                let _ = fs::remove_file(&dst);
            }
            ensure_parent_dir(&dst)?;
            fs::rename(&bak, &dst)?;
        }
    }
    let manifest_dst = install_dir.join("manifest.v2.json");
    let manifest_bak = backup.join("manifest.v2.json");
    if tx.had_manifest && manifest_bak.exists() {
        if manifest_dst.exists() {
            let _ = fs::remove_file(&manifest_dst);
        }
        fs::rename(&manifest_bak, &manifest_dst)?;
    }
    let _ = fs::remove_file(&tx_path);
    let _ = fs::remove_dir_all(install_dir.join(&tx.stage_dir));
    let _ = fs::remove_dir_all(&backup);
    Ok(true)
}

/// Transactional multi-file replacement in Windows with rollback on any error or failed ready_check.
pub fn stage_and_replace_dir(
    install_dir: &Path,
    source_files_dir: &Path,
    manifest: &ManifestV2,
    ready_check: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    fs::create_dir_all(install_dir)?;
    ensure!(
        !is_reparse_point(install_dir)?,
        "Каталог установки является reparse point"
    );
    let _ = recover_incomplete_tx(install_dir);

    verify_files_dir(source_files_dir, manifest)?;

    let rand_id = random_hex(8)?;
    let stage_name = format!(".update-stage-{rand_id}");
    let backup_name = format!(".update-backup-{rand_id}");
    let stage_dir = install_dir.join(&stage_name);
    let backup_dir = install_dir.join(&backup_name);
    fs::create_dir_all(&stage_dir)?;
    let _ = private_acl(&stage_dir);
    fs::create_dir_all(&backup_dir)?;
    let _ = private_acl(&backup_dir);

    // Copy verified files to same-volume stage dir and sync_all.
    let stage_res = (|| -> Result<()> {
        for f in &manifest.signed.files {
            let src = rel_to_os_path(source_files_dir, &f.path)?;
            let dst = rel_to_os_path(&stage_dir, &f.path)?;
            ensure_parent_dir(&dst)?;
            let mut input = File::open(&src)?;
            let mut output = File::create(&dst)?;
            std::io::copy(&mut input, &mut output)?;
            output.sync_all()?;
        }
        verify_files_dir(&stage_dir, manifest)?;
        let m_bytes = serde_json::to_vec_pretty(manifest)?;
        let mut mf = File::create(stage_dir.join("manifest.v2.json"))?;
        mf.write_all(&m_bytes)?;
        mf.sync_all()?;
        Ok(())
    })();
    if let Err(e) = stage_res {
        let _ = fs::remove_dir_all(&stage_dir);
        let _ = fs::remove_dir_all(&backup_dir);
        return Err(e);
    }

    let manifest_dst = install_dir.join("manifest.v2.json");
    let had_manifest = manifest_dst.try_exists()?;
    let tx = UpdateTx {
        version: manifest.signed.version.clone(),
        backup_dir: backup_name.clone(),
        stage_dir: stage_name.clone(),
        files: manifest
            .signed
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect(),
        had_manifest,
    };
    let tx_path = install_dir.join(".update-tx.json");
    write_atomic_private(&tx_path, &serde_json::to_vec_pretty(&tx)?)?;

    // Phase 1: move existing files into backup_dir.
    let mut backed_up = Vec::new();
    let mut manifest_backed_up = false;
    let phase1 = (|| -> Result<()> {
        for f in &manifest.signed.files {
            let target = rel_to_os_path(install_dir, &f.path)?;
            if target.exists() {
                let bak = rel_to_os_path(&backup_dir, &f.path)?;
                ensure_parent_dir(&bak)?;
                fs::rename(&target, &bak).with_context(|| {
                    crate::i18n::trs(format!("Файл занят или недоступен для замены: {}", f.path))
                })?;
                backed_up.push(f.path.clone());
            }
        }
        if had_manifest {
            fs::rename(&manifest_dst, backup_dir.join("manifest.v2.json"))?;
            manifest_backed_up = true;
        }
        Ok(())
    })();
    if let Err(e) = phase1 {
        for rel in backed_up.iter().rev() {
            if let (Ok(dst), Ok(bak)) = (
                rel_to_os_path(install_dir, rel),
                rel_to_os_path(&backup_dir, rel),
            ) {
                let _ = fs::rename(bak, dst);
            }
        }
        if manifest_backed_up {
            let _ = fs::rename(backup_dir.join("manifest.v2.json"), &manifest_dst);
        }
        let _ = fs::remove_file(&tx_path);
        let _ = fs::remove_dir_all(&stage_dir);
        let _ = fs::remove_dir_all(&backup_dir);
        return Err(e);
    }

    // Phase 2 & 3 & 4: move new files in, verify main/companion SHA-256, run ready_check.
    let mut placed = Vec::new();
    let mut manifest_placed = false;
    let apply_res = (|| -> Result<()> {
        for f in &manifest.signed.files {
            let src = rel_to_os_path(&stage_dir, &f.path)?;
            let dst = rel_to_os_path(install_dir, &f.path)?;
            ensure_parent_dir(&dst)?;
            fs::rename(&src, &dst)?;
            placed.push(f.path.clone());
        }
        fs::rename(stage_dir.join("manifest.v2.json"), &manifest_dst)?;
        manifest_placed = true;
        for f in &manifest.signed.files {
            if matches!(f.role.as_str(), "main_exe" | "companion_exe") {
                let dst = rel_to_os_path(install_dir, &f.path)?;
                let (sz, sha) = sha256_file_hex(&dst)?;
                ensure!(
                    sz == f.size && sha == f.sha256,
                    "Пост-проверка SHA-256 не пройдена для {}",
                    f.path
                );
            }
        }
        ready_check(install_dir)
    })();

    if let Err(e) = apply_res {
        for rel in placed.iter().rev() {
            if let Ok(dst) = rel_to_os_path(install_dir, rel) {
                let _ = fs::remove_file(dst);
            }
        }
        if manifest_placed {
            let _ = fs::remove_file(&manifest_dst);
        }
        for rel in backed_up.iter().rev() {
            if let (Ok(dst), Ok(bak)) = (
                rel_to_os_path(install_dir, rel),
                rel_to_os_path(&backup_dir, rel),
            ) {
                let _ = ensure_parent_dir(&dst);
                let _ = fs::rename(bak, dst);
            }
        }
        if manifest_backed_up {
            let _ = fs::rename(backup_dir.join("manifest.v2.json"), &manifest_dst);
        }
        let _ = fs::remove_file(&tx_path);
        let _ = fs::remove_dir_all(&stage_dir);
        let _ = fs::remove_dir_all(&backup_dir);
        return Err(e);
    }

    let _ = fs::remove_file(&tx_path);
    let _ = fs::remove_dir_all(&stage_dir);
    let _ = fs::remove_dir_all(&backup_dir);
    Ok(())
}

/// Catalog summary advertised in `\xffUP2` `UpdateHello` / `UpdateInventory`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CatalogItem {
    pub product: String,
    pub channel: String,
    pub version: String,
    pub release_seq: u64,
}

/// Multi-product verified package cache under `<profile>/updates-cache/`.
pub struct UpdateCache {
    pub root_dir: PathBuf,
    root: Option<RootV2>,
    state: UpdateState,
}

impl UpdateCache {
    pub fn open(profile: &Path, embedded_public: &str) -> Result<Self> {
        let root_dir = profile.join("updates-cache");
        fs::create_dir_all(&root_dir)?;
        let _ = private_acl(&root_dir);

        let root_path = root_dir.join("root.v2.json");
        let root = if root_path.try_exists()? {
            Some(RootV2::from_bytes(&fs::read(&root_path)?)?)
        } else if !embedded_public.is_empty() {
            let r = RootV2::bootstrap_from_public(embedded_public)?;
            write_atomic_private(&root_path, &serde_json::to_vec_pretty(&r)?)?;
            Some(r)
        } else {
            None
        };

        let state_path = root_dir.join("update-state.json");
        let mut state = if state_path.try_exists()? {
            serde_json::from_slice(&fs::read(&state_path)?).unwrap_or_default()
        } else {
            UpdateState::default()
        };
        if let Some(ref r) = root {
            state.root_version = r.signed.root_version;
        }
        Ok(Self {
            root_dir,
            root,
            state,
        })
    }

    pub fn root(&self) -> Option<&RootV2> {
        self.root.as_ref()
    }

    pub fn root_version(&self) -> u64 {
        self.root.as_ref().map_or(0, |r| r.signed.root_version)
    }

    #[allow(dead_code)]
    pub fn set_root_for_bootstrap(&mut self, root: RootV2) -> Result<()> {
        root.signed.validate_structure()?;
        write_atomic_private(
            &self.root_dir.join("root.v2.json"),
            &serde_json::to_vec_pretty(&root)?,
        )?;
        self.store_root_history(&root)?;
        self.state.root_version = root.signed.root_version;
        self.root = Some(root);
        self.save_state()
    }

    fn store_root_history(&self, root: &RootV2) -> Result<()> {
        let hist = self.root_dir.join("root-history");
        fs::create_dir_all(&hist)?;
        write_atomic_private(
            &hist.join(format!("root.v{}.json", root.signed.root_version)),
            &serde_json::to_vec_pretty(root)?,
        )
    }

    pub fn apply_root_upgrade(&mut self, next: RootV2, now_unix: u64) -> Result<()> {
        let current = self
            .root
            .as_ref()
            .context(crate::i18n::tr("Нет корневого доверия root.v2.json"))?;
        verify_root_upgrade(current, &next, now_unix)?;
        write_atomic_private(
            &self.root_dir.join("root.v2.json"),
            &serde_json::to_vec_pretty(&next)?,
        )?;
        self.store_root_history(&next)?;
        self.state.root_version = next.signed.root_version;
        self.root = Some(next);
        self.save_state()
    }

    pub fn roots_since(&self, from_version: u64) -> Vec<RootV2> {
        let current_ver = self.root_version();
        if from_version == 0 || from_version > current_ver {
            return vec![];
        }
        let mut out = Vec::new();
        for v in from_version..=current_ver {
            let p = self
                .root_dir
                .join("root-history")
                .join(format!("root.v{v}.json"));
            if let Ok(bytes) = fs::read(&p)
                && let Ok(r) = RootV2::from_bytes(&bytes)
            {
                out.push(r);
            } else if v == current_ver
                && let Some(ref cur) = self.root
            {
                out.push(cur.clone());
            }
        }
        out
    }

    #[allow(dead_code)]
    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    pub fn product_state(&self, product: &str) -> Option<&ProductState> {
        self.state.products.get(product)
    }

    pub fn save_state(&self) -> Result<()> {
        write_atomic_private(
            &self.root_dir.join("update-state.json"),
            &serde_json::to_vec_pretty(&self.state)?,
        )
    }

    pub fn record_verified_install(
        &mut self,
        product: &str,
        channel: &str,
        version: &str,
        release_seq: u64,
        now_unix: u64,
    ) -> Result<()> {
        let entry = self.state.products.entry(product.into()).or_default();
        entry.channel = channel.into();
        entry.installed_version = Some(version.into());
        entry.high_water_seq = entry.high_water_seq.max(release_seq);
        let replace_hwv = entry
            .high_water_version
            .as_deref()
            .is_none_or(|old| number(version).ok() > number(old).ok());
        if replace_hwv {
            entry.high_water_version = Some(version.into());
        }
        entry.last_verified_unix = entry.last_verified_unix.max(now_unix);
        entry.failed_version = None;
        self.save_state()
    }

    pub fn record_failed_version(&mut self, product: &str, version: &str) -> Result<()> {
        let entry = self.state.products.entry(product.into()).or_default();
        entry.failed_version = Some(version.into());
        self.save_state()
    }

    pub fn package_dir(&self, product: &str, channel: &str) -> PathBuf {
        self.root_dir.join(product).join(channel)
    }

    pub fn manifest_path(&self, product: &str, channel: &str) -> PathBuf {
        self.package_dir(product, channel).join("manifest.v2.json")
    }

    pub fn files_dir(&self, product: &str, channel: &str) -> PathBuf {
        self.package_dir(product, channel).join("files")
    }

    pub fn get_manifest(&self, product: &str, channel: &str) -> Result<Option<ManifestV2>> {
        validate_product(product)?;
        validate_channel(channel)?;
        let p = self.manifest_path(product, channel);
        if !p.try_exists()? {
            return Ok(None);
        }
        Ok(Some(ManifestV2::from_bytes(&fs::read(p)?)?))
    }

    pub fn catalog(&self) -> Vec<CatalogItem> {
        let mut items = Vec::new();
        for product in [PRODUCT_ONEPC, PRODUCT_LINK] {
            for channel in [CHANNEL_STABLE, CHANNEL_BETA] {
                if let Ok(Some(m)) = self.get_manifest(product, channel) {
                    items.push(CatalogItem {
                        product: m.signed.product,
                        channel: m.signed.channel,
                        version: m.signed.version,
                        release_seq: m.signed.release_seq,
                    });
                }
            }
        }
        items
    }

    fn total_cache_bytes(&self, exclude: Option<(&str, &str)>) -> u64 {
        let mut sum = 0u64;
        for product in [PRODUCT_ONEPC, PRODUCT_LINK] {
            for channel in [CHANNEL_STABLE, CHANNEL_BETA] {
                if exclude == Some((product, channel)) {
                    continue;
                }
                if let Ok(Some(m)) = self.get_manifest(product, channel) {
                    sum = sum.saturating_add(m.signed.total_size);
                }
            }
        }
        sum
    }

    /// Validates a signed manifest and its files directory, then atomically imports them into cache.
    pub fn import_package(
        &mut self,
        manifest: &ManifestV2,
        source_files_dir: &Path,
        now_unix: u64,
    ) -> Result<()> {
        let root = self.root.as_ref().context(crate::i18n::tr(
            "Нет встроенного ключа владельца (root.v2.json)",
        ))?;
        verify_manifest(
            root,
            self.product_state(&manifest.signed.product),
            manifest,
            &manifest.signed.product,
            &manifest.signed.channel,
            now_unix,
            VerifyMode::CacheOnly,
        )?;
        verify_files_dir(source_files_dir, manifest)?;

        let existing_bytes =
            self.total_cache_bytes(Some((&manifest.signed.product, &manifest.signed.channel)));
        ensure!(
            existing_bytes.saturating_add(manifest.signed.total_size) <= MAX_CACHE_QUOTA_BYTES,
            "Превышена квота кэша обновлений 512 МиБ"
        );

        let pkg_dir = self.package_dir(&manifest.signed.product, &manifest.signed.channel);
        let files_dst = pkg_dir.join("files");
        let tmp_files = pkg_dir.join(format!(".import-{}", random_hex(6)?));
        fs::create_dir_all(&tmp_files)?;
        let copy_res = (|| -> Result<()> {
            for entry in &manifest.signed.files {
                let src = rel_to_os_path(source_files_dir, &entry.path)?;
                let dst = rel_to_os_path(&tmp_files, &entry.path)?;
                ensure_parent_dir(&dst)?;
                fs::copy(&src, &dst)?;
            }
            verify_files_dir(&tmp_files, manifest)?;
            Ok(())
        })();
        if let Err(e) = copy_res {
            let _ = fs::remove_dir_all(&tmp_files);
            return Err(e);
        }
        if files_dst.exists() {
            let _ = fs::remove_dir_all(&files_dst);
        }
        fs::rename(&tmp_files, &files_dst)?;
        write_atomic_private(
            &pkg_dir.join("manifest.v2.json"),
            &serde_json::to_vec_pretty(manifest)?,
        )?;
        Ok(())
    }
}
