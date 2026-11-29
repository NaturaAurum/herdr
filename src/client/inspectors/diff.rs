use super::{output, Line};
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
    let diff: Diff = serde_json::from_slice(bytes).map_err(|_| "Unsupported sem diff JSON")?;
    let mut rows = Vec::new();
    for change in diff.changes {
        rows.push(Line::plain(format!(
            "{} {}",
            change.change_type, change.entity_name
        )));
        rows.push(Line::plain(match change.start_line {
            Some(line) => format!("{}:{line}", change.file_path),
            None => change.file_path,
        }));
        let mut before = change.before_content.as_deref().unwrap_or_default().lines();
        let mut after = change.after_content.as_deref().unwrap_or_default().lines();
        while before
            .clone()
            .next()
            .is_some_and(|s| Some(s) == after.clone().next())
        {
            before.next();
            after.next();
        }
        while before
            .clone()
            .next_back()
            .is_some_and(|s| Some(s) == after.clone().next_back())
        {
            before.next_back();
            after.next_back();
        }
        for (sign, line) in before.map(|s| ('-', s)).chain(after.map(|s| ('+', s))) {
            if rows.len() >= MAX_ROWS {
                break;
            }
            rows.push(Line::plain(format!("{sign} {line}")));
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
        rows.push(Line::plain(format!(
            "{} binary: {}",
            f.file_status, f.file_path
        )));
    }
    if rows.is_empty() {
        rows.push(Line::plain("No tracked semantic changes against HEAD"));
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
                "modified quota",
                "quota.py:2",
                "-     return 1",
                "+     return 2",
                "added binary: image.png"
            ]
        );
    }
}
