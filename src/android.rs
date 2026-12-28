use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use jni::objects::{JObject, JString};
use jni::refs::{Global, Reference};
use jni::{Env, JValue, JavaVM, jni_sig, jni_str};
use slint::android::AndroidApp;

// A picker may still be unwinding on a worker when android_main returns. Keep
// our own JNI reference alive for that call, not the AndroidApp's borrowed one.
type Activity = Global<JObject<'static>>;
static ACTIVITY: Mutex<Option<Arc<Activity>>> = Mutex::new(None);

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    // SAFETY: AndroidApp supplies the process VM and a live, borrowed global
    // reference to this Activity. Copy the reference before entering Slint.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let activity = vm
        .attach_current_thread(|env| -> jni::errors::Result<Activity> {
            let raw = app.activity_as_ptr().cast();
            let borrowed = unsafe { env.as_cast_raw::<JObject>(&raw)? };
            env.new_global_ref(borrowed)
        })
        .expect("Cannot access the Android activity");
    slint::android::init(app).expect("Cannot initialize the Android backend");
    *ACTIVITY.lock().unwrap() = Some(Arc::new(activity));
    let result = crate::run();
    *ACTIVITY.lock().unwrap() = None;
    result.expect("Cloud Storage failed");
}

pub(crate) fn with_activity<T>(
    call: impl FnOnce(&mut Env<'_>, &JObject<'static>) -> Result<T>,
) -> Result<T> {
    let activity = ACTIVITY
        .lock()
        .unwrap()
        .clone()
        .context("Activity closed")?;
    JavaVM::singleton()?.attach_current_thread(|env| call(env, activity.as_obj()))
}

fn send_text(text: &str, share: bool) -> Result<()> {
    with_activity(|env, activity| {
        let text = JString::from_str(env, text)?;
        let sent = env
            .call_method(
                activity,
                jni_str!("sendText"),
                jni_sig!("(Ljava/lang/String;Z)Z"),
                &[JValue::Object(text.as_ref()), JValue::Bool(share)],
            )?
            .z()?;
        anyhow::ensure!(sent, "Android could not send text");
        Ok(())
    })
}

pub fn copy_text(text: &str) -> Result<()> {
    send_text(text, false)
}

pub fn share_url(url: &str) -> Result<()> {
    send_text(url, true)
}

pub fn cache_dir() -> Result<PathBuf> {
    with_activity(|env, activity| {
        let cache = env
            .call_method(
                activity,
                jni_str!("getCacheDir"),
                jni_sig!("()Ljava/io/File;"),
                &[],
            )?
            .l()?;
        let path = env
            .call_method(
                cache,
                jni_str!("getAbsolutePath"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        Ok(JString::cast_local(env, path)?.try_to_string(env)?.into())
    })
}

pub fn pick() -> Result<Option<PathBuf>> {
    let directory = tempfile::tempdir_in(cache_dir()?)?;
    let name = with_activity(|env, activity| {
        let path = directory.path().to_str().context("Invalid cache path")?;
        let destination = JString::from_str(env, path)?;
        let name = env
            .call_method(
                activity,
                jni_str!("importDocument"),
                jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"),
                &[JValue::Object(destination.as_ref())],
            )?
            .l()?;
        if name.is_null() {
            return Ok(None);
        }
        Ok(Some(JString::cast_local(env, name)?.try_to_string(env)?))
    })?;
    // Cancellation and all errors drop the directory, including partial copies.
    Ok(name.map(|name| directory.keep().join(name)))
}

pub fn export(path: &Path) -> Result<bool> {
    with_activity(|env, activity| {
        let source = JString::from_str(env, path.to_str().context("Invalid download path")?)?;
        Ok(env
            .call_method(
                activity,
                jni_str!("exportDocument"),
                jni_sig!("(Ljava/lang/String;)Z"),
                &[JValue::Object(source.as_ref())],
            )?
            .z()?)
    })
}
