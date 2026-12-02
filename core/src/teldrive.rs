//! The small part of teldrive's HTTP API that Kosha uses (teldrive v2, pinned on the server).
//!
//! Kosha only ever creates folders, adds new files under unique names, reads byte ranges and
//! moves files to the trash. It never renames, moves or overwrites anything, never asks
//! teldrive to resolve a name clash by replacing, and keeps teldrive's own encryption off
//! (packs are already encrypted on the device).
//!
//! Every call is retried with backoff on network errors, 408, 429 and 5xx, honouring
//! `Retry-After`. Uploads are resumable: the session id is handed back to the caller to keep,
//! and parts already stored are skipped (each part carries its BLAKE3, which teldrive checks).

use std::time::Duration;

use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;

use crate::{Error, Result};

const TRIES: u32 = 8;
/// Parts of 16 MiB: a resumed upload repeats at most this much.
const PART: u64 = 16 << 20;
const PAGE: u32 = 500;

pub struct Teldrive {
    base: String,
    key: String,
    http: Client,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub status: String,
}

#[derive(Deserialize)]
struct Page {
    items: Vec<Entry>,
    #[serde(rename = "nextCursor")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Session {
    id: String,
    state: String,
    #[serde(rename = "partSize")]
    part_size: u64,
    #[serde(rename = "fileId")]
    file_id: Option<String>,
}

#[derive(Deserialize)]
struct Part {
    #[serde(rename = "partNo")]
    part_no: u64,
    state: String,
    checksum: Option<String>,
}

#[derive(Deserialize)]
struct Parts {
    items: Vec<Part>,
}

#[derive(Deserialize)]
struct Envelope {
    error: Detail,
}

#[derive(Deserialize)]
struct Detail {
    code: String,
    message: String,
}

fn idempotency_key() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the system random source works");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = crate::hex(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// teldrive's checksum: BLAKE3 over the BLAKE3 digests of each 16 MiB block, in order.
pub fn tree_hash(data: &[u8]) -> String {
    let mut h = blake3::Hasher::new();
    for block in data.chunks(16 << 20) {
        h.update(blake3::hash(block).as_bytes());
    }
    h.finalize().to_hex().to_string()
}

fn retryable(s: StatusCode) -> bool {
    s == StatusCode::REQUEST_TIMEOUT || s == StatusCode::TOO_MANY_REQUESTS || s.is_server_error()
}

fn retry_after(r: &Response) -> Option<Duration> {
    let secs: u64 = r
        .headers()
        .get("retry-after")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs.min(300)))
}

fn remote_error(what: &str, r: Response) -> Error {
    let status = r.status().as_u16();
    let (code, message) = match r.json::<Envelope>() {
        Ok(e) => (e.error.code, e.error.message),
        Err(_) => (String::new(), String::new()),
    };
    Error::Remote {
        what: what.to_string(),
        status,
        code,
        message,
    }
}

impl Teldrive {
    pub fn new(base: &str, api_key: &str) -> Result<Teldrive> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(900))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::Network(format!("could not start the network client ({e})")))?;
        Ok(Teldrive {
            base: base.trim().trim_end_matches('/').to_string(),
            key: api_key.trim().to_string(),
            http,
        })
    }

    fn req(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .header("X-Api-Key", &self.key)
    }

    /// Send, retrying what is worth retrying. Any other failure comes back as [`Error::Remote`].
    fn call(&self, what: &str, make: impl Fn() -> RequestBuilder) -> Result<Response> {
        let mut delay = Duration::from_secs(1);
        for attempt in 1..=TRIES {
            let last = attempt == TRIES;
            match make().send() {
                Ok(r) if r.status().is_success() => return Ok(r),
                Ok(r) if retryable(r.status()) && !last => {
                    std::thread::sleep(retry_after(&r).unwrap_or(delay));
                }
                Ok(r) => return Err(remote_error(what, r)),
                Err(e)
                    if !last
                        && (e.is_timeout() || e.is_connect() || e.is_request() || e.is_body()) =>
                {
                    std::thread::sleep(delay);
                }
                Err(e) => return Err(Error::Network(format!("{what}: {e}"))),
            }
            delay = (delay * 2).min(Duration::from_secs(60));
        }
        unreachable!("the last attempt always returns")
    }

    fn json<T: for<'de> Deserialize<'de>>(what: &str, r: Response) -> Result<T> {
        r.json()
            .map_err(|e| Error::Network(format!("{what}: unexpected reply ({e})")))
    }

    /// Checks the address and key.
    pub fn check(&self) -> Result<()> {
        self.call("check the connection", || {
            self.req(Method::GET, "/v1/files").query(&[("limit", "1")])
        })?;
        Ok(())
    }

    /// The active entries in folder `parent` (`None` = the drive's root), all pages.
    pub fn list(&self, parent: Option<&str>, search: Option<&str>) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page: Page = {
                let r = self.call("list a folder", || {
                    let mut q: Vec<(&str, String)> = vec![("limit", PAGE.to_string())];
                    match parent {
                        Some(p) => q.push(("parentId", p.to_string())),
                        None => q.push(("path", "/".to_string())),
                    }
                    if let Some(s) = search {
                        q.push(("search", s.to_string()));
                    }
                    if let Some(c) = &cursor {
                        q.push(("cursor", c.clone()));
                    }
                    self.req(Method::GET, "/v1/files").query(&q)
                })?;
                Self::json("list a folder", r)?
            };
            out.extend(
                page.items
                    .into_iter()
                    .filter(|e| e.status.is_empty() || e.status == "active"),
            );
            match page.next {
                Some(c) if !c.is_empty() => cursor = Some(c),
                _ => return Ok(out),
            }
        }
    }

    pub fn find(&self, parent: Option<&str>, name: &str) -> Result<Option<Entry>> {
        Ok(self
            .list(parent, Some(name))?
            .into_iter()
            .find(|e| e.name == name))
    }

    /// The id of folder `path` (like `/kosha/packs`), making any missing part of it.
    pub fn folder(&self, path: &str) -> Result<String> {
        let mut parent: Option<String> = None;
        for name in path.split('/').filter(|s| !s.is_empty()) {
            let found = self.find(parent.as_deref(), name)?;
            let id = match found {
                Some(e) if e.kind == "folder" => e.id,
                Some(_) => {
                    return Err(Error::Message(format!(
                        "'{name}' on the storage server is a file, not a folder"
                    )));
                }
                None => {
                    let key = idempotency_key();
                    let body = match &parent {
                        Some(p) => json!({"name": name, "parentId": p}),
                        None => json!({"name": name}),
                    };
                    match self.call("make a folder", || {
                        self.req(Method::POST, "/v1/folders")
                            .header("Idempotency-Key", &key)
                            .json(&body)
                    }) {
                        Ok(r) => Self::json::<Entry>("make a folder", r)?.id,
                        // Made meanwhile by another device: use that one.
                        Err(e) if e.status() == Some(409) => {
                            self.find(parent.as_deref(), name)?
                                .ok_or_else(|| {
                                    Error::Message(format!(
                                        "folder '{name}' clashed but cannot be found"
                                    ))
                                })?
                                .id
                        }
                        Err(e) => return Err(e),
                    }
                }
            };
            parent = Some(id);
        }
        parent.ok_or_else(|| Error::Message("empty folder path".into()))
    }

    /// Upload `data` as a new file `name` in folder `parent` and return its id.
    ///
    /// `session` is an upload session saved from an earlier, interrupted try; `keep` is called
    /// with a new session's id before any part is sent, so the caller can save it.
    pub fn upload(
        &self,
        parent: &str,
        name: &str,
        data: &[u8],
        session: Option<&str>,
        keep: &mut dyn FnMut(&str) -> Result<()>,
        on_part: &mut dyn FnMut(u64, u64) -> Result<()>,
    ) -> Result<String> {
        let mut current: Option<Session> = None;
        if let Some(id) = session {
            match self.call("look up an upload", || {
                self.req(Method::GET, &format!("/v1/uploads/{id}"))
            }) {
                Ok(r) => {
                    let s: Session = Self::json("look up an upload", r)?;
                    if s.state == "completed"
                        && let Some(f) = s.file_id
                    {
                        return Ok(f);
                    }
                    if s.state == "open" {
                        current = Some(s);
                    }
                }
                Err(e) if matches!(e.status(), Some(404 | 410)) => {}
                Err(e) => return Err(e),
            }
        }
        let s = match current {
            Some(s) => s,
            None => {
                let key = idempotency_key();
                let body = json!({
                    "parentId": parent,
                    "name": name,
                    "size": data.len(),
                    "mimeType": "application/octet-stream",
                    "modTime": "2000-01-01T00:00:00Z",
                    "encryption": false,
                    "conflictPolicy": "fail",
                    "preferredPartSize": PART,
                });
                let r = self.call("start an upload", || {
                    self.req(Method::POST, "/v1/uploads")
                        .header("Idempotency-Key", &key)
                        .json(&body)
                })?;
                let s: Session = Self::json("start an upload", r)?;
                keep(&s.id)?;
                s
            }
        };
        if s.part_size == 0 {
            return Err(Error::Message(
                "the storage server gave a part size of 0".into(),
            ));
        }
        let parts: Vec<&[u8]> = if data.is_empty() {
            vec![&[][..]]
        } else {
            data.chunks(s.part_size as usize).collect()
        };
        let stored: Parts = {
            let r = self.call("list uploaded parts", || {
                self.req(Method::GET, &format!("/v1/uploads/{}/parts", s.id))
            })?;
            Self::json("list uploaded parts", r)?
        };
        let total = parts.len() as u64;
        for (i, bytes) in parts.iter().enumerate() {
            let no = i as u64 + 1;
            let sum = tree_hash(bytes);
            let done = stored.items.iter().any(|p| {
                p.part_no == no && p.state == "stored" && p.checksum.as_deref() == Some(&sum)
            });
            if !done {
                self.call("upload a part", || {
                    self.req(Method::PUT, &format!("/v1/uploads/{}/parts/{no}", s.id))
                        .header("Content-Type", "application/octet-stream")
                        .header("X-Part-Checksum", &sum)
                        .body(bytes.to_vec())
                })?;
            }
            on_part(no, total)?;
        }
        let key = idempotency_key();
        match self.call("finish an upload", || {
            self.req(Method::POST, &format!("/v1/uploads/{}/complete", s.id))
                .header("Idempotency-Key", &key)
        }) {
            Ok(r) => Ok(Self::json::<Entry>("finish an upload", r)?.id),
            // Finished before (the reply was lost): the name is taken by our own file.
            Err(e) if e.status() == Some(409) => match self.find(Some(parent), name)? {
                Some(f) if f.size == data.len() as u64 => Ok(f.id),
                _ => Err(e),
            },
            Err(e) => Err(e),
        }
    }

    /// `len` bytes of file `id` from `offset`.
    pub fn read_range(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let range = format!("bytes={}-{}", offset, offset + len - 1);
        self.read(id, Some(&range), len)
    }

    pub fn read_all(&self, id: &str, len: u64) -> Result<Vec<u8>> {
        self.read(id, None, len)
    }

    fn read(&self, id: &str, range: Option<&str>, len: u64) -> Result<Vec<u8>> {
        let mut last = None;
        for _ in 0..3 {
            let r = self.call("download", || {
                let b = self.req(Method::GET, &format!("/v1/files/{id}/content"));
                match range {
                    Some(v) => b.header("Range", v),
                    None => b,
                }
            })?;
            match r.bytes() {
                Ok(b) if b.len() as u64 == len => return Ok(b.to_vec()),
                Ok(b) => last = Some(format!("got {} bytes, wanted {len}", b.len())),
                Err(e) => last = Some(e.to_string()),
            }
        }
        Err(Error::Network(format!(
            "download of {id}: {}",
            last.unwrap_or_default()
        )))
    }

    /// Move a file to teldrive's trash.
    pub fn trash(&self, id: &str) -> Result<()> {
        match self.call("move to trash", || {
            self.req(Method::DELETE, &format!("/v1/files/{id}"))
        }) {
            Ok(_) => Ok(()),
            Err(e) if e.status() == Some(404) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Connecting a storage server by signing in to its Telegram account with a QR code, the way
/// teldrive's own web page does, then making an API key for this account. The QR code is
/// scanned in the Telegram app (Settings, Devices, Link Desktop Device).
pub struct TelegramLogin {
    td: Teldrive,
}

/// Where a QR sign-in has got to.
#[derive(Debug, PartialEq)]
pub enum Login {
    /// Not scanned yet. Show this link as a QR code; it changes now and then.
    Scan { flow: String, qr: String },
    /// Scanned; the account has a cloud password (two-step verification).
    Password { flow: String },
    /// Signed in; `token` makes the API key.
    Done { token: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginReply {
    flow_id: Option<String>,
    qr_url: Option<String>,
    state: Option<String>,
    access_token: Option<String>,
}

#[derive(Deserialize)]
struct KeyCreated {
    secret: String,
}

impl TelegramLogin {
    pub fn new(base: &str) -> Result<TelegramLogin> {
        Ok(TelegramLogin {
            td: Teldrive::new(base, "")?,
        })
    }

    fn post(
        &self,
        what: &str,
        path: &str,
        body: serde_json::Value,
        token: Option<&str>,
    ) -> Result<Response> {
        let key = idempotency_key();
        self.td.call(what, || {
            let b = self
                .td
                .http
                .post(format!("{}{path}", self.td.base))
                .header("Idempotency-Key", &key)
                .json(&body);
            match token {
                Some(t) => b.bearer_auth(t),
                None => b,
            }
        })
    }

    fn reply(&self, flow: &str, r: LoginReply) -> Result<Login> {
        if let Some(token) = r.access_token {
            return Ok(Login::Done { token });
        }
        let flow = r.flow_id.unwrap_or_else(|| flow.to_string());
        if r.state.as_deref() == Some("password_required") {
            return Ok(Login::Password { flow });
        }
        match r.qr_url {
            Some(qr) => Ok(Login::Scan { flow, qr }),
            None => Err(Error::Message(
                "the storage server's sign-in gave no QR code".into(),
            )),
        }
    }

    /// Start a sign-in: the first QR code.
    pub fn start(&self) -> Result<Login> {
        let r = self.post(
            "start Telegram sign-in",
            "/v1/auth/telegram/qr/start",
            json!({}),
            None,
        )?;
        let r: LoginReply = Teldrive::json("start Telegram sign-in", r)?;
        self.reply("", r)
    }

    /// Ask whether the code was scanned. Call every couple of seconds while showing it. An
    /// expired sign-in comes back as an error with status 410: start again.
    pub fn poll(&self, flow: &str) -> Result<Login> {
        let r = self.post(
            "check Telegram sign-in",
            "/v1/auth/telegram/qr/poll",
            json!({ "flowId": flow }),
            None,
        )?;
        let r: LoginReply = Teldrive::json("check Telegram sign-in", r)?;
        self.reply(flow, r)
    }

    /// Give the account's cloud password.
    pub fn password(&self, flow: &str, password: &str) -> Result<Login> {
        let r = self.post(
            "check the Telegram password",
            "/v1/auth/telegram/verify-password",
            json!({ "flowId": flow, "password": password }),
            None,
        )?;
        let r: LoginReply = Teldrive::json("check the Telegram password", r)?;
        self.reply(flow, r)
    }

    /// Make an API key named `name` for the signed-in account. Its secret is shown only once.
    pub fn make_key(&self, token: &str, name: &str) -> Result<String> {
        let r = self.post(
            "make an API key",
            "/v1/api-keys",
            json!({ "name": name }),
            Some(token),
        )?;
        Ok(Teldrive::json::<KeyCreated>("make an API key", r)?.secret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    /// A server that answers each request in turn with the next canned reply, and hands back
    /// what it was sent.
    fn serve(replies: Vec<(u16, &'static str)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let (mut s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut head = String::new();
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let mut b = vec![0; len];
                r.read_exact(&mut b).unwrap();
                seen.push(head + &String::from_utf8(b).unwrap());
                write!(
                    s,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            seen
        });
        (url, h)
    }

    #[test]
    fn qr_sign_in_with_password_then_key() {
        let (url, h) = serve(vec![
            (
                200,
                r#"{"flowId":"f1","qrUrl":"tg://login?token=a","qrExpiresAt":"x"}"#,
            ),
            (
                200,
                r#"{"flowId":"f1","state":"pending","qrUrl":"tg://login?token=b"}"#,
            ),
            (200, r#"{"flowId":"f1","state":"password_required"}"#),
            (200, r#"{"accessToken":"tok","tokenType":"Bearer"}"#),
            (201, r#"{"id":"k","name":"Kosha","secret":"tdk_secret"}"#),
        ]);
        let l = TelegramLogin::new(&url).unwrap();
        assert_eq!(
            l.start().unwrap(),
            Login::Scan {
                flow: "f1".into(),
                qr: "tg://login?token=a".into()
            }
        );
        assert_eq!(
            l.poll("f1").unwrap(),
            Login::Scan {
                flow: "f1".into(),
                qr: "tg://login?token=b".into()
            }
        );
        assert_eq!(l.poll("f1").unwrap(), Login::Password { flow: "f1".into() });
        assert_eq!(
            l.password("f1", "pw").unwrap(),
            Login::Done {
                token: "tok".into()
            }
        );
        assert_eq!(l.make_key("tok", "Kosha").unwrap(), "tdk_secret");
        let seen = h.join().unwrap();
        assert!(
            seen[0].starts_with("POST /v1/auth/telegram/qr/start")
                && seen[0].to_lowercase().contains("idempotency-key")
        );
        assert!(seen[1].contains(r#""flowId":"f1""#));
        assert!(
            seen[3].starts_with("POST /v1/auth/telegram/verify-password")
                && seen[3].contains(r#""password":"pw""#)
        );
        assert!(
            seen[4].starts_with("POST /v1/api-keys")
                && seen[4].to_lowercase().contains("authorization: bearer tok")
        );
    }

    #[test]
    fn expired_sign_in_is_410() {
        let (url, h) = serve(vec![(
            410,
            r#"{"error":{"code":"gone","message":"expired"}}"#,
        )]);
        let e = TelegramLogin::new(&url).unwrap().poll("f1").unwrap_err();
        assert_eq!(e.status(), Some(410));
        h.join().unwrap();
    }
}
