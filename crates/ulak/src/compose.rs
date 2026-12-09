//! The compose model, ALWAYS resolved on the server.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::Deserialize;

use crate::config::Project;
use crate::ssh::sh_quote;
use crate::ui::fail;

#[derive(Debug, Default, Deserialize)]
pub struct Model {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
    #[serde(default)]
    pub configs: BTreeMap<String, FileRef>,
    #[serde(default)]
    pub secrets: BTreeMap<String, FileRef>,
    #[serde(default)]
    pub networks: BTreeMap<String, Resource>,
    #[serde(default)]
    pub volumes: BTreeMap<String, Resource>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Resource {
    #[serde(default, deserialize_with = "truthy")]
    pub external: bool,
    #[serde(default)]
    pub name: Option<String>,
}

/// Older files wrote `external: {name: x}`; a non-empty object reads as true.
fn truthy<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(de)? {
        serde_json::Value::Bool(b) => b,
        serde_json::Value::Object(o) => !o.is_empty(),
        _ => false,
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct Service {
    #[serde(default)]
    pub volumes: Vec<Volume>,
    #[serde(default)]
    pub build: Option<Build>,
    #[serde(default)]
    pub ports: Vec<Port>,
    #[serde(default)]
    pub network_mode: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub develop: Option<Develop>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Develop {
    #[serde(default, deserialize_with = "watch_rules")]
    pub watch: Vec<WatchRule>,
}

/// Compose resolves the FIRST symlink of a watch path (unlike contexts), and
/// refuses a list `path:`, so a non-string path is skipped.
#[derive(Debug, Default, PartialEq)]
pub struct WatchRule {
    pub path: Option<String>,
}

fn lenient<'de, D, T>(de: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    Ok(serde_json::from_value(serde_json::Value::deserialize(de)?).ok())
}

fn watch_rules<'de, D>(de: D) -> Result<Vec<WatchRule>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(de)? {
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(serde_json::Value::as_object)
            .map(|rule| WatchRule {
                path: rule
                    .get("path")
                    .and_then(|p| p.as_str())
                    .map(str::to_string),
            })
            .collect(),
        _ => Vec::new(),
    })
}

/// `published` stays a string: compose keeps ranges and absent values.
#[derive(Debug, Default, Deserialize)]
pub struct Port {
    #[serde(default, deserialize_with = "string_or_number")]
    pub published: Option<String>,
    #[serde(default)]
    pub host_ip: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
}

fn string_or_number<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(de)?;
    Ok(match v {
        serde_json::Value::String(s) if !s.is_empty() => Some(s),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct Volume {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct Build {
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default)]
    pub dockerfile: Option<String>,
    #[serde(default, deserialize_with = "mapping")]
    pub additional_contexts: BTreeMap<String, String>,
}

/// `config --format json` prints an object, but a `name=value` list is accepted too.
fn mapping<'de, D>(de: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(de)? {
        serde_json::Value::Object(o) => o
            .into_iter()
            .filter_map(|(k, v)| match v {
                serde_json::Value::String(s) => Some((k, s)),
                _ => None,
            })
            .collect(),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .filter_map(|item| item.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        _ => BTreeMap::new(),
    })
}

/// Compose returns path values ABSOLUTE and every other value as typed; this
/// reads that answer instead of repeating a prefix list.
pub fn additional_context_path(value: &str) -> Option<&str> {
    value.starts_with('/').then_some(value)
}

#[derive(Debug, Default, Deserialize)]
pub struct FileRef {
    #[serde(default)]
    pub file: Option<String>,
}

/// A global added here must be added to `footprint::bootstrap_config_cmd` too,
/// or the model is resolved with different flags than the run.
pub fn remote_prefix(project: &Project) -> Result<String> {
    let mut cmd = format!(
        "cd {} && {}docker compose",
        sh_quote(&project.remote_dir()),
        env_prefix(&project.inv.compose_env)
    );
    let mut flag = |name: &str, value: &str| {
        cmd.push(' ');
        cmd.push_str(name);
        cmd.push(' ');
        cmd.push_str(&sh_quote(value));
    };
    flag("-p", &project.compose_identity());
    for f in &project.inv.compose_files {
        flag("-f", &project.remote_rel(f)?);
    }
    flag(
        "--project-directory",
        &project.remote_rel(&project.inv.project_dir)?,
    );
    for p in &project.inv.profiles {
        flag("--profile", p);
    }
    for e in &project.inv.env_files {
        flag("--env-file", &project.remote_rel(e)?);
    }
    Ok(cmd)
}

pub(crate) const PROJECT_LABEL: &str = "com.docker.compose.project";
pub(crate) const CONFIG_FILES_LABEL: &str = "com.docker.compose.project.config_files";
pub(crate) const WORKING_DIR_LABEL: &str = "com.docker.compose.project.working_dir";
pub(crate) const SERVICE_LABEL: &str = "com.docker.compose.service";
pub(crate) const ONEOFF_LABEL: &str = "com.docker.compose.oneoff";

pub type ContainerLabels = BTreeMap<String, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceUse {
    Absent,
    All,
    Other,
    Mixed,
}

/// `-aq`: a created container that failed its healthcheck still needs removing.
pub fn stack_containers(project: &Project, ssh: &crate::ssh::Ssh) -> Result<Vec<ContainerLabels>> {
    container_labels(ssh, Some(&project.compose_identity()))
}

/// `{{.Labels}}` is comma-joined and paths may hold commas. One round: `ps | inspect`
/// races a container ending, and inspect then exits nonzero with partial rows.
fn label_format() -> String {
    let field = |key: &str| format!("{key:?}:{{{{json (.Label {key:?})}}}}");
    format!(
        "{{{}}}",
        [
            PROJECT_LABEL,
            CONFIG_FILES_LABEL,
            WORKING_DIR_LABEL,
            SERVICE_LABEL,
            ONEOFF_LABEL,
        ]
        .map(field)
        .join(",")
    )
}

pub(crate) fn running_labels_script() -> String {
    format!(
        "docker ps --filter label={PROJECT_LABEL} --format {}",
        sh_quote(&label_format())
    )
}

pub fn container_labels(
    ssh: &crate::ssh::Ssh,
    project: Option<&str>,
) -> Result<Vec<ContainerLabels>> {
    let mut ps = format!("docker ps -a --filter label={PROJECT_LABEL}");
    if let Some(project) = project {
        ps.push_str(" --filter ");
        ps.push_str(&sh_quote(&format!("label={PROJECT_LABEL}={project}")));
    }
    ps.push_str(" --format ");
    ps.push_str(&sh_quote(&label_format()));
    let out = ssh.run_checked(&ps, "reading Docker's Compose ownership labels")?;
    parse_container_labels(&String::from_utf8_lossy(&out.stdout)).map_err(|_| {
        fail!("Docker's Compose labels could not be read, so Ulak left the workspace alone")
            .now(format!(
                "list the containers: ssh {} docker ps -a --filter label={PROJECT_LABEL}",
                ssh.dest
            ))
            .now(format!(
                "then inspect one of them: ssh {} docker inspect CONTAINER_ID",
                ssh.dest
            ))
            .into_err()
    })
}

fn parse_container_labels(text: &str) -> serde_json::Result<Vec<ContainerLabels>> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(serde_json::from_str)
        .collect()
}

/// Private on purpose: `clean` vetoes on the WIDER `labels_reference_workspace`.
fn labels_use_workspace(labels: &ContainerLabels, workspace_root: &str) -> bool {
    [CONFIG_FILES_LABEL, WORKING_DIR_LABEL].iter().all(|key| {
        labels
            .get(*key)
            .is_some_and(|value| path_uses_workspace(value, workspace_root))
    })
}

fn labels_reference_workspace(labels: &ContainerLabels, workspace_root: &str) -> bool {
    [CONFIG_FILES_LABEL, WORKING_DIR_LABEL]
        .iter()
        .filter_map(|key| labels.get(*key))
        .any(|value| path_uses_workspace(value, workspace_root))
}

fn path_uses_workspace(value: &str, workspace_root: &str) -> bool {
    let relative = format!("{}/", workspace_root.trim_end_matches('/'));
    let absolute = format!("/{relative}");
    value.starts_with(&relative) || value.contains(&absolute)
}

pub fn workspace_use(labels: &[ContainerLabels], workspace_root: &str) -> WorkspaceUse {
    if labels.is_empty() {
        return WorkspaceUse::Absent;
    }
    let ours = labels
        .iter()
        .filter(|labels| labels_use_workspace(labels, workspace_root))
        .count();
    match ours {
        0 => WorkspaceUse::Other,
        n if n == labels.len() => WorkspaceUse::All,
        _ => WorkspaceUse::Mixed,
    }
}

pub fn container_project(labels: &ContainerLabels) -> Option<&str> {
    labels
        .get(PROJECT_LABEL)
        .map(String::as_str)
        .filter(|name| !name.is_empty())
}

/// `compose run` one-offs carry the same service label with `oneoff` "True"; excluded.
pub fn running_services(labels: &[ContainerLabels]) -> std::collections::BTreeSet<String> {
    labels
        .iter()
        .filter(|c| c.get(ONEOFF_LABEL).map(String::as_str) != Some("True"))
        .filter_map(|c| c.get(SERVICE_LABEL))
        .filter(|name| !name.is_empty())
        .cloned()
        .collect()
}

pub fn projects_using_workspace(labels: &[ContainerLabels], workspace_root: &str) -> Vec<String> {
    let mut projects: Vec<String> = labels
        .iter()
        // Cleaning vetoes on any path into the workspace; lifecycle ownership is stricter.
        .filter(|labels| labels_reference_workspace(labels, workspace_root))
        .filter_map(|labels| container_project(labels).map(str::to_string))
        .collect();
    projects.sort();
    projects.dedup();
    projects
}

pub fn env_prefix(vars: &BTreeMap<String, String>) -> String {
    let mut parts: Vec<String> = vars
        .iter()
        .map(|(k, v)| format!("{k}={}", sh_quote(v)))
        .collect();
    parts.sort();
    if parts.is_empty() {
        String::new()
    } else {
        parts.join(" ") + " "
    }
}

/// Rungs 3-5 of Compose's project-name cascade are read off the server-resolved model.
pub fn project_name(inv: &crate::invocation::Invocation, model_json: &str) -> String {
    if let Some(explicit) = &inv.project_name {
        return explicit.clone();
    }
    parse_model(model_json)
        .ok()
        .and_then(|m| m.name)
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| inv.compose_identity())
}

pub fn parse_model(json: &str) -> Result<Model> {
    serde_json::from_str(json).map_err(|e| {
        fail!("the server returned a compose model Ulak cannot read: {e}")
            .now("check the raw output: ulak docker compose config --format json")
            .into_err()
    })
}

#[derive(Debug, PartialEq)]
pub struct LocalRef {
    pub service: String,
    pub kind: RefKind,
    pub source: String,
    pub writable: bool,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum RefKind {
    Volume,
    Config,
    Secret,
    Build,
    Watch,
}

#[derive(Debug, PartialEq)]
pub struct External {
    pub kind: &'static str,
    pub declared: String,
    pub name: String,
}

pub fn externals(model: &Model) -> Vec<External> {
    let mut out = Vec::new();
    for (kind, map) in [("network", &model.networks), ("volume", &model.volumes)] {
        for (declared, res) in map.iter() {
            if res.external {
                out.push(External {
                    kind,
                    declared: declared.clone(),
                    name: res.name.clone().unwrap_or_else(|| declared.clone()),
                });
            }
        }
    }
    out
}

pub fn public_ports(model: &Model) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, service) in &model.services {
        for port in &service.ports {
            let Some(published) = &port.published else {
                continue;
            };
            let host_ip = port.host_ip.as_deref().unwrap_or("");
            if host_ip.is_empty() || host_ip == "0.0.0.0" || host_ip == "::" {
                out.push((name.clone(), published.clone()));
            }
        }
    }
    out
}

pub fn local_refs(model: &Model) -> Vec<LocalRef> {
    let mut refs = Vec::new();
    for (name, service) in &model.services {
        for v in &service.volumes {
            if v.kind == "bind"
                && let Some(src) = &v.source
            {
                refs.push(LocalRef {
                    service: name.clone(),
                    kind: RefKind::Volume,
                    source: src.clone(),
                    writable: !v.read_only,
                });
            }
        }
        if let Some(build) = &service.build {
            let named = build
                .additional_contexts
                .values()
                .filter_map(|v| additional_context_path(v));
            for source in build.context.as_deref().into_iter().chain(named) {
                refs.push(LocalRef {
                    service: name.clone(),
                    kind: RefKind::Build,
                    source: source.to_string(),
                    writable: false,
                });
            }
        }
        let watched = service.develop.iter().flat_map(|d| &d.watch);
        for source in watched.filter_map(|w| w.path.as_deref()) {
            refs.push(LocalRef {
                service: name.clone(),
                kind: RefKind::Watch,
                source: source.to_string(),
                writable: false,
            });
        }
    }
    for (name, cfg) in &model.configs {
        if let Some(file) = &cfg.file {
            refs.push(LocalRef {
                service: name.clone(),
                kind: RefKind::Config,
                source: file.clone(),
                writable: false,
            });
        }
    }
    for (name, sec) in &model.secrets {
        if let Some(file) = &sec.file {
            refs.push(LocalRef {
                service: name.clone(),
                kind: RefKind::Secret,
                source: file.clone(),
                writable: false,
            });
        }
    }
    refs
}

pub fn additional_context_dirs(model: &Model) -> Vec<String> {
    let mut out: Vec<String> = model
        .services
        .values()
        .filter_map(|s| s.build.as_ref())
        .flat_map(|b| b.additional_contexts.values())
        .filter_map(|v| additional_context_path(v))
        .map(str::to_string)
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn builds(model: &Model) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for service in model.services.values() {
        if let Some(build) = &service.build
            && let Some(ctx) = &build.context
        {
            // Compose fills this in itself; an older model that omits it means the same file.
            let df = build
                .dockerfile
                .clone()
                .unwrap_or_else(|| "Dockerfile".into());
            out.push((ctx.clone(), df));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_report_their_dockerfile_however_it_is_spelled() {
        let m = parse_model(
            r#"{"services": {
                 "a": {"build": {"context": "/m/app", "dockerfile": "docker/Api.Dockerfile"}},
                 "b": {"build": {"context": "/m/app"}},
                 "c": {"volumes": []}
               }}"#,
        )
        .unwrap();
        assert_eq!(
            builds(&m),
            vec![
                ("/m/app".to_string(), "docker/Api.Dockerfile".to_string()),
                ("/m/app".to_string(), "Dockerfile".to_string()),
            ]
        );
    }

    #[test]
    fn additional_contexts_travel_only_when_compose_resolved_them_to_a_path() {
        let m = parse_model(
            r#"{"services": {
                 "api": {"build": {
                   "context": "/w/repo/api",
                   "additional_contexts": {
                     "libs": "/w/repo/libs",
                     "shared": "/w/shared",
                     "root": "/w/repo",
                     "img": "docker-image://alpine:3.20",
                     "stage": "target:base",
                     "svc": "service:db",
                     "web": "https://github.com/docker/buildx.git",
                     "plain": "http://example.test/ctx.tar",
                     "git": "git://example.test/repo.git",
                     "ssh": "ssh://git@example.test/repo.git",
                     "gitssh": "git@github.com:docker/buildx.git",
                     "gh": "github.com/docker/buildx",
                     "layout": "oci-layout://./layout:v1@sha256:abc"
                   }
                 }},
                 "worker": {"build": {
                   "context": "/w/repo/worker",
                   "additional_contexts": ["dep=/w/repo/dep", "img=docker-image://busybox"]
                 }}
               }}"#,
        )
        .unwrap();
        let mut builds: Vec<(String, String)> = local_refs(&m)
            .into_iter()
            .inspect(|r| {
                assert_eq!(r.kind, RefKind::Build);
                assert!(!r.writable, "a build only reads its contexts");
            })
            .map(|r| (r.service, r.source))
            .collect();
        builds.sort();
        assert_eq!(
            builds,
            [
                ("api", "/w/repo"),
                ("api", "/w/repo/api"),
                ("api", "/w/repo/libs"),
                ("api", "/w/shared"),
                ("worker", "/w/repo/dep"),
                ("worker", "/w/repo/worker"),
            ]
            .map(|(a, b)| (a.to_string(), b.to_string()))
        );
        for remote in [
            "docker-image://alpine:3.20",
            "target:base",
            "service:db",
            "https://github.com/docker/buildx.git",
            "git@github.com:docker/buildx.git",
            "github.com/docker/buildx",
            "oci-layout://./layout:v1@sha256:abc",
            "ssh://git@example.test/repo.git",
        ] {
            assert_eq!(additional_context_path(remote), None, "{remote}");
        }
        assert_eq!(additional_context_path("/w/libs"), Some("/w/libs"));
        let m = parse_model(
            r#"{"services": {"a": {"build": {"context": "/w/a", "additional_contexts": 7}}}}"#,
        )
        .unwrap();
        assert_eq!(local_refs(&m).len(), 1);
    }

    #[test]
    fn every_develop_watch_action_references_its_path() {
        let m = parse_model(
            r#"{"services": {
                 "web": {
                   "build": {"context": "/w/repo/web"},
                   "volumes": [{"type": "bind", "source": "/w/repo/web/public", "target": "/p"}],
                   "develop": {"watch": [
                     {"path": "/w/repo/web/src", "action": "sync", "target": "/app/src",
                      "exec": {"command": null}, "ignore": ["node_modules/"]},
                     {"path": "/w/repo/web/package.json", "action": "rebuild",
                      "exec": {"command": null}},
                     {"path": "/w/shared/conf", "action": "sync+restart", "target": "/etc/conf",
                      "exec": {"command": null}},
                     {"path": "/w/repo/hooks", "action": "sync+exec", "target": "/hooks",
                      "exec": {"command": ["echo", "hi"]}},
                     {"path": "/w/repo/web", "action": "rebuild", "exec": {"command": null}}
                   ]}
                 },
                 "db": {"image": "postgres"}
               }}"#,
        )
        .unwrap();
        let refs = local_refs(&m);
        let watched: Vec<&str> = refs
            .iter()
            .filter(|r| r.kind == RefKind::Watch)
            .inspect(|r| {
                assert_eq!(r.service, "web");
                assert!(
                    !r.writable,
                    "the container never writes a watched path back"
                );
            })
            .map(|r| r.source.as_str())
            .collect();
        assert_eq!(
            watched,
            [
                "/w/repo/web/src",
                "/w/repo/web/package.json",
                "/w/shared/conf",
                "/w/repo/hooks",
                "/w/repo/web",
            ]
        );
        assert!(
            refs.iter()
                .any(|r| r.kind == RefKind::Build && r.source == "/w/repo/web")
        );
        assert!(
            refs.iter()
                .any(|r| r.kind == RefKind::Volume && r.source == "/w/repo/web/public")
        );
        assert_eq!(refs.len(), 7);
    }

    #[test]
    fn an_unreadable_develop_section_still_reads_the_model() {
        for develop in [
            "null",
            "7",
            r#"{"watch": null}"#,
            r#"{"watch": "./src"}"#,
            r#"{"watch": [7, {"action": "rebuild"}, {"path": ["/w/a", "/w/b"]}, {"path": null}]}"#,
        ] {
            let m = parse_model(&format!(
                r#"{{"services": {{"a": {{"build": {{"context": "/w/a"}}, "develop": {develop}}}}}}}"#
            ))
            .unwrap_or_else(|e| panic!("{develop}: {e}"));
            let refs = local_refs(&m);
            assert_eq!(refs.len(), 1, "{develop}");
            assert_eq!(refs[0].kind, RefKind::Build, "{develop}");
        }
    }

    #[test]
    fn model_parses_and_lists_refs() {
        let json = r#"{
          "name": "demo",
          "services": {
            "web": {
              "volumes": [
                {"type": "bind", "source": "/workspace/site", "target": "/usr/share/nginx/html", "read_only": true},
                {"type": "volume", "source": "named", "target": "/data"}
              ],
              "ports": [{"target": 80, "published": "8080", "host_ip": "127.0.0.1", "protocol": "tcp"}]
            },
            "prober": {
              "build": {"context": "/workspace/app"},
              "volumes": [{"type": "bind", "source": "/workspace/data", "target": "/data"}]
            }
          },
          "configs": {"app_conf": {"file": "/workspace/configs/app.conf"}}
        }"#;
        let model = parse_model(json).unwrap();
        let refs = local_refs(&model);
        assert_eq!(refs.len(), 4);
        assert!(refs.iter().any(|r| r.kind == RefKind::Build));
        let data = refs
            .iter()
            .find(|r| r.source == "/workspace/data")
            .expect("data ref");
        assert!(data.writable, "no read_only flag means writable");
        let site = refs
            .iter()
            .find(|r| r.source == "/workspace/site")
            .expect("site ref");
        assert!(!site.writable);
    }

    #[test]
    fn unreadable_model_gets_guided_error() {
        let err = parse_model("compose barfed: not json").unwrap_err();
        assert!(err.to_string().contains("cannot read"));
    }

    #[test]
    fn externals_and_public_ports_are_spotted() {
        let m = parse_model(
            r#"{
              "services": {
                "web":  {"ports": [{"published": "8080", "host_ip": "127.0.0.1"}]},
                "open": {"ports": [{"published": "5432"},
                                   {"published": "9000", "host_ip": "0.0.0.0"}]}
              },
              "networks": {
                "default": {"name": "proj_default"},
                "shared":  {"external": true, "name": "team-net"},
                "legacy":  {"external": {"name": "old"}}
              },
              "volumes": {"pgdata": {"external": true, "name": "pgdata"}}
            }"#,
        )
        .unwrap();

        let ext = externals(&m);
        assert_eq!(
            ext.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["legacy", "team-net", "pgdata"],
            "only external:true resources, with their resolved names"
        );
        assert_eq!(ext[0].kind, "network");
        assert_eq!(ext[2].kind, "volume");

        assert_eq!(
            public_ports(&m),
            vec![
                ("open".to_string(), "5432".to_string()),
                ("open".to_string(), "9000".to_string())
            ]
        );
    }

    #[test]
    fn compose_env_is_quoted() {
        let vars = BTreeMap::from([
            ("COMPOSE_PROFILES".to_string(), "dev,debug".to_string()),
            ("COMPOSE_BAKE".to_string(), "true".to_string()),
        ]);
        assert_eq!(
            env_prefix(&vars),
            "COMPOSE_BAKE=true COMPOSE_PROFILES='dev,debug' "
        );
        assert_eq!(env_prefix(&BTreeMap::new()), "");
    }

    #[test]
    fn docker_labels_name_every_container_stack_using_a_workspace() {
        let text = concat!(
            "{\"com.docker.compose.project\":\"zeta\",\"com.docker.compose.project.config_files\":\"/home/u/.ulak/workspaces/alice/abc123/proj/compose.yaml\",\"com.docker.compose.project.working_dir\":\"/home/u/.ulak/workspaces/alice/abc123/proj\"}\n",
            "{\"com.docker.compose.project\":\"alpha\",\"com.docker.compose.project.config_files\":\"/home/u/.ulak/workspaces/alice/abc123/proj/compose.yaml\",\"com.docker.compose.project.working_dir\":\"/home/u/.ulak/workspaces/alice/abc123/proj\"}\n",
            "{\"com.docker.compose.project\":\"alpha\",\"com.docker.compose.project.config_files\":\"/home/u/.ulak/workspaces/alice/abc123/proj/other.yaml\",\"com.docker.compose.project.working_dir\":\"/home/u/.ulak/workspaces/alice/abc123/proj\"}\n",
            "{\"com.docker.compose.project\":\"elsewhere\",\"com.docker.compose.project.config_files\":\"/home/u/.ulak/workspaces/bob/abc123/proj/compose.yaml\",\"com.docker.compose.project.working_dir\":\"/home/u/.ulak/workspaces/bob/abc123/proj\"}\n",
        );
        let labels = parse_container_labels(text).unwrap();
        assert_eq!(
            projects_using_workspace(&labels, ".ulak/workspaces/alice/abc123"),
            vec!["alpha".to_string(), "zeta".to_string()]
        );
        assert!(labels_use_workspace(
            &labels[0],
            ".ulak/workspaces/alice/abc123"
        ));
        assert!(!labels_use_workspace(
            &labels[3],
            ".ulak/workspaces/alice/abc123"
        ));
        assert_eq!(
            workspace_use(&labels[..3], ".ulak/workspaces/alice/abc123"),
            WorkspaceUse::All
        );
        assert_eq!(
            workspace_use(&labels[3..], ".ulak/workspaces/alice/abc123"),
            WorkspaceUse::Other
        );
        assert_eq!(
            workspace_use(&labels, ".ulak/workspaces/alice/abc123"),
            WorkspaceUse::Mixed
        );
        assert_eq!(
            workspace_use(&[], ".ulak/workspaces/alice/abc123"),
            WorkspaceUse::Absent
        );
        let contradictory = BTreeMap::from([
            (
                CONFIG_FILES_LABEL.to_string(),
                "/home/u/.ulak/workspaces/alice/abc123/proj/compose.yaml".to_string(),
            ),
            (
                WORKING_DIR_LABEL.to_string(),
                "/home/u/.ulak/workspaces/bob/abc123/proj".to_string(),
            ),
            (PROJECT_LABEL.to_string(), "partial".to_string()),
        ]);
        assert!(labels_reference_workspace(
            &contradictory,
            ".ulak/workspaces/alice/abc123"
        ));
        assert!(
            !labels_use_workspace(&contradictory, ".ulak/workspaces/alice/abc123"),
            "one matching label must veto clean but cannot grant lifecycle ownership"
        );
        assert!(parse_container_labels("not-json\n").is_err());
    }

    #[test]
    fn one_off_containers_do_not_vouch_for_their_service() {
        let text = concat!(
            "{\"com.docker.compose.project\":\"demo\",\"com.docker.compose.service\":\"web\",\"com.docker.compose.oneoff\":\"False\"}\n",
            "{\"com.docker.compose.project\":\"demo\",\"com.docker.compose.service\":\"web\",\"com.docker.compose.oneoff\":\"True\"}\n",
            "{\"com.docker.compose.project\":\"demo\",\"com.docker.compose.service\":\"db\",\"com.docker.compose.oneoff\":\"False\"}\n",
            "{\"com.docker.compose.project\":\"demo\",\"com.docker.compose.service\":\"\",\"com.docker.compose.oneoff\":\"\"}\n",
        );
        let labels = parse_container_labels(text).unwrap();
        let running = running_services(&labels);
        assert_eq!(
            running.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["db", "web"]
        );
        assert_eq!(
            running_services(&labels[1..2]),
            std::collections::BTreeSet::new()
        );
        let format = label_format();
        assert!(format.contains(SERVICE_LABEL), "{format}");
        assert!(format.contains(ONEOFF_LABEL), "{format}");
    }
}
