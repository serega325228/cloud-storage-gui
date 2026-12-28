use std::{
    ffi::OsString,
    mem::ManuallyDrop,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    ptr,
};

use windows::Win32::{
    System::{DataExchange::RegisterClipboardFormatW, Memory::*},
    UI::Shell::*,
};
use windows_core::PCWSTR;

use super::*;

pub(super) struct Formats {
    descriptor: u16,
    contents: u16,
    preferred: u16,
    feedback: [u16; 4],
}

impl Formats {
    pub(super) fn new() -> Result<Self> {
        fn register(name: PCWSTR) -> Result<u16> {
            match unsafe { RegisterClipboardFormatW(name) } {
                0 => Err(windows_core::Error::from_thread()),
                id => Ok(id as u16),
            }
        }
        Ok(Self {
            descriptor: register(CFSTR_FILEDESCRIPTORW)?,
            contents: register(CFSTR_FILECONTENTS)?,
            preferred: register(CFSTR_PREFERREDDROPEFFECT)?,
            feedback: [
                register(CFSTR_PERFORMEDDROPEFFECT)?,
                register(CFSTR_LOGICALPERFORMEDDROPEFFECT)?,
                register(CFSTR_PASTESUCCEEDED)?,
                register(CFSTR_TARGETCLSID)?,
            ],
        })
    }

    fn format(&self, id: u16) -> FORMATETC {
        let stream = id == self.contents;
        FORMATETC {
            cfFormat: id,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: if stream { 0 } else { -1 },
            tymed: if stream { TYMED_ISTREAM } else { TYMED_HGLOBAL }.0 as u32,
            ..Default::default()
        }
    }
}

impl Data_Impl {
    fn check(&self, f: &FORMATETC, query: bool) -> Result<()> {
        let id = f.cfFormat;
        let fmt = &self.formats;
        let offered = if self.transfer.folders {
            id == CF_HDROP.0
        } else {
            id == fmt.descriptor || id == fmt.contents
        };
        if id != fmt.preferred && !offered {
            return Err(DV_E_FORMATETC.into());
        }
        if f.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_DVASPECT.into());
        }
        if f.tymed & fmt.format(id).tymed == 0 {
            return Err(DV_E_TYMED.into());
        }
        if id == fmt.contents {
            if !(query && f.lindex == -1) && f.lindex as usize >= self.transfer.items.len() {
                return Err(DV_E_LINDEX.into());
            }
        } else if f.lindex != -1 {
            return Err(DV_E_LINDEX.into());
        }
        Ok(())
    }

    fn render(&self, index: usize) -> Result<STGMEDIUM> {
        let t = &self.transfer;
        if t.folders {
            let staged = t.stage(None)?;
            if t.failed.load(SeqCst) {
                return Err(E_ABORT.into());
            }
            if staged.paths.is_empty() {
                return Err(STG_E_READFAULT.into());
            }
            let mut medium = drop_files(&staged.paths)?;
            // Some targets retain the medium independently of IDataObject.
            let owner = Paths {
                handle: unsafe { medium.u.hGlobal },
                _transfer: t.clone(),
            };
            medium.pUnkForRelease = ManuallyDrop::new(Some(owner.into()));
            if t.operation.load(SeqCst) == RUNNING {
                t.slots[0].extracted.store(true, SeqCst);
            }
            Ok(medium)
        } else {
            let stream = stream::open(t, index, 0)?;
            Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                ..Default::default()
            })
        }
    }
}

impl IDataObject_Impl for Data_Impl {
    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        let fmt = &self.formats;
        unsafe {
            if direction == DATADIR_SET.0 as u32 {
                SHCreateStdEnumFmtEtc(&fmt.feedback.map(|id| fmt.format(id)))
            } else if direction != DATADIR_GET.0 as u32 {
                Err(E_INVALIDARG.into())
            } else if self.transfer.folders {
                SHCreateStdEnumFmtEtc(&[fmt.format(CF_HDROP.0), fmt.format(fmt.preferred)])
            } else {
                SHCreateStdEnumFmtEtc(&[
                    fmt.format(fmt.descriptor),
                    fmt.format(fmt.contents),
                    fmt.format(fmt.preferred),
                ])
            }
        }
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        let Some(f) = (unsafe { format.as_ref() }) else {
            return E_POINTER;
        };
        self.check(f, true).into()
    }

    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        let f = unsafe { format.as_ref() }.ok_or(E_POINTER)?;
        self.check(f, false)?;
        if f.cfFormat == self.formats.preferred {
            return global(size_of::<u32>(), |p| unsafe {
                p.cast::<u32>().write(DROPEFFECT_COPY.0)
            });
        }
        if f.cfFormat == self.formats.descriptor {
            return descriptors(&self.transfer.items);
        }
        // DragEnter can call GetData to probe a format. Do not fetch bytes,
        // or hand the app its own staged paths, while the button is down.
        let t = &self.transfer;
        if !t.released.load(SeqCst)
            || t.failed.load(SeqCst)
            || t.finished.load(SeqCst)
            || t.operation.load(SeqCst) == ENDED
        {
            return Err(E_ABORT.into());
        }
        self.render(f.lindex as usize)
            .inspect_err(|_| t.failed.store(true, SeqCst))
    }

    fn SetData(
        &self,
        format: *const FORMATETC,
        medium: *const STGMEDIUM,
        release: BOOL,
    ) -> Result<()> {
        let f = unsafe { format.as_ref() }.ok_or(E_POINTER)?;
        let value = unsafe { medium.as_ref() }.ok_or(E_POINTER)?;
        if !self.formats.feedback.contains(&f.cfFormat) {
            return Err(DV_E_FORMATETC.into());
        }
        let target = f.cfFormat == self.formats.feedback[3];
        let mut accepted = false;
        unsafe {
            if value.tymed == TYMED_HGLOBAL.0 as u32 {
                let mem = value.u.hGlobal;
                let required = if target {
                    size_of::<windows_core::GUID>()
                } else {
                    size_of::<u32>()
                };
                if GlobalSize(mem) >= required {
                    let p = GlobalLock(mem);
                    if !p.is_null() {
                        accepted = if target {
                            p.cast::<windows_core::GUID>().read() != CLSID_RecycleBin
                        } else {
                            p.cast::<u32>().read() == DROPEFFECT_COPY.0
                        };
                        let _ = GlobalUnlock(mem);
                    }
                }
            }
        }
        // Target feedback can veto confirmation, never authorize it alone.
        if !accepted {
            self.transfer.failed.store(true, SeqCst);
        }
        if release.as_bool() {
            unsafe { ReleaseStgMedium(medium.cast_mut()) };
        }
        Ok(())
    }

    fn GetCanonicalFormatEtc(&self, input: *const FORMATETC, output: *mut FORMATETC) -> HRESULT {
        if input.is_null() || output.is_null() {
            return E_POINTER;
        }
        unsafe {
            output.write(FORMATETC {
                ptd: ptr::null_mut(),
                ..*input
            })
        };
        DATA_S_SAMEFORMATETC
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement()]
struct Paths {
    handle: HGLOBAL,
    _transfer: Arc<Transfer>,
}

impl Drop for Paths {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(Some(self.handle));
        }
    }
}

// The caller writes exactly `size` bytes into a fresh moveable allocation.
// Ownership goes to ReleaseStgMedium (or Paths for a leased HDROP).
fn global(size: usize, write: impl FnOnce(*mut u8)) -> Result<STGMEDIUM> {
    unsafe {
        let handle = GlobalAlloc(GHND, size)?;
        let p = GlobalLock(handle);
        if p.is_null() {
            let _ = GlobalFree(Some(handle));
            return Err(E_OUTOFMEMORY.into());
        }
        write(p.cast());
        let _ = GlobalUnlock(handle);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: handle },
            ..Default::default()
        })
    }
}

fn descriptors(items: &[(String, u64)]) -> Result<STGMEDIUM> {
    // FILEGROUPDESCRIPTORW is a DWORD followed by packed FILEDESCRIPTORWs.
    let size = items
        .len()
        .checked_mul(size_of::<FILEDESCRIPTORW>())
        .and_then(|n| n.checked_add(4))
        .ok_or(E_OUTOFMEMORY)?;
    global(size, |p| unsafe {
        p.cast::<u32>().write(items.len() as u32);
        let entries = p.add(4).cast::<FILEDESCRIPTORW>();
        for (index, (name, bytes)) in items.iter().enumerate() {
            let mut filename = [0; 260];
            for (dest, ch) in filename.iter_mut().zip(name.encode_utf16()) {
                *dest = ch;
            }
            entries.add(index).write(FILEDESCRIPTORW {
                dwFlags: (FD_UNICODE.0 | FD_FILESIZE.0 | FD_PROGRESSUI.0) as u32,
                nFileSizeHigh: (bytes >> 32) as u32,
                nFileSizeLow: *bytes as u32,
                cFileName: filename,
                ..Default::default()
            });
        }
    })
}

fn drop_files(paths: &[PathBuf]) -> Result<STGMEDIUM> {
    let header = size_of::<DROPFILES>();
    let words = paths
        .iter()
        .flat_map(|path| path.as_os_str().encode_wide().chain([0]))
        .chain([0]);
    let size = words
        .clone()
        .count()
        .checked_mul(2)
        .and_then(|n| n.checked_add(header))
        .ok_or(E_OUTOFMEMORY)?;
    global(size, |p| unsafe {
        p.cast::<DROPFILES>().write(DROPFILES {
            pFiles: header as u32,
            fWide: true.into(),
            ..Default::default()
        });
        let output = p.add(header).cast::<u16>();
        for (index, word) in words.enumerate() {
            output.add(index).write(word);
        }
    })
}

struct Medium(STGMEDIUM);

impl Drop for Medium {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) }
    }
}

pub(crate) fn read_file_paths(object: &IDataObject) -> Option<Vec<PathBuf>> {
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    };
    let medium = Medium(unsafe { object.GetData(&format) }.ok()?);
    medium.file_paths()
}

impl Medium {
    fn file_paths(&self) -> Option<Vec<PathBuf>> {
        if self.0.tymed != TYMED_HGLOBAL.0 as u32 {
            return None;
        }
        let drop = HDROP(unsafe { self.0.u.hGlobal }.0);
        let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
        if count == 0 {
            return None;
        }
        let mut buffer = Vec::new();
        (0..count)
            .map(|index| {
                let length = unsafe { DragQueryFileW(drop, index, None) };
                if length == 0 {
                    return None;
                }
                buffer.resize(length as usize + 1, 0);
                let read = unsafe { DragQueryFileW(drop, index, Some(&mut buffer)) };
                (read == length).then(|| OsString::from_wide(&buffer[..length as usize]).into())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_hdrop_round_trips_multiple_unicode_and_long_paths() {
        let paths = [
            PathBuf::from(r"C:\export\春"),
            PathBuf::from(r"C:\export\Résumé.txt"),
            PathBuf::from(format!(
                r"\\?\C:\export\{}\{}\長.txt",
                "a".repeat(150),
                "b".repeat(150)
            )),
        ];
        let medium = Medium(drop_files(&paths).unwrap());
        assert_eq!(medium.file_paths().unwrap(), paths);
    }

    #[test]
    fn descriptors_keep_the_full_size_and_name_of_later_files() {
        let mut medium =
            descriptors(&[("empty".into(), 0), ("Книга".into(), (1 << 32) + 7)]).unwrap();
        unsafe {
            let handle = medium.u.hGlobal;
            let data = GlobalLock(handle).cast::<u8>();
            assert!(!data.is_null());
            let second = data.add(4).cast::<FILEDESCRIPTORW>().add(1).read();
            let (high, low, name) = (second.nFileSizeHigh, second.nFileSizeLow, second.cFileName);
            assert_eq!((high, low), (1, 7));
            assert_eq!(String::from_utf16(&name[..5]).unwrap(), "Книга");
            assert_eq!(name[5], 0);
            let _ = GlobalUnlock(handle);
            ReleaseStgMedium(&mut medium);
        }
    }
}
