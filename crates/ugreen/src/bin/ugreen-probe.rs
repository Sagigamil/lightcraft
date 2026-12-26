//! A local UGOS/UGREENlink reachability probe.
//!
//! Credentials come from the environment, never from arguments, files in the repository, or this
//! output. Use it before enabling the NAS destination in the app:
//!
//! ```text
//! LIGHTCRAFT_UGREEN_ALIAS=myalias \        # or LIGHTCRAFT_UGREEN_URL=https://nas:9443
//! LIGHTCRAFT_UGREEN_USER=probe \
//! LIGHTCRAFT_UGREEN_PASS=... \
//! LIGHTCRAFT_UGREEN_PATH=/PhotoBackup \
//! cargo run -p lightcraft-ugreen --bin ugreen-probe
//! ```
//!
//! If the account uses OTP, the first run stops with `OTP required`; set
//! `LIGHTCRAFT_UGREEN_OTP=123456` and run it again. The probe lists the folder, uploads one small
//! file, downloads it, verifies SHA-256, and moves the test file to the NAS recycle bin.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

#[cfg(target_arch = "wasm32")]
fn main() {
    eprintln!("The UGREEN probe needs a native terminal and network access.");
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    native::main();
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::io::{IsTerminal, Write};

    use lightcraft_ugreen::{Client, Error, Login};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    fn env(name: &str) -> Option<String> {
        std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
    }

    fn interactive() -> bool {
        std::io::stdin().is_terminal()
    }

    fn prompt(label: &str) -> Result<String, Error> {
        eprint!("{label}");
        std::io::stderr().flush().map_err(|e| Error::Other(e.to_string()))?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map_err(|e| Error::Other(e.to_string()))?;
        Ok(line.trim().to_string())
    }

    /// Environment first (scripts), then a visible terminal prompt for non-secret values.
    fn required(name: &str, label: &str) -> Result<String, Error> {
        if let Some(value) = env(name) {
            return Ok(value);
        }
        if !interactive() {
            return Err(Error::Other(format!("set {name} (no terminal to prompt)")));
        }
        prompt(label)
    }

    /// Passwords and OTP codes are hidden, and never read from shell arguments.
    fn secret(name: &str, label: &str) -> Result<String, Error> {
        if let Some(value) = env(name) {
            return Ok(value);
        }
        if !interactive() {
            return Err(Error::Other(format!("set {name} (no terminal to prompt)")));
        }
        rpassword::prompt_password(label).map_err(|e| Error::Other(format!("{label}: {e}")))
    }

    pub(super) fn main() {
        match run() {
            Ok(()) => {}
            Err(e) => {
                eprintln!("ugreen probe: {e}");
                std::process::exit(1);
            }
        }
    }

    fn run() -> Result<(), Error> {
        let alias = env("LIGHTCRAFT_UGREEN_ALIAS");
        let url = env("LIGHTCRAFT_UGREEN_URL");
        let username = required("LIGHTCRAFT_UGREEN_USER", "UGOS username: ")?;
        let password = secret("LIGHTCRAFT_UGREEN_PASS", "UGOS password (hidden): ")?;
        let folder = env("LIGHTCRAFT_UGREEN_PATH").unwrap_or_else(|| "/".into());
        let root_type = env("LIGHTCRAFT_UGREEN_ROOT_TYPE").and_then(|v| v.parse().ok()).unwrap_or(3u32);
        let base = match (url, alias) {
            (Some(url), _) => url,
            (None, Some(alias)) if looks_like_host(&alias) => alias,
            (None, Some(alias)) => {
                println!("resolving UGREENlink alias {alias} (from LIGHTCRAFT_UGREEN_ALIAS)");
                Client::resolve_alias(&alias).map_err(alias_error)?
            }
            (None, None) => {
                let value = required("LIGHTCRAFT_UGREEN_ALIAS", "UGREENlink alias or UGOS URL: ")?;
                if value.starts_with("http://") || value.starts_with("https://") || looks_like_host(&value) {
                    if !value.contains("://") {
                        println!("using direct UGOS URL https://{value}");
                    }
                    value
                } else {
                    println!("resolving UGREENlink alias {value}");
                    Client::resolve_alias(&value).map_err(alias_error)?
                }
            }
        };
        println!("UGOS base: {}", base);

        let mut client = Client::new(&base)?;
        let mut login = client.login(&username, &password, true)?;
        if let Login::CodeRequired { token_id, urgent_email, .. } = &login {
            let code = secret(
                "LIGHTCRAFT_UGREEN_OTP",
                &format!("OTP sent to {} (hidden, or set LIGHTCRAFT_UGREEN_OTP): ", urgent_email.as_deref().unwrap_or("the configured device")),
            )?;
            login = client.verify_code(token_id, &code, true)?;
        }
        let session = match login {
            Login::Success(session) => session,
            Login::CodeRequired { .. } => return Err(Error::Other("login still requires a code".into())),
        };
        println!("login: ok, uid={}, keepalive={}", session.uid, session.keepalive);
        if !client.check_login()? {
            return Err(Error::Other("login succeeded but /is_login rejected the session".into()));
        }
        println!("session check: ok");

        println!("listing {folder} (root_type {root_type})");
        // UGOS root is often not "/": root entries carry the real absolute path (for example
        // /volume1/LightCraft or /home/<user>). Resolve a friendly path by name before listing.
        let folder = resolve_folder(&client, &folder, root_type)?;
        let entries = match client.list_dir(&folder, root_type) {
            Ok(entries) => entries,
            Err(error) => {
                println!("list failed: {error}");
                // Show what the account can actually see, without inventing a fallback folder.
                for (kind, path) in [(3u32, "/"), (4u32, "/"), (3u32, ""), (4u32, "")] {
                    match client.list_dir(path, kind) {
                        Ok(roots) => {
                            println!("root_type {kind} at {:?}:", if path.is_empty() { "" } else { path });
                            for root in roots.iter().take(20) {
                                println!("  {} => {}", root.name, if root.path.is_empty() { "<no path>" } else { &root.path });
                            }
                        }
                        Err(e) => println!("root_type {kind} at {:?} failed: {e}", if path.is_empty() { "" } else { path }),
                    }
                }
                return Err(error);
            }
        };
        println!("list {folder}: {} entries", entries.len());
        for entry in entries.iter().take(5) {
            println!("  {} {} ({} bytes)", if entry.is_dir { "dir " } else { "file" }, entry.name, entry.size);
        }

        let id = uuid::Uuid::new_v4();
        let remote = join(&folder, &format!("lightcraft-probe-{id}.bin"));
        let payload = format!("LightCraft UGOS probe {id}\n").into_bytes();
        let expected = hex(&Sha256::digest(&payload));
        println!("upload {} ({} bytes)", remote, payload.len());
        client.upload(&remote, &payload)?;
        let downloaded = client.download(&remote)?;
        let actual = hex(&Sha256::digest(&downloaded));
        if downloaded != payload {
            return Err(Error::Other(format!("download differs: expected {expected}, got {actual}")));
        }
        println!("download: ok, SHA-256 {actual}");
        client.trash(&remote)?;
        println!("probe: ok (test file moved to the recycle bin)");

        // A tiny report a user can paste without exposing credentials or session tokens.
        println!(
            "{}",
            json!({
                "ok": true,
                "alias": env("LIGHTCRAFT_UGREEN_ALIAS"),
                "base_host": base_host(&base),
                "folder": folder,
                "entries": entries.len(),
                "uploaded_bytes": payload.len(),
                "sha256": actual
            })
        );
        Ok(())
    }

    /// Attach the likely cause when an old exported value wins over the prompt.
    fn alias_error(error: Error) -> Error {
        match error {
            Error::Other(message) if message.contains("UGREENlink ID") => Error::Other(format!(
                "{message}\n\
             The alias came from LIGHTCRAFT_UGREEN_ALIAS (or the prompt). An old value in the same PowerShell session takes priority over the prompt; update it with `$env:LIGHTCRAFT_UGREEN_ALIAS = \"<current-id>\"` or remove it with `Remove-Item Env:LIGHTCRAFT_UGREEN_ALIAS` and rerun."
            )),
            other => other,
        }
    }

    /// A LAN address typed where the alias is expected (`192.168.1.5:9443`, `nas.local`).
    fn looks_like_host(value: &str) -> bool {
        (value.contains(':') || value.contains('.')) && !value.contains(char::is_whitespace) && !value.contains('/')
    }

    /// Turn `/LightCraft` into the absolute path the NAS reports for that root entry.
    fn resolve_folder(client: &Client, folder: &str, root_type: u32) -> Result<String, Error> {
        if folder.is_empty() || folder == "/" {
            return Ok(folder.to_string());
        }
        let wanted = folder.rsplit('/').next().unwrap_or(folder);
        for kind in [root_type, 3, 4] {
            let roots = match client.list_dir("", kind) {
                Ok(roots) => roots,
                Err(_) => continue,
            };
            if let Some(entry) = roots.iter().find(|e| e.name.eq_ignore_ascii_case(wanted))
                && !entry.path.is_empty()
                && entry.path != folder
            {
                println!("resolved {folder} to {}", entry.path);
                return Ok(entry.path.clone());
            }
        }
        Ok(folder.to_string())
    }

    fn join(dir: &str, name: &str) -> String {
        if dir.is_empty() || dir == "/" { format!("/{name}") } else { format!("{}/{}", dir.trim_end_matches('/'), name) }
    }

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    fn base_host(base: &str) -> String {
        let without_scheme = base.split_once("://").map_or(base, |(_, rest)| rest);
        without_scheme.split('/').next().unwrap_or(without_scheme).to_string()
    }
}
