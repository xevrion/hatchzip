//! `libhatchzip_android.so`: the JNI bridge between the Android app and
//! `hatchzip-core`. docs/android.md is the design.
//!
//! The archive arrives as a raw descriptor, which only a Unix system has.
//! The crate builds on any host so the workspace's checks cover it, and its
//! tests run on Linux and macOS; on Windows it is empty.
#![cfg(unix)]

pub mod bridge;
mod jni_api;
