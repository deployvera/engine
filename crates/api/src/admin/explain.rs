// SPDX-License-Identifier: FSL-1.1-ALv2
//! Why a deploy failed, in plain words: a table of known messages matched against the release's
//! error and the end of its log. No I/O. Order matters: the specific cause comes before the
//! general symptom (an app that died of memory also "exited before it became healthy").

/// Of the log, only the end is searched: that is where the error is.
const SEARCHED_LINES: usize = 400;
const LINE_CHARS: usize = 300;
const UNKNOWN_LINES: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub struct Explanation {
    pub what: &'static str,
    /// The log line that says so; for an unknown cause the last error lines.
    pub line: Option<String>,
    pub todo: &'static str,
}

/// (needles in lower case, what happened, what to do)
type Rule = (&'static [&'static str], &'static str, &'static str);

const RULES: &[Rule] = &[
    (
        &["interrupted by a controller restart"],
        "Yayın sürerken motor yeniden başladı ve işlem yarıda kaldı.",
        "Kodunda sorun yok. Yeniden yayınla.",
    ),
    (
        &["no space left on device", "enospc", "build refused:", "disk quota exceeded"],
        "Sunucunun diski dolu.",
        "Sunucu sayfasından yer aç (derleme önbelleğini temizle), sonra yeniden yayınla.",
    ),
    (
        &[
            "oomkilled",
            "exit code: 137",
            "exit status: 137",
            "heap out of memory",
            "cannot allocate memory",
            "enomem",
            "resourceexhausted",
        ],
        "Bellek yetmedi.",
        "Ayarları düzenle: bellek sınırını (derlemede öldüyse derleme belleğini) artır, sonra yeniden yayınla.",
    ),
    (
        &["took longer than", "timed out after", "printed more than"],
        "Derleme çok uzun sürdü ya da çok fazla çıktı bastı ve durduruldu.",
        "Derleme komutunun kendiliğinden bittiğinden emin ol (sunucu başlatan ya da soru soran bir komut bitmez), sonra yeniden yayınla.",
    ),
    (
        &[
            GIT,
            "authentication failed",
            "repository not found",
            "couldn't find remote ref",
            "could not find remote branch",
            "could not resolve host",
            "not our ref",
            "the requested url returned error: 403",
        ],
        "Kod indirilemedi: depo ya da dal bulunamadı veya erişim izni yok.",
        "Ayarlardaki depo adresini ve dal adını kontrol et. Depo gizliyse erişim izni (anahtar) gerekir.",
    ),
    (
        &[
            "failed to read dockerfile",
            "dockerfile: no such file",
            "dockerfile: the file does not exist",
            "this repository has no dockerfile",
            "dockerfile does not exist",
        ],
        "Dockerfile bulunamadı.",
        "Dockerfile'ın depoda olduğundan ve ayarlardaki yolunun doğru olduğundan emin ol; yoksa derleme yöntemini Railpack yap.",
    ),
    (
        &[
            "err_pnpm_outdated_lockfile",
            "can only install packages when your package.json",
            "your lockfile needs to be updated",
            "lockfile had changes, but lockfile is frozen",
            "the lockfile would have been modified",
            "poetry.lock is not consistent",
            "pyproject.toml changed significantly",
        ],
        "Kilit dosyası (lock) paket listesiyle uyuşmuyor.",
        "Kendi bilgisayarında paketleri yeniden kur (ör. npm install), değişen kilit dosyasını commit edip gönder, sonra yayınla.",
    ),
    (
        &["no start command", "could not determine how to build"],
        "Uygulamanın nasıl derleneceği ya da başlatılacağı bulunamadı.",
        "Ayarları düzenle ve başlatma komutunu yaz (ör. npm start), ya da depoya Dockerfile ekle.",
    ),
    (
        &[
            "pull access denied",
            "manifest unknown",
            "toomanyrequests",
            "failed to resolve source metadata",
            "pulling ",
            "was cleaned up and cannot be pulled",
        ],
        "Hazır imaj indirilemedi.",
        "İmaj adını ve etiketini kontrol et. Ad doğruysa birkaç dakika sonra yeniden dene.",
    ),
    (
        &["pre-deploy command"],
        "Yayın öncesi komut başarısız oldu.",
        "Komutun çıktısını derleme kaydında oku, komutu ayarlardan düzelt.",
    ),
    (
        &["post-deploy command"],
        "Yayın sonrası komut başarısız oldu.",
        "Komutun çıktısını derleme kaydında oku, komutu ayarlardan düzelt.",
    ),
    (
        &["does not publish port", "eaddrinuse"],
        "Uygulama beklenen portta dinlemiyor.",
        "Ayarlardaki portu uygulamanın gerçekten dinlediği portla aynı yap (uygulama PORT değişkenini okumalı).",
    ),
    (
        &["exited before it became healthy", "the container stopped during"],
        "Uygulama açılır açılmaz kapandı.",
        "Aşağıdaki satıra ve derleme kaydındaki uygulama çıktısına bak; çoğu zaman eksik bir ortam değişkeni ya da yanlış başlatma komutudur.",
    ),
    (
        &["no healthy answer from"],
        "Uygulama açıldı ama sağlık kontrolüne cevap vermedi.",
        "Portun ve sağlık kontrolü yolunun doğru olduğunu, uygulamanın 0.0.0.0 adresinde dinlediğini kontrol et. Yavaş açılıyorsa sağlık süresini artır.",
    ),
    (
        &[
            "npm err",
            "npm error",
            "elifecycle",
            "failed to compile",
            "error ts",
            "syntaxerror",
            "module not found",
            "modulenotfounderror",
            "could not find a version that satisfies",
            "subprocess-exited-with-error",
            "error: failed to solve",
            "did not complete successfully",
        ],
        "Derleme sırasında bir komut hata verdi (paket kurulumu ya da derleme betiği).",
        "Aşağıdaki satırdaki hatayı kodda düzeltip gönder. Kodda sorun yoksa önbelleksiz yayınlamayı dene.",
    ),
];

/// Marks the rule about fetching the code.
const GIT: &str = "could not read username";
/// Needles that a healthy log may hold too (layers being pulled, a network retry): they count
/// only in the release's own reason.
const REASON_ONLY: [&str; 4] =
    ["pulling ", "took longer than", "timed out after", "printed more than"];

/// Words that mark a line worth showing when no rule matches.
const ERRORISH: [&str; 5] = ["error", "fatal", "failed", "exception", "panic"];

fn clip(line: &str) -> String {
    line.trim().chars().take(LINE_CHARS).collect()
}

/// Symptoms the engine reports itself: the application's own output says more than they do.
const SYMPTOMS: [&str; 3] =
    ["exited before it became healthy", "no healthy answer from", "the container stopped during"];

pub fn explain(error: Option<&str>, log: &str) -> Explanation {
    let lines: Vec<&str> = log.lines().filter(|line| !line.trim().is_empty()).collect();
    let tail = &lines[lines.len().saturating_sub(SEARCHED_LINES)..];
    let error = error.unwrap_or("").to_ascii_lowercase();
    // The newest matching line, not the engine's own closing `ERROR:` line when another says more.
    let found = |needles: &[&str]| {
        let hit = |line: &&&str| {
            let line = line.to_ascii_lowercase();
            needles.iter().any(|needle| line.contains(needle))
        };
        tail.iter()
            .rev()
            .filter(|line| !line.starts_with("ERROR: "))
            .find(hit)
            .or_else(|| tail.iter().rev().find(hit))
            .map(|line| clip(line))
    };
    for (needles, what, todo) in RULES {
        // An application or a package manager says "authentication failed" too: these are about
        // the code only when git itself failed.
        if needles.contains(&GIT) && !(error.starts_with("git ") || error.contains("repository")) {
            continue;
        }
        let in_log: Vec<&str> =
            needles.iter().copied().filter(|n| !REASON_ONLY.contains(n)).collect();
        let line = found(&in_log);
        if line.is_none() && !needles.iter().any(|needle| error.contains(needle)) {
            continue;
        }
        let symptom = needles.iter().any(|needle| SYMPTOMS.contains(needle));
        let line = if symptom { last_output(tail).or(line) } else { line };
        return Explanation { what, line: line.or_else(|| Some(clip(&error))), todo };
    }
    let errors: Vec<String> = tail
        .iter()
        .filter(|line| {
            let line = line.to_ascii_lowercase();
            ERRORISH.iter().any(|word| line.contains(word))
        })
        .map(|line| clip(line))
        .collect();
    let shown =
        if errors.is_empty() { tail.iter().map(|line| clip(line)).collect() } else { errors };
    let shown = shown[shown.len().saturating_sub(UNKNOWN_LINES)..].join("\n");
    Explanation {
        what: "Nedenini otomatik çıkaramadım.",
        line: (!shown.is_empty()).then_some(shown),
        todo: "Aşağıdaki son satırlara bak; yetmezse derleme kaydının tamamını oku.",
    }
}

/// The application's last words: an error line of its output, else its last line.
fn last_output(tail: &[&str]) -> Option<String> {
    let start = tail.iter().rposition(|line| *line == "--- container output ---")? + 1;
    let output: Vec<&str> = tail[start..]
        .iter()
        .copied()
        .take_while(|line| *line != "--- end of container output ---")
        .collect();
    output
        .iter()
        .rev()
        .find(|line| {
            let line = line.to_ascii_lowercase();
            ERRORISH.iter().any(|word| line.contains(word))
        })
        .or_else(|| output.last())
        .map(|line| clip(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn what(error: &str, log: &str) -> &'static str {
        explain(Some(error), &format!("{log}\nERROR: {error}\n")).what
    }

    #[test]
    fn realistic_logs_get_their_cause() {
        let build = "docker buildx build failed: exit status: 1";
        let exited = "the container exited before it became healthy";
        for (error, log, expected) in [
            (
                build,
                "#12 41.2 FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory",
                "Bellek",
            ),
            (
                build,
                "#9 ERROR: process \"/bin/sh -c npm run build\" did not complete successfully: exit code: 137",
                "Bellek",
            ),
            (build, "#8 12.1 npm error code ENOSPC\n#8 12.1 npm error syscall write", "diski"),
            (
                "build refused: 3.0 GiB free on the Docker root, below the 15.0 GiB floor",
                "",
                "diski",
            ),
            (
                "git fetch failed: exit status: 128",
                "remote: Repository not found.\nfatal: repository 'https://github.com/a/b/' not found",
                "Kod indirilemedi",
            ),
            (
                "git fetch failed: exit status: 128",
                "fatal: couldn't find remote ref mian",
                "Kod indirilemedi",
            ),
            (
                "git fetch failed: exit status: 128",
                "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
                "Kod indirilemedi",
            ),
            (
                build,
                "ERROR: failed to solve: failed to read dockerfile: open Dockerfile: no such file or directory",
                "Dockerfile",
            ),
            (
                build,
                "#10 1.9 npm error `npm ci` can only install packages when your package.json and package-lock.json or npm-shrinkwrap.json are in sync.",
                "Kilit",
            ),
            (
                build,
                " ERR_PNPM_OUTDATED_LOCKFILE  Cannot install with \"frozen-lockfile\"",
                "Kilit",
            ),
            (
                "railpack prepare failed: exit status: 1",
                "  Railpack could not determine how to build the app.",
                "nasıl derleneceği",
            ),
            (exited, "No start command detected. Specify a start command:", "nasıl derleneceği"),
            ("pulling nginx:nope: manifest unknown", "", "imaj"),
            (
                build,
                "#11 8.3 src/a.ts(3,1): error TS2304: Cannot find name 'x'.\n#11 ERROR: did not complete successfully: exit code: 2",
                "bir komut",
            ),
            (
                build,
                "#7 4.0 ERROR: Could not find a version that satisfies the requirement flsk==1",
                "bir komut",
            ),
            ("the build took longer than 1800 s and was stopped", "#5 CACHED", "uzun"),
            (
                exited,
                "--- container output ---\nError: DATABASE_URL is required\n--- end of container output ---",
                "kapandı",
            ),
            (
                exited,
                "--- container output ---\nError: listen EADDRINUSE: address already in use :::3000",
                "port",
            ),
            ("the container does not publish port 8080: is the workload's port right?", "", "port"),
            ("no healthy answer from GET / within 60 s", "", "sağlık"),
            ("the pre-deploy command exited with code 1", "", "öncesi"),
        ] {
            let got = what(error, log);
            assert!(got.contains(expected), "{error} / {log} -> {got}");
        }
    }

    #[test]
    fn the_line_shown_is_the_applications_and_an_unknown_cause_says_so() {
        let exited = "the container exited before it became healthy";
        let log = "started engine-a-r2\n--- container output ---\nbooting\nError: DATABASE_URL is required\n    at x.js\n--- end of container output ---";
        let got = explain(Some(exited), log);
        assert_eq!(got.line.as_deref(), Some("Error: DATABASE_URL is required"));

        let got = explain(
            Some("something odd"),
            "step 1\nfatal: odd thing\nstep 2\nERROR: something odd",
        );
        assert!(got.what.contains("çıkaramadım"));
        assert_eq!(got.line.as_deref(), Some("fatal: odd thing\nERROR: something odd"));
        // A database refusing the app is no git problem.
        let denied = "--- container output ---\nFATAL: password authentication failed for user";
        assert!(what(exited, denied).contains("kapandı"));
        // A layer being pulled in a failed build is no pull failure.
        assert!(what("boom", "#3 pulling fs layer").contains("çıkaramadım"));
        assert_eq!(explain(None, "").line, None);
    }
}
