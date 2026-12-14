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
    let exe = env::args_os().nth(2).context("Укажите путь к EXE")?;
    let exe = Path::new(&exe);
    ensure!(fs::metadata(exe)?.len() <= MAX as u64);
    let data = fs::read(exe)?;
    ensure!(
        data == fs::read(env::current_exe()?)?,
        "Подписывайте сборку её собственной командой --release-sign"
    );
    let m = Manifest::sign(&key, VERSION, &data);
    m.verify(PUBLIC)?;
    let mut tmp = tempfile::NamedTempFile::new_in(exe.canonicalize()?.parent().unwrap())?;
    tmp.write_all(&serde_json::to_vec(&m)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(exe.with_extension("exe.sig"))?;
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
