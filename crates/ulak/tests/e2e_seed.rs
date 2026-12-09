mod common;

use std::process::{Command, Stdio};

use common::TestServer;

const SEEDABLE: &str = "alpine:3.20";

const NOWHERE: &str = "ulak-e2e-no-such-image:nowhere";

#[test]
fn an_image_reaches_the_server_from_this_machine_and_not_from_a_registry() {
    let Some(server) = TestServer::shared() else {
        return;
    };

    // Built here moments ago under a tag no registry knows: only one road leads to the server.
    let local_only = format!("ulak-e2e-local-only-{}:test", std::process::id());
    build_here(&local_only);
    let _cleanup = Cleanup {
        server: &server,
        image: local_only.clone(),
    };

    server.needs_image(&local_only);
    assert!(
        server
            .ssh(&format!("docker image inspect {local_only} >/dev/null"))
            .status
            .success(),
        "{local_only} exists in no registry, so it can only have come from this \
         machine — and it did not arrive at all"
    );

    // Its own tag: removing the base image from the server would take it from other binaries.
    let layered = format!("ulak-e2e-layered-{}:test", std::process::id());
    assert!(
        Command::new("docker")
            .args(["tag", SEEDABLE, &layered])
            .status()
            .is_ok_and(|s| s.success()),
        "could not tag this machine's {SEEDABLE}; if it has none:  docker pull {SEEDABLE}"
    );
    let _layered = Cleanup {
        server: &server,
        image: layered.clone(),
    };
    server.needs_image(&layered);
    let ran = server.ssh(&format!("docker run --rm {layered} true"));
    assert!(
        ran.status.success(),
        "the seeded image cannot run a container:\n{}",
        String::from_utf8_lossy(&ran.stderr)
    );
}

#[test]
fn the_fixture_exercises_a_server_ulak_is_not_root_on() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    if server.is_real_host() {
        assert!(
            std::env::var("ULAK_TEST_E2E")
                .unwrap_or_default()
                .starts_with("host:"),
            "the backend reports itself a real host without ULAK_TEST_E2E asking for one"
        );
        return;
    }
    let id = server.ssh("id -un");
    assert_eq!(
        String::from_utf8_lossy(&id.stdout).trim(),
        "dev",
        "the fixture is being driven as root, so no scenario in the suite is exercising \
         a server where a permission can be refused"
    );
}

#[test]
fn an_image_nobody_can_supply_is_named_together_with_the_way_to_get_it() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    assert!(
        !this_machine_has(NOWHERE),
        "{NOWHERE} was supposed to be a name nobody has"
    );

    // Must panic, naming the image and its fix: a skip leaves green over scenarios never run.
    let complaint = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        server.needs_image(NOWHERE);
    }))
    .expect_err("an image nobody has must fail the test, not warn and continue");
    let complaint = complaint
        .downcast_ref::<String>()
        .map(String::as_str)
        .unwrap_or("<panic payload was not a string>");

    assert!(
        complaint.contains(NOWHERE),
        "the missing image must be named:\n{complaint}"
    );
    assert!(
        complaint.contains(&format!("docker pull {NOWHERE}")),
        "the reader must be told exactly how to get it:\n{complaint}"
    );
}

// `FROM scratch`, so building the probe needs no registry either.
fn build_here(tag: &str) {
    let ctx = tempfile::TempDir::new().expect("probe context dir");
    std::fs::write(ctx.path().join("marker"), b"SEED-PROBE\n").unwrap();
    std::fs::write(
        ctx.path().join("Dockerfile"),
        b"FROM scratch\nCOPY marker /marker\n",
    )
    .unwrap();
    let out = Command::new("docker")
        .args(["build", "-q", "-t", tag])
        .arg(ctx.path())
        .output()
        .expect("docker build spawn");
    assert!(
        out.status.success(),
        "could not build the local-only probe image:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Cleanup<'a> {
    server: &'a TestServer,
    image: String,
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        self.server.ssh(&format!(
            "docker image rm -f {} >/dev/null 2>&1 || true",
            self.image
        ));
        let _ = Command::new("docker")
            .args(["image", "rm", "-f", &self.image])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn this_machine_has(image: &str) -> bool {
    Command::new("docker")
        .args(["image", "inspect", image])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
