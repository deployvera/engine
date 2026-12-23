// SPDX-License-Identifier: FSL-1.1-ALv2
//! The validator works on the model as Compose resolves it, so every case here is written in that
//! shape (long-form mounts and ports, absolute paths under the sandbox's `/p`).

use super::*;

fn policy(routed: &[String]) -> Policy<'_> {
    Policy {
        project: "dv-w",
        workload: "w",
        release: 7,
        mount_root: "/p",
        checkout: "/work/compose/w/7/src",
        routed,
        memory_total_mb: None,
        cpus_total: None,
        default_memory_mb: 512,
        pids_limit: 512,
        stored_text: false,
    }
}

fn file(services: Value) -> Value {
    json!({
        "name": "dv-w",
        "services": services,
        "networks": { "default": { "name": "dv-w_default", "ipam": {} } },
    })
}

fn one(service: Value) -> Value {
    file(json!({ "web": service }))
}

fn accepted(model: &Value, routed: &[&str]) -> Sanitized {
    let routed: Vec<String> = routed.iter().map(|name| (*name).to_owned()).collect();
    sanitize(model, &policy(&routed)).unwrap_or_else(|errors| panic!("refused: {errors:?}"))
}

fn refusals(model: &Value) -> Vec<String> {
    sanitize(model, &policy(&[])).expect_err("the file must be refused")
}

/// One test per refused key: the file is refused and the message names the service and the key.
macro_rules! refused {
    ($($name:ident: $key:literal, $service:tt;)*) => {$(
        #[test]
        fn $name() {
            let errors = refusals(&one(json!($service)));
            assert!(
                errors.iter().any(|e| e.contains("service web") && e.contains($key)),
                "{errors:?}"
            );
        }
    )*};
}

refused! {
    privileged_is_refused: "privileged", { "image": "nginx", "privileged": true };
    cap_add_is_refused: "cap_add", { "image": "nginx", "cap_add": ["NET_ADMIN"] };
    devices_are_refused: "devices", { "image": "nginx", "devices": ["/dev/kvm:/dev/kvm"] };
    device_cgroup_rules_are_refused: "device_cgroup_rules", { "image": "nginx", "device_cgroup_rules": ["c 1:3 mr"] };
    host_pid_is_refused: "pid", { "image": "nginx", "pid": "host" };
    host_ipc_is_refused: "ipc", { "image": "nginx", "ipc": "host" };
    host_uts_is_refused: "uts", { "image": "nginx", "uts": "host" };
    host_user_namespace_is_refused: "userns_mode", { "image": "nginx", "userns_mode": "host" };
    host_network_is_refused: "network_mode", { "image": "nginx", "network_mode": "host" };
    another_container_network_is_refused: "network_mode", { "image": "nginx", "network_mode": "container:abc" };
    a_network_of_a_missing_service_is_refused: "network_mode", { "image": "nginx", "network_mode": "service:ghost" };
    unconfined_seccomp_is_refused: "security_opt", { "image": "nginx", "security_opt": ["seccomp=unconfined"] };
    sysctls_are_refused: "sysctls", { "image": "nginx", "sysctls": { "net.ipv4.ip_forward": "1" } };
    cgroup_parent_is_refused: "cgroup_parent", { "image": "nginx", "cgroup_parent": "/system.slice" };
    runtime_is_refused: "runtime", { "image": "nginx", "runtime": "nvidia" };
    gpus_are_refused: "gpus", { "image": "nginx", "gpus": [{ "driver": "nvidia", "count": -1 }] };
    gpu_reservations_are_refused: "deploy.resources", { "image": "nginx", "deploy": { "resources": { "reservations": { "devices": [{ "capabilities": ["gpu"] }] } } } };
    published_ports_are_refused: "ports", { "image": "nginx", "ports": [{ "mode": "ingress", "target": 80, "published": "8080", "protocol": "tcp" }] };
    host_ip_ports_are_refused: "ports", { "image": "nginx", "ports": [{ "target": 80, "host_ip": "0.0.0.0", "protocol": "tcp" }] };
    the_docker_socket_is_refused: "outside the repository", { "image": "nginx", "volumes": [{ "type": "bind", "source": "/var/run/docker.sock", "target": "/var/run/docker.sock" }] };
    a_bind_mount_outside_the_checkout_is_refused: "outside the repository", { "image": "nginx", "volumes": [{ "type": "bind", "source": "/etc", "target": "/host-etc" }] };
    a_bind_mount_next_to_the_checkout_is_refused: "outside the repository", { "image": "nginx", "volumes": [{ "type": "bind", "source": "/pwned", "target": "/x" }] };
    a_bind_mount_of_git_is_refused: "volumes", { "image": "nginx", "volumes": [{ "type": "bind", "source": "/p/.git", "target": "/x" }] };
    an_undeclared_named_volume_is_refused: "volumes", { "image": "nginx", "volumes": [{ "type": "volume", "source": "ghost", "target": "/x" }] };
    a_bind_propagation_option_is_refused: "volumes", { "image": "nginx", "volumes": [{ "type": "bind", "source": "/p", "target": "/x", "bind": { "propagation": "rshared" } }] };
    an_image_mount_is_refused: "volumes", { "image": "nginx", "volumes": [{ "type": "image", "source": "x", "target": "/x" }] };
    container_names_are_refused: "container_name", { "image": "nginx", "container_name": "db" };
    reserved_compose_labels_are_refused: "labels", { "image": "nginx", "labels": { "com.docker.compose.project": "other" } };
    reserved_engine_labels_are_refused: "labels", { "image": "nginx", "labels": { "engine.workload": "other" } };
    a_build_context_outside_the_checkout_is_refused: "build.context", { "build": { "context": "/etc" } };
    a_remote_build_context_is_refused: "build.context", { "build": { "context": "https://github.com/a/b.git" } };
    additional_build_contexts_are_refused: "build.additional_contexts", { "build": { "context": "/p", "additional_contexts": { "x": "/etc" } } };
    build_secrets_are_refused: "build.secrets", { "build": { "context": "/p", "secrets": ["token"] } };
    build_ssh_is_refused: "build.ssh", { "build": { "context": "/p", "ssh": ["default"] } };
    a_host_build_network_is_refused: "build.network", { "build": { "context": "/p", "network": "host" } };
    links_are_refused: "links", { "image": "nginx", "links": ["db:database"] };
    external_links_are_refused: "external_links", { "image": "nginx", "external_links": ["other_db_1"] };
    extends_is_refused: "extends", { "image": "nginx", "extends": { "service": "base" } };
    providers_are_refused: "provider", { "provider": { "type": "model" } };
    lifecycle_hooks_are_refused: "post_start", { "image": "nginx", "post_start": [{ "command": "id", "privileged": true }] };
    volumes_from_is_refused: "volumes_from", { "image": "nginx", "volumes_from": ["container:other"] };
    group_add_is_refused: "group_add", { "image": "nginx", "group_add": ["docker"] };
    extra_hosts_are_refused: "extra_hosts", { "image": "nginx", "extra_hosts": { "host.docker.internal": "host-gateway" } };
    unknown_keys_are_refused: "future_key", { "image": "nginx", "future_key": true };
    a_local_image_id_is_refused: "image", { "image": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" };
    an_engine_built_image_is_refused: "image", { "image": "engine/other:3" };
    a_service_without_image_or_build_is_refused: "image", { "command": ["x"] };
    scaling_is_refused: "scale", { "image": "nginx", "scale": 3 };
}

#[test]
fn top_level_secrets_configs_models_and_include_are_refused() {
    for key in ["secrets", "configs", "models", "include"] {
        let mut model = one(json!({ "image": "nginx" }));
        model[key] = json!({ "x": {} });
        let errors = refusals(&model);
        assert!(errors.iter().any(|e| e.starts_with(key)), "{key}: {errors:?}");
    }
}

#[test]
fn networks_and_volumes_cannot_be_external_named_or_driven() {
    let mut network = one(json!({ "image": "nginx" }));
    network["networks"]["front"] = json!({ "name": "other", "external": true });
    assert!(refusals(&network).iter().any(|e| e.contains("network front")));
    let mut driver = one(json!({ "image": "nginx" }));
    driver["networks"]["front"] = json!({ "name": "dv-w_front", "driver": "macvlan" });
    assert!(refusals(&driver).iter().any(|e| e.contains("driver")));
    for volume in [
        json!({ "name": "dv-w_data", "driver": "nfs" }),
        json!({ "name": "dv-w_data", "driver_opts": { "type": "nfs" } }),
        json!({ "name": "shared", "external": true }),
        json!({ "name": "shared" }),
    ] {
        let mut model = one(json!({ "image": "nginx" }));
        model["volumes"] = json!({ "data": volume });
        assert!(refusals(&model).iter().any(|e| e.contains("volume data")), "{volume}");
    }
}

#[test]
fn a_service_may_say_false_or_empty_for_what_it_may_not_turn_on() {
    let model = one(json!({
        "image": "nginx", "privileged": false, "cap_add": [], "devices": [], "pid": "",
        "ipc": "private", "security_opt": ["no-new-privileges:true"], "network_mode": "none",
        "ports": [{ "mode": "ingress", "target": 80, "protocol": "tcp" }],
    }));
    let out = accepted(&model, &[]);
    let service = &out.file["services"]["web"];
    assert_eq!(service["network_mode"], "none");
    assert!(service.get("ports").is_none() && service.get("privileged").is_none());
    assert_eq!(service["cap_add"], json!(KEPT_CAPABILITIES));
}

#[test]
fn what_the_file_asked_cannot_weaken_the_injected_defaults() {
    let model = one(json!({
        "image": "nginx",
        "restart": "no", "init": false, "cap_drop": ["NET_RAW"], "pids_limit": 100000,
        "mem_limit": 107374182400u64, "memswap_limit": -1, "pull_policy": "always",
        "logging": { "driver": "syslog", "options": { "syslog-address": "tcp://203.0.113.1" } },
        "labels": { "app": "x" },
    }));
    let service = accepted(&model, &[]).file["services"]["web"].clone();
    assert_eq!(service["cap_drop"], json!(["ALL"]));
    assert_eq!(service["cap_add"], json!(KEPT_CAPABILITIES));
    assert_eq!(service["security_opt"], json!(["no-new-privileges:true"]));
    assert_eq!(service["init"], true);
    assert_eq!(service["restart"], "unless-stopped");
    assert_eq!(service["pids_limit"], 512);
    assert_eq!(service["mem_limit"], 4096u64 << 20, "capped, no swap");
    assert_eq!(service["memswap_limit"], service["mem_limit"]);
    assert_eq!(service["logging"]["driver"], "json-file");
    assert_eq!(service["logging"]["options"], json!({ "max-size": "10m", "max-file": "3" }));
    assert!(service.get("pull_policy").is_none());
    assert_eq!(service["labels"]["app"], "x");
    assert_eq!(service["labels"]["engine.compose"], "true");
    assert_eq!(service["labels"]["engine.workload"], "w");
    assert_eq!(service["labels"]["engine.release"], "7");
}

#[test]
fn the_workload_limit_is_shared_between_services_and_a_service_may_ask_for_less() {
    let model = file(json!({
        "web": { "image": "nginx" },
        "db": { "image": "postgres", "mem_limit": "128m" },
        "cache": { "image": "redis", "deploy": { "resources": { "limits": { "memory": "9g", "cpus": 8.0 } } } },
    }));
    let routed: Vec<String> = vec![];
    let mut policy = policy(&routed);
    policy.memory_total_mb = Some(900);
    policy.cpus_total = Some(1.5);
    let out = sanitize(&model, &policy).unwrap().file;
    let mb = |name: &str| out["services"][name]["mem_limit"].as_u64().unwrap() >> 20;
    assert_eq!((mb("web"), mb("db"), mb("cache")), (300, 128, 900));
    assert_eq!(out["services"]["web"]["cpus"], 1.5);
    assert_eq!(out["services"]["cache"]["cpus"], 1.5, "never more than the workload has");
    // Without a workload limit a service gets the engine default.
    assert_eq!(
        accepted(&one(json!({ "image": "x" })), &[]).file["services"]["web"]["mem_limit"],
        512u64 << 20
    );
}

#[test]
fn only_routed_services_join_the_edge_network() {
    let model = file(json!({
        "web": { "image": "nginx", "networks": { "default": null } },
        "redis": { "image": "redis", "networks": { "default": null } },
    }));
    let out = accepted(&model, &["web"]).file;
    assert_eq!(out["networks"]["engine"], json!({ "name": "engine", "external": true }));
    assert_eq!(out["networks"]["default"]["name"], "dv-w_default");
    let nets = |name: &str| out["services"][name]["networks"].as_object().unwrap().clone();
    assert!(nets("web").contains_key("engine") && nets("web").contains_key("default"));
    assert!(!nets("redis").contains_key("engine"), "a database never joins the edge network");
    // Nothing routed: the edge network is not even declared.
    let plain = accepted(&model, &[]).file;
    assert!(plain["networks"].get("engine").is_none());
}

#[test]
fn user_networks_collapse_into_the_project_network_and_keep_their_aliases() {
    let mut model = file(json!({
        "web": { "image": "nginx", "networks": { "front": { "aliases": ["www"] }, "back": null } },
    }));
    model["networks"]["front"] = json!({ "name": "dv-w_front", "ipam": {} });
    model["networks"]["back"] = json!({ "name": "dv-w_back" });
    let out = accepted(&model, &[]).file;
    assert_eq!(out["services"]["web"]["networks"], json!({ "default": { "aliases": ["www"] } }));
    assert!(out["networks"].get("front").is_none());
    assert!(
        refusals(&one(json!({ "image": "x", "networks": { "ghost": null } })))
            .iter()
            .any(|e| e.contains("ghost"))
    );
}

#[test]
fn a_routed_service_must_exist_and_may_not_share_another_network_namespace() {
    let errors = sanitize(&one(json!({ "image": "nginx" })), &policy(&["api".into()])).unwrap_err();
    assert!(errors.iter().any(|e| e.contains("service api")));
    let model = file(json!({
        "web": { "image": "nginx", "network_mode": "service:db" },
        "db": { "image": "postgres" },
    }));
    assert!(sanitize(&model, &policy(&["web".into()])).is_err());
    assert!(sanitize(&model, &policy(&[])).is_ok());
}

#[test]
fn bind_mounts_inside_the_checkout_are_rewritten_to_this_host() {
    let model = one(json!({ "image": "nginx", "volumes": [
        { "type": "bind", "source": "/p/conf/nginx.conf", "target": "/etc/nginx/nginx.conf", "read_only": true, "bind": { "create_host_path": true } },
        { "type": "bind", "source": "/p", "target": "/app" },
    ]}));
    let mounts = accepted(&model, &[]).file["services"]["web"]["volumes"].clone();
    assert_eq!(mounts[0]["source"], "/work/compose/w/7/src/conf/nginx.conf");
    assert_eq!(mounts[1]["source"], "/work/compose/w/7/src");
}

#[test]
fn named_volumes_and_small_tmpfs_mounts_are_allowed_and_prefixed_by_the_project() {
    let mut model = one(json!({ "image": "postgres", "tmpfs": ["/run"], "volumes": [
        { "type": "volume", "source": "data", "target": "/var/lib/postgresql", "volume": { "nocopy": true } },
        { "type": "tmpfs", "target": "/tmp", "tmpfs": { "size": 1048576 } },
    ]}));
    model["volumes"] = json!({ "data": { "name": "dv-w_data" } });
    let out = accepted(&model, &[]).file;
    assert_eq!(out["volumes"], json!({ "data": { "name": "dv-w_data" } }));
    assert_eq!(out["services"]["web"]["volumes"].as_array().unwrap().len(), 3);
    let big = one(
        json!({ "image": "x", "volumes": [{ "type": "tmpfs", "target": "/t", "tmpfs": { "size": 1u64 << 40 } }] }),
    );
    assert!(refusals(&big).iter().any(|e| e.contains("tmpfs")));
}

#[test]
fn services_with_a_build_are_built_by_the_engine_and_pull_services_are_listed() {
    let model = file(json!({
        "web": { "build": { "context": "/p/app", "dockerfile": "docker/Dockerfile", "target": "prod", "args": { "A": "1", "B": null } } },
        "redis": { "image": "redis:7" },
    }));
    let out = accepted(&model, &["web"]);
    assert_eq!(
        out.builds,
        vec![ServiceBuild {
            service: "web".into(),
            context: Some("app".into()),
            dockerfile: Some("docker/Dockerfile".into()),
            args: vec![("A".into(), "1".into())],
            target: Some("prod".into()),
            image: "engine/w-web:7".into(),
        }]
    );
    assert_eq!(out.pulls, vec![("redis".to_owned(), "redis:7".to_owned())]);
    let web = &out.file["services"]["web"];
    assert_eq!(web["image"], "engine/w-web:7");
    assert!(web.get("build").is_none(), "Compose never builds the repository's files");
}

#[test]
fn every_problem_is_reported_not_just_the_first() {
    let model = file(json!({
        "web": { "image": "nginx", "privileged": true },
        "db": { "image": "postgres", "cap_add": ["ALL"], "container_name": "x" },
    }));
    let errors = refusals(&model);
    assert!(errors.iter().any(|e| e.contains("service web") && e.contains("privileged")));
    assert!(errors.iter().any(|e| e.contains("service db") && e.contains("cap_add")));
    assert!(errors.iter().any(|e| e.contains("service db") && e.contains("container_name")));
}

#[test]
fn a_dockerfile_that_escapes_its_context_is_refused() {
    for dockerfile in ["../Dockerfile", "/etc/passwd", "a/../../b"] {
        let model = one(json!({ "build": { "context": "/p", "dockerfile": dockerfile } }));
        assert!(!refusals(&model).is_empty(), "{dockerfile}");
    }
}

#[test]
fn dns_names_and_aliases_are_checked() {
    assert!(!refusals(&file(json!({ "Web": { "image": "x" } }))).is_empty());
    assert!(
        !refusals(&file(
            json!({ "web": { "image": "x", "networks": { "default": { "aliases": ["A B"] } } } })
        ))
        .is_empty()
    );
}

#[test]
fn a_stored_text_takes_prebuilt_images_and_named_volumes_only() {
    let stored = |service: Value| {
        let mut model = one(service);
        model["volumes"] = json!({ "data": { "name": "dv-w_data" } });
        sanitize(&model, &Policy { stored_text: true, ..policy(&[]) })
    };
    let volume = json!([{ "type": "volume", "source": "data", "target": "/data" }]);
    assert!(stored(json!({ "image": "nginx", "volumes": volume })).is_ok());
    for (service, why) in [
        (json!({ "build": { "context": "/p" } }), "build"),
        (json!({ "image": "nginx", "build": { "context": "/p" } }), "build"),
        (
            json!({ "image": "nginx", "volumes": [{ "type": "bind", "source": "/p/data", "target": "/x" }] }),
            "named volume",
        ),
        // Everything a repository's file is refused for is refused here too.
        (json!({ "image": "nginx", "privileged": true }), "privileged"),
        (json!({ "image": "engine/other:3" }), "image"),
        (json!({ "image": "nginx", "ports": [{ "target": 80, "published": "80" }] }), "ports"),
        (
            json!({ "image": "nginx", "volumes": [{ "type": "bind", "source": "/var/run/docker.sock", "target": "/s" }] }),
            "volumes",
        ),
    ] {
        let errors = stored(service).expect_err(why);
        assert!(errors.iter().any(|e| e.contains("service web") && e.contains(why)), "{errors:?}");
    }
}

#[test]
fn files_are_mounted_read_only_and_never_over_another_mount() {
    let volume = json!([{ "type": "tmpfs", "target": "/data/" }]);
    let model = file(json!({
        "web": { "image": "nginx", "volumes": volume }, "db": { "image": "postgres" },
    }));
    let accepted = accepted(&model, &[]).file;
    let mount = |service: &str, target: &str| FileMount {
        service: service.into(),
        target: target.into(),
        source: "/work/compose/w/7/files/0".into(),
    };
    let mut good = accepted.clone();
    mount_files(&mut good, &[mount("web", "/data/a.yml"), mount("db", "/a.yml")]).unwrap();
    let expected = json!({
        "type": "bind", "source": "/work/compose/w/7/files/0", "target": "/a.yml",
        "read_only": true, "bind": { "create_host_path": false },
    });
    assert_eq!(good["services"]["db"]["volumes"], json!([expected]));
    assert_eq!(good["services"]["web"]["volumes"].as_array().unwrap().len(), 2);
    for (service, target, why) in
        [("cache", "/a", "no service cache"), ("web", "/data", "already mounts")]
    {
        let error = mount_files(&mut accepted.clone(), &[mount(service, target)]).unwrap_err();
        assert!(error.contains(why), "{error}");
    }
}
