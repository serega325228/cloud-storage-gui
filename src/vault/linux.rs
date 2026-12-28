use std::collections::HashMap;
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;

use anyhow::{Result, ensure};
use secret_service::EncryptionType;
use secret_service::blocking::{Item, SecretService};
use sha2::{Digest, Sha256};

use super::{PathBuf, Vault, unavailable};

// A home directory or keyring can be shared across machines. Do not select
// another device's refresh token or expose the raw machine ID in attributes.
fn device() -> Result<String> {
    let id = std::fs::read_to_string("/etc/machine-id")?;
    let id = id.trim();
    ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "Missing machine ID"
    );
    let hash = Sha256::new()
        .chain_update(b"app.cloudstorage.gui\0")
        .chain_update(id)
        .finalize();
    Ok(format!("{hash:x}"))
}

fn attributes(device: &str) -> HashMap<&str, &str> {
    HashMap::from([
        ("application", "app.cloudstorage.gui"),
        ("slot", "session"),
        ("device", device),
    ])
}

// Search across collections so changing the default keyring cannot strand a
// spent record. Never silently skip locked matches or request an unlock.
fn items<'a>(service: &'a SecretService<'a>, device: &str) -> Result<Vec<Item<'a>>> {
    let matches = service.search_items(attributes(device))?;
    ensure!(matches.locked.is_empty(), "Locked sign-in");
    Ok(matches.unlocked)
}

impl Vault {
    pub(super) fn directory() -> Result<PathBuf> {
        // Unlike HOME or XDG_DATA_HOME this is stable across launchers.
        let mut entry = std::mem::MaybeUninit::uninit();
        let mut buffer = [0; 16384];
        let mut result = std::ptr::null_mut();
        // SAFETY: getpwuid_r initializes entry and its strings in buffer on
        // success. Copy the path while both are alive.
        let home = unsafe {
            let status = libc::getpwuid_r(
                libc::geteuid(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut result,
            );
            ensure!(
                status == 0 && !result.is_null() && !(*result).pw_dir.is_null(),
                "Missing home directory"
            );
            PathBuf::from(OsStr::from_bytes(
                CStr::from_ptr((*result).pw_dir).to_bytes(),
            ))
        };
        ensure!(home.is_absolute(), "Invalid home directory");
        let directory = home.join(".local/share/app.cloudstorage.gui");
        std::fs::create_dir_all(&directory)?;
        Ok(directory)
    }

    pub(super) fn load(&self) -> Result<Option<String>> {
        let service = SecretService::connect(EncryptionType::Dh)?;
        let found = items(&service, &device()?)?;
        match found.as_slice() {
            [] => {
                // Some providers hide even item metadata while locked.
                service.get_default_collection()?.ensure_unlocked()?;
                Ok(None)
            }
            [item] => Ok(Some(String::from_utf8(item.get_secret()?)?)),
            _ => Err(unavailable()),
        }
    }

    pub(super) fn store(&self, value: &[u8]) -> Result<()> {
        let service = SecretService::connect(EncryptionType::Dh)?;
        let device = device()?;
        let found = items(&service, &device)?;
        match found.as_slice() {
            [] => {
                let collection = service.get_default_collection()?;
                collection.ensure_unlocked()?;
                collection.create_item(
                    "Cloud Storage sign-in",
                    attributes(&device),
                    value,
                    true,
                    "application/json",
                )?;
            }
            [item] => item.set_secret(value, "application/json")?,
            _ => return Err(unavailable()),
        }
        Ok(())
    }

    pub(super) fn remove(&self) -> Result<()> {
        let service = SecretService::connect(EncryptionType::Dh)?;
        let found = items(&service, &device()?)?;
        if found.is_empty() {
            service.get_default_collection()?.ensure_unlocked()?;
        }
        for item in found {
            item.delete()?;
        }
        Ok(())
    }
}
