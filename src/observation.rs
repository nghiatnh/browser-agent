//! One browser observation: url, tabs and the accessibility tree, possibly
//! delivered as a delta against the previous tree.

use anyhow::{bail, Result};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum TreeDelta {
    /// The tree is byte-identical to the previous one.
    Unchanged,
    /// Replace `delete_count` lines at `start_line` (0-based) with `lines`.
    Hunk {
        start_line: usize,
        delete_count: usize,
        lines: Vec<String>,
    },
    /// Whole tree, no previous state needed.
    Full(Vec<String>),
    /// Client-side change set computed when the daemon had to send a full
    /// tree (for example after an SPA route change) but most lines survived.
    Diff {
        removed: Vec<String>,
        added: Vec<String>,
    },
}

impl TreeDelta {
    pub fn kind(&self) -> &'static str {
        match self {
            TreeDelta::Unchanged => "unchanged",
            TreeDelta::Hunk { .. } => "delta",
            TreeDelta::Diff { .. } => "diff",
            TreeDelta::Full(_) => "full",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabInfo {
    /// Stable daemon id such as `t1`.
    pub id: String,
    pub title: String,
    pub url: String,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    pub url: String,
    pub title: String,
    pub tabs: Vec<TabInfo>,
    pub delta: TreeDelta,
    /// Full tree after applying the delta; what the model is shown.
    pub tree: Vec<String>,
    /// Lines the hunk deleted, so the prompt can say what disappeared instead of
    /// pointing at line numbers the model cannot reconstruct.
    pub removed: Vec<String>,
    /// Something worth logging but not worth failing over.
    pub note: Option<String>,
}

impl Observation {
    /// Read a snapshot response (`data` from `snapshot`, optionally merged with
    /// `tab_list` fields) and reconstruct the full tree from `previous`.
    pub fn parse(data: &Value, previous: &[String], force_full: bool) -> Result<Self> {
        let snapshot = data
            .get("snapshot")
            .ok_or_else(|| anyhow::anyhow!("snapshot response has no `snapshot` field"))?;
        let delta = parse_delta(snapshot, force_full)?;
        let tree = apply(previous, &delta)?;
        let removed = match &delta {
            TreeDelta::Hunk {
                start_line,
                delete_count,
                ..
            } if *start_line <= previous.len() => {
                let end = (*start_line + delete_count).min(previous.len());
                previous[*start_line..end].to_vec()
            }
            _ => Vec::new(),
        };

        let url = text_field(data, "url")
            .or_else(|| text_field(data, "origin"))
            .unwrap_or_default();
        let title = text_field(data, "title").unwrap_or_default();
        let tabs = parse_tabs(data);

        let mut notes = Vec::new();
        if url.is_empty() {
            notes.push("url not in snapshot response");
        }
        if tabs.is_empty() {
            notes.push("tabs not in snapshot response");
        }

        Ok(Self {
            url,
            title,
            tabs,
            delta,
            tree,
            removed,
            note: (!notes.is_empty()).then(|| notes.join("; ")),
        })
    }

    /// Prompt block for this observation; `previous_prompt_step` is the 1-based
    /// step whose tree the model last saw.
    pub fn render_for_prompt(&self, previous_prompt_step: Option<usize>) -> String {
        let label = previous_prompt_step
            .map(|step| format!("step {step}"))
            .unwrap_or_else(|| "the previous step".to_string());
        self.render(&label)
    }

    /// MCP block for this observation; labels refer to snapshot numbers instead
    /// of agent steps.
    pub fn render_for_mcp(&self, previous_snapshot: Option<usize>) -> String {
        let label = previous_snapshot
            .map(|snapshot| format!("snapshot {snapshot}"))
            .unwrap_or_else(|| "the previous snapshot".to_string());
        self.render(&label)
    }

    fn render(&self, label: &str) -> String {
        let mut out = String::new();
        let url_display = if self.url.is_empty() {
            "?".to_string()
        } else {
            compact_url(&self.url)
        };
        out.push_str(&format!("URL: {url_display}\n"));
        if !self.title.is_empty() {
            out.push_str(&format!("TITLE: {}\n", self.title));
        }
        if self.tabs.len() > 1 {
            out.push_str("TABS:\n");
            for tab in &self.tabs {
                let mark = if tab.active { '*' } else { ' ' };
                out.push_str(&format!(
                    "  {mark} [{}] {} — {}\n",
                    tab.id,
                    tab.title,
                    compact_url(&tab.url)
                ));
            }
        }
        if let Some(note) = &self.note {
            out.push_str(&format!("NOTE: {note}\n"));
        }
        if self.tree.is_empty() {
            out.push_str(
                "DOM: this page exposes no interactive elements (the accessibility tree is empty); \
                 use `read` for its text or `eval` for a script.\n",
            );
            return out;
        }
        match &self.delta {
            TreeDelta::Unchanged => out.push_str(&format!(
                "DOM: unchanged since {label}; refs are still valid.\n"
            )),
            TreeDelta::Full(lines) => {
                out.push_str(&format!("DOM ({} lines):\n", lines.len()));
                for line in lines {
                    out.push_str(&compact_tree_line(line));
                    out.push('\n');
                }
            }
            TreeDelta::Hunk { lines, .. } => {
                render_changes(&mut out, label, &self.removed, lines);
            }
            TreeDelta::Diff { removed, added } => {
                render_changes(&mut out, label, removed, added);
            }
        }
        out
    }

    /// When the daemon sends a full tree but the previous tree still shares
    /// most lines (SPA route change), turn it into a client-side diff so the
    /// model gets only what changed.
    pub fn refine_full_with_previous(&mut self, previous: &[String]) {
        let TreeDelta::Full(new) = &self.delta else {
            return;
        };
        if previous.is_empty() {
            return;
        }
        if previous == new.as_slice() {
            self.delta = TreeDelta::Unchanged;
            return;
        }
        let (removed, added) = line_diff(previous, new);
        if removed.len() + added.len() < new.len() {
            self.delta = TreeDelta::Diff { removed, added };
        }
    }
}

/// Keep long query values from dominating every prompt. The route and every
/// parameter name stay visible; only huge parameter values are shortened.
fn compact_url(url: &str) -> String {
    if url.chars().count() <= 120 {
        return url.to_string();
    }
    let (base, query) = match url.split_once('?') {
        Some((base, query)) => (base, query),
        None => return url.chars().take(120).collect::<String>() + "…",
    };
    let (query, fragment) = match query.split_once('#') {
        Some((query, fragment)) => (query, Some(fragment)),
        None => (query, None),
    };
    let parts: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) if value.chars().count() > 40 => {
                let short: String = value.chars().take(24).collect();
                format!("{key}={short}…({} chars)", value.chars().count())
            }
            _ => pair.to_string(),
        })
        .collect();
    let mut out = format!("{base}?{}", parts.join("&"));
    if let Some(fragment) = fragment {
        if fragment.chars().count() > 40 {
            let short: String = fragment.chars().take(24).collect();
            out.push_str(&format!("#{short}…"));
        } else {
            out.push('#');
            out.push_str(fragment);
        }
    }
    out
}

/// Compact tab list for `browser_tabs action=list`.
pub fn format_tabs(tabs: &[TabInfo]) -> String {
    if tabs.is_empty() {
        return "no tabs".to_string();
    }
    let mut out = String::new();
    for tab in tabs {
        let mark = if tab.active { '*' } else { ' ' };
        out.push_str(&format!(
            "  {mark} [{}] {} — {}\n",
            tab.id,
            tab.title,
            compact_url(&tab.url)
        ));
    }
    out
}

fn render_changes(out: &mut String, step: &str, removed: &[String], added: &[String]) {
    out.push_str(&format!(
        "DOM CHANGE since {step}: only these lines differ from that tree.\n"
    ));
    if !removed.is_empty() {
        out.push_str("removed:\n");
        for line in removed {
            out.push_str(&compact_tree_line(line));
            out.push('\n');
        }
    }
    if !added.is_empty() {
        out.push_str("added:\n");
        for line in added {
            out.push_str(&compact_tree_line(line));
            out.push('\n');
        }
    }
    out.push_str(&format!(
        "All other lines and refs from {step} are still valid.\n"
    ));
}

/// Shorten daemon tree lines for the model without losing refs or meaning:
/// generic roles lose their redundant role word, and the noisy
/// `clickable [cursor:pointer, onclick]` suffix becomes a single `click`.
fn compact_tree_line(line: &str) -> String {
    let mut text = line.to_string();
    let mut clickable = false;
    for suffix in [
        " clickable [cursor:pointer, onclick]",
        " clickable [onclick]",
        " clickable [cursor:pointer]",
        " clickable",
        " [cursor:pointer, onclick]",
        " [onclick]",
        " [cursor:pointer]",
    ] {
        if text.ends_with(suffix) {
            let new_len = text.len() - suffix.len();
            text.truncate(new_len);
            clickable = true;
            break;
        }
    }
    if let Some(pos) = text.find("- generic") {
        let after = pos + "- generic".len();
        if after == text.len() || text[after..].starts_with(' ') {
            text.replace_range(pos..after, "-");
        }
    }
    while text.ends_with("- ") {
        text.truncate(text.len() - 2);
    }
    // `[ref=e12]` or `[expanded=false, ref=e12]` becomes `@e12 [expanded=false]`.
    let mut search = 0;
    while let Some(open_rel) = text[search..].find('[') {
        let open = search + open_rel;
        let Some(close_rel) = text[open..].find(']') else {
            break;
        };
        let close = open + close_rel;
        let inside: Vec<&str> = text[open + 1..close]
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        if let Some((ref_at, ref_value)) = inside
            .iter()
            .enumerate()
            .find_map(|(index, part)| part.strip_prefix("ref=").map(|value| (index, value)))
        {
            if !ref_value.is_empty() {
                let rest: Vec<&str> = inside
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != ref_at)
                    .map(|(_, part)| *part)
                    .collect();
                let mut replacement = format!("@{ref_value}");
                if !rest.is_empty() {
                    replacement.push_str(&format!(" [{}]", rest.join(", ")));
                }
                text.replace_range(open..=close, &replacement);
                search = open + replacement.len();
                continue;
            }
        }
        search = close + 1;
    }
    if clickable {
        text.push_str(" click");
    }
    text
}

/// Line-level LCS diff. Returns the removed lines (old order) and added lines
/// (new order). Huge inputs only trim the common prefix/suffix so a giant page
/// can never make the step loop quadratic.
fn line_diff(previous: &[String], next: &[String]) -> (Vec<String>, Vec<String>) {
    let mut prefix = 0;
    while prefix < previous.len() && prefix < next.len() && previous[prefix] == next[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < previous.len() - prefix
        && suffix < next.len() - prefix
        && previous[previous.len() - 1 - suffix] == next[next.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old = &previous[prefix..previous.len() - suffix];
    let new = &next[prefix..next.len() - suffix];
    if old.is_empty() {
        return (Vec::new(), new.to_vec());
    }
    if new.is_empty() {
        return (old.to_vec(), Vec::new());
    }
    if old.len().saturating_mul(new.len()) > 2_000_000 {
        return (old.to_vec(), new.to_vec());
    }
    let n = old.len();
    let m = new.len();
    let width = m + 1;
    let mut table = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * width + j] = if old[i] == new[j] {
                1 + table[(i + 1) * width + j + 1]
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            removed.push(old[i].clone());
            i += 1;
        } else {
            added.push(new[j].clone());
            j += 1;
        }
    }
    removed.extend_from_slice(&old[i..]);
    added.extend_from_slice(&new[j..]);
    (removed, added)
}

/// First ref on one tree line. The daemon prints `[ref=e3]` for plain elements
/// and `[expanded=false, ref=e6]` for elements with attributes, so the ref is
/// not always the first thing inside the brackets.
pub fn first_ref(line: &str) -> Option<String> {
    let start = line.find("ref=")? + 4;
    let value: String = line[start..]
        .chars()
        .take_while(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-'))
        .collect();
    (!value.is_empty()).then_some(value)
}

/// Every ref in the tree, without the `@` the model writes.
pub fn collect_refs(tree: &[String]) -> std::collections::HashSet<String> {
    tree.iter().filter_map(|line| first_ref(line)).collect()
}

/// A tree a caller can carry between steps; `apply` is the only way it grows.
pub fn apply(previous: &[String], delta: &TreeDelta) -> Result<Vec<String>> {
    match delta {
        TreeDelta::Unchanged => Ok(previous.to_vec()),
        TreeDelta::Full(lines) => Ok(lines.clone()),
        TreeDelta::Diff { .. } => {
            bail!("a client-side diff cannot be applied; it already has the new tree")
        }
        TreeDelta::Hunk {
            start_line,
            delete_count,
            lines,
        } => {
            if *start_line > previous.len() {
                bail!(
                    "delta starts at line {start_line} but the cached tree has {} line(s); \
                     ask for a full snapshot",
                    previous.len()
                );
            }
            if *delete_count > previous.len() - start_line {
                bail!(
                    "delta deletes {delete_count} line(s) from line {start_line} but only {} \
                     line(s) remain; ask for a full snapshot",
                    previous.len() - start_line
                );
            }
            let mut out = Vec::with_capacity(previous.len() - delete_count + lines.len());
            out.extend_from_slice(&previous[..*start_line]);
            out.extend(lines.iter().cloned());
            out.extend_from_slice(&previous[*start_line + delete_count..]);
            Ok(out)
        }
    }
}

fn text_field(data: &Value, key: &str) -> Option<String> {
    data.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn lines_of(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

/// `data.snapshot` is a string for a plain snapshot and an object for a delta
/// one; see `docs/wire.md`.
fn parse_delta(snapshot: &Value, force_full: bool) -> Result<TreeDelta> {
    match snapshot {
        Value::String(text) => Ok(TreeDelta::Full(lines_of(text))),
        Value::Object(map) => {
            let kind = map.get("kind").and_then(Value::as_str).unwrap_or("full");
            if force_full && kind != "full" {
                bail!(
                    "a full tree was requested but the daemon answered `{kind}`; \
                     take another snapshot"
                );
            }
            match kind {
                "full" => {
                    let tree = map
                        .get("tree")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow::anyhow!("full delta snapshot has no `tree`"))?;
                    Ok(TreeDelta::Full(lines_of(tree)))
                }
                "unchanged" => Ok(TreeDelta::Unchanged),
                "delta" => {
                    let change = map
                        .get("treeChange")
                        .ok_or_else(|| anyhow::anyhow!("delta snapshot has no `treeChange`"))?;
                    let start_line = change
                        .get("startLine")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| anyhow::anyhow!("treeChange has no `startLine`"))?
                        as usize;
                    let delete_count = change
                        .get("deleteCount")
                        .and_then(Value::as_u64)
                        .unwrap_or_default() as usize;
                    // Observed both shapes from the daemon: one multi-line string
                    // and an array of single lines (short hunks, e.g. form fills).
                    let lines = match change.get("lines") {
                        Some(Value::String(text)) => lines_of(text),
                        Some(Value::Array(items)) => items
                            .iter()
                            .filter_map(Value::as_str)
                            .flat_map(lines_of)
                            .collect(),
                        _ => Vec::new(),
                    };
                    Ok(TreeDelta::Hunk {
                        start_line,
                        delete_count,
                        lines,
                    })
                }
                other => bail!("unknown snapshot delta kind `{other}`"),
            }
        }
        other => bail!("snapshot field has an unexpected shape: {other}"),
    }
}

fn parse_tabs(data: &Value) -> Vec<TabInfo> {
    let Some(items) = data.get("tabs").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|tab| {
            Some(TabInfo {
                id: tab.get("tabId").and_then(Value::as_str)?.to_string(),
                title: tab
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                url: tab
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                active: tab.get("active").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prev_fixture() -> Vec<String> {
        vec![
            "- link \"A\" [ref=e1]".to_string(),
            "- link \"B\" [ref=e2]".to_string(),
        ]
    }

    fn tabs_fixture() -> Vec<TabInfo> {
        vec![
            TabInfo {
                id: "t1".to_string(),
                title: "Example".to_string(),
                url: "https://example.com".to_string(),
                active: true,
            },
            TabInfo {
                id: "t2".to_string(),
                title: "Docs".to_string(),
                url: "https://docs.test/x".to_string(),
                active: false,
            },
        ]
    }

    fn obs_with(delta: TreeDelta, tree: Vec<String>) -> Observation {
        Observation {
            url: "https://example.com".to_string(),
            title: "Example".to_string(),
            tabs: tabs_fixture(),
            delta,
            tree,
            removed: Vec::new(),
            note: None,
        }
    }

    #[test]
    fn applies_a_hunk_to_the_previous_tree() {
        let delta = TreeDelta::Hunk {
            start_line: 1,
            delete_count: 1,
            lines: vec!["- link \"C\" [ref=e3]".to_string()],
        };
        assert_eq!(
            apply(&prev_fixture(), &delta).unwrap(),
            vec![
                "- link \"A\" [ref=e1]".to_string(),
                "- link \"C\" [ref=e3]".to_string()
            ]
        );
    }

    #[test]
    fn unchanged_keeps_the_previous_tree() {
        assert_eq!(
            apply(&prev_fixture(), &TreeDelta::Unchanged).unwrap(),
            prev_fixture()
        );
    }

    #[test]
    fn a_hunk_can_insert_lines() {
        let delta = TreeDelta::Hunk {
            start_line: 2,
            delete_count: 0,
            lines: vec!["- button \"Go\" [ref=e7]".to_string()],
        };
        assert_eq!(
            apply(&prev_fixture(), &delta).unwrap(),
            vec![
                "- link \"A\" [ref=e1]".to_string(),
                "- link \"B\" [ref=e2]".to_string(),
                "- button \"Go\" [ref=e7]".to_string()
            ]
        );
    }

    #[test]
    fn out_of_range_hunk_is_an_error_not_a_silent_corruption() {
        let delta = TreeDelta::Hunk {
            start_line: 9,
            delete_count: 0,
            lines: vec!["x".to_string()],
        };
        assert!(apply(&prev_fixture(), &delta).is_err());
        let delta = TreeDelta::Hunk {
            start_line: 0,
            delete_count: 5,
            lines: vec![],
        };
        assert!(apply(&prev_fixture(), &delta).is_err());
        let parsed = Observation::parse(
            &json!({"snapshot": {"kind": "delta", "treeChange": {"startLine": 9, "deleteCount": 0, "lines": "x"}}}),
            &prev_fixture(),
            false,
        );
        let err = parsed.unwrap_err();
        assert!(
            format!("{err:#}").contains("line"),
            "parse must not swallow a bad hunk: {err:#}"
        );
    }

    #[test]
    fn parses_a_hunk_whose_lines_arrive_as_an_array() {
        let prev = vec!["- a [ref=e1]".to_string(), "- b [ref=e2]".to_string()];
        let obs = Observation::parse(
            &json!({"snapshot": {"kind": "delta", "treeChange": {
                "startLine": 1, "deleteCount": 1, "lines": ["- b2 [ref=e3]", "- c [ref=e4]"]}}}),
            &prev,
            false,
        )
        .unwrap();
        assert_eq!(
            obs.tree,
            vec![
                "- a [ref=e1]".to_string(),
                "- b2 [ref=e3]".to_string(),
                "- c [ref=e4]".to_string()
            ]
        );
    }

    #[test]
    fn parses_a_plain_tree_from_a_non_delta_snapshot() {
        let obs = Observation::parse(
            &json!({
                "url": "https://example.com/",
                "title": "Example",
                "snapshot": "- link \"A\" [ref=e1]\n- link \"B\" [ref=e2]\n",
                "tabs": [{"tabId": "t1", "title": "Example", "url": "https://example.com/", "active": true}]
            }),
            &[],
            false,
        )
        .unwrap();
        assert_eq!(obs.delta, TreeDelta::Full(prev_fixture()));
        assert_eq!(obs.tree, prev_fixture());
        assert_eq!(obs.url, "https://example.com/");
        assert_eq!(obs.tabs.len(), 1);
        assert!(obs.note.is_none(), "{:?}", obs.note);
    }

    #[test]
    fn parses_a_delta_full_tree() {
        let obs = Observation::parse(
            &json!({"snapshot": {"kind": "full", "revision": 1, "tree": "- link \"A\" [ref=e1]"}}),
            &[],
            false,
        )
        .unwrap();
        assert_eq!(
            obs.delta,
            TreeDelta::Full(vec!["- link \"A\" [ref=e1]".to_string()])
        );
    }

    #[test]
    fn parses_unchanged_against_the_previous_tree() {
        let obs = Observation::parse(
            &json!({"snapshot": {"kind": "unchanged", "baseRevision": 1, "revision": 2}}),
            &prev_fixture(),
            false,
        )
        .unwrap();
        assert_eq!(obs.delta, TreeDelta::Unchanged);
        assert_eq!(obs.tree, prev_fixture());
    }

    #[test]
    fn parses_a_hunk_delta_and_applies_it() {
        let obs = Observation::parse(
            &json!({"snapshot": {"kind": "delta", "baseRevision": 1, "revision": 2,
                "treeChange": {"startLine": 1, "deleteCount": 1, "lines": "- link \"C\" [ref=e3]"}}}),
            &prev_fixture(),
            false,
        )
        .unwrap();
        assert_eq!(
            obs.tree,
            vec![
                "- link \"A\" [ref=e1]".to_string(),
                "- link \"C\" [ref=e3]".to_string()
            ]
        );
        assert!(matches!(obs.delta, TreeDelta::Hunk { .. }));
    }

    #[test]
    fn force_full_rejects_a_delta_instead_of_guessing() {
        let err = Observation::parse(
            &json!({"snapshot": {"kind": "unchanged", "baseRevision": 1, "revision": 2}}),
            &prev_fixture(),
            true,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("full"), "{err:#}");
    }

    #[test]
    fn a_snapshot_without_a_tree_is_an_error() {
        let err = Observation::parse(&json!({"url": "https://x/"}), &[], false).unwrap_err();
        assert!(format!("{err:#}").contains("snapshot"), "{err:#}");
    }

    #[test]
    fn missing_url_and_tabs_become_a_note_not_an_error() {
        let obs =
            Observation::parse(&json!({"snapshot": "- link \"A\" [ref=e1]"}), &[], false).unwrap();
        assert!(obs.note.as_deref().unwrap_or("").contains("url"));
        assert!(obs.tabs.is_empty());
    }

    #[test]
    fn unchanged_tree_tells_the_model_refs_are_still_valid() {
        let obs = obs_with(TreeDelta::Unchanged, vec!["- link [ref=e1]".to_string()]);
        let text = obs.render_for_prompt(Some(4));
        assert!(text.contains("unchanged since step 4"), "{text}");
        assert!(text.contains("refs are still valid"), "{text}");
        assert!(!text.contains("DOM ("), "{text}");
    }

    #[test]
    fn empty_tree_is_explained_instead_of_rendered_as_nothing() {
        let obs = obs_with(TreeDelta::Full(vec![]), vec![]);
        let text = obs.render_for_prompt(None);
        assert!(text.contains("no interactive elements"), "{text}");
        assert!(text.contains("use `read`"), "{text}");
    }

    #[test]
    fn tabs_block_marks_the_active_tab() {
        let text = obs_with(TreeDelta::Unchanged, prev_fixture()).render_for_prompt(Some(1));
        assert!(
            text.contains("* [t1] Example"),
            "active tab must be starred: {text}"
        );
        assert!(text.contains("  [t2] Docs"), "{text}");
    }

    #[test]
    fn full_tree_is_rendered_with_its_line_count() {
        let text =
            obs_with(TreeDelta::Full(prev_fixture()), prev_fixture()).render_for_prompt(None);
        assert!(text.contains("DOM (2 lines)"), "{text}");
        assert!(text.contains("- link \"B\" @e2"), "{text}");
    }

    #[test]
    fn hunk_render_says_the_rest_is_unchanged() {
        let mut obs = obs_with(
            TreeDelta::Hunk {
                start_line: 1,
                delete_count: 1,
                lines: vec!["- link \"C\" [ref=e3]".to_string()],
            },
            vec![
                "- link \"A\" [ref=e1]".to_string(),
                "- link \"C\" [ref=e3]".to_string(),
            ],
        );
        obs.removed = vec!["- link \"B\" [ref=e2]".to_string()];
        let text = obs.render_for_prompt(Some(3));
        assert!(text.contains("DOM CHANGE since step 3"), "{text}");
        assert!(text.contains("removed:\n- link \"B\" @e2"), "{text}");
        assert!(text.contains("added:\n- link \"C\" @e3"), "{text}");
        assert!(!text.contains("line 1"), "no line numbers: {text}");
        assert!(text.contains("still valid"), "{text}");
    }

    #[test]
    fn a_parsed_hunk_reports_the_lines_it_replaced() {
        let obs = Observation::parse(
            &json!({"snapshot": {"kind": "delta",
                "treeChange": {"startLine": 1, "deleteCount": 1, "lines": "- link \"C\" [ref=e3]"}}}),
            &prev_fixture(),
            false,
        )
        .unwrap();
        assert_eq!(obs.removed, vec!["- link \"B\" [ref=e2]".to_string()]);
        let text = obs.render_for_prompt(Some(1));
        assert!(
            text.contains("- link \"B\" @e2"),
            "the model must see what vanished: {text}"
        );
    }

    #[test]
    fn collect_refs_reads_every_ref_in_the_tree() {
        let refs = collect_refs(&[
            "- link \"A\" [ref=e1]".to_string(),
            "- textbox \"q\" [ref=e7] value=hi".to_string(),
            // Real daemon output: attributes come before the ref.
            "- combobox \"Country\" [expanded=false, ref=e6]: Vietnam".to_string(),
            "- option \"Vietnam\" [selected, ref=e8]".to_string(),
            "- paragraph".to_string(),
        ]);
        assert_eq!(
            refs,
            std::collections::HashSet::from([
                "e1".to_string(),
                "e7".to_string(),
                "e6".to_string(),
                "e8".to_string()
            ])
        );
    }

    #[test]
    fn first_ref_finds_the_ref_next_to_attributes() {
        assert_eq!(
            first_ref("- combobox \"Country\" [expanded=false, ref=e6]: Vietnam").as_deref(),
            Some("e6")
        );
        assert_eq!(
            first_ref("- heading \"x\" [level=1, ref=e1]").as_deref(),
            Some("e1")
        );
        assert_eq!(first_ref("- paragraph"), None);
    }

    #[test]
    fn client_refines_a_full_tree_into_a_small_diff() {
        let prev = vec![
            "- link \"A\" [ref=e1]".to_string(),
            "- link \"B\" [ref=e2]".to_string(),
            "- link \"C\" [ref=e3]".to_string(),
        ];
        let next = [
            "- link \"A\" [ref=e1]".to_string(),
            "- link \"B2\" [ref=e4]".to_string(),
            "- link \"C\" [ref=e3]".to_string(),
        ];
        let mut obs = Observation::parse(
            &json!({"snapshot": {"kind": "full", "tree": next.join("\n")}}),
            &prev,
            false,
        )
        .unwrap();
        obs.refine_full_with_previous(&prev);
        assert!(
            matches!(obs.delta, TreeDelta::Diff { .. }),
            "{:?}",
            obs.delta
        );
        let text = obs.render_for_prompt(Some(2));
        assert!(text.contains("DOM CHANGE since step 2"), "{text}");
        assert!(text.contains("- link \"B\" @e2"), "{text}");
        assert!(text.contains("- link \"B2\" @e4"), "{text}");
        assert!(
            !text.contains("- link \"A\""),
            "unchanged lines stay out: {text}"
        );
    }

    #[test]
    fn client_marks_an_identical_full_tree_as_unchanged() {
        let prev = prev_fixture();
        let mut obs = Observation::parse(
            &json!({"snapshot": {"kind": "full", "tree": prev.join("\n")}}),
            &prev,
            false,
        )
        .unwrap();
        obs.refine_full_with_previous(&prev);
        assert_eq!(obs.delta, TreeDelta::Unchanged);
    }

    #[test]
    fn client_keeps_a_full_tree_when_the_page_is_new() {
        let prev = prev_fixture();
        let next = [
            "- heading \"New page\" [ref=e9]".to_string(),
            "- button \"Go\" [ref=e10]".to_string(),
        ];
        let mut obs = Observation::parse(
            &json!({"snapshot": {"kind": "full", "tree": next.join("\n")}}),
            &prev,
            false,
        )
        .unwrap();
        obs.refine_full_with_previous(&prev);
        assert!(matches!(obs.delta, TreeDelta::Full(_)), "{:?}", obs.delta);
    }

    #[test]
    fn compact_tree_line_drops_noise_but_keeps_refs_and_clickability() {
        assert_eq!(
            compact_tree_line(
                "  - generic \"Analysis\" [ref=e43] hint=\"id:analysis\" clickable [cursor:pointer, onclick]"
            ),
            "  - \"Analysis\" @e43 hint=\"id:analysis\" click"
        );
        assert_eq!(
            compact_tree_line("  - generic [ref=e55] clickable [cursor:pointer, onclick]"),
            "  - @e55 click"
        );
        assert_eq!(
            compact_tree_line("- main \"Root\" [ref=e1] clickable [onclick]"),
            "- main \"Root\" @e1 click"
        );
        assert_eq!(
            compact_tree_line("  - button \"Go\" @e6]"),
            "  - button \"Go\" @e6]"
        );
        assert_eq!(
            compact_tree_line("    - combobox @e63 [expanded=false] hint=\"id:rc_select_1\""),
            "    - combobox @e63 [expanded=false] hint=\"id:rc_select_1\""
        );
    }

    #[test]
    fn compact_url_shortens_huge_query_values_but_keeps_routes_and_keys() {
        let long = "https://talk2data.bioturing.com/?version_id=v6&params=N4IgbgpgTgzglgewHYgFzgGwgDQhhAFwLiQHM0Qc8ALAQyggBUEBrCFdEAXyA&tab=analysis";
        let mut obs = obs_with(TreeDelta::Unchanged, prev_fixture());
        obs.url = long.to_string();
        let rendered = obs.render_for_prompt(Some(1));
        assert!(rendered.contains("version_id=v6"), "{rendered}");
        assert!(rendered.contains("tab=analysis"), "{rendered}");
        assert!(
            rendered.contains("params=N4IgbgpgTgzglgewHYgFzgGw…"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("&params=N4IgbgpgTgzglgewHYgFzgGwgDQhh"),
            "{rendered}"
        );
    }

    #[test]
    fn a_note_is_surfaced_in_the_rendered_block() {
        let mut obs = obs_with(TreeDelta::Unchanged, prev_fixture());
        obs.note = Some("url/tabs not in snapshot response".to_string());
        let text = obs.render_for_prompt(Some(1));
        assert!(text.contains("NOTE: url/tabs"), "{text}");
    }

    #[test]
    fn mcp_render_unchanged_references_previous_snapshot() {
        let obs = obs_with(TreeDelta::Unchanged, prev_fixture());
        let text = obs.render_for_mcp(Some(1));
        assert!(text.contains("unchanged since snapshot 1"), "{text}");
        assert!(text.contains("refs are still valid"), "{text}");
        assert!(!text.contains("step 1"), "{text}");
    }

    #[test]
    fn render_for_mcp_diff_uses_snapshot_label_and_compact_lines() {
        let obs = obs_with(
            TreeDelta::Diff {
                removed: vec!["- link \"Old\" [ref=e2]".to_string()],
                added: vec!["- link \"New\" [ref=e5]".to_string()],
            },
            vec!["- link \"New\" [ref=e5]".to_string()],
        );
        let text = obs.render_for_mcp(Some(2));
        assert!(text.contains("DOM CHANGE since snapshot 2"), "{text}");
        assert!(text.contains("- link \"Old\" @e2"), "{text}");
        assert!(text.contains("- link \"New\" @e5"), "{text}");
        assert!(text.contains("from snapshot 2 are still valid"), "{text}");
        assert!(!text.contains("step 2"), "{text}");
    }

    #[test]
    fn format_tabs_marks_active_tab_and_compacts_url() {
        let long = "https://example.com/search?q=abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ&page=2";
        let tabs = vec![
            TabInfo {
                id: "t1".to_string(),
                title: "Search".to_string(),
                url: long.to_string(),
                active: true,
            },
            TabInfo {
                id: "t2".to_string(),
                title: "Docs".to_string(),
                url: "https://docs.test/x".to_string(),
                active: false,
            },
        ];
        let text = format_tabs(&tabs);
        assert!(text.contains("* [t1] Search — https://example.com/search?q=abcdefghijklmnopqrstuvwx…(98 chars)&page=2"), "{text}");
        assert!(text.contains("  [t2] Docs — https://docs.test/x"), "{text}");
        assert!(!text.contains("ABCDEFGHIJKLMNOPQRSTUVWXYZ"), "{text}");
    }
}
