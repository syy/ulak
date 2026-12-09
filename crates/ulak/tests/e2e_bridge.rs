//! Every resource carries its scenario's name: the scenarios share one server in parallel.

mod common;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{TestServer, Workspace};

const BASE: &str = "alpine:3.20";

struct Probe<'a> {
    server: &'a TestServer,
    scope: String,
    images: Vec<String>,
    containers: Vec<String>,
    secrets: Vec<String>,
    configs: Vec<String>,
}

impl Probe<'_> {
    fn new<'a>(server: &'a TestServer, what: &str) -> Probe<'a> {
        Probe {
            server,
            scope: format!("{}-{what}", std::process::id()),
            images: Vec::new(),
            containers: Vec::new(),
            secrets: Vec::new(),
            configs: Vec::new(),
        }
    }

    fn name(&self, what: &str) -> String {
        format!("ulak-bridge-{what}-{}", self.scope)
    }

    fn image(&mut self) -> String {
        let image = format!("{}:test", self.name("img"));
        self.images.push(image.clone());
        let out = self.server.ssh(&format!(
            "set -e; d=$(mktemp -d); \
             printf 'BRIDGE-MARKER\\n' > \"$d/marker\"; \
             printf 'FROM scratch\\nCOPY marker /marker\\n' > \"$d/Dockerfile\"; \
             docker build -q -t {image} \"$d\" >/dev/null; \
             rm -rf \"$d\"",
            image = q(&image),
        ));
        assert!(
            out.status.success(),
            "could not build the probe image on the server:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        image
    }

    fn tag(&mut self, what: &str) -> String {
        let image = format!("{}:test", self.name(what));
        self.images.push(image.clone());
        image
    }

    fn container(&mut self) -> String {
        let name = self.name("ctr");
        self.containers.push(name.clone());
        self.server.needs_image(BASE);
        let out = self.server.ssh(&format!(
            "set -e; \
             docker run -d --name {c} {BASE} sleep 900 >/dev/null; \
             docker exec {c} mkdir -p /existing/dir /from/tree; \
             docker exec {c} sh -c 'printf DOWN-BODY > /from/plain.txt && \
             chmod 741 /from/plain.txt && printf INNER-DOWN > /from/tree/inner.txt'",
            c = q(&name),
        ));
        assert!(
            out.status.success(),
            "could not start the probe container on the server:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        name
    }

    fn secret(&mut self) -> String {
        let name = self.name("secret");
        self.secrets.push(name.clone());
        name
    }

    fn config(&mut self) -> String {
        let name = self.name("config");
        self.configs.push(name.clone());
        name
    }
}

impl Drop for Probe<'_> {
    fn drop(&mut self) {
        let mut removals: Vec<String> = Vec::new();
        removals.extend(self.containers.iter().map(|c| format!("docker rm -f {c}")));
        removals.extend(
            self.images
                .iter()
                .map(|i| format!("docker image rm -f {i}")),
        );
        removals.extend(self.secrets.iter().map(|s| format!("docker secret rm {s}")));
        removals.extend(self.configs.iter().map(|c| format!("docker config rm {c}")));
        let script = removals
            .iter()
            .map(|r| format!("{r} >/dev/null 2>&1 || true"))
            .collect::<Vec<_>>()
            .join("; ");
        self.server.ssh(&script);
    }
}

fn wired(server: &TestServer) -> Workspace {
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws
}

#[test]
fn a_saved_archive_arrives_byte_for_byte() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "save-bytes");
    let image = probe.image();

    let want = members_on_the_server(&server, &format!("docker save {}", q(&image)));

    let out = ws
        .ulak(&server)
        .args(["docker", "save", "-o", "round-trip.tar", &image])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`ulak docker save -o round-trip.tar {image}` failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let local = ws.project.join("round-trip.tar");
    let manifest = manifest_body_of(&local);
    assert_eq!(
        runnable(&members_of(&local), &manifest),
        runnable(&want, &manifest),
        "the archive changed in transit — {} bytes arrived and their contents are not the \
         server's",
        size_of_file(&local)
    );
    no_partial_archive_outlived_it(&ws);

    ws.forget_on_server(&server);
}

#[test]
fn the_saved_archive_is_here_and_not_on_the_server() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "save-here");
    let image = probe.image();
    // Scenario-unique: the check below searches the whole server for this name.
    let archive = format!("{}.tar", probe.name("here"));

    ws.ulak(&server)
        .args(["docker", "save", "-o", &archive, &image])
        .assert()
        .success();

    let here = ws.project.join(&archive);
    assert!(
        here.is_file(),
        "{archive} is not in the directory the command ran from ({}); that directory holds {:?}",
        ws.project.display(),
        siblings(&here)
    );

    // ssh lands in the home directory, so a forwarded `-o …` would put the archive there.
    let stray = server.ssh(&format!(
        "ls -la ~/{archive} 2>/dev/null; find ~/.ulak -name {} -print 2>/dev/null",
        q(&archive)
    ));
    let found = String::from_utf8_lossy(&stray.stdout);
    assert!(
        found.trim().is_empty(),
        "the server is holding a {archive} it should never have seen:\n{found}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_removed_image_comes_back_from_the_local_archive() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "load");
    let image = probe.image();

    ws.ulak(&server)
        .args(["docker", "save", "-o", "round-trip.tar", &image])
        .assert()
        .success();

    server.ssh(&format!("docker image rm -f {}", q(&image)));
    assert!(
        !has_image(&server, &image),
        "the image must be gone before the load, or this scenario proves nothing"
    );

    let out = ws
        .ulak(&server)
        .args(["docker", "load", "-i", "round-trip.tar"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`ulak docker load -i round-trip.tar` failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        has_image(&server, &image),
        "the server still does not have {image} after loading the archive that was saved from it"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_failed_save_leaves_the_archive_you_already_had_and_makes_no_new_one() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "keep");
    let image = probe.image();

    let keep = ws.project.join("keep.tar");
    std::fs::write(&keep, "PRECIOUS-BACKUP").expect("write keep.tar");

    for target in ["keep.tar", "half.tar"] {
        let out = ws
            .ulak(&server)
            .args(["docker", "save", "-o", target, "ulak-no-such-image:nope"])
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "saving an image that does not exist must fail; `-o {target}` exited {:?}",
            out.status.code()
        );
    }
    assert_local_file(&keep, "PRECIOUS-BACKUP", None);
    let half = ws.project.join("half.tar");
    assert!(
        !half.exists(),
        "half.tar survived a failed save, {} bytes of it — the next `docker load` is where \
         that would have been discovered",
        size_of_file(&half)
    );
    no_partial_archive_outlived_it(&ws);

    // The successful save stops this from passing by never writing anything.
    ws.ulak(&server)
        .args(["docker", "save", "-o", "keep.tar", &image])
        .assert()
        .success();
    assert!(
        size_of_file(&keep) > 1024,
        "the successful save left {} bytes at keep.tar",
        size_of_file(&keep)
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_failing_bridge_command_returns_dockers_own_code() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "exitcode");
    let image = probe.image();

    // Docker answers an unknown flag with 125 and a missing image with 1; only 125 is distinctive.
    let asked = server.ssh(&format!(
        "docker save --ulak-no-such-flag {} >/dev/null 2>&1; echo $?",
        q(&image)
    ));
    let dockers_own: i32 = first_word(&asked)
        .parse()
        .expect("the server should print an exit code");
    assert_ne!(
        dockers_own, 1,
        "this scenario needs a code other than 1 to mean anything, and Docker now answers an \
         unknown flag with 1 — pick a different failure"
    );

    let out = ws
        .ulak(&server)
        .args([
            "docker",
            "save",
            "-o",
            "never.tar",
            "--ulak-no-such-flag",
            &image,
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(dockers_own),
        "Docker exited {dockers_own} on the server and ulak reported {:?}:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !ws.project.join("never.tar").exists(),
        "never.tar was left behind by a command that never produced one"
    );

    ws.forget_on_server(&server);
}

#[test]
fn the_stream_forms_still_use_our_own_stdio() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "stream");
    let image = probe.image();

    let want = members_on_the_server(&server, &format!("docker save {}", q(&image)));

    let streamed = ws.project.join("streamed.tar");
    let sink = std::fs::File::create(&streamed).expect("create streamed.tar");
    let status = ws
        .ulak_raw(&server)
        .args(["docker", "save", &image])
        .stdout(Stdio::from(sink))
        .status()
        .expect("spawn ulak docker save");
    assert!(status.success(), "`ulak docker save {image} > file` failed");
    let manifest = manifest_body_of(&streamed);
    assert_eq!(
        runnable(&members_of(&streamed), &manifest),
        runnable(&want, &manifest),
        "the streamed archive changed in transit — {} bytes reached our stdout and their \
         contents are not the server's",
        size_of_file(&streamed)
    );

    server.ssh(&format!("docker image rm -f {}", q(&image)));
    assert!(
        !has_image(&server, &image),
        "the image must be gone before the load, or this scenario proves nothing"
    );

    let source = std::fs::File::open(&streamed).expect("open streamed.tar");
    let status = ws
        .ulak_raw(&server)
        .args(["docker", "load"])
        .stdin(Stdio::from(source))
        .status()
        .expect("spawn ulak docker load");
    assert!(status.success(), "`ulak docker load < file` failed");
    assert!(
        has_image(&server, &image),
        "the server still does not have {image} after `ulak docker load < file`"
    );

    ws.forget_on_server(&server);
}

#[test]
fn copying_up_lands_where_docker_would_have_put_it() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "cp-up");
    let container = probe.container();

    ws.write("cp-up/plain.txt", "PLAIN-UP\n");
    // 0741 survives a 022 umask, so a wrong mode means it was dropped, not masked.
    chmod(&ws.project.join("cp-up/plain.txt"), 0o741);

    ws.ulak(&server)
        .args(["docker", "cp", "cp-up/plain.txt"])
        .arg(format!("{container}:/existing/dir/"))
        .assert()
        .success();
    assert_in_container(
        &server,
        &container,
        "/existing/dir/plain.txt",
        "PLAIN-UP\n",
        Some("741"),
    );

    ws.ulak(&server)
        .args(["docker", "cp", "cp-up/plain.txt"])
        .arg(format!("{container}:/existing/dir/renamed.txt"))
        .assert()
        .success();
    assert_in_container(
        &server,
        &container,
        "/existing/dir/renamed.txt",
        "PLAIN-UP\n",
        None,
    );

    ws.write("cp-up/tree/inner.txt", "INNER-UP\n");
    ws.ulak(&server)
        .args(["docker", "cp", "cp-up/tree"])
        .arg(format!("{container}:/existing/dir"))
        .assert()
        .success();
    assert_in_container(
        &server,
        &container,
        "/existing/dir/tree/inner.txt",
        "INNER-UP\n",
        None,
    );

    ws.forget_on_server(&server);
}

#[test]
fn copying_down_lands_where_docker_would_have_put_it() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "cp-down");
    let container = probe.container();

    let landing = ws.project.join("landing");
    std::fs::create_dir_all(&landing).expect("mkdir landing");
    // The remote tar's first entry is a 0700 mktemp dir and `tar -xp` lands that mode on the
    // destination; real `docker cp` never changes it.
    chmod(&landing, 0o755);

    ws.ulak(&server)
        .args(["docker", "cp"])
        .arg(format!("{container}:/from/plain.txt"))
        .arg("landing")
        .assert()
        .success();
    assert_local_file(
        &ws.project.join("landing/plain.txt"),
        "DOWN-BODY",
        Some(0o741),
    );
    assert_eq!(mode_of(&landing), 0o755, "after a file copy INTO it");

    ws.ulak(&server)
        .args(["docker", "cp"])
        .arg(format!("{container}:/from/plain.txt"))
        .arg("landing/renamed.txt")
        .assert()
        .success();
    assert_local_file(&ws.project.join("landing/renamed.txt"), "DOWN-BODY", None);
    assert_eq!(mode_of(&landing), 0o755, "after a renaming file copy");

    ws.ulak(&server)
        .args(["docker", "cp"])
        .arg(format!("{container}:/from/tree"))
        .arg("landing")
        .assert()
        .success();
    assert_local_file(
        &ws.project.join("landing/tree/inner.txt"),
        "INNER-DOWN",
        None,
    );
    assert_eq!(mode_of(&landing), 0o755, "after a directory copy INTO it");
    let sent = mode_in_container(&server, &container, "/from/tree");
    assert_eq!(
        mode_of(&ws.project.join("landing/tree")),
        sent,
        "the copied directory arrived with a different mode from the one it left with"
    );

    ws.forget_on_server(&server);
}

#[test]
fn names_with_a_space_or_a_quote_survive_the_shell() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "odd-names");
    let container = probe.container();
    std::fs::create_dir_all(ws.project.join("landing")).expect("mkdir landing");

    for name in ["with space.txt", "it's.txt", "data."] {
        ws.write(&format!("odd/{name}"), "ODD-NAME\n");
        ws.ulak(&server)
            .args(["docker", "cp"])
            .arg(format!("./odd/{name}"))
            .arg(format!("{container}:/existing/dir/"))
            .assert()
            .success();
        assert_in_container(
            &server,
            &container,
            &format!("/existing/dir/{name}"),
            "ODD-NAME\n",
            None,
        );
    }

    for name in ["with space.txt", "it's.txt", "data."] {
        ws.ulak(&server)
            .args(["docker", "cp"])
            .arg(format!("{container}:/existing/dir/{name}"))
            .arg("landing")
            .assert()
            .success();
        assert_local_file(
            &ws.project.join(format!("landing/{name}")),
            "ODD-NAME\n",
            None,
        );
    }

    ws.forget_on_server(&server);
}

#[test]
fn a_copy_can_be_a_stream_at_either_end() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "cp-stream");
    let container = probe.container();

    let from_stdout = ws.project.join("from-stdout.tar");
    let sink = std::fs::File::create(&from_stdout).expect("create from-stdout.tar");
    let status = ws
        .ulak_raw(&server)
        .args(["docker", "cp"])
        .arg(format!("{container}:/from/plain.txt"))
        .arg("-")
        .stdout(Stdio::from(sink))
        .status()
        .expect("spawn ulak docker cp to stdout");
    assert!(
        status.success(),
        "`ulak docker cp ctr:/from/plain.txt -` failed"
    );
    let members = tar_members(&from_stdout);
    assert!(
        members.iter().any(|m| m.ends_with("plain.txt")),
        "`cp … -` should have written a tar of plain.txt to stdout; it wrote {members:?}"
    );

    ws.write("stdin-src/from-stdin.txt", "VIA-STDIN\n");
    let packed = ws.project.join("to-stdin.tar");
    pack(&ws.project.join("stdin-src"), "from-stdin.txt", &packed);
    let source = std::fs::File::open(&packed).expect("open to-stdin.tar");
    let status = ws
        .ulak_raw(&server)
        .args(["docker", "cp", "-"])
        .arg(format!("{container}:/existing/dir"))
        .stdin(Stdio::from(source))
        .status()
        .expect("spawn ulak docker cp from stdin");
    assert!(
        status.success(),
        "`ulak docker cp - ctr:/existing/dir` failed"
    );
    assert_in_container(
        &server,
        &container,
        "/existing/dir/from-stdin.txt",
        "VIA-STDIN\n",
        None,
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_send_that_could_not_read_everything_says_what_landed() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "half-send");
    let container = probe.container();

    ws.write("partial/readable.txt", "READABLE\n");
    ws.write("partial/locked.txt", "LOCKED\n");
    chmod(&ws.project.join("partial/locked.txt"), 0o000);

    let out = ws
        .ulak(&server)
        .args(["docker", "cp", "partial"])
        .arg(format!("{container}:/existing/dir"))
        .output()
        .unwrap();
    // Restore before anything can panic, or the workspace's temp-dir cleanup fails.
    chmod(&ws.project.join("partial/locked.txt"), 0o644);
    let said = String::from_utf8_lossy(&out.stderr).to_string();

    assert!(
        !out.status.success(),
        "a copy that could not read part of its source must fail; it exited {:?}\n{said}",
        out.status.code()
    );
    assert!(
        said.contains("could not read all of partial"),
        "the source that could not be read whole has to be named:\n{said}"
    );
    assert!(
        said.contains(&format!("{container}:/existing/dir")) && said.contains("has changed"),
        "the container destination has already been written to, and the message is the \
         only place that can say so:\n{said}"
    );
    // Which members survive an interrupted pack varies by tar; assert only that something landed.
    assert!(
        server
            .ssh(&format!(
                "docker exec {c} test -e /existing/dir/partial",
                c = q(&container)
            ))
            .status
            .success(),
        "nothing reached the container, so the message's promise that some of it did \
         is the wrong warning; /existing/dir holds:\n{}",
        listing(&server, &container, "/existing/dir")
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_double_dash_makes_a_dash_leading_path_reachable() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "double-dash");
    let container = probe.container();

    ws.write("-dashed.txt", "DASH-LEADING\n");
    ws.ulak(&server)
        .args(["docker", "cp", "--", "-dashed.txt"])
        .arg(format!("{container}:/existing/dir/"))
        .assert()
        .success();
    assert_in_container(
        &server,
        &container,
        "/existing/dir/-dashed.txt",
        "DASH-LEADING\n",
        None,
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_trailing_slash_dot_copies_the_contents_both_ways() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "slash-dot");
    let container = probe.container();

    ws.write("dotted/inner.txt", "CONTENTS-UP\n");
    ws.ulak(&server)
        .args(["docker", "cp", "dotted/."])
        .arg(format!("{container}:/existing/dir"))
        .assert()
        .success();
    assert_in_container(
        &server,
        &container,
        "/existing/dir/inner.txt",
        "CONTENTS-UP\n",
        None,
    );
    let stray = server.ssh(&format!(
        "docker exec {c} test -e /existing/dir/dotted && echo present",
        c = q(&container),
    ));
    assert!(
        String::from_utf8_lossy(&stray.stdout).trim().is_empty(),
        "`cp dotted/. ctr:/existing/dir` copied the directory instead of what is in it"
    );

    ws.ulak(&server)
        .args(["docker", "cp"])
        .arg(format!("{container}:/from/tree/."))
        .arg("contents")
        .assert()
        .success();
    assert_local_file(&ws.project.join("contents/inner.txt"), "INNER-DOWN", None);
    assert!(
        !ws.project.join("contents/tree").exists(),
        "`cp ctr:/from/tree/. contents` copied the directory instead of what is in it"
    );

    // Real `docker cp ctr:/no/such/path/. ./fresh` exits 1 and leaves `./fresh` uncreated.
    let out = ws
        .ulak(&server)
        .args(["docker", "cp"])
        .arg(format!("{container}:/no/such/path/."))
        .arg("fresh")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "copying a path the container does not have must fail; it exited {:?}\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !ws.project.join("fresh").exists(),
        "`fresh` was created for a copy that never happened, and nothing will ever \
         take it back: it holds {:?}",
        siblings(&ws.project.join("fresh/anything"))
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_dangling_symlink_travels_as_the_broken_link_it_is() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "dangling");
    let container = probe.container();

    let link = ws.project.join("dangling");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink("/nowhere/at/all", &link).expect("make a dangling symlink");

    ws.ulak(&server)
        .args(["docker", "cp", "dangling"])
        .arg(format!("{container}:/existing/dir/"))
        .assert()
        .success();

    let target = server.ssh(&format!(
        "docker exec {c} readlink /existing/dir/dangling",
        c = q(&container),
    ));
    assert_eq!(
        String::from_utf8_lossy(&target.stdout).trim(),
        "/nowhere/at/all",
        "the link arrived pointing somewhere else, or arrived as a file; {} holds:\n{}",
        "/existing/dir",
        listing(&server, &container, "/existing/dir"),
    );

    ws.forget_on_server(&server);
}

#[test]
fn archive_mode_carries_the_ownership_that_staging_drops() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "archive-mode");
    let container = probe.container();

    ws.write("archived/owned.txt", "ARCHIVE-MODE\n");
    let mine = owner_of(&ws.project.join("archived/owned.txt"));

    ws.ulak(&server)
        .args(["docker", "cp", "-a", "archived/owned.txt"])
        .arg(format!("{container}:/existing/dir"))
        .assert()
        .success();
    let landed = first_word(&server.ssh(&format!(
        "docker exec {c} stat -c %u:%g /existing/dir/owned.txt",
        c = q(&container),
    )));
    assert_eq!(
        landed, mine,
        "`cp -a` is supposed to carry uid and gid: the file is {mine} here and arrived {landed}"
    );

    // pflag bundles shorthands: `-aL` is `-a -L`, which docker accepts.
    ws.write("archived/bundled.txt", "BUNDLED\n");
    ws.ulak(&server)
        .args(["docker", "cp", "-aL", "archived/bundled.txt"])
        .arg(format!("{container}:/existing/dir"))
        .assert()
        .success();
    assert_in_container(
        &server,
        &container,
        "/existing/dir/bundled.txt",
        "BUNDLED\n",
        None,
    );

    // A tar on stdin can only be unpacked into a directory, so `-a` cannot rename.
    let out = ws
        .ulak(&server)
        .args(["docker", "cp", "-a", "archived/owned.txt"])
        .arg(format!("{container}:/existing/dir/renamed-by-a.txt"))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success(),
        "`cp -a` to a destination that is not a directory must fail; it succeeded"
    );
    assert!(
        said.contains("must be a directory"),
        "the refusal should be Docker's own sentence, not ours; it said:\n{said}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn an_unpack_that_fails_leaves_a_new_destination_uncreated() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "bad-unpack");
    let container = probe.container();
    let made = server.ssh(&format!(
        "docker exec {c} sh -c 'mkdir -p /unpackable && echo fine > /unpackable/fine.txt'",
        c = q(&container),
    ));
    assert!(
        made.status.success(),
        "could not make the tree to copy:\n{}",
        String::from_utf8_lossy(&made.stderr)
    );

    let mut cmd = ws.ulak(&server);
    cmd.env("PATH", path_with_a_tar_that_fails_halfway(&ws, &server));
    let out = cmd
        .args(["docker", "cp"])
        .arg(format!("{container}:/unpackable"))
        .arg("landing-new")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success(),
        "a copy whose unpack failed must fail; it exited {:?}\n{said}",
        out.status.code()
    );
    assert!(
        said.contains("nothing at the destination was changed"),
        "the staged branch is the one that CAN promise this, and should say so; it \
         exited {:?} and said:\nstdout: {}\nstderr: {said}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
    );
    assert!(
        !ws.project.join("landing-new").exists(),
        "landing-new was created out of a copy that never finished; it holds {:?}",
        siblings(&ws.project.join("landing-new/anything"))
    );
    assert!(
        staging_dirs_in(&ws.project).is_empty(),
        "a local staging directory outlived the copy: {:?}",
        staging_dirs_in(&ws.project)
    );

    ws.forget_on_server(&server);
}

#[test]
fn an_unpack_that_fails_into_an_existing_directory_says_so() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "bad-unpack-existing");
    let container = probe.container();

    let landing = ws.project.join("landing-existing");
    std::fs::create_dir_all(&landing).expect("mkdir landing-existing");
    // Unwritable, so tar cannot create the tree it was handed.
    chmod(&landing, 0o500);

    let out = ws
        .ulak(&server)
        .args(["docker", "cp"])
        .arg(format!("{container}:/from/tree"))
        .arg("landing-existing")
        .output()
        .unwrap();
    // Restore before anything can panic, or the workspace's temp-dir cleanup fails.
    chmod(&landing, 0o755);

    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success(),
        "a copy whose unpack failed must fail; it exited {:?}",
        out.status.code()
    );
    assert!(
        said.contains("may already be in") && said.contains("landing-existing"),
        "extracting into an existing destination cannot promise it is untouched, and the \
         message has to name the directory:\n{said}"
    );

    ws.forget_on_server(&server);
}

// Staging dirs are shared by all scenarios, so poll: an in-flight copy's dir goes away.
#[test]
fn a_finished_copy_leaves_nothing_staged_on_the_server() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "staging");
    let container = probe.container();

    ws.write("staged/plain.txt", "STAGED\n");
    ws.ulak(&server)
        .args(["docker", "cp", "staged/plain.txt"])
        .arg(format!("{container}:/existing/dir/"))
        .assert()
        .success();
    ws.ulak(&server)
        .args(["docker", "cp"])
        .arg(format!("{container}:/from/plain.txt"))
        .arg("came-home.txt")
        .assert()
        .success();

    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let left = server.ssh("ls -d ~/.ulak/cp.* 2>/dev/null");
        let found = String::from_utf8_lossy(&left.stdout).trim().to_string();
        if found.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "staging directories outlived their copies:\n{found}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }

    ws.forget_on_server(&server);
}

#[test]
fn a_tarball_is_read_here_and_a_url_is_fetched_there() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "import");
    let imported = probe.tag("imported");
    let exported = probe.name("exp");
    probe.containers.push(exported.clone());

    ws.write("rootfs/hello.txt", "IMPORTED-ROOTFS\n");
    let tarball = ws.project.join("rootfs.tar");
    pack(&ws.project.join("rootfs"), ".", &tarball);

    let out = ws
        .ulak(&server)
        .args(["docker", "import", "rootfs.tar", &imported])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`ulak docker import rootfs.tar {imported}` failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        has_image(&server, &imported),
        "the server has no {imported} after importing a tarball from this machine"
    );

    let made = server.ssh(&format!(
        "docker create --name {e} {i} /nothing >/dev/null",
        e = q(&exported),
        i = q(&imported),
    ));
    assert!(
        made.status.success(),
        "could not create a container from the imported image:\n{}",
        String::from_utf8_lossy(&made.stderr)
    );
    ws.ulak(&server)
        .args(["docker", "export", "-o", "exported.tar", &exported])
        .assert()
        .success();
    let members = tar_members(&ws.project.join("exported.tar"));
    assert!(
        members.iter().any(|m| m.ends_with("hello.txt")),
        "the exported filesystem lost the file that was imported into it; it holds {members:?}"
    );

    let out = ws
        .ulak(&server)
        .args([
            "docker",
            "import",
            "https://ulak.invalid/rootfs.tar",
            "ulak-bridge-url:test",
        ])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success(),
        "importing an unreachable URL should fail; it succeeded and said {said}"
    );
    assert!(
        !said.contains("cannot read"),
        "the URL was opened as a local path instead of being handed to the server: {said}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn help_comes_from_docker_and_still_succeeds() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);

    for (command, flag) in [
        (&["save"][..], "--output"),
        (&["secret", "create"][..], "--label"),
    ] {
        let out = ws
            .ulak(&server)
            .arg("docker")
            .args(command)
            .arg("--help")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            out.status.success(),
            "`ulak docker {} --help` exited {:?}:\n{}",
            command.join(" "),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            text.contains("Usage:") && text.contains(flag),
            "`ulak docker {} --help` did not print Docker's own help — {flag} is missing from:\n{text}",
            command.join(" "),
        );
    }

    ws.forget_on_server(&server);
}

#[test]
fn a_secret_reaches_the_daemon_without_being_written_down() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    if !swarm_is_active(&server) {
        if server.is_real_host() {
            // Making a real server a swarm manager is opt-in: `ULAK_TEST_E2E_SWARM=init|skip`.
            match std::env::var("ULAK_TEST_E2E_SWARM").as_deref() {
                Ok("init") => {}
                Ok("skip") => {
                    eprintln!("e2e: skipping secret/config create (ULAK_TEST_E2E_SWARM=skip)");
                    return;
                }
                _ => panic!(
                    "the secret/config route needs a Swarm manager, and this server is not \
                     one. Ulak will not make somebody's real server into a manager on a \
                     test's say-so.\n\
                     Say ULAK_TEST_E2E_SWARM=init if this host is yours and may become one, or \
                     ULAK_TEST_E2E_SWARM=skip and know that the whole Bridge secret route goes \
                     untested on this backend."
                ),
            }
        }
        let init = server.ssh("docker swarm init --advertise-addr 127.0.0.1 >/dev/null");
        assert!(
            init.status.success(),
            "could not put the disposable fixture into Swarm mode:\n{}",
            String::from_utf8_lossy(&init.stderr)
        );
    }

    let ws = wired(&server);
    let mut probe = Probe::new(&server, "secret");
    let secret = probe.secret();
    let config = probe.config();

    ws.write("secrets/api-key.txt", "SECRET-BODY-42");
    let out = ws
        .ulak(&server)
        .args(["docker", "secret", "create", &secret, "secrets/api-key.txt"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`ulak docker secret create {secret} secrets/api-key.txt` failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        server
            .ssh(&format!("docker secret inspect {} >/dev/null", q(&secret)))
            .status
            .success(),
        "the daemon has no secret named {secret}"
    );

    ws.write("secrets/app.conf", "CONFIG-BODY-42");
    let out = ws
        .ulak(&server)
        .args(["docker", "config", "create", &config, "secrets/app.conf"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`ulak docker config create {config} secrets/app.conf` failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stored = server.ssh(&format!(
        "docker config inspect {} --format '{{{{ printf \"%s\" .Spec.Data }}}}'",
        q(&config)
    ));
    assert_eq!(
        String::from_utf8_lossy(&stored.stdout).trim_end(),
        "CONFIG-BODY-42",
        "the config's bytes did not survive the crossing"
    );

    let trail = audit_trail(&ws);
    assert!(
        !trail.contains("SECRET-BODY-42") && !trail.contains("CONFIG-BODY-42"),
        "ulak's own audit trail is holding the bytes it was asked to carry, not write down"
    );
    assert!(
        !trail.contains("api-key.txt") && !trail.contains("app.conf"),
        "the audit trail names a local file that was never meant to reach the server's command line"
    );

    // The whole tree on purpose. On a shared server a workspace an earlier run abandoned can
    // trip it; its path names a temp directory that no longer exists.
    let strays = server
        .ssh("find ~/.ulak \\( -name 'api-key.txt' -o -name 'app.conf' \\) -print 2>/dev/null");
    let found = String::from_utf8_lossy(&strays.stdout);
    assert!(
        found.trim().is_empty(),
        "the secret was written to the server's disk after all:\n{found}\n\
         (if that path is in a workspace this run did not make, an earlier run died \
          before its teardown — check its manifest's local_root and remove it)"
    );

    ws.forget_on_server(&server);
}

fn no_partial_archive_outlived_it(ws: &Workspace) {
    let litter: Vec<String> = std::fs::read_dir(&ws.project)
        .expect("read the project dir")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".ulak-partial"))
        .collect();
    assert!(
        litter.is_empty(),
        "half-written archives were left in the project directory: {litter:?}"
    );
}

fn swarm_is_active(server: &TestServer) -> bool {
    let out = server.ssh("docker info --format '{{.Swarm.LocalNodeState}}'");
    first_word(&out) == "active"
}

fn assert_in_container(
    server: &TestServer,
    container: &str,
    path: &str,
    body: &str,
    mode: Option<&str>,
) {
    let out = server.ssh(&format!(
        "docker exec {c} cat {p}",
        c = q(container),
        p = q(path),
    ));
    assert!(
        out.status.success(),
        "{path} is not in the container; {} holds:\n{}",
        parent_of(path),
        listing(server, container, parent_of(path)),
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        body,
        "{path} arrived with the wrong contents"
    );
    if let Some(mode) = mode {
        let got = first_word(&server.ssh(&format!(
            "docker exec {c} stat -c %a {p}",
            c = q(container),
            p = q(path),
        )));
        assert_eq!(
            got, mode,
            "{path} arrived as mode {got}, not {mode} — the two tar implementations at the ends \
             of this copy do not agree about permission bits"
        );
    }
}

fn assert_local_file(path: &Path, body: &str, mode: Option<u32>) {
    let got = std::fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "{} did not arrive on this machine ({e}); its directory holds {:?}",
            path.display(),
            siblings(path)
        )
    });
    assert_eq!(
        got,
        body,
        "{} arrived with the wrong contents",
        path.display()
    );
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        let got = std::fs::metadata(path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(
            got,
            mode,
            "{} arrived as mode {got:o}, not {mode:o} — the two tar implementations at the ends \
             of this copy do not agree about permission bits",
            path.display()
        );
    }
}

fn listing(server: &TestServer, container: &str, dir: &str) -> String {
    let out = server.ssh(&format!(
        "docker exec {c} ls -la {d}",
        c = q(container),
        d = q(dir),
    ));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn siblings(path: &Path) -> Vec<String> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    std::fs::read_dir(parent)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map(|(head, _)| head).unwrap_or("/")
}

fn q(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', r"'\''"))
}

fn first_word(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string()
}

fn sha256_of(path: &Path) -> String {
    for (program, args) in [("shasum", &["-a", "256"][..]), ("sha256sum", &[][..])] {
        let Ok(out) = Command::new(program).args(args).arg(path).output() else {
            continue;
        };
        if out.status.success() {
            return String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
        }
    }
    panic!(
        "no sha256 tool on this machine (tried shasum and sha256sum) — the byte-for-byte \
         scenarios cannot run without one"
    );
}

// Per member, not whole file: two saves differ in the `blobs/sha256/` entry's mtime.
fn members_of(tarball: &Path) -> Vec<(String, String)> {
    let unpacked = tempfile::TempDir::new().expect("tempdir for unpacking");
    let status = Command::new("tar")
        .arg("-xf")
        .arg(tarball)
        .arg("-C")
        .arg(unpacked.path())
        .status()
        .expect("spawn tar -xf");
    assert!(
        status.success(),
        "{} ({} bytes) could not be unpacked — it is not a whole tar archive",
        tarball.display(),
        size_of_file(tarball)
    );

    let mut members = Vec::new();
    let mut stack = vec![unpacked.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for path in std::fs::read_dir(&dir)
            .expect("read unpacked dir")
            .flatten()
            .map(|e| e.path())
        {
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path
                    .strip_prefix(unpacked.path())
                    .expect("under the unpack dir")
                    .to_string_lossy()
                    .into_owned();
                let sum = sha256_of(&path);
                members.push((rel, sum));
            }
        }
    }
    members.sort();
    members
}

fn members_on_the_server(server: &TestServer, producer: &str) -> Vec<(String, String)> {
    let out = server.ssh(&format!(
        "set -e; d=$(mktemp -d); {producer} | tar -xf - -C \"$d\"; \
         cd \"$d\" && find . -type f -exec sha256sum {{}} + | sort; rm -rf \"$d\""
    ));
    assert!(
        out.status.success(),
        "could not fingerprint `{producer}` on the server; it said:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut members: Vec<(String, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_once("  "))
        .map(|(sum, path)| {
            (
                path.trim_start_matches("./").to_string(),
                sum.trim().to_string(),
            )
        })
        .collect();
    assert!(
        !members.is_empty(),
        "`{producer}` produced an archive with no files in it, so there is nothing to compare"
    );
    members.sort();
    members
}

fn has_image(server: &TestServer, image: &str) -> bool {
    server
        .ssh(&format!("docker image inspect {} >/dev/null", q(image)))
        .status
        .success()
}

fn manifest_body_of(tarball: &Path) -> String {
    let out = Command::new("tar")
        .arg("-xOf")
        .arg(tarball)
        .arg("manifest.json")
        .output()
        .expect("spawn tar -xOf");
    assert!(
        out.status.success(),
        "{} has no manifest.json — it is not an image archive",
        tarball.display()
    );
    String::from_utf8(out.stdout).expect("manifest.json is not UTF-8")
}

// Docker 29's containerd store composes `index.json` at export time, so two saves differ;
// `manifest.json` and the blobs it names are stable.
fn runnable(members: &[(String, String)], manifest: &str) -> Vec<(String, String)> {
    let mut keep = vec!["oci-layout".to_string(), "manifest.json".to_string()];
    // No JSON parser needed: `manifest.json` names blobs by archive path.
    for (i, _) in manifest.match_indices("blobs/sha256/") {
        let hex: String = manifest[i + "blobs/sha256/".len()..]
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if hex.len() == 64 {
            keep.push(format!("blobs/sha256/{hex}"));
        }
    }
    keep.sort();
    keep.dedup();
    let kept: Vec<(String, String)> = members
        .iter()
        .filter(|(path, _)| keep.binary_search(path).is_ok())
        .cloned()
        .collect();
    // Guards against a vacuous pass from a manifest this scan could not read.
    assert!(
        kept.len() >= 4,
        "the archive names no runnable image: kept {kept:?} of {members:?}"
    );
    kept
}

fn size_of_file(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn owner_of(path: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).expect("stat");
    format!("{}:{}", meta.uid(), meta.gid())
}

// Writes one file and drains stdin before exiting 2: an early exit would SIGPIPE the far side.
fn path_with_a_tar_that_fails_halfway(ws: &Workspace, server: &TestServer) -> String {
    let bin = ws.home.join("fake-tar-bin");
    std::fs::create_dir_all(&bin).expect("mkdir fake tar bin");
    let tar = bin.join("tar");
    std::fs::write(
        &tar,
        "#!/bin/sh\n\
         while [ $# -gt 0 ]; do\n\
         \x20 case \"$1\" in -C) shift; into=\"$1\";; esac\n\
         \x20 shift\n\
         done\n\
         mkdir -p \"$into/unpackable\"\n\
         echo half >\"$into/unpackable/fine.txt\"\n\
         cat >/dev/null\n\
         echo 'tar: nodedev: Cannot mknod: Operation not permitted' >&2\n\
         exit 2\n",
    )
    .expect("write fake tar");
    let mut perms = std::fs::metadata(&tar)
        .expect("stat fake tar")
        .permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    std::fs::set_permissions(&tar, perms).expect("chmod fake tar");
    // The server's env PATH, not this process's: it carries the harness's ssh shim.
    let inherited = server
        .env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
    format!("{}:{inherited}", bin.display())
}

fn staging_dirs_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".ulak-cp-"))
                .collect()
        })
        .unwrap_or_default()
}

fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("cannot stat {}: {e}", path.display()))
        .permissions()
        .mode()
        & 0o777
}

fn mode_in_container(server: &TestServer, container: &str, path: &str) -> u32 {
    let out = server.ssh(&format!(
        "docker exec {c} stat -c %a {p}",
        c = q(container),
        p = q(path),
    ));
    let text = first_word(&out);
    u32::from_str_radix(&text, 8)
        .unwrap_or_else(|e| panic!("{path} in the container reported mode {text:?}: {e}"))
}

fn pack(dir: &Path, member: &str, into: &Path) {
    let sink = std::fs::File::create(into).expect("create tarball");
    let status = Command::new("tar")
        // A Linux daemon cannot restore macOS xattrs, which are not under test.
        .env("COPYFILE_DISABLE", "1")
        .arg("--no-xattrs")
        .arg("-C")
        .arg(dir)
        .args(["-cf", "-", "--", member])
        .stdout(Stdio::from(sink))
        .status()
        .expect("spawn tar");
    assert!(
        status.success(),
        "could not pack {member} from {}",
        dir.display()
    );
}

fn tar_members(tarball: &Path) -> Vec<String> {
    let out = Command::new("tar")
        .arg("-tf")
        .arg(tarball)
        .output()
        .expect("spawn tar -tf");
    assert!(
        out.status.success(),
        "{} is not a readable tar archive: {}",
        tarball.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn audit_trail(ws: &Workspace) -> String {
    let mut text = String::new();
    let mut stack = vec![ws.home.join(".local/state/ulak")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for path in entries.flatten().map(|e| e.path()) {
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name() == Some(std::ffi::OsStr::new("commands.jsonl"))
                && let Ok(body) = std::fs::read_to_string(&path)
            {
                text.push_str(&body);
            }
        }
    }
    text
}
