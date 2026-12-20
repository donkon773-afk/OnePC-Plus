//! Win32 STA. Only real file drops, always copy, never ask Explorer to delete originals.
use anyhow::{Result, ensure};
use std::{path::PathBuf, sync::mpsc};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, POINTL},
        Graphics::Gdi::ScreenToClient,
        System::{Com::*, Ole::*, SystemServices::MODIFIERKEYS_FLAGS},
        UI::Shell::*,
    },
    core::{HSTRING, Ref, implement},
};
type ComResult<T> = windows::core::Result<T>;
pub struct Files {
    pub point: [i32; 2],
    pub paths: Vec<PathBuf>,
}

fn format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}
fn paths(data: &IDataObject) -> ComResult<Vec<PathBuf>> {
    unsafe {
        let mut medium = data.GetData(&format())?;
        let mut files = vec![];
        if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let h = HDROP(medium.u.hGlobal.0);
            let n = DragQueryFileW(h, u32::MAX, None);
            if n <= 1024 {
                for i in 0..n {
                    let len = DragQueryFileW(h, i, None);
                    if !(1..=32767).contains(&len) {
                        break;
                    }
                    let mut buf = vec![0; len as usize + 1];
                    if DragQueryFileW(h, i, Some(&mut buf)) != len {
                        break;
                    }
                    let Ok(path) = String::from_utf16(&buf[..len as usize]) else {
                        break;
                    };
                    files.push(path.into())
                }
                if files.len() != n as usize {
                    files.clear()
                }
            }
        }
        ReleaseStgMedium(&mut medium);
        Ok(files)
    }
}
#[implement(IDropTarget)]
struct Receiver {
    hwnd: HWND,
    tx: mpsc::Sender<Files>,
    valid: std::cell::Cell<bool>,
}
impl Receiver_Impl {
    fn effect(&self, out: *mut DROPEFFECT) -> ComResult<()> {
        let value = unsafe { out.as_mut() }.ok_or(windows::Win32::Foundation::E_POINTER)?;
        *value = if self.valid.get() {
            *value & DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        Ok(())
    }
}
impl IDropTarget_Impl for Receiver_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        out: *mut DROPEFFECT,
    ) -> ComResult<()> {
        self.valid
            .set(unsafe { data.ok()?.QueryGetData(&format()).is_ok() });
        self.effect(out)
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, out: *mut DROPEFFECT) -> ComResult<()> {
        self.effect(out)
    }
    fn DragLeave(&self) -> ComResult<()> {
        self.valid.set(false);
        Ok(())
    }
    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        out: *mut DROPEFFECT,
    ) -> ComResult<()> {
        self.effect(out)?;
        self.valid.set(false);
        if unsafe { *out } == DROPEFFECT_COPY {
            unsafe { *out = DROPEFFECT_NONE }
            let paths = paths(data.ok()?)?;
            let mut p = POINT { x: pt.x, y: pt.y };
            if !paths.is_empty()
                && unsafe { ScreenToClient(self.hwnd, &mut p) }.as_bool()
                && self
                    .tx
                    .send(Files {
                        point: [p.x, p.y],
                        paths,
                    })
                    .is_ok()
            {
                unsafe { *out = DROPEFFECT_COPY }
            }
        }
        Ok(())
    }
}
struct Ids(Vec<*const Common::ITEMIDLIST>);
impl Drop for Ids {
    fn drop(&mut self) {
        for p in &self.0 {
            unsafe { CoTaskMemFree(Some((*p).cast())) }
        }
    }
}
fn data_object(files: &[PathBuf]) -> Result<IDataObject> {
    ensure!(!files.is_empty() && files.len() <= 1024);
    let mut ids = Ids(vec![]);
    unsafe {
        for path in files {
            let p = crate::actions::checked(&path.to_string_lossy())?;
            ensure!(p.file_name().is_some() && p.exists());
            let mut id = std::ptr::null_mut();
            SHParseDisplayName(&HSTRING::from(p.as_os_str()), None, &mut id, 0, None)?;
            ids.0.push(id);
        }
        let items = SHCreateShellItemArrayFromIDLists(&ids.0)?;
        Ok(items.BindToHandler(None, &BHID_DataObject)?)
    }
}
pub struct Bridge {
    hwnd: HWND,
    _target: IDropTarget,
    pub rx: mpsc::Receiver<Files>,
}
impl Bridge {
    pub fn new(raw: isize) -> Result<Self> {
        let hwnd = HWND(raw as _);
        let (tx, rx) = mpsc::channel();
        let target: IDropTarget = Receiver {
            hwnd,
            tx,
            valid: Default::default(),
        }
        .into();
        unsafe {
            OleInitialize(None)?;
            if let Err(e) = RegisterDragDrop(hwnd, &target) {
                OleUninitialize();
                return Err(e.into());
            }
        }
        Ok(Self {
            hwnd,
            _target: target,
            rx,
        })
    }
    pub fn drag(&self, files: &[PathBuf]) -> Result<bool> {
        let data = data_object(files)?;
        let result = unsafe { SHDoDragDrop(Some(self.hwnd), &data, None, DROPEFFECT_COPY) }?;
        // Dropping back on our own HWND cancels export (especially staged remote files).
        while self.rx.try_recv().is_ok() {}
        Ok(result == DROPEFFECT_COPY)
    }
}
impl Drop for Bridge {
    fn drop(&mut self) {
        unsafe {
            let _ = RevokeDragDrop(self.hwnd);
            OleUninitialize()
        }
    }
}

#[test]
fn own_window() -> Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    let dir = tempfile::tempdir()?;
    let files = vec![
        dir.path().join(crate::i18n::tr("данные 1.txt")),
        dir.path().join(crate::i18n::tr("папка")),
    ];
    std::fs::write(&files[0], "test")?;
    std::fs::create_dir(&files[1])?;
    unsafe {
        let hwnd = CreateWindowExW(
            0,
            windows_sys::w!("STATIC"),
            windows_sys::w!("OnePC OLE test"),
            WS_POPUP,
            0,
            0,
            300,
            200,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        ensure!(!hwnd.is_null());
        {
            let b = Bridge::new(hwnd as isize)?;
            let data = data_object(&files)?;
            let pt = POINTL { x: 14, y: 31 };
            let mut effect = DROPEFFECT_MOVE;
            b._target
                .DragEnter(&data, Default::default(), pt, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_NONE);
            b._target.DragLeave()?;
            effect = DROPEFFECT_COPY | DROPEFFECT_MOVE;
            b._target
                .DragEnter(&data, Default::default(), pt, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_COPY);
            b._target.DragOver(Default::default(), pt, &mut effect)?;
            b._target.Drop(&data, Default::default(), pt, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_COPY);
            let got = b.rx.try_recv()?;
            assert_eq!(got.paths, files);
            assert_eq!(got.point, [14, 31]);
        }
        ensure!(DestroyWindow(hwnd) != 0);
    }
    Ok(())
}
