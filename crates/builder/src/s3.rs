// SPDX-License-Identifier: FSL-1.1-ALv2
//! A small client for S3-compatible buckets: what copies of backups need and nothing more. It is in
//! this crate because the address checks of [`crate::guard`] are.
//!
//! Requests are signed with AWS Signature Version 4 in the `Authorization` header, as described in
//! "Signature Calculations for the Authorization Header" of the Amazon S3 API Reference, and use
//! path-style addresses (`https://host/bucket/object`). Every connection resolves the host, refuses
//! loopback, private and reserved addresses and connects to the address it checked. A redirect is an
//! error. The texts of [`Problem`] are shown to the operator, so they are in Turkish and never hold
//! a key.

use crate::guard;
use contract::offsite::{MAX_KEEP_DAYS, Target};
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::{self, SendRequest};
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// A whole request with a small answer. A part of 16 MiB on a slow line, or the server putting a
/// large object together, takes minutes.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
/// Nothing arrived of a download.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Between tries of one request after an error that may pass.
const RETRIES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];
/// Of an answer that is not an object.
const MAX_ANSWER: usize = 1 << 20;

/// What went wrong, in words for the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    Private,
    Unreachable(&'static str),
    WrongKey,
    WrongSecret,
    NoBucket,
    Forbidden,
    Clock,
    Region,
    /// The object, or the open upload, is not there.
    Missing,
    /// The status and the server's own code.
    Answer(u16, String),
    Other(String),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Problem::Private => {
                "Adres bu sunucuya ya da bir iç ağa çıkıyor. İnternetten erişilen bir adres yaz."
            }
            Problem::Unreachable(why) => why,
            Problem::WrongKey => "Erişim anahtarı kimliği yanlış ya da silinmiş.",
            Problem::WrongSecret => "Gizli anahtar yanlış.",
            Problem::NoBucket => "Bu adreste böyle bir kova (bucket) yok. Adını kontrol et.",
            Problem::Forbidden => {
                "Anahtarın bu kovada izni yok. Okuma, yazma ve silme izni olan bir anahtar kullan."
            }
            Problem::Clock => {
                "Sunucunun saati yanlış, depolama hizmeti isteği bu yüzden kabul etmiyor. \
                 Sunucunun saatini düzelt."
            }
            Problem::Region => {
                "Bölge ya da adres bu kovaya uymuyor. Kovanın bulunduğu bölgenin adresini yaz."
            }
            Problem::Missing => "Dosya kovada yok.",
            Problem::Answer(status, code) if code.is_empty() => {
                return write!(f, "Depolama hizmeti {status} hatası verdi.");
            }
            Problem::Answer(status, code) => {
                return write!(f, "Depolama hizmeti isteği kabul etmedi ({status} {code}).");
            }
            Problem::Other(text) => text,
        })
    }
}

impl Problem {
    fn may_pass(&self) -> bool {
        matches!(self, Problem::Unreachable(_) | Problem::Answer(429 | 500.., _))
    }

    fn of(status: u16, body: &[u8]) -> Self {
        let code = tag(&String::from_utf8_lossy(body), "Code").unwrap_or_default();
        match code.as_str() {
            "InvalidAccessKeyId" => Problem::WrongKey,
            "SignatureDoesNotMatch" => Problem::WrongSecret,
            "NoSuchBucket" => Problem::NoBucket,
            "AccessDenied" | "AllAccessDisabled" => Problem::Forbidden,
            "RequestTimeTooSkewed" => Problem::Clock,
            "AuthorizationHeaderMalformed" | "PermanentRedirect" => Problem::Region,
            "NoSuchKey" | "NoSuchUpload" => Problem::Missing,
            _ if (300..400).contains(&status) => Problem::Region,
            _ if status == 403 && code.is_empty() => Problem::Forbidden,
            _ => {
                let plain = code.chars().filter(char::is_ascii_alphanumeric).take(60).collect();
                Problem::Answer(status, plain)
            }
        }
    }
}

/// The text of the first `<name>` element, with the five entities of XML put back.
fn tag(xml: &str, name: &str) -> Option<String> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    let (text, _) = rest.split_once(&format!("</{name}>"))?;
    let entities =
        [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#34;", "\""), ("&apos;", "'")];
    let text = entities.iter().fold(text.to_owned(), |text, (from, to)| text.replace(from, to));
    Some(text.replace("&amp;", "&"))
}

/// Why this target cannot be used, before anything is sent. `allow_private` also accepts `http://`
/// (tests only).
pub fn check(target: &Target, allow_private: bool) -> Result<(), &'static str> {
    let Target { endpoint, region, bucket, prefix, access_key, secret_key, keep_days } = target;
    let rest = endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://").filter(|_| allow_private))
        .ok_or("Adres https:// ile başlamalı.")?;
    if rest.contains(['/', '?', '#', '@']) || guard::host_and_port(endpoint).is_none() {
        return Err("Adres yalnız sunucu adı olmalı, kova adı ve yol yazılmaz. \
                    Örnek: https://s3.eu-central-1.amazonaws.com");
    }
    let plain = |text: &str, more: &str| {
        text.bytes().all(|b| b.is_ascii_alphanumeric() || more.as_bytes().contains(&b))
    };
    if !(1..=64).contains(&region.len()) || !plain(region, "-") {
        return Err("Bölge yalnız harf, rakam ve tire içerir. Bilmiyorsan us-east-1 yaz, \
                    Cloudflare R2 için auto.");
    }
    if !(3..=63).contains(&bucket.len()) || !plain(bucket, ".-_") || bucket.starts_with('.') {
        return Err("Kova adı 3 ile 63 karakter arasında olmalı ve boşluk içermemeli.");
    }
    if prefix.len() > 200
        || !plain(prefix, "/._-")
        || (!prefix.is_empty() && prefix.split('/').any(|part| ["", ".", ".."].contains(&part)))
    {
        return Err("Klasör yalnız harf, rakam, tire, nokta ve / içerebilir.");
    }
    let key =
        |text: &str| (1..=256).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_graphic());
    if !key(access_key) || access_key.contains(['/', ',']) {
        return Err("Erişim anahtarı kimliği boş ya da hatalı.");
    }
    if !key(secret_key) {
        return Err("Gizli anahtar boş ya da hatalı.");
    }
    if !(0..=MAX_KEEP_DAYS).contains(keep_days) {
        return Err("Uzakta saklama süresi 0 ile 3650 gün arasında olmalı.");
    }
    Ok(())
}

// --- signature ------------------------------------------------------------------------------

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac(key: &[u8], text: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(text.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// "URI encode every byte except the unreserved characters"; a slash only stays in object names.
fn encode(text: &str, slash: bool) -> String {
    text.bytes().fold(String::new(), |mut out, byte| {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte.into());
            }
            b'/' if slash => out.push('/'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
        out
    })
}

/// `20130524T000000Z` (days to a date: Howard Hinnant's civil_from_days).
fn timestamp(unix: u64) -> String {
    let (day, second) = (unix / 86_400 + 719_468, unix % 86_400);
    let (era, doe) = (day / 146_097, day % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let shifted = (5 * doy + 2) / 153;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    let year = era * 400 + yoe + u64::from(month <= 2);
    let date = doy - (153 * shifted + 2) / 5 + 1;
    let (hour, minute) = (second / 3600, second / 60 % 60);
    format!("{year:04}{month:02}{date:02}T{hour:02}{minute:02}{:02}Z", second % 60)
}

/// What is signed: `path` and `query` are encoded, `headers` have lower-case names in order.
struct Signing<'a> {
    method: &'a str,
    path: &'a str,
    query: &'a str,
    headers: &'a [(&'a str, &'a str)],
    payload: &'a str,
    /// [`timestamp`].
    time: &'a str,
}

/// The `Authorization` header.
fn authorization(it: &Signing, region: &str, access_key: &str, secret_key: &str) -> String {
    let headers: String =
        it.headers.iter().map(|(name, value)| format!("{name}:{}\n", value.trim())).collect();
    let signed = it.headers.iter().map(|header| header.0).collect::<Vec<_>>().join(";");
    let Signing { method, path, query, payload, time, .. } = it;
    let canonical = format!("{method}\n{path}\n{query}\n{headers}\n{signed}\n{payload}");
    let date = &time[..8];
    let scope = format!("{date}/{region}/s3/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{}", hex(&Sha256::digest(canonical)));
    let key = [region, "s3", "aws4_request"]
        .iter()
        .fold(hmac(format!("AWS4{secret_key}").as_bytes(), date), |key, part| hmac(&key, part));
    format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope},SignedHeaders={signed},Signature={}",
        hex(&hmac(&key, &to_sign))
    )
}

// --- requests -------------------------------------------------------------------------------

pub struct Bucket {
    target: Target,
    allow_private: bool,
    host: String,
    port: u16,
    tls: Option<TlsConnector>,
}

/// An object that is arriving.
pub struct Download {
    body: Incoming,
    _connection: SendRequest<Full<Bytes>>,
}

impl Download {
    /// The next piece, `None` at the end.
    pub async fn next(&mut self) -> Result<Option<Bytes>, Problem> {
        const CUT: Problem = Problem::Unreachable("Dosya inerken bağlantı koptu.");
        loop {
            let frame = tokio::time::timeout(IDLE_TIMEOUT, self.body.frame());
            match frame.await.map_err(|_| CUT)? {
                None => return Ok(None),
                Some(frame) => {
                    if let Ok(data) = frame.map_err(|_| CUT)?.into_data() {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }
}

impl Bucket {
    /// Refuses a target that does not pass [`check`]. Nothing is sent yet.
    pub fn new(target: Target, allow_private: bool) -> Result<Self, Problem> {
        check(&target, allow_private).map_err(|error| Problem::Other(error.into()))?;
        let (host, port) = guard::host_and_port(&target.endpoint)
            .ok_or_else(|| Problem::Other("Adres hatalı.".into()))?;
        let tls = if target.endpoint.starts_with("https://") {
            let config = contract::https_config().map_err(Problem::Other)?;
            Some(TlsConnector::from(Arc::new(config)))
        } else {
            None
        };
        Ok(Self { target, allow_private, host, port, tls })
    }

    async fn connect(&self) -> Result<TcpStream, Problem> {
        let (host, port) = (self.host.as_str(), self.port);
        let checked = guard::checked_addresses(&self.target.endpoint, self.allow_private);
        let addresses: Vec<SocketAddr> = match checked.await {
            Ok(_) if self.allow_private => tokio::net::lookup_host((host, port))
                .await
                .map(Iterator::collect)
                .unwrap_or_default(),
            Ok(addresses) => addresses.into_iter().map(|ip| (ip, port).into()).collect(),
            Err(error) if error.contains("private or reserved") => return Err(Problem::Private),
            Err(_) => Vec::new(),
        };
        if addresses.is_empty() {
            return Err(Problem::Unreachable("Adres bulunamadı. Yazımını kontrol et."));
        }
        for address in addresses {
            let connecting = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address));
            if let Ok(Ok(stream)) = connecting.await {
                return Ok(stream);
            }
        }
        Err(Problem::Unreachable("Adrese bağlanılamadı."))
    }

    async fn open(&self) -> Result<SendRequest<Full<Bytes>>, Problem> {
        async fn talk<S>(stream: S) -> Result<SendRequest<Full<Bytes>>, Problem>
        where
            S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        {
            let (sender, connection) = http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|_| Problem::Unreachable("Bağlantı kurulamadı."))?;
            // Ends when the sender and the answer are dropped.
            tokio::spawn(async move { drop(connection.await) });
            Ok(sender)
        }
        let stream = self.connect().await?;
        let Some(tls) = &self.tls else { return talk(stream).await };
        const REFUSED: Problem = Problem::Unreachable(
            "Güvenli bağlantı (TLS) kurulamadı: sunucunun sertifikası geçersiz olabilir.",
        );
        let name = ServerName::try_from(self.host.clone()).map_err(|_| REFUSED)?;
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, tls.connect(name, stream));
        talk(stream.await.map_err(|_| REFUSED)?.map_err(|_| REFUSED)?).await
    }

    /// One request; an answer that is not 2xx is a [`Problem`].
    async fn once(
        &self,
        method: &Method,
        object: &str,
        query: &[(&str, &str)],
        body: Bytes,
    ) -> Result<(Response<Incoming>, SendRequest<Full<Bytes>>), Problem> {
        let mut connection = self.open().await?;
        let path = format!("/{}/{}", encode(&self.target.bucket, false), encode(object, true));
        let mut pairs: Vec<String> = query
            .iter()
            .map(|(name, value)| format!("{}={}", encode(name, false), encode(value, false)))
            .collect();
        pairs.sort();
        let query = pairs.join("&");
        let host = bracketed(&self.host);
        let usual = if self.tls.is_some() { 443 } else { 80 };
        let host = if self.port == usual { host } else { format!("{host}:{}", self.port) };
        let payload = hex(&Sha256::digest(&body));
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let time = timestamp(now);
        let headers =
            [("host", &*host), ("x-amz-content-sha256", &*payload), ("x-amz-date", &*time)];
        let Target { region, access_key, secret_key, .. } = &self.target;
        let signing = Signing {
            method: method.as_str(),
            path: &path,
            query: &query,
            headers: &headers,
            payload: &payload,
            time: &time,
        };
        let address = if query.is_empty() { path.clone() } else { format!("{path}?{query}") };
        let mut request = Request::builder()
            .method(method)
            .uri(address)
            .header("authorization", authorization(&signing, region, access_key, secret_key))
            .header("user-agent", "engine")
            .header("content-type", "application/octet-stream");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let request = request
            .body(Full::new(body))
            .map_err(|_| Problem::Other("İstek hazırlanamadı.".into()))?;
        let response = connection
            .send_request(request)
            .await
            .map_err(|_| Problem::Unreachable("Aktarım sırasında bağlantı koptu."))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            let text = small(response.into_body()).await.unwrap_or_default();
            return Err(Problem::of(status, &text));
        }
        Ok((response, connection))
    }

    async fn timed<T>(work: impl Future<Output = Result<T, Problem>>) -> Result<T, Problem> {
        tokio::time::timeout(REQUEST_TIMEOUT, work)
            .await
            .map_err(|_| Problem::Unreachable("Depolama hizmeti zamanında yanıt vermedi."))?
    }

    /// The `ETag` and the body of a request with a small answer, tried again after an error that
    /// may pass.
    async fn call(
        &self,
        method: Method,
        object: &str,
        query: &[(&str, &str)],
        body: Bytes,
    ) -> Result<(Option<String>, Vec<u8>), Problem> {
        let mut waits = RETRIES.iter();
        loop {
            let done = Self::timed(async {
                let (response, _open) = self.once(&method, object, query, body.clone()).await?;
                let etag = response.headers().get("etag").and_then(|tag| tag.to_str().ok());
                Ok((etag.map(str::to_owned), small(response.into_body()).await?))
            });
            match (done.await, waits.next()) {
                (Err(problem), Some(wait)) if problem.may_pass() => {
                    tokio::time::sleep(*wait).await;
                }
                (done, _) => return done,
            }
        }
    }

    pub async fn put(&self, object: &str, body: Bytes) -> Result<(), Problem> {
        self.call(Method::PUT, object, &[], body).await.map(|_| ())
    }

    pub async fn get(&self, object: &str) -> Result<Download, Problem> {
        let answer = Self::timed(self.once(&Method::GET, object, &[], Bytes::new()));
        let (response, connection) = answer.await?;
        Ok(Download { body: response.into_body(), _connection: connection })
    }

    /// An object that is not there counts as deleted.
    pub async fn delete(&self, object: &str) -> Result<(), Problem> {
        match self.call(Method::DELETE, object, &[], Bytes::new()).await {
            Ok(_) | Err(Problem::Missing) => Ok(()),
            Err(problem) => Err(problem),
        }
    }

    /// Opens a multipart upload and returns its id. End it with [`Bucket::finish_upload`] or
    /// [`Bucket::abort_upload`]: until then its parts are stored and paid for.
    pub async fn start_upload(&self, object: &str) -> Result<String, Problem> {
        let (_, xml) = self.call(Method::POST, object, &[("uploads", "")], Bytes::new()).await?;
        tag(&String::from_utf8_lossy(&xml), "UploadId")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Problem::Other("Depolama hizmeti anlaşılmayan bir yanıt verdi.".into()))
    }

    /// Sends part `number` (from 1) and returns its `ETag`.
    pub async fn upload_part(
        &self,
        object: &str,
        upload: &str,
        number: usize,
        body: Bytes,
    ) -> Result<String, Problem> {
        let query = [("partNumber", &*number.to_string()), ("uploadId", upload)];
        let (etag, _) = self.call(Method::PUT, object, &query, body).await?;
        etag.ok_or_else(|| Problem::Other("Depolama hizmeti anlaşılmayan bir yanıt verdi.".into()))
    }

    pub async fn finish_upload(
        &self,
        object: &str,
        upload: &str,
        etags: &[String],
    ) -> Result<(), Problem> {
        let escape = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;");
        let parts: String = (1..)
            .zip(etags)
            .map(|(number, etag)| {
                let etag = escape(etag);
                format!("<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>")
            })
            .collect();
        let xml = format!("<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>");
        let query = [("uploadId", upload)];
        let (_, answer) = self.call(Method::POST, object, &query, xml.into()).await?;
        // "a 200 OK response can contain either a success or an error"
        let text = String::from_utf8_lossy(&answer);
        if text.contains("<Error>") || !text.contains("CompleteMultipartUploadResult") {
            return Err(Problem::of(500, &answer));
        }
        Ok(())
    }

    /// An upload that is not there counts as aborted.
    pub async fn abort_upload(&self, object: &str, upload: &str) -> Result<(), Problem> {
        match self.call(Method::DELETE, object, &[("uploadId", upload)], Bytes::new()).await {
            Ok(_) | Err(Problem::Missing) => Ok(()),
            Err(problem) => Err(problem),
        }
    }

    /// Writes, reads back and deletes a small object. The error says which step failed and why.
    pub async fn probe(&self) -> Result<(), String> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let object = self.target.object(&format!("engine-test-{now}.txt"));
        let text = Bytes::from(format!("engine {now}"));
        self.put(&object, text.clone())
            .await
            .map_err(|e| format!("Deneme dosyası yazılamadı. {e}"))?;
        let read = async {
            let mut download = self.get(&object).await?;
            let mut found = Vec::new();
            while let Some(piece) = download.next().await? {
                found.extend_from_slice(&piece);
                if found.len() > text.len() {
                    break;
                }
            }
            if found != text {
                return Err(Problem::Other("Okunan dosya yazılanla aynı değil.".into()));
            }
            Ok(())
        }
        .await;
        // Also after a failed read, so nothing is left behind.
        let removed = self.delete(&object).await;
        read.map_err(|e| format!("Deneme dosyası yazıldı ama okunamadı. {e}"))?;
        removed.map_err(|e| {
            format!("Yazma ve okuma çalışıyor, silme çalışmıyor. {e} Kovada {object} kaldı.")
        })
    }
}

/// An IPv6 address needs its brackets back.
fn bracketed(host: &str) -> String {
    if host.contains(':') { format!("[{host}]") } else { host.to_owned() }
}

async fn small(mut body: Incoming) -> Result<Vec<u8>, Problem> {
    const CUT: Problem = Problem::Unreachable("Yanıt okunurken bağlantı koptu.");
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.map_err(|_| CUT)?.into_data() {
            if out.len() + data.len() > MAX_ANSWER {
                return Err(Problem::Other("Depolama hizmetinin yanıtı çok uzun.".into()));
            }
            out.extend_from_slice(&data);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The example keys of the AWS documentation, in pieces so that no scanner takes them for real.
    fn example_keys() -> (String, String) {
        let access = format!("AKIA{}EXAMPLE", "IOSFODNN7");
        (access, ["wJalrXUtnFEMI", "K7MDENG", "bPxRfiCYEXAMPLEKEY"].join("/"))
    }

    /// The four examples of "Signature Calculations for the Authorization Header".
    #[test]
    fn signatures_are_those_of_the_aws_documentation() {
        const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let (access, secret) = example_keys();
        let time = timestamp(1_369_353_600);
        assert_eq!(time, "20130524T000000Z");
        assert_eq!(hex(&Sha256::digest("")), EMPTY);
        let host = ("host", "examplebucket.s3.amazonaws.com");
        let date = ("x-amz-date", time.as_str());
        let empty = ("x-amz-content-sha256", EMPTY);
        let content = hex(&Sha256::digest("Welcome to Amazon S3."));
        let put = [
            ("date", "Fri, 24 May 2013 00:00:00 GMT"),
            host,
            ("x-amz-content-sha256", content.as_str()),
            date,
            ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
        ];
        let file = format!("/{}", encode("test$file.text", true));
        type Case<'a> = (&'a str, &'a str, &'a str, &'a [(&'a str, &'a str)], &'a str, &'a str);
        let cases: [Case; 4] = [
            (
                "GET",
                "/test.txt",
                "",
                &[host, ("range", "bytes=0-9"), empty, date],
                EMPTY,
                "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41",
            ),
            (
                "PUT",
                &file,
                "",
                &put,
                &content,
                "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd",
            ),
            (
                "GET",
                "/",
                "lifecycle=",
                &[host, empty, date],
                EMPTY,
                "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543",
            ),
            (
                "GET",
                "/",
                "max-keys=2&prefix=J",
                &[host, empty, date],
                EMPTY,
                "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7",
            ),
        ];
        for (method, path, query, headers, payload, signature) in cases {
            let signing = Signing { method, path, query, headers, payload, time: &time };
            let header = authorization(&signing, "us-east-1", &access, &secret);
            assert!(
                header.ends_with(&format!(",Signature={signature}")),
                "{method} {path}?{query}"
            );
            assert!(header.starts_with("AWS4-HMAC-SHA256 Credential=AKIA"));
        }
    }

    #[test]
    fn names_are_encoded_byte_by_byte_and_times_are_utc() {
        assert_eq!(encode("a b/ş+~", true), "a%20b/%C5%9F%2B~");
        assert_eq!(encode("a/b", false), "a%2Fb");
        assert_eq!(timestamp(1_709_251_199), "20240229T235959Z");
        assert_eq!(timestamp(1_798_761_600), "20270101T000000Z");
    }

    fn target(endpoint: &str) -> Target {
        Target {
            endpoint: endpoint.into(),
            region: "auto".into(),
            bucket: "backups".into(),
            prefix: String::new(),
            access_key: "key".into(),
            secret_key: "s".repeat(12),
            keep_days: 0,
        }
    }

    #[test]
    fn only_a_plain_https_host_is_a_target() {
        assert_eq!(check(&target("https://s3.example.com"), false), Ok(()));
        assert_eq!(check(&target("https://s3.example.com:9000"), false), Ok(()));
        assert_eq!(check(&target("http://127.0.0.1:9000"), true), Ok(()));
        for bad in [
            "http://s3.example.com",
            "s3.example.com",
            "https://s3.example.com/bucket",
            "https://key:secret@s3.example.com",
            "https://s3.example.com?x",
            "https://2130706433",
            "https://",
        ] {
            assert!(check(&target(bad), false).is_err(), "{bad}");
        }
        let good = target("https://s3.example.com");
        for bad in [
            Target { bucket: "a/b".into(), ..good.clone() },
            Target { region: String::new(), ..good.clone() },
            Target { prefix: "a/../b".into(), ..good.clone() },
            Target { prefix: "/a".into(), ..good.clone() },
            Target { access_key: "a\r\nb".into(), ..good.clone() },
            Target { secret_key: String::new(), ..good.clone() },
            Target { keep_days: -1, ..good.clone() },
        ] {
            assert!(check(&bad, false).is_err());
        }
    }

    #[tokio::test]
    async fn a_private_address_is_refused_when_connecting() {
        for endpoint in [
            "https://127.0.0.1",
            "https://localhost",
            "https://169.254.169.254",
            "https://10.0.0.1",
        ] {
            let bucket = Bucket::new(target(endpoint), false).unwrap();
            assert_eq!(bucket.put("x", Bytes::new()).await, Err(Problem::Private), "{endpoint}");
        }
    }

    #[test]
    fn answers_become_reasons_the_operator_can_act_on() {
        let of = |status, code: &str| {
            Problem::of(status, format!("<Error><Code>{code}</Code></Error>").as_bytes())
        };
        assert_eq!(of(403, "InvalidAccessKeyId"), Problem::WrongKey);
        assert_eq!(of(403, "SignatureDoesNotMatch"), Problem::WrongSecret);
        assert_eq!(of(404, "NoSuchBucket"), Problem::NoBucket);
        assert_eq!(of(403, "AccessDenied"), Problem::Forbidden);
        assert_eq!(of(403, "RequestTimeTooSkewed"), Problem::Clock);
        assert!(of(503, "SlowDown").may_pass() && !of(400, "InvalidArgument").may_pass());
        assert_eq!(Problem::of(307, b""), Problem::Region);
        assert_eq!(of(400, "<script>x").to_string().matches('<').count(), 0);
        assert_eq!(tag("<ETag>&quot;a&amp;b&quot;</ETag>", "ETag").unwrap(), "\"a&b\"");
    }
}
