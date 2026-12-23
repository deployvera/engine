// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Alan adları" on a workload page: does each stored host point at this server, and which
//! certificate does our edge serve for it.
//!
//! The DNS answer is only compared, never connected to: the certificate is read with a TLS
//! handshake to the one address the operator configured (`ENGINE_EDGE_PROBE`, by default the first
//! of `ENGINE_PUBLIC_ADDRESSES` on port 443), with the host as SNI. A handshake was chosen over
//! reading Caddy because Caddy's admin API does not report certificates and behind a front proxy
//! the certificate is not Caddy's at all. Only hosts stored on the workload are asked for.

use super::lock;
use super::pages::{csrf_field, esc};
use super::ui::{card, dot};
use super::verify::utc_text;
use contract::model::Workload;
use futures_util::future::join_all;
use std::collections::HashMap;
use std::fmt::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::WebPkiServerVerifier;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
    crypto,
};
use x509_cert::der::Decode;

const MAX_HOSTS: usize = 10;
const TIMEOUT: Duration = Duration::from_secs(2);
const TLS_TIMEOUT: Duration = Duration::from_secs(4);
const KEPT: Duration = Duration::from_secs(60);
/// A certificate this close to its end is named; Caddy renews well before it.
const SOON: i64 = 14 * 86400;

/// `None`: the lookup failed or took too long.
type Answer = Option<Vec<IpAddr>>;

#[derive(Debug, Clone, PartialEq)]
struct Cert {
    issuer: String,
    not_after: i64,
    /// What a browser would refuse it for.
    problem: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
enum Probe {
    /// Not asked: nothing configured, or the name does not lead here.
    Skipped,
    Failed,
    Served(Cert),
}

#[derive(Debug, Clone, PartialEq)]
struct Check {
    answer: Answer,
    probe: Probe,
}

#[derive(Debug, PartialEq)]
enum State {
    Here,
    /// Every address is one of Cloudflare's proxy.
    Proxied,
    /// Some addresses are ours, some are not: part of the visitors go elsewhere.
    Partly,
    Elsewhere,
    Missing,
    /// This server's addresses are not configured.
    Unknown,
}

/// Cloudflare's proxy ranges, from https://www.cloudflare.com/ips-v4 and /ips-v6 (read
/// 2026-12-23).
const CLOUDFLARE_V4: [(Ipv4Addr, u32); 15] = [
    (Ipv4Addr::new(173, 245, 48, 0), 20),
    (Ipv4Addr::new(103, 21, 244, 0), 22),
    (Ipv4Addr::new(103, 22, 200, 0), 22),
    (Ipv4Addr::new(103, 31, 4, 0), 22),
    (Ipv4Addr::new(141, 101, 64, 0), 18),
    (Ipv4Addr::new(108, 162, 192, 0), 18),
    (Ipv4Addr::new(190, 93, 240, 0), 20),
    (Ipv4Addr::new(188, 114, 96, 0), 20),
    (Ipv4Addr::new(197, 234, 240, 0), 22),
    (Ipv4Addr::new(198, 41, 128, 0), 17),
    (Ipv4Addr::new(162, 158, 0, 0), 15),
    (Ipv4Addr::new(104, 16, 0, 0), 13),
    (Ipv4Addr::new(104, 24, 0, 0), 14),
    (Ipv4Addr::new(172, 64, 0, 0), 13),
    (Ipv4Addr::new(131, 0, 72, 0), 22),
];
const CLOUDFLARE_V6: [(u128, u32); 7] = [
    (0x2400_cb00 << 96, 32),
    (0x2606_4700 << 96, 32),
    (0x2803_f800 << 96, 32),
    (0x2405_b500 << 96, 32),
    (0x2405_8100 << 96, 32),
    (0x2a06_98c0 << 96, 29),
    (0x2c0f_f248 << 96, 32),
];

fn cloudflare(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(a) => CLOUDFLARE_V4
            .iter()
            .any(|(net, bits)| (a.to_bits() ^ net.to_bits()) >> (32 - bits) == 0),
        IpAddr::V6(a) => CLOUDFLARE_V6
            .iter()
            .any(|(net, bits)| (Ipv6Addr::to_bits(*a) ^ net) >> (128 - bits) == 0),
    }
}

fn judge(answer: &Answer, ours: &[IpAddr]) -> State {
    let Some(found) = answer else { return State::Missing };
    let here = found.iter().filter(|a| ours.contains(a)).count();
    if here == found.len() {
        State::Here
    } else if found.iter().all(cloudflare) {
        State::Proxied
    } else if ours.is_empty() {
        State::Unknown
    } else if here > 0 {
        State::Partly
    } else {
        State::Elsewhere
    }
}

#[derive(Default, Clone)]
struct Config {
    public: Vec<IpAddr>,
    probe: Option<SocketAddr>,
}

impl Config {
    fn parse(public: &str, probe: Option<&str>) -> Self {
        let public: Vec<IpAddr> = public
            .split(',')
            .filter(|text| !text.trim().is_empty())
            .filter_map(|text| {
                let parsed = text.trim().parse().ok();
                if parsed.is_none() {
                    eprintln!("ENGINE_PUBLIC_ADDRESSES: {text:?} is not an IP address");
                }
                parsed
            })
            .collect();
        let probe = match probe {
            Some(text) => {
                let parsed = text.parse().ok();
                if parsed.is_none() {
                    eprintln!("ENGINE_EDGE_PROBE must be an address and port");
                }
                parsed
            }
            None => public
                .iter()
                .find(|a| a.is_ipv4())
                .or(public.first())
                .map(|a| SocketAddr::new(*a, 443)),
        };
        Self { public, probe }
    }
}

#[derive(Default)]
pub struct Dns {
    config: Config,
    kept: Mutex<HashMap<String, (Instant, Check)>>,
}

async fn resolve(host: &str) -> Answer {
    let found = tokio::time::timeout(TIMEOUT, tokio::net::lookup_host((host, 443))).await;
    let mut addresses: Vec<IpAddr> = found.ok()?.ok()?.map(|address| address.ip()).collect();
    addresses.sort();
    addresses.dedup();
    (!addresses.is_empty()).then_some(addresses)
}

/// Lets every handshake through and remembers what a real check would have said, so that a wrong
/// certificate can still be described. Nothing is sent over the connection.
#[derive(Debug)]
struct Watch {
    real: Arc<WebPkiServerVerifier>,
    problem: Mutex<Option<&'static str>>,
}

impl ServerCertVerifier for Watch {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let checked =
            self.real.verify_server_cert(end_entity, intermediates, server_name, ocsp, now);
        if let Err(error) = checked {
            *lock(&self.problem) = Some(match error {
                Error::InvalidCertificate(
                    CertificateError::Expired | CertificateError::ExpiredContext { .. },
                ) => "süresi dolmuş",
                Error::InvalidCertificate(
                    CertificateError::NotValidForName
                    | CertificateError::NotValidForNameContext { .. },
                ) => "başka bir alan adı için verilmiş",
                Error::InvalidCertificate(CertificateError::UnknownIssuer) => {
                    "tarayıcıların tanımadığı bir kurum vermiş"
                }
                _ => "tarayıcılar kabul etmiyor",
            });
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.real.verify_tls12_signature(message, cert, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.real.verify_tls13_signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.real.supported_verify_schemes()
    }
}

/// The organisation of `CN=R11,O=Let's Encrypt,C=US`, else the whole name.
fn organisation(name: &str) -> String {
    name.split(',').find_map(|part| part.strip_prefix("O=")).unwrap_or(name).replace('\\', "")
}

async fn handshake(edge: SocketAddr, host: &str) -> Option<Cert> {
    // Deprecated only for lacking post-quantum key exchange (see contract's tls.rs).
    #[allow(deprecated)]
    let provider = Arc::new(crypto::ring::default_provider());
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let real = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .ok()?;
    let watch = Arc::new(Watch { real, problem: Mutex::default() });
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(watch.clone())
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_owned()).ok()?;
    let stream = tokio::net::TcpStream::connect(edge).await.ok()?;
    let tls = TlsConnector::from(Arc::new(config)).connect(name, stream).await.ok()?;
    let der = tls.get_ref().1.peer_certificates()?.first()?;
    let parsed = x509_cert::Certificate::from_der(der).ok()?.tbs_certificate;
    let not_after = parsed.validity.not_after.to_unix_duration().as_secs();
    Some(Cert {
        issuer: organisation(&parsed.issuer.to_string()),
        not_after: i64::try_from(not_after).ok()?,
        problem: *lock(&watch.problem),
    })
}

/// The workload's own hosts and the routed ones of a Compose file.
pub fn hosts_of(w: &Workload) -> Vec<String> {
    let routed = w.spec.compose.as_ref().map(|compose| compose.hosts()).unwrap_or_default();
    let mut hosts: Vec<String> = Vec::new();
    for host in w.hosts.iter().chain(&routed) {
        if !hosts.contains(host) {
            hosts.push(host.clone());
        }
    }
    hosts
}

impl Dns {
    pub fn from_env() -> Self {
        let public = std::env::var("ENGINE_PUBLIC_ADDRESSES").unwrap_or_default();
        let probe = std::env::var("ENGINE_EDGE_PROBE").ok();
        Self { config: Config::parse(&public, probe.as_deref()), kept: Mutex::default() }
    }

    async fn check(&self, host: &str) -> Check {
        // A wildcard name cannot be looked up.
        if host.starts_with("*.") {
            return Check { answer: None, probe: Probe::Skipped };
        }
        if let Some((at, check)) = lock(&self.kept).get(host)
            && at.elapsed() < KEPT
        {
            return check.clone();
        }
        let answer = resolve(host).await;
        let state = judge(&answer, &self.config.public);
        // A name that leads elsewhere is not asked for: the handshake would make Caddy try to get
        // a certificate it cannot get, and certificate authorities count those failures.
        let leads_here = matches!(state, State::Here | State::Proxied);
        let probe = match self.config.probe {
            Some(edge) if leads_here => {
                match tokio::time::timeout(TLS_TIMEOUT, handshake(edge, host)).await {
                    Ok(Some(cert)) => Probe::Served(cert),
                    _ => Probe::Failed,
                }
            }
            _ => Probe::Skipped,
        };
        let check = Check { answer, probe };
        let mut kept = lock(&self.kept);
        kept.retain(|_, (at, _)| at.elapsed() < KEPT);
        kept.insert(host.to_owned(), (Instant::now(), check.clone()));
        check
    }

    /// "Yeniden kontrol et": the next look asks again.
    pub fn forget(&self, hosts: &[String]) {
        lock(&self.kept).retain(|host, _| !hosts.contains(host));
    }

    /// The card, or nothing for a workload without a host.
    pub async fn card(&self, w: &Workload, csrf: &str, now: i64) -> String {
        let hosts = hosts_of(w);
        let checks = join_all(hosts.iter().take(MAX_HOSTS).map(|host| self.check(host))).await;
        render(&hosts, &checks, &self.config.public, &w.id, csrf, now)
    }
}

/// One value to type into the DNS panel, selectable without the script and copyable with it.
fn copyable(label: &str, value: &str) -> String {
    format!(
        "<label>{label}<span class=\"copy\"><input readonly class=\"mono\" value=\"{0}\">\
         <button type=\"button\" data-copy>Kopyala</button></span></label>",
        esc(value)
    )
}

/// What to do at the DNS provider so that `host` leads here.
fn instructions(host: &str, found: &Answer, ours: &[IpAddr]) -> String {
    let mut out = String::from(
        "<p>Alan adını aldığın yerin DNS panelinde şu kaydı oluştur (varsa aynı addaki diğer A, \
         AAAA ve CNAME kayıtlarını sil):</p>",
    );
    let v6 = ours.iter().find(|a| a.is_ipv6());
    for (kind, address) in [("A", ours.iter().find(|a| a.is_ipv4())), ("AAAA", v6)].into_iter() {
        if let Some(address) = address {
            let _ = write!(
                out,
                "<div class=\"record\"><p>Tür: <b>{kind}</b></p>{}{}</div>",
                copyable("Ad", host),
                copyable("Değer", &address.to_string())
            );
        }
    }
    if v6.is_none() && found.as_ref().is_some_and(|f| f.iter().any(IpAddr::is_ipv6)) {
        out.push_str("<p>Bu addaki <b>AAAA</b> kaydını sil: bu sunucunun IPv6 adresi yok.</p>");
    }
    out.push_str(
        "<p class=\"hint\">Bazı paneller ada yalnız baş kısmını ister (kök alan adı için @). \
         Değişikliğin görünmesi birkaç dakikayı, bazen birkaç saati bulur.</p>",
    );
    out
}

fn certificate(probe: &Probe, state: &State, now: i64) -> String {
    let line = |class: &str, text: String| format!("<p class=\"cert\">{}</p>", dot(class, &text));
    let proxy = if *state == State::Proxied {
        "<p class=\"hint\">Ziyaretçi Cloudflare'in sertifikasını görür; bu, Cloudflare ile bu \
         sunucu arasındaki sertifika.</p>"
    } else {
        ""
    };
    match probe {
        Probe::Skipped => String::new(),
        Probe::Failed => line(
            "warn",
            "Sertifika henüz yok. Yeni alan adında alınması bir dakika sürebilir; sonra yeniden \
             kontrol et."
                .into(),
        ),
        Probe::Served(cert) => {
            let day = utc_text(cert.not_after).chars().take(10).collect::<String>();
            let about = format!("veren: {}, bitiş: {day}", cert.issuer);
            let shown = match cert.problem {
                Some(problem) => line("bad", format!("Sertifika geçersiz: {problem} ({about})")),
                None if cert.not_after - now < SOON => {
                    line("warn", format!("Sertifika yakında bitiyor ({about})"))
                }
                None => line("ok", format!("Sertifika geçerli ({about})")),
            };
            shown + proxy
        }
    }
}

fn render(
    hosts: &[String],
    checks: &[Check],
    ours: &[IpAddr],
    id: &str,
    csrf: &str,
    now: i64,
) -> String {
    if hosts.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for (host, check) in hosts.iter().zip(checks) {
        let wildcard = host.starts_with("*.");
        let state = judge(&check.answer, ours);
        let (class, word) = match state {
            _ if wildcard => ("mute", "Joker alan adı: kontrol edilemez"),
            State::Here => ("ok", "Bu sunucuya bakıyor"),
            State::Proxied => ("ok", "Cloudflare arkasında"),
            State::Partly => ("warn", "Kayıtların bir kısmı başka yere bakıyor"),
            State::Elsewhere => ("bad", "Başka bir sunucuya bakıyor"),
            State::Missing => ("bad", "DNS kaydı bulunamadı"),
            State::Unknown => ("mute", "Karşılaştırılamadı"),
        };
        let addresses = check.answer.iter().flatten().map(IpAddr::to_string);
        let _ = write!(
            out,
            "<div class=\"domain\"><p><b class=\"mono\">{}</b> {}</p><p class=\"hint mono\">{}</p>",
            esc(host),
            dot(class, word),
            esc(&addresses.collect::<Vec<_>>().join(", "))
        );
        if state == State::Proxied {
            out.push_str(
                "<p class=\"hint\">Hata değil: trafik Cloudflare'den geçiyor. Cloudflare'deki \
                 kaydın değerinin bu sunucunun adresi olduğundan emin ol; o buradan görülemez.</p>",
            );
        }
        let wrong = matches!(state, State::Partly | State::Elsewhere | State::Missing);
        if wrong && !wildcard && !ours.is_empty() {
            out.push_str(&instructions(host, &check.answer, ours));
        }
        out.push_str(&certificate(&check.probe, &state, now));
        out.push_str("</div>");
    }
    if hosts.len() > checks.len() {
        let _ = write!(
            out,
            "<p class=\"hint\">{} alan adı daha var; yalnız ilk {MAX_HOSTS} tanesi aranır.</p>",
            hosts.len() - checks.len()
        );
    }
    let _ = write!(
        out,
        "<form method=\"post\" action=\"/workloads/{}/rules/recheck\" class=\"act\">{}\
         <button>Yeniden kontrol et</button></form><script src=\"/static/clip.js\" defer></script>",
        esc(id),
        csrf_field(csrf)
    );
    let hint = if ours.is_empty() {
        "Bu sunucunun adresi ayarlı değil (ENGINE_PUBLIC_ADDRESSES); adresler yalnız listelenir."
    } else {
        "DNS bu sunucudan sorulur, yanıt 60 saniye saklanır."
    };
    card("Alan adları", hint, &out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ips(list: &[&str]) -> Vec<IpAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    #[test]
    fn dns_states_tell_ours_cloudflare_and_strangers_apart() {
        let ours = ips(&["203.0.113.7", "2001:db8::7"]);
        let state = |found: &[&str]| judge(&Some(ips(found)), &ours);
        assert_eq!(state(&["203.0.113.7"]), State::Here);
        assert_eq!(state(&["203.0.113.7", "2001:db8::7"]), State::Here);
        assert_eq!(state(&["203.0.113.7", "2001:db8::9"]), State::Partly);
        assert_eq!(state(&["198.51.100.1"]), State::Elsewhere);
        assert_eq!(state(&["104.21.5.1", "2606:4700::1"]), State::Proxied);
        assert_eq!(state(&["104.21.5.1", "198.51.100.1"]), State::Elsewhere);
        assert_eq!(judge(&None, &ours), State::Missing);
        assert_eq!(judge(&Some(ips(&["198.51.100.1"])), &[]), State::Unknown);
        assert!(cloudflare(&"172.71.255.255".parse().unwrap()));
        assert!(!cloudflare(&"172.72.0.0".parse().unwrap()));
    }

    #[test]
    fn the_probe_goes_to_the_configured_address_only() {
        let config = Config::parse("2001:db8::7, 203.0.113.7, nonsense", None);
        assert_eq!(config.public.len(), 2);
        assert_eq!(config.probe, Some("203.0.113.7:443".parse().unwrap()));
        let set = Config::parse("", Some("127.0.0.1:8443"));
        assert_eq!(set.probe, Some("127.0.0.1:8443".parse().unwrap()));
        assert_eq!(Config::parse("", None).probe, None);
    }

    #[test]
    fn a_wrong_name_shows_the_record_to_create_and_a_good_one_its_certificate() {
        assert_eq!(render(&[], &[], &[], "a", "t", 0), "");
        let ours = ips(&["203.0.113.7"]);
        let hosts: Vec<String> = (0..12).map(|i| format!("h{i}.example.com")).collect();
        let missing = Check { answer: None, probe: Probe::Skipped };
        let mut checks = vec![missing; MAX_HOSTS];
        let cert = Cert { issuer: "Let's <b>".into(), not_after: 90 * 86400, problem: None };
        checks[0] = Check { answer: Some(ours.clone()), probe: Probe::Served(cert.clone()) };
        checks[1] =
            Check { answer: Some(ips(&["198.51.100.1", "2001:db8::1"])), probe: Probe::Skipped };
        let html = render(&hosts, &checks, &ours, "a", "t", 0);
        assert!(html.contains("Bu sunucuya bakıyor") && html.contains("Sertifika geçerli"));
        assert!(html.contains("1970-04-01") && html.contains("Let&#39;s &lt;b&gt;"));
        assert!(html.contains("value=\"203.0.113.7\"") && html.contains("data-copy"));
        assert!(html.contains("<b>AAAA</b> kaydını sil"));
        assert!(html.contains("h9.example.com") && !html.contains("h10.example.com"));
        assert!(html.contains("2 alan adı daha") && html.contains("/a/rules/recheck"));
        let old = Cert { problem: Some("süresi dolmuş"), ..cert };
        let shown = certificate(&Probe::Served(old), &State::Here, 0);
        assert!(shown.contains("geçersiz: süresi dolmuş"));
    }

    #[test]
    fn the_issuer_is_the_organisation() {
        assert_eq!(organisation("CN=R11,O=Let's Encrypt,C=US"), "Let's Encrypt");
        assert_eq!(organisation("CN=local"), "CN=local");
    }

    #[tokio::test]
    async fn an_answer_is_reused_until_forgotten_and_a_wildcard_is_not_looked_up() {
        let dns = Dns::default();
        let kept = Check { answer: Some(ips(&["203.0.113.9"])), probe: Probe::Failed };
        lock(&dns.kept).insert("kept.invalid".into(), (Instant::now(), kept.clone()));
        assert_eq!(dns.check("kept.invalid").await, kept);
        assert_eq!(dns.check("*.example.com").await.answer, None);
        assert_eq!(dns.check("127.0.0.1").await.answer, Some(ips(&["127.0.0.1"])));
        dns.forget(&["kept.invalid".into()]);
        assert!(!lock(&dns.kept).contains_key("kept.invalid"));
    }
}
