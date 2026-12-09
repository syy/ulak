//! `ulak config`: which setting is in effect and which layer won it; it never prints a secret.

use std::collections::BTreeMap;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::config::{self, Config, LayerState, Source};
use crate::ui;

pub fn run(globals: &[String], json: bool) -> Result<ExitCode> {
    // Not `Project::locate`: it refuses a layer that will not parse, the very state this command
    // exists to explain.
    let cwd = std::env::current_dir()?
        .canonicalize()
        .context("cannot canonicalize current directory")?;
    let local_workspace = (globals.is_empty()
        && !crate::invocation::compose_environment_is_explicit())
    .then(|| config::workspace_home(&cwd))
    .flatten();
    let (name, home) = match local_workspace {
        Some(home) => (
            home.file_name()
                .map(|n| config::sanitize_name(&n.to_string_lossy())),
            home,
        ),
        None => match crate::invocation::Invocation::capture(globals) {
            Ok(inv) => (
                inv.project_dir
                    .file_name()
                    .map(|n| config::sanitize_name(&n.to_string_lossy())),
                config::find_config_home(&inv.project_dir),
            ),
            Err(e) if globals.is_empty() && config::is_projectless(&e) => (None, cwd),
            Err(e) => return Err(e),
        },
    };
    let resolved = config::resolve_layers(&home, config::global_config_path().as_deref())?;

    let env: BTreeMap<String, String> = std::env::vars().collect();
    let mut report = Report::build(name, &resolved, &env);
    report.declared = crate::management::declared_here()
        .into_iter()
        .map(|(identity, destination)| DeclaredRow {
            drift: match config::drift_of(&resolved.config, &destination) {
                Ok(None) => None,
                Ok(Some(config::DestinationDrift::Configured(_))) => Some("configured"),
                Ok(Some(config::DestinationDrift::Unconfigured)) => Some("unconfigured"),
                Err(_) => Some("invalid"),
            },
            identity,
            destination,
        })
        .collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        report.print();
    }
    Ok(exit_code(report.broken))
}

fn exit_code(broken: bool) -> ExitCode {
    if broken {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[derive(Serialize)]
struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    layers: Vec<LayerRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ignored: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    declared: Vec<DeclaredRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profiles: Option<ProfilesRow>,
    settings: Vec<SettingRow>,
    environment: Vec<EnvRow>,
    #[serde(skip)]
    broken: bool,
}

#[derive(Serialize)]
struct LayerRow {
    label: &'static str,
    path: String,
    state: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pointed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct SettingRow {
    key: &'static str,
    value: String,
    from: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    variable: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
}

#[derive(Serialize)]
struct ProfilesRow {
    defined: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active: Option<ActiveRow>,
}

#[derive(Serialize)]
struct ActiveRow {
    name: String,
    from: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    variable: Option<&'static str>,
    found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct DeclaredRow {
    identity: String,
    destination: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    drift: Option<&'static str>,
}

#[derive(Serialize)]
struct EnvRow {
    name: String,
    /// Absent for a secret: the value never leaves the process.
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<&'static str>,
}

enum Line {
    Out(String),
    Dim(String),
}

impl Report {
    fn build(
        project: Option<String>,
        resolved: &config::Resolved,
        env: &BTreeMap<String, String>,
    ) -> Report {
        let mut broken = false;
        let layers = resolved
            .layers
            .iter()
            .map(|l| {
                let (state, error) = match &l.state {
                    LayerState::Loaded => ("loaded", None),
                    LayerState::Absent => ("absent", None),
                    LayerState::Broken(why) => {
                        broken = true;
                        ("broken", Some(why.clone()))
                    }
                };
                LayerRow {
                    label: l.label,
                    path: l.path.display().to_string(),
                    state,
                    pointed: l.pointed,
                    error,
                }
            })
            .collect();

        let settings = settings_of(&resolved.config)
            .into_iter()
            .map(|(key, value)| {
                let (from, variable, profile) = match resolved.won.of(key) {
                    Source::Default => ("default".to_string(), None, None),
                    Source::File(p) => (p.display().to_string(), None, None),
                    Source::Env(var) => ("env".to_string(), Some(var), None),
                    Source::Flag(flag) => (flag.to_string(), None, None),
                    Source::Profile { name, file } => {
                        (file.display().to_string(), None, Some(name))
                    }
                };
                SettingRow {
                    key,
                    value,
                    from,
                    variable,
                    profile,
                }
            })
            .collect();

        let defined: Vec<String> = resolved.config.profiles.keys().cloned().collect();
        let active = resolved.profile.as_ref().map(|selected| {
            let (from, variable) = match &selected.from {
                Source::Env(var) => ("env".to_string(), Some(*var)),
                _ => (config::PROFILE_FLAG_NAME.to_string(), None),
            };
            ActiveRow {
                name: selected.name.clone(),
                from,
                variable,
                found: selected.found,
                error: (!selected.found).then(|| {
                    ui::flatten(&config::missing_profile(
                        &selected.name,
                        &selected.from,
                        &resolved.config.profiles,
                    ))
                }),
            }
        });
        if active.as_ref().is_some_and(|a| !a.found) {
            broken = true;
        }
        let profiles =
            (!defined.is_empty() || active.is_some()).then_some(ProfilesRow { defined, active });

        Report {
            project,
            layers,
            ignored: resolved
                .ignored
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            declared: Vec::new(),
            profiles,
            settings,
            environment: environment_of(env),
            broken,
        }
    }

    fn print(&self) {
        for line in self.lines(&ui::style_stdout()) {
            match line {
                Line::Out(text) => println!("{text}"),
                Line::Dim(text) => ui::dim(&text),
            }
        }
    }

    fn lines(&self, s: &ui::Style) -> Vec<Line> {
        let mut out = Vec::new();
        out.push(Line::Out(match &self.project {
            Some(name) => format!("{}ulak config{} — {name}", s.bold, s.off),
            None => format!("{}ulak config{} — this machine", s.bold, s.off),
        }));

        out.push(Line::Out(format!("\n{}LAYERS{}", s.bold, s.off)));
        for l in &self.layers {
            let marked = if l.pointed {
                format!("{} (ULAK_CONFIG)", l.path)
            } else {
                l.path.clone()
            };
            out.push(Line::Out(format!(
                "  {:<10} {:<44} {}",
                l.label, marked, l.state
            )));
            if let Some(why) = &l.error {
                for line in why.lines() {
                    out.push(Line::Dim(format!("    {line}")));
                }
            }
        }
        for path in &self.ignored {
            out.push(Line::Out(format!("  {:<10} {:<44} ignored", "stale", path)));
            out.push(Line::Dim(
                "    not read — Ulak's layers live at the config home itself, not under .config/; move or delete it".to_string(),
            ));
        }

        if let Some(profiles) = &self.profiles {
            out.push(Line::Out(format!("\n{}PROFILES{}", s.bold, s.off)));
            if let Some(active) = &profiles.active {
                let from = match active.variable {
                    Some(var) => format!("env ({var})"),
                    None => active.from.clone(),
                };
                let state = if active.found {
                    "active"
                } else {
                    "not defined"
                };
                out.push(Line::Out(format!(
                    "  {:<22} {:<28} ← {from}",
                    active.name, state
                )));
                if let Some(why) = &active.error {
                    for line in why.lines() {
                        out.push(Line::Dim(format!("    {line}")));
                    }
                }
            }
            for name in &profiles.defined {
                if profiles.active.as_ref().is_some_and(|a| &a.name == name) {
                    continue;
                }
                out.push(Line::Out(format!("  {name:<22} {:<28}", "defined")));
            }
        }

        out.push(Line::Out(format!("\n{}SETTINGS{}", s.bold, s.off)));
        for row in &self.settings {
            let from = match (row.variable, &row.profile) {
                (Some(var), _) => format!("env ({var})"),
                (None, Some(name)) => format!("profile {name} ({})", row.from),
                (None, None) => row.from.clone(),
            };
            out.push(Line::Out(format!(
                "  {:<22} {:<28} ← {from}",
                row.key, row.value
            )));
        }

        if !self.declared.is_empty() {
            out.push(Line::Out(format!("\n{}DECLARED{}", s.bold, s.off)));
            for row in &self.declared {
                out.push(Line::Out(format!(
                    "  {:<22} on {}",
                    row.identity, row.destination
                )));
                if row.drift == Some("invalid") {
                    out.push(Line::Dim(
                        "    the configured host above is not a valid SSH destination; Ulak's own commands here refuse until it is fixed".to_string(),
                    ));
                }
                if row.drift == Some("configured") {
                    out.push(Line::Dim(format!(
                        "    a declaration outranks the host above for Ulak's own bare commands here; if {} is gone for good: ulak clean --forget-destination {}",
                        row.destination,
                        crate::ssh::sh_quote(&row.destination)
                    )));
                }
            }
        }

        out.push(Line::Out(format!("\n{}ENVIRONMENT{}", s.bold, s.off)));
        if self.environment.is_empty() {
            out.push(Line::Out("  no ULAK_* variables are set".to_string()));
        }
        for row in &self.environment {
            // A list variable holds newlines; shown as typed back into a shell, so rows stay whole.
            let shown = row
                .value
                .as_deref()
                .map(|v| v.replace('\n', "\\n"))
                .unwrap_or_else(|| "set".to_string());
            let note = match (row.role, row.key) {
                ("setting", Some(key)) => format!("→ {key}"),
                ("ulak", _) => "→ ulak".to_string(),
                ("test-hook", _) => "test hook".to_string(),
                _ => "not an Ulak setting".to_string(),
            };
            out.push(Line::Out(format!(
                "  {:<26} {:<24} {note}",
                row.name, shown
            )));
        }
        out
    }
}

fn settings_of(c: &Config) -> Vec<(&'static str, String)> {
    vec![
        ("host", c.host.clone().unwrap_or_else(|| "(not set)".into())),
        (
            "workspace.namespace",
            c.workspace
                .namespace
                .clone()
                .unwrap_or_else(|| "(automatic)".into()),
        ),
        ("sync.exclude", list(&c.sync.exclude)),
        ("sync.include", list(&c.sync.include)),
        ("sync.protect", list(&c.sync.protect)),
        ("sync.max_delete", c.sync.max_delete.to_string()),
        ("sync.no_history", c.sync.no_history.to_string()),
        ("forward.auto", c.forward.auto.to_string()),
        ("forward.remap", remap(&c.forward.remap)),
        ("forward.extra", ports(&c.forward.extra)),
        ("forward.reverse", ports(&c.forward.reverse)),
        ("service.auto", c.service.auto.to_string()),
    ]
}

fn remap(map: &BTreeMap<u16, u16>) -> String {
    if map.is_empty() {
        return "(none)".to_string();
    }
    map.iter()
        .map(|(server, local)| format!("{server}:{local}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn ports<T: std::fmt::Display>(v: &[T]) -> String {
    if v.is_empty() {
        return "(none)".to_string();
    }
    v.iter().map(T::to_string).collect::<Vec<_>>().join(", ")
}

fn list(v: &[String]) -> String {
    if v.is_empty() {
        "(none)".to_string()
    } else {
        v.join(", ")
    }
}

// Unknown `ULAK_*` names are shown but never warned about: the prefix is not Ulak's property.
fn environment_of(env: &BTreeMap<String, String>) -> Vec<EnvRow> {
    env.iter()
        .filter(|(k, _)| k.starts_with("ULAK_"))
        .map(|(name, value)| {
            let known = config::ENV_VARS.iter().find(|v| v.name == name);
            let (role, key) = match known {
                Some(v) => (if v.key.is_some() { "setting" } else { "ulak" }, v.key),
                None if name.starts_with(config::ENV_TEST_PREFIX) => ("test-hook", None),
                None => ("unknown", None),
            };
            EnvRow {
                name: name.clone(),
                value: if known.is_some_and(|v| v.secret) {
                    None
                } else {
                    Some(value.clone())
                },
                role,
                key,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn write(path: &std::path::Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    // Passed in: cargo answers `is_terminal` with a pipe today and a tty under `--nocapture`.
    fn plain() -> ui::Style {
        ui::Style {
            dim: "",
            red: "",
            green: "",
            yellow: "",
            blue: "",
            bold: "",
            off: "",
        }
    }

    fn rendered(report: &Report) -> Vec<String> {
        report
            .lines(&plain())
            .into_iter()
            .map(|l| match l {
                Line::Out(text) | Line::Dim(text) => text,
            })
            .collect()
    }

    fn row_for<'a>(lines: &'a [String], label: &str) -> &'a str {
        let head = format!("  {label} ");
        let found: Vec<&String> = lines.iter().filter(|l| l.starts_with(&head)).collect();
        assert_eq!(found.len(), 1, "expected one row for {label}: {found:?}");
        found[0]
    }

    fn resolved_in(home: &std::path::Path, vars: &[(&str, &str)]) -> config::Resolved {
        config::resolve_layers_in(home, None, &env(vars)).unwrap()
    }

    #[test]
    fn a_declared_row_earns_the_escape_line_only_when_the_config_disagrees() {
        let tmp = tempfile::tempdir().unwrap();
        let mut report = Report::build(
            Some("demo".into()),
            &resolved_in(tmp.path(), &[]),
            &env(&[]),
        );
        let rendered = |report: &Report| -> Vec<String> {
            report
                .lines(&plain())
                .into_iter()
                .map(|l| match l {
                    Line::Out(text) | Line::Dim(text) => text,
                })
                .collect()
        };
        assert!(
            !rendered(&report).iter().any(|l| l.contains("DECLARED")),
            "no declarations, no section"
        );

        report.declared = vec![DeclaredRow {
            identity: "api".into(),
            destination: "dead-server".into(),
            drift: Some("configured"),
        }];
        let lines = rendered(&report);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("api") && l.contains("on dead-server"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("ulak clean --forget-destination dead-server")),
            "{lines:?}"
        );

        report.declared[0].drift = Some("unconfigured");
        assert!(
            !rendered(&report)
                .iter()
                .any(|l| l.contains("--forget-destination")),
            "no host configured is not a disagreement"
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["declared"][0]["drift"], "unconfigured");

        report.declared[0].drift = Some("invalid");
        let lines = rendered(&report);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("not a valid SSH destination")),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.contains("--forget-destination")));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["declared"][0]["drift"], "invalid");

        report.declared[0].drift = None;
        assert!(
            serde_json::to_value(&report).unwrap()["declared"][0]
                .get("drift")
                .is_none(),
            "agreement leaves no drift key"
        );
    }

    #[test]
    fn a_stale_layer_under_dot_config_is_listed_as_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(&home.join("ulak.local.toml"), "host = \"new-server\"\n");
        write(
            &home.join(".config/ulak.local.toml"),
            "host = \"dead-server\"\n",
        );

        let report = Report::build(Some("demo".into()), &resolved_in(home, &[]), &env(&[]));
        let lines: Vec<String> = report
            .lines(&plain())
            .into_iter()
            .map(|l| match l {
                Line::Out(text) | Line::Dim(text) => text,
            })
            .collect();
        let stale = row_for(&lines, "stale");
        assert!(
            stale.contains(".config/ulak.local.toml") && stale.ends_with("ignored"),
            "{stale}"
        );
        assert!(
            lines.iter().any(|l| l.contains("not read")),
            "the row needs its reason: {lines:?}"
        );
        assert!(row_for(&lines, "host").contains("new-server"));

        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json["ignored"],
            serde_json::json!([home.join(".config/ulak.local.toml").display().to_string()])
        );
        let bare = Report::build(
            Some("demo".into()),
            &resolved_in(tempfile::tempdir().unwrap().path(), &[]),
            &env(&[]),
        );
        assert!(
            serde_json::to_value(&bare)
                .unwrap()
                .get("ignored")
                .is_none(),
            "an ordinary checkout must not grow a key for a file it does not have"
        );
    }

    #[test]
    fn the_json_shape_is_pinned() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(&home.join("ulak.toml"), "host = \"deploy@server\"\n");
        let resolved = config::resolve_layers_in(
            home,
            None,
            &env(&[
                ("ULAK_SYNC_MAX_DELETE", "unlimited"),
                ("ULAK_TEST_E2E", "skip"),
                ("ULAK_DEPLOY_TARGET", "someone-elses"),
            ]),
        )
        .unwrap();
        let report = Report::build(
            Some("demo".into()),
            &resolved,
            &env(&[
                ("ULAK_SYNC_MAX_DELETE", "unlimited"),
                ("ULAK_TEST_E2E", "skip"),
                ("ULAK_DEPLOY_TARGET", "someone-elses"),
            ]),
        );
        let json = serde_json::to_string_pretty(&report)
            .unwrap()
            .replace(tmp.path().to_str().unwrap(), "[HOME]");
        insta::assert_snapshot!(json);
    }

    #[test]
    fn a_secret_variable_never_carries_its_value_into_either_form() {
        let secret = "-----BEGIN OPENSSH PRIVATE KEY-----\nhorse-battery\n";
        // Named outright: a loop over whatever is marked secret passes by running zero times.
        let marked: Vec<&str> = config::ENV_VARS
            .iter()
            .filter(|v| v.secret)
            .map(|v| v.name)
            .collect();
        assert!(
            marked.contains(&"ULAK_SSH_KEY"),
            "the private key must be marked secret; marked today: {marked:?}"
        );

        for var in config::ENV_VARS.iter().filter(|v| v.secret) {
            let rows = environment_of(&env(&[(var.name, secret)]));
            let row = rows.iter().find(|r| r.name == var.name).unwrap();
            assert!(row.value.is_none(), "{} carried its value", var.name);

            let json = serde_json::to_string(&rows).unwrap();
            assert!(
                !json.contains("horse-battery"),
                "{} leaked through JSON: {json}",
                var.name
            );
        }
    }

    #[test]
    fn every_ulak_variable_is_listed_and_labelled() {
        let rows = environment_of(&env(&[
            ("ULAK_HOST", "server"),
            ("ULAK_CONFIG", "/somewhere.toml"),
            ("ULAK_TEST_E2E", "skip"),
            ("ULAK_HOTS", "typo"),
            ("PATH", "/usr/bin"),
        ]));
        let role = |name: &str| rows.iter().find(|r| r.name == name).unwrap().role;
        assert_eq!(role("ULAK_HOST"), "setting");
        assert_eq!(role("ULAK_CONFIG"), "ulak");
        assert_eq!(role("ULAK_TEST_E2E"), "test-hook");
        assert_eq!(role("ULAK_HOTS"), "unknown");
        assert!(!rows.iter().any(|r| r.name == "PATH"));
    }

    #[test]
    fn a_broken_layer_is_reported_rather_than_fatal_but_still_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(&home.join("ulak.toml"), "hosts = { nope = 1 }\n");
        write(&home.join("ulak.local.toml"), "host = \"still-read\"\n");
        let resolved = config::resolve_layers_in(home, None, &BTreeMap::new()).unwrap();
        let report = Report::build(None, &resolved, &BTreeMap::new());

        assert!(
            report.broken,
            "a layer that will not parse must fail the run"
        );
        assert!(
            report
                .layers
                .iter()
                .any(|l| l.state == "broken" && l.error.is_some())
        );
        let host = report.settings.iter().find(|s| s.key == "host").unwrap();
        assert_eq!(host.value, "still-read", "the readable layers still report");
    }

    #[test]
    fn each_setting_names_the_layer_that_won_it() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(&home.join("ulak.toml"), "host = \"from-file\"\n");
        let resolved =
            config::resolve_layers_in(home, None, &env(&[("ULAK_FORWARD_AUTO", "false")])).unwrap();
        let report = Report::build(None, &resolved, &BTreeMap::new());
        let row = |key: &str| {
            report
                .settings
                .iter()
                .find(|s| s.key == key)
                .unwrap_or_else(|| panic!("{key} missing from the report"))
        };
        assert!(row("host").from.ends_with("ulak.toml"));
        assert_eq!(row("forward.auto").variable, Some("ULAK_FORWARD_AUTO"));
        assert_eq!(row("sync.protect").from, "default");
    }

    #[test]
    fn the_profiles_and_the_active_one_are_reported_in_both_forms() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(
            &home.join("ulak.toml"),
            "host = \"from-file\"\n[profiles.gpu]\nhost = \"me@gpu-box\"\n[profiles.gpu.sync]\nno_history = \"hold\"\n[profiles.cpu]\nhost = \"cpu\"\n",
        );
        let resolved = config::resolve_layers_with(
            home,
            None,
            &BTreeMap::new(),
            config::Typed {
                host: None,
                profile: Some("gpu"),
            },
        )
        .unwrap();
        let report = Report::build(None, &resolved, &BTreeMap::new());
        assert!(!report.broken);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json["profiles"],
            serde_json::json!({
                "defined": ["cpu", "gpu"],
                "active": {"name": "gpu", "from": "--server-profile", "found": true},
            })
        );
        let host = json["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["key"] == "host")
            .unwrap()
            .clone();
        assert_eq!(host["value"], "me@gpu-box");
        assert_eq!(host["profile"], "gpu");
        assert_eq!(host["from"], home.join("ulak.toml").display().to_string());

        let lines = rendered(&report);
        assert!(lines.iter().any(|l| l == "\nPROFILES"), "{lines:?}");
        assert!(row_for(&lines, "gpu").contains("active"), "{lines:?}");
        assert!(row_for(&lines, "gpu").ends_with("← --server-profile"));
        assert!(row_for(&lines, "cpu").contains("defined"), "{lines:?}");
        assert!(
            row_for(&lines, "sync.no_history").contains("← profile gpu ("),
            "{}",
            row_for(&lines, "sync.no_history")
        );

        let vars = env(&[("ULAK_PROFILE", "cpu")]);
        let resolved = config::resolve_layers_in(home, None, &vars).unwrap();
        let json = serde_json::to_value(Report::build(None, &resolved, &vars)).unwrap();
        assert_eq!(json["profiles"]["active"]["from"], "env");
        assert_eq!(json["profiles"]["active"]["variable"], "ULAK_PROFILE");

        let bare = tempfile::tempdir().unwrap();
        write(&bare.path().join("ulak.toml"), "host = \"h\"\n");
        let report = Report::build(None, &resolved_in(bare.path(), &[]), &BTreeMap::new());
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("profiles").is_none(), "{json}");
        assert!(json["settings"][0].get("profile").is_none());
        assert!(!rendered(&report).iter().any(|l| l.contains("PROFILES")));
    }

    #[test]
    fn an_unknown_profile_is_reported_and_fails_the_report() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(
            &home.join("ulak.toml"),
            "host = \"h\"\n[profiles.gpu]\nhost = \"g\"\n",
        );
        let vars = env(&[("ULAK_PROFILE", "tpu")]);
        let resolved = config::resolve_layers_in(home, None, &vars).unwrap();
        let report = Report::build(None, &resolved, &vars);
        assert!(report.broken);
        assert_eq!(exit_code(report.broken), ExitCode::FAILURE);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["profiles"]["active"]["found"], false);
        let error = json["profiles"]["active"]["error"].as_str().unwrap();
        assert!(
            error.starts_with("ULAK_PROFILE=tpu names no server profile"),
            "{error}"
        );
        assert!(error.contains("pick one that is defined: gpu"), "{error}");
        let lines = rendered(&report);
        assert!(row_for(&lines, "tpu").contains("not defined"), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("pick one that is defined: gpu")),
            "{lines:?}"
        );
        assert!(row_for(&lines, "host").contains(" h "), "{lines:?}");
    }

    #[test]
    fn a_host_typed_as_a_flag_is_reported_as_won_by_the_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(&home.join("ulak.toml"), "host = \"from-file\"\n");
        let vars = [("ULAK_HOST", "from-env")];
        let resolved = config::resolve_layers_with(
            home,
            None,
            &env(&vars),
            config::Typed {
                host: Some("typed-box"),
                profile: None,
            },
        )
        .unwrap();
        let report = Report::build(None, &resolved, &env(&vars));
        let host = report.settings.iter().find(|s| s.key == "host").unwrap();
        assert_eq!(
            (host.value.as_str(), host.from.as_str(), host.variable),
            ("typed-box", "--host", None)
        );
        let lines = rendered(&report);
        assert!(
            row_for(&lines, "host").ends_with("← --host"),
            "{}",
            row_for(&lines, "host")
        );
    }

    #[test]
    fn a_multi_line_variable_is_shown_on_one_line_with_its_newline_escaped() {
        let tmp = tempfile::tempdir().unwrap();
        let vars = [("ULAK_SYNC_EXCLUDE", "node_modules\ntarget")];
        let report = Report::build(None, &resolved_in(tmp.path(), &vars), &env(&vars));
        let lines = rendered(&report);
        let row = row_for(&lines, "ULAK_SYNC_EXCLUDE");
        assert!(
            row.contains("node_modules\\ntarget"),
            "the newline must survive as an escape: {row:?}"
        );
        assert!(!row.contains('\n'), "the row tore the table: {row:?}");
    }

    #[test]
    fn a_secret_variable_prints_that_it_is_set_and_never_its_value() {
        let tmp = tempfile::tempdir().unwrap();
        let secret = "-----BEGIN OPENSSH PRIVATE KEY-----\nhorse-battery\n";
        let secrets: Vec<&str> = config::ENV_VARS
            .iter()
            .filter(|v| v.secret)
            .map(|v| v.name)
            .collect();
        assert!(!secrets.is_empty(), "no secret variable left to prove this");
        for name in secrets {
            let vars = [(name, secret)];
            let report = Report::build(None, &resolved_in(tmp.path(), &vars), &env(&vars));
            let lines = rendered(&report);
            let row = row_for(&lines, name);
            assert!(row.contains(" set "), "{name} did not print `set`: {row:?}");
            assert!(
                !lines.iter().any(|l| l.contains("horse-battery")),
                "{name} leaked its value into the printed form"
            );
        }
    }

    #[test]
    fn a_broken_layer_prints_its_reason_under_its_own_row() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("ulak.toml"), "hosts = { nope = 1 }\n");
        let report = Report::build(None, &resolved_in(tmp.path(), &[]), &env(&[]));

        let why = report
            .layers
            .iter()
            .find_map(|l| l.error.clone())
            .expect("nothing was reported broken");
        assert!(why.contains("is not valid Ulak TOML"), "{why:?}");

        let lines = report.lines(&plain());
        let at = lines
            .iter()
            .position(
                |l| matches!(l, Line::Out(t) if t.contains("ulak.toml") && t.contains("broken")),
            )
            .expect("no broken layer row was printed");
        let under: Vec<&str> = lines[at + 1..]
            .iter()
            .map_while(|l| match l {
                Line::Dim(text) => Some(text.as_str()),
                Line::Out(_) => None,
            })
            .collect();
        let expected: Vec<String> = why.lines().map(|l| format!("    {l}")).collect();
        assert_eq!(under, expected, "the reason did not follow its own row");
    }

    #[test]
    fn every_environment_row_says_what_its_name_means() {
        let tmp = tempfile::tempdir().unwrap();
        let pointed = tmp.path().join("global.toml");
        write(&pointed, "");
        let vars = [
            ("ULAK_HOST", "server"),
            ("ULAK_CONFIG", pointed.to_str().unwrap()),
            ("ULAK_TEST_E2E", "skip"),
            ("ULAK_HOTS", "typo"),
        ];
        let report = Report::build(None, &resolved_in(tmp.path(), &vars), &env(&vars));
        let lines = rendered(&report);
        assert!(row_for(&lines, "ULAK_HOST").ends_with("→ host"));
        assert!(row_for(&lines, "ULAK_CONFIG").ends_with("→ ulak"));
        assert!(row_for(&lines, "ULAK_TEST_E2E").ends_with("test hook"));
        assert!(row_for(&lines, "ULAK_HOTS").ends_with("not an Ulak setting"));
    }

    #[test]
    fn an_empty_environment_says_so_rather_than_printing_a_bare_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let report = Report::build(None, &resolved_in(tmp.path(), &[]), &env(&[]));
        let lines = rendered(&report);
        let at = lines
            .iter()
            .position(|l| l.ends_with("ENVIRONMENT"))
            .expect("no ENVIRONMENT heading");
        assert_eq!(
            lines.get(at + 1).map(String::as_str),
            Some("  no ULAK_* variables are set")
        );
    }

    #[test]
    fn the_heading_names_the_project_or_says_this_machine() {
        let tmp = tempfile::tempdir().unwrap();
        let resolved = resolved_in(tmp.path(), &[]);
        let named = Report::build(Some("demo".into()), &resolved, &env(&[]));
        assert_eq!(rendered(&named)[0], "ulak config — demo");
        let anonymous = Report::build(None, &resolved, &env(&[]));
        assert_eq!(rendered(&anonymous)[0], "ulak config — this machine");
    }

    #[test]
    fn a_setting_nobody_wrote_names_the_kind_of_nothing_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let resolved = resolved_in(tmp.path(), &[]);
        let settings: BTreeMap<&str, String> = settings_of(&resolved.config).into_iter().collect();
        assert_eq!(settings["host"].as_str(), "(not set)");
        assert_eq!(settings["workspace.namespace"].as_str(), "(automatic)");
        assert_eq!(settings["sync.exclude"].as_str(), "(none)");

        let report = Report::build(None, &resolved, &env(&[]));
        let lines = rendered(&report);
        assert!(row_for(&lines, "host").contains("(not set)"));
    }

    #[test]
    fn a_setting_won_by_the_environment_names_the_variable_that_won_it() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("ulak.toml"), "forward = { auto = true }\n");
        let vars = [("ULAK_FORWARD_AUTO", "false")];
        let report = Report::build(None, &resolved_in(tmp.path(), &vars), &env(&vars));
        let lines = rendered(&report);
        let row = row_for(&lines, "forward.auto");
        assert!(
            row.ends_with("← env (ULAK_FORWARD_AUTO)"),
            "the winning variable is not named: {row:?}"
        );
        assert!(row.contains("false"), "the winning value is wrong: {row:?}");
    }

    #[test]
    fn the_remap_row_reads_back_as_server_colon_local_pairs() {
        let tmp = tempfile::tempdir().unwrap();
        let resolved = resolved_in(tmp.path(), &[]);
        let settings: BTreeMap<&str, String> = settings_of(&resolved.config).into_iter().collect();
        assert_eq!(settings["forward.remap"].as_str(), "(none)");

        let local = tmp.path().join("ulak.local.toml");
        write(
            &local,
            "[forward]\nremap = { 5432 = 15432, 3000 = 13000 }\n",
        );
        let report = Report::build(None, &resolved_in(tmp.path(), &[]), &env(&[]));
        let lines = rendered(&report);
        let row = row_for(&lines, "forward.remap");
        assert!(row.contains("3000:13000, 5432:15432"), "{row:?}");
        assert!(row.ends_with(&format!("← {}", local.display())), "{row:?}");

        let json = serde_json::to_value(&report).unwrap();
        let entry = json["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["key"] == "forward.remap")
            .expect("the JSON carries the remap row")
            .clone();
        assert_eq!(entry["value"], "3000:13000, 5432:15432");
        assert_eq!(entry["from"], local.display().to_string());
    }

    #[test]
    fn the_port_list_rows_read_back_as_typed() {
        let tmp = tempfile::tempdir().unwrap();
        let resolved = resolved_in(tmp.path(), &[]);
        let settings: BTreeMap<&str, String> = settings_of(&resolved.config).into_iter().collect();
        assert_eq!(settings["forward.extra"].as_str(), "(none)");
        assert_eq!(settings["forward.reverse"].as_str(), "(none)");

        write(
            &tmp.path().join("ulak.local.toml"),
            "[forward]\nextra = [\"18080:8080\", 9000]\nreverse = [\"19003:9003\", 8000]\n",
        );
        let resolved = resolved_in(tmp.path(), &[]);
        let settings: BTreeMap<&str, String> = settings_of(&resolved.config).into_iter().collect();
        assert_eq!(settings["forward.extra"].as_str(), "9000, 18080:8080");
        assert_eq!(settings["forward.reverse"].as_str(), "8000, 19003:9003");
    }

    #[test]
    fn a_relocated_global_layer_says_which_variable_moved_it() {
        let tmp = tempfile::tempdir().unwrap();
        let pointed = tmp.path().join("elsewhere/global.toml");
        write(&pointed, "host = \"from-elsewhere\"\n");
        let vars = [("ULAK_CONFIG", pointed.to_str().unwrap())];
        let report = Report::build(None, &resolved_in(tmp.path(), &vars), &env(&vars));
        let lines = rendered(&report);
        let row = row_for(&lines, "global");
        assert!(
            row.contains(&format!("{} (ULAK_CONFIG)", pointed.display())),
            "the relocated layer is not marked: {row:?}"
        );
    }
}
