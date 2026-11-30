use super::{output, Line, Tone};
use serde::Deserialize;
use std::path::Path;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Diff<'a> {
    #[serde(borrow)]
    changes: Vec<Change<'a>>,
    #[serde(default)]
    binary_changes: Vec<Binary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Change<'a> {
    file_path: String,
    change_type: &'a str,
    entity_name: String,
    start_line: Option<usize>,
    before_content: Option<String>,
    after_content: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Binary {
    file_path: String,
    file_status: String,
}

pub(crate) async fn load(cwd: &Path) -> Result<Vec<Line>, String> {
    let mut cmd = crate::platform::offline_sem_command()?;
    cmd.current_dir(cwd)
        .args(["diff", "HEAD", "--json", "--verbose"]);
    let bytes = output(cmd, "sem diff HEAD").await?;
    lines(&bytes)
}

fn lines(bytes: &[u8]) -> Result<Vec<Line>, String> {
    const MAX_ROWS: usize = 1000;
    const FILE_PREVIEW_ROWS: usize = 80;
    const MORE: &str = "  ⋯ remaining file changes omitted";
    let mut diff: Diff = serde_json::from_slice(bytes).map_err(|_| "Unsupported sem diff JSON")?;
    if diff.changes.is_empty() && diff.binary_changes.is_empty() {
        return Ok(vec![Line::styled(
            &[
                ("No tracked semantic changes", Tone::Strong),
                (" · HEAD", Tone::Dim),
            ],
            None,
        )]);
    }
    diff.changes.sort_unstable_by(|a, b| {
        (&a.file_path, a.start_line, &a.entity_name).cmp(&(
            &b.file_path,
            b.start_line,
            &b.entity_name,
        ))
    });
    let total = diff.changes.len() + diff.binary_changes.len();
    let count = format!("{total} change{}", if total == 1 { "" } else { "s" });
    let mut rows = vec![Line::styled(
        &[(&count, Tone::Strong), (" · vs HEAD", Tone::Dim)],
        None,
    )];
    let mut file = None;
    let mut file_end = 0;
    for change in &diff.changes {
        if file != Some(change.file_path.as_str()) {
            file = Some(&change.file_path);
            file_end = rows.len() + FILE_PREVIEW_ROWS;
            rows.push(Line::plain(""));
            let (dir, name) = change
                .file_path
                .rsplit_once('/')
                .unwrap_or(("", &change.file_path));
            let gap = if dir.is_empty() { "" } else { "  " };
            rows.push(Line::styled(
                &[
                    (name, Tone::AccentStrong),
                    (gap, Tone::Dim),
                    (dir, Tone::Dim),
                ],
                None,
            ));
        } else if rows.len() >= file_end {
            if rows.len() == file_end {
                rows.push(Line::styled(&[(MORE, Tone::Dim)], None));
            }
            continue;
        }
        let tone = match change.change_type {
            "added" => Tone::Good,
            "removed" | "deleted" => Tone::Bad,
            _ => Tone::Warn,
        };
        let location = change
            .start_line
            .map(|n| format!(" :{n}"))
            .unwrap_or_default();
        rows.push(Line::styled(
            &[
                (change.change_type, tone),
                ("  ", Tone::Plain),
                (&change.entity_name, Tone::Strong),
                (&location, Tone::Dim),
            ],
            None,
        ));
        let patch = similar::TextDiff::configure()
            .timeout(std::time::Duration::from_millis(40))
            .diff_lines(
                change.before_content.as_deref().unwrap_or_default(),
                change.after_content.as_deref().unwrap_or_default(),
            );
        let mut shown = false;
        let mut gap = false;
        for edit in patch.iter_all_changes() {
            let (sign, tone) = match edit.tag() {
                similar::ChangeTag::Equal => {
                    gap = shown;
                    continue;
                }
                similar::ChangeTag::Delete => ("− ", Tone::Bad),
                similar::ChangeTag::Insert => ("+ ", Tone::Good),
            };
            if rows.len() >= file_end {
                rows.push(Line::styled(&[(MORE, Tone::Dim)], None));
                break;
            }
            if gap && rows.len() + 1 < file_end {
                rows.push(Line::styled(&[("  ⋯", Tone::Dim)], None));
                gap = false;
            }
            shown = true;
            if rows.len() >= MAX_ROWS {
                break;
            }
            let line = edit.value().trim_end_matches(['\r', '\n']);
            let expanded;
            let code = if line.contains('\t') {
                expanded = line.replace('\t', "    ");
                &expanded
            } else {
                line
            };
            rows.push(Line::styled(&[(sign, tone), (code, tone)], None));
        }
        if rows.len() >= MAX_ROWS {
            rows.push(Line::plain("Display limited to 1000 rows"));
            return Ok(rows);
        }
    }
    for f in diff.binary_changes {
        if rows.len() >= MAX_ROWS {
            rows.push(Line::plain("Display limited to 1000 rows"));
            break;
        }
        rows.push(Line::styled(
            &[
                ("binary  ", Tone::Dim),
                (&f.file_path, Tone::Strong),
                ("  ", Tone::Dim),
                (&f.file_status, Tone::Branch),
            ],
            None,
        ));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspector_diff_shows_entity_location_and_changed_lines() {
        let rows = lines(br#"{"changes":[{"filePath":"quota.py","changeType":"modified","entityName":"quota","startLine":2,"beforeContent":"def quota():\n    return 1\n# end","afterContent":"def quota():\n    return 2\n# end"}],"binaryChanges":[{"filePath":"image.png","fileStatus":"added"}]}"#).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
            [
                "2 changes · vs HEAD",
                "",
                "quota.py",
                "modified  quota :2",
                "−     return 1",
                "+     return 2",
                "binary  image.png  added"
            ]
        );
        assert_eq!(rows[4].runs.last().unwrap().1, Tone::Bad);
        assert_eq!(rows[5].runs.last().unwrap().1, Tone::Good);
    }

    #[test]
    fn inspector_diff_keeps_separated_edits_together_without_repainting_unchanged_code() {
        let rows = lines(br#"{"changes":[{"filePath":"q.py","changeType":"modified","entityName":"q","beforeContent":"old1\nkeep\nold2","afterContent":"new1\nkeep\nnew2"}]}"#).unwrap();
        let changed: Vec<_> = rows.iter().skip(4).map(|row| row.text.as_str()).collect();
        assert_eq!(changed, ["− old1", "+ new1", "  ⋯", "− old2", "+ new2"]);
    }
}
