// SPDX-License-Identifier: FSL-1.1-ALv2
//! An S3-compatible server in the test's own process, over plain http. It checks every signature
//! against what really arrived, keeps objects and open multipart uploads in memory, and fails or
//! hangs where a test asks for it. Also used by `crates/api/tests/offsite.rs`.
#![allow(dead_code)]

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const ACCESS_KEY: &str = "test-access";
pub const BUCKET: &str = "copies";
const MIN_PART: usize = 5 << 20;

pub fn secret_key() -> String {
    "not-a-secret".repeat(2)
}

#[derive(Default)]
pub struct State {
    /// By path, `/bucket/name`.
    pub objects: BTreeMap<String, Vec<u8>>,
    /// Open uploads: path and parts.
    pub uploads: HashMap<String, (String, BTreeMap<u32, Vec<u8>>)>,
    /// `METHOD path?query` of everything that came.
    pub seen: Vec<String>,
    /// Requests that start with the text (and hold what follows a `*` in it) are answered with status and code, this many times.
    pub fail: Vec<(String, u16, &'static str, usize)>,
    /// Requests that hold the text never get an answer.
    pub hang: Option<String>,
    started: usize,
}

#[derive(Clone)]
pub struct FakeS3 {
    pub endpoint: String,
    pub state: Arc<Mutex<State>>,
}

impl FakeS3 {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let server = Self { endpoint, state: state.clone() };
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = state.clone();
                tokio::spawn(async move { drop(serve(stream, &state).await) });
            }
        });
        server
    }

    pub fn fail(&self, what: &str, status: u16, code: &'static str, times: usize) {
        self.state.lock().unwrap().fail.push((what.into(), status, code, times));
    }

    pub fn names(&self) -> Vec<String> {
        self.state.lock().unwrap().objects.keys().cloned().collect()
    }

    pub fn object(&self, name: &str) -> Vec<u8> {
        self.state.lock().unwrap().objects[&format!("/{BUCKET}/{name}")].clone()
    }

    pub fn open_uploads(&self) -> usize {
        self.state.lock().unwrap().uploads.len()
    }
}

struct Asked {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read(stream: &mut TcpStream) -> Option<Asked> {
    let mut raw = Vec::new();
    let end = loop {
        if let Some(at) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break at;
        }
        if stream.read_buf(&mut raw).await.ok()? == 0 {
            return None;
        }
    };
    let head = String::from_utf8(raw[..end].to_vec()).ok()?;
    let mut body = raw.split_off(end + 4);
    let mut lines = head.lines();
    let mut first = lines.next()?.split(' ');
    let (method, target) = (first.next()?.to_owned(), first.next()?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (path, query) = (path.to_owned(), query.to_owned());
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length = headers.get("content-length").map_or(0, |n| n.parse().unwrap());
    while body.len() < length {
        if stream.read_buf(&mut body).await.ok()? == 0 {
            return None;
        }
    }
    Some(Asked { method, path, query, headers, body })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The error code of a request that is not signed with the test's keys.
fn check(asked: &Asked) -> Result<(), &'static str> {
    let sign = |key: &[u8], text: &str| {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        mac.update(text.as_bytes());
        mac.finalize().into_bytes().to_vec()
    };
    let header = |name: &str| asked.headers.get(name).map_or("", String::as_str);
    let fields: HashMap<&str, &str> = header("authorization")
        .strip_prefix("AWS4-HMAC-SHA256 ")
        .unwrap()
        .split(',')
        .map(|field| field.trim().split_once('=').unwrap())
        .collect();
    let (key, scope) = fields["Credential"].split_once('/').unwrap();
    if key != ACCESS_KEY {
        return Err("InvalidAccessKeyId");
    }
    let payload = hex(&Sha256::digest(&asked.body));
    assert_eq!(header("x-amz-content-sha256"), payload);
    let names = fields["SignedHeaders"];
    let signed: String =
        names.split(';').map(|name| format!("{name}:{}\n", header(name))).collect();
    let mut query: Vec<&str> = asked.query.split('&').collect();
    query.sort_unstable();
    let canonical = format!(
        "{}\n{}\n{}\n{signed}\n{names}\n{payload}",
        asked.method,
        asked.path,
        query.join("&")
    );
    let text = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
        header("x-amz-date"),
        hex(&Sha256::digest(canonical))
    );
    let key = scope
        .split('/')
        .fold(format!("AWS4{}", secret_key()).into_bytes(), |key, part| sign(&key, part));
    if hex(&sign(&key, &text)) != fields["Signature"] {
        return Err("SignatureDoesNotMatch");
    }
    Ok(())
}

type Answer = (u16, Option<String>, Vec<u8>);

fn refusal(status: u16, code: &str) -> Answer {
    let xml = format!("<?xml version=\"1.0\"?>\n<Error><Code>{code}</Code></Error>");
    (status, None, xml.into_bytes())
}

/// `None`: no answer, ever.
fn answer(asked: &Asked, state: &mut State) -> Option<Answer> {
    let line = format!("{} {}?{}", asked.method, asked.path, asked.query);
    state.seen.push(line.clone());
    if state.hang.as_ref().is_some_and(|text| line.contains(text)) {
        return None;
    }
    if let Some(found) = state.fail.iter_mut().find(|f| {
        let (start, rest) = f.0.split_once('*').unwrap_or((&f.0, ""));
        f.3 > 0 && line.starts_with(start) && line.contains(rest)
    }) {
        found.3 -= 1;
        return Some(refusal(found.1, found.2));
    }
    if let Err(code) = check(asked) {
        return Some(refusal(403, code));
    }
    if !asked.path.starts_with(&format!("/{BUCKET}/")) {
        return Some(refusal(404, "NoSuchBucket"));
    }
    let query: HashMap<&str, &str> =
        asked.query.split('&').filter_map(|pair| pair.split_once('=')).collect();
    let path = asked.path.clone();
    let upload = query.get("uploadId").map(|id| (*id).to_owned());
    Some(match (asked.method.as_str(), upload) {
        ("POST", None) if query.contains_key("uploads") => {
            state.started += 1;
            let id = format!("upload-{}", state.started);
            state.uploads.insert(id.clone(), (path, BTreeMap::new()));
            let xml = format!(
                "<InitiateMultipartUploadResult><UploadId>{id}</UploadId>\
                 </InitiateMultipartUploadResult>"
            );
            (200, None, xml.into_bytes())
        }
        (_, Some(id)) if state.uploads.get(&id).is_none_or(|(of, _)| *of != path) => {
            refusal(404, "NoSuchUpload")
        }
        ("PUT", Some(id)) => {
            let etag = format!("\"{}\"", &hex(&Sha256::digest(&asked.body))[..32]);
            let number = query["partNumber"].parse().unwrap();
            state.uploads.get_mut(&id).unwrap().1.insert(number, asked.body.clone());
            (200, Some(etag), Vec::new())
        }
        ("POST", Some(id)) => {
            let (_, parts) = state.uploads.remove(&id).unwrap();
            let xml = String::from_utf8(asked.body.clone()).unwrap();
            let expected: String = parts
                .iter()
                .map(|(number, body)| {
                    let etag = &hex(&Sha256::digest(body))[..32];
                    format!("<Part><PartNumber>{number}</PartNumber><ETag>\"{etag}\"</ETag></Part>")
                })
                .collect();
            assert!(xml.contains(&expected), "{xml}");
            let last = parts.len();
            assert!(parts.values().take(last - 1).all(|part| part.len() >= MIN_PART));
            state.objects.insert(path, parts.into_values().flatten().collect());
            // Whitespace may come first: the real one keeps the connection open with it.
            let xml = "  <CompleteMultipartUploadResult></CompleteMultipartUploadResult>";
            (200, None, xml.as_bytes().to_vec())
        }
        ("DELETE", Some(id)) => {
            state.uploads.remove(&id);
            (204, None, Vec::new())
        }
        ("PUT", None) => {
            state.objects.insert(path, asked.body.clone());
            (200, None, Vec::new())
        }
        ("GET", None) => match state.objects.get(&path) {
            Some(body) => (200, None, body.clone()),
            None => refusal(404, "NoSuchKey"),
        },
        ("DELETE", None) => {
            state.objects.remove(&path);
            (204, None, Vec::new())
        }
        _ => refusal(405, "MethodNotAllowed"),
    })
}

async fn serve(mut stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    while let Some(asked) = read(&mut stream).await {
        let answered = answer(&asked, &mut state.lock().unwrap());
        let Some((status, etag, body)) = answered else {
            std::future::pending::<()>().await;
            return Ok(());
        };
        let etag = etag.map(|etag| format!("etag: {etag}\r\n")).unwrap_or_default();
        let length = if status == 204 {
            String::new()
        } else {
            format!("content-length: {}\r\n", body.len())
        };
        let head = format!("HTTP/1.1 {status} X\r\n{etag}{length}\r\n");
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&body).await?;
    }
    Ok(())
}
