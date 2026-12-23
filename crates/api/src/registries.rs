// SPDX-License-Identifier: FSL-1.1-ALv2
//! Logins for private image registries (`contract::registries`). Everything here needs `admin`
//! (`access::required_scope`), and no answer holds a password.

use crate::AppState;
use crate::error::ApiError;
use crate::node;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use contract::registries::{self, Login, MAX_REGISTRIES, Registry};
use serde::Deserialize;

/// No `Debug`: it holds the password.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginInput {
    pub username: String,
    pub password: String,
    /// Also for workloads of customers (`contract::model::is_customer`), who write the Dockerfile.
    #[serde(default)]
    pub for_customers: bool,
}

pub async fn list(State(app): State<AppState>) -> Result<Json<Vec<Registry>>, ApiError> {
    Ok(Json(registries::list(&*app.pool.get().await?).await?))
}

/// Adds the login of a host, or replaces it.
pub async fn put(
    State(app): State<AppState>,
    Path(host): Path<String>,
    Json(input): Json<LoginInput>,
) -> Result<StatusCode, ApiError> {
    let host = registries::clean_host(&host);
    registries::check(&host, &input.username, &input.password).map_err(ApiError::bad_request)?;
    if !contract::secret::has_key() {
        return Err(ApiError::conflict(
            "ENGINE_SECRET_KEY_FILE is not set: a registry password is only stored encrypted",
        ));
    }
    let LoginInput { username, password, for_customers } = input;
    let login = Login { host, username, password, for_customers };
    if registries::put(&*app.pool.get().await?, &login).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::bad_request(format!("at most {MAX_REGISTRIES} registries")))
    }
}

fn no_login() -> ApiError {
    ApiError::not_found("there is no login for this registry")
}

pub async fn remove(
    State(app): State<AppState>,
    Path(host): Path<String>,
) -> Result<StatusCode, ApiError> {
    if registries::delete(&*app.pool.get().await?, &host).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(no_login())
    }
}

/// Signs in with the stored login; 409 with the registry's answer when it is refused.
pub async fn test(
    State(app): State<AppState>,
    Path(host): Path<String>,
) -> Result<StatusCode, ApiError> {
    if !registries::list(&*app.pool.get().await?).await?.iter().any(|one| one.host == host) {
        return Err(no_login());
    }
    node::try_registry(&app, &host).await?;
    Ok(StatusCode::NO_CONTENT)
}
