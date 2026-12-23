// SPDX-License-Identifier: FSL-1.1-ALv2
//! Sending the operator's notifications (`contract::notify`). One loop in the API daemon reads
//! what happened from the database, queues it and sends it, so nothing on the deploy path waits
//! for it. Only unhealthy containers are queued by the controller (the API has no Docker access).
//!
//! This process sits next to internal services, so a destination is HTTPS only, resolved here,
//! refused unless every address is public, and connected to by that address: no second lookup, no
//! redirects. The answer's status is read and nothing else. No address, token or message is logged.

use crate::AppState;
use contract::notify::{self, Due, EVENTS, Secrets};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::Url;
use serde_json::{Value, json};
use sha2::Sha256;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

const EVERY: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(5);
/// Messages sent in one pass.
const BATCH: i64 = 5;
const MAX_TARGET: usize = 2000;

/// What the loop and the test button need to know about this server.
#[derive(Clone, Default)]
pub struct Config {
    /// The controller's disk warning level (`ENGINE_WARN_FREE_GB`, `ENGINE_MIN_FREE_GB`).
    pub warn_free_bytes: i64,
    /// `http://host:port` of the admin UI, for the link in a message.
    pub admin: Option<String>,
    /// `ENGINE_SMTP_*`; `None`: no e-mail channel can be added or sent to.
    pub smtp: Option<crate::smtp::Smtp>,
}

// --- what may be saved ----------------------------------------------------------------------

/// Refuses a channel that could not be sent to, or would reach somewhere it must not. The message
/// never repeats what was typed.
pub fn validate(secrets: &Secrets) -> Result<(), &'static str> {
    let Secrets { kind, target, extra } = secrets;
    if target.len() > MAX_TARGET || extra.len() > 200 {
        return Err("değer çok uzun");
    }
    if kind == "email" {
        return crate::smtp::valid_address(target)
            .then_some(())
            .ok_or("adres bir e-posta adresi olmalı (ornek@alanadi.com)");
    }
    if kind == "telegram" {
        let token = target.split_once(':').is_some_and(|(id, key)| {
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && !key.is_empty()
                && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        });
        if !token {
            return Err("bot anahtarı 123456:ABC... biçiminde olmalı");
        }
        let chat = extra.strip_prefix('-').or_else(|| extra.strip_prefix('@')).unwrap_or(extra);
        if chat.is_empty() || !chat.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err("sohbet kimliği bir sayı ya da @kanaladı olmalı");
        }
        return Ok(());
    }
    let url = Url::parse(target).map_err(|_| "adres geçerli bir URL değil")?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err("adres https:// ile başlamalı ve kullanıcı adı içermemeli");
    }
    let host = url.host_str().ok_or("adreste sunucu adı yok")?;
    let port = url.port_or_known_default();
    match kind.as_str() {
        "discord" => (matches!(host, "discord.com" | "discordapp.com")
            && port == Some(443)
            && url.path().starts_with("/api/webhooks/"))
        .then_some(())
        .ok_or("Discord adresi https://discord.com/api/webhooks/... olmalı"),
        "slack" => (host == "hooks.slack.com" && port == Some(443))
            .then_some(())
            .ok_or("Slack adresi https://hooks.slack.com/... olmalı"),
        "webhook" => {
            if extra.len() < 16 {
                return Err("imza anahtarı en az 16 karakter olmalı");
            }
            match host.trim_matches(['[', ']']).parse::<IpAddr>() {
                Ok(ip) if !is_public(ip) => Err("bu adrese gönderilmez (iç ağ adresi)"),
                _ => Ok(()),
            }
        }
        _ => Err("bilinmeyen kanal türü"),
    }
}

/// Whether a message may be sent to this address: not this machine, a private or link-local
/// network (cloud metadata is 169.254.169.254), carrier-grade NAT (the VPN) or a reserved range.
fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_documentation()
                || ip == Ipv4Addr::BROADCAST
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19)))
        }
        // Global unicast only, without the ranges that carry an IPv4 address inside (6to4,
        // Teredo) or are for documentation.
        IpAddr::V6(ip) => {
            let [first, second, ..] = ip.segments();
            first & 0xe000 == 0x2000
                && first != 0x2002
                && !(first == 0x2001 && (second == 0 || second == 0x0db8))
        }
    }
}

// --- one request ----------------------------------------------------------------------------

/// What is posted where. No `Debug`: the address holds a token.
struct Request {
    url: Url,
    body: String,
    signature: Option<String>,
}

fn sign(key: &str, body: &str) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key.as_bytes()) else { return String::new() };
    mac.update(body.as_bytes());
    mac.finalize().into_bytes().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The channel's own format; `fields` are what a generic webhook gets beside the text.
fn request(secrets: &Secrets, text: &str, fields: Value) -> Result<Request, &'static str> {
    validate(secrets)?;
    let (url, body) = match secrets.kind.as_str() {
        // `parse: []`: nothing in the text pings anyone.
        "discord" => {
            (secrets.target.clone(), json!({"content": text, "allowed_mentions": {"parse": []}}))
        }
        "telegram" => (
            format!("https://api.telegram.org/bot{}/sendMessage", secrets.target),
            json!({"chat_id": secrets.extra, "text": text}),
        ),
        "slack" => (secrets.target.clone(), json!({"text": text})),
        _ => {
            let mut body = fields;
            body["text"] = text.into();
            (secrets.target.clone(), body)
        }
    };
    let body = body.to_string();
    let signature =
        (secrets.kind == "webhook").then(|| format!("sha256={}", sign(&secrets.extra, &body)));
    let url = Url::parse(&url).map_err(|_| "adres geçerli bir URL değil")?;
    Ok(Request { url, body, signature })
}

/// Writes the request and reads the status line, nothing more.
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    request: &Request,
) -> std::io::Result<u16> {
    let url = &request.url;
    let mut head = format!("POST {}", url.path());
    if let Some(query) = url.query() {
        head.push('?');
        head.push_str(query);
    }
    let host = url.host_str().unwrap_or_default();
    let port = url.port().map(|port| format!(":{port}")).unwrap_or_default();
    head.push_str(&format!(
        " HTTP/1.1\r\nHost: {host}{port}\r\nUser-Agent: engine\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n",
        request.body.len()
    ));
    if let Some(signature) = &request.signature {
        head.push_str(&format!("X-Engine-Signature: {signature}\r\n"));
    }
    head.push_str("\r\n");
    head.push_str(&request.body);
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;
    // "HTTP/1.1 204": the first twelve bytes.
    let mut status = [0; 12];
    stream.read_exact(&mut status).await?;
    std::str::from_utf8(&status)
        .ok()
        .filter(|line| line.starts_with("HTTP/1."))
        .and_then(|line| line[9..].parse().ok())
        .ok_or_else(|| std::io::ErrorKind::InvalidData.into())
}

/// The addresses of the destination, all of them public.
async fn resolve(url: &Url) -> Result<Vec<SocketAddr>, String> {
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    let port = url.port_or_known_default().unwrap_or(443);
    let found: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| "sunucu adı çözülemedi".to_owned())?
        .collect();
    if found.is_empty() || !found.iter().all(|address| is_public(address.ip())) {
        return Err("adres iç ağa çıkıyor, gönderilmedi".to_owned());
    }
    Ok(found)
}

async fn post(request: &Request) -> Result<(), String> {
    let send = async {
        let tls = TlsConnector::from(Arc::new(contract::https_config()?));
        let host = request.url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        let name = ServerName::try_from(host.to_owned()).map_err(|_| "sunucu adı geçersiz")?;
        let mut tcp = None;
        for address in resolve(&request.url).await? {
            tcp = TcpStream::connect(address).await.ok();
            if tcp.is_some() {
                break;
            }
        }
        let tcp = tcp.ok_or("bağlanılamadı")?;
        let mut stream = tls.connect(name, tcp).await.map_err(|_| "TLS bağlantısı kurulamadı")?;
        let status =
            exchange(&mut stream, request).await.map_err(|_| "yanıt okunamadı".to_owned())?;
        match status {
            200..300 => Ok(()),
            status => Err(format!("karşı taraf {status} döndü")),
        }
    };
    tokio::time::timeout(TIMEOUT, send).await.map_err(|_| "zaman aşımı".to_owned())?
}

// --- messages -------------------------------------------------------------------------------

fn label(event: &str) -> String {
    let named =
        |event: &str| EVENTS.iter().find(|e| e.0 == event).map_or(event, |e| e.1).to_owned();
    match event.strip_prefix(notify::RECOVERED) {
        Some(failure) => format!("Düzeldi (önceki uyarı: {})", named(failure)),
        None => named(event),
    }
}

/// Workload, event, release, time and a link: never a value, a log line or an address of anyone.
fn message(config: &Config, due: &Due) -> (String, Value) {
    let link = config.admin.as_ref().map(|base| match due.subject.as_str() {
        "" if due.event.ends_with("backup_copy") => format!("{base}/settings/backup-target"),
        "" => format!("{base}/server"),
        id => format!("{base}/workloads/{id}"),
    });
    let mut text = label(&due.event);
    if !due.subject.is_empty() {
        let name = due.host.as_ref().map(|host| format!(" ({host})")).unwrap_or_default();
        text.push_str(&format!("\nUygulama: {}{name}", due.subject));
    }
    if let Some(release) = due.release {
        text.push_str(&format!("\nSürüm: {release}"));
    }
    text.push_str(&format!("\nZaman: {}", due.time));
    if let Some(link) = &link {
        text.push_str(&format!("\n{link}"));
    }
    let fields = json!({
        "event": due.event, "workload": due.subject, "name": due.host,
        "release": due.release, "time": due.time, "link": link,
    });
    (text, fields)
}

/// One message to one channel, by its kind.
async fn dispatch(
    config: &Config,
    secrets: &Secrets,
    text: &str,
    fields: Value,
) -> Result<(), String> {
    if secrets.kind != "email" {
        return post(&request(secrets, text, fields)?).await;
    }
    let smtp = config.smtp.as_ref().ok_or("sunucuda e-posta (SMTP) ayarı yok")?;
    let subject = text.lines().next().unwrap_or_default();
    smtp.send(&secrets.target, &format!("[DeployVera] {subject}"), text).await
}

/// The test button: sends now and says what happened, in words that are safe to show.
pub(crate) async fn test(app: &AppState, config: &Config, channel: i64) -> Result<(), String> {
    let database = |_| "veritabanı hatası".to_owned();
    let client = app.pool.get().await.map_err(|_| "veritabanı hatası".to_owned())?;
    let secrets = notify::secrets(&client, channel)
        .await
        .map_err(database)?
        .ok_or_else(|| "böyle bir kanal yok".to_owned())?;
    let mut text = "Deneme bildirimi: kanal çalışıyor.".to_owned();
    if let Some(base) = &config.admin {
        text.push_str(&format!("\n{base}/settings/notifications"));
    }
    let outcome = dispatch(config, &secrets, &text, json!({"event": "test"})).await;
    notify::note(&client, channel, outcome.as_ref().err().map(String::as_str))
        .await
        .map_err(database)?;
    outcome
}

// --- the loop -------------------------------------------------------------------------------

/// Queues what happened. Public for the integration tests.
pub async fn scan(app: &AppState, config: &Config) -> Result<(), String> {
    let text = |error: contract::store::Error| error.to_string();
    let client = app.pool.get().await.map_err(|error| error.to_string())?;
    if !notify::any_enabled(&client).await.map_err(text)? {
        return Ok(());
    }
    for event in &notify::happened(&client, config.warn_free_bytes).await.map_err(text)? {
        notify::enqueue(&client, event).await.map_err(text)?;
    }
    notify::recover(&client, config.warn_free_bytes).await.map_err(text)?;
    notify::trim(&client).await.map_err(text)
}

async fn deliver(app: &AppState, config: &Config) -> Result<(), String> {
    let text = |error: contract::store::Error| error.to_string();
    let client = app.pool.get().await.map_err(|error| error.to_string())?;
    for due in notify::due(&client, BATCH).await.map_err(text)? {
        let outcome = async {
            let secrets = notify::secrets(&client, due.channel)
                .await
                .map_err(|_| "kanal okunamadı".to_owned())?
                .ok_or_else(|| "kanal silinmiş".to_owned())?;
            let (message, fields) = message(config, &due);
            dispatch(config, &secrets, &message, fields).await
        }
        .await;
        notify::delivered(&client, &due, outcome.err().as_deref()).await.map_err(text)?;
    }
    Ok(())
}

/// Never returns. A failure is logged and the next pass tries again.
pub async fn run(app: AppState, config: Config) {
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if let Err(error) = scan(&app, &config).await {
            eprintln!("notifications: cannot read what happened: {error}");
        }
        if let Err(error) = deliver(&app, &config).await {
            eprintln!("notifications: cannot send: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets(kind: &str, target: &str, extra: &str) -> Secrets {
        Secrets { kind: kind.into(), target: target.into(), extra: extra.into() }
    }

    #[test]
    fn only_public_addresses_are_reached() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "192.0.0.192",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "2001:0:1::1",
            "2001:db8::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.128.0.1", "172.32.0.1", "2606:4700::1111", "::ffff:8.8.8.8"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn a_channel_goes_only_where_its_kind_may() {
        let key = "0123456789abcdef";
        for good in [
            secrets("discord", "https://discord.com/api/webhooks/1/abc", ""),
            secrets("slack", "https://hooks.slack.com/services/T/B/x", ""),
            secrets("telegram", "123:ab-C_d", "-100123"),
            secrets("telegram", "123:abc", "@kanal"),
            secrets("webhook", "https://example.com:8443/hook?a=1", key),
        ] {
            assert_eq!(validate(&good), Ok(()), "{}", good.target);
        }
        for bad in [
            secrets("discord", "https://discord.com.example.org/api/webhooks/1/a", ""),
            secrets("discord", "http://discord.com/api/webhooks/1/a", ""),
            secrets("slack", "https://hooks.slack.com@example.org/x", ""),
            secrets("slack", "https://hooks.slack.com:8443/x", ""),
            secrets("telegram", "123:abc/../x", "1"),
            secrets("telegram", "123:abc", "1\r\n"),
            secrets("webhook", "https://127.0.0.1/", key),
            secrets("webhook", "https://[::1]/", key),
            secrets("webhook", "https://2130706433/", key),
            secrets("webhook", "http://example.com/", key),
            secrets("webhook", "https://example.com/", "short"),
        ] {
            let error = validate(&bad).unwrap_err();
            assert!(!error.contains(&bad.target), "{error}");
        }
    }

    #[tokio::test]
    async fn a_name_that_resolves_inward_is_refused() {
        let url = Url::parse("https://localhost/x").unwrap();
        assert!(resolve(&url).await.unwrap_err().contains("iç ağ"));
    }

    #[tokio::test]
    async fn the_request_is_signed_and_only_the_status_is_read() {
        let secrets = secrets("webhook", "https://example.com/hook?t=1", "0123456789abcdef");
        let request = request(&secrets, "merhaba", json!({"event": "test"})).unwrap();
        let (mut near, mut far) = tokio::io::duplex(4096);
        far.write_all(b"HTTP/1.1 302 Found\r\nLocation: https://10.0.0.1/\r\n\r\n").await.unwrap();
        assert_eq!(exchange(&mut near, &request).await.unwrap(), 302);
        let mut sent = vec![0; 4096];
        let length = far.read(&mut sent).await.unwrap();
        let sent = String::from_utf8_lossy(&sent[..length]);
        assert!(sent.starts_with("POST /hook?t=1 HTTP/1.1\r\nHost: example.com\r\n"), "{sent}");
        let (head, body) = sent.split_once("\r\n\r\n").unwrap();
        let expected = format!("X-Engine-Signature: sha256={}", sign("0123456789abcdef", body));
        assert!(head.contains(&expected) && body.contains("merhaba"), "{sent}");
        // RFC 4231, test case 2.
        assert_eq!(
            sign("Jefe", "what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn a_message_names_the_workload_and_links_to_it() {
        let config =
            Config { warn_free_bytes: 0, admin: Some("http://10.0.0.5:8081".into()), smtp: None };
        let due = Due {
            id: 1,
            channel: 1,
            event: "deploy_failed".into(),
            subject: "app".into(),
            release: Some(7),
            time: "2026-12-23T10:00:00Z".into(),
            host: Some("app.example.com".into()),
        };
        let (text, _) = message(&config, &due);
        assert_eq!(
            text,
            "Yayın başarısız\nUygulama: app (app.example.com)\nSürüm: 7\n\
             Zaman: 2026-12-23T10:00:00Z\nhttp://10.0.0.5:8081/workloads/app"
        );
    }
}
