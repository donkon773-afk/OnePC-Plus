use crate::{
    store::{private_acl, protect},
    wire::code,
};
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::{
    rand::SystemRandom,
    signature::{self, Ed25519KeyPair, KeyPair},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{env, fs, io::Write, path::Path};

pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("ONEPC_BUILD"));
pub const PUBLIC: &str = env!("ONEPC_KEY");
pub const MAX: usize = 128 * 1024 * 1024;

pub(crate) fn number(s: &str) -> Result<(semver::Version, u64)> {
    let mut version = semver::Version::parse(s)?;
    let build = version.build.as_str().parse::<u64>()?;
    ensure!(version.build.as_str() == build.to_string());
    version.build = semver::BuildMetadata::EMPTY;
    Ok((version, build))
}
pub fn newer(candidate: &str, current: &str) -> Result<bool> {
    Ok(number(candidate)? > number(current)?)
}
#[derive(Serialize, Deserialize, Clone)]
pub struct Manifest {
    pub version: String,
    pub size: usize,
    digest: String,
    signature: String,
}
impl Manifest {
    fn message(&self) -> String {
        format!(
            "OnePC Plus/Windows/x64/1\n{}\n{}\n{}",
            self.version, self.size, self.digest
        )
    }
    pub(super) fn sign(key: &Ed25519KeyPair, version: &str, data: &[u8]) -> Self {
        let mut m = Self {
            version: version.into(),
            size: data.len(),
            digest: code(&Sha256::digest(data)),
            signature: String::new(),
        };
        m.signature = code(key.sign(m.message().as_bytes()).as_ref());
        m
    }
    pub fn verify(&self, public: &str) -> Result<()> {
        ensure!(!public.is_empty(), "Нет встроенного ключа владельца");
        ensure!(
            (1..=MAX).contains(&self.size),
            "Недопустимый размер обновления"
        );
        signature::UnparsedPublicKey::new(&signature::ED25519, B64.decode(public)?)
            .verify(self.message().as_bytes(), &B64.decode(&self.signature)?)
            .map_err(|_| anyhow!("Неверная подпись обновления"))
    }
    pub fn check(&self, data: &[u8]) -> Result<()> {
        ensure!(
            self.size == data.len() && self.digest == code(&Sha256::digest(data)),
            "EXE не соответствует подписи"
        );
        Ok(())
    }
}

fn parse_flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn command(sign: bool) -> Result<()> {
    let dir = Path::new(".release-key");
    let path = dir.join("owner.dpapi");
    if !sign {
        fs::create_dir_all(dir)?;
        if !path.try_exists()? {
            ensure!(
                !Path::new("release.pub").try_exists()? && PUBLIC.is_empty(),
                "Открытый ключ уже задан"
            );
            let secret = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                .map_err(|_| anyhow!("Ed25519"))?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            private_acl(tmp.path())?;
            tmp.write_all(&protect(secret.as_ref().to_vec(), true)?)?;
            tmp.as_file().sync_all()?;
            tmp.persist_noclobber(&path)?;
        }
    }
    let key = Ed25519KeyPair::from_pkcs8(&protect(fs::read(path)?, false)?)
        .map_err(|_| anyhow!("Ошибка ключа Ed25519"))?;
    let public = code(key.public_key().as_ref());
    if !sign {
        if Path::new("release.pub").try_exists()? {
            ensure!(fs::read_to_string("release.pub")? == public);
        } else {
            fs::File::create_new("release.pub")?.write_all(public.as_bytes())?;
        }
        return Ok(());
    }
    ensure!(public == PUBLIC, "Пересоберите с release.pub владельца");
    let args: Vec<String> = env::args().skip(2).collect();
    if let Some(release_dir) = parse_flag(&args, "--dir") {
        let product =
            parse_flag(&args, "--product").unwrap_or_else(|| crate::update_v2::PRODUCT_LINK.into());
        let channel = parse_flag(&args, "--channel")
            .unwrap_or_else(|| crate::update_v2::CHANNEL_STABLE.into());
        let version = parse_flag(&args, "--version").unwrap_or_else(|| VERSION.into());
        let seq: u64 = parse_flag(&args, "--seq")
            .as_deref()
            .unwrap_or("1")
            .parse()
            .context(crate::i18n::tr("Неверный --seq"))?;
        let ttl_days: u64 = parse_flag(&args, "--ttl-days")
            .as_deref()
            .unwrap_or(if channel == crate::update_v2::CHANNEL_BETA {
                "30"
            } else {
                "90"
            })
            .parse()
            .context(crate::i18n::tr("Неверный --ttl-days"))?;
        let entrypoint = parse_flag(&args, "--entrypoint").unwrap_or_else(|| {
            if product == crate::update_v2::PRODUCT_LINK {
                "bflink.exe".into()
            } else {
                "onepc-plus.exe".into()
            }
        });
        let layout = parse_flag(&args, "--layout").unwrap_or_else(|| {
            if product == crate::update_v2::PRODUCT_LINK {
                "directory".into()
            } else {
                "single_exe".into()
            }
        });
        let dir_path = Path::new(&release_dir);
        let signed = crate::update_v2::build_signed_manifest_from_dir(
            dir_path,
            &product,
            &channel,
            &version,
            seq,
            1,
            ttl_days.saturating_mul(86_400),
            &layout,
            &entrypoint,
            "ready_file_v1",
            None,
        )?;
        let manifest_v2 = crate::update_v2::ManifestV2::sign(&key, signed)?;
        let root = crate::update_v2::RootV2::bootstrap_from_public(PUBLIC)?;
        crate::update_v2::verify_manifest(
            &root,
            None,
            &manifest_v2,
            &product,
            &channel,
            crate::update_v2::unix_now(),
            crate::update_v2::VerifyMode::CacheOnly,
        )?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir_path)?;
        tmp.write_all(&serde_json::to_vec_pretty(&manifest_v2)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(dir_path.join("manifest.v2.json"))?;
        return Ok(());
    }
    let exe = env::args_os()
        .nth(2)
        .context(crate::i18n::tr("Укажите путь к EXE"))?;
    let exe = Path::new(&exe);
    ensure!(fs::metadata(exe)?.len() <= MAX as u64);
    let data = fs::read(exe)?;
    ensure!(
        data == fs::read(env::current_exe()?)?,
        "Подписывайте сборку её собственной командой --release-sign"
    );
    let m = Manifest::sign(&key, VERSION, &data);
    m.verify(PUBLIC)?;
    let parent = exe.canonicalize()?.parent().unwrap().to_path_buf();
    let mut tmp = tempfile::NamedTempFile::new_in(&parent)?;
    tmp.write_all(&serde_json::to_vec(&m)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(exe.with_extension("exe.sig"))?;

    // Also emit manifest.v2.json alongside the legacy v1 .sig for \xffUP2 peers.
    let (_, build_num) = number(VERSION)?;
    let seq = parse_flag(&args, "--seq")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| build_num.max(1));
    let channel =
        parse_flag(&args, "--channel").unwrap_or_else(|| crate::update_v2::CHANNEL_STABLE.into());
    let ttl_sec = if channel == crate::update_v2::CHANNEL_BETA {
        crate::update_v2::DEFAULT_BETA_TTL_SEC
    } else {
        crate::update_v2::DEFAULT_STABLE_TTL_SEC
    };
    let exe_name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("onepc-plus.exe")
        .to_owned();
    let now = crate::update_v2::unix_now();
    let signed_v2 = crate::update_v2::SignedManifest {
        product: crate::update_v2::PRODUCT_ONEPC.into(),
        platform: crate::update_v2::PLATFORM_WIN_X64.into(),
        channel,
        version: VERSION.into(),
        release_seq: seq,
        root_version: 1,
        issued_at_unix: now,
        expires_at_unix: now.saturating_add(ttl_sec),
        min_upgradable_version: None,
        install_layout: "single_exe".into(),
        entrypoint: exe_name.clone(),
        ready_check: "ready_file_v1".into(),
        files: vec![crate::update_v2::FileEntry {
            path: exe_name,
            role: "main_exe".into(),
            size: data.len() as u64,
            sha256: crate::update_v2::hex_lower(&Sha256::digest(&data)),
        }],
        total_size: data.len() as u64,
    };
    let manifest_v2 = crate::update_v2::ManifestV2::sign(&key, signed_v2)?;
    let mut tmp_v2 = tempfile::NamedTempFile::new_in(&parent)?;
    tmp_v2.write_all(&serde_json::to_vec_pretty(&manifest_v2)?)?;
    tmp_v2.as_file().sync_all()?;
    tmp_v2.persist(parent.join("manifest.v2.json"))?;
    Ok(())
}
pub fn cli() {
    let sign = match env::args_os().nth(1).as_deref().and_then(|s| s.to_str()) {
        Some("--release-keygen") => false,
        Some("--release-sign") => true,
        _ => return,
    };
    if let Err(e) = command(sign) {
        eprintln!("{e:#}");
        std::process::exit(1)
    }
    std::process::exit(0)
}
