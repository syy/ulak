mod common;

use assert_cmd::Command as AssertCommand;
use common::Workspace;
use std::collections::BTreeSet;

#[test]
fn binary_reports_version() {
    AssertCommand::cargo_bin("ulak")
        .unwrap()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicates::str::contains("ulak"));
}

#[test]
fn completions_generate_for_all_shells() {
    for shell in ["bash", "zsh", "fish"] {
        AssertCommand::cargo_bin("ulak")
            .unwrap()
            .args(["completions", shell])
            .assert()
            .success()
            .stdout(predicates::str::contains("ulak"));
    }

    // Whole command names, never substrings: `contains("rm")` passes while `rmi` exists.
    let help = AssertCommand::cargo_bin("ulak")
        .unwrap()
        .args(["docker", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();

    let mut listed: Vec<&str> = Vec::new();
    let mut sections = 0;
    let mut inside = false;
    for line in help.lines() {
        if line.ends_with("Commands:") {
            inside = true;
            sections += 1;
            continue;
        }
        if !inside {
            continue;
        }
        if line.trim().is_empty() {
            inside = false;
            continue;
        }
        if let Some(name) = line.split_whitespace().next() {
            listed.push(name);
        }
    }
    assert_eq!(
        sections, 3,
        "the tree is grouped Common / Management / Commands, like Docker's own:\n{help}"
    );

    let unique: BTreeSet<_> = listed.iter().copied().collect();
    assert_eq!(
        unique.len(),
        listed.len(),
        "a command is listed twice: {listed:?}"
    );

    for must in [
        "build",
        "compose",
        "image",
        "info",
        "inspect",
        "network",
        "ps",
        "rm",
        "rmi",
        "stop",
        "volume",
        "run",
        "exec",
        "logs",
        "cp",
        "container",
        "system",
        "save",
        "load",
        "attach",
        "start",
        "context",
    ] {
        assert!(
            unique.contains(must),
            "`{must}` is missing from `ulak docker --help`:\n{help}"
        );
    }
}

#[test]
fn misplaced_commands_point_to_the_branch_that_really_exists() {
    for command in [
        "build", "network", "image", "info", "ps", "inspect", "stop", "rm", "rmi", "volume",
    ] {
        let out = AssertCommand::cargo_bin("ulak")
            .unwrap()
            .args([command, "argument"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(
            said.contains(&format!("ulak docker {command} argument")),
            "misplaced `{command}` got the wrong guidance:\n{said}"
        );
        assert!(
            !said.contains("docker compose"),
            "a Docker command was mislabeled as Compose:\n{said}"
        );
    }

    AssertCommand::cargo_bin("ulak")
        .unwrap()
        .args(["up", "-d"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("ulak docker compose up -d"));
}

#[test]
fn the_service_switch_in_the_global_config_does_not_break_the_cli() {
    let ws = Workspace::new();
    let global = ws.home.join(".config/ulak");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(
        global.join("config.toml"),
        "[service]\nauto = false\nnotify = false\n",
    )
    .unwrap();

    let out = ws.ulak_alone().arg("status").output().unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !said.contains("unknown field") && !said.contains("not valid Ulak TOML"),
        "the service switch must parse:\n{said}"
    );
    assert!(
        said.contains("ulak init"),
        "the command has to get past the config and reach the thing that is really \
         missing — a host:\n{said}"
    );
}
