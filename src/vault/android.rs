use std::fs::{self, File};
use std::io::{ErrorKind, Write};

use anyhow::{Result, ensure};
use jni::objects::{JByteArray, JString};
use jni::refs::Reference;
use jni::{JValue, jni_sig, jni_str};

use super::{PathBuf, Vault};
use crate::android::with_activity;

const BLOB: &str = "session.gcm";

fn transform(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    with_activity(|env, activity| {
        let input = env.byte_array_from_slice(bytes)?;
        let output = env
            .call_method(
                activity,
                jni_str!("protectSession"),
                jni_sig!("([BZ)[B"),
                &[JValue::Object(input.as_ref()), JValue::Bool(encrypt)],
            )?
            .l()?;
        ensure!(!output.is_null(), "Keystore operation failed");
        let array = JByteArray::cast_local(env, output)?;
        Ok(env.convert_byte_array(&array)?)
    })
}

impl Vault {
    pub(super) fn directory() -> Result<PathBuf> {
        with_activity(|env, activity| {
            let directory = env
                .call_method(
                    activity,
                    jni_str!("getNoBackupFilesDir"),
                    jni_sig!("()Ljava/io/File;"),
                    &[],
                )?
                .l()?;
            ensure!(!directory.is_null(), "Missing private storage");
            let path = env
                .call_method(
                    directory,
                    jni_str!("getAbsolutePath"),
                    jni_sig!("()Ljava/lang/String;"),
                    &[],
                )?
                .l()?;
            Ok(JString::cast_local(env, path)?.try_to_string(env)?.into())
        })
    }

    pub(super) fn load(&self) -> Result<Option<String>> {
        match fs::read(self.directory.join(BLOB)) {
            Ok(blob) => Ok(Some(String::from_utf8(transform(&blob, false)?)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn store(&self, value: &[u8]) -> Result<()> {
        let encrypted = transform(value, true)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        file.write_all(&encrypted)?;
        file.as_file().sync_all()?;
        file.persist(self.directory.join(BLOB))?;
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    pub(super) fn remove(&self) -> Result<()> {
        match fs::remove_file(self.directory.join(BLOB)) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        // Commit the unlink before the worker can spend the refresh token.
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}
