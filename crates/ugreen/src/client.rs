//! UGOS Pro / UGREENlink client. HTTPS requests go through `ureq` (rustls), which streams large
//! upload bodies the way the official clients do; no credentials are kept after login unless the
//! caller explicitly stores the returned `Session`.
use std::io::Read as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lightcraft_fetch::http::{self, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::crypto;

/// Bytes accepted by the NAS during upload slices in this process (for a live speed readout).
static UPLOADED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Bytes uploaded since the last [`reset_upload_bytes`].
pub fn upload_bytes() -> u64 {
    UPLOADED_BYTES.load(Ordering::Relaxed)
}

/// Start a new upload measurement window.
pub fn reset_upload_bytes() {
    UPLOADED_BYTES.store(0, Ordering::Relaxed);
}

/// Most JSON accepted from one API response.
const MAX_JSON: u64 = 16 * 1024 * 1024;
/// Most file bytes one download reads (the probe and the first integration use this bound).
pub const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Http(#[from] http::HttpError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("UGOS API {code}: {msg}")]
    Api { code: i64, msg: String },
    #[error("{0}")]
    Other(String),
}

/// A keepalive session: the only credential worth persisting, and only in the app's private
/// storage/Keystore. `token` is sent encrypted with `public_key` on every request.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub token_id: String,
    pub token: String,
    pub uid: u64,
    pub public_key: String,
    pub keepalive: bool,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("token_id", &self.token_id)
            .field("token", &"<redacted>")
            .field("uid", &self.uid)
            .field("public_key", &"<redacted>")
            .field("keepalive", &self.keepalive)
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrustInfo {
    pub client_type: String,
    pub system: String,
    pub dev_name: String,
}

impl Default for TrustInfo {
    fn default() -> Self {
        Self { client_type: "sdk".into(), system: std::env::consts::OS.into(), dev_name: "lightcraft-ugreen".into() }
    }
}

/// What a login returned: a usable session, or an OTP challenge that must be answered.
#[derive(Clone, Debug)]
pub enum Login {
    Success(Session),
    CodeRequired { token_id: String, uid: Option<u64>, urgent_email: Option<String>, data: Value },
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub mtime: f64,
    pub is_dir: bool,
}

struct Reply {
    rsa_token: Option<String>,
    body: Vec<u8>,
}

#[derive(Deserialize)]
struct Envelope<T> {
    code: i64,
    #[serde(default)]
    msg: Option<String>,
    data: Option<T>,
}

#[derive(Deserialize)]
struct ListData {
    #[serde(default)]
    right_files: Option<FileList>,
}

#[derive(Deserialize)]
struct FileList {
    #[serde(default)]
    files: Option<Vec<RawEntry>>,
}

#[derive(Deserialize)]
struct RawEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    mtime: f64,
    #[serde(default)]
    file_type: i64,
}

#[derive(Deserialize)]
struct DownloadToken {
    #[serde(default)]
    dl_url: String,
}

pub struct Client {
    base: Url,
    agent: ureq::Agent,
    session: Option<Session>,
    trust: TrustInfo,
}

impl Client {
    /// A client for a direct UGOS base URL (`https://nas.example:9443` or `http://192.168.1.2`).
    pub fn new(base_url: &str) -> Result<Self, Error> {
        let trimmed = base_url.trim();
        let normalized = if trimmed.contains("://") { trimmed.to_string() } else { format!("https://{trimmed}") };
        // ureq/rustls sends large bodies the way OpenSSL does; the hand-rolled fetch writer was
        // reset by the UGREENlink relay above a few hundred KiB.
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(15)))
            // A dead relay or ISP path can hold a TCP connection open without ever answering. Keep
            // request timeouts short enough that the worker's retry loop takes over in about a
            // minute instead of hanging for ten: an overnight sync must survive a dropped link.
            .timeout_global(Some(Duration::from_secs(120)))
            .timeout_per_read(Some(Duration::from_secs(60)))
            .timeout_per_write(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            // One request per connection: a relay can close an idle keep-alive socket between
            // calls, and a POST cannot be retried safely.
            .max_idle_connections(0)
            .max_idle_connections_per_host(0)
            .build()
            .into();
        Ok(Self { base: Url::parse(&normalized).map_err(Error::Http)?, agent, session: None, trust: TrustInfo::default() })
    }

    /// Resolve a UGREENlink alias with the public relay lookup. The result is a base URL.
    pub fn resolve_alias(alias: &str) -> Result<String, Error> {
        let url = "https://api.ugnas.com/api/p2p/v2/ta/nodeInfo/byAlias";
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .build()
            .into();
        let body = serde_json::to_vec(&json!({ "alias": alias.trim() }))?;
        let mut request = agent.post(url).header("Content-Type", "application/json");
        // The official UGREENlink page sends its language with the lookup.
        request = request.header("lang", "en-US");
        let mut response = request.send(&body).map_err(|e| Error::Other(e.to_string()))?;
        if !(200..300).contains(&response.status().as_u16()) {
            return Err(Error::Other(format!("HTTP {} from the UGREENlink lookup", response.status())));
        }
        let bytes = response.body_mut().with_config().limit(MAX_JSON).read_to_vec().map_err(|e| Error::Other(e.to_string()))?;
        let envelope: Envelope<Value> = serde_json::from_slice(&bytes)?;
        let data = match envelope_data(envelope, "UGREENlink lookup") {
            Ok(data) => data,
            Err(Error::Api { code: 7022, .. }) => {
                return Err(Error::Other(format!(
                    "UGREENlink ID `{}` was not found. Check the ID in Control Panel → Remote Access, or use a direct NAS URL (set LIGHTCRAFT_UGREEN_URL / choose the URL prompt) instead.",
                    alias.trim()
                )));
            }
            Err(e) => return Err(e),
        };
        let relay =
            data.get("relayDomain").and_then(Value::as_str).ok_or_else(|| Error::Other("UGREENlink lookup did not return relayDomain".into()))?;
        Ok(format!("https://{}.{}", alias.trim(), relay))
    }

    pub fn set_trust(&mut self, trust: TrustInfo) {
        self.trust = trust;
    }

    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    pub fn restore(&mut self, session: Session) {
        self.session = Some(session);
    }

    pub fn logout(&mut self) {
        self.session = None;
    }

    /// Get the RSA key, encrypt the password, and exchange it for a session or an OTP challenge.
    pub fn login(&mut self, username: &str, password: &str, keepalive: bool) -> Result<Login, Error> {
        let body = serde_json::to_vec(&json!({ "username": username }))?;
        let reply = self.call("POST", "/ugreen/v1/verify/check", None, false, Some(&body), &json_headers())?;
        let key = reply.rsa_token.ok_or_else(|| Error::Other("the server returned no x-rsa-token".into()))?;
        let encrypted = crypto::encrypt_base64(password, &key)?;
        let body = serde_json::to_vec(&json!({
            "username": username,
            "password": encrypted,
            "otp": true,
            "keepalive": keepalive,
            "is_simple": true
        }))?;
        let data = self
            .api_value("POST", "/ugreen/v1/verify/login", None, false, Some(&body), &json_headers())
            .map_err(|e| match e {
                Error::Api { code: 1003, .. } => Error::Other(
                    "UGOS rejected the account or password (1003). Use the account's login name, not its display name or a folder name, and confirm the password in the UGOS web UI. The folder root type (3/4) does not affect login.".into(),
                ),
                other => other,
            })?;
        self.login_from_data(data, keepalive)
    }

    /// Answer an OTP challenge from [`Client::login`] or [`Client::login_from_data`].
    pub fn verify_code(&mut self, token_id: &str, code: &str, trust: bool) -> Result<Login, Error> {
        let body = serde_json::to_vec(&json!({
            "code": code,
            "type": 1,
            "token_id": token_id,
            "trust_info": self.trust,
            "trust": trust
        }))?;
        let data = self.api_value("POST", "/ugreen/v1/verify/code/login", None, false, Some(&body), &json_headers())?;
        self.login_from_data(data, true)
    }

    fn login_from_data(&mut self, data: Value, keepalive: bool) -> Result<Login, Error> {
        if let (Some(token), Some(public_key)) = (data.get("token").and_then(Value::as_str), data.get("public_key").and_then(Value::as_str)) {
            let session = Session {
                token_id: data.get("token_id").and_then(Value::as_str).unwrap_or_default().to_string(),
                token: token.to_string(),
                uid: data.get("uid").and_then(Value::as_u64).unwrap_or(0),
                public_key: public_key.to_string(),
                keepalive,
            };
            self.session = Some(session.clone());
            return Ok(Login::Success(session));
        }
        if let Some(token_id) = data.get("token_id").and_then(Value::as_str) {
            return Ok(Login::CodeRequired {
                token_id: token_id.to_string(),
                uid: data.get("uid").and_then(Value::as_u64),
                urgent_email: data.get("urgent_email").and_then(Value::as_str).map(str::to_string),
                data,
            });
        }
        Err(Error::Other("the login response had neither a session nor an OTP challenge".into()))
    }

    /// `GET /ugreen/v1/verify/is_login`.
    pub fn check_login(&self) -> Result<bool, Error> {
        let reply = self.call("GET", "/ugreen/v1/verify/is_login", None, true, None, &[])?;
        let envelope: Envelope<Value> = serde_json::from_slice(&reply.body)?;
        Ok(envelope.code == 200)
    }

    /// List a directory. `path` is a POSIX path; `root_type` 3 = shared, 4 = personal.
    pub fn list_dir(&self, path: &str, root_type: u32) -> Result<Vec<Entry>, Error> {
        let body = serde_json::to_vec(&json!({
            "path": path,
            "limit": 2000,
            "page": 1,
            "is_shield_recycle": false,
            "data_type": 0,
            "left_no_page_show": false,
            "left_count": 5000,
            "sort_type": 1,
            "reverse": false,
            "permission": 4,
            "root_type": root_type
        }))?;
        let data: ListData = self.api("POST", "/ugreen/v2/filemgr/getDirFileListV2", None, true, Some(&body), &json_headers())?;
        let files = data.right_files.and_then(|f| f.files).unwrap_or_default();
        Ok(files.into_iter().map(|e| Entry { name: e.name, path: e.path, size: e.size, mtime: e.mtime, is_dir: e.file_type == 1 }).collect())
    }

    /// Whether a file or directory exists. The parent listing is tried with the shared and
    /// personal root types, so a standard user and an admin both work.
    pub fn exists(&self, path: &str) -> Result<bool, Error> {
        Ok(self.stat(path)?.is_some())
    }

    /// The listing entry for `path` (name, size, mtime) when it exists, from one parent listing.
    pub fn stat(&self, path: &str) -> Result<Option<Entry>, Error> {
        let (dir, name) = split_path(path)?;
        let mut parents = vec![dir.to_string()];
        if dir == "/" {
            parents.push(String::new());
        }
        for parent in parents {
            for kind in [3u32, 4u32] {
                if let Ok(entries) = self.list_dir(&parent, kind)
                    && let Some(entry) = entries.into_iter().find(|e| e.name.eq_ignore_ascii_case(name))
                {
                    return Ok(Some(entry));
                }
            }
        }
        Ok(None)
    }

    /// Create a folder (and its parents when `recursive`). A concurrent worker creating the same
    /// parent is success, not an error (UGOS answers 1327).
    pub fn mkdir(&self, path: &str, recursive: bool) -> Result<(), Error> {
        let body = serde_json::to_vec(&json!({ "path": path, "no_recursive_creation": !recursive }))?;
        match self.api::<Value>("POST", "/ugreen/v2/filemgr/createFolder", None, true, Some(&body), &json_headers()) {
            Ok(_) => Ok(()),
            Err(Error::Api { code: 1327, .. }) if recursive => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Three-step upload: pre-upload metadata, temp-info confirmation, then the raw bytes.
    pub fn upload(&self, path: &str, bytes: &[u8]) -> Result<(), Error> {
        self.upload_with_progress(path, bytes, &|_| {})
    }

    /// [`Client::upload`] reporting 1 before pre-upload, 2 after it, 3 after temp info,
    /// 4 before the data, 5 after it.
    pub fn upload_with_progress(&self, path: &str, bytes: &[u8], progress: &dyn Fn(u8)) -> Result<(), Error> {
        self.upload_sliced(path, bytes, progress, 1024 * 1024)
    }

    /// [`Client::upload_with_progress`] with an explicit slice size (used by the benchmark).
    pub fn upload_sliced(&self, path: &str, bytes: &[u8], progress: &dyn Fn(u8), slice: usize) -> Result<(), Error> {
        let slice = slice.clamp(64 * 1024, 8 * 1024 * 1024);
        let (dir, filename) = split_path(path)?;
        // A fresh id per attempt, like the official client: a temp file left by an interrupted
        // slice can be corrupt, so resuming the same id forever would keep failing on it.
        let uuid = format!("{}_1_{}", uuid::Uuid::new_v4(), crypto::md5_hex(bytes));
        let change_time =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| u64::try_from(d.as_secs()).unwrap_or(u64::MAX)).unwrap_or(0);
        let boundary = format!("----LightCraft{}", uuid::Uuid::new_v4());
        let multipart = multipart_body(
            &boundary,
            &[
                ("uuid", uuid.as_str()),
                ("dir", dir),
                ("action_type", "1"),
                ("size", &bytes.len().to_string()),
                ("begin_size", "0"),
                ("current_size", "0"),
                ("change_time", &change_time.to_string()),
                ("filename", filename),
                ("resume", "true"),
                ("first_request", "true"),
            ],
            filename,
        );
        // Not `json_headers`: two Content-Type headers make UGOS parse the multipart body as JSON.
        let headers = vec![("Content-Type", format!("multipart/form-data; boundary={boundary}"))];
        progress(1);
        let mut pre_attempt = 0u32;
        loop {
            match self.api::<Value>("POST", "/ugreen/v1/filemgr/fileUpload", None, true, Some(&multipart), &headers) {
                Ok(_) => break,
                Err(e) => {
                    pre_attempt += 1;
                    if pre_attempt >= 4 {
                        return Err(Error::Other(format!("upload pre-upload after {pre_attempt} tries: {e}")));
                    }
                    std::thread::sleep(Duration::from_millis((500u64 << pre_attempt.min(4)).min(4000)));
                }
            }
        }
        progress(2);

        let mut offset = self.uploaded_bytes(dir, &uuid, bytes.len()).map(|done| usize::try_from(done).unwrap_or(0)).unwrap_or(0).min(bytes.len());
        progress(3);

        // The UGREENlink relay closes a single upload request that runs past its buffer
        // (roughly 1–1.5 MiB from the tablet's uplink). The UGOS protocol is resumable: send
        // 1 MiB slices with `begin_size` at the offset already on the NAS and `current_size` at
        // the slice length. A failed slice is retried; the NAS reports the confirmed offset, so a
        // lost response does not corrupt the object.
        let mut attempt = 0u32;
        progress(4);
        loop {
            let end = (offset + slice).min(bytes.len());
            let chunk = bytes.get(offset..end).ok_or_else(|| Error::Other("upload slice out of range".into()))?;
            // Same key order as the official client's `ug-param`; UGOS' upload handler is strict
            // enough that a reordered object has been seen to fail mid-transfer.
            let ug_param = format!(
                "{{\"uuid\":{},\"file_name\":{},\"action_type\":1,\"size\":{},\"current_size\":{},\"resume\":true,\"dir\":{},\"change_time\":{},\"is_live_photo\":false,\"first_request\":false,\"begin_size\":{}}}",
                serde_json::to_string(&uuid)?,
                serde_json::to_string(filename)?,
                bytes.len(),
                chunk.len(),
                serde_json::to_string(dir)?,
                change_time,
                offset
            );
            let headers = vec![
                ("Content-Type", "application/octet-stream".to_string()),
                ("Content-Disposition", format!("attachment; filename=\"{}\"", filename.replace('"', "%22"))),
                ("ug-param", ug_param),
            ];
            match self.api::<Value>("POST", "/ugreen/v1/filemgr/fileUploadV2", None, true, Some(chunk), &headers) {
                Ok(_) => {
                    UPLOADED_BYTES.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    offset = end;
                    attempt = 0;
                    if offset >= bytes.len() {
                        break;
                    }
                }
                Err(e) => {
                    attempt = attempt.saturating_add(1);
                    if attempt > 8 {
                        return Err(Error::Other(format!("upload data at {offset} after {attempt} tries: {e}")));
                    }
                    std::thread::sleep(std::time::Duration::from_millis((250u64 << attempt.min(5)).min(8000)));
                    if let Some(done) = self.uploaded_bytes(dir, &uuid, bytes.len())
                        && done > offset as u64
                        && done <= bytes.len() as u64
                    {
                        offset = done as usize;
                    }
                }
            }
        }
        progress(5);
        Ok(())
    }

    /// How many bytes of a resumable upload the NAS already holds (0 when unknown).
    fn uploaded_bytes(&self, dir: &str, uuid: &str, size: usize) -> Option<u64> {
        let query = format!("dir={}&uuid={}&size={size}", crypto::query_escape(dir), crypto::query_escape(uuid));
        let info: Value = self.api("GET", "/ugreen/v1/filemgr/getUpdateTmpInfo", Some(&query), true, None, &[]).ok()?;
        info.get("completed_size").or_else(|| info.get("result")).and_then(Value::as_u64)
    }

    /// Permission detection + download token + the file bytes.
    pub fn download(&self, path: &str) -> Result<Vec<u8>, Error> {
        self.download_limited(path, MAX_DOWNLOAD)
    }

    pub fn download_limited(&self, path: &str, max: u64) -> Result<Vec<u8>, Error> {
        let body = serde_json::to_vec(&json!({ "paths": [path], "type": 4, "intranet_share_id": 0 }))?;
        let _ = self.api::<Value>("POST", "/ugreen/v1/filemgr/detectionPermissions", None, true, Some(&body), &json_headers());
        let mut out = Vec::new();
        let mut last = None;
        let mut stalled = 0u32;
        for attempt in 0..8u32 {
            let before = out.len();
            match self.download_step(path, &mut out, max) {
                Ok(true) => return Ok(out),
                Ok(false) => {
                    // The relay closed a large read; the next attempt asks for the remaining
                    // bytes with Range instead of downloading the whole file again.
                    stalled = if out.len() > before { 0 } else { stalled + 1 };
                    if stalled >= 3 {
                        last = Some(Error::Other("download made no progress after retries".into()));
                        break;
                    }
                    std::thread::sleep(Duration::from_millis((400u64 << attempt.min(3)).min(2000)));
                }
                Err(e) => {
                    let retry = matches!(&e, Error::Other(_) | Error::Http(_));
                    last = Some(e);
                    if !retry {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis((750u64 << attempt.min(3)).min(4000)));
                }
            }
        }
        Err(last.unwrap_or_else(|| Error::Other("download failed".into())))
    }

    /// One download request, appending to `out`. Returns true when the body is complete.
    fn download_step(&self, path: &str, out: &mut Vec<u8>, max: u64) -> Result<bool, Error> {
        let mut request = self
            .agent
            .get(self.url("/ugreen/v2/filemgr/getDownloadToken", None)?.display())
            .query("paths", path)
            .query("intranet_share_id", "0")
            .query("coding", "true");
        for (k, v) in self.auth_headers()? {
            request = request.header(k, v);
        }
        let mut response = request.call().map_err(|e| Error::Other(e.to_string()))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(Error::Other(format!("HTTP {status} from the download token")));
        }
        let bytes = response.body_mut().with_config().limit(MAX_JSON).read_to_vec().map_err(|e| Error::Other(e.to_string()))?;
        let envelope: Envelope<DownloadToken> = serde_json::from_slice(&bytes)?;
        let token: DownloadToken = envelope_data(envelope, "download token")?;
        if token.dl_url.is_empty() {
            return Err(Error::Other("the download token response had no dl_url".into()));
        }
        let url = if token.dl_url.starts_with("http://") || token.dl_url.starts_with("https://") {
            Url::parse(&token.dl_url).map_err(Error::Http)?
        } else {
            self.base.join(&token.dl_url).map_err(Error::Http)?
        };
        let url = Self::full_url(&url);
        let mut request = self.agent.get(&url).header("Referer", &url);
        if !out.is_empty() {
            request = request.header("Range", format!("bytes={}-", out.len()));
        }
        for (k, v) in self.auth_headers()? {
            request = request.header(k, v);
        }
        let mut response = request.call().map_err(|e| Error::Other(e.to_string()))?;
        let status = response.status().as_u16();
        if status == 416 && !out.is_empty() {
            return Ok(true);
        }
        if !(200..300).contains(&status) {
            return Err(Error::Other(format!("HTTP {status} from {url}")));
        }
        // A 200 means the server ignored Range: start the object again.
        if status == 200 {
            out.clear();
        }
        let content_length = response.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
        let start = out.len() as u64;
        let expected = content_length.map(|len| start.saturating_add(len));
        let mut reader = response.body_mut().as_reader();
        let mut buffer = [0u8; 64 * 1024];
        let mut interrupted = false;
        loop {
            // Every declared byte is here: stop without waiting for EOF. The UGREENlink relay
            // commonly sends the whole body and then closes the TLS connection without a
            // close_notify; that is not truncation, and treating it as one made a large photo
            // download restart from zero on every attempt.
            if expected.is_some_and(|len| out.len() as u64 >= len) {
                break;
            }
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    let next = out.len().checked_add(n).ok_or_else(|| Error::Other("download size overflow".into()))?;
                    if next as u64 > max {
                        return Err(Error::Other(format!("response exceeds {max} bytes")));
                    }
                    out.extend_from_slice(buffer.get(..n).unwrap_or_default());
                }
                Err(e) => {
                    interrupted = true;
                    if std::env::var_os("LIGHTCRAFT_UGREEN_DEBUG").is_some() {
                        eprintln!("download interrupted at {} bytes: {e}", out.len());
                    }
                    break;
                }
            }
        }
        // With a declared length, all bytes received means complete even if the close was unclean.
        let complete = expected.map_or(!interrupted, |len| out.len() as u64 >= len);
        Ok(complete)
    }

    /// Soft-delete (UGOS recycle bin).
    pub fn trash(&self, path: &str) -> Result<(), Error> {
        let body = serde_json::to_vec(&json!({ "paths": [path], "forever": false }))?;
        self.api::<Value>("POST", "/ugreen/v2/filemgr/delPaths", None, true, Some(&body), &json_headers())?;
        Ok(())
    }

    /// Hard-delete, bypassing the recycle bin. Only an explicit "clear the destination" action
    /// uses this; normal syncs move interrupted objects to the recycle bin with [`Client::trash`].
    pub fn delete_forever(&self, path: &str) -> Result<(), Error> {
        let body = serde_json::to_vec(&json!({ "paths": [path], "forever": true }))?;
        self.api::<Value>("POST", "/ugreen/v2/filemgr/delPaths", None, true, Some(&body), &json_headers())?;
        Ok(())
    }

    fn auth_headers(&self) -> Result<Vec<(&'static str, String)>, Error> {
        let session = self.session.as_ref().ok_or_else(|| Error::Other("not logged in".into()))?;
        let token = crypto::encrypt_base64(&session.token, &session.public_key)?;
        Ok(vec![("x-ugreen-security-key", session.token_id.clone()), ("x-ugreen-token", token)])
    }

    fn url(&self, path: &str, query: Option<&str>) -> Result<Url, Error> {
        let base = self.base.path.trim_end_matches('/');
        let full = match query {
            Some(q) => format!("{base}{path}?{q}"),
            None => format!("{base}{path}"),
        };
        Ok(Url { tls: self.base.tls, host: self.base.host.clone(), port: self.base.port, path: full })
    }

    /// The full URL including the query (`Url::display()` deliberately drops it for Referer use).
    fn full_url(url: &Url) -> String {
        let scheme = if url.tls { "https" } else { "http" };
        let host = if url.host.contains(':') { format!("[{}]", url.host) } else { url.host.clone() };
        let port = if (url.tls && url.port == 443) || (!url.tls && url.port == 80) { String::new() } else { format!(":{}", url.port) };
        format!("{scheme}://{host}{port}{}", url.path)
    }

    fn call(&self, method: &str, path: &str, query: Option<&str>, auth: bool, body: Option<&[u8]>, extra: &[(&str, String)]) -> Result<Reply, Error> {
        let url = self.url(path, query)?;
        let mut headers = if auth { self.auth_headers()? } else { Vec::new() };
        headers.extend(extra.iter().map(|(k, v)| (*k, v.clone())));
        let mut response = if method == "GET" {
            let mut request = self.agent.get(Self::full_url(&url));
            for (k, v) in headers {
                request = request.header(k, v);
            }
            request.call().map_err(|e| Error::Other(e.to_string()))?
        } else {
            let body = body.ok_or_else(|| Error::Other(format!("{method} needs a body")))?;
            let mut request = self.agent.post(Self::full_url(&url));
            for (k, v) in headers {
                request = request.header(k, v);
            }
            request.send(body).map_err(|e| Error::Other(e.to_string()))?
        };
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(Error::Other(format!("HTTP {status} from {}", Self::full_url(&url))));
        }
        let rsa_token = response.headers().get("x-rsa-token").and_then(|v| v.to_str().ok()).map(str::to_string);
        let body = response.body_mut().with_config().limit(MAX_JSON).read_to_vec().map_err(|e| Error::Other(e.to_string()))?;
        Ok(Reply { rsa_token, body })
    }

    fn api<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        path: &str,
        query: Option<&str>,
        auth: bool,
        body: Option<&[u8]>,
        extra: &[(&str, String)],
    ) -> Result<T, Error> {
        let reply = self.call(method, path, query, auth, body, extra)?;
        let envelope: Envelope<T> = serde_json::from_slice(&reply.body)?;
        envelope_data(envelope, path)
    }

    fn api_value(
        &self,
        method: &str,
        path: &str,
        query: Option<&str>,
        auth: bool,
        body: Option<&[u8]>,
        extra: &[(&str, String)],
    ) -> Result<Value, Error> {
        self.api(method, path, query, auth, body, extra)
    }
}

fn envelope_data<T>(envelope: Envelope<T>, context: &str) -> Result<T, Error> {
    if envelope.code != 200 {
        return Err(Error::Api { code: envelope.code, msg: envelope.msg.unwrap_or_else(|| context.into()) });
    }
    envelope.data.ok_or_else(|| Error::Other(format!("{context} returned no data")))
}

fn json_headers() -> Vec<(&'static str, String)> {
    vec![("Content-Type", "application/json".into())]
}

fn split_path(path: &str) -> Result<(&str, &str), Error> {
    if path.ends_with('/') {
        return Err(Error::Other(format!("remote path must include a file name: {path}")));
    }
    let normalized = path.trim_end_matches('/');
    let separator = normalized.rfind('/');
    let filename = separator.map_or(normalized, |i| normalized.get(i + 1..).unwrap_or_default());
    let dir = match separator {
        None | Some(0) => "/",
        Some(i) => normalized.get(..i).unwrap_or("/"),
    };
    if filename.is_empty() {
        return Err(Error::Other(format!("remote path must include a file name: {path}")));
    }
    Ok((dir, filename))
}

fn multipart_body(boundary: &str, fields: &[(&str, &str)], filename: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in fields {
        out.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    let safe_name = filename.replace('"', "%22");
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use rand_core::OsRng;
    use rsa::pkcs8::EncodePublicKey;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    /// A tiny local UGOS stand-in: the RSA query, login, session check and one directory listing.
    ///
    /// It accepts until the test sets `done`, not a fixed number of connections: the client may
    /// open an extra connection (a retry, a reconnect), and a fixed count then resets the next
    /// request and fails the test spuriously.
    fn serve(key: &str) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let key = key.to_string();
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                let (mut socket, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("mock accept: {e}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let n = socket.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = find(&request, b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]).to_string();
                        let length =
                            head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                        while request.len() < end + 4 + length {
                            let n = socket.read(&mut buf).unwrap();
                            if n == 0 {
                                break;
                            }
                            request.extend_from_slice(&buf[..n]);
                        }
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&request).to_string();
                let line = head.lines().next().unwrap_or_default().to_string();
                let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
                seen.push(line);
                let (ct, body, extra) = match path.as_str() {
                    "/ugreen/v1/verify/check" => ("application/json", r#"{"code":200,"data":{}}"#.to_string(), format!("x-rsa-token: {key}\r\n")),
                    "/ugreen/v1/verify/login" => (
                        "application/json",
                        format!(r#"{{"code":200,"data":{{"token_id":"tid","token":"tok","uid":7,"public_key":"{key}"}}}}"#),
                        String::new(),
                    ),
                    "/ugreen/v1/verify/is_login" => ("application/json", r#"{"code":200,"data":{}}"#.to_string(), String::new()),
                    "/ugreen/v2/filemgr/getDirFileListV2" => (
                        "application/json",
                        r#"{"code":200,"data":{"right_files":{"files":[{"name":"Keep","path":"/Keep","size":12,"mtime":1.5,"file_type":1}]}}}"#
                            .to_string(),
                        String::new(),
                    ),
                    other => ("application/json", format!(r#"{{"code":404,"msg":"no mock for {other}"}}"#), String::new()),
                };
                let response =
                    format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = socket.write_all(response.as_bytes());
                let _ = socket.flush();
            }
            seen
        });
        (format!("http://127.0.0.1:{}", address.port()), done, handle)
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    #[test]
    fn login_session_check_and_listing_use_the_documented_flow() {
        let mut rng = OsRng;
        let private = rsa::RsaPrivateKey::new(&mut rng, 1024).unwrap();
        let public = rsa::RsaPublicKey::from(&private);
        let pem = public.to_public_key_pem(rsa::pkcs8::LineEnding::LF).unwrap();
        let key = STANDARD.encode(pem.as_bytes());
        let (url, done, server) = serve(&key);
        let mut client = Client::new(&url).unwrap();
        match client.login("probe", "secret", true).unwrap() {
            Login::Success(session) => {
                assert_eq!((session.uid, session.token_id.as_str(), session.keepalive), (7, "tid", true));
            }
            Login::CodeRequired { .. } => panic!("the mock returned a session"),
        }
        assert!(client.check_login().unwrap());
        let entries = client.list_dir("/", 3).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!((entries[0].name.as_str(), entries[0].is_dir), ("Keep", true));
        done.store(true, Ordering::SeqCst);
        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 4);
        assert!(seen[0].starts_with("POST /ugreen/v1/verify/check "));
        assert!(seen[1].starts_with("POST /ugreen/v1/verify/login "));
        assert!(seen[2].starts_with("GET /ugreen/v1/verify/is_login "));
        assert!(seen[3].starts_with("POST /ugreen/v2/filemgr/getDirFileListV2 "));
    }

    #[test]
    fn a_closed_download_is_retried() {
        let mut rng = OsRng;
        let private = rsa::RsaPrivateKey::new(&mut rng, 1024).unwrap();
        let public = rsa::RsaPublicKey::from(&private);
        let pem = public.to_public_key_pem(rsa::pkcs8::LineEnding::LF).unwrap();
        let key = STANDARD.encode(pem.as_bytes());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let payload = b"hello retry";
            let mut file_attempts = 0;
            for _ in 0..5 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while find(&head, b"\r\n").is_none() {
                    let n = socket.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    head.extend_from_slice(&buf[..n]);
                }
                let line = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string();
                let (content_type, body, partial) = if line.contains("getDownloadToken") {
                    ("application/json", r#"{"code":200,"data":{"dl_url":"/file"}}"#.to_string(), false)
                } else if line.starts_with("GET /file") {
                    file_attempts += 1;
                    ("application/octet-stream", String::from_utf8_lossy(payload).into_owned(), file_attempts == 1)
                } else {
                    ("application/json", r#"{"code":200,"data":{}}"#.to_string(), false)
                };
                let response =
                    format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(response.as_bytes());
                let _ = socket.write_all(if partial { &body.as_bytes()[..body.len() / 2] } else { body.as_bytes() });
                let _ = socket.flush();
            }
            file_attempts
        });
        let session = Session { token: "t".into(), token_id: "tid".into(), uid: 1, public_key: key, keepalive: true };
        let mut client = Client::new(&format!("http://127.0.0.1:{}", address.port())).unwrap();
        client.restore(session);
        assert_eq!(client.download("/Photos/a.jpg").unwrap(), b"hello retry");
        assert_eq!(server.join().unwrap(), 2);
    }

    #[test]
    fn a_complete_body_is_accepted_without_waiting_for_eof() {
        // The relay sends the whole body and may keep the connection open (or close it without a
        // TLS close_notify). With Content-Length satisfied the download is complete: the client
        // must not wait for EOF and retry.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while find(&head, b"\r\n").is_none() {
                    let n = socket.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    head.extend_from_slice(&buf[..n]);
                }
                let line = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string();
                if line.contains("getDownloadToken") {
                    let body = r#"{"code":200,"data":{"dl_url":"/file"}}"#;
                    let _ = socket.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                } else if line.starts_with("GET /file") {
                    let body = b"complete body";
                    let _ = socket.write_all(
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes(),
                    );
                    let _ = socket.write_all(body);
                    let _ = socket.flush();
                    // No EOF for a while: the client must stop at Content-Length.
                    std::thread::sleep(Duration::from_secs(3));
                } else {
                    let body = r#"{"code":200,"data":{}}"#;
                    let _ = socket.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                }
                let _ = socket.flush();
            }
        });
        let mut rng = OsRng;
        let private = rsa::RsaPrivateKey::new(&mut rng, 1024).unwrap();
        let public = rsa::RsaPublicKey::from(&private);
        let pem = public.to_public_key_pem(rsa::pkcs8::LineEnding::LF).unwrap();
        let key = STANDARD.encode(pem.as_bytes());
        let session = Session { token: "t".into(), token_id: "tid".into(), uid: 1, public_key: key, keepalive: true };
        let mut client = Client::new(&format!("http://127.0.0.1:{}", address.port())).unwrap();
        client.restore(session);
        let started = std::time::Instant::now();
        assert_eq!(client.download("/Photos/a.jpg").unwrap(), b"complete body");
        assert!(started.elapsed() < Duration::from_secs(2), "returned without waiting for EOF");
        server.join().unwrap();
    }

    #[test]
    fn splits_remote_paths_without_escaping_the_root() {
        assert_eq!(split_path("/Photos/a.jpg").unwrap(), ("/Photos", "a.jpg"));
        assert_eq!(split_path("a.jpg").unwrap(), ("/", "a.jpg"));
        assert!(split_path("/").is_err());
        assert!(split_path("/Photos/").is_err());
    }

    #[test]
    fn multipart_has_every_field_and_closes() {
        let body = multipart_body("B", &[("uuid", "u"), ("dir", "/Photos")], "a.jpg");
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains("name=\"uuid\"\r\n\r\nu\r\n"));
        assert!(text.contains("name=\"dir\"\r\n\r\n/Photos\r\n"));
        assert!(text.contains("filename=\"a.jpg\""));
        assert!(text.ends_with("--B--\r\n"));
    }

    #[test]
    fn api_endpoints_are_rooted_at_the_base_url() {
        let client = Client::new("https://nas.example:9443").unwrap();
        assert_eq!(client.url("/ugreen/v1/verify/is_login", None).unwrap().path, "/ugreen/v1/verify/is_login");
        assert_eq!(client.url("/x", Some("a=1")).unwrap().path, "/x?a=1");
    }
}
