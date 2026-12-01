//! `[hooks] only_commands` — an allowlist for the hook's auto-rewrite.
//!
//! Fork-only file — not present upstream. `exclude_commands` names what the
//! hook must leave alone; this names the only filters it may rewrite to, so a
//! filter upstream adds later stays off until it is listed.
//!
//! Why it exists (measured 2026-11-22..12-01 on 21.5k tracked runs): outside
//! Maven, 71% of the savings the tracking db reported came from segments the
//! agent had piped into `head`/`tail` and would have read the same few lines
//! of anyway; a rewritten call refused in auto mode cost a whole extra request
//! 76 times; and the `rtk ls` / `rtk grep` caps handed a cut stream to 88
//! pipelines that needed every line (`ls dir | tail -6`).
//!
//! The list rides the `&[String]` exclude list every rewrite entry point
//! already takes, as one reserved entry ([`entry`]), and comes out of
//! `compile_exclude_patterns` as [`ExcludePattern::Only`]. That keeps the
//! rewrite a pure function of its arguments, the way `exclude_commands` is,
//! and leaves upstream's signatures alone.
//!
//! An entry names an rtk filter: `"mvn"` allows every command the hook would
//! rewrite to `rtk mvn …`, however it was spelled (`./mvnw`, `mvnw.cmd`,
//! `timeout 20m mvn`). The spellings the rule itself rewrites from are
//! accepted too, so `"./mvnw"` means the same thing.
//!
//! Not covered: a command the agent already wrote as `rtk …`, and pipeline
//! rules (`ShellHookDecision::Swap`), which are their own opt-in.

use super::registry::ExcludePattern;
use super::rules::RtkRule;

/// Prefix of the reserved exclude-list entry carrying the allowlist. Not a
/// command anyone excludes, so it cannot collide with a real pattern.
const ENTRY_PREFIX: &str = "rtk:only=";
const SEPARATOR: char = ',';

/// The exclude-list entry for `only_commands`, or `None` when the list names
/// nothing — an empty allowlist means "no allowlist", not "rewrite nothing".
pub(crate) fn entry(only_commands: &[String]) -> Option<String> {
    let names: Vec<&str> = only_commands
        .iter()
        .map(|name| filter_name(name))
        .filter(|name| !name.is_empty())
        .collect();
    (!names.is_empty()).then(|| format!("{ENTRY_PREFIX}{}", names.join(&SEPARATOR.to_string())))
}

/// The pattern for an exclude-list entry written by [`entry`]; `None` for an
/// ordinary `exclude_commands` pattern.
pub(crate) fn parse_entry(pattern: &str) -> Option<ExcludePattern> {
    let names = pattern.strip_prefix(ENTRY_PREFIX)?;
    Some(ExcludePattern::Only(
        names.split(SEPARATOR).map(str::to_string).collect(),
    ))
}

/// Whether the allowlist lets the hook rewrite a command to `rule`'s filter.
pub(crate) fn allows_rule(excluded: &[ExcludePattern], rule: &RtkRule) -> bool {
    let filter = filter_name(rule.rtk_cmd);
    allows(excluded, |allowed| {
        allowed == filter
            || filter.split_whitespace().next() == Some(allowed)
            || rule.rewrite_prefixes.contains(&allowed)
    })
}

/// Whether the allowlist lets the hook rewrite to a filter known by any of
/// `names` — the filter itself and the tool it stands in for.
pub(crate) fn allows_any(excluded: &[ExcludePattern], names: &[&str]) -> bool {
    allows(excluded, |allowed| names.contains(&allowed))
}

fn allows(excluded: &[ExcludePattern], is_named: impl Fn(&str) -> bool) -> bool {
    excluded.iter().all(|pattern| match pattern {
        ExcludePattern::Only(allowed) => allowed.iter().any(|name| is_named(name)),
        _ => true,
    })
}

/// `"rtk mvn"` and `"mvn"` name the same filter.
fn filter_name(name: &str) -> &str {
    let name = name.trim();
    name.strip_prefix("rtk ").unwrap_or(name).trim()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover::registry::rewrite_command;

    fn only(names: &[&str]) -> Vec<String> {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        entry(&names).into_iter().collect()
    }

    fn rewrite(cmd: &str, excluded: &[String]) -> Option<String> {
        rewrite_command(cmd, excluded, &[])
    }

    #[test]
    fn an_empty_list_is_no_allowlist() {
        assert_eq!(entry(&[]), None);
        assert_eq!(entry(&["  ".to_string(), String::new()]), None);
        assert_eq!(rewrite("ls -la", &only(&[])), Some("rtk ls -la".into()));
    }

    #[test]
    fn a_listed_filter_is_still_rewritten() {
        let maven = only(&["mvn"]);
        assert_eq!(rewrite("./mvnw test", &maven), Some("rtk mvn test".into()));
        assert_eq!(
            rewrite("mvn -q verify 2>&1", &maven),
            Some("rtk mvn -q verify 2>&1".into())
        );
        assert_eq!(
            rewrite("timeout 20m ./mvnw test -Dtest=FooTest", &maven),
            Some("timeout 20m rtk mvn test -Dtest=FooTest".into())
        );
    }

    #[test]
    fn everything_else_stays_as_written() {
        let maven = only(&["mvn"]);
        for cmd in [
            "ls -la",
            "grep -rn foo src",
            "cargo test",
            "git status",
            "mvnd test",
            "FOO=1 ls -la",
            "timeout 5 cargo build",
            "bash -c 'cargo test'",
        ] {
            assert_eq!(rewrite(cmd, &maven), None, "{cmd}");
        }
    }

    #[test]
    fn head_and_tail_are_rewritten_only_when_read_is_listed() {
        let maven = only(&["mvn"]);
        assert_eq!(rewrite("head -20 src/main.rs", &maven), None);
        assert_eq!(rewrite("tail -20 src/main.rs", &maven), None);
        assert_eq!(
            rewrite("head -20 src/main.rs", &only(&["read"])),
            Some("rtk read src/main.rs --head-lines 20".into())
        );
        assert_eq!(
            rewrite("tail -20 src/main.rs", &only(&["tail"])),
            Some("rtk read src/main.rs --tail-lines 20".into())
        );
    }

    #[test]
    fn a_toml_filter_is_rewritten_only_when_listed() {
        assert_eq!(rewrite("jj log", &only(&["mvn"])), None);
        assert_eq!(rewrite("jj log", &only(&["jj"])), Some("rtk jj log".into()));
    }

    #[test]
    fn a_compound_command_keeps_its_other_segments() {
        let maven = only(&["mvn"]);
        assert_eq!(
            rewrite("ls target && ./mvnw test", &maven),
            Some("ls target && rtk mvn test".into())
        );
        assert_eq!(rewrite("grep -rn foo src | head -5", &maven), None);
        assert_eq!(rewrite("cargo test 2>&1 | tail -20", &maven), None);
    }

    #[test]
    fn the_maven_truncation_drop_still_applies() {
        assert_eq!(
            rewrite("./mvnw test 2>&1 | tail -15", &only(&["mvn"])),
            Some("rtk mvn test 2>&1".into())
        );
    }

    #[test]
    fn an_entry_may_use_the_tools_own_spelling() {
        for name in ["./mvnw", "mvnw", "rtk mvn", " mvn "] {
            assert_eq!(
                rewrite("./mvnw test", &only(&[name])),
                Some("rtk mvn test".into()),
                "{name}"
            );
        }
        // A multi-word filter is allowed by its first word.
        assert_eq!(
            rewrite("golangci-lint run ./...", &only(&["golangci-lint"])),
            rewrite("golangci-lint run ./...", &[]),
        );
    }

    #[test]
    fn exclude_commands_still_applies_to_a_listed_filter() {
        let mut excluded = only(&["mvn", "cargo"]);
        excluded.push("cargo".to_string());
        assert_eq!(rewrite("cargo test", &excluded), None);
        assert_eq!(
            rewrite("./mvnw test", &excluded),
            Some("rtk mvn test".into())
        );
    }

    #[test]
    fn a_command_already_written_as_rtk_is_left_alone() {
        assert_eq!(
            rewrite("rtk ls -la", &only(&["mvn"])),
            rewrite("rtk ls -la", &[]),
        );
    }
}
