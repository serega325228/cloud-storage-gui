use anyhow::{Result, ensure};
use std::ffi::{c_int, c_void};

use super::{PathBuf, Vault, unavailable};

unsafe extern "C" {
    fn cloud_session_load(bytes: *mut *mut c_void, length: *mut usize) -> c_int;
    fn cloud_session_store(bytes: *const c_void, length: usize) -> c_int;
    fn cloud_session_remove() -> c_int;
}

impl Vault {
    pub(super) fn directory() -> Result<PathBuf> {
        let home = std::env::home_dir().ok_or_else(unavailable)?;
        let directory = home.join("Library/Application Support/app.cloudstorage.gui");
        std::fs::create_dir_all(&directory)?;
        Ok(directory)
    }

    pub(super) fn load(&self) -> Result<Option<String>> {
        let mut bytes = std::ptr::null_mut();
        let mut length = 0;
        // SAFETY: keychain.m returns a malloc allocation of at least length
        // bytes on success. Copy while live and free even if decoding fails.
        unsafe {
            match cloud_session_load(&mut bytes, &mut length) {
                0 => {
                    let data = std::slice::from_raw_parts(bytes.cast::<u8>(), length);
                    let result = std::str::from_utf8(data).map(str::to_owned);
                    libc::free(bytes);
                    Ok(Some(result?))
                }
                1 => Ok(None),
                _ => Err(unavailable()),
            }
        }
    }

    pub(super) fn store(&self, value: &[u8]) -> Result<()> {
        // SAFETY: the synchronous bridge copies the slice before returning.
        let status = unsafe { cloud_session_store(value.as_ptr().cast(), value.len()) };
        ensure!(status == 0, "Keychain write failed");
        Ok(())
    }

    pub(super) fn remove(&self) -> Result<()> {
        // SAFETY: no caller-owned memory crosses this bridge.
        ensure!(
            unsafe { cloud_session_remove() } == 0,
            "Keychain delete failed"
        );
        Ok(())
    }
}
