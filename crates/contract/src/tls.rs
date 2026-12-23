// SPDX-License-Identifier: FSL-1.1-ALv2
//! Connecting to Postgres, over TLS when the URL or the host calls for it.
//!
//! Policy (all components share it through [`connect`] and [`listen`]):
//! - `sslmode=disable` means plaintext, `prefer` (the default) and `require` mean TLS with the
//!   certificate **verified** against the system roots, or against the file named by
//!   `ENGINE_DATABASE_CA_FILE` (which then replaces them). `require` is therefore stricter than
//!   libpq's: it checks the certificate and the host name, as `verify-full` does.
//! - A host that is not this machine must say `sslmode=require`; otherwise the connection is
//!   refused, unless `ENGINE_DATABASE_ALLOW_PLAINTEXT=true` states that the network is private.
//!   Loopback addresses and Unix sockets are always allowed in plaintext.

use std::future::poll_fn;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::{AsyncMessage, Client, Config, Connection, NoTls, Socket};
use tokio_postgres_rustls::MakeRustlsConnect;

/// Where trust comes from and whether plaintext to a remote host is accepted.
#[derive(Debug, Clone, Default)]
pub struct TlsSettings {
    pub ca_file: Option<PathBuf>,
    pub allow_plaintext: bool,
}

impl TlsSettings {
    /// `ENGINE_DATABASE_CA_FILE` and `ENGINE_DATABASE_ALLOW_PLAINTEXT`.
    pub fn from_env() -> Self {
        Self {
            ca_file: std::env::var_os("ENGINE_DATABASE_CA_FILE").map(PathBuf::from),
            allow_plaintext: std::env::var("ENGINE_DATABASE_ALLOW_PLAINTEXT").as_deref()
                == Ok("true"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Plain,
    Tls,
}

fn is_local(host: &Host) -> bool {
    match host {
        Host::Tcp(name) => {
            name == "localhost" || name.parse::<IpAddr>().is_ok_and(|address| address.is_loopback())
        }
        #[cfg(unix)]
        Host::Unix(_) => true,
    }
}

/// What to do for this URL, or why it is refused.
fn mode(config: &Config, settings: &TlsSettings) -> Result<Mode, String> {
    let ssl = config.get_ssl_mode();
    let remote = config.get_hosts().iter().find(|host| !is_local(host));
    if let Some(Host::Tcp(name)) = remote
        && ssl != SslMode::Require
        && !settings.allow_plaintext
    {
        return Err(format!(
            "database host {name} is not this machine: add sslmode=require to the URL \
             (or set ENGINE_DATABASE_ALLOW_PLAINTEXT=true if the network is private)"
        ));
    }
    Ok(if ssl == SslMode::Disable { Mode::Plain } else { Mode::Tls })
}

fn client_config(ca_file: Option<&Path>) -> Result<rustls::ClientConfig, String> {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    let mut roots = rustls::RootCertStore::empty();
    match ca_file {
        Some(path) => {
            let certs = CertificateDer::pem_file_iter(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            for cert in certs {
                let cert = cert.map_err(|error| format!("{}: {error}", path.display()))?;
                roots.add(cert).map_err(|error| format!("{}: {error}", path.display()))?;
            }
            if roots.is_empty() {
                return Err(format!("{} contains no certificate", path.display()));
            }
        }
        None => {
            for cert in rustls_native_certs::load_native_certs().certs {
                // A root the library cannot parse is skipped; the rest still work.
                let _ = roots.add(cert);
            }
            if roots.is_empty() {
                return Err("no system root certificates found; set ENGINE_DATABASE_CA_FILE".into());
            }
        }
    }
    // Deprecated only for lacking post-quantum key exchange, which Postgres does not offer anyway;
    // the aws-lc provider would add a C build and the OpenSSL licence to the tree.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?;
    Ok(builder.with_root_certificates(roots).with_no_client_auth())
}

/// TLS for an outgoing HTTPS request: the system roots, verified.
pub fn https_config() -> Result<rustls::ClientConfig, String> {
    client_config(None)
}

/// `None` for a plaintext connection, a connector for TLS. Errors when policy forbids the URL.
pub fn tls_connector(
    url: &str,
    settings: &TlsSettings,
) -> Result<Option<MakeRustlsConnect>, String> {
    let config: Config = url.parse().map_err(|error| format!("invalid database URL: {error}"))?;
    match mode(&config, settings)? {
        Mode::Plain => Ok(None),
        Mode::Tls => {
            let tls = client_config(settings.ca_file.as_deref())?;
            Ok(Some(MakeRustlsConnect::new(tls)))
        }
    }
}

fn report(error: &dyn std::fmt::Display) {
    eprintln!("database connection ended: {error}");
}

fn drive<S>(connection: Connection<Socket, S>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            report(&error);
        }
    });
}

/// Forwards every `NOTIFY` as a unit message; the channel closes when the connection ends.
fn drive_notifications<S>(mut connection: Connection<Socket, S>) -> UnboundedReceiver<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (notify, notified) = unbounded_channel::<()>();
    tokio::spawn(async move {
        while let Some(message) = poll_fn(|cx| connection.poll_message(cx)).await {
            match message {
                Ok(AsyncMessage::Notification(_)) => {
                    let _ = notify.send(());
                }
                Ok(_) => {}
                Err(error) => {
                    report(&error);
                    break;
                }
            }
        }
    });
    notified
}

async fn open<T>(config: &Config, tls: T) -> Result<(Client, Connection<Socket, T::Stream>), String>
where
    T: MakeTlsConnect<Socket>,
{
    config.connect(tls).await.map_err(|error| error.to_string())
}

/// Connects with the policy above and drives the connection in the background.
pub async fn connect_with(url: &str, settings: &TlsSettings) -> Result<Client, String> {
    let config: Config = url.parse().map_err(|error| format!("invalid database URL: {error}"))?;
    match tls_connector(url, settings)? {
        Some(tls) => {
            let (client, connection) = open(&config, tls).await?;
            drive(connection);
            Ok(client)
        }
        None => {
            let (client, connection) = open(&config, NoTls).await?;
            drive(connection);
            Ok(client)
        }
    }
}

/// [`connect_with`] using the settings from the environment.
pub async fn connect(url: &str) -> Result<Client, String> {
    connect_with(url, &TlsSettings::from_env()).await
}

/// Like [`connect`], and also reports every notification (`LISTEN` yourself afterwards). Another
/// message arrives per notification; `None` means the connection ended.
pub async fn listen(url: &str) -> Result<(Client, UnboundedReceiver<()>), String> {
    let settings = TlsSettings::from_env();
    let config: Config = url.parse().map_err(|error| format!("invalid database URL: {error}"))?;
    match tls_connector(url, &settings)? {
        Some(tls) => {
            let (client, connection) = open(&config, tls).await?;
            Ok((client, drive_notifications(connection)))
        }
        None => {
            let (client, connection) = open(&config, NoTls).await?;
            Ok((client, drive_notifications(connection)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decide(url: &str, allow_plaintext: bool) -> Result<Mode, String> {
        let config: Config = url.parse().unwrap();
        mode(&config, &TlsSettings { ca_file: None, allow_plaintext })
    }

    #[test]
    fn this_machine_may_use_plaintext_and_defaults_to_tls() {
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            let plain = format!("postgres://u:p@{host}/db?sslmode=disable");
            assert_eq!(decide(&plain, false), Ok(Mode::Plain), "{host}");
            assert_eq!(decide(&format!("postgres://u:p@{host}/db"), false), Ok(Mode::Tls));
        }
        assert_eq!(decide("postgres://u:p@/db?host=/var/run/postgresql", false), Ok(Mode::Tls));
    }

    #[test]
    fn a_remote_host_needs_sslmode_require() {
        let message = decide("postgres://u:p@db.example.com/db", false).unwrap_err();
        assert!(message.contains("sslmode=require"), "{message}");
        assert!(decide("postgres://u:p@203.0.113.7/db?sslmode=disable", false).is_err());
        assert!(decide("postgres://u:p@203.0.113.7/db?sslmode=prefer", false).is_err());
        assert_eq!(decide("postgres://u:p@203.0.113.7/db?sslmode=require", false), Ok(Mode::Tls));
    }

    #[test]
    fn plaintext_to_a_remote_host_needs_an_explicit_override() {
        let url = "postgres://u:p@10.0.0.5/db?sslmode=disable";
        assert_eq!(decide(url, true), Ok(Mode::Plain));
        assert_eq!(decide("postgres://u:p@10.0.0.5/db", true), Ok(Mode::Tls));
    }

    #[test]
    fn a_missing_ca_file_is_an_error_not_a_silent_fallback() {
        let settings =
            TlsSettings { ca_file: Some("/nonexistent/ca.pem".into()), allow_plaintext: false };
        let error = tls_connector("postgres://u:p@localhost/db", &settings).err().unwrap();
        assert!(error.contains("/nonexistent/ca.pem"), "{error}");
    }
}
