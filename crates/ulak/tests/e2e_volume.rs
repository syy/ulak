//! `ulak volume copy` against a real daemon: the bytes, modes, symlinks
//! and Compose labels a copy must carry, and the two refusals that keep
//! it from destroying data — onto itself, and over a volume that already
//! holds files without consent.
//!
//! Both ends are the one test server: `--to-name` is what makes a
//! same-server copy legal, and it exercises every leg a two-server copy
//! runs (source helper, pipe through this machine, staged destination,
//! promotion). The scenarios share one server (`TestServer::shared`) and
//! run in parallel, so every volume carries its scenario's own name and a
//! `Volumes` guard removes it however the test ends.

mod common;

use std::process::Output;

use common::{TestServer, Workspace};

/// The product's own helper image (`volume::DEFAULT_IMAGE`), seeded in CI.
const IMAGE: &str = "busybox";

/// Every volume a scenario made, removed on the way out — passing,
/// failing or unwinding. Containers that mount one go first, or Docker
/// refuses to remove the volume.
struct Volumes<'a> {
    server: &'a TestServer,
    names: Vec<String>,
}

impl<'a> Volumes<'a> {
    fn new(server: &'a TestServer) -> Volumes<'a> {
        Volumes {
            server,
            names: Vec::new(),
        }
    }

    /// Remember a name BEFORE anything creates it, so a scenario that
    /// fails halfway still leaves nothing behind.
    fn name(&mut self, what: &str) -> String {
        let name = unique(what);
        self.names.push(name.clone());
        name
    }
}

impl Drop for Volumes<'_> {
    fn drop(&mut self) {
        let script = self
            .names
            .iter()
            .map(|v| {
                format!(
                    "ids=$(docker ps -aq --filter volume={v}); \
                     if [ -n \"$ids\" ]; then docker rm -f $ids >/dev/null 2>&1; fi; \
                     docker volume rm -f {v} >/dev/null 2>&1 || true"
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let _ = self.server.ssh_quiet(&script);
    }
}

/// A name no other scenario on this shared server can be using.
fn unique(what: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        % 1_000_000_000;
    format!(
        "ulak-e2e-vol-{what}-{}-{stamp}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Run `script` in a throwaway helper with `volume` at `/v`, on the
/// server's own daemon — never through ulak, so what it reports is the
/// daemon's truth and not the command under test reading itself.
fn in_volume(server: &TestServer, volume: &str, script: &str) -> Output {
    server.ssh(&format!(
        "docker run --rm --pull never --network none -v {volume}:/v {IMAGE} sh -c {}",
        q(script)
    ))
}

fn must(out: &Output, what: &str) -> String {
    assert!(
        out.status.success(),
        "{what} failed with {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn copy(ws: &Workspace, server: &TestServer, args: &[&str]) -> Output {
    ws.ulak(server)
        .arg("volume")
        .arg("copy")
        .args(args)
        .output()
        .unwrap()
}

fn workspace(server: &TestServer) -> Workspace {
    server.needs_image(IMAGE);
    Workspace::new()
}

/// The headline: a copy carries the file's bytes, its mode, a symlink as
/// a symlink, and the Compose labels that let `compose up` adopt the new
/// volume without warning that it "was not created by Docker Compose".
#[test]
fn a_copy_to_a_new_name_carries_bytes_modes_symlinks_and_compose_labels() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = workspace(&server);
    let mut volumes = Volumes::new(&server);
    let source = volumes.name("src");
    let target = volumes.name("dst");

    must(
        &server.ssh(&format!(
            "docker volume create \
             --label com.docker.compose.project=ulak-e2e-shop \
             --label com.docker.compose.volume=db {source}"
        )),
        "creating the source volume",
    );
    must(
        &in_volume(
            &server,
            &source,
            "set -e; mkdir -p /v/sub; printf 'volume-bytes\\n' > /v/sub/data.txt; \
             chmod 0640 /v/sub/data.txt; printf '#!/bin/sh\\n' > /v/run.sh; \
             chmod 0755 /v/run.sh; ln -s sub/data.txt /v/link",
        ),
        "filling the source volume",
    );

    let out = copy(
        &ws,
        &server,
        &[
            &source,
            "--from",
            &server.alias,
            "--to",
            &server.alias,
            "--to-name",
            &target,
        ],
    );
    must(&out, "ulak volume copy --to-name");

    let seen = must(
        &in_volume(
            &server,
            &target,
            "cat /v/sub/data.txt; stat -c '%a' /v/sub/data.txt; stat -c '%a' /v/run.sh; \
             readlink /v/link; cat /v/link; \
             if [ -e /v/.ulak-copy-incoming ]; then echo STAGE-LEFT; fi",
        ),
        "reading the copied volume",
    );
    assert_eq!(
        seen, "volume-bytes\n640\n755\nsub/data.txt\nvolume-bytes\n",
        "the destination must hold the source's bytes, modes and symlink — and no stage"
    );

    let labels = must(
        &server.ssh(&format!(
            "docker volume inspect -f '{{{{json .Labels}}}}' {target}"
        )),
        "inspecting the copied volume",
    );
    let labels: serde_json::Value = serde_json::from_str(labels.trim()).expect("labels JSON");
    assert_eq!(
        labels["com.docker.compose.project"], "ulak-e2e-shop",
        "{labels}"
    );
    assert_eq!(labels["com.docker.compose.volume"], "db", "{labels}");

    // The source is read, never written.
    let still = must(
        &in_volume(&server, &source, "cat /v/sub/data.txt; ls -A /v"),
        "re-reading the source",
    );
    assert_eq!(still, "volume-bytes\nlink\nrun.sh\nsub\n");
}

/// A volume is never copied onto itself: the stage would land inside the
/// source and `replace` would empty it. Refused before any connection,
/// with the `--to-name` spelling to type instead.
#[test]
fn a_copy_onto_the_same_name_on_the_same_server_is_refused() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = workspace(&server);
    let mut volumes = Volumes::new(&server);
    let source = volumes.name("self");
    must(
        &server.ssh(&format!("docker volume create {source}")),
        "creating the volume",
    );
    must(
        &in_volume(&server, &source, "printf keep-me > /v/precious"),
        "filling the volume",
    );

    let out = copy(
        &ws,
        &server,
        &[&source, "--from", &server.alias, "--to", &server.alias],
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "copying a volume onto itself ran:\n{said}"
    );
    assert!(
        said.contains("the volume keeps its name"),
        "the refusal says why:\n{said}"
    );
    assert!(
        said.contains("--to-name"),
        "and what to type instead:\n{said}"
    );
    assert_eq!(
        must(
            &in_volume(&server, &source, "cat /v/precious; ls -A /v"),
            "re-reading the volume"
        ),
        "keep-meprecious\n",
        "a refused copy must leave the volume exactly as it was"
    );
}

/// A destination that already holds files is REPLACED, never merged, and
/// only with consent: without a terminal and without `--force` the copy
/// is refused and the destination is untouched; with `--force` the old
/// file is gone and the source's bytes are there.
#[test]
fn a_non_empty_destination_needs_force_and_is_then_replaced_not_merged() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = workspace(&server);
    let mut volumes = Volumes::new(&server);
    let source = volumes.name("new");
    let target = volumes.name("old");
    must(
        &server.ssh(&format!(
            "docker volume create {source} && docker volume create {target}"
        )),
        "creating both volumes",
    );
    must(
        &in_volume(&server, &source, "printf 'from-source\\n' > /v/fresh.txt"),
        "filling the source",
    );
    must(
        &in_volume(&server, &target, "printf 'stale\\n' > /v/old.txt"),
        "filling the destination",
    );

    let args = [
        source.as_str(),
        "--from",
        &server.alias,
        "--to",
        &server.alias,
        "--to-name",
        &target,
    ];
    // No terminal: `ui::confirm` answers No, so this is a refusal that
    // names the concern and the consent to type.
    let refused = copy(&ws, &server, &args);
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success(),
        "a non-empty destination was overwritten without consent:\n{said}"
    );
    assert!(
        said.contains(&format!(
            "{target} on {} is not empty (old.txt)",
            server.alias
        )),
        "the refusal names what is in the way:\n{said}"
    );
    assert!(said.contains("--force"), "and the consent to type:\n{said}");
    assert_eq!(
        must(
            &in_volume(&server, &target, "ls -A /v; cat /v/old.txt"),
            "re-reading the refused destination"
        ),
        "old.txt\nstale\n",
        "a refused copy must leave the destination untouched"
    );

    let mut forced: Vec<&str> = args.to_vec();
    forced.push("--force");
    must(&copy(&ws, &server, &forced), "ulak volume copy --force");
    assert_eq!(
        must(
            &in_volume(&server, &target, "ls -A /v; cat /v/fresh.txt"),
            "reading the replaced destination"
        ),
        "fresh.txt\nfrom-source\n",
        "the destination must be replaced — old.txt gone, no stage left — not merged"
    );
}

/// One level of shell quoting for the server's own shell.
fn q(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', r"'\''"))
}
