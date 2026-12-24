//! `atlassian-slim` layer: drop the hypermedia and envelope fields Atlassian
//! REST / Rovo MCP responses repeat on every nested object.
//!
//! Fork-only method — not present upstream.
//!
//! Every Jira object Rovo returns (issue, status, issuetype, priority, project,
//! user, link type) carries its own `self` API URL, `iconUrl`, four
//! `avatarUrls`, and the issue an `expand` list; the response ends in a
//! `context` envelope of session ids and feature flags. None of it is content
//! an agent acts on (`webUrl` and `key` stay), yet it is 43.5% of the bytes:
//! measured 2026-11-07 over 1483 real Rovo JSON results from Claude Code
//! transcripts (7.72M → 4.36M chars; getJiraIssue −37.5%,
//! createJiraIssue −45.1%, searchJiraIssuesUsingJql −46.6%).
//!
//! A create, edit or transition also answers with the issue's whole
//! description: the text the agent has just sent, or one it did not ask for.
//! Replacing it by its length takes 74% off what was left of those results
//! (1.51M → 0.39M chars over 363 calls, 2026-12-14..24).
//!
//! Scope it to the Atlassian server in a rule — `self` is an ordinary field
//! name elsewhere:
//!
//! ```toml
//! [[hook.after_tool.mcp]]
//! name = "rovo-slim"
//! when = { server = "claude_ai_Atlassian_Rovo" }
//! use  = ["atlassian-slim"]
//! ```

use crate::block::{Block, ContentFormat};
use crate::method::{CostClass, Method, MethodCtx, MethodInfo, Outcome, Produces, Recovery};
use serde_json::Value;

/// Dropped at any depth.
const NOISE_KEYS: &[&str] = &["self", "iconUrl", "avatarUrls", "expand", "colorName"];

/// Top-level copy of the call's own `jql`, `fields` and `maxResults`.
const SEARCH_INPUTS_KEY: &str = "searchRefreshInputs";

/// Tools that answer a write with the whole issue.
const WRITE_TOOLS: &[&str] = &["createJiraIssue", "editJiraIssue", "transitionJiraIssue"];

/// Longest description (chars) a write result keeps.
const MAX_WRITTEN_DESCRIPTION: usize = 200;

/// Fields that mark a top-level `context` object as Rovo's request envelope
/// rather than data that happens to be called `context`.
const ENVELOPE_MARKERS: &[&str] = &["cloudId", "toolName", "mcpClientName", "invocationId"];

pub struct AtlassianSlim;

impl Method for AtlassianSlim {
    fn name(&self) -> &'static str {
        "atlassian-slim"
    }

    fn info(&self) -> MethodInfo {
        MethodInfo {
            cost: CostClass::Fast,
            consumes: &[ContentFormat::Json],
            produces: Produces::Format(ContentFormat::Json),
            // Drops fields outright; the original stays in the recall store.
            lossy: true,
            recovery: Recovery::Recall,
            ..MethodInfo::LOSSLESS_TRANSFORM
        }
    }

    fn apply(&self, block: &Block, _ctx: &MethodCtx) -> Outcome {
        let is_write = block
            .origin
            .tool
            .as_deref()
            .and_then(|tool| tool.rsplit("__").next())
            .is_some_and(|tool| WRITE_TOOLS.contains(&tool));
        match slim(block.text, is_write) {
            Some(out) => Outcome::Continue(out),
            None => Outcome::Skip,
        }
    }
}

/// Returns `None` when the input is not JSON or carries none of the fields,
/// so an untouched block keeps its original bytes.
fn slim(input: &str, is_write: bool) -> Option<String> {
    let mut value: Value = serde_json::from_str(input.trim()).ok()?;
    let mut dropped = drop_envelope(&mut value);
    dropped |= drop_search_inputs(&mut value);
    dropped |= drop_noise(&mut value);
    if is_write {
        dropped |= drop_written_descriptions(&mut value);
    }
    if !dropped {
        return None;
    }
    serde_json::to_string(&value).ok()
}

fn drop_envelope(value: &mut Value) -> bool {
    let Some(obj) = value.as_object_mut() else {
        return false;
    };
    let is_envelope = obj
        .get("context")
        .and_then(Value::as_object)
        .is_some_and(|ctx| ENVELOPE_MARKERS.iter().any(|k| ctx.contains_key(*k)));
    is_envelope && obj.shift_remove("context").is_some()
}

fn drop_search_inputs(value: &mut Value) -> bool {
    value
        .as_object_mut()
        .is_some_and(|obj| obj.shift_remove(SEARCH_INPUTS_KEY).is_some())
}

/// Replaces the description with `descriptionLength`. A new key rather than a
/// note under `description`, which an agent could take for the ticket's text
/// and write back.
fn drop_written_descriptions(value: &mut Value) -> bool {
    let Some(nodes) = value
        .pointer_mut("/issues/nodes")
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let mut dropped = false;
    for node in nodes {
        let Some(fields) = node.get_mut("fields").and_then(Value::as_object_mut) else {
            continue;
        };
        let length = fields
            .get("description")
            .and_then(Value::as_str)
            .map_or(0, |text| text.chars().count());
        if length > MAX_WRITTEN_DESCRIPTION {
            fields.shift_remove("description");
            fields.insert("descriptionLength".to_string(), length.into());
            dropped = true;
        }
    }
    dropped
}

fn drop_noise(value: &mut Value) -> bool {
    match value {
        Value::Object(obj) => {
            let before = obj.len();
            obj.retain(|k, _| !NOISE_KEYS.contains(&k.as_str()));
            let mut dropped = obj.len() != before;
            for child in obj.values_mut() {
                dropped |= drop_noise(child);
            }
            dropped
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |acc, item| drop_noise(item) | acc),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::Origin;

    fn ctx() -> MethodCtx<'static> {
        MethodCtx { source: "mcp" }
    }

    fn run(text: &str) -> Outcome {
        AtlassianSlim.apply(&crate::testutil::block(text, ContentFormat::Json), &ctx())
    }

    /// The shape of a real `createJiraIssue` result (2026-11-07), values
    /// replaced with example.com ones.
    const CREATED: &str = r#"{"issues":{"nodes":[{"expand":"renderedFields,names,schema,operations,editmeta,changelog,versionedRepresentations","id":"10001","self":"https://api.example.com/ex/jira/0000/rest/api/3/issue/10001","key":"DEV-1","fields":{"summary":"Revoke refresh tokens on logout","issuetype":{"self":"https://api.example.com/ex/jira/0000/rest/api/3/issuetype/10103","id":"10103","description":"A problem or error.","iconUrl":"https://api.example.com/ex/jira/0000/rest/api/2/universal_avatar/view/type/issuetype/avatar/10303?size=medium","name":"Bug","subtask":false,"avatarId":10303,"hierarchyLevel":0},"project":{"self":"https://api.example.com/ex/jira/0000/rest/api/3/project/10001","id":"10001","key":"DEV","name":"Development","projectTypeKey":"software","simplified":false,"avatarUrls":{"48x48":"https://api.example.com/ex/jira/0000/rest/api/3/universal_avatar/view/type/project/avatar/10400","24x24":"https://api.example.com/ex/jira/0000/rest/api/3/universal_avatar/view/type/project/avatar/10400?size=small","16x16":"https://api.example.com/ex/jira/0000/rest/api/3/universal_avatar/view/type/project/avatar/10400?size=xsmall","32x32":"https://api.example.com/ex/jira/0000/rest/api/3/universal_avatar/view/type/project/avatar/10400?size=medium"}},"description":"Logging out only clears the cookie.","assignee":null,"status":{"self":"https://api.example.com/ex/jira/0000/rest/api/3/status/10000","description":"","iconUrl":"https://api.example.com/ex/jira/0000/","name":"Backlog","id":"10000","statusCategory":{"self":"https://api.example.com/ex/jira/0000/rest/api/3/statuscategory/2","id":2,"key":"new","colorName":"blue-gray","name":"To Do"}}},"webUrl":"https://example.atlassian.net/browse/DEV-1"}]},"context":{"atlassianAccountId":"000000:00000000-0000-0000-0000-000000000000","cloudId":"0000","clientName":"claude.ai","mcpClientName":"claude-code","toolName":"createJiraIssue","endpoint":"v1-authv2:streamable-http","sessionId":"r11-00000000","invocationId":"00000000","env":"prod","featureFlags":{"mcp-app-v2-primary":false,"analytics-jira-mcp-app":true}}}"#;

    #[test]
    fn test_drops_hypermedia_and_envelope_keeps_content() {
        let Outcome::Continue(out) = run(CREATED) else {
            panic!("must continue");
        };
        for gone in [
            "\"self\"",
            "iconUrl",
            "avatarUrls",
            "\"expand\"",
            "featureFlags",
        ] {
            assert!(!out.contains(gone), "{gone} survived: {out}");
        }
        for kept in [
            "\"key\":\"DEV-1\"",
            "Revoke refresh tokens on logout",
            "\"webUrl\":\"https://example.atlassian.net/browse/DEV-1\"",
            "\"name\":\"Backlog\"",
            "\"key\":\"new\"",
            "\"assignee\":null",
            "Logging out only clears the cookie.",
        ] {
            assert!(out.contains(kept), "{kept} lost: {out}");
        }
    }

    #[test]
    fn test_preserves_key_order() {
        let Outcome::Continue(out) = run(CREATED) else {
            panic!("must continue");
        };
        let id = out.find("\"id\":\"10001\"").expect("id");
        let key = out.find("\"key\":\"DEV-1\"").expect("key");
        let fields = out.find("\"fields\"").expect("fields");
        assert!(id < key && key < fields, "{out}");
    }

    #[test]
    fn test_savings_at_least_twenty_percent() {
        let Outcome::Continue(out) = run(CREATED) else {
            panic!("must continue");
        };
        let savings = 100.0 - out.len() as f64 / CREATED.len() as f64 * 100.0;
        assert!(savings >= 20.0, "expected ≥20%, got {savings:.1}%");
    }

    #[test]
    fn test_context_without_envelope_markers_is_data() {
        let input = r#"{"context":{"note":"kept"},"name":"x"}"#;
        assert_eq!(run(input), Outcome::Skip);
    }

    #[test]
    fn test_nested_context_is_never_treated_as_envelope() {
        let input = r#"{"a":{"context":{"cloudId":"1"}}}"#;
        assert_eq!(run(input), Outcome::Skip);
    }

    #[test]
    fn test_noise_inside_arrays_is_dropped() {
        let input = r#"[{"self":"u","key":"A-1"},{"self":"u","key":"A-2"}]"#;
        assert_eq!(
            run(input),
            Outcome::Continue(r#"[{"key":"A-1"},{"key":"A-2"}]"#.to_string())
        );
    }

    #[test]
    fn test_nothing_to_drop_skips() {
        assert_eq!(run(r#"{"key":"A-1"}"#), Outcome::Skip);
    }

    #[test]
    fn test_non_json_skips() {
        assert_eq!(run("Issue DEV-1 created"), Outcome::Skip);
        assert_eq!(run(""), Outcome::Skip);
    }

    fn run_tool(tool: &str, text: &str) -> Outcome {
        let origin = Origin {
            tool: Some(tool.to_string()),
            ..Origin::default()
        };
        let mut block = crate::testutil::block(text, ContentFormat::Json);
        block.origin = &origin;
        AtlassianSlim.apply(&block, &ctx())
    }

    fn with_description(description: &str) -> String {
        serde_json::json!({"issues": {"nodes": [{
            "key": "DEV-1",
            "fields": {"summary": "Revoke tokens", "description": description},
        }]}})
        .to_string()
    }

    #[test]
    fn test_write_result_does_not_repeat_the_description() {
        let raw = with_description(&"ż".repeat(900));
        for tool in ["createJiraIssue", "editJiraIssue", "transitionJiraIssue"] {
            let tool = format!("mcp__claude_ai_Atlassian_MCP__{tool}");
            assert_eq!(
                run_tool(&tool, &raw),
                Outcome::Continue(
                    r#"{"issues":{"nodes":[{"key":"DEV-1","fields":{"summary":"Revoke tokens","descriptionLength":900}}]}}"#
                        .to_string()
                ),
                "{tool}"
            );
        }
    }

    #[test]
    fn test_read_result_keeps_the_description() {
        let raw = with_description(&"x".repeat(900));
        for tool in ["getJiraIssue", "searchJiraIssuesUsingJql"] {
            let tool = format!("mcp__claude_ai_Atlassian_MCP__{tool}");
            assert_eq!(run_tool(&tool, &raw), Outcome::Skip, "{tool}");
        }
    }

    #[test]
    fn test_write_result_keeps_a_short_or_missing_description() {
        let tool = "mcp__claude_ai_Atlassian_MCP__editJiraIssue";
        assert_eq!(run_tool(tool, &with_description("Short.")), Outcome::Skip);
        let null = r#"{"issues":{"nodes":[{"fields":{"description":null}}]}}"#;
        assert_eq!(run_tool(tool, null), Outcome::Skip);
    }

    #[test]
    fn test_drops_the_repeated_search_inputs_and_status_colour() {
        let raw = r#"{"issues":{"nodes":[{"key":"DEV-1","fields":{"status":{"name":"Backlog","statusCategory":{"key":"new","colorName":"blue-gray"}}}}]},"searchRefreshInputs":{"jql":"project = DEV","maxResults":20}}"#;
        assert_eq!(
            run(raw),
            Outcome::Continue(
                r#"{"issues":{"nodes":[{"key":"DEV-1","fields":{"status":{"name":"Backlog","statusCategory":{"key":"new"}}}}]}}"#
                    .to_string()
            )
        );
    }

    #[test]
    fn test_idempotent() {
        let Outcome::Continue(once) = run(CREATED) else {
            panic!("must continue");
        };
        assert_eq!(run(&once), Outcome::Skip);
    }
}
