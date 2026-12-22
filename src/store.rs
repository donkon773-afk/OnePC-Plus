use crate::{
    node::{Access, Peer},
    wire::Key,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{Authorization::*, Cryptography::*, *},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Device {
    pub peer: Peer,
    pub name: String,
    pub access: Access,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    pub private: Key,
    pub public: Key,
    #[serde(default)]
    pub owners: Vec<crate::unified::Owner>,
    pub incoming: Vec<Device>,
    pub outgoing: Vec<Device>,
    #[serde(default)]
    pub allow_link_local: bool,
    #[serde(default)]
    pub link_allowed_peers: Vec<Key>,
    #[serde(default)]
    pub link_install_dir: Option<String>,
    /// «Доверенная пара»: агенту с этих ПК команды и правки здесь разрешены без подтверждения владельца.
    #[serde(default)]
    pub agent_trusted_peers: Vec<Key>,
    /// Приложениям нейросетей разрешено вызывать инструменты агента через MCP (`onepc-plus.exe mcp`).
    #[serde(default)]
    pub agent_mcp_enabled: bool,
    /// Шаблоны программ, которые заданиям кластера разрешено запускать на этом ПК.
    #[serde(default)]
    pub cluster_tools: Vec<crate::cluster_tools::Allowed>,
}

fn checked(ok: i32) -> Result<()> {
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
// DPAPI in current-user scope, including the permission records.
pub(crate) fn protect(bytes: Vec<u8>, save: bool) -> Result<Vec<u8>> {
    protect_with_entropy(bytes, None, save)
}

pub(crate) fn protect_with_entropy(
    mut bytes: Vec<u8>,
    entropy: Option<&[u8]>,
    save: bool,
) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into()?,
        pbData: bytes.as_mut_ptr(),
    };
    let mut entropy_buf = entropy.map(|e| e.to_vec());
    let entropy_blob = entropy_buf.as_mut().map(|e| CRYPT_INTEGER_BLOB {
        cbData: e.len().try_into().unwrap_or(0),
        pbData: e.as_mut_ptr(),
    });
    let entropy_ptr = entropy_blob
        .as_ref()
        .map_or(null(), |b| b as *const CRYPT_INTEGER_BLOB);
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        checked(if save {
            CryptProtectData(
                &input,
                null(),
                entropy_ptr,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                entropy_ptr,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        })?;
        let data = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData.cast());
        Ok(data)
    }
}

pub(crate) fn is_reparse_point(path: &Path) -> Result<bool> {
    use std::os::windows::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_attributes() & 0x400 != 0),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn private_acl(path: &Path) -> Result<()> {
    let file: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // TOKEN_USER and its SID fit in this aligned buffer. -4 is GetCurrentProcessToken().
    let mut buffer = [0usize; 128];
    let mut len = 0;
    unsafe {
        checked(GetTokenInformation(
            (-4isize) as _,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            std::mem::size_of_val(&buffer) as u32,
            &mut len,
        ))?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut sid = null_mut();
        checked(ConvertSidToStringSidW(user.User.Sid, &mut sid))?;
        let mut size = 0;
        while *sid.add(size) != 0 {
            size += 1
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(sid, size));
        LocalFree(sid.cast());
        let acl: Vec<_> = format!("D:P(A;;FA;;;{text})\0").encode_utf16().collect();
        let mut sd = null_mut();
        checked(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.as_ptr(),
            1,
            &mut sd,
            null_mut(),
        ))?;
        let result = checked(SetFileSecurityW(
            file.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd,
        ));
        LocalFree(sd);
        result
    }
}

impl Settings {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("trust.dat");
        if path.try_exists()? {
            private_acl(&path)?;
            return serde_json::from_slice(&protect(std::fs::read(path)?, false)?)
                .context(crate::i18n::tr("Повреждены настройки"));
        }
        let pair = crate::wire::generate()?;
        let data = Self {
            private: pair.private.as_slice().try_into()?,
            public: pair.public.as_slice().try_into()?,
            owners: vec![],
            incoming: vec![],
            outgoing: vec![],
            allow_link_local: false,
            link_allowed_peers: vec![],
            link_install_dir: None,
            agent_trusted_peers: vec![],
            agent_mcp_enabled: false,
            cluster_tools: vec![],
        };
        data.save(dir)?;
        Ok(data)
    }
    pub fn save(&self, dir: &Path) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        private_acl(tmp.path())
            .context(crate::i18n::tr("Не удалось ограничить доступ к настройкам"))?;
        tmp.write_all(&protect(serde_json::to_vec(self)?, true)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join("trust.dat"))?;
        Ok(())
    }
}
