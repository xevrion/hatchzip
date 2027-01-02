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
use std::sync::OnceLock;

use jni::EnvUnowned;
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, jlong};
use serde::Serialize;
use serde_json::json;

use crate::bridge::{Bridge, BridgeError, BridgeResult, ErrorKind, Part};

/// Set once by `Native.init`. The bridge locks only what each call needs,
/// so `progress` is answered while another call opens or plans.
static BRIDGE: OnceLock<Bridge> = OnceLock::new();

fn with_bridge<T>(f: impl FnOnce(&Bridge) -> BridgeResult<T>) -> BridgeResult<T> {
    match BRIDGE.get() {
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
        BRIDGE.get_or_init(|| Bridge::new(dir.into()));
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
    primary: jboolean,
) -> JString<'caller> {
    // Owned from the first line, so no early return leaks it.
    let file = (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) });
    reply(env, |env| {
        let uri = uri.try_to_string(env)?;
        let name = name.try_to_string(env)?;
        Ok(answer(match file {
            Some(file) => with_bridge(|b| b.open(file, &uri, &name, primary)),
            None => Err(BridgeError::new(
                ErrorKind::Internal,
                "no descriptor was handed over",
            )),
        }))
    })
}

/// The app passes "" for no password. Never logged, never kept: it lives
/// in this call, and in the run's thread for as long as the run does.
fn password_of(
    env: &mut jni::Env<'_>,
    password: &JString<'_>,
) -> jni::errors::Result<Option<String>> {
    let password = password.try_to_string(env)?;
    Ok((!password.is_empty()).then_some(password))
}

/// One volume of a split set as `Native.openSet` lists it. `fd` is -1 for
/// a volume the app found gone.
#[derive(serde::Deserialize)]
struct PartArg {
    fd: i32,
    uri: String,
    name: String,
}

/// Takes ownership of every descriptor in `parts`, a JSON list of
/// `{"fd", "uri", "name"}`, first volume first, whatever happens.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_openSet<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    parts: JString<'caller>,
    tree: JString<'caller>,
    primary: jboolean,
) -> JString<'caller> {
    reply(env, |env| {
        let parts = parts.try_to_string(env)?;
        let parsed: Vec<PartArg> = match serde_json::from_str(&parts) {
            Ok(p) => p,
            Err(e) => {
                // The descriptors are still ours: close every one the list
                // names, as far as it reads at all.
                let fds = serde_json::from_str::<Vec<serde_json::Value>>(&parts)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|v| v.get("fd")?.as_i64())
                    .filter_map(|fd| i32::try_from(fd).ok().filter(|fd| *fd >= 0))
                    .collect::<Vec<_>>();
                for fd in fds {
                    // SAFETY: the app handed this descriptor over to be owned here.
                    drop(unsafe { File::from_raw_fd(fd) });
                }
                return Ok(answer::<()>(Err(BridgeError::new(
                    ErrorKind::Internal,
                    format!("the parts could not be read: {e}"),
                ))));
            }
        };
        // Owned from here, so every return closes them.
        let parts: Vec<Part> = parsed
            .into_iter()
            .map(|p| Part {
                file: (p.fd >= 0).then(|| unsafe { File::from_raw_fd(p.fd) }),
                uri: p.uri,
                name: p.name,
            })
            .collect();
        let tree = tree.try_to_string(env)?;
        let mut iter = parts.into_iter();
        Ok(answer(match iter.next() {
            Some(first) => {
                let rest: Vec<Part> = iter.collect();
                with_bridge(|b| b.open_set(first, rest, &tree, primary))
            }
            None => Err(BridgeError::new(
                ErrorKind::Internal,
                "no descriptor was handed over",
            )),
        }))
    })
}

/// `names` is a JSON list of the file names in the picked document's folder.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_volumeNames<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    picked: JString<'caller>,
    names: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let picked = picked.try_to_string(env)?;
        let names = names.try_to_string(env)?;
        Ok(answer(
            serde_json::from_str::<Vec<String>>(&names)
                .map_err(|e| {
                    BridgeError::new(
                        ErrorKind::Internal,
                        format!("the names could not be read: {e}"),
                    )
                })
                .and_then(|names| crate::bridge::volume_names(&picked, &names)),
        ))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_plan<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
    output_dir: JString<'caller>,
    password: JString<'caller>,
    other_volume: jboolean,
) -> JString<'caller> {
    reply(env, |env| {
        let dir = output_dir.try_to_string(env)?;
        let password = password_of(env, &password)?;
        Ok(answer(with_bridge(|b| {
            b.plan(handle, Path::new(&dir), password.as_deref(), other_volume)
        })))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_start<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
    output_dir: JString<'caller>,
    password: JString<'caller>,
    output_tree: JString<'caller>,
    other_volume: jboolean,
) -> JString<'caller> {
    reply(env, |env| {
        let dir = output_dir.try_to_string(env)?;
        let password = password_of(env, &password)?;
        // Empty for the default folder, which needs no grant.
        let tree = output_tree.try_to_string(env)?;
        let tree = Some(tree.as_str()).filter(|t| !t.is_empty());
        Ok(answer(with_bridge(|b| {
            b.start(
                handle,
                Path::new(&dir),
                password.as_deref(),
                tree,
                other_volume,
            )
        })))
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
        Ok(answer(with_bridge(|b| {
            b.restore(&run, None).map(|r| r.how)
        })))
    })
}

/// `restore` with the archive's password ("" for none), answering how it
/// ended with the files it left as they are.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_restoreWith<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    run: JString<'caller>,
    password: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let run = run.try_to_string(env)?;
        let password = password_of(env, &password)?;
        Ok(answer(with_bridge(|b| {
            b.restore(&run, password.as_deref())
        })))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_forget<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    run: JString<'caller>,
) -> JString<'caller> {
    reply(env, |env| {
        let run = run.try_to_string(env)?;
        Ok(answer(with_bridge(|b| b.forget(&run))))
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

/// Own the detached document even if decoding the argument fails.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_app_engine_Native_pack<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    operation: JString<'caller>,
    arg: JString<'caller>,
    fd: jint,
) -> JString<'caller> {
    // SAFETY: Kotlin detached this descriptor and never uses it again.
    let file = (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) });
    reply(env, |env| {
        let op = operation.try_to_string(env)?;
        let arg = arg.try_to_string(env)?;
        Ok(answer(with_bridge(|b| b.pack(&op, &arg, file))))
    })
}
