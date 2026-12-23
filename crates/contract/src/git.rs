// SPDX-License-Identifier: FSL-1.1-ALv2
//! Stored access to private repositories (contract 28): per workload one SSH deploy key the engine
//! made and one access token. Both are sealed for their workload and never leave this crate except
//! as a [`Credential`] for a clone.

use crate::secret;
use crate::store::Error;
use base64::{Engine, engine::general_purpose::STANDARD, engine::general_purpose::STANDARD_NO_PAD};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};
use tokio_postgres::Client;

/// Host keys of the public forges, from their own pages (read on 2026-12-23):
/// `https://api.github.com/meta`, `https://docs.gitlab.com/user/gitlab_com/`,
/// `https://bitbucket.org/site/ssh`.
const KNOWN_HOSTS: [(&str, [&str; 2]); 3] = [
    (
        "github.com",
        [
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl",
            "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBEmKSENjQEezOmxkZMy7opKgwFB9nkt5YRrYMjNuG5N87uRgg6CLrbo5wAdT/y6v0mKV0U2w0WZ2YB/++Tpockg=",
        ],
    ),
    (
        "gitlab.com",
        [
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAfuCHKVTjquxvt6CM6tdG4SLp1Btn/nOeHHE5UOzRdf",
            "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBFSMqzJeV9rUzU4kWitGjeR4PWSa29SPqJ1fVkhtj3Hw9xjLVXVYrU9QlYWrOLXBpQ6KWjbjTDTdDkoohFzgbEY=",
        ],
    ),
    (
        "bitbucket.org",
        [
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIazEu89wgQZ4bqs3d63QSMzYVa0MuJ2e2gKTKqu+UUO",
            "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBPIQmuzMBuKdWeF4+a2sjSSpBK0iqitSQ+5BM9KhpexuGt20JpTVM7u5BDZngncgrqDMbWdxMWWOGtZ9UgbqgZE=",
        ],
    ),
];
const HOST_KEY_TYPES: [&str; 5] =
    ["ssh-ed25519", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521", "ssh-rsa"];
const MAX_HOST_KEY: usize = 2048;

/// What a clone needs. No `Debug`: it holds secrets.
#[derive(Clone)]
pub enum Credential {
    /// An access token, for https only.
    Token(String),
    Ssh {
        /// OpenSSH private key file.
        private_key: String,
        /// `type base64` lines the server may answer with. Empty: nobody confirmed
        /// one yet, and the clone is refused.
        host_keys: Vec<String>,
    },
}

/// Which of the two kinds of access a repository address uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Ssh,
    Token,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Ssh => "ssh",
            Kind::Token => "token",
        }
    }

    pub fn of_url(url: &str) -> Kind {
        if url.starts_with("ssh://") { Kind::Ssh } else { Kind::Token }
    }

    fn sealed_as(self) -> String {
        format!("git_access.{}", self.name())
    }
}

/// Stored access, without its secret.
#[derive(Debug, Clone, Default)]
pub struct Stored {
    pub public_key: Option<String>,
    /// The other host (`host:port`) and its key the operator confirmed.
    pub host_key: Option<(String, String)>,
    /// The `host:port` the stored token is for.
    pub token_host: Option<String>,
}

fn need_key() -> Result<(), Error> {
    if secret::enabled() {
        return Ok(());
    }
    Err(Error::Data("ENGINE_SECRET_KEY_FILE is not set: repository access is not stored".into()))
}

/// The host keys the engine knows by itself for `host:port`.
pub fn known_host_keys(host: &str) -> &'static [&'static str] {
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    KNOWN_HOSTS.iter().find(|(known, _)| *known == name).map_or(&[], |(_, keys)| keys)
}

/// `type base64`, the type one we know, the base64 naming the same type. Anything else could add a
/// line or a marker to the `known_hosts` file.
pub fn valid_host_key(key: &str) -> bool {
    let Some((kind, data)) = key.split_once(' ') else { return false };
    let Ok(blob) = STANDARD.decode(data) else { return false };
    key.len() <= MAX_HOST_KEY
        && HOST_KEY_TYPES.contains(&kind)
        && blob.get(4..4 + kind.len()) == Some(kind.as_bytes())
}

/// `SHA256:...` as `ssh-keygen -l` prints it.
pub fn fingerprint(key: &str) -> Option<String> {
    let blob = STANDARD.decode(key.split(' ').nth(1)?).ok()?;
    Some(format!("SHA256:{}", STANDARD_NO_PAD.encode(digest(&SHA256, &blob))))
}

/// A new ed25519 key pair: the OpenSSH private key file and the public line.
fn generate(comment: &str) -> Result<(String, String), Error> {
    let unusable = |_| Error::Data("no randomness for a key".into());
    let (mut seed, mut check) = ([0u8; 32], [0u8; 4]);
    let random = SystemRandom::new();
    random.fill(&mut seed).map_err(unusable)?;
    random.fill(&mut check).map_err(unusable)?;
    let pair = Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|_| Error::Data("the new key is unusable".into()))?;
    Ok(openssh(&seed, pair.public_key().as_ref(), check, comment))
}

/// The `openssh-key-v1` file (OpenSSH's `PROTOCOL.key`), not encrypted, and the public line.
fn openssh(seed: &[u8; 32], public: &[u8], check: [u8; 4], comment: &str) -> (String, String) {
    const KIND: &str = "ssh-ed25519";
    fn string(out: &mut Vec<u8>, value: &[u8]) {
        out.extend((value.len() as u32).to_be_bytes());
        out.extend(value);
    }
    let mut blob = Vec::new();
    string(&mut blob, KIND.as_bytes());
    string(&mut blob, public);

    let mut inner = [check, check].concat();
    string(&mut inner, KIND.as_bytes());
    string(&mut inner, public);
    string(&mut inner, &[seed.as_slice(), public].concat());
    string(&mut inner, comment.as_bytes());
    let padding = (8 - inner.len() % 8) % 8;
    inner.extend((1..=padding).map(|byte| byte as u8));

    let mut file = b"openssh-key-v1\0".to_vec();
    for part in ["none", "none", ""] {
        string(&mut file, part.as_bytes()); // cipher, key derivation, its options
    }
    file.extend(1u32.to_be_bytes());
    string(&mut file, &blob);
    string(&mut file, &inner);

    let text = STANDARD.encode(file);
    let lines: String = text
        .as_bytes()
        .chunks(70)
        .map(|line| format!("{}\n", String::from_utf8_lossy(line)))
        .collect();
    (
        format!("-----BEGIN OPENSSH PRIVATE KEY-----\n{lines}-----END OPENSSH PRIVATE KEY-----\n"),
        format!("{KIND} {} {comment}", STANDARD.encode(blob)),
    )
}

/// Makes a new deploy key, replacing the old one, and returns its public line. A confirmed host key
/// is kept.
pub async fn create_key(client: &Client, workload: &str) -> Result<String, Error> {
    need_key()?;
    let (private, public) = generate(&format!("engine-{workload}"))?;
    let sealed = secret::seal(workload, &Kind::Ssh.sealed_as(), &private).map_err(Error::Data)?;
    client
        .execute(
            "INSERT INTO engine.git_access (workload_id, kind, secret, public_key)
             VALUES ($1, 'ssh', $2, $3)
             ON CONFLICT (workload_id, kind) DO UPDATE
             SET secret = EXCLUDED.secret, public_key = EXCLUDED.public_key, created_at = now()",
            &[&workload, &sealed, &public],
        )
        .await?;
    Ok(public)
}

/// Keeps `token` for `host` (`host:port`) and no other.
pub async fn set_token(
    client: &Client,
    workload: &str,
    host: &str,
    token: &str,
) -> Result<(), Error> {
    need_key()?;
    let sealed = secret::seal(workload, &Kind::Token.sealed_as(), token).map_err(Error::Data)?;
    client
        .execute(
            "INSERT INTO engine.git_access (workload_id, kind, secret, host)
             VALUES ($1, 'token', $2, $3)
             ON CONFLICT (workload_id, kind) DO UPDATE
             SET secret = EXCLUDED.secret, host = EXCLUDED.host, created_at = now()",
            &[&workload, &sealed, &host],
        )
        .await?;
    Ok(())
}

/// Remembers the key of `host` the operator confirmed. False without a deploy key.
pub async fn trust_host(
    client: &Client,
    workload: &str,
    host: &str,
    key: &str,
) -> Result<bool, Error> {
    let changed = client
        .execute(
            "UPDATE engine.git_access SET host = $2, host_key = $3
             WHERE workload_id = $1 AND kind = 'ssh'",
            &[&workload, &host, &key],
        )
        .await?;
    Ok(changed > 0)
}

pub async fn remove(client: &Client, workload: &str, kind: Kind) -> Result<bool, Error> {
    let sql = "DELETE FROM engine.git_access WHERE workload_id = $1 AND kind = $2";
    Ok(client.execute(sql, &[&workload, &kind.name()]).await? > 0)
}

pub async fn stored(client: &Client, workload: &str) -> Result<Stored, Error> {
    let sql = "SELECT kind, public_key, host, host_key FROM engine.git_access
               WHERE workload_id = $1";
    let mut found = Stored::default();
    for row in client.query(sql, &[&workload]).await? {
        let host: Option<String> = row.get(2);
        if row.get::<_, &str>(0) == "ssh" {
            found.public_key = row.get(1);
            found.host_key = host.zip(row.get(3));
        } else {
            found.token_host = host;
        }
    }
    Ok(found)
}

/// The stored access of `workload` that fits a repository on `host` (`host:port`), if any. A token
/// of another host is not returned, so changing the address never sends it elsewhere.
pub async fn credential(
    client: &Client,
    workload: &str,
    kind: Kind,
    host: &str,
) -> Result<Option<Credential>, Error> {
    let sql = "SELECT secret, host, host_key FROM engine.git_access
               WHERE workload_id = $1 AND kind = $2";
    let Some(row) = client.query_opt(sql, &[&workload, &kind.name()]).await? else {
        return Ok(None);
    };
    let same_host = row.get::<_, Option<&str>>(1) == Some(host);
    if kind == Kind::Token && !same_host {
        return Ok(None);
    }
    let value = secret::open(workload, &kind.sealed_as(), row.get(0)).map_err(Error::Data)?;
    if kind == Kind::Token {
        return Ok(Some(Credential::Token(value)));
    }
    let known: Vec<String> = known_host_keys(host).iter().map(|key| (*key).to_owned()).collect();
    let confirmed: Option<String> = if same_host { row.get(2) } else { None };
    let host_keys = if known.is_empty() { confirmed.into_iter().collect() } else { known };
    Ok(Some(Credential::Ssh { private_key: value, host_keys }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_keys_are_valid_and_match_the_published_fingerprints() {
        for (_, keys) in KNOWN_HOSTS {
            assert!(keys.iter().all(|key| valid_host_key(key)));
        }
        let print = |host| fingerprint(known_host_keys(host)[0]).unwrap();
        assert_eq!(print("github.com:22"), "SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU");
        assert_eq!(print("gitlab.com:22"), "SHA256:eUXGGm1YGsMAS7vkcx6JOJdOGHPem5gQp4taiCfCLB8");
        for other in ["evilgithub.com:22", "github.com.evil.example:22", "git.example.com:22"] {
            assert!(known_host_keys(other).is_empty(), "{other}");
        }
    }

    #[test]
    fn a_host_key_cannot_carry_another_line_or_marker() {
        let good = known_host_keys("github.com:22")[0];
        for bad in [
            "",
            "ssh-ed25519",
            "ssh-ed25519 ",
            "@cert-authority ssh-ed25519 AAAA",
            "ssh-dss AAAAB3NzaC1kc3M=",
            &format!("{good} comment"),
            &format!("{good}\n* {good}"),
            &good.replace("ssh-ed25519 ", "ssh-rsa "),
        ] {
            assert!(!valid_host_key(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_generated_key_is_an_openssh_file_and_never_the_same() {
        let (private, public) = generate("engine-app").unwrap();
        assert_ne!(private, generate("engine-app").unwrap().0);
        assert!(public.starts_with("ssh-ed25519 AAAA") && public.ends_with(" engine-app"));
        let body: String = private.lines().filter(|line| !line.starts_with('-')).collect();
        let file = STANDARD.decode(body).unwrap();
        assert!(file.starts_with(b"openssh-key-v1\0"));
        let blob = STANDARD.decode(public.split(' ').nth(1).unwrap()).unwrap();
        assert!(file.windows(blob.len()).any(|window| window == blob));

        // OpenSSH itself reads it, where it is installed.
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("engine-ssh-key-{}", std::process::id()));
        std::fs::write(&path, &private).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let read = std::process::Command::new("ssh-keygen").arg("-y").arg("-f").arg(&path).output();
        std::fs::remove_file(&path).unwrap();
        match read {
            Ok(output) => {
                assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
                assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), public);
            }
            Err(_) => eprintln!("no ssh-keygen, skipped"),
        }
    }

    #[test]
    fn the_scheme_picks_the_kind() {
        assert_eq!(Kind::of_url("ssh://git@github.com/a/b.git"), Kind::Ssh);
        assert_eq!(Kind::of_url("https://github.com/a/b.git"), Kind::Token);
    }
}
