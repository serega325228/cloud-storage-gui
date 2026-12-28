use std::{
    ffi::c_void,
    fs::File,
    io::{BufRead, BufReader, Seek, SeekFrom},
    ptr,
    sync::Mutex,
};

use super::*;

const BUFFER: usize = 64 * 1024;

#[implement(IStream)]
struct Contents {
    reader: Mutex<Reader>,
    transfer: Arc<Transfer>,
    index: usize,
    size: u64,
}

struct Reader {
    file: BufReader<File>,
    position: u64,
    // Never infer delivery from a seek to EOF or a partial read near the end.
    contiguous: u64,
}

pub(super) fn open(transfer: &Arc<Transfer>, index: usize, position: u64) -> Result<IStream> {
    let staged = transfer.stage(Some(index))?;
    if transfer.failed.load(SeqCst) {
        return Err(E_ABORT.into());
    }
    let path = staged.paths.first().ok_or(STG_E_READFAULT)?;
    let file = File::open(path).map_err(|_| STG_E_READFAULT)?;
    from_file(transfer, index, position, file)
}

fn from_file(
    transfer: &Arc<Transfer>,
    index: usize,
    position: u64,
    mut file: File,
) -> Result<IStream> {
    let size = transfer.items[index].1;
    if file.metadata().map_err(|_| STG_E_READFAULT)?.len() != size {
        return Err(STG_E_READFAULT.into());
    }
    if position != 0 {
        file.seek(SeekFrom::Start(position))
            .map_err(|_| STG_E_READFAULT)?;
    }
    Ok(Contents {
        reader: Mutex::new(Reader {
            file: BufReader::with_capacity(BUFFER, file),
            position,
            contiguous: 0,
        }),
        transfer: transfer.clone(),
        index,
        size,
    }
    .into())
}

impl ISequentialStream_Impl for Contents_Impl {
    fn Read(&self, output: *mut c_void, count: u32, read: *mut u32) -> HRESULT {
        if !read.is_null() {
            unsafe { read.write(0) }
        }
        if count == 0 {
            return S_OK;
        }
        if output.is_null() {
            return E_POINTER;
        }
        if self.transfer.failed.load(SeqCst) {
            return E_ABORT;
        }
        let Ok(mut reader) = self.reader.lock() else {
            return E_FAIL;
        };
        let length = self
            .size
            .saturating_sub(reader.position)
            .min(u64::from(count)) as usize;
        let start = reader.position;
        let mut done = 0;
        while done < length {
            let buf = match reader.file.fill_buf() {
                Ok(data) if !data.is_empty() => data,
                _ => {
                    self.transfer.failed.store(true, SeqCst);
                    return STG_E_READFAULT;
                }
            };
            let n = buf.len().min(length - done);
            // COM's caller supplies count writable (possibly uninitialized) bytes.
            unsafe { ptr::copy_nonoverlapping(buf.as_ptr(), output.cast::<u8>().add(done), n) };
            reader.file.consume(n);
            reader.position += n as u64;
            done += n;
            if !read.is_null() {
                unsafe { read.write(done as u32) }
            }
        }
        if start <= reader.contiguous && self.transfer.operation.load(SeqCst) == RUNNING {
            reader.contiguous = reader.contiguous.max(reader.position);
            if reader.contiguous == self.size {
                self.transfer.slots[self.index]
                    .extracted
                    .store(true, SeqCst);
            }
        }
        if done == count as usize {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn Write(&self, _: *const c_void, _: u32, written: *mut u32) -> HRESULT {
        if !written.is_null() {
            unsafe { written.write(0) }
        }
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for Contents_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, position: *mut u64) -> Result<()> {
        let mut reader = self.reader.lock().map_err(|_| E_FAIL)?;
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => reader.position,
            STREAM_SEEK_END => self.size,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let next = base
            .checked_add_signed(offset)
            .ok_or(STG_E_INVALIDFUNCTION)?;
        if next != reader.position {
            reader
                .file
                .seek(SeekFrom::Start(next))
                .map_err(|_| STG_E_INVALIDFUNCTION)?;
            reader.position = next;
        }
        if !position.is_null() {
            unsafe { position.write(next) }
        }
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        let position = self.reader.lock().map_err(|_| E_FAIL)?.position;
        open(&self.transfer, self.index, position)
            .inspect_err(|_| self.transfer.failed.store(true, SeqCst))
    }

    fn Stat(&self, stat: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        if stat.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            stat.write(STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.size,
                ..Default::default()
            });
        }
        Ok(())
    }

    fn CopyTo(
        &self,
        target: Ref<IStream>,
        count: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> Result<()> {
        let mut total = 0u64;
        if !read.is_null() {
            unsafe { read.write(0) }
        }
        if !written.is_null() {
            unsafe { written.write(0) }
        }
        let target = target.ok()?;
        let mut buf = [0u8; BUFFER];
        while total < count {
            let request = (count - total).min(BUFFER as u64) as u32;
            let mut n = 0;
            let status = self.Read(buf.as_mut_ptr().cast(), request, &mut n);
            if !read.is_null() {
                unsafe { read.write(total + u64::from(n)) }
            }
            status.ok()?;
            if n == 0 {
                break;
            }
            let mut sent = 0;
            // No reader lock across arbitrary (possibly reentrant) COM calls.
            let result = unsafe { target.Write(buf.as_ptr().cast(), n, Some(&mut sent)) };
            total += u64::from(sent);
            if !written.is_null() {
                unsafe { written.write(total) }
            }
            if result != S_OK || sent != n {
                self.transfer.failed.store(true, SeqCst);
                result.ok()?;
                return Err(STG_E_MEDIUMFULL.into());
            }
            if status == S_FALSE {
                break;
            }
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn Commit(&self, _: &STGC) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn Revert(&self) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, sync::mpsc};

    #[test]
    fn synchronous_drop_releases_worker_while_word_stream_is_still_open() {
        let (tx, rx) = mpsc::channel();
        let transfer = Transfer::new(
            vec![("report.docx".into(), 5)],
            false,
            Box::new(|_| unreachable!()),
            Box::new(move |result| tx.send(result).unwrap()),
        );
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"hello").unwrap();
        file.rewind().unwrap();
        let stream = from_file(&transfer, 0, 0, file).unwrap();
        transfer.drag_returned(DRAGDROP_S_DROP, DROPEFFECT_COPY);
        assert!(!rx.try_recv().unwrap());
        let mut bytes = [0; 5];
        unsafe {
            assert_eq!(stream.Read(bytes.as_mut_ptr().cast(), 5, None), S_OK);
        }
        assert_eq!(&bytes, b"hello");
        drop(stream);
        drop(transfer);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn cancel_while_waiting_for_explorer_cannot_offer_late_removal() {
        let (tx, rx) = mpsc::channel();
        let transfer = Transfer::new(
            vec![("report.docx".into(), 5)],
            false,
            Box::new(|_| unreachable!()),
            Box::new(move |result| tx.send(result).unwrap()),
        );
        let operation: IDataObjectAsyncCapability = Data {
            transfer: transfer.clone(),
            formats: data::Formats::new().unwrap(),
        }
        .into();
        ACTIVE.replace(Arc::downgrade(&transfer));
        unsafe { operation.StartOperation(None).unwrap() };
        transfer.drag_returned(DRAGDROP_S_DROP, DROPEFFECT_COPY);
        cancel();
        assert!(!rx.try_recv().unwrap());
        unsafe {
            operation
                .EndOperation(S_OK, None, DROPEFFECT_COPY.0)
                .unwrap()
        };
        drop(operation);
        drop(transfer);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn only_a_complete_successful_async_read_can_offer_removal() {
        for (reread, status, early_end, expected) in [
            (false, S_OK, false, false),
            (true, E_ABORT, false, false),
            (true, S_FALSE, false, false),
            (true, S_OK, false, true),
            (true, S_OK, true, true),
        ] {
            let (tx, rx) = mpsc::channel();
            let t = Transfer::new(
                vec![("report".into(), 5)],
                false,
                Box::new(|_| unreachable!()),
                Box::new(move |result| tx.send(result).unwrap()),
            );
            let operation: IDataObjectAsyncCapability = Data {
                transfer: t.clone(),
                formats: data::Formats::new().unwrap(),
            }
            .into();
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(b"hello").unwrap();
            file.rewind().unwrap();
            let stream = from_file(&t, 0, 0, file).unwrap();
            unsafe {
                operation.StartOperation(None).unwrap();
                if !early_end {
                    t.drag_returned(DRAGDROP_S_DROP, DROPEFFECT_COPY);
                }
                assert!(rx.try_recv().is_err());
                // Inspecting a suffix (or seeking to EOF) cannot certify a copy.
                stream.Seek(-2, STREAM_SEEK_END, None).unwrap();
                let mut bytes = [0u8; 6];
                let mut read = 0;
                assert_eq!(
                    stream.Read(bytes.as_mut_ptr().cast(), 6, Some(&mut read)),
                    S_FALSE
                );
                assert_eq!(&bytes[..read as usize], b"lo");
                if reread {
                    stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
                    assert_eq!(
                        stream.Read(bytes.as_mut_ptr().cast(), 5, Some(&mut read)),
                        S_OK
                    );
                    assert_eq!(&bytes[..read as usize], b"hello");
                }
                operation
                    .EndOperation(status, None, DROPEFFECT_COPY.0)
                    .unwrap();
            }
            if early_end {
                assert!(rx.try_recv().is_err());
                t.drag_returned(DRAGDROP_S_DROP, DROPEFFECT_COPY);
            }
            // Retaining both COM objects must not keep the app busy.
            assert_eq!(rx.try_recv().unwrap(), expected);
            if expected {
                let mut bytes = [0; 5];
                unsafe {
                    stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
                    assert_eq!(stream.Read(bytes.as_mut_ptr().cast(), 5, None), S_OK);
                }
                assert_eq!(&bytes, b"hello");
            }
            drop(operation);
            drop(stream);
            drop(t);
            assert!(matches!(
                rx.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            ));
        }
    }
}
