// SPDX-License-Identifier: FSL-1.1-ALv2
//! Client of the log reader (`ops/app-logs/`): one JSON line over its unix socket, one JSON
//! document back. The API never touches Docker or the log files itself. Messages are for the page.

use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::Semaphore;

/// `engine-api` runs under `MemoryMax=64M`: answers are capped and few are held at once.
const MAX_ANSWER: usize = 2 * 1024 * 1024;
const AT_ONCE: usize = 2;
/// An old day is first fetched from remote storage.
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Reply {
    pub(super) error: Option<String>,
    /// Days with a log, newest first.
    pub days: Vec<Day>,
    /// Set when there are older days: ask again with it.
    pub before: Option<String>,
    /// The day `lines` are from.
    pub day: Option<String>,
    pub lines: Vec<Line>,
    /// `read`: where the next page starts.
    pub cursor: Option<String>,
    /// `tail`: older lines of the day were left out.
    pub cut: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Day {
    pub day: String,
    /// Oldest first.
    pub containers: Vec<Container>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Container {
    pub name: String,
    pub first: Option<String>,
    pub last: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Line {
    pub container: String,
    pub time: String,
    pub stream: Option<String>,
    pub text: String,
}

pub struct AppLogs {
    /// `ENGINE_APP_LOGS_SOCKET`; `None`: the feature is off.
    path: Option<PathBuf>,
    slots: Semaphore,
    timeout: Duration,
}

impl AppLogs {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self { path, slots: Semaphore::new(AT_ONCE), timeout: TIMEOUT }
    }

    pub fn enabled(&self) -> bool {
        self.path.is_some()
    }

    pub async fn ask(&self, request: &Value) -> Result<Reply, &'static str> {
        let path = self.path.as_ref().ok_or("Çalışma kaydı bu kurulumda kapalı.")?;
        let exchange = async {
            let _slot = self.slots.acquire().await.map_err(|_| "Kayıt okuyucu kapalı.")?;
            let unreachable = |error: std::io::Error| {
                eprintln!("admin UI: the log reader: {error}");
                "Kayıt okuyucuya ulaşılamadı."
            };
            let mut stream = UnixStream::connect(path).await.map_err(unreachable)?;
            stream.write_all(format!("{request}\n").as_bytes()).await.map_err(unreachable)?;
            let mut answer = Vec::new();
            let mut capped = stream.take(MAX_ANSWER as u64 + 1);
            capped.read_to_end(&mut answer).await.map_err(unreachable)?;
            if answer.len() > MAX_ANSWER {
                return Err("Kayıt okuyucunun yanıtı çok büyük.");
            }
            // The reader's answer is not echoed: it may hold log text.
            let reply: Reply = serde_json::from_slice(&answer)
                .map_err(|_| "Kayıt okuyucu anlaşılmayan bir yanıt verdi.")?;
            match reply.error.as_deref() {
                None => Ok(reply),
                Some("bad_request") => Err("İstek geçersiz."),
                Some("timeout") => Err("Kayıt okumak çok uzun sürdü."),
                Some("remote") => Err("Eski kayıt uzak depodan alınamadı."),
                Some(_) => Err("Kayıt okunamadı (ayrıntı sunucu günlüğünde)."),
            }
        };
        tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| "Kayıt okuyucu zamanında yanıt vermedi.")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixListener;

    /// A reader that answers every connection with `answer`, or never (`None`).
    fn fake(dir: &std::path::Path, name: &str, answer: Option<Vec<u8>>) -> AppLogs {
        let path = dir.join(name);
        let listener = UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let answer = answer.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    match answer {
                        Some(answer) => {
                            let _ = stream.write_all(&answer).await;
                        }
                        None => std::future::pending().await,
                    }
                });
            }
        });
        AppLogs { path: Some(path), slots: Semaphore::new(1), timeout: Duration::from_millis(500) }
    }

    #[tokio::test]
    async fn answers_garbage_oversize_silence_and_absence_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let ask = |logs: AppLogs| async move { logs.ask(&json!({"action": "tail"})).await };
        let good =
            br#"{"days":[],"day":"2026-12-02","lines":[{"container":"c","time":"t","text":"x"}]}"#;
        let reply = ask(fake(dir.path(), "a", Some(good.to_vec()))).await.unwrap();
        assert_eq!((reply.day.as_deref(), reply.lines.len()), (Some("2026-12-02"), 1));
        for (name, answer, says) in [
            ("b", Some(b"SECRET-LINE".to_vec()), "anlaşılmayan"),
            ("c", Some(vec![b' '; MAX_ANSWER + 10]), "çok büyük"),
            ("d", None, "zamanında"),
            ("e", Some(br#"{"error":"remote"}"#.to_vec()), "uzak depodan"),
            ("f", Some(Vec::new()), "anlaşılmayan"),
        ] {
            let error = ask(fake(dir.path(), name, answer)).await.unwrap_err();
            assert!(error.contains(says) && !error.contains("SECRET"), "{name}: {error}");
        }
        let gone = AppLogs::new(Some(dir.path().join("nothing")));
        assert!(ask(gone).await.unwrap_err().contains("ulaşılamadı"));
        let off = AppLogs::new(None);
        assert!(!off.enabled() && ask(off).await.unwrap_err().contains("kapalı"));
    }

    /// The real reader, started as systemd starts it (the connection as stdin and stdout). Needs
    /// the platform's collector: `APP_LOG_MODULE=/path/to/app_logs.py`; skipped without it.
    #[tokio::test]
    async fn the_client_reads_the_real_reader() {
        let Ok(module) = std::env::var("APP_LOG_MODULE") else {
            eprintln!("APP_LOG_MODULE not set, skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let key = "aaaaaaaaaaaaaaaaaaaa1111";
        let day = dir.path().join("data/2026-12-02").join(key);
        std::fs::create_dir_all(&day).unwrap();
        let line = r#"{"log":"merhaba dünya\n","stream":"stderr","time":"2026-12-02T10:00:00.5Z"}"#;
        std::fs::write(day.join("web-1.jsonl"), format!("{line}\n")).unwrap();
        std::fs::write(day.join("web-1.meta.json"), r#"{"container":"web-1"}"#).unwrap();
        let path = dir.path().join("sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let data = dir.path().join("data");
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../ops/app-logs/engine_app_logs.py");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let out = stream.try_clone().unwrap();
            let status = std::process::Command::new("python3")
                .args(["-I", script])
                .env("APP_LOG_MODULE", module)
                .env("APP_LOG_DIR", data)
                .stdin(std::os::fd::OwnedFd::from(stream))
                .stdout(std::os::fd::OwnedFd::from(out))
                .status();
            assert!(status.unwrap().success());
        });
        let logs = AppLogs::new(Some(path));
        let reply = logs.ask(&json!({"action": "tail", "app": key})).await.unwrap();
        server.join().unwrap();
        assert_eq!(reply.day.as_deref(), Some("2026-12-02"));
        assert_eq!(reply.days[0].containers[0].name, "web-1");
        assert_eq!(reply.lines[0].text, "merhaba dünya");
        assert_eq!(reply.lines[0].stream.as_deref(), Some("stderr"));
    }
}
