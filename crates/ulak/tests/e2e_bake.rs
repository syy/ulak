mod common;

use common::{TestServer, Workspace};

fn bake_cmd(ws: &Workspace, server: &TestServer) -> assert_cmd::Command {
    use std::os::unix::fs::PermissionsExt;

    let bin = ws.project.join(".poison-local-docker");
    std::fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    std::fs::write(
        &docker,
        "#!/bin/sh\nprintf called > \"$(dirname \"$0\")/../.local-docker-was-called\"\nexit 97\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&docker).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&docker, permissions).unwrap();

    let inherited = server
        .env
        .iter()
        .find(|(name, _)| name == "PATH")
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    let mut cmd = ws.ulak(server);
    cmd.env("PATH", format!("{}:{inherited}", bin.display()));
    cmd
}

fn assert_no_local_docker(ws: &Workspace) {
    assert!(
        !ws.project.join(".local-docker-was-called").exists(),
        "Ulak invoked the local Docker CLI"
    );
}

fn remote_read(ws: &Workspace, server: &TestServer, rel: &str) -> String {
    let ids = ws.workspace_ids();
    let id = ids.first().expect("a workspace was registered");
    let root = ws.remote_workspace_root(id);
    let out = server.ssh(&format!("cat {root}/proj/{rel}"));
    assert!(
        out.status.success(),
        "{rel} is not on the server either:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn read(ws: &Workspace, rel: &str) -> String {
    std::fs::read_to_string(ws.project.join(rel))
        .unwrap_or_else(|e| panic!("{rel} did not come home: {e}"))
}

struct RemoteImages<'a> {
    server: &'a TestServer,
    images: Vec<String>,
}

impl Drop for RemoteImages<'_> {
    fn drop(&mut self) {
        for image in &self.images {
            self.server.ssh(&format!(
                "docker image rm -f {image} >/dev/null 2>&1 || true"
            ));
        }
    }
}

struct RemoteRegistry<'a> {
    server: &'a TestServer,
    name: String,
}

impl RemoteRegistry<'_> {
    fn start<'a>(server: &'a TestServer) -> (RemoteRegistry<'a>, String) {
        server.needs_image("registry:2");
        let name = format!("ulak-bake-registry-{}", std::process::id());
        let _ = server.ssh(&format!("docker rm -f {name} >/dev/null 2>&1 || true"));
        let started = server.ssh(&format!(
            "docker run -d --rm --name {name} -p 127.0.0.1::5000 registry:2"
        ));
        assert!(
            started.status.success(),
            "temporary registry did not start:\n{}",
            String::from_utf8_lossy(&started.stderr)
        );
        let published = server.ssh(&format!("docker port {name} 5000/tcp"));
        assert!(
            published.status.success(),
            "temporary registry port was not published:\n{}",
            String::from_utf8_lossy(&published.stderr)
        );
        let binding = String::from_utf8_lossy(&published.stdout);
        let port = binding
            .trim()
            .rsplit_once(':')
            .map(|(_, port)| port)
            .filter(|port| !port.is_empty())
            .unwrap_or_else(|| panic!("unexpected registry port: {binding}"));
        (RemoteRegistry { server, name }, format!("127.0.0.1:{port}"))
    }
}

impl Drop for RemoteRegistry<'_> {
    fn drop(&mut self) {
        let _ = self.server.ssh(&format!(
            "docker rm -f {} >/dev/null 2>&1 || true",
            self.name
        ));
    }
}

fn bake_workspace(server: &TestServer) -> Workspace {
    let ws = Workspace::new();
    std::fs::remove_file(ws.project.join("compose.yaml")).unwrap();
    let init = ws
        .ulak(server)
        .args(["init", &server.alias])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "Compose-free init failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    ws
}

fn write_bake_project(ws: &Workspace, image: &str) {
    ws.write("alpha/marker.txt", "ALPHA-CONTEXT\n");
    ws.write("beta/marker.txt", "BETA-CONTEXT\n");
    ws.write("shared/shared.txt", "SHARED-CONTEXT\n");
    ws.write("secrets/token file", "s3cr3t-value\n");

    // Multi-stage: a secret never lands in a layer, so copying what it produced is the
    // only way to observe that it arrived.
    ws.write(
        "alpha/Dockerfile",
        "FROM alpine:3.20 AS build\n\
         RUN --mount=type=secret,id=token cp /run/secrets/token /seen.txt\n\
         FROM scratch\n\
         COPY --from=build /seen.txt /seen.txt\n\
         COPY marker.txt /marker.txt\n",
    );
    ws.write(
        "beta/Dockerfile",
        "FROM scratch\n\
         COPY --from=shared shared.txt /shared.txt\n\
         COPY marker.txt /marker.txt\n",
    );
    ws.write(
        "gamma/Dockerfile",
        "FROM scratch\nCOPY marker.txt /marker.txt\n",
    );
    ws.write("gamma/marker.txt", "GAMMA-CONTEXT\n");

    ws.write(
        "docker-bake.hcl",
        &format!(
            r#"
group "default" {{ targets = ["alpha", "beta", "gamma"] }}

target "alpha" {{
  context = "alpha"
  secret  = ["id=token,src=secrets/token file"]
  output  = ["type=local,dest=dist/alpha"]
}}

target "beta" {{
  context  = "beta"
  contexts = {{ shared = "shared" }}
  output   = ["type=local,dest=dist/beta"]
}}

# Loads into whichever daemon runs the build, which is how this test
# proves the build happened over there and not here.
target "gamma" {{
  context = "gamma"
  tags    = ["{image}"]
  output  = ["type=docker"]
}}
"#
        ),
    );
}

#[test]
fn listing_targets_uses_the_servers_buildx_without_local_docker() {
    let Some(server) = TestServer::start() else {
        return;
    };
    let ws = bake_workspace(&server);
    ws.write(
        "docker-bake.hcl",
        "group \"default\" { targets = [\"api\", \"web\"] }\n\
         target \"api\" { dockerfile-inline = \"FROM scratch\\n\" }\n\
         target \"web\" { dockerfile-inline = \"FROM scratch\\n\" }\n",
    );

    for argv in [
        &["docker", "bake", "--list=targets"][..],
        &["docker", "buildx", "bake", "--list=targets"][..],
        &["docker", "builder", "bake", "--list=targets"][..],
    ] {
        let out = bake_cmd(&ws, &server).args(argv).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "server-side {argv:?} failed:\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        for target in ["api", "web", "default"] {
            assert!(
                stdout.contains(target),
                "{target} missing from {argv:?}:\n{stdout}"
            );
        }
    }

    let printed = bake_cmd(&ws, &server)
        .args(["docker", "buildx", "bake", "--print"])
        .output()
        .unwrap();
    assert!(
        printed.status.success(),
        "server-side --print failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&printed.stdout),
        String::from_utf8_lossy(&printed.stderr)
    );
    let printed: serde_json::Value =
        serde_json::from_slice(&printed.stdout).expect("buildx --print must remain JSON on stdout");
    assert!(printed.pointer("/target/api").is_some());
    assert!(printed.pointer("/target/web").is_some());
    assert_no_local_docker(&ws);
    ws.forget_on_server(&server);
}

#[test]
fn a_compose_include_is_discovered_during_the_remote_bootstrap() {
    let Some(server) = TestServer::start() else {
        return;
    };
    let ws = bake_workspace(&server);
    ws.write(
        "compose.yaml",
        "include:\n  - \"middle file.yaml\"\nservices: {}\n",
    );
    ws.write(
        "middle file.yaml",
        "include:\n  - \"nested/extra file.yaml\"\nservices: {}\n",
    );
    ws.write(
        "nested/extra file.yaml",
        "services:\n  extra:\n    build:\n      context: api\n",
    );
    ws.write("nested/api/marker.txt", "INCLUDED-CONTEXT\n");
    ws.write(
        "nested/api/Dockerfile",
        "FROM scratch\nCOPY marker.txt /marker.txt\n",
    );

    let out = bake_cmd(&ws, &server)
        .args([
            "docker",
            "bake",
            "extra",
            "--set",
            "extra.output=type=local,dest=dist/included",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "included Bake definition was not bootstrapped:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(read(&ws, "dist/included/marker.txt"), "INCLUDED-CONTEXT\n");
    assert_no_local_docker(&ws);
    ws.forget_on_server(&server);
}

#[test]
fn a_multi_target_bake_builds_on_the_server_and_brings_its_outputs_home() {
    let Some(server) = TestServer::start() else {
        return;
    };
    server.needs_image("alpine:3.20");
    let ws = bake_workspace(&server);

    let suffix = std::process::id();
    let image = format!("ulak-bake-gamma-{suffix}:test");
    let _cleanup = RemoteImages {
        server: &server,
        images: vec![image.clone()],
    };
    write_bake_project(&ws, &image);

    let out = bake_cmd(&ws, &server)
        .args([
            "docker",
            "bake",
            "--metadata-file",
            "dist/build-metadata.json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "remote bake failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        remote_read(&ws, &server, "dist/alpha/seen.txt"),
        "s3cr3t-value\n",
        "the secret never reached the build"
    );
    assert_eq!(
        remote_read(&ws, &server, "dist/beta/shared.txt"),
        "SHARED-CONTEXT\n",
        "the named additional context did not travel as its own input"
    );
    assert!(
        server
            .ssh(&format!("docker image inspect {image} >/dev/null"))
            .status
            .success(),
        "the bake did not build on the remote daemon"
    );
    // The fixture's daemon lives in its own container: this image existing locally would
    // mean the bake never left.
    assert!(
        !std::process::Command::new("docker")
            .args(["image", "inspect", &image])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
        "the image was built on the local daemon, so the bake never reached the server"
    );

    assert_eq!(read(&ws, "dist/alpha/seen.txt"), "s3cr3t-value\n");
    assert_eq!(read(&ws, "dist/alpha/marker.txt"), "ALPHA-CONTEXT\n");
    assert_eq!(read(&ws, "dist/beta/marker.txt"), "BETA-CONTEXT\n");
    assert_eq!(read(&ws, "dist/beta/shared.txt"), "SHARED-CONTEXT\n");
    let local_metadata = read(&ws, "dist/build-metadata.json");
    let parsed_metadata: serde_json::Value = serde_json::from_str(&local_metadata)
        .expect("the metadata file brought home must contain Buildx JSON");
    assert!(
        parsed_metadata
            .as_object()
            .is_some_and(|map| !map.is_empty()),
        "Buildx returned an empty metadata object"
    );
    assert_eq!(
        remote_read(&ws, &server, "dist/build-metadata.json"),
        local_metadata,
        "the metadata brought home differs from the server's result"
    );
    assert_no_local_docker(&ws);

    ws.forget_on_server(&server);
}

#[test]
fn a_named_context_spelled_cwd_travels_and_still_resolves_over_there() {
    let Some(server) = TestServer::start() else {
        return;
    };
    let ws = bake_workspace(&server);

    ws.write("lib/lib.txt", "CWD-SCHEME-CONTEXT\n");
    ws.write("svc/marker.txt", "SVC-CONTEXT\n");
    ws.write(
        "svc/Dockerfile",
        "FROM scratch\n\
         COPY --from=lib lib.txt /lib.txt\n\
         COPY marker.txt /marker.txt\n",
    );
    ws.write(
        "docker-bake.hcl",
        r#"
target "svc" {
  context  = "svc"
  contexts = { lib = "cwd://lib" }
  output   = ["type=local,dest=dist/svc"]
}
"#,
    );

    let out = bake_cmd(&ws, &server)
        .args(["docker", "bake", "svc"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the cwd:// named context never reached the server:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        remote_read(&ws, &server, "dist/svc/lib.txt"),
        "CWD-SCHEME-CONTEXT\n",
        "the context spelled cwd:// did not travel as an input of its own"
    );
    assert_eq!(read(&ws, "dist/svc/lib.txt"), "CWD-SCHEME-CONTEXT\n");
    assert_no_local_docker(&ws);

    ws.forget_on_server(&server);
}

#[test]
fn a_bake_run_from_a_subdirectory_resolves_against_that_directory() {
    let Some(server) = TestServer::start() else {
        return;
    };
    let ws = bake_workspace(&server);

    // Both `app` and `stack/app` exist, so a bake resolved against the wrong directory
    // builds the wrong one instead of failing.
    ws.write("app/marker.txt", "ROOT-APP-WRONG\n");
    ws.write(
        "app/Dockerfile",
        "FROM scratch\nCOPY marker.txt /marker.txt\n",
    );
    ws.write("stack/app/marker.txt", "SUBDIR-APP-RIGHT\n");
    ws.write(
        "stack/app/Dockerfile",
        "FROM scratch\nCOPY marker.txt /marker.txt\n",
    );
    ws.write(
        "stack/docker-bake.hcl",
        "target \"app\" {\n  \
           context = \"app\"\n  \
           output  = [\"type=local,dest=dist/out\"]\n\
         }\n",
    );

    let definition = ws.project.join("stack/docker-bake.hcl");
    let mut cmd = bake_cmd(&ws, &server);
    cmd.current_dir(ws.project.join("stack"));
    let out = cmd
        .arg("docker")
        .arg("buildx")
        .arg("bake")
        .arg("-f")
        .arg(&definition)
        .arg("app")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "bake from a subdirectory failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        remote_read(&ws, &server, "stack/dist/out/marker.txt"),
        "SUBDIR-APP-RIGHT\n",
        "the bake resolved its context against the wrong directory on the server"
    );
    assert_eq!(read(&ws, "stack/dist/out/marker.txt"), "SUBDIR-APP-RIGHT\n");
    assert!(
        !ws.project.join("dist").exists(),
        "the output landed at the project root, so cwd was lost in transit"
    );
    assert_no_local_docker(&ws);

    ws.forget_on_server(&server);
}

#[test]
fn a_broken_definition_returns_the_servers_buildx_error_without_local_docker() {
    let Some(server) = TestServer::start() else {
        return;
    };
    let ws = bake_workspace(&server);
    ws.write("docker-bake.hcl", "target \"broken\" {\n  context =\n");

    let out = bake_cmd(&ws, &server)
        .args(["docker", "builder", "bake", "broken"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a malformed bake unexpectedly passed"
    );
    assert!(
        stderr.contains("Buildx could not resolve this bake definition")
            && stderr.contains("docker-bake.hcl"),
        "the server's Buildx diagnostic was lost:\n{stderr}"
    );
    assert_no_local_docker(&ws);
    ws.forget_on_server(&server);
}

#[test]
fn bake_flags_reach_buildx_and_change_the_real_remote_result() {
    let Some(server) = TestServer::start() else {
        return;
    };
    let help = server.ssh("docker buildx bake --help");
    assert!(
        help.status.success(),
        "the e2e server's Buildx could not show Bake help:\n{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(
        help.contains("--var"),
        "the e2e server's Buildx is too old for the mandatory current-Bake flag matrix:\n{help}"
    );
    server.needs_image("alpine:3.20");
    // `--sbom=true` runs Buildx's external scanner image, which must be seeded too.
    server.needs_image("docker/buildkit-syft-scanner:stable-1");
    let ws = bake_workspace(&server);
    let suffix = std::process::id();
    let loaded = format!("ulak-bake-loaded-{suffix}:test");
    let (_registry, registry) = RemoteRegistry::start(&server);
    let base = format!("{registry}/ulak-bake-base-{suffix}:test");
    let pushed = format!("{registry}/ulak-bake-pushed-{suffix}:test");
    let _images = RemoteImages {
        server: &server,
        images: vec![loaded.clone(), base.clone(), pushed.clone()],
    };
    let seeded_base = server.ssh(&format!(
        "docker tag alpine:3.20 {base} && docker push {base} >/dev/null"
    ));
    assert!(
        seeded_base.status.success(),
        "the temporary registry could not be seeded:\n{}",
        String::from_utf8_lossy(&seeded_base.stderr)
    );

    ws.write(
        "app/Dockerfile",
        &format!(
            "FROM {base}\n\
         ARG MESSAGE=WRONG\n\
         ARG EXTRA=WRONG\n\
         RUN printf '%s|%s\\n' \"$MESSAGE\" \"$EXTRA\" > /flags.txt\n"
        ),
    );
    ws.write("plain/marker.txt", "PLAIN-FLAG-BUILD\n");
    ws.write(
        "plain/Dockerfile",
        "FROM scratch\nCOPY marker.txt /marker.txt\n",
    );
    ws.write(
        "docker-bake.hcl",
        &format!(
            r#"
variable "MESSAGE" {{ default = "WRONG" }}

target "app" {{
  context = "app"
  args = {{
    MESSAGE = MESSAGE
    EXTRA   = "WRONG"
  }}
  output = ["type=local,dest=dist/flags"]
}}

target "loaded" {{
  context = "plain"
  tags    = ["{loaded}"]
}}

target "pushed" {{
  context = "plain"
  tags    = ["{pushed}"]
}}
"#
        ),
    );

    let built = bake_cmd(&ws, &server)
        .args([
            "docker",
            "buildx",
            "bake",
            "--allow=fs.read=.",
            "--builder=default",
            "--debug",
            "--no-cache",
            "--progress=plain",
            "--provenance=false",
            "--pull",
            "--sbom=false",
            "--var",
            "MESSAGE=FROM_VAR",
            "--set",
            "app.args.EXTRA=FROM_SET",
            "app",
        ])
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "Bake value/control flags failed remotely:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    assert_eq!(read(&ws, "dist/flags/flags.txt"), "FROM_VAR|FROM_SET\n");
    assert!(
        String::from_utf8_lossy(&built.stderr).contains('#'),
        "--progress=plain produced no plain BuildKit progress:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );

    for call in ["--call=check", "--check", "--call=outline"] {
        let checked = bake_cmd(&ws, &server)
            .args(["docker", "bake", call, "app"])
            .output()
            .unwrap();
        assert!(
            checked.status.success(),
            "{call} failed remotely:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&checked.stdout),
            String::from_utf8_lossy(&checked.stderr)
        );
    }

    let load = bake_cmd(&ws, &server)
        .args(["docker", "builder", "bake", "--load", "loaded"])
        .output()
        .unwrap();
    assert!(
        load.status.success(),
        "--load failed remotely:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&load.stdout),
        String::from_utf8_lossy(&load.stderr)
    );
    assert!(
        server
            .ssh(&format!("docker image inspect {loaded} >/dev/null"))
            .status
            .success(),
        "--load did not place the image in the remote daemon"
    );

    let push = bake_cmd(&ws, &server)
        .args([
            "docker",
            "buildx",
            "bake",
            "--push",
            "--provenance=mode=max",
            "--sbom=true",
            "pushed",
        ])
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "--push/--provenance/--sbom failed remotely:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&push.stdout),
        String::from_utf8_lossy(&push.stderr)
    );
    let inspect = server.ssh(&format!("docker buildx imagetools inspect {pushed}"));
    assert!(
        inspect.status.success(),
        "the pushed image is absent from the remote registry:\n{}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    assert!(
        String::from_utf8_lossy(&inspect.stdout).contains("attestation-manifest"),
        "the pushed index contains no provenance/SBOM attestation:\n{}",
        String::from_utf8_lossy(&inspect.stdout)
    );

    assert_no_local_docker(&ws);
    ws.forget_on_server(&server);
}

#[test]
fn a_bake_path_outside_the_workspace_is_reported_and_not_carried() {
    let Some(server) = TestServer::start() else {
        return;
    };
    let ws = bake_workspace(&server);

    let outside = std::env::temp_dir().join(format!("ulak-bake-outside-{}", std::process::id()));
    std::fs::create_dir_all(&outside).unwrap();
    struct Outside(std::path::PathBuf);
    impl Drop for Outside {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _outside = Outside(outside.clone());

    ws.write("app/marker.txt", "APP\n");
    ws.write(
        "app/Dockerfile",
        "FROM scratch\nCOPY marker.txt /marker.txt\n",
    );
    ws.write(
        "docker-bake.hcl",
        &format!(
            "target \"app\" {{\n  \
               context    = \"app\"\n  \
               cache-from = [\"type=local,src={}\"]\n  \
               output     = [\"type=local,dest=dist/out\"]\n\
             }}\n",
            outside.display()
        ),
    );

    let out = bake_cmd(&ws, &server)
        .args(["docker", "bake", "app"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        stderr.contains("outside this workspace"),
        "the outside path was carried or swallowed instead of reported:\n{stderr}"
    );
    let ids = ws.workspace_ids();
    let id = ids.first().expect("a workspace was registered");
    let root = ws.remote_workspace_root(id);
    let listing = server.ssh(&format!("ls {root}/proj"));
    let listing = String::from_utf8_lossy(&listing.stdout);
    assert!(
        listing.contains("app") && !listing.contains("ulak-bake-outside"),
        "the remote workspace is not the project alone:\n{listing}"
    );

    // Buildx may refuse reads outside the working directory without `--allow=fs.read=…`;
    // that refusal is not under test, so the bake's own exit status is not asserted.
    assert_no_local_docker(&ws);

    ws.forget_on_server(&server);
}
