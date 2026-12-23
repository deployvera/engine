// SPDX-License-Identifier: FSL-1.1-ALv2
//! Logins for private image registries (contract 32), one per host. The password is always
//! encrypted: without a secret key none is stored. Images of workloads and the `FROM` lines of
//! Dockerfiles are pulled with them. Customers write Dockerfiles, so a login is used for their
//! workloads ([`is_customer`]) only when the operator said so.

use crate::model::is_customer;
use crate::secret;
use crate::store::Error;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use tokio_postgres::Client;

pub const MAX_REGISTRIES: i64 = 20;
pub const DOCKER_HUB: &str = "docker.io";
/// The key of Docker Hub in Docker's configuration.
const DOCKER_HUB_KEY: &str = "https://index.docker.io/v1/";
const PASSWORD: &str = "registry.password";
const MAX_BYTES: usize = 8 * 1024;

/// Never the password.
#[derive(Debug, Clone, Serialize)]
pub struct Registry {
    pub host: String,
    pub username: String,
    pub for_customers: bool,
    pub updated_at: String,
}

/// No `Debug`: it holds the password.
#[derive(Clone)]
pub struct Login {
    pub host: String,
    pub username: String,
    pub password: String,
    pub for_customers: bool,
}

impl Login {
    pub fn serves(&self, workload: &str) -> bool {
        self.for_customers || !is_customer(workload)
    }

    /// The registry as Docker's configuration names it.
    pub fn key(&self) -> &str {
        if self.host == DOCKER_HUB { DOCKER_HUB_KEY } else { &self.host }
    }
}

fn sealed_as(host: &str) -> String {
    format!("registry:{host}")
}

/// What was typed, as the host is stored: lower case, no scheme or slash, one name for Docker Hub.
pub fn clean_host(text: &str) -> String {
    let host = text.trim().to_ascii_lowercase();
    let host = host.strip_prefix("https://").unwrap_or(&host).trim_end_matches('/');
    match host {
        "index.docker.io" | "registry-1.docker.io" | "hub.docker.com" => DOCKER_HUB.into(),
        host => host.into(),
    }
}

/// No message repeats the password.
pub fn check(host: &str, username: &str, password: &str) -> Result<(), String> {
    let (name, port) = host.split_once(':').unwrap_or((host, "443"));
    let label = |part: &str| {
        !part.is_empty()
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    let a_host = name.len() <= 253
        && name.split('.').all(label)
        && (name.contains('.') || host.contains(':'))
        && port.parse::<u16>().is_ok_and(|port| port > 0);
    if !a_host {
        return Err("the registry must be a host name such as ghcr.io, without a path".into());
    }
    // Docker joins the two with a colon.
    let plain = |text: &str| {
        !text.is_empty() && text.len() <= MAX_BYTES && !text.chars().any(char::is_control)
    };
    if !plain(username) || username.contains(':') {
        return Err("the user name must not be empty or contain a colon".into());
    }
    if !plain(password) {
        return Err("the password or token must be one line of at most 8 KiB".into());
    }
    Ok(())
}

pub async fn list(client: &Client) -> Result<Vec<Registry>, Error> {
    let rows = client
        .query(
            "SELECT host, username, for_customers,
                    to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
             FROM engine.registry_credentials WHERE password IS NOT NULL ORDER BY host",
            &[],
        )
        .await?;
    let one = |row: &tokio_postgres::Row| Registry {
        host: row.get(0),
        username: row.get(1),
        for_customers: row.get(2),
        updated_at: row.get(3),
    };
    Ok(rows.iter().map(one).collect())
}

/// Adds or replaces the login of a host (checked with [`check`]). `false`: there are
/// [`MAX_REGISTRIES`] others. An error without a secret key; the API asks
/// [`crate::secret::has_key`] first.
pub async fn put(client: &Client, login: &Login) -> Result<bool, Error> {
    if !secret::has_key() {
        return Err(Error::Data("a registry password needs ENGINE_SECRET_KEY_FILE".into()));
    }
    let sealed =
        secret::seal(&sealed_as(&login.host), PASSWORD, &login.password).map_err(Error::Data)?;
    let made = client
        .execute(
            "INSERT INTO engine.registry_credentials (host, username, password, for_customers)
             SELECT $1::text, $2::text, $3::text, $4::boolean
             WHERE (SELECT count(*) FROM engine.registry_credentials
                    WHERE host <> $1 AND password IS NOT NULL) < $5
             ON CONFLICT (host) DO UPDATE
                 SET username = EXCLUDED.username, password = EXCLUDED.password,
                     for_customers = EXCLUDED.for_customers, updated_at = now()",
            &[&login.host, &login.username, &sealed, &login.for_customers, &MAX_REGISTRIES],
        )
        .await?;
    Ok(made > 0)
}

/// Forgets the user name and the password. The host stays [`known`].
pub async fn delete(client: &Client, host: &str) -> Result<bool, Error> {
    let sql = "UPDATE engine.registry_credentials
               SET username = '', password = NULL, for_customers = false, updated_at = now()
               WHERE host = $1 AND password IS NOT NULL";
    Ok(client.execute(sql, &[&host]).await? > 0)
}

/// Whether there is or was a login for this host: an image of it that is on the node may be private.
pub async fn known(client: &Client, host: &str) -> Result<bool, Error> {
    let sql = "SELECT EXISTS (SELECT FROM engine.registry_credentials WHERE host = $1)";
    Ok(client.query_one(sql, &[&host]).await?.get(0))
}

/// Every login that can be opened; one that cannot must not stop the deploys of all others. For
/// the controller only: never expose one through an API.
pub async fn logins(client: &Client) -> Result<Vec<Login>, Error> {
    let sql = "SELECT host, username, password, for_customers FROM engine.registry_credentials
               WHERE password IS NOT NULL";
    let rows = client.query(sql, &[]).await?;
    let open = |row: &tokio_postgres::Row| {
        let host: String = row.get(0);
        let password = secret::open(&sealed_as(&host), PASSWORD, row.get(2))
            .inspect_err(|error| eprintln!("the registry login of {host} is left out: {error}"))
            .ok()?;
        Some(Login { host, username: row.get(1), password, for_customers: row.get(3) })
    };
    Ok(rows.iter().filter_map(open).collect())
}

/// The registry an image reference names; without one it is Docker Hub.
pub fn host_of(image: &str) -> String {
    match image.split_once('/') {
        Some((first, _)) if first.contains(['.', ':']) || first == "localhost" => clean_host(first),
        _ => DOCKER_HUB.into(),
    }
}

/// Docker's `auths` object, for the `DOCKER_AUTH_CONFIG` variable of its command line.
pub fn auth_config<'a>(logins: impl Iterator<Item = &'a Login>) -> Option<String> {
    let auths: serde_json::Map<String, serde_json::Value> = logins
        .map(|login| {
            let pair = STANDARD.encode(format!("{}:{}", login.username, login.password));
            (login.key().to_owned(), serde_json::json!({ "auth": pair }))
        })
        .collect();
    (!auths.is_empty()).then(|| serde_json::json!({ "auths": auths }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_cleaned_and_everything_else_is_refused() {
        assert_eq!(clean_host(" https://GHCR.io/ "), "ghcr.io");
        assert_eq!(clean_host("index.docker.io"), DOCKER_HUB);
        for good in ["ghcr.io", "docker.io", "localhost:5000", "r.example.com:8443"] {
            assert!(check(good, "u", "p").is_ok(), "{good}");
        }
        for bad in ["", "ghcr", "ghcr.io/org", "http://a.b", "a b.c", "a.b:0", "a.b:x", "-a.b"] {
            assert!(check(bad, "u", "p").is_err(), "{bad}");
        }
        for (user, password) in [("", "p"), ("a:b", "p"), ("u", ""), ("u", "a\nb"), ("u\n", "p")] {
            let error = check("ghcr.io", user, password).unwrap_err();
            assert!(!error.contains("a\nb"));
        }
    }

    #[test]
    fn an_image_names_its_registry() {
        for (image, host) in [
            ("nginx", DOCKER_HUB),
            ("library/nginx:1", DOCKER_HUB),
            ("index.docker.io/library/nginx", DOCKER_HUB),
            ("ghcr.io/org/app@sha256:00", "ghcr.io"),
            ("localhost:5000/app", "localhost:5000"),
        ] {
            assert_eq!(host_of(image), host, "{image}");
        }
    }

    #[test]
    fn customers_need_the_operators_word_and_docker_hub_has_its_own_key() {
        let login = |host: &str, for_customers| Login {
            host: host.into(),
            username: "u".into(),
            password: "p".into(),
            for_customers,
        };
        assert!(login("ghcr.io", false).serves("shop"));
        for customer in ["dv-shop", "cf-0a1b", "shadow-0a1b"] {
            assert!(!login("ghcr.io", false).serves(customer), "{customer}");
            assert!(login("ghcr.io", true).serves(customer), "{customer}");
        }
        let all = [login("ghcr.io", true), login(DOCKER_HUB, true)];
        let text = auth_config(all.iter()).unwrap();
        assert_eq!(
            text,
            r#"{"auths":{"ghcr.io":{"auth":"dTpw"},"https://index.docker.io/v1/":{"auth":"dTpw"}}}"#
        );
        assert_eq!(auth_config([].iter()), None);
    }
}
