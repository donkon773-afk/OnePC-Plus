//! Выполняется на узле-владельце пути, после обычной проверки доступа Node.
use crate::actions::{Reply, Request, checked};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use windows::{
    Win32::{
        Foundation::SIZE,
        Graphics::Gdi::*,
        Storage::FileSystem::MoveFileW,
        System::Com::*,
        UI::{Shell::*, WindowsAndMessaging::SW_SHOWNORMAL},
    },
    core::{HSTRING, Interface, w},
};

pub const SIDE: usize = 40;
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
fn known(id: &windows::core::GUID) -> Result<String> {
    unsafe {
        let ptr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        let s = ptr.to_string();
        CoTaskMemFree(Some(ptr.0.cast()));
        let path = s?;
        ensure!(checked(&path)?.is_dir());
        Ok(path)
    }
}

pub fn leaf(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !name.ends_with([' ', '.'])
            && !name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
            && !name.chars().any(char::is_control),
        "Недопустимое имя"
    );
    Ok(())
}
fn object(path: &str) -> Result<PathBuf> {
    let p = checked(path)?;
    ensure!(
        p.file_name().is_some() && p.try_exists()?,
        "Нужен существующий объект, кроме корня диска"
    );
    Ok(p)
}
fn link_target(p: &Path) -> Result<Option<PathBuf>> {
    if !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
        return Ok(None);
    }
    let raw = crate::programs::shortcut(p)?
        .context(crate::i18n::tr("Нужен прямой ярлык без аргументов"))?;
    let target = checked(&raw)?;
    ensure!(
        target.try_exists()?
            && !target
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("lnk")),
        "Цель ярлыка недоступна"
    );
    Ok(Some(target))
}
fn icon(path: &str) -> Result<String> {
    let p = checked(path)?;
    // Не просим оболочку загружать пользовательский IconLocation из ярлыка.
    let p = link_target(&p)?.unwrap_or(p);
    ensure!(!p.extension().is_some_and(|s| s.eq_ignore_ascii_case("url")));
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(p.as_os_str()), None)?;
        let n = SIDE as i32;
        let bmp = factory.GetImage(SIZE { cx: n, cy: n }, SIIGBF_ICONONLY)?;
        let dc = GetDC(None);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: n,
                biHeight: -n,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = [0u8; SIDE * SIDE * 4];
        let rows = GetDIBits(
            dc,
            bmp,
            0,
            n as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        let _ = DeleteObject(bmp.into());
        ensure!(rows == n);
        for px in pixels.as_chunks_mut::<4>().0 {
            px.swap(0, 2)
        }
        Ok(STANDARD.encode(pixels))
    }
}
fn recycle(p: &Path) -> Result<()> {
    // Отказываемся при недоступной корзине. Никакого fallback на Request::Delete.
    unsafe {
        let root = HSTRING::from(&p.to_string_lossy()[..3]);
        let mut info = SHQUERYRBINFO {
            cbSize: size_of::<SHQUERYRBINFO>() as u32,
            ..Default::default()
        };
        SHQueryRecycleBinW(&root, &mut info).context(crate::i18n::tr("Корзина недоступна"))?;
        let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
        let obj: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(p.as_os_str()), None)?;
        op.SetOperationFlags(
            FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO | FOF_WANTNUKEWARNING | FOF_NOERRORUI | FOF_SILENT,
        )?;
        op.DeleteItem(&obj, &super::recycle::sink(p))?;
        op.PerformOperations()?;
        ensure!(
            !op.GetAnyOperationsAborted()?.as_bool() && !p.try_exists()?,
            "Перемещение в корзину отменено"
        );
    }
    Ok(())
}
fn shortcut(path: &str, dest: &str) -> Result<()> {
    let p = checked(path)?;
    ensure!(
        p.extension().is_some_and(|s| s.eq_ignore_ascii_case("lnk")) && !p.try_exists()?,
        "Нужно новое имя .lnk"
    );
    let target = checked(dest)?;
    ensure!(target.try_exists()?, "Цель не найдена");
    let temp = tempfile::Builder::new()
        .suffix(".lnk")
        .tempfile_in(p.parent().context(crate::i18n::tr("Нет папки"))?)?
        .into_temp_path();
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target.as_os_str()))?;
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(temp.as_os_str()), true)?;
    }
    temp.persist_noclobber(p)?;
    Ok(())
}
const PROGRAM_LINK: &str = "OnePC Plus.lnk";
/// Общие для всех пользователей меню «Пуск» и рабочий стол.
pub fn program_link_dirs() -> Vec<PathBuf> {
    [&FOLDERID_CommonPrograms, &FOLDERID_PublicDesktop]
        .into_iter()
        .filter_map(|id| known(id).ok())
        .map(PathBuf::from)
        .collect()
}
/// Ярлык ведёт на этот EXE без аргументов: только такой можно заменять и удалять.
fn own_link(lnk: &Path, exe: &Path) -> bool {
    crate::programs::shortcut(lnk)
        .ok()
        .flatten()
        .is_some_and(|t| Path::new(&t).as_os_str().eq_ignore_ascii_case(exe))
}
/// Ярлыки установленной программы. Картинка берётся из самого EXE, запуск — с правами администратора:
/// профиль рядом с EXE в Program Files доступен на запись только им. Чужой ярлык с тем же именем остаётся.
pub fn put_program_links(dirs: &[PathBuf], exe: &Path) -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let _apt = Apartment;
    for dir in dirs {
        let lnk = dir.join(PROGRAM_LINK);
        if lnk.try_exists()? && !own_link(&lnk, exe) {
            continue;
        }
        let target = HSTRING::from(exe.as_os_str());
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&target)?;
            link.SetIconLocation(&target, 0)?;
            if let Some(dir) = exe.parent() {
                link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
            }
            let data: IShellLinkDataList = link.cast()?;
            data.SetFlags(data.GetFlags()? | SLDF_RUNAS_USER.0 as u32)?;
            let file: IPersistFile = link.cast()?;
            file.Save(&HSTRING::from(lnk.as_os_str()), true)?;
        }
    }
    Ok(())
}
pub fn remove_program_links(dirs: &[PathBuf], exe: &Path) -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let _apt = Apartment;
    for lnk in dirs.iter().map(|d| d.join(PROGRAM_LINK)) {
        if own_link(&lnk, exe) {
            fs::remove_file(lnk)?;
        }
    }
    Ok(())
}
pub fn execute(r: Request, check: impl Fn() -> Result<()>) -> Result<Reply> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let _apt = Apartment;
    check()?;
    let message = match r {
        Request::DesktopRoots => {
            let user = known(&FOLDERID_Desktop)?;
            let mut roots = vec![(user.clone(), true)];
            if let Ok(public) = known(&FOLDERID_PublicDesktop)
                && public != user
            {
                roots.push((public, true))
            }
            return Ok(Reply::Entries(roots));
        }
        Request::Icons(paths) => {
            ensure!(paths.len() <= 64);
            let mut out = vec![];
            for path in paths {
                check()?;
                // Оболочка иногда отказывает под нагрузкой (кэш значков занят) — одна повторная попытка.
                let got = icon(&path).or_else(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    icon(&path)
                });
                out.push(got.unwrap_or_default())
            }
            return Ok(Reply::Icons(out));
        }
        Request::Inspect(path) => {
            let p = checked(&path)?;
            let m = fs::metadata(&p)?;
            let time = m
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let target = link_target(&p)
                .ok()
                .flatten()
                .map(|p| (p.display().to_string(), p.is_dir()));
            return Ok(Reply::FileInfo(
                m.len(),
                time,
                m.permissions().readonly(),
                target,
            ));
        }
        Request::Rename(path, name) => {
            leaf(&name)?;
            let src = object(&path)?;
            let dst = checked(&src.with_file_name(name).to_string_lossy())?;
            check()?;
            unsafe {
                MoveFileW(
                    &HSTRING::from(src.as_os_str()),
                    &HSTRING::from(dst.as_os_str()),
                )?
            }
            crate::i18n::tr("Переименовано")
        }
        Request::Restore(path) => {
            super::recycle::restore(&path)?;
            crate::i18n::tr("Восстановлено из корзины")
        }
        Request::Recycle(path) => {
            recycle(&object(&path)?)?;
            crate::i18n::tr("Перемещено в корзину")
        }
        Request::Shortcut(path, dest) => {
            shortcut(&path, &dest)?;
            crate::i18n::tr("Ярлык создан")
        }
        Request::OpenFile(path) => {
            let p = object(&path)?;
            let p = link_target(&p)?.unwrap_or(p);
            ensure!(
                p.is_file() && !p.extension().is_some_and(|s| s.eq_ignore_ascii_case("url")),
                "Нужен локальный файл"
            );
            check()?;
            let result = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    &HSTRING::from(p.as_os_str()),
                    None,
                    None,
                    SW_SHOWNORMAL,
                )
            };
            ensure!(
                result.0 as usize > 32,
                "Windows не открыла файл (код {})",
                result.0 as usize
            );
            crate::i18n::tr("Открыто")
        }
        _ => bail!("Неизвестная операция"),
    };
    Ok(Reply::Ok(message.into()))
}

#[test]
fn windows_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = |name: &str| tmp.path().join(name).display().to_string();
    let call = |r| execute(r, || Ok(()));
    fs::write(path(crate::i18n::tr("а.txt")), "test")?;
    fs::write(path("b.txt"), "other")?;
    for name in ["b.txt", r"..\escape", "a:b", "NUL", "a.", ""] {
        assert!(call(Request::Rename(path("а.txt"), name.into())).is_err());
    }
    call(Request::Rename(
        path(crate::i18n::tr("а.txt")),
        crate::i18n::tr("новое.txt").into(),
    ))?;
    assert_eq!(fs::read(path("новое.txt"))?, b"test");
    let make = Request::Shortcut(
        path(crate::i18n::tr("ярлык.lnk")),
        path(crate::i18n::tr("новое.txt")),
    );
    call(make.clone())?;
    assert!(call(make).is_err());
    assert!(
        matches!(call(Request::Inspect(path("ярлык.lnk")))?,Reply::FileInfo(_,_,_,Some((s,false))) if s==path("новое.txt"))
    );
    let Reply::Icons(icons) = call(Request::Icons(vec![
        path(crate::i18n::tr("новое.txt")),
        path(crate::i18n::tr("ярлык.lnk")),
    ]))?
    else {
        unreachable!()
    };
    for s in icons {
        assert_eq!(STANDARD.decode(s)?.len(), SIDE * SIDE * 4)
    }
    assert!(call(Request::Recycle(r"C:\".into())).is_err());
    Ok(())
}
#[test]
fn program_links_keep_foreign_ones() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dirs = ["menu", "desk", "taken"].map(|d| tmp.path().join(d));
    for d in &dirs {
        fs::create_dir(d)?;
    }
    let (exe, other) = (tmp.path().join("onepc-plus.exe"), tmp.path().join("other.exe"));
    fs::write(&exe, "x")?;
    fs::write(&other, "x")?;
    put_program_links(&dirs[2..], &other)?;
    let foreign = fs::read(dirs[2].join(PROGRAM_LINK))?;
    // Повторная установка обновляет свои ярлыки и не трогает чужой.
    put_program_links(&dirs, &exe)?;
    put_program_links(&dirs, &exe)?;
    for d in &dirs[..2] {
        let raw = fs::read(d.join(PROGRAM_LINK))?;
        let flags = u32::from_le_bytes(raw[20..24].try_into()?);
        assert_ne!(flags & SLDF_RUNAS_USER.0 as u32, 0);
    }
    assert_eq!(fs::read(dirs[2].join(PROGRAM_LINK))?, foreign);
    remove_program_links(&dirs, &exe)?;
    assert!(!dirs[0].join(PROGRAM_LINK).exists() && !dirs[1].join(PROGRAM_LINK).exists());
    assert_eq!(fs::read(dirs[2].join(PROGRAM_LINK))?, foreign);
    Ok(())
}
