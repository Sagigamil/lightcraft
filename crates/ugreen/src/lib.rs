//! An unofficial UGOS Pro / UGREENlink client, built from the public behaviour of
//! [`TsFreddie/ug-file`](https://github.com/TsFreddie/ug-file) (MIT).
//!
//! It is deliberately small and transport-honest: HTTPS through `ureq`/rustls (its streaming
//! upload path avoids a relay reset that the hand-rolled fetch writer hit above ~64 KiB), RSA
//! PKCS#1 v1.5 for the password and the per-request token, and no credential persistence. The
//! command-line probe in `src/bin/ugreen-probe.rs` reads secrets from the environment and prints
//! only sanitized results.
//!
//! UGOS and UGREENlink are unofficial interfaces. Endpoints can change without notice; a failure
//! here is reported, never hidden behind another protocol.
#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod client;
pub mod crypto;

pub use client::{Client, Entry, Error, Login, Session, TrustInfo, reset_upload_bytes, upload_bytes};
