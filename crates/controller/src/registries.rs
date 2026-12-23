// SPDX-License-Identifier: FSL-1.1-ALv2
//! Uses the stored registry logins (`contract::registries`): images of workloads are pulled with
//! them through the Docker API, builds get them in an environment variable of the Docker client.

use crate::runtime::Runtime;
use crate::work::{Ctx, text};
use contract::model::is_engine_image;
use contract::registries;

/// Brings the image to the node when somebody stored a login for its registry; without one the
/// caller pulls as it always did. An image that is on the node already may have come here with a
/// login this workload must not use: then the registry is asked again, without one.
pub async fn fetch<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &str,
    image: &str,
) -> Result<(), String> {
    if is_engine_image(image) {
        return Ok(());
    }
    let host = registries::host_of(image);
    let logins = registries::logins(ctx.client).await.map_err(text)?;
    match logins.iter().find(|login| login.host == host) {
        Some(login) => ctx.runtime.fetch(image, login.serves(workload).then_some(login)).await,
        None => Ok(()),
    }
}

/// What a build of this workload may sign in with. shortcut: a private base layer that is in the
/// builder's cache is not asked for again, give customers a builder of their own when a login
/// that is not theirs must stay out of reach there too.
pub async fn build_auth<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &str,
) -> Result<Option<String>, String> {
    let logins = registries::logins(ctx.client).await.map_err(text)?;
    Ok(registries::auth_config(logins.iter().filter(|login| login.serves(workload))))
}
