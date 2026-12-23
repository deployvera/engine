// SPDX-License-Identifier: FSL-1.1-ALv2
//! Uses the stored registry logins (`contract::registries`): images of workloads are pulled with
//! them through the Docker API, builds get them in an environment variable of the Docker client.

use crate::runtime::Runtime;
use crate::work::{Ctx, text};
use contract::model::{is_customer, is_engine_image};
use contract::registries;

/// Brings the image to the node when somebody stored a login for its registry; without one the
/// caller pulls as it always did. For a customer, an image that is on the node already may have come
/// here with a login that is not theirs, or was deleted since: then the registry is asked again,
/// without one. Not for the very image that is live, so a recovery needs no registry.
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
    if let Some(login) = logins.iter().find(|login| login.host == host && login.serves(workload)) {
        return ctx.runtime.fetch(image, Some(login)).await;
    }
    if !is_customer(workload) || !registries::known(ctx.client, &host).await.map_err(text)? {
        return Ok(());
    }
    let sql = "SELECT r.image_digest FROM engine.workloads w
               JOIN engine.releases r ON r.id = w.current_release WHERE w.id = $1";
    let live = ctx.client.query_opt(sql, &[&workload]).await.map_err(text)?;
    let live: Option<String> = live.and_then(|row| row.get(0));
    if live.is_some() && live == ctx.runtime.image_id(image).await.ok() {
        return Ok(());
    }
    ctx.runtime.fetch(image, None).await
}

/// Remembers which image a release of a registry's image runs, for [`fetch`].
pub async fn remember<R: Runtime>(
    ctx: &Ctx<'_, R>,
    release: i64,
    image: &str,
    before: Option<String>,
) {
    // `before` was read before the start; without it the start pulled the image.
    let Some(id) = before.or(ctx.runtime.image_id(image).await.ok()) else { return };
    let sql = "UPDATE engine.releases SET image_digest = COALESCE(image_digest, $2) WHERE id = $1";
    if let Err(error) = ctx.client.execute(sql, &[&release, &id]).await {
        eprintln!("cannot record the image of release {release}: {error}");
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
