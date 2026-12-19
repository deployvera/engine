# Running the engine next to other workloads

Decision, 2026-12-20: for now the engine runs **on the same server** as the existing platform, not
on a separate host. That makes the engine's own footprint and its effect on its neighbours a hard
requirement, not a nicety: whatever the engine does, applications managed by the existing platform
must not notice. The rules below make that enforceable and measurable. They apply until the engine
moves to its own host.

## 1. Cgroup limits for the daemons

[examples/systemd](../examples/systemd) has one unit per daemon with `MemoryHigh` and `MemoryMax`,
`CPUWeight`, `IOWeight`, `TasksMax`, and for the controller `Nice` and a lower I/O class. Values are
ceilings, not the budget: the idle budget in [roadmap.md](roadmap.md) is a few tens of MB in total.
The controller's ceiling is larger because `git`, Railpack and the Docker client run in its cgroup
during a build (they inherit its niceness and I/O class, so a build yields to running apps).

The units are examples and are **not tested in CI**; the first pilot machine is where they are
checked (`systemd-cgtop`, `systemctl show -p MemoryCurrent`).

## 2. Builds in their own cgroup, at low priority

The heavy part of a build is BuildKit, and BuildKit lives in Docker, outside the controller's
cgroup. Docker's built-in BuildKit cannot be limited separately from the Docker daemon. So builds
run on a `docker buildx` builder of the `docker-container` driver, whose BuildKit runs in its own
container with a memory ceiling and a low CPU weight:

```bash
docker buildx create --name engine-build --driver docker-container \
  --driver-opt memory=4g,cpu-shares=128,cpu-quota=200000,cpu-period=100000
docker buildx inspect --bootstrap engine-build
# controller environment:
ENGINE_BUILDER=engine-build
```

`cpu-shares=128` against the default 1024 means the build only takes CPU the other containers do not
use; `cpu-quota/cpu-period` caps it at two cores even when the machine is idle. Size both for the
host. Unset `ENGINE_BUILDER` and the engine builds on Docker's own BuildKit (fine for a test
machine, not for a shared server). CI creates such a builder and checks that its container really
carries the limits (`a_build_on_a_resource_limited_builder_...`). The build cache lives in that
builder's volume; the cache cap in `ENGINE_BUILD_CACHE_MB` is applied to it.

## 3. The seam to a separate build host

There is no separate build server for now. The builder is written so that moving it later changes
no API and no schema:

- the controller asks for exactly one thing, `builder::build(request, tools, log)`: *source
  directory in, image reference out*, with build output streamed to the release log;
- the image reference is a plain string (`releases.image`), so it can name an image in a local
  Docker today and an image in a registry tomorrow;
- a separate host means a second implementation behind the same call (run the build there, push to
  a registry, return the registry reference) plus a registry; the management API, the release table
  and the deploy swap stay as they are;
- `ENGINE_BUILDER` already points at *a builder by name*, which can be a remote `buildx` builder
  (`docker buildx create --driver remote`) as a first step.

## 4. What is measured during the pilot

Besides the lines in [bench.md](bench.md): the latency and error rate of neighbouring applications
(managed by the existing platform) while an engine build runs and while a deploy swaps, against
the same applications with the engine idle. The pilot does not pass if a neighbour's p99 latency
rises noticeably during an engine build; limits are tightened until it does not.
