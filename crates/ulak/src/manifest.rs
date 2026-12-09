//! Per-workspace manifest: a workspace another checkout owns is refused, never overwritten.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::Project;
use crate::ui::fail;

pub const MANIFEST_VERSION: u32 = 2;

#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub uuid: String,
    #[serde(default)]
    pub namespace: String,
    pub identity: String,
    pub local_root: String,
    /// Stored so a widening footprint is detected instead of silently re-laying-out the workspace.
    #[serde(default)]
    pub anchor: String,
    pub host: String,
    pub created_unix: u64,
}

impl Manifest {
    // The UUID is handed in: it must be the one this machine remembers, or the check always agrees.
    pub fn candidate(project: &Project, dest: &str, uuid: String) -> Result<Manifest> {
        Ok(Manifest {
            version: MANIFEST_VERSION,
            uuid,
            namespace: project.workspace_namespace().to_string(),
            identity: project.compose_identity(),
            local_root: project.inv.project_dir.to_string_lossy().into_owned(),
            anchor: project.anchor.to_string_lossy().into_owned(),
            host: dest.to_string(),
            created_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        })
    }

    // The checkout owns a workspace. The Compose project name legitimately differs between
    // commands on one tree (`-p foo`), so it is reported, never compared.
    pub fn verify_owner(&self, candidate: &Manifest, clean: &str, sync: &str) -> Result<()> {
        if self.namespace == candidate.namespace && self.local_root == candidate.local_root {
            return Ok(());
        }
        Err(fail!(
            "the workspace directory on the server belongs to a DIFFERENT project: \
             {} (checked out at {})",
            self.identity,
            self.local_root
        )
        .now("if that project is gone, remove its workspace there: ulak clean (run from ITS checkout), or delete the workspace dir by hand")
        .now(format!("if you moved this checkout, the old workspace is orphaned — run {clean}, then {sync}; a fresh workspace will be created"))
        .into_err())
    }
}

pub fn parse(bytes: &[u8], clean: &str, sync: &str) -> Result<Manifest> {
    serde_json::from_slice(bytes).map_err(|e| {
        fail!("the workspace manifest on the server is unreadable: {e}")
            .now(format!("recreate the workspace: {clean}, then {sync}"))
            .into_err()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(identity: &str, root: &str) -> Manifest {
        Manifest {
            version: MANIFEST_VERSION,
            uuid: "u".into(),
            namespace: "client-a".into(),
            identity: identity.into(),
            local_root: root.into(),
            anchor: root.into(),
            host: "h".into(),
            created_unix: 0,
        }
    }

    #[test]
    fn a_manifest_refuses_a_different_checkout_or_namespace() {
        let verify = |owner: Manifest, candidate: Manifest| {
            owner.verify_owner(&candidate, "ulak clean", "ulak sync")
        };
        assert!(verify(m("a-1", "/x"), m("a-1", "/x")).is_ok());
        let err = verify(m("a-1", "/x"), m("a-2", "/y")).unwrap_err();
        assert!(err.to_string().contains("DIFFERENT project"));
        let err = verify(m("same", "/x"), m("same", "/y")).unwrap_err();
        assert!(err.to_string().contains("DIFFERENT project"));
        assert!(verify(m("foo", "/x"), m("stack", "/x")).is_ok());

        let mut other_namespace = m("foo", "/x");
        other_namespace.namespace = "client-b".into();
        assert!(verify(m("foo", "/x"), other_namespace).is_err());
    }

    #[test]
    fn a_manifest_round_trip_preserves_identity() {
        let text = serde_json::to_string(&m("a-1", "/x")).unwrap();
        let back = parse(text.as_bytes(), "ulak clean", "ulak sync").unwrap();
        assert_eq!(back.identity, "a-1");
        assert!(parse(b"not json", "ulak clean", "ulak sync").is_err());
    }
}
