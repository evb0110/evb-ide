use crate::pull_request_review::LineMap;
use anyhow::{Context as _, Result, ensure};
use git::repository::RepoPath;
use gpui::{AppContext as _, AsyncApp, Entity};
use language::Rope;
use project::git_store::Repository;
use std::ops::RangeInclusive;

const MAX_COMMITS: usize = 200;
const MAX_PATCH_BYTES: usize = 128 * 1024;

#[derive(Debug)]
pub(super) struct History {
    pub(super) commits: Vec<Revision>,
    pub(super) truncated: bool,
}

#[derive(Debug)]
pub(super) struct Revision {
    pub(super) sha: String,
    pub(super) author: String,
    pub(super) date: String,
    pub(super) subject: String,
    pub(super) patch: String,
}

pub(super) async fn load(
    repository: Entity<Repository>,
    path: RepoPath,
    text: Rope,
    lines: RangeInclusive<u32>,
    cx: &mut AsyncApp,
) -> Result<History> {
    // A checkout between the two reads must not apply line numbers to a different revision.
    let sha = repository
        .update(cx, |repository, _| repository.head_sha())
        .await??
        .context("This repository has no commits yet.")?;
    let path = path.as_unix_str();
    let head = repository
        .update(cx, |repository, _| {
            repository.read_git_command(vec![
                "cat-file".into(),
                "blob".into(),
                format!("{sha}:{path}"),
            ])
        })
        .await?
        .with_context(|| format!("No committed version of {path} was found at HEAD."))?;
    let (lines, limit) = cx
        .background_spawn(async move { head_range(&head, &text.to_string(), lines) })
        .await?;
    let output = repository
        .update(cx, |repository, _| {
            repository.read_git_command(vec![
                "log".into(),
                "--no-color".into(),
                "--no-notes".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--find-renames".into(),
                "--encoding=UTF-8".into(),
                "--format=%x00%H%x00%an%x00%as%x00%s%x00".into(),
                format!("--max-count={}", limit + 1),
                "-L".into(),
                format!("{},{}:{path}", lines.start(), lines.end()),
                sha,
                "--".into(),
            ])
        })
        .await??;
    cx.background_spawn(async move { parse_history(&output, limit) })
        .await
}

fn head_range(
    head: &str,
    text: &str,
    lines: RangeInclusive<u32>,
) -> Result<(RangeInclusive<u32>, usize)> {
    ensure!(
        !lines.is_empty() && *lines.start() > 0,
        "Invalid line range."
    );
    let rows = lines.start() - 1..*lines.end();
    let (first, last) = if head == text && *lines.end() as usize <= head.lines().count() {
        (*lines.start(), *lines.end())
    } else {
        let map = LineMap::new(head, text);
        let mut committed = rows.filter_map(|row| map.buffer_to_head(row));
        let first = committed.next().context(
            "The selected lines only exist in your local edits. Select committed lines to see their history.",
        )?;
        (first + 1, committed.next_back().unwrap_or(first) + 1)
    };

    // Git repeats the selected text in every patch. Request fewer revisions for large selections.
    let selected_bytes = head
        .lines()
        .skip((first - 1) as usize)
        .take((last - first + 1) as usize)
        .map(|line| line.len() + 1)
        .sum::<usize>();
    let limit = (8 * 1024 * 1024 / selected_bytes.max(1)).clamp(1, MAX_COMMITS);
    Ok((first..=last, limit))
}

fn parse_history(output: &str, limit: usize) -> Result<History> {
    // Git metadata and source can both contain tabs, newlines and control characters.
    // NUL separates fields without treating any printable patch text as a record marker.
    let mut fields = output.split('\0');
    ensure!(fields.next() == Some(""), "Unexpected Git history format.");
    let mut commits = Vec::new();
    while let Some(sha) = fields.next() {
        if commits.len() == limit {
            return Ok(History {
                commits,
                truncated: true,
            });
        }
        let mut field = || fields.next().context("Incomplete Git history record.");
        let author = field()?.to_owned();
        let date = field()?.to_owned();
        let subject = field()?.to_owned();
        let patch = field()?.trim_matches('\n');
        let patch = if patch.len() > MAX_PATCH_BYTES {
            let end = patch.floor_char_boundary(MAX_PATCH_BYTES);
            format!(
                "{}\n… Patch truncated",
                patch.get(..end).context("Invalid patch boundary.")?
            )
        } else {
            patch.to_owned()
        };
        commits.push(Revision {
            sha: sha.to_owned(),
            author,
            date,
            subject,
            patch,
        });
    }
    Ok(History {
        commits,
        truncated: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commit_operations::tests::{
        commit_file, create_repository, init_test, open, run_git,
    };
    use gpui::TestAppContext;
    use serde_json::json;
    use util::test::TempTree;

    #[gpui::test]
    async fn follows_selected_lines_through_local_edits_and_renames(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();
        let tree = TempTree::new(json!({}));
        let root = tree.path();
        create_repository(root);
        let initial = commit_file(root, "original", "top\nold\ntail\n", "Add file");
        let path = "file [1].txt";
        run_git(root, &["mv", "original", path]);
        run_git(root, &["commit", "-qm", "Rename file"]);
        run_git(root, &["config", "user.name", "Second Author"]);
        let edit = commit_file(root, path, "top\nnew\ntail\n", "Change target");
        commit_file(root, path, "top\nnew\nother\n", "Unrelated");
        std::fs::write(root.join(path), "staged\ntop\nnew\nother\n").expect("stage insertion");
        run_git(root, &["add", path]);
        let (_window, repository, _) = open(root, cx).await;
        let history = load(
            repository,
            RepoPath::new(path).expect("valid path"),
            Rope::from("unsaved\nstaged\ntop\nnew\nother\n"),
            4..=4,
            &mut cx.to_async(),
        )
        .await
        .expect("load history");
        assert!(!history.truncated);
        let [latest, oldest] = history.commits.as_slice() else {
            panic!("expected only two changes to line 4, got {history:?}");
        };
        assert_eq!(latest.sha, edit);
        assert_eq!(latest.author, "Second Author");
        assert_eq!(latest.subject, "Change target");
        assert!(!latest.date.is_empty());
        assert!(latest.patch.contains("-old\n+new"));
        assert!(!latest.patch.contains("tail"));
        assert_eq!(oldest.sha, initial);
        assert_eq!(oldest.author, "Test");
        assert!(oldest.patch.contains("+old"));
    }

    #[test]
    fn maps_only_committed_lines_and_handles_crlf() {
        let head = "first\r\nsecond\r\nthird\r\n";
        let text = "inserted\nfirst\nsecond\nchanged\n";
        assert!(head_range(head, text, 1..=1).is_err());
        assert!(head_range(head, text, 4..=4).is_err());
        assert_eq!(head_range(head, text, 1..=4).expect("range").0, 1..=2);
    }

    #[test]
    fn marks_omitted_commits_and_preserves_patch_whitespace() {
        let record = "\0sha\0A\x002026-01-01\0Subject\0\n\n+line  \n";
        let history = parse_history(&record.repeat(2), 1).expect("parse history");
        assert!(history.truncated);
        assert_eq!(history.commits.len(), 1);
        assert_eq!(history.commits.first().expect("revision").patch, "+line  ");
    }
}
