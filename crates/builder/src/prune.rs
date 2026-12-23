// SPDX-License-Identifier: FSL-1.1-ALv2
//! Keeps the build cache of every engine builder under one total cap.
//!
//! Each distinct pair of build limits gets its own `docker-container` builder
//! (`engine-build-<MiB>m-<millicpu>c`, see `limited_builder`), and each builder keeps its own
//! cache, so pruning only the configured builder left the others growing without bound.

use super::{Tools, run};
use tokio::process::Command;

/// Prefix of every builder the engine creates (`limited_builder_name`); the install docs name the
/// configured one `engine-build` as well. Nothing else is ever pruned.
pub const BUILDER_PREFIX: &str = "engine-build";

/// Prefix of the builders that build previews of pull requests and nothing else.
pub const PREVIEW_BUILDER_PREFIX: &str = "engine-build-preview";
/// Their part of the cap, all together.
const PREVIEW_SHARE: u64 = 8;

/// Names of the builders in `docker buildx ls` output that start with `prefix`, each once.
///
/// The table (`NAME/NODE DRIVER/ENDPOINT STATUS ...`) has the builder at column 0, its nodes on
/// indented ` \_ ` lines below it, and the current builder marked with a `*`. The text format is
/// parsed rather than `--format` (needs a newer buildx than the engine can assume); a line that
/// is not a builder (the header, a warning) never matches the prefix, and a name with odd
/// characters is dropped.
pub fn engine_builders(listing: &str, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in listing.lines().filter(|line| !line.starts_with(char::is_whitespace)) {
        let Some(first) = line.split_whitespace().next() else { continue };
        let name = first.trim_end_matches('*');
        let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
        if name.starts_with(prefix) && plain && !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
        }
    }
    names
}

/// The builders to prune, each with the cache it may keep, in MB.
///
/// Builders of previews get an eighth of the cap together. The rest is split evenly, so the
/// total can never pass the cap, whatever each builder holds. The alternative, measuring the total with `docker buildx du` and trimming
/// the largest, needs the human-readable sizes parsed and one extra pass per build; the even split
/// needs neither. Its price is that a builder that is idle keeps its share unused, which only
/// makes the real total smaller. The configured builder (`None`: Docker's own BuildKit) is always
/// pruned, even when its name does not start with the engine prefix.
pub fn prune_plan(
    limit_mb: u64,
    configured: Option<&str>,
    listed: &[String],
) -> Vec<(Option<String>, u64)> {
    let mut builders: Vec<Option<String>> = vec![configured.map(str::to_owned)];
    for name in listed {
        if !builders.iter().any(|known| known.as_deref() == Some(name)) {
            builders.push(Some(name.clone()));
        }
    }
    let preview = |builder: &Option<String>| {
        builder.as_deref().is_some_and(|name| name.starts_with(PREVIEW_BUILDER_PREFIX))
    };
    let count = |of_previews: bool| {
        let same = builders.iter().filter(|builder| preview(builder) == of_previews).count();
        u64::try_from(same).unwrap_or(1).max(1)
    };
    let for_previews = if builders.iter().any(preview) { limit_mb / PREVIEW_SHARE } else { 0 };
    let shares = (for_previews / count(true), (limit_mb - for_previews) / count(false));
    builders
        .into_iter()
        .map(|builder| {
            let share = if preview(&builder) { shares.0 } else { shares.1 };
            (builder, share)
        })
        .collect()
}

/// Keeps the build cache of the Docker host under `limit_mb` in total, over every engine builder,
/// removing the least recently used records first. Unused records only: a build in progress keeps
/// its own. A builder that cannot be pruned does not stop the others; the failures are returned
/// together.
pub async fn prune_cache(limit_mb: u64, tools: &Tools) -> Result<(), String> {
    let mut errors: Vec<String> = Vec::new();
    let listed = match list_builders(tools).await {
        Ok(names) => names,
        Err(error) => {
            // Without the list only the configured builder can be pruned, with the whole cap.
            errors.push(format!("cannot list the builders: {error}"));
            Vec::new()
        }
    };
    for (builder, keep_mb) in prune_plan(limit_mb, tools.builder.as_deref(), &listed) {
        let (log, _unused) = tokio::sync::mpsc::unbounded_channel();
        let mut docker = Command::new("docker");
        docker.args(["buildx", "prune", "--force", "--keep-storage", &format!("{keep_mb}MB")]);
        if let Some(builder) = &builder {
            docker.args(["--builder", builder]);
        }
        if let Err(error) = run(docker, "docker buildx prune", &log, tools).await {
            errors.push(format!("{}: {error}", builder.as_deref().unwrap_or("default builder")));
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

async fn list_builders(tools: &Tools) -> Result<Vec<String>, String> {
    let (log, mut lines) = tokio::sync::mpsc::unbounded_channel();
    let mut docker = Command::new("docker");
    docker.args(["buildx", "ls"]);
    run(docker, "docker buildx ls", &log, tools).await?;
    drop(log);
    let mut listing = String::new();
    while let Some(line) = lines.recv().await {
        listing.push_str(&line);
        listing.push('\n');
    }
    Ok(engine_builders(&listing, BUILDER_PREFIX))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = "\
NAME/NODE                  DRIVER/ENDPOINT             STATUS    BUILDKIT   PLATFORMS
engine-build*              docker-container
 \\_ engine-build0          \\_ unix:///var/run/docker.sock   running   v0.23.2    linux/amd64
engine-build-2048m-2000c   docker-container
 \\_ engine-build-2048m-2000c0   \\_ unix:///var/run/docker.sock   running   v0.23.2    linux/amd64
engine-build-512m-0c       docker-container
 \\_ engine-build-512m-0c0   \\_ unix:///var/run/docker.sock   inactive
my-engine-build            docker-container
default                    docker
 \\_ default                \\_ default                   running   v0.23.2    linux/amd64
";

    #[test]
    fn only_engine_builders_are_listed_once_each() {
        assert_eq!(
            engine_builders(LISTING, BUILDER_PREFIX),
            ["engine-build", "engine-build-2048m-2000c", "engine-build-512m-0c"]
        );
        // Warnings, an empty listing and names that are not safe to pass on are dropped.
        let noisy = "WARNING: something\n\nengine-build;x   docker-container\nengine-build   docker\nengine-build   docker\n";
        assert_eq!(engine_builders(noisy, BUILDER_PREFIX), ["engine-build"]);
        assert!(engine_builders("", BUILDER_PREFIX).is_empty());
    }

    #[test]
    fn the_cap_is_shared_by_every_builder_and_the_configured_one_is_always_included() {
        let listed = engine_builders(LISTING, BUILDER_PREFIX);
        let plan = prune_plan(5120, Some("engine-build"), &listed);
        assert_eq!(plan.len(), 3, "the configured builder is not counted twice");
        assert!(plan.iter().all(|(_, keep)| *keep == 5120 / 3));
        assert!(plan.iter().map(|(_, keep)| keep).sum::<u64>() <= 5120);

        // A configured builder outside the prefix, and Docker's own BuildKit, still count.
        let plan = prune_plan(1000, Some("custom"), &["engine-build-1m-0c".to_owned()]);
        assert_eq!(plan, [(Some("custom".into()), 500), (Some("engine-build-1m-0c".into()), 500)]);
        let plan = prune_plan(1000, None, &[]);
        assert_eq!(plan, [(None, 1000)]);

        // Previews take an eighth, however many builders they have.
        let names = ["engine-build-preview-1m-0c", "engine-build-preview-2m-0c"].map(String::from);
        let plan = prune_plan(1600, None, &names);
        let shares: Vec<u64> = plan.iter().map(|(_, keep)| *keep).collect();
        assert_eq!(shares, [1400, 100, 100]);
    }
}
