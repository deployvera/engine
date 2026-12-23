// SPDX-License-Identifier: FSL-1.1-ALv2
//! Just enough SMTP to send one short notification: TLS from the start (port 465) or `STARTTLS`
//! (any other port), `AUTH PLAIN`, one recipient. No mail library is in the dependency tree and
//! this is the whole of what one would be used for. The server is the operator's own setting
//! (environment), never something typed into a page; no password is ever in an error.

use base64::{Engine, engine::general_purpose::STANDARD};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

const TIMEOUT: Duration = Duration::from_secs(15);
const IMPLICIT_TLS_PORT: u16 = 465;

/// What to do when the settings are missing, for the page that refuses.
pub const HOW_TO: &str = "E-posta göndermek için sunucuda ENGINE_SMTP_HOST, ENGINE_SMTP_USER, \
     ENGINE_SMTP_PASSWORD ve ENGINE_SMTP_FROM (isteğe bağlı ENGINE_SMTP_PORT, varsayılan 465) \
     ayarlanmalı, sonra engine-api yeniden başlatılmalı";

/// No `Debug`: it holds the password.
#[derive(Clone)]
pub struct Smtp {
    host: String,
    port: u16,
    user: String,
    password: String,
    from: String,
}

/// One address and nothing that could end a command or start a header.
pub fn valid_address(address: &str) -> bool {
    let plain = |c: char| !c.is_whitespace() && !c.is_control() && !"<>()[],;:\\\"".contains(c);
    address.len() <= 200
        && address.chars().all(plain)
        && address.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && domain.contains('.') && !domain.contains('@')
        })
}

impl Smtp {
    /// `None` when none of the variables is set; half a setting is a mistake.
    pub fn from_env() -> Result<Option<Smtp>, String> {
        let read = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_owned());
        let names =
            ["ENGINE_SMTP_HOST", "ENGINE_SMTP_USER", "ENGINE_SMTP_PASSWORD", "ENGINE_SMTP_FROM"];
        let found: Vec<Option<String>> =
            names.iter().map(|name| read(name).filter(|v| !v.is_empty())).collect();
        if found.iter().all(Option::is_none) {
            return Ok(None);
        }
        let [Some(host), Some(user), Some(password), Some(from)] = found.as_slice() else {
            return Err(format!("set {} together or not at all", names.join(", ")));
        };
        if !valid_address(from) {
            return Err("ENGINE_SMTP_FROM must be one e-mail address".to_owned());
        }
        let port = match read("ENGINE_SMTP_PORT").filter(|v| !v.is_empty()) {
            None => IMPLICIT_TLS_PORT,
            Some(text) => text.parse().map_err(|_| "ENGINE_SMTP_PORT must be a port number")?,
        };
        let (host, user) = (host.clone(), user.clone());
        Ok(Some(Smtp { host, port, user, password: password.clone(), from: from.clone() }))
    }

    pub async fn send(&self, to: &str, subject: &str, body: &str) -> Result<(), String> {
        if !valid_address(to) {
            return Err("alıcı adresi geçersiz".to_owned());
        }
        tokio::time::timeout(TIMEOUT, self.connect(to, subject, body))
            .await
            .map_err(|_| "zaman aşımı".to_owned())?
    }

    async fn connect(&self, to: &str, subject: &str, body: &str) -> Result<(), String> {
        let tls = TlsConnector::from(Arc::new(contract::https_config()?));
        let name = ServerName::try_from(self.host.clone()).map_err(|_| "sunucu adı geçersiz")?;
        let mut tcp = TcpStream::connect((self.host.as_str(), self.port))
            .await
            .map_err(|_| "e-posta sunucusuna bağlanılamadı")?;
        let starttls = self.port != IMPLICIT_TLS_PORT;
        if starttls {
            let mut plain = BufReader::new(&mut tcp);
            expect(&mut plain, 220).await?;
            command(&mut plain, "EHLO engine", 250).await?;
            command(&mut plain, "STARTTLS", 220).await?;
        }
        let stream = tls.connect(name, tcp).await.map_err(|_| "TLS bağlantısı kurulamadı")?;
        let mut stream = BufReader::new(stream);
        if !starttls {
            expect(&mut stream, 220).await?;
        }
        self.converse(&mut stream, to, subject, body).await
    }

    /// From `EHLO` on, over an encrypted stream.
    async fn converse<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut BufReader<S>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), String> {
        command(stream, "EHLO engine", 250).await?;
        let login = STANDARD.encode(format!("\0{}\0{}", self.user, self.password));
        command(stream, &format!("AUTH PLAIN {login}"), 235)
            .await
            .map_err(|why| format!("kullanıcı adı veya parola kabul edilmedi ({why})"))?;
        command(stream, &format!("MAIL FROM:<{}>", self.from), 250).await?;
        command(stream, &format!("RCPT TO:<{to}>"), 250).await?;
        command(stream, "DATA", 354).await?;
        // Base64 keeps every line short and none of them a lone dot.
        let encoded = STANDARD.encode(body);
        let lines: Vec<&str> =
            encoded.as_bytes().chunks(76).filter_map(|c| std::str::from_utf8(c).ok()).collect();
        let message = format!(
            "From: DeployVera motoru <{}>\r\nTo: <{to}>\r\nSubject: =?UTF-8?B?{}?=\r\n\
             MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{}\r\n.",
            self.from,
            STANDARD.encode(subject),
            lines.join("\r\n"),
        );
        command(stream, &message, 250).await?;
        // Sent; what the server says to goodbye does not matter.
        let _ = stream.write_all(b"QUIT\r\n").await;
        Ok(())
    }
}

/// Reads one reply (all its lines). Only the number goes into an error.
async fn expect<S: AsyncRead + Unpin>(stream: &mut BufReader<S>, code: u16) -> Result<(), String> {
    for _ in 0..100 {
        let mut line = String::new();
        let read = stream.read_line(&mut line).await.map_err(|_| "yanıt okunamadı")?;
        if read == 0 {
            break;
        }
        if line.as_bytes().get(3) == Some(&b'-') {
            continue;
        }
        return match line.get(..3).and_then(|n| n.parse::<u16>().ok()) {
            Some(found) if found == code => Ok(()),
            Some(found) => Err(format!("e-posta sunucusu {found} döndü")),
            None => Err("yanıt okunamadı".to_owned()),
        };
    }
    Err("yanıt okunamadı".to_owned())
}

async fn command<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut BufReader<S>,
    line: &str,
    code: u16,
) -> Result<(), String> {
    stream.write_all(format!("{line}\r\n").as_bytes()).await.map_err(|_| "gönderilemedi")?;
    stream.flush().await.map_err(|_| "gönderilemedi")?;
    expect(stream, code).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[test]
    fn only_one_plain_address_is_taken() {
        assert!(valid_address("a.b+c@example.com"));
        for bad in ["", "a", "a@b", "a@b.co\r\nRCPT TO:<x@y.z>", "a b@c.de", "<a@b.cd>", "a@@b.cd"]
        {
            assert!(!valid_address(bad), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn the_conversation_logs_in_and_sends_and_an_error_holds_no_password() {
        let smtp = Smtp {
            host: "mail.example.com".into(),
            port: 465,
            user: "u".into(),
            password: "hunter2-secret".into(),
            from: "motor@example.com".into(),
        };
        let replies = "250-hi\r\n250 ok\r\n235 ok\r\n250 ok\r\n250 ok\r\n354 go\r\n250 queued\r\n";
        let (near, mut far) = tokio::io::duplex(8192);
        far.write_all(replies.as_bytes()).await.unwrap();
        let mut stream = BufReader::new(near);
        smtp.converse(&mut stream, "a@example.com", "Düzeldi", ".\nbody").await.unwrap();
        drop(stream);
        let mut sent = String::new();
        far.read_to_string(&mut sent).await.unwrap();
        assert!(
            sent.contains("RCPT TO:<a@example.com>\r\n") && sent.ends_with("QUIT\r\n"),
            "{sent}"
        );
        assert!(sent.contains(&STANDARD.encode(".\nbody")) && !sent.contains("hunter2"));

        let (near, mut far) = tokio::io::duplex(8192);
        far.write_all(b"250 ok\r\n535 no\r\n").await.unwrap();
        let mut stream = BufReader::new(near);
        let why = smtp.converse(&mut stream, "a@example.com", "s", "b").await.unwrap_err();
        assert!(why.contains("535") && !why.contains("hunter2"), "{why}");
    }
}
