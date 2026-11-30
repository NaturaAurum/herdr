use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde::Serialize;

use super::snapshot::{parse_snapshot, PaneAgentResumeSnapshot, PaneAgentSessionSnapshot};
use crate::{platform, session};

#[derive(Serialize)]
pub(crate) struct ImportSummary {
    pub workspaces: usize,
    pub tabs: usize,
    pub panes: usize,
    pub pending_agents: usize,
    pub disabled_launches: usize,
}

#[derive(Serialize)]
struct PendingAgent {
    workspace_index: usize,
    tab_index: usize,
    snapshot_pane: u32,
    pane_id: Option<String>,
    agent_name: Option<String>,
    managed_agent_kind: Option<String>,
    agent_session: Option<PaneAgentSessionSnapshot>,
    agent_resume: Option<PaneAgentResumeSnapshot>,
}

pub(crate) fn import_official(name: &str, source: &str) -> io::Result<ImportSummary> {
    let invalid = |s| io::Error::new(io::ErrorKind::InvalidInput, s);
    let name = session::parse_target_name(name)
        .map_err(invalid)?
        .ok_or_else(|| invalid("choose a new named session, not default".into()))?;
    let source = session::parse_target_name(source).map_err(invalid)?;
    let root = crate::config::config_dir();
    let official = root.with_file_name("herdr");
    let source_dir = source.map_or_else(|| official.clone(), |s| official.join("sessions").join(s));
    let source_path = source_dir.join("session.json");
    let input = fs::read_to_string(&source_path)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", source_path.display())))?;
    let mut snapshot =
        parse_snapshot(&input).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut summary = ImportSummary {
        workspaces: snapshot.workspaces.len(),
        tabs: 0,
        panes: 0,
        pending_agents: 0,
        disabled_launches: 0,
    };
    let mut pending = Vec::new();
    for (workspace_index, ws) in snapshot.workspaces.iter_mut().enumerate() {
        summary.tabs += ws.tabs.len();
        for (tab_index, tab) in ws.tabs.iter_mut().enumerate() {
            summary.panes += tab.panes.len();
            for (&raw, pane) in &mut tab.panes {
                summary.disabled_launches += usize::from(pane.launch_argv.take().is_some());
                if pane.agent_session.is_some()
                    || pane.agent_resume.is_some()
                    || pane.managed_agent_kind.is_some()
                    || pane.agent_name.is_some()
                {
                    let pane_id =
                        ws.id
                            .as_ref()
                            .zip(ws.public_pane_numbers.get(&raw))
                            .map(|(id, n)| {
                                format!("{id}:p{}", crate::workspace::encode_public_number(*n))
                            });
                    pending.push(PendingAgent {
                        workspace_index,
                        tab_index,
                        snapshot_pane: raw,
                        pane_id,
                        agent_name: pane.agent_name.take(),
                        managed_agent_kind: pane.managed_agent_kind.take(),
                        agent_session: pane.agent_session.take(),
                        agent_resume: pane.agent_resume.take(),
                    });
                }
            }
        }
    }
    summary.pending_agents = pending.len();
    let sessions = root.join("sessions");
    let dest = sessions.join(name);
    // Both roots may be configurable, but an import must never write through a symlink into the source.
    fs::create_dir_all(&root)?;
    let root_real = fs::canonicalize(&root)?;
    if root_real.starts_with(fs::canonicalize(&official)?)
        || fs::symlink_metadata(&root)?.is_symlink()
    {
        return Err(invalid("unsafe fork config root".into()));
    }
    fs::create_dir_all(&sessions)?;
    if fs::symlink_metadata(&sessions)?.is_symlink()
        || fs::canonicalize(&sessions)? != root_real.join("sessions")
    {
        return Err(invalid("unsafe fork sessions directory".into()));
    }
    // Reserving a new directory excludes existing, running and previously imported sessions.
    platform::create_remote_private_dir(&dest)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dest.display())))?;
    let manifest = dest.join("pending-agents.json");
    let temp = dest.join("import-layout.tmp");
    let result: io::Result<()> = (|| {
        write_private_json(&manifest, &pending)?;
        write_private_json(&temp, &snapshot)?;
        // Publish the complete layout without replacing a snapshot, even if another server started.
        fs::hard_link(&temp, dest.join("session.json"))?;
        Ok(())
    })();
    let _ = fs::remove_file(&temp);
    if result.is_err() {
        let _ = fs::remove_file(&manifest);
        let _ = fs::remove_dir(&dest);
    }
    result?;
    platform::sync_parent_directory(&dest)?;
    platform::sync_parent_directory(&sessions)?;
    Ok(summary)
}

fn write_private_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut file = platform::create_private_state_file(path)?;
    let mut writer = io::BufWriter::new(&mut file);
    serde_json::to_writer_pretty(&mut writer, value)?;
    writer.flush()?;
    drop(writer);
    file.sync_all()
}
