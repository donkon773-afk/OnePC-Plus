//! Keep Shell-issued recycle identities local. The peer can request only the
//! original checked path, never provide a PIDL, destination or shell verb.
use super::*;
use anyhow::Context;
use std::{collections::VecDeque, path::PathBuf};
use windows::{
    Win32::{Foundation::E_ABORT, System::Com::*, UI::Shell::*},
    core::{HRESULT, HSTRING, PCWSTR, Ref, Result as ComResult, implement},
};
struct Entry {
    original: PathBuf,
    pidl: Vec<u8>,
}
static BIN: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

#[implement(IFileOperationProgressSink)]
struct Sink {
    original: PathBuf,
}
impl IFileOperationProgressSink_Impl for Sink_Impl {
    fn PreDeleteItem(&self, flags: u32, _: Ref<IShellItem>) -> ComResult<()> {
        if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            return Err(E_ABORT.into());
        }
        Ok(())
    }
    fn PostDeleteItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        hr: HRESULT,
        new: Ref<IShellItem>,
    ) -> ComResult<()> {
        hr.ok()?;
        let Some(item) = new.as_ref() else {
            return Ok(());
        };
        let pidl = unsafe {
            let id = SHGetIDListFromObject(item)?;
            let size = ILGetSize(Some(id)) as usize;
            let data = std::slice::from_raw_parts(id.cast::<u8>(), size).to_vec();
            CoTaskMemFree(Some(id.cast()));
            data
        };
        let mut bin = BIN.lock().unwrap_or_else(|e| e.into_inner());
        if bin.len() >= 1024 {
            bin.pop_front();
        }
        bin.push_back(Entry {
            original: self.original.clone(),
            pidl,
        });
        Ok(())
    }
    fn StartOperations(&self) -> ComResult<()> {
        Ok(())
    }
    fn FinishOperations(&self, hr: HRESULT) -> ComResult<()> {
        hr.ok()
    }
    fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> ComResult<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        hr: HRESULT,
        _: Ref<IShellItem>,
    ) -> ComResult<()> {
        hr.ok()
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> ComResult<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        hr: HRESULT,
        _: Ref<IShellItem>,
    ) -> ComResult<()> {
        hr.ok()
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> ComResult<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        hr: HRESULT,
        _: Ref<IShellItem>,
    ) -> ComResult<()> {
        hr.ok()
    }
    fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> ComResult<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        hr: HRESULT,
        _: Ref<IShellItem>,
    ) -> ComResult<()> {
        hr.ok()
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> ComResult<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> ComResult<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> ComResult<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> ComResult<()> {
        Ok(())
    }
}
pub(super) fn sink(original: &Path) -> IFileOperationProgressSink {
    Sink {
        original: original.into(),
    }
    .into()
}
pub(super) fn restore(path: &str) -> Result<()> {
    let p = checked(path)?;
    ensure!(
        !p.try_exists()?,
        "Путь уже занят. Восстановление без замены невозможно"
    );
    let parent = p.parent().context(crate::i18n::tr("Нет исходной папки"))?;
    ensure!(parent.is_dir(), "Исходная папка недоступна");
    let name = HSTRING::from(p.file_name().context(crate::i18n::tr("Нет имени"))?);
    let pidl = {
        let bin = BIN.lock().unwrap();
        bin.iter()
            .rev()
            .find(|e| e.original == p)
            .context(crate::i18n::tr(
                "Нет записи в этом сеансе. Проверьте корзину Windows на исходном ПК",
            ))?
            .pidl
            .clone()
    };
    unsafe {
        let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
        let src: IShellItem = SHCreateItemFromIDList(pidl.as_ptr().cast())?;
        let dest: IShellItem =
            SHCreateItemFromParsingName(&HSTRING::from(parent.as_os_str()), None)?;
        op.SetOperationFlags(FOF_NOERRORUI | FOFX_EARLYFAILURE | FOF_SILENT)?;
        op.MoveItem(&src, &dest, &name, None)?;
        op.PerformOperations()?;
        ensure!(
            !op.GetAnyOperationsAborted()?.as_bool() && p.try_exists()?,
            "Восстановление отменено"
        );
    }
    BIN.lock().unwrap().retain(|e| e.pidl != pidl);
    Ok(())
}
#[test]
fn refuse_permanent_delete_and_unknown_restore() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("only-test.txt");
    let guard = sink(&path);
    unsafe {
        assert!(guard.PreDeleteItem(0, None).is_err());
        guard.PreDeleteItem(TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32, None)?;
    }
    assert!(restore(&path.to_string_lossy()).is_err());
    std::fs::write(&path, b"keep")?;
    assert!(restore(&path.to_string_lossy()).is_err());
    assert_eq!(std::fs::read(path)?, b"keep");
    Ok(())
}
