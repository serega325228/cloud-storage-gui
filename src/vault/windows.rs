use std::ptr;

use anyhow::{Result, ensure};
use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
    CredDeleteW, CredFree, CredReadW, CredWriteW,
};
use windows_sys::core::{PCWSTR, w};

use super::{PathBuf, Vault, unavailable};

const TARGET: PCWSTR = w!("app.cloudstorage.gui/session");

impl Vault {
    pub(super) fn directory() -> Result<PathBuf> {
        dirs::data_local_dir().ok_or_else(unavailable)
    }

    pub(super) fn load(&self) -> Result<Option<String>> {
        let mut credential = ptr::null_mut();
        // SAFETY: TARGET is NUL terminated. CredReadW supplies one allocation
        // containing both the credential and its blob until CredFree below.
        unsafe {
            if CredReadW(TARGET, CRED_TYPE_GENERIC, 0, &mut credential) == 0 {
                return if GetLastError() == ERROR_NOT_FOUND {
                    Ok(None)
                } else {
                    Err(unavailable())
                };
            }
            let item = &*credential;
            let result = if item.Persist != CRED_PERSIST_LOCAL_MACHINE {
                Err(unavailable())
            } else if item.CredentialBlobSize == 0 {
                Ok(String::new())
            } else {
                let bytes = std::slice::from_raw_parts(
                    item.CredentialBlob,
                    item.CredentialBlobSize as usize,
                );
                std::str::from_utf8(bytes)
                    .map(str::to_owned)
                    .map_err(|_| unavailable())
            };
            CredFree(credential.cast());
            result.map(Some)
        }
    }

    pub(super) fn store(&self, value: &[u8]) -> Result<()> {
        ensure!(
            value.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize,
            "Credential too large"
        );
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: TARGET.cast_mut(),
            UserName: w!("Cloud Storage").cast_mut(),
            CredentialBlobSize: value.len() as u32,
            CredentialBlob: value.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: CredWriteW treats all fields as input; the strings are
        // static and value lives for the duration of this synchronous call.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(unavailable());
        }
        Ok(())
    }

    pub(super) fn remove(&self) -> Result<()> {
        // SAFETY: TARGET is a static NUL-terminated string.
        unsafe {
            if CredDeleteW(TARGET, CRED_TYPE_GENERIC, 0) == 0 && GetLastError() != ERROR_NOT_FOUND {
                return Err(unavailable());
            }
        }
        Ok(())
    }
}
