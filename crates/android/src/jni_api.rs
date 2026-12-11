//! The functions `dev.hatchzip.app.engine.Native` declares `external`. Each
//! one turns its arguments into a [`Bridge`] call and the answer into JSON:
//! `{"ok": value}` or `{"err": {"kind": ..., "message": ...}}`.
//!
//! `with_env` runs each body inside `catch_unwind`, so a panic never crosses
//! into the JVM; the policy then throws a `RuntimeException`, which
//! `NativeEngine` turns into an internal error. Rust never calls into the
//! JVM, and no thread of its own is ever attached to it.

use std::fs::File;
use std::os::fd::FromRawFd;
use std::path::Path;
use std::sync::Mutex;

use jni::EnvUnowned;
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JClass, JString};
use jni::sys::{jint, jlong};
use serde::Serialize;
use serde_json::json;

use crate::bridge::{Bridge, BridgeError, BridgeResult, ErrorKind};

static BRIDGE: Mutex<Option<Bridge>> = Mutex::new(None);

fn with_bridge<T>(f: impl FnOnce(&mut Bridge) -> BridgeResult<T>) -> BridgeResult<T> {
    let mut guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_mut() {
        Some(bridge) => f(bridge),
        None => Err(BridgeError::new(
            ErrorKind::Internal,
            "the engine was used before Native.init",
        )),
    }
}

pub(crate) fn answer<T: Serialize>(result: BridgeResult<T>) -> String {
    match result {
        Ok(value) => json!({ "ok": value }).to_string(),
        Err(e) => json!({ "err": e }).to_string(),
    }
}

/// Runs `f` with the native method's environment and returns its JSON as a
/// Java string.
fn reply<'caller>(
    mut env: EnvUnowned<'caller>,
    f: impl FnOnce(&mut jni::Env<'caller>) -> jni::errors::Result<String>,
) -> JString<'caller> {
    env.with_env(|env| -> jni::errors::Result<_> {
        let text = f(env)?;
        JString::from_str(env, text)
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_init<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    state_dir: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let dir = state_dir.try_to_string(env)?;
        let mut guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(Bridge::new(dir.into()));
        }
        Ok(answer(Ok(())))
    })
}

/// Takes ownership of `fd` whatever happens: it is closed on refusal.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_open<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    fd: jint,
    uri: JString<'caller>,
    name: JString<'caller>,
) -> JString<'caller> {
    // Owned from the first line, so no early return leaks it.
    let file = (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) });
    reply(env, |env| {
        let uri = uri.try_to_string(env)?;
        let name = name.try_to_string(env)?;
        Ok(answer(match file {
            Some(file) => with_bridge(|b| b.open(file, &uri, &name)),
            None => Err(BridgeError::new(
                ErrorKind::Internal,
                "no descriptor was handed over",
            )),
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_plan<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
    output_parent: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let parent = output_parent.try_to_string(env)?;
        Ok(answer(with_bridge(|b| b.plan(handle, Path::new(&parent)))))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_start<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
    output_parent: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let parent = output_parent.try_to_string(env)?;
        Ok(answer(with_bridge(|b| b.start(handle, Path::new(&parent)))))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_progress<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    run: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let run = run.try_to_string(env)?;
        Ok(answer(with_bridge(|b| Ok(b.progress(&run)))))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_cancel<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    run: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let run = run.try_to_string(env)?;
        Ok(answer(with_bridge(|b| {
            b.cancel(&run);
            Ok(())
        })))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_finish<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    run: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let run = run.try_to_string(env)?;
        Ok(answer(with_bridge(|b| b.finish(&run))))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_listRuns<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) -> JString<'caller> {
    reply(env, |_| Ok(answer(with_bridge(|b| Ok(b.list_runs())))))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_restore<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    run: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let run = run.try_to_string(env)?;
        Ok(answer(with_bridge(|b| b.restore(&run))))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_release<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
) -> JString<'caller> {
    reply(env, |_| {
        Ok(answer(with_bridge(|b| {
            b.release(handle);
            Ok(())
        })))
    })
}
