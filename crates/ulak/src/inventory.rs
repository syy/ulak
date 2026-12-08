//! The server's file inventory for the pull's creating pass.
//!
//! Only footprint roots are enumerated, without following symlinks, and
//! protected or excluded directories are pruned on the server so they are
//! never scanned merely to learn that none of it may come home. `find`
//! supplies names only; ownership and deletion are decided locally
//! (selection.rs, sync.rs). The listing can run beside the survey's local
//! hashing (`inventory_in_background`).

use std::process::Command;

use anyhow::Result;

use crate::config::Project;
use crate::footprint::Footprint;
use crate::ssh::{Ssh, sh_quote};
use crate::ui::fail;
use crate::walk;

/// Enumerate only footprint roots, without following symlinks. `find`
/// supplies names, never ownership or deletion decisions. The byte index
/// in selection.rs makes those decisions locally. Directory exclusions
/// are pruned remotely so a protected database or ignored dependency tree
/// is not scanned merely to discover that none of it may come home.
pub(crate) fn remote_files(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    excludes: &[Vec<u8>],
    deadline: &crate::proc::Budget,
) -> Result<Vec<u8>> {
    let (cmd, script) = inventory_command(project, fp, ssh, excludes);
    inventory_run(cmd, script, ssh.dest.clone(), deadline)
}

/// The same listing, started beside the survey's hashing (see `Survey`).
pub(crate) fn inventory_in_background(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    excludes: &[Vec<u8>],
    deadline: &crate::proc::Budget,
) -> std::thread::JoinHandle<Result<Vec<u8>>> {
    let (cmd, script) = inventory_command(project, fp, ssh, excludes);
    let dest = ssh.dest.clone();
    let limit = deadline.remaining().min(crate::proc::SCRIPT);
    std::thread::spawn(move || inventory_run(cmd, script, dest, &crate::proc::Budget::new(limit)))
}

fn inventory_command(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    excludes: &[Vec<u8>],
) -> (Command, String) {
    let script = inventory_script(
        &project.remote_dir(),
        &project.sync_rules().protect,
        fp,
        excludes,
    );
    let mut cmd = ssh.command();
    cmd.arg("--").arg(&ssh.dest).arg("sh -s");
    (cmd, script)
}

fn inventory_run(
    mut cmd: Command,
    script: String,
    dest: String,
    deadline: &crate::proc::Budget,
) -> Result<Vec<u8>> {
    let out = crate::proc::run_bounded(
        &mut cmd,
        Some(script.into_bytes()),
        deadline.remaining().min(crate::proc::SCRIPT),
    )?;
    crate::audit::record_command("ssh", &cmd, out.status.code());
    if out.timed_out || !out.status.success() {
        return Err(fail!(
            "cannot list sync candidates on {}: {}",
            dest,
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .now(format!(
            "check the connection: ssh {} true",
            sh_quote(&dest)
        ))
        .now("rerun ulak sync when the server is available")
        .into_err());
    }
    Ok(out.stdout)
}

pub(crate) fn inventory_script(
    remote_dir: &str,
    protect: &[String],
    fp: &Footprint,
    excludes: &[Vec<u8>],
) -> String {
    let (roots, pruned) = inventory_scope(protect, fp, excludes);
    // find -path has glob syntax even when its argv word is shell-quoted.
    let literal = |p: &str| -> String {
        p.chars()
            .flat_map(|c| {
                if "\\*?[]".contains(c) {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect()
    };
    let mut prune = "-name .ulak-partial".to_string();
    for p in pruned {
        prune.push_str(&format!(
            " -o -path {}",
            sh_quote(&literal(&format!("./{p}")))
        ));
    }
    let mut script = format!("cd {} || exit\n", sh_quote(remote_dir));
    for root in roots {
        let root = sh_quote(&root);
        script.push_str(&format!("if [ -e {root} ] || [ -L {root} ]; then find {root} \\( {prune} \\) -prune -o ! -type d -print0 || exit; fi\n"));
    }
    script
}

pub(crate) fn inventory_scope(
    protect: &[String],
    fp: &Footprint,
    excludes: &[Vec<u8>],
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
) {
    use std::collections::BTreeSet;
    let mut roots: BTreeSet<String> = fp
        .sync_dirs()
        .iter()
        .filter_map(|p| crate::invocation::anchor_rel(&fp.anchor, p))
        .map(|p| {
            if p == "." {
                ".".to_string()
            } else {
                format!("./{p}")
            }
        })
        .collect();
    if fp.whole_anchor {
        roots.insert(".".to_string());
    }
    for e in &fp.entries {
        if !e.is_dir
            && e.exists
            && let Some(p) = crate::invocation::anchor_rel(&fp.anchor, &e.local)
        {
            roots.insert(format!("./{p}"));
        }
    }
    if roots.contains(".") {
        roots = BTreeSet::from([".".to_string()]);
    }
    let mut pruned: BTreeSet<String> = protect
        .iter()
        .filter_map(|p| walk::protect_entry(p))
        .collect();
    for p in excludes {
        if let Ok(p) = std::str::from_utf8(p)
            && fp.anchor.join(p).is_dir()
        {
            pruned.insert(p.to_string());
        }
    }
    roots.retain(|root| {
        !pruned
            .iter()
            .any(|p| walk::protect_covers(p, root.strip_prefix("./").unwrap_or(root)))
    });
    (roots, pruned)
}
