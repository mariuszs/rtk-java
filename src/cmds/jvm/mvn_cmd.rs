//! Filters Maven (`mvn`) command output — test results, build errors.
//!
//! State machine parser for `mvn test` output with states:
//! Preamble -> Testing -> Summary -> Done.
//! Strips thousands of noise lines to compact failure reports (99%+ savings).

use crate::cmds::jvm::surefire_reports::{
    self, FailureKind, ReportScope, SurefireResult, TestFailure, TestSummary,
};
use crate::cmds::jvm::{jvm_warnings, stack_trace};
use crate::core::arg_tokenizer::{
    Dialect, Flag, Grammar, Token, TokenKind, ValueSpec, before_dashdash, tokenize_grammar,
};
use crate::core::runner;
use crate::core::shell::display_args;
use crate::core::tracking;
use crate::core::utils::{exit_code_from_status, resolved_command, strip_ansi, truncate};
use anyhow::{Context, Result};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

mod test_run;
use test_run::*;

const INFO_TAG: &str = "[INFO]";
const ERROR_TAG: &str = "[ERROR]";
const WARNING_TAG: &str = "[WARNING]";
const DEBUG_TAG: &str = "[DEBUG]";

static TOTAL_TIME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Total time:\s+(.+)").unwrap());

/// Code generator config params: `dialect                : POSTGRES_15`
/// Also matches parens/hyphens in keys: `interfaces (immutable) : false`
static CODEGEN_CONFIG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\w][\w\s()\-]*\s{2,}:(\s|$)").unwrap());
/// Frontend bundle size lines: `257.55 kB  build/static/js/main.js`
static BUNDLE_SIZE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d[\d.]*\s+[kKMG]?B\s").unwrap());
/// Reactor Build Order line, two accepted formats:
/// - `<module name>   [pom|jar|war|ear]` (classic, verbose mode)
/// - `<module name>   <version>` (mvn 3.9.x default, where `<version>`
///   starts with a digit)
///
/// Expects input already passed through `strip_maven_prefix`.
static REACTOR_BUILD_ORDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\S.*\s+(?:\[(?:pom|jar|war|ear)\]|\d\S*)\s*$").unwrap());
/// Reactor Summary per-module line:
/// `<module> ...... SUCCESS [  0.234 s]` (also FAILURE, SKIPPED).
/// Expects input already passed through `strip_maven_prefix`. Capture
/// groups: 1=name, 2=status. The trailing `[time]` segment is required
/// to match but not captured — we don't use per-module timing.
static REACTOR_SUMMARY_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\S.*?)\s*\.{2,}\s*(SUCCESS|FAILURE|SKIPPED)\s*\[[^\]]*\]\s*$").unwrap()
});
/// Javac error location: `[ERROR] /path/File.java:[line,col] message`
/// Capture groups: 1=path, 2=line, 3=col. Used for error dedup.
///
/// `forceLegacyJavacApi` reports an error on a Lombok-generated member with
/// no column — `File.java:[18] error: …` — and only that `error:` form is
/// matched without one: checkstyle prints `File.java:[12] (sizes) Rule: …`,
/// and two rules on one line must not dedup as one location.
static COMPILE_ERROR_LOCATION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[ERROR\]\s+(\S+?):\[(\d+)(?:,(\d+)\]|\] error:)").unwrap());
/// Javac context line attached to a previous error, as reprinted with the
/// `[ERROR]` tag in Maven's post-footer epilogue:
/// `[ERROR]   symbol:   ...`, `[ERROR]   location: ...`, required/found/reason,
/// and the overload-resolution block `[ERROR]     method X.y(..) is not
/// applicable` / `[ERROR]       (actual and formal argument lists differ …)`.
///
/// Matched on javac's **indentation**, not on a keyword list: javac indents
/// every continuation by at least two spaces, while Maven's own epilogue lines
/// (`[ERROR] /path/File.java:[l,c] …`, `[ERROR] Failed to execute goal …`,
/// `[ERROR] -> [Help 1]`) all use the single tag separator. A closed keyword
/// list silently missed every diagnostic shape it had not enumerated — on an
/// overload-resolution failure that is most of the error body, reprinted whole.
static COMPILE_ERROR_CONTEXT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[ERROR\] {2,}\S").unwrap());
/// Checkstyle violation lines:
/// `[ERROR] <path>:[<line>[,<col>]] (<category>) <Rule>: <msg>`
/// (also matches `[WARN]` severity for plugins configured with warn level).
static CHECKSTYLE_VIOLATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[(?:ERROR|WARN)\] (.+?):\[(\d+)(?:,(\d+))?\] \(\w+\) (\w+): (.+)$").unwrap()
});
/// Checkstyle's other console format, emitted when the plugin runs without
/// `<consoleOutput>`'s bracketed layout:
/// `[ERROR] <path>:<line>[:<col>]: <msg> [<Rule>]`
/// Already prefix-preserving, so these lines are kept verbatim — only counted
/// for the cap below.
static CHECKSTYLE_PLAIN_VIOLATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[(?:ERROR|WARN)\] (?:.+?):\d+(?::\d+)?: .+ \[(\w+)\]$").unwrap()
});
/// Violation lines rendered before eliding the rest. A checkstyle run against
/// generated sources reports hundreds of identical `LineLength` hits; without
/// a cap the list alone overruns the host's output limit and the verdict
/// (violation count, BUILD FAILURE, `Failed to execute goal` cause) — which
/// Maven prints *after* the list — never reaches the agent.
const MAX_CHECKSTYLE_VIOLATIONS: usize = 25;
/// mvnd / maven 3.9+ extension-loader noise:
/// `[INFO] Loaded 22539 auto-discovered prefixes for remote repository central (...)`
static PREFIX_LOAD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Loaded\s+\d+\s+auto-discovered prefixes").unwrap());
/// maven-enforcer per-rule `passed` notification — one line per rule on
/// every successful build. Format: `Rule <n>: <fqcn> passed`. Expects
/// input already passed through `strip_maven_prefix`.
static ENFORCER_RULE_PASSED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Rule \d+: \S+ passed").unwrap());
/// maven-enforcer rule that failed under `fail=false`, so Maven tags it
/// `[WARNING]`: `Rule <n>: <fqcn> failed with message:`, the rule's message on
/// the lines after it. Expects input already passed through `strip_maven_prefix`.
static ENFORCER_RULE_FAILED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Rule \d+: \S+ failed with message:").unwrap());

/// Bare-text banner emitted by `mvn --version` / `mvn -V` before the build
/// starts. No `[INFO]/[ERROR]` prefix. Matched by prefix on the already
/// `trim_start`-ed line.
const MVN_ENV_BANNER_PREFIXES: &[&str] = &[
    "Apache Maven ",
    "Maven home:",
    "Java version:",
    "Default locale:",
    "OS name:",
    // `-X` extends the banner with these two (untagged, like the rest).
    "Command line:",
    "Terminal: ",
];

/// java.util.logging header emitted by GCP libraries near end of build:
///   `Apr 18, 2026 12:19:27 AM com.google.auth.oauth2.X warnY`
static JUL_LOG_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\w{3} \d{1,2}, \d{4} \d{1,2}:\d{2}:\d{2} [AP]M ").unwrap());

/// Bare-text WARNING lines emitted by non-JVM libraries (artifactregistry-
/// maven-wagon, google-auth-library, etc.) without any `[INFO]/[ERROR]`
/// Maven tag. Always non-actionable compared to real compile errors.
const BARE_PLUGIN_WARNING_PREFIXES: &[&str] = &["WARNING: Your application has authenticated"];

/// Returns true for mvn startup / JVM / os-detection noise that is not
/// command-specific (applies to compile, checkstyle, and most goals).
/// Expects a raw (non-trimmed) line or a trimmed line — both work.
fn is_mvn_startup_noise(line: &str) -> bool {
    let t = line.trim_start();

    // `-X` diagnostic chatter — the tee log keeps the raw output.
    if t.starts_with(DEBUG_TAG) {
        return true;
    }

    // mvnd / maven 3.9+ extension-loader progress
    if PREFIX_LOAD_RE.is_match(t) {
        return true;
    }

    // JVM launch warnings: restricted methods, native access, dynamic
    // agents, Mockito self-attach, Maven 4 final-field mutation
    if jvm_warnings::is_jvm_launch_warning(t) {
        return true;
    }

    // `mvn -V` environment banner
    for p in MVN_ENV_BANNER_PREFIXES {
        if t.starts_with(p) {
            return true;
        }
    }

    // SLF4J static-binder complaints on startup (`SLF4J: Failed to load …`).
    if t.starts_with("SLF4J:") {
        return true;
    }

    // java.util.logging header line from GCP auth libraries
    if JUL_LOG_HEADER_RE.is_match(t) {
        return true;
    }

    // Bare-text plugin WARNING lines that carry no Maven tag
    for p in BARE_PLUGIN_WARNING_PREFIXES {
        if t.starts_with(p) {
            return true;
        }
    }

    // os-maven-plugin detection output: `[INFO] os.detected.name: linux` etc.
    t.starts_with("[INFO] os.detected")
}

/// Which Maven binary to invoke. `Mvn` auto-detects the `mvnw` wrapper and
/// falls back to system `mvn`; `Mvnd` always uses the Maven Daemon (`mvnd`),
/// which is incompatible with the wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MvnBinary {
    Mvn,
    Mvnd,
}

impl MvnBinary {
    fn as_str(self) -> &'static str {
        match self {
            MvnBinary::Mvn => "mvn",
            MvnBinary::Mvnd => "mvnd",
        }
    }
}

impl std::fmt::Display for MvnBinary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Goals that share the test-output state machine (surefire + failsafe + XML
/// enrichment). `Test`/`Verify` are the canonical test goals; the lifecycle
/// goals (`integration-test`, `package`, `install`, `deploy`) run through the
/// full test phase too, so they reuse the same filter while running their OWN
/// goal name (not "verify"). The filter is goal-agnostic — `goal` is only a
/// display label (`mvn <goal>: N passed`) — so new variants format correctly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestLikeGoal {
    Test,
    Verify,
    IntegrationTest,
    Package,
    Install,
    Deploy,
    /// Direct `failsafe:integration-test` plugin goal — runs failsafe without
    /// the surrounding lifecycle, must be invoked verbatim.
    FailsafeIntegrationTest,
    /// Direct `failsafe:verify` plugin goal.
    FailsafeVerify,
    /// Direct `surefire:test` plugin goal.
    SurefireTest,
}

impl TestLikeGoal {
    fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Verify => "verify",
            Self::IntegrationTest => "integration-test",
            Self::Package => "package",
            Self::Install => "install",
            Self::Deploy => "deploy",
            Self::FailsafeIntegrationTest => "failsafe:integration-test",
            Self::FailsafeVerify => "failsafe:verify",
            Self::SurefireTest => "surefire:test",
        }
    }

    /// Filesystem-safe slug for tee labels — plugin goals contain ':'.
    fn tee_slug(self) -> &'static str {
        match self {
            Self::FailsafeIntegrationTest => "failsafe_integration-test",
            Self::FailsafeVerify => "failsafe_verify",
            Self::SurefireTest => "surefire_test",
            _ => self.as_str(),
        }
    }
}

/// Build the `(tool_name, tee_label)` pair used for tracking a run of
/// `<binary> <goal>`. Tee labels use `_` separators (filesystem-safe); tool
/// names use a space (human-readable in `rtk gain`). Kept as a single helper
/// so the `{binary}`/`_` convention stays consistent across all mvn/mvnd runs.
fn mvn_labels(binary: MvnBinary, goal: &str, tee_slug: &str) -> (String, String) {
    (format!("{binary} {goal}"), format!("{binary}_{tee_slug}"))
}

/// Build the base command for the selected binary. For `Mvn`, auto-detects the
/// `mvnw` wrapper and falls back to system `mvn`. For `Mvnd`, always invokes
/// `mvnd` directly (the daemon does not use wrapper scripts).
fn mvn_command(binary: MvnBinary) -> std::process::Command {
    match binary {
        MvnBinary::Mvn => {
            if Path::new("mvnw").exists() {
                resolved_command("./mvnw")
            } else {
                resolved_command("mvn")
            }
        }
        MvnBinary::Mvnd => resolved_command("mvnd"),
    }
}

fn run_tests_like(
    binary: MvnBinary,
    goal: TestLikeGoal,
    args: &[String],
    verbose: u8,
) -> Result<i32> {
    let goal_str = goal.as_str();

    let mut cmd = mvn_command(binary);
    cmd.arg(goal_str);

    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        eprintln!("Running: {binary} {goal_str} {}", args.join(" "));
    }

    let ctx = RunContext::for_run(binary, true);

    let (tool_name, tee_label) = mvn_labels(binary, goal_str, goal.tee_slug());
    let tee_label_for_filter = tee_label.clone();
    runner::run_filtered(
        cmd,
        &tool_name,
        &display_args(args),
        move |raw: &str| finalize_enriched(render_test_run(raw, &ctx), &tee_label_for_filter),
        runner::RunOptions::with_tee(&tee_label),
    )
}

/// Shared implementation for compile-phase-like goals: runs `<binary> <goal> <args>`
/// through `filter_mvn_compile`. Used by `dispatch` to route `compile`,
/// `process-classes`, and `test-compile` through the same filter while
/// preserving the original goal name in the invocation and in the tracking
/// label.
fn run_compile_like(binary: MvnBinary, goal: &str, args: &[String], verbose: u8) -> Result<i32> {
    let tee_slug = COMPILE_LIKE_GOALS
        .iter()
        .find_map(|&(g, slug)| (g == goal).then_some(slug))
        .expect("goal must be in COMPILE_LIKE_GOALS — gated by route_goal");
    run_simple_goal(binary, goal, tee_slug, filter_mvn_compile, args, verbose)
}

pub fn run_checkstyle(binary: MvnBinary, args: &[String], verbose: u8) -> Result<i32> {
    run_simple_goal(
        binary,
        "checkstyle:check",
        "checkstyle",
        filter_mvn_checkstyle,
        args,
        verbose,
    )
}

pub fn run_clean(binary: MvnBinary, args: &[String], verbose: u8) -> Result<i32> {
    run_simple_goal(binary, "clean", "clean", filter_mvn_clean, args, verbose)
}

pub fn run_dep_tree(binary: MvnBinary, args: &[String], verbose: u8) -> Result<i32> {
    run_simple_goal(
        binary,
        "dependency:tree",
        "dep_tree",
        filter_mvn_dep_tree,
        args,
        verbose,
    )
}

pub fn run_dep_list(binary: MvnBinary, args: &[String], verbose: u8) -> Result<i32> {
    run_simple_goal(
        binary,
        "dependency:list",
        "dep_list",
        filter_mvn_dep_list,
        args,
        verbose,
    )
}

/// Shared runner for single-filter goals: spawns `<binary> <goal> <args>`,
/// pipes stdout through `filter`, tees raw output under `tee_slug`. Only used
/// by goals with no XML enrichment — `run_tests_like` handles test/verify.
fn run_simple_goal(
    binary: MvnBinary,
    goal: &str,
    tee_slug: &str,
    filter: fn(&str) -> String,
    args: &[String],
    verbose: u8,
) -> Result<i32> {
    let mut cmd = mvn_command(binary);
    cmd.arg(goal);
    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        eprintln!("Running: {binary} {goal} {}", args.join(" "));
    }

    let (tool_name, tee_label) = mvn_labels(binary, goal, tee_slug);
    runner::run_filtered(
        cmd,
        &tool_name,
        &display_args(args),
        filter,
        runner::RunOptions::with_tee(&tee_label),
    )
}

/// Goals whose output looks like `mvn compile` (same noise profile: plugin
/// codegen, npm lifecycle, Liquibase, Docker). Tuples are `(goal, tee_slug)`
/// — tool names are prefixed with the active binary at runtime to keep mvn
/// and mvnd metrics separate in `rtk gain`.
const COMPILE_LIKE_GOALS: &[(&str, &str)] = &[
    ("compile", "compile"),
    ("process-classes", "process_classes"),
    ("test-compile", "test_compile"),
];

/// Routing decision for a raw mvn goal token. Pure function, easy to unit-test.
#[derive(Debug, PartialEq, Eq)]
enum GoalRouting {
    /// Test-output goals (test/verify + lifecycle goals that run the test
    /// phase), filtered by the shared surefire/failsafe state machine.
    TestsLike(TestLikeGoal),
    Clean,
    Compile,
    Checkstyle,
    DepTree,
    DepList,
    /// Short, non-interactive informational goals (`help:*`, `dependency:get`,
    /// `deploy:deploy-file`). Their real answer is a line or two, so the JVM's
    /// per-launch warning banner is most of what the agent sees. Filtered by
    /// `filter_mvn_utility` — noise removal only, everything else verbatim.
    Utility,
    /// Stream unchanged via `status()`; tracked for metrics only.
    Passthrough,
}

/// True for goals routed to `GoalRouting::Utility`. Deliberately narrow: only
/// goals that print a short answer and exit. Long-running or interactive ones
/// (`spring-boot:run`, `quarkus:dev`) must keep the raw streaming passthrough.
fn is_utility_goal(goal: &str) -> bool {
    goal.starts_with("help:")
        || matches!(
            goal,
            "dependency:get" | "deploy:deploy-file" | "install:install-file"
        )
}

/// Maven lifecycle phases (clean + default + site lifecycles). A bare token
/// matching one of these is a goal even without a `:`.
const MAVEN_PHASES: &[&str] = &[
    "pre-clean",
    "clean",
    "post-clean",
    "validate",
    "initialize",
    "generate-sources",
    "process-sources",
    "generate-resources",
    "process-resources",
    "compile",
    "process-classes",
    "generate-test-sources",
    "process-test-sources",
    "generate-test-resources",
    "process-test-resources",
    "test-compile",
    "process-test-classes",
    "test",
    "prepare-package",
    "package",
    "pre-integration-test",
    "integration-test",
    "post-integration-test",
    "verify",
    "install",
    "deploy",
    "pre-site",
    "site",
    "post-site",
    "site-deploy",
];

/// Maven's grammar. Its CLI is Apache commons-cli, whose short options are whole
/// multi-character words (`-pl`, `-gs`, `-amd`) that never cluster, so each option is one
/// atomic flag under both its names. The value-taking ones are those `mvn --help` (3.9.16)
/// declares `<arg>`: their value may be the FOLLOWING argument, so that argument is never
/// read as a goal (`-pl core`, `-rf :module`, `-T 1C`).
const MVN_GRAMMAR: Grammar = Grammar::new(
    Dialect::CommonsCli,
    &[&[
        Flag::atomic(&["P", "activate-profiles"]).takes(ValueSpec::value()),
        Flag::atomic(&["b", "builder"]).takes(ValueSpec::value()),
        Flag::atomic(&["color"]).takes(ValueSpec::value()),
        Flag::atomic(&["D", "define"]).takes(ValueSpec::value()),
        Flag::atomic(&["emp", "encrypt-master-password"]).takes(ValueSpec::value()),
        Flag::atomic(&["ep", "encrypt-password"]).takes(ValueSpec::value()),
        Flag::atomic(&["f", "file"]).takes(ValueSpec::value()),
        Flag::atomic(&["gs", "global-settings"]).takes(ValueSpec::value()),
        Flag::atomic(&["gt", "global-toolchains"]).takes(ValueSpec::value()),
        Flag::atomic(&["l", "log-file"]).takes(ValueSpec::value()),
        Flag::atomic(&["pl", "projects"]).takes(ValueSpec::value()),
        Flag::atomic(&["rf", "resume-from"]).takes(ValueSpec::value()),
        Flag::atomic(&["s", "settings"]).takes(ValueSpec::value()),
        Flag::atomic(&["T", "threads"]).takes(ValueSpec::value()),
        Flag::atomic(&["t", "toolchains"]).takes(ValueSpec::value()),
    ]],
);

fn mvn_tokens(args: &[String]) -> Vec<Token<'_>> {
    tokenize_grammar(args, &MVN_GRAMMAR)
}

/// Extract the goal/phase tokens (in order) from a raw mvn arg vector.
/// A token is a goal iff it (1) is a free positional — not a flag, not the
/// value of a value-taking option — and (2) is a known lifecycle phase or has
/// the `plugin:goal` form (contains ':').
fn parse_goals(args: &[String]) -> Vec<String> {
    mvn_tokens(args)
        .iter()
        .filter(|t| t.is_free_positional())
        .map(|t| t.text)
        .filter(|g| MAVEN_PHASES.contains(g) || g.contains(':'))
        .map(String::from)
        .collect()
}

/// Phases that actually execute surefire/failsafe (everything from `test`
/// onward in the default lifecycle).
const TEST_RUNNING_PHASES: &[&str] = &[
    "test",
    "prepare-package",
    "package",
    "pre-integration-test",
    "integration-test",
    "post-integration-test",
    "verify",
    "install",
    "deploy",
];

/// True if any goal in the chain runs tests — gates XML enrichment in
/// `run_multi_goal`. Avoids a spurious "no XML reports" note when the chain
/// only compiles / runs checkstyle.
fn chain_runs_tests(goals: &[String]) -> bool {
    goals.iter().any(|g| {
        TEST_RUNNING_PHASES.contains(&g.as_str())
            || g.starts_with("surefire:")
            || g.starts_with("failsafe:")
    })
}

/// `[INFO] --- <plugin>:<version>:<goal> (<exec>) @ <module> ---`
static PLUGIN_MARKER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[INFO\]\s+-{3,}\s+(\S+?):\S+:(\S+)\s+\(").unwrap());
/// Start of the trailing reactor/build footer.
static BUILD_FOOTER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(BUILD SUCCESS|BUILD FAILURE|Reactor Summary)").unwrap());
/// JUL-format plugin log lines (`INFO: Reading resource: …` from
/// liquibase et al.) — java.util.logging levels with a bare `LEVEL: `
/// prefix, no Maven bracket. Under `mvn -q` the `[INFO] --- plugin ---`
/// markers are suppressed, so the noisy-segment state never engages and
/// these must be dropped line-wise. `SEVERE:` (error level) is NOT
/// matched and stays.
static JUL_LOG_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:FINEST|FINER|FINE|CONFIG|INFO|WARNING):\s").unwrap());
/// A diagnostic a plugin prints itself, with no Maven bracket:
/// typescript-generator's `Warning: Multiple classes are mapped to 'Type'
/// name. Conflicting classes: [...]`. Kept only inside the segment that failed
/// the build — see [`failing_segment`].
static PLUGIN_DIAGNOSTIC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:warn(?:ing)?|error|severe|fatal)\s*:\s").unwrap());
/// Logback/SLF4J console lines from the application under test
/// (`2026-07-29 10:19:14.380  WARN [ , ] --- [main] c.d.Foo : msg`, the
/// Spring Boot default pattern with and without the tracing MDC field).
/// Same disease as `JUL_LOG_LINE_RE`: no Maven bracket, so under `mvn -q`
/// — where the `[INFO] --- plugin ---` markers that drive the noisy-segment
/// state are suppressed — a Spring Boot test run streams thousands of them
/// straight through. `ERROR`/`FATAL` are NOT matched and stay; the level
/// field is anchored so a correlation id like `[ERROR:08de5333-…]` in the
/// message body cannot promote a WARN line.
static LOGBACK_LOG_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}[.,]\d{1,9}\s+(?:TRACE|DEBUG|INFO|WARN)\b")
        .unwrap()
});
/// Spans of codegen plugin chatter that name things rather than report them:
/// quoted spans (typescript-generator's `Parsing 'com.example.RestError'`,
/// Liquibase's `Marking ChangeSet: "…"`), path and changeset-id tokens
/// (`db/changelog/…-failed-plugins.yaml::id::author`), and Liquibase's singular
/// `precondition failure`/`failed`, which is how it words an `onFail='MARK_RAN'`
/// skip. A precondition that halts the update says `Migration failed …
/// Preconditions Failed` and still matches.
static NAMING_SPAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"'[^']*'|"[^"]*"|\S*(?:/|::)\S*|(?i:\bprecondition fail(?:ure|ed)\b)"#).unwrap()
});
/// Failure keywords on word boundaries — `RestError` must not match.
static SEGMENT_ERRORISH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(err|errors?|fail|failed|failures?)\b").unwrap());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentKind {
    Preamble, // before the first plugin marker
    Clean,
    Compile,  // compile / testCompile
    Surefire, // unit tests
    Failsafe, // integration tests
    Checkstyle,
    Other, // jar, resources, install, ...
}

struct Segment {
    kind: SegmentKind,
    /// The `[INFO] --- plugin:version:goal (exec) @ module ---` line that
    /// opened the segment (empty for the preamble). The test filter needs
    /// the surefire/failsafe ones to attribute each `Results:` block.
    marker: String,
    body: String,
}

/// Classify a plugin marker into a SegmentKind by its plugin token. Handles
/// both the full artifact id (`maven-surefire-plugin`) and the short
/// goal-prefix form (`surefire`) that Maven prints depending on version/config.
fn classify_marker(plugin: &str) -> SegmentKind {
    if plugin.contains("clean") {
        SegmentKind::Clean
    } else if plugin.contains("compiler") {
        SegmentKind::Compile
    } else if plugin.contains("surefire") {
        SegmentKind::Surefire
    } else if plugin.contains("failsafe") {
        SegmentKind::Failsafe
    } else if plugin.contains("checkstyle") {
        SegmentKind::Checkstyle
    } else {
        SegmentKind::Other
    }
}

/// Split raw mvn output into segments at plugin-execution markers. The
/// trailing BUILD/Reactor footer is NOT a segment — it is handled separately
/// by `extract_build_block` (later task). Everything before the first marker
/// is `Preamble`.
fn split_segments(raw: &str) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    let mut current_kind = SegmentKind::Preamble;
    let mut current_marker = String::new();
    let mut current_body = String::new();
    let mut in_footer = false;

    for line in raw.lines() {
        let stripped = strip_ansi(line);
        if !in_footer && BUILD_FOOTER_RE.is_match(&stripped) {
            in_footer = true; // stop accumulating into segments
        }
        if let Some(caps) = PLUGIN_MARKER_RE.captures(&stripped) {
            // flush the previous segment
            if !current_body.is_empty() || current_kind != SegmentKind::Preamble {
                segments.push(Segment {
                    kind: current_kind,
                    marker: std::mem::take(&mut current_marker),
                    body: std::mem::take(&mut current_body),
                });
            } else {
                current_body.clear();
            }
            let plugin = caps.get(1).map_or("", |m| m.as_str());
            current_kind = classify_marker(plugin);
            current_marker = stripped.trim().to_string();
            in_footer = false;
            continue;
        }
        if !in_footer {
            current_body.push_str(line);
            current_body.push('\n');
        }
    }
    if !current_body.is_empty() {
        segments.push(Segment {
            kind: current_kind,
            marker: current_marker,
            body: current_body,
        });
    }
    segments
}

// ---------------------------------------------------------------------------
// Multi-goal composition layer (Task 4)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MultiParts {
    compile: String,
    tests: String, // surefire + failsafe combined, stdout render
    /// The parsed test segments, for run_multi_goal to enrich from XML.
    tests_run: Option<TestFilterResult>,
    checkstyle: String,
    build: String, // [INFO] BUILD SUCCESS/FAILURE (+ Reactor Summary on failure); no Total time
    stray_errors: Vec<String>, // [ERROR] lines from dropped/Other segments
    footer_errors: Vec<String>, // [ERROR] cause lines from the post-footer epilogue
    footer_stderr: Vec<String>, // a failed child process's stderr, after the epilogue
}

/// Stderr lines kept by `extract_footer_stderr`: the message and its context,
/// not the depth of the trace below it.
const MAX_FOOTER_STDERR_LINES: usize = 8;

/// logback's own status output (`08:02:56,689 |-WARN in ch.qos.logback.core…`),
/// which every forked test JVM prints to stderr when its config names an
/// appender it never attaches.
static LOGBACK_STATUS_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{2}:\d{2}:\d{2},\d{3} \|-\w+ in ch\.qos\.logback\.").unwrap());

/// Recover what a failed build's external process said on stderr.
///
/// `stream.rs` hands the filter `stdout ++ stderr`, so Maven's stderr lands
/// after the build footer, where `extract_footer_errors` keeps only `[ERROR]`
/// lines. When the failing mojo ran a child process (`exec:exec`), that
/// child's stderr is the real diagnosis and Maven's own words are not: a real
/// `verify` failed `bundle-install` with `Command execution failed.`, and
/// bundler's `NameError` — the reason — never reached the agent. Everything
/// else on that stream is JVM, JUL and logback noise, dropped by the rules
/// the rest of the filter already uses. Only a trace's first frame is kept:
/// it locates the error, the rest is depth the tee log still has.
fn extract_footer_stderr(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut in_footer = false;
    let mut prev_frame = false;
    for line in raw.lines() {
        let stripped = strip_ansi(line);
        let t = stripped.trim();
        if !in_footer {
            in_footer = BUILD_FOOTER_RE.is_match(t);
            continue;
        }
        if t.is_empty()
            || t.starts_with('[')
            || is_mvn_startup_noise(t)
            || JUL_LOG_LINE_RE.is_match(t)
            || LOGBACK_LOG_LINE_RE.is_match(t)
            || LOGBACK_STATUS_LINE_RE.is_match(t)
        {
            continue;
        }
        let frame = t.starts_with("at ") || t.starts_with("from ");
        if frame && prev_frame {
            continue;
        }
        prev_frame = frame;
        // Trailing whitespace only: a caret line under a quoted source line
        // points at a column.
        out.push(stripped.trim_end().to_string());
        if out.len() == MAX_FOOTER_STDERR_LINES {
            break;
        }
    }
    out
}

/// Maximum post-footer cause lines kept; `-fae` reactors can abort in every
/// module and the first few already identify the failure.
const MAX_FOOTER_ERRORS: usize = 10;

/// Recover the failure cause Maven prints *after* the build footer.
///
/// `split_segments` deliberately stops accumulating at the footer, so the
/// trailing `[ERROR]` epilogue reaches no segment filter at all. When the
/// failure has no per-file javac diagnostic — a plugin abort, `Fatal error
/// compiling`, an enforcer rule, dependency resolution — that epilogue is the
/// *only* carrier of the diagnosis, and the multi-goal render collapsed to a
/// bare `[INFO] BUILD FAILURE`. Observed 2026-08-05 on `./mvnw -B clean
/// test-compile`: the agent could learn nothing without grepping the tee log.
///
/// `is_maven_boilerplate` already knows which epilogue lines are noise
/// (`Re-run Maven`, `-> [Help 1]`, the cwiki link) and which must survive
/// (`Failed to execute goal …`, except the redundant `There are test failures`
/// variant whose detail is rendered separately).
fn extract_footer_errors(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut in_footer = false;
    for line in raw.lines() {
        let stripped = strip_ansi(line);
        let st = stripped.trim();
        if !in_footer {
            in_footer = BUILD_FOOTER_RE.is_match(st);
            continue;
        }
        if !st.starts_with(ERROR_TAG) || is_maven_boilerplate(st) {
            continue;
        }
        let owned = st.to_string();
        if !out.contains(&owned) {
            out.push(owned);
        }
    }
    out
}

/// Apply `MAX_FOOTER_ERRORS` to the epilogue lines that actually render.
///
/// Deliberately *not* folded back into `extract_footer_errors`: capping before
/// `footer_error_already_rendered` runs lets suppressed noise — a javac
/// continuation block is a dozen lines on its own — consume the budget and
/// push genuine causes out behind the truncation marker.
fn cap_footer_errors(mut errs: Vec<String>) -> Vec<String> {
    if errs.len() > MAX_FOOTER_ERRORS {
        let extra = errs.len() - MAX_FOOTER_ERRORS;
        errs.truncate(MAX_FOOTER_ERRORS);
        errs.push(format!("[ERROR] ... +{extra} more failed goals"));
    }
    errs
}

/// Pull the trailing build footer: always keep the native `[INFO] BUILD
/// SUCCESS`/`[INFO] BUILD FAILURE` line; on failure also keep the Reactor
/// Summary block (which module failed), with prefixes intact. Total time is
/// intentionally dropped.
fn extract_build_block(raw: &str) -> String {
    let failed = raw.contains("BUILD FAILURE");
    let mut out: Vec<String> = Vec::new();
    let mut in_reactor = false;
    for line in raw.lines() {
        let s = strip_ansi(line);
        let st = s.trim();
        if failed && st.contains("Reactor Summary") {
            in_reactor = true;
        }
        if in_reactor {
            if st.contains("BUILD FAILURE") || st.contains("BUILD SUCCESS") {
                in_reactor = false;
            } else if !is_maven_boilerplate(st) && !st.is_empty() {
                out.push(st.to_string()); // keep prefix verbatim
            }
        }
        if st.contains("BUILD SUCCESS") || st.contains("BUILD FAILURE") {
            out.push(if failed {
                "[INFO] BUILD FAILURE".to_string()
            } else {
                "[INFO] BUILD SUCCESS".to_string()
            });
        }
        // Total time intentionally dropped.
    }
    out.join("\n")
}

/// Run each segment group through its existing sub-filter and collect the
/// signal pieces. Pure: no filesystem access (enrichment happens in
/// run_multi_goal, a later task).
fn filter_segments(raw: &str, app_packages: &[String]) -> MultiParts {
    let segments = split_segments(raw);
    let mut parts = MultiParts::default();
    let failed = raw.contains("BUILD FAILURE");

    let mut compile_buf = String::new();
    let mut test_buf = String::new();
    let mut checkstyle_buf = String::new();

    // The build stops at the mojo that threw, so the last segment is the one
    // that failed it (see [`failing_segment`]).
    let last = segments.len().saturating_sub(1);
    for (i, seg) in segments.iter().enumerate() {
        match seg.kind {
            SegmentKind::Compile => compile_buf.push_str(&seg.body),
            // The marker goes in with the body: it is how the test filter
            // tells a surefire `Results:` block from a failsafe one.
            SegmentKind::Surefire => {
                test_buf.push_str(&seg.marker);
                test_buf.push('\n');
                test_buf.push_str(&seg.body);
            }
            SegmentKind::Failsafe => {
                test_buf.push_str(&seg.marker);
                test_buf.push('\n');
                test_buf.push_str(&seg.body);
            }
            SegmentKind::Checkstyle => checkstyle_buf.push_str(&seg.body),
            SegmentKind::Clean | SegmentKind::Preamble => {} // dropped as noise
            SegmentKind::Other => {
                // A failed `fail=false` enforcer rule is a `[WARNING]` plus its
                // message lines; on a failed build it is kept as a cause, the
                // way `filter_mvn_compile` keeps it.
                let mut in_enforcer_warning = false;
                for l in seg.body.lines() {
                    let l = strip_ansi(l);
                    let t = l.trim();
                    if in_enforcer_warning && !t.is_empty() && !t.starts_with('[') {
                        parts.stray_errors.push(t.to_string());
                        continue;
                    }
                    in_enforcer_warning = failed
                        && t.starts_with(WARNING_TAG)
                        && ENFORCER_RULE_FAILED_RE.is_match(strip_maven_prefix(t));
                    let failing_plugin_says = failed
                        && i == last
                        && PLUGIN_DIAGNOSTIC_RE.is_match(t)
                        && !is_mvn_startup_noise(t);
                    if in_enforcer_warning || failing_plugin_says || t.starts_with(ERROR_TAG) {
                        parts.stray_errors.push(t.to_string());
                    }
                }
            }
        }
    }

    if !compile_buf.trim().is_empty() {
        parts.compile = filter_mvn_compile(&compile_buf);
    }
    if !test_buf.trim().is_empty() {
        let tests_run = parse_test_run(&test_buf, app_packages);
        parts.tests = tests_run.text();
        parts.tests_run = Some(tests_run);
    }
    if !checkstyle_buf.trim().is_empty() {
        parts.checkstyle = filter_mvn_checkstyle(&checkstyle_buf);
    }
    parts.build = extract_build_block(raw);
    let rendered = normalize_rendered(&format!(
        "{}\n{}\n{}",
        parts.compile, parts.tests, parts.checkstyle
    ));
    let kept: Vec<String> = extract_footer_errors(raw)
        .into_iter()
        .filter(|e| !parts.stray_errors.contains(e) && !footer_error_already_rendered(e, &rendered))
        .collect();
    parts.footer_errors = cap_footer_errors(kept);
    if raw.contains("BUILD FAILURE") {
        parts.footer_stderr = extract_footer_stderr(raw);
    }
    parts
}

/// Canonical form for comparing an epilogue line against the composed body.
///
/// Maven prints the same javac diagnostic twice and *reformats it in between*:
/// bare and re-indented under `COMPILATION ERROR :`, then `[ERROR]`-tagged with
/// javac's original indent in the post-footer epilogue. A raw `contains` sees
/// two different strings, so the epilogue copy survived — on an
/// overload-resolution failure that is most of the error body, billed twice.
/// Dropping the tag and collapsing whitespace makes the two comparable.
fn normalize_epilogue_line(line: &str) -> String {
    let t = line.trim();
    let t = t.strip_prefix(ERROR_TAG).unwrap_or(t);
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Per-line normalization of the composed body, newlines preserved so a
/// single-line needle can never match across a line boundary.
fn normalize_rendered(rendered: &str) -> String {
    rendered
        .lines()
        .map(normalize_epilogue_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The epilogue largely reprints what Maven already said inline. Drop the
/// lines whose detail is elsewhere in the composed report, so recovering the
/// epilogue costs only the causes that were genuinely missing.
///
/// `rendered` must already be `normalize_rendered`'d — normalizing it once per
/// report rather than once per candidate line.
/// Whether a normalized javac error was folded into an earlier occurrence by
/// `group_repeated_compile_errors`: the same file and message rendered at
/// another position, with this position on its `... +N more at` line.
fn rendered_as_repeat(err: &str, rendered: &str) -> bool {
    static NORMALIZED_LOCATION_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\S+?):(\[\d+(?:,\d+)?\]) (.*)$").unwrap());
    let Some(c) = NORMALIZED_LOCATION_RE.captures(err) else {
        return false;
    };
    let (path, position, message) = (&c[1], &c[2], &c[3]);
    let mut in_group = false;
    for line in rendered.lines() {
        if let Some(l) = NORMALIZED_LOCATION_RE.captures(line) {
            in_group = &l[1] == path && &l[3] == message;
        } else if in_group
            && line.starts_with("... +")
            && line.split_whitespace().any(|t| t == position)
        {
            return true;
        }
    }
    false
}

fn footer_error_already_rendered(err: &str, rendered: &str) -> bool {
    // javac diagnostics come back verbatim; the inline copy is already deduped
    // by (path, line, col), so match on that key rather than the whole line.
    if let Some(m) = COMPILE_ERROR_LOCATION_RE.find(err) {
        return rendered.contains(&normalize_epilogue_line(m.as_str()))
            || rendered_as_repeat(&normalize_epilogue_line(err), rendered);
    }
    // `… on project X: Compilation failure` is the compile-goal twin of
    // `… : There are test failures.` — a pointer to detail rendered
    // separately. Worth keeping only if nothing else survived.
    if err.contains("Failed to execute goal") && err.contains("Compilation failure") {
        return !rendered.trim().is_empty();
    }
    let needle = normalize_epilogue_line(err);
    // A bare `[ERROR]` separator carries nothing; `contains("")` would be true
    // anyway, but say so explicitly rather than leaning on that.
    needle.is_empty() || rendered.contains(&needle)
}

/// Assemble the final multi-goal report from already-filtered (and possibly
/// enriched) parts, in canonical order.
fn compose_multi(parts: &MultiParts) -> String {
    let mut out = String::new();
    for piece in [&parts.compile, &parts.tests, &parts.checkstyle] {
        if piece.trim().is_empty() {
            continue;
        }
        let cleaned: String = piece
            .lines()
            .filter(|l| {
                let t = l.trim();
                let t = t.strip_prefix("[INFO]").map(str::trim).unwrap_or(t);
                t != "BUILD SUCCESS" && t != "BUILD FAILURE"
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !cleaned.trim().is_empty() {
            out.push_str(cleaned.trim_end());
            out.push('\n');
        }
    }
    for e in &parts.stray_errors {
        out.push_str(e);
        out.push('\n');
    }
    if !parts.build.trim().is_empty() {
        out.push_str(parts.build.trim_end());
        out.push('\n');
    }
    // After the footer, as Maven prints them — stderr last, as the stream
    // concatenation delivers it.
    for e in parts.footer_errors.iter().chain(&parts.footer_stderr) {
        out.push_str(e);
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// Entry point for `rtk pipe --filter mvn`: compress Maven output arriving on
/// stdin. Splits by plugin boundary like a multi-goal run, which also covers
/// single-goal output (one segment).
///
/// No Surefire/Failsafe XML enrichment, unlike `rtk mvn`: enrichment only counts
/// reports written after the run started, and a piped filter never saw the run
/// start — it cannot tell this run's reports from the previous run's. Piping a
/// saved log (`cat build.log | rtk pipe`) would misattribute them outright.
///
/// So this is strictly the weaker path, and it stays opt-in: **never add a
/// rewrite rule that routes a `mvn` invocation here.** Without XML this loses
/// the `<system-out>` captured for failing tests (invisible on the console under
/// `redirectTestOutputToFile`), the per-suite footer, and the "no reports found"
/// diagnostic — and piped `-q` output has no plugin markers, so it degrades to
/// verbatim passthrough. Where the command can be rewritten at all, `rtk mvn`
/// can run it; this exists only for a pipe that already exists.
pub fn filter_mvn_piped(raw: &str) -> String {
    filter_mvn_multi(raw, &[])
}

/// A plugin marker that carries an `mvnd` lane tag (`[child-a] [INFO] --- …`).
static TAGGED_PLUGIN_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\[[^\]\s]+\][ \t]+\[INFO\][ \t]+-{3,}[ \t]+\S+?:\S+:\S+[ \t]+\(").unwrap()
});

/// True when the build was rendered by a parallel `mvnd` reactor: every
/// plugin marker carries a `[module]` lane tag, so none of the filters'
/// `^[INFO]` / `^[ERROR]` anchors can reach the build at all.
///
/// mvnd prefixes each line with the module that emitted it and interleaves
/// the modules line by line. The segmenter and the Surefire state machine
/// both key off unprefixed Maven anchors, so a tagged reactor classifies as
/// pure noise and the render collapses to the reactor summary — the failing
/// class, its assertion and the `Failed to execute goal` cause all vanish.
/// Until lane-aware routing exists here, such a build falls back to raw:
/// losing the compression is the fork's documented contract, losing the
/// diagnostics is not.
///
/// Any lane-tagged marker counts, even beside untagged ones: a mixed reactor
/// loses the tagged lanes' diagnostics just the same.
fn is_untaggable_daemon_reactor(raw: &str) -> bool {
    TAGGED_PLUGIN_MARKER_RE.is_match(raw)
}

/// Multi-goal output the segmenter must not touch. Without a build footer
/// there is no verdict to anchor the render on — a build killed mid-run
/// (timeout, OOM) still has plugin markers, and segmenting it printed a lone
/// segment line for a run that never finished.
fn multi_goal_needs_raw(raw: &str) -> bool {
    is_untaggable_daemon_reactor(raw) || !BUILD_FOOTER_RE.is_match(raw)
}

/// Pure multi-goal filter (no XML enrichment) — snapshot-tested directly.
/// [`run_multi_goal`] wraps the same steps and adds enrichment on the test portion.
/// `app_packages` reaches the test segments' frame filter the way it does on a
/// single-goal run; empty keeps the legacy framework whitelist alone.
fn filter_mvn_multi(raw: &str, app_packages: &[String]) -> String {
    if multi_goal_needs_raw(raw) {
        return raw.to_string();
    }
    let parts = filter_segments(raw, app_packages);
    compose_multi(&parts)
}

/// Remove `-q` / `--quiet` so RTK receives full output and does the
/// compression itself (multi-goal "smart quiet").
fn strip_quiet_flags(args: &[String]) -> Vec<String> {
    let tokens = mvn_tokens(args);
    let quiet: HashSet<usize> = before_dashdash(&tokens)
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::Short | TokenKind::Long))
        .filter(|t| matches!(t.text, "q" | "quiet"))
        .map(|t| t.source_index)
        .collect();
    without_indices(args, &quiet)
}

fn without_indices(args: &[String], drop: &HashSet<usize>) -> Vec<String> {
    args.iter()
        .enumerate()
        .filter(|(i, _)| !drop.contains(i))
        .map(|(_, a)| a.clone())
        .collect()
}

/// Run a multi-goal invocation: strip -q, run mvn, filter via filter_segments
/// and compose_multi, then enrich the test portion from surefire/failsafe XML
/// when the chain runs tests. Reuses `runner::run_filtered` so exit code and
/// tee behave like every other goal.
fn run_multi_goal(binary: MvnBinary, args: &[String], verbose: u8) -> Result<i32> {
    let goals = parse_goals(args);
    let run_args = strip_quiet_flags(args);

    let mut cmd = mvn_command(binary);
    for arg in &run_args {
        cmd.arg(arg);
    }
    if verbose > 0 {
        eprintln!("Running: {binary} {} (multi-goal)", run_args.join(" "));
    }

    let ctx = RunContext::for_run(binary, chain_runs_tests(&goals));

    let (tool_name, tee_label) = mvn_labels(binary, "multi", "multi");
    let tee_label_for_filter = tee_label.clone();
    runner::run_filtered(
        cmd,
        &tool_name,
        &display_args(&run_args),
        move |raw: &str| {
            if multi_goal_needs_raw(raw) {
                return raw.to_string();
            }
            let mut parts = filter_segments(raw, &ctx.app_packages);
            if let Some(tests) = enrich_tests_part(&mut parts, raw, &ctx) {
                parts.tests = finalize_enriched(tests, &tee_label_for_filter);
            }
            compose_multi(&parts)
        },
        runner::RunOptions::with_tee(&tee_label),
    )
}

fn route_goal(subcommand: &str) -> GoalRouting {
    if COMPILE_LIKE_GOALS.iter().any(|(g, _)| *g == subcommand) {
        return GoalRouting::Compile;
    }
    match subcommand {
        "test" => GoalRouting::TestsLike(TestLikeGoal::Test),
        "verify" => GoalRouting::TestsLike(TestLikeGoal::Verify),
        "integration-test" => GoalRouting::TestsLike(TestLikeGoal::IntegrationTest),
        "package" => GoalRouting::TestsLike(TestLikeGoal::Package),
        "install" => GoalRouting::TestsLike(TestLikeGoal::Install),
        "deploy" => GoalRouting::TestsLike(TestLikeGoal::Deploy),
        "failsafe:integration-test" => {
            GoalRouting::TestsLike(TestLikeGoal::FailsafeIntegrationTest)
        }
        "failsafe:verify" => GoalRouting::TestsLike(TestLikeGoal::FailsafeVerify),
        "surefire:test" => GoalRouting::TestsLike(TestLikeGoal::SurefireTest),
        "clean" => GoalRouting::Clean,
        "checkstyle:check" | "checkstyle" => GoalRouting::Checkstyle,
        "dependency:tree" => GoalRouting::DepTree,
        "dependency:list" => GoalRouting::DepList,
        g if is_utility_goal(g) => GoalRouting::Utility,
        _ => GoalRouting::Passthrough,
    }
}

/// Stream an unfiltered mvn invocation (long-running/unsupported goals, or
/// goal-less commands like `mvn -version`). Tracked for metrics only.
fn run_passthrough_all(binary: MvnBinary, args: &[OsString], verbose: u8) -> Result<i32> {
    if verbose > 0 {
        eprintln!(
            "Running: {binary} {} (passthrough)",
            tracking::args_display(args)
        );
    }
    let timer = tracking::TimedExecution::start();
    let mut cmd = mvn_command(binary);
    for arg in args {
        cmd.arg(arg);
    }
    let status = cmd
        .status()
        .with_context(|| format!("Failed to run {binary}"))?;
    let args_str = tracking::args_display(args);
    timer.track_passthrough(
        &format!("{binary} {args_str}"),
        &format!("rtk {binary} {args_str} (passthrough)"),
    );
    Ok(exit_code_from_status(&status, binary.as_str()))
}

/// Top-level mvn/mvnd entry point. Parses goals from the raw arg vector and
/// routes: 0 goals → passthrough; 1 goal → its single-goal filter; ≥2 →
/// multi-goal aggregating filter.
/// Build the args for a filtered single-goal runner: drop the first occurrence
/// of the matched goal token (the run_* helpers prepend their own canonical goal
/// name) and strip `-q`/`--quiet` so RTK receives full output and does the
/// compression itself — the same "smart quiet" applied in multi-goal mode. The
/// unfiltered Passthrough route does NOT use this (it keeps `-q` and streams raw).
fn filtered_goal_args(str_args: &[String], goal: &str) -> Vec<String> {
    strip_quiet_flags(&drop_first_goal(str_args, goal))
}

/// Drop the first occurrence of the matched goal token, keeping every flag —
/// `-q` included. The `run_*` helpers prepend their own canonical goal name.
fn drop_first_goal(str_args: &[String], goal: &str) -> Vec<String> {
    let first: HashSet<usize> = mvn_tokens(str_args)
        .iter()
        .find(|t| t.is_free_positional() && t.text == goal)
        .map(|t| t.source_index)
        .into_iter()
        .collect();
    without_indices(str_args, &first)
}

pub fn dispatch(binary: MvnBinary, args: &[OsString], verbose: u8) -> Result<i32> {
    let str_args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let goals = parse_goals(&str_args);

    match goals.len() {
        0 => run_passthrough_all(binary, args, verbose),
        1 => {
            let goal = goals[0].clone();
            let rest = filtered_goal_args(&str_args, &goal);
            match route_goal(&goal) {
                GoalRouting::TestsLike(g) => run_tests_like(binary, g, &rest, verbose),
                GoalRouting::Clean => run_clean(binary, &rest, verbose),
                GoalRouting::Compile => run_compile_like(binary, &goal, &rest, verbose),
                GoalRouting::Checkstyle => run_checkstyle(binary, &rest, verbose),
                GoalRouting::DepTree => run_dep_tree(binary, &rest, verbose),
                GoalRouting::DepList => run_dep_list(binary, &rest, verbose),
                // `-q` is the caller's own noise control here (`help:evaluate
                // -q -DforceStdout` prints just the value), so utility goals
                // keep it instead of going through `filtered_goal_args`.
                GoalRouting::Utility => {
                    let rest = drop_first_goal(&str_args, &goal);
                    run_simple_goal(binary, &goal, "utility", filter_mvn_utility, &rest, verbose)
                }
                GoalRouting::Passthrough => run_passthrough_all(binary, args, verbose),
            }
        }
        _ => run_multi_goal(binary, &str_args, verbose),
    }
}

/// Render the `[ERROR]` block of a Maven run that never reached the reactor.
///
/// Such a run (unresolvable build extension, broken settings.xml, no POM in the
/// directory) prints no banner, no `Tests run:` and no `BUILD FAILURE` — only
/// `[ERROR]` lines, sometimes with the reason on an unprefixed continuation
/// line below. Deliberately not delegated to [`filter_mvn_compile`]: that
/// filter assumes a reactor ran and synthesizes `[INFO] BUILD SUCCESS` when it
/// finds no failure banner, which on this input claims the exact opposite of
/// what happened.
///
/// Returns an empty string when there is nothing error-ish to show, so the
/// caller can fall through to its normal verdict.
fn bootstrap_error_block(clean: &str) -> String {
    // Per `[ERROR]` line: how many unprefixed continuation lines may follow it.
    // One is the norm (`Cannot access central … in offline mode`); the cap stops
    // a stack trace that happens to trail an `[ERROR]` from flooding the block.
    const MAX_DETAIL_LINES: usize = 3;
    const MAX_LINES: usize = 12;

    let mut out: Vec<String> = Vec::new();
    let mut detail_budget = 0usize;

    for line in clean.lines() {
        let t = line.trim();
        if t.starts_with(ERROR_TAG) {
            // The first surviving `[ERROR]` line is the primary cause by
            // construction, so it is kept even when it ends in `-> [Help 1]` —
            // `mvn` with no POM in the directory says everything on that one
            // line, and the shared boilerplate rule would drop it with the help
            // link.
            let keep = out.is_empty() || !is_maven_boilerplate(t);
            detail_budget = if keep { MAX_DETAIL_LINES } else { 0 };
            if keep && !out.iter().any(|e| e == t) {
                out.push(t.to_string());
            }
            continue;
        }
        // Unprefixed continuation of the line above: Maven puts the actual
        // reason there. Deduped, because it repeats verbatim under `Caused by:`.
        if detail_budget > 0 && !t.is_empty() && !t.starts_with('[') {
            detail_budget -= 1;
            if !out.iter().any(|e| e == t) {
                out.push(t.to_string());
            }
            continue;
        }
        if !t.is_empty() {
            detail_budget = 0;
        }
    }

    if out.len() > MAX_LINES {
        let extra = out.len() - MAX_LINES;
        out.truncate(MAX_LINES);
        out.push(format!("[ERROR] ... +{extra} more error lines"));
    }
    out.join("\n")
}

/// Strip [INFO], [ERROR], [WARNING] prefixes from Maven output lines.
/// Expects pre-trimmed input from callers.
fn strip_maven_prefix(line: &str) -> &str {
    for tag in [INFO_TAG, ERROR_TAG, WARNING_TAG] {
        if let Some(rest) = line.strip_prefix(tag) {
            return rest.trim_start();
        }
    }
    line
}

/// Returns true for Maven boilerplate lines that should be stripped.
/// Expects pre-trimmed input from callers.
fn is_maven_boilerplate(line: &str) -> bool {
    // Empty [ERROR] or [INFO] lines
    if line == ERROR_TAG || line == INFO_TAG || line == WARNING_TAG {
        return true;
    }

    let stripped = strip_maven_prefix(line);

    // Separator lines (dashes)
    if stripped.starts_with("---") && stripped.chars().all(|c| c == '-' || c.is_whitespace()) {
        return true;
    }

    // `Failed to execute goal … on project X: <cause>` is the ONLY carrier
    // of the failure cause for non-test goals (enforcer rules, surefire
    // "No tests matching pattern", plugin aborts) — it must survive even
    // though it usually ends in `-> [Help 1]`. The one redundant variant is
    // `…: There are test failures.`, whose cause is shown separately as
    // per-test failure details.
    if stripped.contains("Failed to execute goal") {
        return stripped.contains("There are test failures");
    }

    // A trailing `-> [Help N]` is not boilerplate either: it is how Maven's
    // exception handler marks the summary line of each error it aborted on,
    // so it only ever sits on a cause. Matching it here dropped every carrier
    // that is not `Failed to execute goal` — no POM in the directory
    // (`requires a project to execute`), a plugin unresolvable offline
    // (`Plugin … could not be resolved`) — one carve-out at a time, each
    // found as a bare `[INFO] BUILD FAILURE`. What stays boilerplate is the
    // suffix standing alone — the compile epilogue's own `[ERROR] -> [Help 1]`
    // line — and the help *link* line (`[ERROR] [Help 1] http://cwiki…`).
    if stripped.starts_with("-> [Help") {
        return true;
    }

    // Plexus classworlds realm dump, printed under `[ERROR]` on any
    // PluginContainerException: `realm =`, `strategy =`, one
    // `urls[N] = file:/…jar` line per plugin-classpath entry, then the
    // foreign-import footer. Measured on a real auth typescript-generator
    // abort: 70 lines / ~9k chars, all of it below the one line that says
    // what actually failed. The `urls[` case is a prefix, not a substring —
    // a javac error quoting `urls[` in source would otherwise vanish.
    if stripped.starts_with("urls[") && stripped.contains("] = ") {
        return true;
    }

    const BOILERPLATE_PATTERNS: &[&str] = &[
        "realm =    plugin>",
        "strategy = org.codehaus.plexus.classworlds",
        "Number of foreign imports:",
        "import: Entry[import ",
        "http://cwiki.apache.org",
        "https://cwiki.apache.org",
        "surefire-reports",
        "Re-run Maven",
        "re-run Maven",
        "full stack trace",
        "enable verbose output",
        "See dump files",
        "There are test failures",
        "failsafe-reports",
        "For more information about the errors",
    ];

    for pattern in BOILERPLATE_PATTERNS {
        if stripped.contains(pattern) {
            return true;
        }
    }

    false
}

// ---------------------------------------------------------------------------
// Line filter for mvn compile output
// ---------------------------------------------------------------------------

/// Filter `mvn compile` (and compile-like goals such as `process-classes`,
/// `test-compile`) output — strip [INFO] noise, keep errors and summary.
///
/// Multi-module reactors emit a `Reactor Build Order:` block and a `Reactor
/// Summary for …` block with per-module status lines. Both are collapsed:
/// build-order lines are skipped outright (redundant with per-module Building
/// headers), and the summary is replaced by a one-liner
/// `N modules: M SUCCESS, K FAILURE (first-failed-name)` that only surfaces if
/// something failed (keeps BUILD SUCCESS clean for green builds).
///
/// javac `[ERROR] <path>:[<line>,<col>]` lines are deduped by (path, line, col)
/// because Maven prints them twice on failure — inline during compilation and
/// again in the trailing `[ERROR]` help block.
/// javac's whole error under `-Werror`, after the file it names.
const WERROR_ERROR: &str = ": warnings found and -Werror specified";

/// Line indices of the plugin segment that failed the build: from the last
/// `--- plugin ---` marker before `BUILD FAILURE` up to that footer. A build
/// stops at the mojo that threw, so the last segment is the failing one. `None`
/// on a green build, or when no marker precedes the footer.
fn failing_segment(lines: &[&str]) -> Option<std::ops::Range<usize>> {
    let footer = lines.iter().position(|l| l.contains("BUILD FAILURE"))?;
    let start = lines[..footer]
        .iter()
        .rposition(|l| PLUGIN_MARKER_RE.is_match(l.trim()))?;
    Some(start + 1..footer)
}

fn filter_mvn_compile(output: &str) -> String {
    if is_untaggable_daemon_reactor(output) {
        return output.to_string();
    }
    let clean = strip_ansi(output);
    let mut in_build_order = false;
    // (status, name) per module while the Reactor Summary block is open.
    // Both slices borrow from `clean`, which outlives this vec.
    let mut reactor_modules: Option<Vec<(&str, &str)>> = None;
    // Dedup key is the matched `[ERROR] path:[L,C]` prefix — a slice of `clean`.
    let mut seen_errors: HashSet<&str> = HashSet::new();
    // When the current `[ERROR] path:[L,C]` was a duplicate, swallow the
    // javac context lines (`[ERROR] symbol: …`) that would mirror an earlier
    // occurrence emitted without the `[ERROR]` prefix.
    let mut swallow_error_context = false;
    // Inside a noisy codegen/exec plugin segment (npm builds, liquibase+jooq
    // codegen): suppress everything except error-ish lines. These plugins
    // stream arbitrary tool output — often on bare stderr with no [INFO]
    // prefix — that no line-level pattern list can keep up with.
    let mut in_noisy_segment = false;
    // Inside the maven-buildtime-profiler epilogue ("Maven Build Time
    // Profiler Summary"): a pure-[INFO] timing block whose body lines
    // ("37 ms : compile", "Plugins in lifecycle Phases:", "ForkTime: 0")
    // carry no per-line signature to pattern-match on. Suppressed until
    // the first non-[INFO] line (usually the [ERROR] help block).
    let mut in_profiler_summary = false;
    // javac prints unprefixed source context (code line + caret) after a
    // `[WARNING] path:[l,c] …` diagnostic. The header is dropped, so its
    // context must go too — orphaned code fragments read as garbage.
    let mut swallow_warning_context = false;
    // An enforcer rule with `fail=false` reports its verdict as a `[WARNING]`
    // followed by the rule's own message lines. On a failed build it is often
    // the cause — a wrong JDK leaves Lombok generating nothing, and javac
    // reports only the missing `log` — so it is kept, message and all.
    let failed = clean.contains("BUILD FAILURE");
    let mut in_enforcer_warning = false;
    // Under `-Werror` (`failOnWarning`) javac's only error names a file and
    // says `warnings found and -Werror specified`: that file's warnings are
    // the diagnosis, so they are kept with their context lines.
    let werror_files: HashSet<&str> = clean
        .lines()
        .filter_map(|l| {
            strip_maven_prefix(l.trim())
                .strip_suffix(WERROR_ERROR)
                .filter(|_| l.trim_start().starts_with(ERROR_TAG))
        })
        .collect();
    let mut in_werror_warning = false;
    // The segment of the mojo that failed the build. A plugin that prints its
    // own `Warning: …` there is usually saying why it gave up, and a noisy
    // codegen segment would otherwise drop the line for lacking an error word.
    let all_lines: Vec<&str> = clean.lines().collect();
    let failing = failing_segment(&all_lines);
    let mut result = String::with_capacity(clean.len() / 4);

    let push = |dst: &mut String, line: &str| {
        if !dst.is_empty() {
            dst.push('\n');
        }
        dst.push_str(line);
    };

    for (i, raw) in all_lines.iter().enumerate() {
        let line = raw.trim();
        let stripped = strip_maven_prefix(line);

        if failing.as_ref().is_some_and(|r| r.contains(&i))
            && PLUGIN_DIAGNOSTIC_RE.is_match(line)
            && !is_mvn_startup_noise(line)
        {
            push(&mut result, line);
            continue;
        }

        if in_profiler_summary {
            if line.is_empty() || line.starts_with(INFO_TAG) {
                continue;
            }
            in_profiler_summary = false;
            // fall through — first non-[INFO] line gets normal handling
        }
        if stripped.contains("Maven Build Time Profiler Summary") {
            in_profiler_summary = true;
            continue;
        }

        if let Some(caps) = PLUGIN_MARKER_RE.captures(line) {
            let plugin = caps.get(1).map_or("", |m| m.as_str());
            in_noisy_segment = is_noisy_codegen_plugin(plugin);
        } else if in_noisy_segment {
            // Reset on the build footer or the next reactor module header
            // (`----< group:artifact >----`). Bare `-----` separators inside
            // tool output (liquibase UPDATE SUMMARY) must NOT reset.
            if BUILD_FOOTER_RE.is_match(stripped)
                || (stripped.starts_with("---") && stripped.contains("< "))
            {
                in_noisy_segment = false;
                // fall through — footer lines get their normal handling
            } else if !is_errorish_segment_line(line, stripped) {
                continue;
            }
        }

        if in_build_order {
            if REACTOR_BUILD_ORDER_RE.is_match(stripped) || stripped.is_empty() || line == INFO_TAG
            {
                continue;
            }
            in_build_order = false;
            // fall through — current line may be keep-worthy
        }

        if stripped == "Reactor Build Order:" {
            in_build_order = true;
            continue;
        }

        if let Some(modules) = reactor_modules.as_mut() {
            if let Some(caps) = REACTOR_SUMMARY_LINE_RE.captures(stripped) {
                let name = caps.get(1).map_or("", |m| m.as_str()).trim();
                let status = caps.get(2).map_or("", |m| m.as_str());
                modules.push((status, name));
                continue;
            }
            if stripped.is_empty() || line == INFO_TAG || stripped.starts_with("---") {
                continue;
            }
            if let Some(compact) = format_reactor_summary(modules) {
                push(&mut result, &compact);
            }
            reactor_modules = None;
            // fall through
        }

        if stripped.starts_with("Reactor Summary for ") {
            reactor_modules = Some(Vec::new());
            continue;
        }

        if let Some(short) = shorten_unknown_phase_error(stripped) {
            push(&mut result, &short);
            continue;
        }

        if in_enforcer_warning {
            if !line.is_empty() && !line.starts_with('[') {
                push(&mut result, line);
                continue;
            }
            in_enforcer_warning = false;
        }
        if failed && line.starts_with(WARNING_TAG) && ENFORCER_RULE_FAILED_RE.is_match(stripped) {
            in_enforcer_warning = true;
            push(&mut result, line);
            continue;
        }

        if in_werror_warning {
            if !line.is_empty() && !line.starts_with('[') {
                push(&mut result, line);
                continue;
            }
            in_werror_warning = false;
        }
        if line.starts_with(WARNING_TAG)
            && strip_maven_prefix(line)
                .split_once(":[")
                .is_some_and(|(file, _)| werror_files.contains(file))
        {
            in_werror_warning = true;
            push(&mut result, line);
            continue;
        }

        if line.starts_with(WARNING_TAG) {
            swallow_warning_context = true;
        } else if line.starts_with(INFO_TAG) || line.starts_with(ERROR_TAG) {
            swallow_warning_context = false;
        } else if swallow_warning_context && !line.is_empty() {
            continue;
        }

        if !should_keep_compile_line(line) {
            swallow_error_context = false;
            continue;
        }

        if line.starts_with(ERROR_TAG) {
            if let Some(m) = COMPILE_ERROR_LOCATION_RE.find(line) {
                if !seen_errors.insert(m.as_str()) {
                    swallow_error_context = true;
                    continue;
                }
                swallow_error_context = false;
            } else if swallow_error_context && COMPILE_ERROR_CONTEXT_RE.is_match(line) {
                continue;
            } else {
                swallow_error_context = false;
            }
        } else {
            swallow_error_context = false;
        }

        push(&mut result, line);
    }

    if let Some(modules) = reactor_modules.as_ref()
        && let Some(compact) = format_reactor_summary(modules)
    {
        push(&mut result, &compact);
    }

    if result.is_empty() {
        // Hard subset: nothing keep-worthy survived — emit the native build
        // line. This branch is unreachable on a failed build: any input
        // containing BUILD FAILURE retains that line above (see
        // should_keep_compile_line), so `result` is never empty then.
        return "[INFO] BUILD SUCCESS".to_string();
    }

    cap_compile_lines(
        &clean,
        group_repeated_compile_errors(collapse_lombok_cascade(collapse_bad_class_files(
            collapse_overload_candidates(result),
        ))),
    )
}

/// Fold an error javac repeats in one file onto its first occurrence.
///
/// A TDD red step that references a class not yet written fails at every use
/// with the same `cannot find symbol` / `symbol:` / `location:` block; a new
/// varargs overload makes every call site `ambiguous` under the same
/// two-method body. Real toolkit runs rendered 6k and 7.5k chars of that. The
/// first occurrence stays verbatim and the rest become their positions —
/// `... +N more at [13,30] [18,30]` — so every place to fix survives.
///
/// Grouped by file, message and body: the same error in another file, or with
/// another symbol, is its own entry.
fn group_repeated_compile_errors(result: String) -> String {
    static POSITION_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\[ERROR\]\s+\S+?:(\[\d+(?:,\d+)?\])").unwrap());
    let lines: Vec<&str> = result.lines().collect();
    let is_body = |line: &str| {
        !line.is_empty()
            && !COMPILE_ERROR_LOCATION_RE.is_match(line)
            && (!line.starts_with('[') || COMPILE_ERROR_CONTEXT_RE.is_match(line))
    };

    // (first line, end, position) per error block, in render order.
    let mut blocks: Vec<(usize, usize, &str)> = Vec::new();
    let mut groups: HashMap<(&str, &str, Vec<&str>), usize> = HashMap::new();
    let mut members: Vec<Vec<usize>> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let (Some(location), Some(position)) = (
            COMPILE_ERROR_LOCATION_RE.captures(lines[i]),
            POSITION_RE.captures(lines[i]).and_then(|c| c.get(1)),
        ) else {
            i += 1;
            continue;
        };
        let path = location.get(1).map_or("", |m| m.as_str());
        let message = lines[i][position.end()..].trim();
        let mut end = i + 1;
        while lines.get(end).is_some_and(|l| is_body(l)) {
            end += 1;
        }
        let body = lines[i + 1..end]
            .iter()
            .map(|l| strip_maven_prefix(l).trim())
            .collect();
        let group = *groups.entry((path, message, body)).or_insert_with(|| {
            members.push(Vec::new());
            members.len() - 1
        });
        members[group].push(blocks.len());
        blocks.push((i, end, position.as_str()));
        i = end;
    }

    // Line after each kept block's body → its elision; repeats are dropped.
    let mut elision_at: HashMap<usize, String> = HashMap::new();
    let mut dropped = vec![false; lines.len()];
    for group in members.iter().filter(|m| m.len() > 1) {
        let (_, first_end, _) = blocks[group[0]];
        let positions: Vec<&str> = group[1..].iter().map(|&b| blocks[b].2).collect();
        elision_at.insert(
            first_end,
            format!(
                "[ERROR]   ... +{} more at {}",
                positions.len(),
                positions.join(" ")
            ),
        );
        for &b in &group[1..] {
            let (start, end, _) = blocks[b];
            dropped[start..end].iter_mut().for_each(|d| *d = true);
        }
    }
    if elision_at.is_empty() {
        return result;
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        if let Some(elision) = elision_at.get(&idx) {
            out.push(elision.clone());
        }
        if !dropped[idx] {
            out.push((*line).to_string());
        }
    }
    if let Some(elision) = elision_at.get(&lines.len()) {
        out.push(elision.clone());
    }
    out.join("\n")
}

/// Overload candidates kept verbatim under one `no suitable method found`.
const MAX_OVERLOAD_CANDIDATES: usize = 2;

/// Count the overload candidates javac lists past the first few.
///
/// On a failed overload resolution javac prints every candidate with its
/// reason. One jOOQ `set(Field<?>, Object)` lists `UpdateSetFirstStep`'s
/// `Row1..Row22` variants twice over: a real map run rendered ~21k chars for
/// one error and the host middle-cut it at 10k. The first candidates carry the
/// overload the call was meant for (`equality constraints: …` / `lower bounds:
/// …`); the tail is noise past them.
fn collapse_overload_candidates(result: String) -> String {
    fn is_candidate(line: &str) -> bool {
        let t = strip_maven_prefix(line).trim_start();
        (t.starts_with("method ") || t.starts_with("constructor "))
            && t.ends_with(" is not applicable")
    }
    fn paren_depth(line: &str) -> isize {
        line.chars().fold(0, |d, c| match c {
            '(' => d + 1,
            ')' => d - 1,
            _ => d,
        })
    }
    if !result.lines().any(is_candidate) {
        return result;
    }

    let lines: Vec<&str> = result.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if !is_candidate(lines[i]) {
            out.push(lines[i].to_string());
            i += 1;
            continue;
        }
        // One run of candidates: each is its header plus the reason lines up
        // to where its parentheses balance again.
        let prefix_len = lines[i].len() - strip_maven_prefix(lines[i]).trim_start().len();
        let prefix = &lines[i][..prefix_len];
        let mut candidates = 0;
        while i < lines.len() && is_candidate(lines[i]) {
            candidates += 1;
            let keep = candidates <= MAX_OVERLOAD_CANDIDATES;
            if keep {
                out.push(lines[i].to_string());
            }
            i += 1;
            let mut depth = 0;
            while let Some(line) = lines.get(i) {
                let t = strip_maven_prefix(line).trim_start();
                if depth <= 0 && !t.starts_with('(') {
                    break;
                }
                depth += paren_depth(t);
                if keep {
                    out.push(line.to_string());
                }
                i += 1;
            }
        }
        if candidates > MAX_OVERLOAD_CANDIDATES {
            out.push(format!(
                "{prefix}... +{} more candidates not applicable",
                candidates - MAX_OVERLOAD_CANDIDATES
            ));
        }
    }
    out.join("\n")
}

const MISSING_SYMBOL: &str = "cannot find symbol";

/// javac's verdict on a call site that passes arguments to a constructor it
/// cannot match; with `required: no arguments` it is a missing
/// `@RequiredArgsConstructor`/`@AllArgsConstructor`.
const CONSTRUCTOR_MISMATCH: &str = " cannot be applied to given types;";

/// Collapse javac's `bad class file` errors to the first one per reason.
///
/// When class files vanish from `target/classes` while javac reads them — a
/// second build or an IDE cleaning the same directory — every reference to
/// every missing class becomes a four-line `cannot access X` / `bad class
/// file: <path>` / `unable to access file: …NoSuchFileException` / `Please
/// remove …` block. Two renders of 2026-10-06 were ~28k chars of it, and the
/// host cut both to 10k. There is one cause and nothing to fix per class, so
/// the first block stays verbatim and the rest are counted, grouped by the
/// reason with its path removed (`class file has wrong version 69.0, should be
/// 65.0` is another reason, and its own line).
///
/// The `cannot find symbol` errors behind them go the same way: a nested type
/// of a class javac could not read is unresolvable too, and none of those
/// errors says anything until the build runs on intact classes.
fn collapse_bad_class_files(result: String) -> String {
    static PATH_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r":?\s*/\S*").unwrap());
    let lines: Vec<&str> = result.lines().collect();
    let is_body = |line: &str| !line.is_empty() && !line.starts_with('[');

    // (first line, end, file, key) per error block that can be folded.
    let mut blocks: Vec<(usize, usize, &str, String)> = Vec::new();
    let mut has_bad_class = false;
    let mut i = 0;
    while i < lines.len() {
        let Some(location) = COMPILE_ERROR_LOCATION_RE.captures(lines[i]) else {
            i += 1;
            continue;
        };
        let file = location.get(1).map_or("", |m| m.as_str());
        let mut end = i + 1;
        while lines.get(end).is_some_and(|l| is_body(l)) {
            end += 1;
        }
        let body = &lines[i + 1..end];
        let reason = body
            .iter()
            .position(|l| l.trim_start().starts_with("bad class file:"))
            .and_then(|at| body.get(at + 1))
            .map(|l| PATH_TOKEN_RE.replace_all(l.trim(), "").into_owned());
        if let Some(reason) = reason {
            has_bad_class = true;
            blocks.push((
                i,
                end,
                file,
                format!("cannot access: bad class file, {reason}"),
            ));
        } else if lines[i][location.get(0).map_or(0, |m| m.end())..].contains(MISSING_SYMBOL) {
            blocks.push((i, end, file, MISSING_SYMBOL.to_string()));
        }
        i = end;
    }
    if !has_bad_class {
        return result;
    }

    // Per key: the first block's end, then the dropped count and files.
    let mut order: Vec<&str> = Vec::new();
    let mut first_end: HashMap<&str, usize> = HashMap::new();
    let mut dropped: HashMap<&str, (usize, HashSet<&str>)> = HashMap::new();
    let mut drop_ranges: Vec<(usize, usize)> = Vec::new();
    for (start, end, file, key) in &blocks {
        let key = key.as_str();
        if first_end.contains_key(key) {
            let entry = dropped.entry(key).or_default();
            entry.0 += 1;
            entry.1.insert(file);
            drop_ranges.push((*start, *end));
        } else {
            first_end.insert(key, *end);
            order.push(key);
        }
    }
    if drop_ranges.is_empty() {
        return result;
    }

    let mut elision_at: HashMap<usize, Vec<String>> = HashMap::new();
    for key in &order {
        if let Some((count, files)) = dropped.get(key) {
            elision_at.entry(first_end[key]).or_default().push(format!(
                "[ERROR]   ... +{count} more {key} (in {} files)",
                files.len()
            ));
        }
    }
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut ranges = drop_ranges.iter().peekable();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(elisions) = elision_at.get(&idx) {
            out.extend(elisions.iter().cloned());
        }
        while ranges.peek().is_some_and(|&&(_, end)| end <= idx) {
            ranges.next();
        }
        if ranges
            .peek()
            .is_some_and(|&&(start, end)| (start..end).contains(&idx))
        {
            continue;
        }
        out.push((*line).to_string());
    }
    if let Some(elisions) = elision_at.get(&lines.len()) {
        out.extend(elisions.iter().cloned());
    }
    out.join("\n")
}

/// Occurrences of one missing member kept verbatim inside a cascade.
const MAX_CASCADE_REPEATS: usize = 3;

/// Collapse the javac cascade Lombok leaves behind a root error.
///
/// One real error that stops annotation processing — a misplaced type
/// annotation, a missing jOOQ table — leaves every Lombok-generated `log`,
/// getter and constructor unresolved, and javac spends its whole 100-error
/// budget on them. A real skiller run rendered ~26k chars of `cannot find
/// symbol`; the agent tailed past the root error and grepped the tee log for
/// it. Three map/workspace-manager runs added `required: no arguments` at
/// every constructor call site and were middle-cut by the host at 10k. Each
/// missing member keeps its first occurrences verbatim and the rest become one
/// counted `... +N more` line.
///
/// Only behind a root error: when every error is a missing symbol or a
/// no-argument constructor there is no cascade to read past, and a method
/// renamed away from twelve call sites is twelve places to fix.
fn collapse_lombok_cascade(result: String) -> String {
    let lines: Vec<&str> = result.lines().collect();
    fn context(line: &str) -> Option<&str> {
        let t = strip_maven_prefix(line).trim_start();
        ["symbol:", "location:", "required:", "found:", "reason:"]
            .iter()
            .any(|p| t.starts_with(p))
            .then_some(t)
    }

    // (first line, end, key) per cascade error block; the key names the
    // missing member the way the `... +N more` line prints it.
    let mut blocks: Vec<(usize, usize, String)> = Vec::new();
    let mut has_root_error = false;
    let mut i = 0;
    while i < lines.len() {
        let Some(location) = COMPILE_ERROR_LOCATION_RE.find(lines[i]) else {
            i += 1;
            continue;
        };
        let message = lines[i][location.end()..].trim();
        let mut end = i + 1;
        let mut symbol = None;
        let mut no_arguments = false;
        while let Some(t) = lines.get(end).and_then(|l| context(l)) {
            if let Some(s) = t.strip_prefix("symbol:") {
                symbol = Some(s.trim());
            }
            no_arguments |= t.strip_prefix("required:").map(str::trim) == Some("no arguments");
            end += 1;
        }
        let key = if message.contains(MISSING_SYMBOL) {
            symbol.map(|s| format!("{MISSING_SYMBOL}: {s}"))
        } else if let Some(constructor) = message
            .strip_suffix(CONSTRUCTOR_MISMATCH)
            .filter(|c| no_arguments && c.starts_with("constructor "))
        {
            Some(format!(
                "{constructor}{}",
                CONSTRUCTOR_MISMATCH.trim_end_matches(';')
            ))
        } else {
            has_root_error = true;
            None
        };
        if let Some(key) = key {
            blocks.push((i, end, key));
        }
        i = end;
    }
    if !has_root_error {
        return result;
    }

    // Per key: the dropped count and the files it was dropped from.
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut dropped: HashMap<&str, (usize, HashSet<&str>)> = HashMap::new();
    let mut drop_ranges: Vec<(usize, usize)> = Vec::new();
    let mut last_kept: HashMap<&str, usize> = HashMap::new();
    let mut order: Vec<&str> = Vec::new();
    for (start, end, key) in blocks.iter().map(|(s, e, k)| (*s, *e, k.as_str())) {
        if !seen.contains_key(key) {
            order.push(key);
        }
        let n = seen.entry(key).or_insert(0);
        *n += 1;
        if *n <= MAX_CASCADE_REPEATS {
            last_kept.insert(key, end);
            continue;
        }
        let entry = dropped.entry(key).or_default();
        entry.0 += 1;
        if let Some(path) = COMPILE_ERROR_LOCATION_RE
            .captures(lines[start])
            .and_then(|c| c.get(1))
        {
            entry.1.insert(path.as_str());
        }
        drop_ranges.push((start, end));
    }
    if drop_ranges.is_empty() {
        return result;
    }

    // The count lands right after the last occurrence kept of its key.
    let mut elision_at: HashMap<usize, Vec<String>> = HashMap::new();
    for key in &order {
        if let Some((count, files)) = dropped.get(key)
            && let Some(&at) = last_kept.get(key)
        {
            elision_at.entry(at).or_default().push(format!(
                "[ERROR]   ... +{count} more {key} (in {} files)",
                files.len()
            ));
        }
    }
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut ranges = drop_ranges.iter().peekable();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(elisions) = elision_at.get(&idx) {
            out.extend(elisions.iter().cloned());
        }
        while ranges.peek().is_some_and(|&&(_, end)| end <= idx) {
            ranges.next();
        }
        if ranges
            .peek()
            .is_some_and(|&&(start, end)| (start..end).contains(&idx))
        {
            continue;
        }
        out.push((*line).to_string());
    }
    if let Some(elisions) = elision_at.get(&lines.len()) {
        out.extend(elisions.iter().cloned());
    }
    out.join("\n")
}

/// Safety net for the hook's dropped trailing `| tail -N`: an unknown plugin —
/// or the application under test — flooding lines the pattern lists don't
/// recognize must not bill thousands of retained lines. Both outcomes keep the
/// head and elide the rest with a prefix-preserving count (same idiom as
/// `... +N more failures`); failures get a far more generous budget because
/// every retained error line is signal.
const COMPILE_SUCCESS_LINE_CAP: usize = 60;
const COMPILE_SUCCESS_HEAD_LINES: usize = 40;
const COMPILE_FAILURE_LINE_CAP: usize = 200;
const COMPILE_FAILURE_HEAD_LINES: usize = 160;
/// How many elided footer lines may be re-emitted after the failure elision.
const COMPILE_FAILURE_FOOTER_LINES: usize = 8;

fn cap_compile_lines(clean: &str, result: String) -> String {
    if clean.contains("BUILD FAILURE") {
        return cap_compile_failure_lines(result);
    }
    if !clean.contains("BUILD SUCCESS") {
        return result;
    }
    let total = result.lines().count();
    if total <= COMPILE_SUCCESS_LINE_CAP {
        return result;
    }
    let head: Vec<&str> = result.lines().take(COMPILE_SUCCESS_HEAD_LINES).collect();
    let mut capped = head.join("\n");
    write!(
        &mut capped,
        "\n[INFO]   ... +{} more lines",
        total - head.len()
    )
    .ok();
    if !head.iter().any(|l| l.contains("BUILD SUCCESS")) {
        // The native build line was past the cap — re-emit it so grep for
        // `BUILD` keeps working on the capped subset.
        capped.push_str("\n[INFO] BUILD SUCCESS");
    }
    capped
}

/// Cap a failed build's retained lines. `stream.rs` hands the filter
/// `stdout ++ stderr` (concatenated, not interleaved), so on an app-log-heavy
/// run the build footer sits in the MIDDLE of the blob — exactly where the
/// host's truncation window drops it, which is how a real `mvn verify -q` lost
/// its `Failed to execute goal` cause. Elided footer lines are therefore
/// re-emitted verbatim at the end, where head+tail truncation preserves them.
fn cap_compile_failure_lines(result: String) -> String {
    let total = result.lines().count();
    if total <= COMPILE_FAILURE_LINE_CAP {
        return result;
    }
    let head: Vec<&str> = result.lines().take(COMPILE_FAILURE_HEAD_LINES).collect();
    let elided_footer: Vec<&str> = result
        .lines()
        .skip(COMPILE_FAILURE_HEAD_LINES)
        .filter(|line| is_build_footer_line(line))
        .take(COMPILE_FAILURE_FOOTER_LINES)
        .collect();
    let mut capped = head.join("\n");
    write!(
        &mut capped,
        "\n[INFO]   ... +{} more lines",
        total - head.len()
    )
    .ok();
    for line in elided_footer {
        capped.push('\n');
        capped.push_str(line);
    }
    capped
}

/// The two lines that carry a failed build's verdict and its cause. Matched by
/// substring so the `[INFO]`/`[ERROR]` prefix stays part of the re-emitted text.
fn is_build_footer_line(line: &str) -> bool {
    line.contains("BUILD FAILURE") || line.contains("Failed to execute goal")
}

/// Render a one-line reactor summary naming failed modules. Returns `None`
/// when every module succeeded — the trailing `BUILD SUCCESS` line is enough.
fn format_reactor_summary(modules: &[(&str, &str)]) -> Option<String> {
    if modules.is_empty() {
        return None;
    }
    let failed: Vec<&str> = modules
        .iter()
        .filter(|(status, _)| *status == "FAILURE")
        .map(|(_, name)| *name)
        .collect();
    if failed.is_empty() {
        return None;
    }
    let skipped = modules.iter().filter(|(s, _)| *s == "SKIPPED").count();
    let succeeded = modules.len() - failed.len() - skipped;
    let mut out = format!(
        "Reactor: {} modules — {} SUCCESS, {} FAILURE",
        modules.len(),
        succeeded,
        failed.len()
    );
    if skipped > 0 {
        write!(&mut out, ", {skipped} SKIPPED").ok();
    }
    write!(&mut out, " ({})", failed.join(", ")).ok();
    Some(out)
}

const INFO_NOISE_PATTERNS: &[&str] = &[
    "---",
    "===",
    // maven-buildtime-profiler extension banner + summary header; the
    // timing block body is handled by the profiler-summary state in
    // filter_mvn_compile (its lines are indistinguishable plain [INFO]).
    "Maven Build Time Profiler",
    "Building ",
    "Downloading ",
    "Downloaded ",
    "Scanning ",
    "Compiling ",
    "Recompiling ",
    "Nothing to compile",
    "Using auto detected",
    "Loaded ",
    "Finished at:",
    "/pom.xml",
    "from pom.xml",
    "Copying ",
    "argLine set to",
    "Migration completed",
    "Inferring ",
    "No <input",
    // githook-maven-plugin install chatter
    "Installing commit-msg hook",
    // maven-compiler-plugin trivia that precedes the actual compile step
    "Changes detected - recompiling",
    // javac per-file notes — advisory, repeated for every affected file
    "unchecked or unsafe operations",
    "Recompile with -Xlint",
    // artifactregistry-maven-wagon chatter — can be dozens of ~300-char
    // lines per build about cached artifacts not matching the current
    // remote-repo set. Non-actionable; the build still proceeds.
    "is present in the local repository, but cached",
    // GCP auth lifecycle chatter from artifactregistry-maven-wagon
    "Initializing Credentials",
    "Application Default Credentials",
    // os-maven-plugin extension banner
    "Detecting the operating system",
    "Refreshing Credentials",
    // pgpverify-maven-plugin chatter (per-artifact verify + summary)
    "Verifying ",
    "Key server(s)",
    "Create cache directory",
    "Artifacts were already validated",
    " artifact(s) in repository",
    // maven-resources-plugin non-actionable copy chatter. `copy filtered`
    // catches both variants:
    //   "Using 'UTF-8' encoding to copy filtered resources."
    //   "The encoding used to copy filtered properties files have not been set…"
    "copy filtered",
    "skip non existing resourceDirectory",
    // spring-cloud-contract-maven-plugin progress: one ~150-char line per
    // generated stub/test, each echoing an absolute path. Under `mvn -q` the
    // `[INFO] --- plugin ---` markers that drive the noisy-segment state are
    // suppressed, so without these the whole block reaches the agent — 16
    // lines / 1972 chars ahead of a 3-line compile error in a real auth run.
    "Creating new stub [",
    "Creating new class file [",
    "Will use contracts provided in the folder",
    "Directory with contract is present at",
    "Stub Server stubs mappings directory",
    "Spring Cloud Contract Verifier contracts",
    "as base class for test classes",
    // hibernate-jpamodelgen / protobuf-maven-plugin / maven-enforcer banners
    "Hibernate compile-time tooling",
    "Ignoring source directory",
    "Skipping Rule Enforcement",
    // maven-checkstyle-plugin clean-audit output
    "Starting audit",
    "Audit done",
    "Checkstyle violations",
    // Code generators (jOOQ, protobuf, openapi-generator, etc.)
    "Generat",
    "Missing name",
    " fetched",
    " generated",
    "Affected files",
    "No schema version",
    "Removing excess",
    "Source directory",
    "Modified files",
    "License parameters",
    "Database parameters",
    "JavaGenerator",
    "Target parameters",
    "Thank you for using",
    "global references",
    "object types",
    "Creating container",
    "Container ",
    "Image ",
    "Testcontainers",
    "Docker ",
    "Ryuk ",
    "Checking the system",
    "Connected to docker",
    "Compiled successfully",
    "Creating an optimized",
    "File sizes after",
    "The project was built",
    "You can control this",
    "The build folder",
    "You may serve",
    "Find out more about deployment",
    "serve -s build",
    "npm ",
    "added ",
    "packages are looking",
    "vulnerabilities",
    "Node v",
    "postinstall",
    "prebuild",
    "env-cmd",
    "react-app-rewired",
    "ExperimentalWarning",
    "node --trace",
    "cra.link",
    "To address",
    // Surefire emits these during build; suppressed so build-only runs
    // don't surface raw test noise.
    "Running ",
    "Tests run:",
    "Results:",
    "T E S T S",
];

/// Bare text noise from plugins (no [INFO]/[ERROR] prefix).
const BARE_TEXT_NOISE: &[&str] = &[
    "Server Version:",
    "API Version:",
    "Operating System:",
    "Total Memory:",
    "- http",
    "- Use ",
    "This means",
    "Possible means",
    "In automated builds",
    "and any configuration",
    "| databasechangelog",
];

/// Plugins whose executions stream arbitrary tool output (npm builds via
/// frontend-maven-plugin or exec-maven-plugin, liquibase+jooq codegen). Their
/// segments are suppressed down to error-ish lines in `filter_mvn_compile`.
/// Matches both Maven 3 long names and Maven 4 short names (`frontend`,
/// `exec`).
fn is_noisy_codegen_plugin(plugin: &str) -> bool {
    matches!(plugin, "exec" | "exec-maven-plugin" | "frontend" | "frontend-maven-plugin")
        || plugin.contains("jooq")
        || plugin.contains("liquibase")
        // cz.habarta typescript-generator streams unprefixed "Loading
        // class …"/"Parsing '…'" stdout for every scanned type — 100+
        // lines per run on eval. Maven 4 markers shorten the plugin name
        // to "typescript-generator", Maven 3 uses the full artifactId.
        || plugin.contains("typescript-generator")
}

/// Within a suppressed codegen/exec segment, keep only lines that indicate a
/// failure — Maven `[ERROR]`s, npm/webpack error output, non-zero exits.
///
/// Error keywords match on word boundaries, and `NAMING_SPAN_RE` spans are
/// blanked first: codegen plugins echo class names verbatim (typescript-
/// generator's `Parsing 'com.example.RestError'`), and a substring match
/// would keep every type whose name happens to contain "Error".
fn is_errorish_segment_line(line: &str, stripped: &str) -> bool {
    if line.starts_with(ERROR_TAG) || TOTAL_TIME_RE.is_match(stripped) {
        return true;
    }
    let unnamed = NAMING_SPAN_RE.replace_all(stripped, "…");
    SEGMENT_ERRORISH_RE.is_match(&unnamed)
}

/// Collapse Maven's `Unknown lifecycle phase "x"` error to its first
/// sentence. The raw line ends with `-> [Help 1]`, so the boilerplate filter
/// would otherwise swallow the reason entirely, and the 30-phase listing in
/// the middle carries no signal for an agent that just typo'd a goal.
fn shorten_unknown_phase_error(stripped: &str) -> Option<String> {
    let idx = stripped.find("Unknown lifecycle phase ")?;
    let rest = &stripped[idx..];
    let sentence_end = rest.find(". ").map_or(rest.len(), |i| i + 1);
    Some(format!("[ERROR] {}", &rest[..sentence_end]))
}

/// Returns true if a compile-phase output line should be kept.
/// Expects pre-trimmed input from callers.
fn should_keep_compile_line(line: &str) -> bool {
    if line.is_empty() {
        return false;
    }

    // `mvn -V` environment banner, JVM restricted-method WARNINGs, SLF4J
    // static-binder complaints, os-maven-plugin detection — never actionable.
    if is_mvn_startup_noise(line) {
        return false;
    }

    let stripped = strip_maven_prefix(line);

    if line.starts_with(ERROR_TAG) {
        return !is_maven_boilerplate(line);
    }

    if stripped.contains("BUILD SUCCESS") || stripped.contains("BUILD FAILURE") {
        return true;
    }

    // Strip [INFO] noise
    if line.starts_with(INFO_TAG) {
        if stripped.is_empty() {
            return false;
        }

        if stripped.starts_with("[stdout]") || stripped.starts_with("[stderr]") {
            return false;
        }

        // npm lifecycle script lines: "> my-app@1.0.0 build"
        if stripped.starts_with("> ") {
            return false;
        }

        for pattern in INFO_NOISE_PATTERNS {
            if stripped.contains(pattern) {
                return false;
            }
        }

        if stripped.contains("deprecat") || stripped.contains("WARNING") {
            return false;
        }

        // Code generator config params, bundle size lines, and enforcer
        // per-rule pass notifications (regex — slower, run last).
        if CODEGEN_CONFIG_RE.is_match(stripped)
            || BUNDLE_SIZE_RE.is_match(stripped)
            || ENFORCER_RULE_PASSED_RE.is_match(stripped)
        {
            return false;
        }

        // Drop Total time line (summary timing not actionable)
        if TOTAL_TIME_RE.is_match(stripped) {
            return false;
        }

        return true;
    }

    if line.starts_with(WARNING_TAG) {
        return false;
    }

    if JUL_LOG_LINE_RE.is_match(line) || LOGBACK_LOG_LINE_RE.is_match(line) {
        return false;
    }

    for pattern in BARE_TEXT_NOISE {
        if line.contains(pattern) {
            return false;
        }
    }

    // Keep anything else (compilation errors without prefix, etc.)
    true
}

// ---------------------------------------------------------------------------
// Line filter for mvn checkstyle:check output
// ---------------------------------------------------------------------------

/// Maven "Help" footer emitted on BUILD FAILURE. These come prefixed with
/// `[ERROR]` but are not actionable for the user — just pointers to wiki
/// pages. They are distinct from real `[ERROR]` violations, so we match by
/// substring after stripping the prefix.
const CHECKSTYLE_HELP_BOILERPLATE: &[&str] = &[
    "To see the full stack trace",
    // Maven words this two ways ("using the '-X' switch" / "with the -X switch")
    "Re-run Maven using",
    "Re-run Maven with",
    "For more information about the errors",
    "[Help 1]",
    "[Help 2]",
    "MojoFailureException",
    "cwiki.apache.org",
];

/// Filter for informational goals (`help:*`, `dependency:get`,
/// `deploy:deploy-file`). Subtractive only: drop the JVM's per-launch warning
/// banner and keep every other line byte-for-byte. These goals answer in a
/// line or two, so the banner was routinely the bulk of the render — observed
/// 2026-08-25 on `./mvnw -q help:evaluate -Dexpression=jooq.version
/// -DforceStdout`, 85 chars of which 6 were the answer.
fn filter_mvn_utility(output: &str) -> String {
    let clean = strip_ansi(output);
    let kept: Vec<&str> = clean
        .lines()
        .filter(|line| !jvm_warnings::is_jvm_launch_warning(line))
        .collect();
    kept.join("\n")
}

/// Render for a single-goal run whose output the filter recognized nothing
/// in. A `-q` success prints nothing and gets Maven's own success line. Any
/// other unrecognized text — the `mvn` launcher's `JAVA_HOME` complaint, a
/// JVM that could not start — carries no verdict at all, so it goes through
/// verbatim instead of under an invented `BUILD SUCCESS`.
fn quiet_success_or_verbatim(raw: &str) -> String {
    if raw.trim().is_empty() || strip_ansi(raw).contains("BUILD SUCCESS") {
        "[INFO] BUILD SUCCESS".to_string()
    } else {
        raw.to_string()
    }
}

/// Filter single-goal `mvn clean` output — collapse to the native build line,
/// keeping `[ERROR]` lines on `BUILD FAILURE`. A run that died before the
/// reactor never prints either verdict; it gets its `[ERROR]` block instead of
/// the success line (see [`bootstrap_error_block`]).
fn filter_mvn_clean(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut build_failure = false;
    let mut error_lines: Vec<&str> = Vec::new();

    for line in clean.lines() {
        let trimmed = line.trim();
        let stripped = strip_maven_prefix(trimmed);

        if stripped.contains("BUILD FAILURE") {
            build_failure = true;
            continue;
        }

        if error_lines.len() < MAX_FAILURES_SHOWN
            && trimmed.starts_with(ERROR_TAG)
            && !is_maven_boilerplate(trimmed)
        {
            let err = stripped.trim();
            if !err.is_empty() {
                error_lines.push(err);
            }
        }
    }

    if build_failure {
        let mut result = String::from("[INFO] BUILD FAILURE");
        for err in &error_lines {
            result.push_str("\n[ERROR]   ");
            result.push_str(&truncate(err, MAX_LINE_LENGTH));
        }
        return result;
    }

    if !clean.contains("BUILD SUCCESS") {
        let block = bootstrap_error_block(&clean);
        if !block.is_empty() {
            return block;
        }
    }

    // Hard subset: clean has no native compact line other than the build result.
    quiet_success_or_verbatim(output)
}

/// Filter `mvn checkstyle:check` output:
/// - strip ANSI codes, mvn/JVM/os-detection startup noise
/// - strip Maven model problem WARNING block (10 stock lines)
/// - strip `[INFO] Scanning / Building / ---…---` separators
/// - keep violation lines, rewritten compactly:
///   `  path:line:col [RuleName] message`
/// - keep `There are N errors reported by Checkstyle` and
///   `You have N Checkstyle violations` summaries
/// - keep `BUILD SUCCESS` / `BUILD FAILURE` and `Total time`
/// - strip trailing Help-link boilerplate
fn filter_mvn_checkstyle(output: &str) -> String {
    if is_untaggable_daemon_reactor(output) {
        return output.to_string();
    }
    let clean = strip_ansi(output);
    let mut result: Vec<String> = Vec::new();
    // Violation bookkeeping for the cap: how many were rendered, where the
    // elision line belongs, and which rules were dropped.
    let mut violations_seen = 0usize;
    let mut violation_end = 0usize;
    let mut elided_rules: Vec<(String, usize)> = Vec::new();
    // Checkstyle prints its summary once per reactor module, so a green
    // 7-module build renders as seven byte-identical `You have 0 Checkstyle
    // violations.` lines. Keep the first, count the rest.
    // Entries are (line, index in `result`, repeats seen after the first).
    let mut summary_repeats: Vec<(String, usize, usize)> = Vec::new();
    // `-X` debug blocks and `[WARNING]` headers spill untagged continuation
    // lines (repository listings, mojo config dumps, transfer-failure stack
    // traces) — swallow those until the next `[INFO]`/`[ERROR]` line. The
    // headers themselves are already dropped, so their context goes with
    // them. Violation lines are matched before the swallow, so audit output
    // is never at risk.
    let mut swallow_untagged = false;

    for raw in clean.lines() {
        let tagged = raw.trim_start();
        if tagged.starts_with(DEBUG_TAG) || tagged.starts_with(WARNING_TAG) {
            swallow_untagged = true;
        } else if tagged.starts_with(INFO_TAG) || tagged.starts_with(ERROR_TAG) {
            swallow_untagged = false;
        }

        // Drop cross-cutting startup noise first
        if is_mvn_startup_noise(raw) {
            continue;
        }

        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        // Drop raw (unprefixed) Checkstyle audit-tool boilerplate — Checkstyle's
        // AuditListener writes these directly to stdout, bypassing the Maven
        // logger, so they carry no `[INFO]` tag for the noise filter above.
        if line == "Starting audit..." || line == "Audit done." {
            continue;
        }

        // Violations: rewrite compactly
        if let Some(caps) = CHECKSTYLE_VIOLATION_RE.captures(line) {
            let path = &caps[1];
            let lineno = &caps[2];
            let col = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let rule = &caps[4];
            let msg = &caps[5];
            violations_seen += 1;
            if violations_seen > MAX_CHECKSTYLE_VIOLATIONS {
                tally_elided_rule(&mut elided_rules, rule);
                continue;
            }
            let compact = if col.is_empty() {
                format!("  {}:{} [{}] {}", path, lineno, rule, msg)
            } else {
                format!("  {}:{}:{} [{}] {}", path, lineno, col, rule, msg)
            };
            result.push(compact);
            violation_end = result.len();
            continue;
        }

        // Violations in Checkstyle's other console format — already carry
        // Maven's `[ERROR]` prefix, so they are kept byte-for-byte.
        if let Some(caps) = CHECKSTYLE_PLAIN_VIOLATION_RE.captures(line) {
            violations_seen += 1;
            if violations_seen > MAX_CHECKSTYLE_VIOLATIONS {
                tally_elided_rule(&mut elided_rules, &caps[1]);
                continue;
            }
            result.push(line.to_string());
            violation_end = result.len();
            continue;
        }

        let stripped = strip_maven_prefix(line);

        // Drop Help-link boilerplate emitted after BUILD FAILURE.
        // `Failed to execute goal …` is exempt: for checkstyle it carries the
        // verdict (`You have N Checkstyle violations`), the same reason the
        // test/compile surfaces keep it. It ends in `-> [Help 1]`, so the
        // exemption has to come before the substring scan.
        if line.starts_with(ERROR_TAG)
            && !stripped.starts_with("Failed to execute goal")
            && CHECKSTYLE_HELP_BOILERPLATE
                .iter()
                .any(|p| stripped.contains(p))
        {
            continue;
        }

        // Keep [INFO] summary & result lines
        if line.starts_with(INFO_TAG) {
            if stripped.is_empty() {
                continue;
            }

            // Keep: N-errors / N-violations / BUILD SUCCESS|FAILURE.
            // Total time is deliberately NOT kept — fidelity decision
            // (2026-07-09, deferred from Task 4 per its own report): "no
            // Total time anywhere" holds uniformly across every mvn surface,
            // matching the compile/clean subsets.
            if stripped.contains("Checkstyle violations")
                || stripped.contains("reported by Checkstyle")
                || stripped.contains("BUILD SUCCESS")
                || stripped.contains("BUILD FAILURE")
            {
                // Keep the `[INFO]` tag verbatim — retained lines stay a
                // prefix-preserving subset of Maven's own output. Only
                // byte-identical repeats collapse, so a module that really
                // reported violations still says so on its own line.
                if let Some(entry) = summary_repeats.iter_mut().find(|(l, _, _)| l == line) {
                    entry.2 += 1;
                    continue;
                }
                summary_repeats.push((line.to_string(), result.len(), 0));
                result.push(line.to_string());
                continue;
            }

            // Drop everything else: Scanning, Building, separators, plugin
            // banners, `from pom.xml`, `Finished at:`, etc. These match
            // `is_maven_boilerplate` or known noise words.
            continue;
        }

        // Strip Maven model WARNING block (empty and boilerplate WARNINGs)
        if line.starts_with(WARNING_TAG) {
            continue;
        }

        // Bare `[ERROR]` continuation (e.g., blank separator between help blocks)
        if line == ERROR_TAG {
            continue;
        }

        // Untagged continuation of a dropped `[DEBUG]`/`[WARNING]` block —
        // noise, not signal.
        if swallow_untagged {
            continue;
        }

        // Anything else (e.g., unexpected bare errors not matching the rule
        // regex) — keep, in the spirit of the fallback principle.
        result.push(line.to_string());
    }

    // Both elisions are positional, so collect them and insert back-to-front —
    // an earlier insert would shift every later index.
    let mut markers: Vec<(usize, String)> = Vec::new();
    if !elided_rules.is_empty() {
        let dropped: usize = elided_rules.iter().map(|(_, n)| n).sum();
        let by_rule = elided_rules
            .iter()
            .map(|(rule, n)| format!("{rule} x{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        markers.push((
            violation_end,
            format!("[ERROR]   ... +{dropped} more Checkstyle violations ({by_rule})"),
        ));
    }
    for (_, idx, repeats) in &summary_repeats {
        if *repeats == 0 {
            continue;
        }
        let plural = if *repeats == 1 { "" } else { "s" };
        markers.push((
            idx + 1,
            format!("[INFO]   ... +{repeats} identical line{plural} omitted"),
        ));
    }
    markers.sort_by_key(|m| std::cmp::Reverse(m.0));
    for (idx, marker) in markers {
        result.insert(idx, marker);
    }

    if result.is_empty() {
        return "[INFO] BUILD SUCCESS".to_string();
    }

    result.join("\n")
}

/// Count one elided violation against its rule, keeping first-seen order so
/// the summary reads in the order Checkstyle reported them.
fn tally_elided_rule(tally: &mut Vec<(String, usize)>, rule: &str) {
    match tally.iter_mut().find(|(r, _)| r == rule) {
        Some((_, n)) => *n += 1,
        None => tally.push((rule.to_string(), 1)),
    }
}

// ---------------------------------------------------------------------------
// Line filter for mvn dependency:tree output
// ---------------------------------------------------------------------------

// Dependency goals emit their full filtered output inline. They used to spill
// past 200 kept lines into a tee digest file, but that only moved the cost:
// an agent that opened the digest paid for it at full price plus an extra
// turn, measurably worse than letting the host truncate. The host's own
// truncation is the backstop — and it now cuts a dense verbatim subset of
// Maven's own lines rather than download noise.

/// True for a tree glyph row after prefix strip: `+- x`, `\- x`, and their
/// `|  `/space-indented continuations at any depth.
fn dep_tree_is_tree_row(stripped: &str) -> bool {
    let rest = stripped.trim_start_matches(['|', ' ']);
    rest.starts_with("+- ") || rest.starts_with("\\- ")
}

/// True for a module root coordinate row after prefix strip:
/// `group:artifact:packaging:version[:classifier]` — a bare coordinate with
/// no whitespace, unlike every prose `[INFO]` line.
fn dep_tree_is_root_row(stripped: &str) -> bool {
    !stripped.is_empty()
        && !stripped.contains(char::is_whitespace)
        && stripped.matches(':').count() >= 3
}

/// Filter `mvn dependency:tree` output into a faithful, prefix-preserving
/// SUBSET of Maven's own lines — no invented grouping, no transitive
/// collapse, no stripped `(version managed from …)` annotations. Kept rows:
/// module root coordinates, tree glyph rows (`+- `, `\- `, `|  `
/// continuations), `[ERROR]` lines (capped at 20), and the
/// `BUILD SUCCESS`/`BUILD FAILURE` line — all verbatim, prefix intact.
/// Everything else (startup/download noise, reactor order/summary, Build
/// Time Profiler epilogue, `omitted for duplicate` repeats) is dropped as a
/// whole line; the tee log keeps the raw output.
///
/// Every kept row is emitted inline, however large the reactor — see the note
/// above on why the digest spill was removed.
fn filter_mvn_dep_tree(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut result: Vec<String> = Vec::new();
    let mut error_count = 0usize;

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with(ERROR_TAG) {
            let stripped = strip_maven_prefix(trimmed);
            if !stripped.is_empty() && error_count < 20 {
                result.push(trimmed.to_string());
                error_count += 1;
            }
            continue;
        }

        if !trimmed.starts_with(INFO_TAG) {
            // Bare (untagged) startup/JVM noise and `[WARNING]` chatter —
            // never a tree line.
            continue;
        }

        let stripped = strip_maven_prefix(trimmed);

        if stripped.contains("BUILD SUCCESS") || stripped.contains("BUILD FAILURE") {
            result.push(trimmed.to_string());
            continue;
        }

        if stripped.contains("omitted for duplicate") {
            continue;
        }

        if dep_tree_is_tree_row(stripped) || dep_tree_is_root_row(stripped) {
            result.push(trimmed.to_string());
        }
    }

    if result.is_empty() {
        return quiet_success_or_verbatim(output);
    }

    result.join("\n")
}

/// Returns true when `trimmed` (the un-prefix-stripped `[INFO]` line) looks
/// like a `dependency:list` resolved-file entry. Maven indents these with
/// extra leading spaces under the "The following files have been resolved:"
/// header (`[INFO]    group:artifact:type[:classifier]:version:scope[ ...]`),
/// unlike ordinary single-space `[INFO] message` lines — that structural
/// marker plus a loose colon-count shape check is enough to recognize a
/// resolved coordinate without re-parsing, re-formatting, or judging what a
/// "real" scope word is.
fn dep_list_is_resolved_entry(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(INFO_TAG) else {
        return false;
    };
    if !rest.starts_with("   ") {
        return false;
    }
    let body = rest.trim();
    let coord = body.split(" -- ").next().unwrap_or(body);
    let coord = coord.strip_suffix(" (optional)").unwrap_or(coord);
    if coord.is_empty() || coord.contains(char::is_whitespace) {
        return false;
    }
    // `group:artifact:type:version:scope` (4 colons) or
    // `group:artifact:type:classifier:version:scope` (5 colons).
    matches!(coord.matches(':').count(), 4 | 5)
}

/// Filter `mvn dependency:list` output into a faithful, prefix-preserving
/// SUBSET of Maven's own lines — no dedup across modules, no scope grouping,
/// no `N unique deps` count, no stripped packaging/JPMS notes. The resolved
/// header, every resolved coordinate line, `[ERROR]` lines (capped at 20),
/// and the `BUILD SUCCESS`/`BUILD FAILURE` line are kept verbatim (prefix
/// intact); everything else is dropped as a whole line.
///
/// Every kept line is emitted inline, however large the reactor — see the
/// note above on why the digest spill was removed.
fn filter_mvn_dep_list(output: &str) -> String {
    let clean = strip_ansi(output);
    let mut result: Vec<String> = Vec::new();
    let mut error_count = 0usize;

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with(ERROR_TAG) {
            let stripped = strip_maven_prefix(trimmed);
            if !stripped.is_empty() && error_count < 20 {
                result.push(trimmed.to_string());
                error_count += 1;
            }
            continue;
        }

        if trimmed.starts_with(WARNING_TAG) {
            continue;
        }

        if !trimmed.starts_with(INFO_TAG) {
            // Bare (untagged) startup/JVM noise — never a resolved entry.
            continue;
        }

        if is_maven_boilerplate(trimmed) {
            continue;
        }

        let stripped = strip_maven_prefix(trimmed);

        if stripped.contains("BUILD SUCCESS") || stripped.contains("BUILD FAILURE") {
            result.push(trimmed.to_string());
            continue;
        }

        if stripped.starts_with("The following files have been resolved") {
            result.push(trimmed.to_string());
            continue;
        }

        if dep_list_is_resolved_entry(trimmed) {
            result.push(trimmed.to_string());
        }
        // else: drop — Scanning/Building/Loaded/module-name-extraction/etc.
    }

    if result.is_empty() {
        return quiet_success_or_verbatim(output);
    }

    result.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::assert_takes_value_table;
    use crate::core::utils::count_tokens;

    pub(super) fn pkgs(s: &str) -> Vec<String> {
        vec![s.to_string()]
    }

    #[test]
    fn test_mvn_grammar_matches_its_table() {
        assert_takes_value_table(
            &MVN_GRAMMAR,
            &[(
                TokenKind::Long,
                &[
                    "activate-profiles",
                    "b",
                    "builder",
                    "color",
                    "D",
                    "define",
                    "emp",
                    "encrypt-master-password",
                    "encrypt-password",
                    "ep",
                    "f",
                    "file",
                    "global-settings",
                    "global-toolchains",
                    "gs",
                    "gt",
                    "l",
                    "log-file",
                    "P",
                    "pl",
                    "projects",
                    "resume-from",
                    "rf",
                    "s",
                    "settings",
                    "T",
                    "t",
                    "threads",
                    "toolchains",
                ],
                Some(ValueSpec::value()),
            )],
        );
    }

    #[test]
    fn test_test_counts_add() {
        let mut a = TestSummary {
            run: 10,
            failures: 1,
            errors: 2,
            skipped: 3,
        };
        let b = TestSummary {
            run: 100,
            failures: 20,
            errors: 30,
            skipped: 40,
        };
        a.add(&b);
        assert_eq!(a.run, 110);
        assert_eq!(a.failures, 21);
        assert_eq!(a.errors, 32);
        assert_eq!(a.skipped, 43);
    }

    // --- parse_goals ---

    #[test]
    fn test_parse_goals_detection() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();

        // Multiple goals + flags
        assert_eq!(
            parse_goals(&v("clean test-compile checkstyle:check -Dskip.npm -q")),
            vec!["clean", "test-compile", "checkstyle:check"]
        );
        // -pl takes a value: `core` is NOT a goal
        assert_eq!(parse_goals(&v("-pl core test")), vec!["test"]);
        // -rf takes a value that contains ':' — must not be mistaken for a plugin goal
        assert_eq!(parse_goals(&v("-rf :mod verify")), vec!["verify"]);
        // single goal + attached -D flag
        assert_eq!(parse_goals(&v("test -Dtest=Foo")), vec!["test"]);
        // leading flag before goals
        assert_eq!(
            parse_goals(&v("-q clean install")),
            vec!["clean", "install"]
        );
        // no goals
        assert_eq!(parse_goals(&v("-version")), Vec::<String>::new());
        // plugin:goal form
        assert_eq!(parse_goals(&v("dependency:tree")), vec!["dependency:tree"]);
    }

    // --- chain_runs_tests ---

    #[test]
    fn test_chain_runs_tests() {
        let g = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert!(!chain_runs_tests(&g("clean test-compile checkstyle:check")));
        assert!(!chain_runs_tests(&g("clean compile")));
        assert!(chain_runs_tests(&g("clean test")));
        assert!(chain_runs_tests(&g("clean verify")));
        assert!(chain_runs_tests(&g("clean install")));
        // plugin goal forms
        assert!(chain_runs_tests(&g("surefire:test")));
        assert!(chain_runs_tests(&g("failsafe:integration-test")));
    }

    #[test]
    fn test_reactor_compile_success_collapses() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_reactor_success.txt");
        let output = filter_mvn_compile(input);
        // Per-module SUCCESS lines must be collapsed; only BUILD SUCCESS
        // survives for an all-green reactor.
        assert!(output.contains("BUILD SUCCESS"), "got: {output}");
        assert!(!output.contains("edeal-common ....."), "got: {output}");
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(savings >= 90.0, "expected ≥90%, got {:.1}%", savings);
    }

    #[test]
    fn test_reactor_compile_fail_dedups_and_names_module() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_reactor_fail.txt");
        let output = filter_mvn_compile(input);
        // Each javac location must appear exactly once (inline; help-block copy deduped).
        assert_eq!(
            output.matches("UserService.java:[42,30]").count(),
            1,
            "error dedup broken: {output}"
        );
        // Failed module surfaced in compact reactor line.
        assert!(
            output.contains("FAILURE (edeal-webapp)"),
            "failed module missing from summary: {output}"
        );
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(savings >= 70.0, "expected ≥70%, got {:.1}%", savings);
    }

    // --- dependency:tree tests ---

    #[test]
    fn test_dep_tree_simple() {
        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_simple.txt");
        let output = filter_mvn_dep_tree(input);
        assert!(
            output.contains("[INFO] com.example:my-app:jar:1.0.0"),
            "should contain root artifact verbatim, got: {}",
            output
        );
        assert!(output.contains("slf4j-api"), "should contain direct dep");
        assert!(output.contains("guava"), "should contain guava");
        assert!(
            output.contains("[INFO]"),
            "[INFO] prefix must survive on kept lines — faithful native subset"
        );
        assert!(
            output.contains("[INFO] BUILD SUCCESS"),
            "BUILD SUCCESS is a native Maven line — keep it verbatim"
        );
        assert!(!output.contains("Scanning"), "should strip preamble");
    }

    #[test]
    fn test_dep_tree_conflicts() {
        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_conflicts.txt");
        let output = filter_mvn_dep_tree(input);
        assert!(
            output.contains("omitted for conflict with 2.18.3"),
            "should keep conflict info, got: {}",
            output
        );
        assert!(
            output.contains("[INFO] BUILD SUCCESS"),
            "BUILD SUCCESS is a native Maven line — keep it verbatim"
        );
    }

    #[test]
    fn test_dep_tree_beacon_strips_duplicates() {
        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_beacon.txt");
        let output = filter_mvn_dep_tree(input);
        assert!(
            !output.contains("omitted for duplicate"),
            "should strip all 'omitted for duplicate' lines"
        );
        assert!(
            output.contains("com.example:beacon"),
            "should contain root artifact"
        );
        assert!(
            output.contains("spring-boot-starter-web"),
            "should contain direct deps"
        );
    }

    #[test]
    fn test_dep_tree_beacon_keeps_version_managed_verbatim() {
        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_beacon.txt");
        let output = filter_mvn_dep_tree(input);
        assert!(
            output.contains("version managed from"),
            "'version managed' annotations are native Maven content — keep verbatim, do not strip"
        );
    }

    #[test]
    fn test_dep_tree_empty() {
        let output = filter_mvn_dep_tree("");
        assert_eq!(output, "[INFO] BUILD SUCCESS");
    }

    // --- Task 5 guard tests: faithful verbatim native subset ---

    #[test]
    fn dep_list_is_verbatim_native_subset() {
        // reuse the existing dep:list fixture the current tests include_str! (mvn_dependency_list_auth.txt)
        let input = include_str!("../../../tests/fixtures/mvn_dependency_list_auth.txt");
        let out = filter_mvn_dep_list(input);
        assert!(
            !out.contains("mvn dependency:list:"),
            "synthetic headline leaked:\n{out}"
        );
        assert!(
            !out.contains(" unique deps"),
            "invented count leaked:\n{out}"
        );
        // no invented per-scope group header like "compile (5):"
        assert!(
            !regex::Regex::new(
                r"(?m)^\[INFO\] (compile|test|provided|runtime|system|import) \(\d+\):"
            )
            .unwrap()
            .is_match(&out),
            "invented scope-group header leaked:\n{out}"
        );
        // native resolved lines survive WITH their [INFO] prefix and :scope suffix
        assert!(
            out.lines().any(|l| l.starts_with("[INFO]")
                && (l.ends_with(":compile") || l.ends_with(":test") || l.ends_with(":runtime"))),
            "native [INFO] resolved lines missing:\n{out}"
        );
    }

    #[test]
    fn dep_tree_empty_is_native_build_line() {
        assert_eq!(
            filter_mvn_dep_tree("[INFO] BUILD SUCCESS\n"),
            "[INFO] BUILD SUCCESS"
        );
    }

    #[test]
    fn dep_tree_keeps_transitive_lines_verbatim() {
        let input = "[INFO] com.example:root:jar:1.0\n[INFO] +- org.a:b:jar:2.0:compile\n[INFO] |  \\- org.c:d:jar:3.0:compile\n[INFO] BUILD SUCCESS\n";
        let out = filter_mvn_dep_tree(input);
        assert!(
            out.contains("[INFO] |  \\- org.c:d:jar:3.0:compile"),
            "transitive line must survive verbatim:\n{out}"
        );
        assert!(
            !out.contains("transitive)"),
            "must NOT collapse into an invented (N transitive) count:\n{out}"
        );
    }

    // --- dependency:tree, bare reactor-wide runs ---
    //
    // These used to spill past 200 kept lines into a tee digest file. That
    // traded an inline saving for a full-price `Read` of the digest plus an
    // extra turn: measured on this very fixture, an agent that opened the
    // digest paid ~8x what it would have paid by letting the host truncate
    // the raw output. Everything now stays inline; the host's own truncation
    // is the backstop, and it now truncates a dense verbatim tree instead of
    // Maven's download noise.

    #[test]
    fn dep_tree_reactor_keeps_full_tree_inline() {
        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_reactor_skiller.txt");
        let out = filter_mvn_dep_tree(input);

        assert!(
            out.contains("[INFO] com.example.skiller:data:jar:1.2-SNAPSHOT"),
            "module roots must stay inline:\n{out}"
        );
        assert!(
            out.contains("[INFO] +- org.postgresql:postgresql:jar:42.7.3:compile"),
            "depth-1 deps must stay inline"
        );
        assert!(
            out.contains("istack-commons-runtime"),
            "transitive rows must stay inline — no digest to hide them in"
        );
        assert!(
            out.contains("micrometer-commons"),
            "deep transitive rows must stay inline too"
        );
        assert!(out.contains("[INFO] BUILD SUCCESS"), "BUILD line must stay");

        // No digest reference may survive anywhere in the output.
        assert!(
            !out.contains("[full dependency tree:") && !out.contains("[see remaining:"),
            "dependency goals must not reference a digest file:\n{out}"
        );

        for noise in [
            "Reactor Build Order",
            "Reactor Summary",
            "Build Time Profiler",
            "ForkTime",
            "Project discovery time",
            "Total time:",
        ] {
            assert!(!out.contains(noise), "noise '{noise}' leaked:\n{out}");
        }
    }

    #[test]
    fn dep_tree_reactor_inline_snapshot() {
        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_reactor_skiller.txt");
        insta::assert_snapshot!(filter_mvn_dep_tree(input));
    }

    /// The documented dep:tree fidelity exception: a verbatim native subset
    /// cannot compress much. What it must never do is cost the agent MORE
    /// than not filtering at all — measured against what the host would
    /// actually have billed, not against the full raw output.
    #[test]
    fn dep_tree_reactor_never_costs_more_than_raw() {
        use crate::core::tracking::billable_tokens_with_limit;

        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_reactor_skiller.txt");
        let out = filter_mvn_dep_tree(input);

        const LIMIT: usize = 30_000;
        assert!(
            billable_tokens_with_limit(&out, LIMIT) <= billable_tokens_with_limit(input, LIMIT),
            "filtered dep:tree must never be billed more than raw"
        );

        // And within the billed window the filtered output must be strictly
        // denser: more actual dependency rows reach the model.
        let dep_rows = |text: &str| {
            text.chars()
                .take(LIMIT)
                .collect::<String>()
                .lines()
                .filter(|l| dep_tree_is_tree_row(strip_maven_prefix(l)))
                .count()
        };
        let (raw_rows, filtered_rows) = (dep_rows(input), dep_rows(&out));
        assert!(
            filtered_rows > raw_rows,
            "filtered window must be denser: {raw_rows} raw rows vs {filtered_rows} filtered"
        );
    }

    #[test]
    fn dep_tree_small_run_keeps_annotations_inline() {
        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_beacon.txt");
        let out = filter_mvn_dep_tree(input);
        assert!(
            out.contains("version managed from"),
            "small trees keep transitive annotations inline"
        );
    }

    #[test]
    fn dep_list_reactor_keeps_full_list_inline() {
        let input = include_str!("../../../tests/fixtures/mvn_dependency_list_auth.txt");
        let out = filter_mvn_dep_list(input);

        assert!(
            !out.contains("[see remaining:") && !out.contains("[full dependency"),
            "dependency:list must not reference a digest file:\n{out}"
        );
        assert!(
            out.lines().count() > DEP_LIST_PREVIOUS_INLINE_CAP,
            "the whole resolved list stays inline, past the old 200-line cap"
        );
        assert!(
            out.lines()
                .next_back()
                .is_some_and(|l| l.contains("BUILD SUCCESS")),
            "BUILD line still terminates the list"
        );
    }

    /// Guard against the old spill threshold creeping back in.
    const DEP_LIST_PREVIOUS_INLINE_CAP: usize = 201;

    // --- dependency:list ---

    #[test]
    fn test_dep_list_snapshot() {
        let input = include_str!("../../../tests/fixtures/mvn_dependency_list_auth.txt");
        let output = filter_mvn_dep_list(input);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn test_dep_list_keeps_resolved_lines_verbatim_no_grouping() {
        let input = include_str!("../../../tests/fixtures/mvn_dependency_list_auth.txt");
        let output = filter_mvn_dep_list(input);

        // No invented per-scope group headers (e.g. "[INFO] compile (5):") —
        // note real coordinate lines legitimately contain "compile (optional)"
        // as a substring, so this must be an anchored-line check, not a
        // blanket `contains`.
        let scope_header_re = regex::Regex::new(
            r"(?m)^\[INFO\] (compile|test|provided|runtime|system|import) \(\d+\):$",
        )
        .unwrap();
        assert!(
            !scope_header_re.is_match(&output),
            "must not invent a scope group header:\n{output}"
        );
        // Native resolved lines survive verbatim: full type:version:scope,
        // JPMS `-- module` note, and the `[INFO]` prefix all kept intact.
        assert!(
            output.contains(
                "[INFO]    ch.qos.logback:logback-classic:jar:1.5.34:compile -- module ch.qos.logback.classic"
            ),
            "native resolved line must survive verbatim:\n{output}"
        );
        assert!(
            output.contains("-- module"),
            "JPMS module note is native content — keep it"
        );
        assert!(
            output.contains(":jar:"),
            "default packaging token is native content — keep it"
        );
        assert!(
            output.contains("[INFO]"),
            "maven prefixes must survive on kept lines"
        );
        assert!(
            output.contains("[INFO] The following files have been resolved:"),
            "native resolved-files header must survive verbatim"
        );
    }

    #[test]
    fn test_dep_list_empty() {
        let output = filter_mvn_dep_list("");
        assert_eq!(output, "[INFO] BUILD SUCCESS");
    }

    /// Output with no Maven verdict in it — here the `mvn` launcher's own
    /// complaint, real run with a broken `JAVA_HOME`, exit 1 — used to be
    /// answered with an invented `[INFO] BUILD SUCCESS`. It goes through
    /// verbatim; only a truly silent run (`-q` success) keeps the success line.
    #[test]
    fn unrecognized_output_passes_through_instead_of_a_fabricated_success() {
        let raw = include_str!("../../../tests/fixtures/mvn_bad_java_home_raw.txt");
        type Filter = fn(&str) -> String;
        let filters: [(&str, Filter); 3] = [
            ("dependency:list", filter_mvn_dep_list),
            ("dependency:tree", filter_mvn_dep_tree),
            ("clean", filter_mvn_clean),
        ];
        for (goal, filter) in filters {
            assert_eq!(filter(raw), raw, "{goal}");
            assert_eq!(filter(""), "[INFO] BUILD SUCCESS", "{goal} under -q");
        }
    }

    #[test]
    fn test_dep_list_failure_keeps_errors() {
        let input = "[INFO] Scanning for projects...\n\
                     [ERROR] Failed to execute goal on project app: Could not resolve dependencies\n\
                     [INFO] BUILD FAILURE\n\
                     [INFO] Total time:  1.2 s\n";
        let output = filter_mvn_dep_list(input);
        assert!(output.contains("Could not resolve dependencies"));
        assert!(output.contains("BUILD FAILURE"));
    }

    #[test]
    fn test_dep_tree_ansi_codes_stripped() {
        let input = "\x1b[34;1m[INFO]\x1b[0m com.example:app:jar:1.0\n\
                      \x1b[34;1m[INFO]\x1b[0m +- org.junit:junit:jar:5.0:test\n\
                      \x1b[34;1m[INFO]\x1b[0m |  \\- org.hamcrest:hamcrest:jar:2.0:test\n\
                      \x1b[34;1m[INFO]\x1b[0m \\- com.google:guava:jar:33.0:compile";
        let output = filter_mvn_dep_tree(input);
        assert!(
            !output.contains("\x1b["),
            "output should not contain ANSI escape codes"
        );
        assert!(
            output.contains("com.example:app"),
            "should contain root artifact"
        );
        assert!(output.contains("junit"), "should contain direct dep");
        assert!(
            output.contains("hamcrest"),
            "transitive deps are kept verbatim now — no invented collapse"
        );
    }

    #[test]
    fn test_dep_tree_large_keeps_transitive_verbatim() {
        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_large.txt");
        let output = filter_mvn_dep_tree(input);

        // Should show root artifact, verbatim with its [INFO] prefix
        assert!(
            output.contains("[INFO] com.example.demo:webapp"),
            "should contain root artifact"
        );

        // Direct deps should be listed
        assert!(
            output.contains("spring-boot-starter-actuator"),
            "should contain direct dep"
        );

        // Transitive deps (depth 2+) are kept verbatim now — no invented
        // collapse into a "(N transitive)" count.
        assert!(
            output.contains("logback-classic"),
            "transitive dep logback-classic must survive verbatim"
        );
        assert!(
            output.contains("logback-core"),
            "transitive dep logback-core must survive verbatim"
        );
        assert!(
            !output.contains("transitive)"),
            "must not invent a (N transitive) collapse count"
        );

        // One `omitted for duplicate` entry in the fixture is dropped as a
        // whole-line redundant repeat; everything else survives, so the
        // output should be close to the input's tree-line count.
        let output_lines = output.lines().count();
        assert!(
            output_lines > 100,
            "verbatim tree should keep the vast majority of tree lines, got {}",
            output_lines
        );
    }

    #[test]
    fn snapshot_dep_tree_beacon() {
        let input = include_str!("../../../tests/fixtures/mvn_dep_tree_beacon.txt");
        let output = filter_mvn_dep_tree(input);
        insta::assert_snapshot!(output);
    }

    // --- compile filter tests (auth project: jOOQ + typescript-generator + React) ---

    #[test]
    fn test_filter_compile_auth() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_auth.txt");
        let output = filter_mvn_compile(input);

        // Must preserve critical lines
        assert!(
            output.contains("BUILD SUCCESS"),
            "should keep BUILD SUCCESS, got: {}",
            output
        );
        assert!(
            !output.contains("Total time:"),
            "Total time must be dropped:\n{output}"
        );

        // Must strip plugin noise
        assert!(!output.contains("[stdout]"), "should strip [stdout] lines");
        assert!(
            !output.contains("Generating table"),
            "should strip jOOQ codegen"
        );
        assert!(
            !output.contains("Generating record"),
            "should strip jOOQ record gen"
        );
        assert!(
            !output.contains("Generating routine"),
            "should strip jOOQ routine gen"
        );
        assert!(
            !output.contains("Missing name"),
            "should strip jOOQ warnings"
        );
        assert!(
            !output.contains("kB  build/static"),
            "should strip bundle sizes"
        );
        assert!(
            !output.contains("The project was built"),
            "should strip CRA messages"
        );
        assert!(!output.contains("npm fund"), "should strip npm messages");
        assert!(
            !output.contains("Server Version:"),
            "should strip Docker bare text"
        );
        assert!(
            !output.contains("Parsing"),
            "should strip typescript-generator parsing lines"
        );
        assert!(
            !output.contains("Loading class"),
            "should strip typescript-generator loading lines"
        );
    }

    #[test]
    fn test_compile_quiet_liquibase_jul_flood() {
        // Real `mvn -q compile` from the map repo: -q strips the
        // `[INFO] --- plugin ---` markers, so the noisy-segment suppression
        // never engages and ~1900 JUL-format `INFO:` liquibase lines used to
        // stream through untouched (148KB on a BUILD SUCCESS).
        let input = include_str!("../../../tests/fixtures/mvn_compile_quiet_liquibase_jul_raw.txt");
        let output = filter_mvn_compile(input);

        assert!(
            output.contains("BUILD SUCCESS"),
            "should keep BUILD SUCCESS, got:\n{output}"
        );
        assert!(
            !output.lines().any(|l| l.trim_start().starts_with("INFO: ")),
            "JUL INFO: plugin log lines must be dropped, got:\n{output}"
        );
        assert!(
            !output
                .lines()
                .any(|l| l.trim_start().starts_with("WARNING: ")),
            "JUL/JVM WARNING: lines must be dropped, got:\n{output}"
        );
    }

    /// Real `mvn test-compile` from auth (`-q` stripped, as `rtk mvn` runs it).
    /// Liquibase runs inside testcontainers-jooq-codegen, a noisy segment cut
    /// down to error-ish lines — and 22 of its records passed as error-ish on
    /// every auth build between 2026-10-03 and 10-06, 2.6k of a 3.5k render:
    /// the keyword sat in a changelog file name (`…-failed-plugins.yaml`,
    /// `…-error-page-…`) or in Liquibase's `MARK_RAN` wording.
    #[test]
    fn test_compile_liquibase_changeset_records_not_errorish() {
        let input = include_str!(
            "../../../tests/fixtures/mvn_test_compile_liquibase_changeset_records_raw.txt"
        );
        let output = filter_mvn_compile(input);

        for chatter in [
            "Reading resource:",
            "Marking ChangeSet",
            "Not precondition failed",
            "ran successfully in",
        ] {
            assert!(
                !output.contains(chatter),
                "Liquibase `{chatter}` record must be dropped, got:\n{output}"
            );
        }
        assert!(output.contains("BUILD SUCCESS"), "{output}");
        assert!(output.len() < 300, "got {} chars:\n{output}", output.len());
    }

    /// Real `compiler:testCompile` with main classes gone from `target/classes`
    /// while javac still had them listed — what a second build or an IDE
    /// cleaning the same directory leaves. Every reference becomes a 4-line
    /// `cannot access` / `bad class file` / `NoSuchFileException` / `Please
    /// remove` block: two map and auth renders of 2026-10-06 were ~28k each,
    /// the largest of the window, and Claude Code cut both to 10k.
    #[test]
    fn test_compile_bad_class_file_cascade_collapsed() {
        let input =
            include_str!("../../../tests/fixtures/mvn_test_compile_bad_class_files_raw.txt");
        let output = filter_mvn_compile(input);

        assert_eq!(
            output.matches("bad class file:").count(),
            1,
            "one block keeps the diagnosis verbatim, got:\n{output}"
        );
        assert!(
            output.contains("unable to access file: java.nio.file.NoSuchFileException"),
            "{output}"
        );
        assert!(
            output.contains("more cannot access"),
            "the rest are counted, got:\n{output}"
        );
        assert!(output.contains("BUILD FAILURE"), "{output}");
        assert!(output.contains("Failed to execute goal"), "{output}");
        assert!(output.len() < 3000, "got {} chars:\n{output}", output.len());
    }

    /// Real `verify` with `failOnWarning`: javac's only error is `warnings found
    /// and -Werror specified`, so the warnings are the diagnosis. A
    /// mattimplement render of 2026-10-06 kept `[INFO] 1 warning` and the error
    /// but not the warning, and the agent grepped the tee log for it.
    #[test]
    fn test_compile_werror_keeps_the_warnings_of_the_failed_file() {
        let input = include_str!("../../../tests/fixtures/mvn_verify_werror_raw_type_raw.txt");
        let output = filter_mvn_compile(input);

        assert!(
            output.contains("RunStateTest.java:[24,31] found raw type: java.util.List"),
            "the warning -Werror failed on must survive, got:\n{output}"
        );
        assert!(
            output.contains("missing type arguments for generic class java.util.List<E>"),
            "with its javac context line, got:\n{output}"
        );
        assert!(output.contains("RunStateTest.java:[24,56]"), "{output}");
        assert!(
            output.contains("warnings found and -Werror specified"),
            "{output}"
        );
        for (goal, rendered) in [
            ("test", filter_mvn_test(input)),
            ("verify", filter_mvn_test(input)),
        ] {
            assert!(
                rendered.contains("[24,31] found raw type: java.util.List"),
                "{goal} path, got:\n{rendered}"
            );
        }
    }

    #[test]
    fn test_compile_quiet_liquibase_jul_snapshot() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_quiet_liquibase_jul_raw.txt");
        insta::assert_snapshot!(filter_mvn_compile(input));
    }

    #[test]
    fn test_compile_success_output_capped() {
        // Safety net for the dropped `| tail -N` rewrite: even when an
        // unknown plugin floods lines the pattern lists don't recognize, a
        // BUILD SUCCESS run must not bill thousands of lines. Shape mimics
        // the real liquibase diagnostic that legitimately survives filtering.
        let flood: String = (0..500)
            .map(|i| {
                format!(
                    "db/changelog/db.changelog-master.yaml : Foreign Key \"FK{i}\" does not exist\n"
                )
            })
            .collect();
        let input = format!("[INFO] BUILD SUCCESS\n{flood}");
        let output = filter_mvn_compile(&input);

        assert!(
            output.lines().count() <= 60,
            "success output must be capped, got {} lines",
            output.lines().count()
        );
        assert!(
            output.contains("BUILD SUCCESS"),
            "BUILD SUCCESS must survive the cap, got:\n{output}"
        );
        assert!(
            output.contains("... +"),
            "elision line must report suppressed line count, got:\n{output}"
        );
    }

    /// Real 2026-09-25 skiller run: one misplaced JSpecify `@Nullable` stopped
    /// Lombok, and javac filled its 100-error budget with `cannot find symbol`
    /// for every `log` and generated getter — a ~26k-char render in which the
    /// agent tailed past the real error and grepped the tee log for it. Raw
    /// log of the same shape reproduced on Lombok 1.18.42 / JDK 26.
    #[test]
    fn test_compile_failure_collapses_a_missing_symbol_cascade() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_lombok_cascade_raw.txt");
        let output = filter_mvn_compile(input);

        // The three root errors sit in one file: the first verbatim, the
        // others as positions.
        assert_eq!(
            output.matches("is not expected here").count(),
            1,
            "{output}"
        );
        assert!(
            output.contains("FlowYaml.java:[7,40] type annotation @org.jspecify.annotations.Nullable is not expected here"),
            "every root error must survive:\n{output}"
        );
        assert!(
            output.contains("[ERROR]   ... +2 more at [9,40] [11,39]"),
            "{output}"
        );
        assert!(
            output.contains("(to annotate a qualified type, write"),
            "javac's fix hint for the root error must survive:\n{output}"
        );
        // Two of the three kept occurrences share Service00.java.
        assert_eq!(
            output.matches("symbol:   variable log").count(),
            2,
            "{output}"
        );
        assert!(
            output.contains("[ERROR]   ... +1 more at [17,17]"),
            "{output}"
        );
        assert_eq!(
            output.matches("symbol:   method getName()").count(),
            3,
            "{output}"
        );
        assert!(
            output
                .contains("[ERROR]   ... +62 more cannot find symbol: variable log (in 32 files)"),
            "the cascade must be counted, not dropped silently:\n{output}"
        );
        assert!(
            output.contains(
                "[ERROR]   ... +29 more cannot find symbol: method getName() (in 29 files)"
            ),
            "{output}"
        );
        assert!(output.contains("BUILD FAILURE"), "{output}");
        assert!(
            output
                .contains("Failed to execute goal org.apache.maven.plugins:maven-compiler-plugin"),
            "{output}"
        );
        assert!(
            output.len() < 5_000,
            "cascade must not dominate the render ({} chars):\n{output}",
            output.len()
        );
    }

    /// Without a root error there is no cascade to read past: a renamed method
    /// missing at twelve call sites is twelve places to fix, all of them kept.
    #[test]
    fn test_compile_failure_keeps_every_missing_symbol_without_a_root_error() {
        let errors: String = (0..12)
            .map(|i| {
                format!(
                    "[ERROR] /src/Foo{i}.java:[{i},5] cannot find symbol\n  \
                     symbol:   method oldName()\n  location: class Foo{i}\n"
                )
            })
            .collect();
        let input = format!("[ERROR] COMPILATION ERROR : \n{errors}[INFO] BUILD FAILURE\n");
        let output = filter_mvn_compile(&input);

        assert_eq!(
            output.matches("symbol:   method oldName()").count(),
            12,
            "{output}"
        );
        assert!(!output.contains("more cannot find symbol"), "{output}");
    }

    /// Real map/workspace-manager runs (09-14, 09-21, 09-28): Lombok stopped
    /// behind a missing jOOQ table, and besides `log` and getters every
    /// `@RequiredArgsConstructor` call site failed with `required: no
    /// arguments` — ~18k chars, all three middle-cut by the host at 10k.
    /// Raw log of the same shape reproduced on Lombok 1.18.42 / JDK 26.
    #[test]
    fn test_compile_failure_collapses_a_no_arg_constructor_cascade() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_lombok_ctor_cascade_raw.txt");
        let output = filter_mvn_compile(input);

        assert!(
            output.contains("symbol:   static PERSON_PERMISSION"),
            "the error that stopped Lombok must survive:\n{output}"
        );
        assert_eq!(
            output.matches("invalid method reference").count(),
            3,
            "{output}"
        );
        assert_eq!(
            output
                .matches("constructor SecurityUserBuilder in class com.example.fixture.SecurityUserBuilder cannot be applied to given types;")
                .count(),
            3,
            "{output}"
        );
        assert!(
            output.contains(
                "[ERROR]   ... +15 more constructor SecurityUserBuilder in class com.example.fixture.SecurityUserBuilder cannot be applied to given types (in 15 files)"
            ),
            "the cascade must be counted, not dropped silently:\n{output}"
        );
        assert!(
            output
                .contains("[ERROR]   ... +15 more cannot find symbol: variable log (in 15 files)"),
            "{output}"
        );
        assert!(output.contains("BUILD FAILURE"), "{output}");
        // 12.7k before, past the host's 10k middle cut.
        assert!(
            output.len() < 6_000,
            "cascade must not dominate the render ({} chars):\n{output}",
            output.len()
        );
    }

    /// Real map runs (09-29): one jOOQ `set(Field<?>, Object)` made javac list
    /// every overload of `UpdateSetStep`/`UpdateSetFirstStep` — `Row1..Row22`
    /// twice over, ~21k chars for one error, middle-cut by the host at 10k.
    /// Raw log reproduced on jOOQ 3.20.9 / maven-compiler-plugin 3.16.0.
    #[test]
    fn test_compile_failure_collapses_overload_candidates() {
        let input =
            include_str!("../../../tests/fixtures/mvn_compile_jooq_overload_candidates_raw.txt");
        for (path, output) in [
            ("compile", filter_mvn_compile(input)),
            ("test", filter_mvn_test(input)),
            ("piped", filter_mvn_piped(input)),
        ] {
            for needle in [
                "[21,35] no suitable method found for set(org.jooq.Field<capture#1 of ?>,java.lang.Object)",
                "[25,39] no suitable method found for set(org.jooq.Field<com.example.purge.PurgeStepExecutor.KeyType>,java.lang.String)",
                // The first candidate carries the type the call was meant for.
                "equality constraints: com.example.purge.PurgeStepExecutor.KeyType",
                "lower bounds: java.lang.String)",
                "method org.jooq.UpdateSetStep.<T>set(org.jooq.Field<T>,T) is not applicable",
            ] {
                assert!(
                    output.contains(needle),
                    "{path}: lost `{needle}`:\n{output}"
                );
            }
            assert!(
                output.contains("... +47 more candidates not applicable"),
                "{path}: the dropped candidates must be counted:\n{output}"
            );
            assert!(
                output.contains("... +2 more candidates not applicable"),
                "{path}: {output}"
            );
            assert!(!output.contains("Row22"), "{path}: {output}");
            assert!(output.contains("BUILD FAILURE"), "{path}: {output}");
            // ~16k before, past the host's 10k middle cut.
            assert!(
                output.len() < 3_000,
                "{path}: candidates must not dominate the render ({} chars):\n{output}",
                output.len()
            );
        }
    }

    /// A constructor whose parameters were removed on purpose fails at every
    /// call site with `required: no arguments` too — without a root error each
    /// of them is a place to fix, all kept.
    #[test]
    fn test_compile_failure_keeps_every_no_arg_constructor_mismatch_without_a_root_error() {
        let errors: String = (0..12)
            .map(|i| {
                format!(
                    "[ERROR] /src/Foo{i}.java:[{i},5] constructor Bar in class Bar cannot be applied to given types;\n  \
                     required: no arguments\n  found:    int\n  \
                     reason: actual and formal argument lists differ in length\n"
                )
            })
            .collect();
        let input = format!("[ERROR] COMPILATION ERROR : \n{errors}[INFO] BUILD FAILURE\n");
        let output = filter_mvn_compile(&input);

        assert_eq!(
            output.matches("required: no arguments").count(),
            12,
            "{output}"
        );
        assert!(!output.contains("more constructor"), "{output}");
    }

    /// Real toolkit runs (10-03): a TDD red step referencing a class not yet
    /// written repeated one `cannot find symbol` 22 times in one test file
    /// (6k chars), and a new varargs overload made 18 call sites `ambiguous`
    /// with the same two-method body under each (7.5k). Raw log of the same
    /// shape reproduced on maven-compiler-plugin 3.11.0 / JDK 26.
    #[test]
    fn test_compile_failure_groups_an_error_repeated_in_one_file() {
        let input =
            include_str!("../../../tests/fixtures/mvn_test_compile_repeated_errors_raw.txt");
        for (path, output) in [
            ("compile", filter_mvn_compile(input)),
            ("test", filter_mvn_test(input)),
            ("piped", filter_mvn_piped(input)),
        ] {
            for needle in [
                "ConsentScopesTest.java:[8,30] cannot find symbol",
                "[ERROR]   ... +2 more at [13,30] [18,30]",
                "ConsentScopesTest.java:[23,29] package ConsentScopes does not exist",
                "[ERROR]   ... +2 more at [27,29] [31,29]",
                "JwtFilterTest.java:[14,24] reference to scopedToken is ambiguous",
                // Every place to fix survives, as a position.
                "[ERROR]   ... +4 more at [19,24] [24,24] [29,24] [34,39]",
                "BUILD FAILURE",
            ] {
                assert!(
                    output.contains(needle),
                    "{path}: lost `{needle}`:\n{output}"
                );
            }
            // The piped path drops the `Compilation failure` pointer once the
            // errors are rendered; the others keep Maven's line.
            if path != "piped" {
                assert!(
                    output.contains(
                        "Failed to execute goal org.apache.maven.plugins:maven-compiler-plugin"
                    ),
                    "{path}: {output}"
                );
            }
            // Maven's post-footer copies are deduped against the grouped positions.
            assert_eq!(output.matches("[19,24]").count(), 1, "{path}: {output}");
            assert_eq!(
                output.matches("symbol:   variable ConsentScopes").count(),
                1,
                "{path}: {output}"
            );
            assert_eq!(
                output.matches("both method scopedToken").count(),
                1,
                "{path}: {output}"
            );
            // 3.6k before.
            assert!(
                output.len() < 1_800,
                "{path}: repeats must not dominate the render ({} chars):\n{output}",
                output.len()
            );
        }
    }

    /// The same error in two files is two places with their own context —
    /// grouping stays inside one file.
    #[test]
    fn test_compile_failure_keeps_a_repeated_error_per_file() {
        let input = "[ERROR] COMPILATION ERROR : \n\
            [ERROR] /src/A.java:[3,5] cannot find symbol\n  symbol:   class Gone\n  location: class A\n\
            [ERROR] /src/B.java:[3,5] cannot find symbol\n  symbol:   class Gone\n  location: class A\n\
            [INFO] BUILD FAILURE\n";
        let output = filter_mvn_compile(input);

        assert_eq!(
            output.matches("symbol:   class Gone").count(),
            2,
            "{output}"
        );
        assert!(!output.contains("more at"), "{output}");
    }

    /// Real skiller runs (10-03) compile through `forceLegacyJavacApi`, which
    /// reports an error on a Lombok-generated member as `File.java:[18] error:`
    /// with no column. The `[line,col]` dedup missed that shape, so Maven's
    /// post-footer copy came back with its `symbol:`/`location:` lines.
    /// Raw log reproduced on maven-compiler-plugin 3.14.0 / Lombok 1.18.42.
    #[test]
    fn test_compile_failure_dedups_a_legacy_javac_error_without_a_column() {
        let input =
            include_str!("../../../tests/fixtures/mvn_compile_legacy_javac_no_column_raw.txt");
        let output = filter_mvn_compile(input);

        assert_eq!(
            output
                .matches("InvitationRecoveryTools.java:[7] error:")
                .count(),
            0,
            "the no-column copy groups under its first occurrence:\n{output}"
        );
        for needle in [
            "InvitationRecoveryTools.java:[10,18] error: cannot find symbol",
            "[ERROR]   ... +1 more at [7]",
            "InvitationRecoveryTools.java:[12,11] error: cannot find symbol",
            "[ERROR]   ... +2 more at [16,11] [20,11]",
            "[ERROR]   ... +1 more at [4,38]",
            "BUILD FAILURE",
        ] {
            assert!(output.contains(needle), "lost `{needle}`:\n{output}");
        }
        assert_eq!(
            output
                .matches("symbol:   class InvitationRecoveryService")
                .count(),
            1,
            "{output}"
        );
    }

    /// Live smoke 10-03: `cd toolkit && rtk mvn test` kept the caller's JDK 26;
    /// the enforcer's `RequireJavaVersion` rule runs with `fail=false`, so its
    /// verdict is a `[WARNING]`, and Lombok 1.18.36 on that JDK generated no
    /// `log` — 58 `cannot find symbol`. The warning naming the cause was the
    /// one line dropped. Real raw log.
    #[test]
    fn test_compile_failure_keeps_a_failed_enforcer_rule_warning() {
        let input = include_str!(
            "../../../tests/fixtures/mvn_compile_enforcer_java_version_warning_raw.txt"
        );
        for (path, output) in [
            ("compile", filter_mvn_compile(input)),
            ("test", filter_mvn_test(input)),
            ("piped", filter_mvn_piped(input)),
        ] {
            for needle in [
                "[WARNING] Rule 0: org.apache.maven.enforcer.rules.version.RequireJavaVersion failed with message:",
                "Java 17 is required to build this project.",
                "Please install Java 17 or set JAVA_HOME to point to JDK 17.",
                "symbol:   variable log",
                "BUILD FAILURE",
            ] {
                assert!(
                    output.contains(needle),
                    "{path}: lost `{needle}`:\n{output}"
                );
            }
        }
    }

    /// On a green build the same warning is not a cause of anything.
    #[test]
    fn test_compile_success_drops_a_failed_enforcer_rule_warning() {
        let input = "[INFO] --- enforcer:3.4.1:enforce (enforce-java) @ toolkit ---\n\
            [WARNING] Rule 0: org.apache.maven.enforcer.rules.version.RequireJavaVersion failed with message:\n\
            Java 17 is required to build this project.\n\
            [INFO] BUILD SUCCESS\n";
        let output = filter_mvn_compile(input);

        assert!(!output.contains("RequireJavaVersion"), "{output}");
        assert!(!output.contains("Java 17 is required"), "{output}");
    }

    /// Usage review 2026-12-14: `./mvnw -q process-classes` failed in
    /// typescript-generator with `Multiple classes are mapped to the same
    /// name`; the plugin's own unprefixed `Warning: … Conflicting classes:
    /// [...]`, the only line naming the classes, was dropped with the 180
    /// `Parsing '…'` lines around it, and the agent grepped the tee log for
    /// it. Real raw log, sanitized.
    #[test]
    fn test_compile_failure_keeps_the_failing_plugins_own_warning() {
        let input = include_str!(
            "../../../tests/fixtures/mvn_process_classes_plugin_warning_cause_raw.txt"
        );
        for (path, output) in [
            ("compile", filter_mvn_compile(input)),
            ("test", filter_mvn_test(input)),
            ("piped", filter_mvn_piped(input)),
        ] {
            for needle in [
                "Warning: Multiple classes are mapped to 'Type' name. Conflicting classes: [interface jakarta.persistence.metamodel.Type, interface java.lang.reflect.Type]",
                "Multiple classes are mapped to the same name.",
                "BUILD FAILURE",
            ] {
                assert!(
                    output.contains(needle),
                    "{path}: lost `{needle}`:\n{output}"
                );
            }
            assert!(!output.contains("Parsing '"), "{path}:\n{output}");
            assert!(!output.contains("sun.misc.Unsafe"), "{path}:\n{output}");
        }
    }

    /// The same plugin warning on a green build is not a cause; nor is a
    /// warning in a segment that did not fail.
    #[test]
    fn test_compile_drops_a_plugin_warning_outside_the_failing_segment() {
        let green = "[INFO] --- typescript-generator:4.1.1:generate (gen) @ app ---\n\
            Warning: Multiple classes are mapped to 'Type' name.\n\
            [INFO] BUILD SUCCESS\n";
        assert!(!filter_mvn_compile(green).contains("Warning:"));

        let earlier = "[INFO] --- typescript-generator:4.1.1:generate (gen) @ app ---\n\
            Warning: Multiple classes are mapped to 'Type' name.\n\
            [INFO] --- exec:3.5.0:exec (bundle) @ app ---\n\
            npm error code E404\n\
            [INFO] BUILD FAILURE\n\
            [ERROR] Failed to execute goal org.codehaus.mojo:exec-maven-plugin:3.5.0:exec (bundle) on project app: Command execution failed.\n";
        let output = filter_mvn_compile(earlier);
        assert!(!output.contains("Warning:"), "{output}");
        assert!(output.contains("npm error code E404"), "{output}");
    }

    /// Checkstyle prints `File.java:[12]` without a column too; two rules on
    /// one line are two violations, not a duplicate.
    #[test]
    fn test_compile_dedup_keeps_two_checkstyle_rules_on_one_line() {
        let input = "[ERROR] /src/A.java:[12] (javadoc) MissingJavadocMethod: Missing a Javadoc comment.\n\
            [ERROR] /src/A.java:[12] (sizes) LineLength: Line is longer than 120 characters.\n\
            [INFO] BUILD FAILURE\n";
        let output = filter_mvn_compile(input);

        assert!(output.contains("MissingJavadocMethod"), "{output}");
        assert!(output.contains("LineLength"), "{output}");
    }

    #[test]
    fn test_compile_failure_output_not_capped_within_budget() {
        // On BUILD FAILURE every retained error line is signal, so the budget
        // is far more generous than the success cap — a realistic error block
        // must come through whole.
        let errors: String = (0..120)
            .map(|i| format!("[ERROR] /src/Foo{i}.java:[{i},5] cannot find symbol\n"))
            .collect();
        let input = format!("{errors}[INFO] BUILD FAILURE\n");
        let output = filter_mvn_compile(&input);

        assert!(
            output.lines().count() > 100,
            "failure output must keep all distinct errors, got {} lines:\n{output}",
            output.lines().count()
        );
        assert!(
            !output.contains("... +"),
            "no elision on failure:\n{output}"
        );
    }

    #[test]
    fn test_compile_failure_cap_re_emits_build_footer() {
        // `stream.rs` hands the filter `stdout ++ stderr`, so a stderr-heavy
        // run puts the build footer in the MIDDLE of the blob — past the head
        // cap and inside the host's truncated window. The verdict and its
        // cause must be re-emitted after the elision.
        let mut input = String::new();
        for i in 0..300 {
            input.push_str(&format!(
                "[ERROR] /src/Foo{i}.java:[{i},5] cannot find symbol\n"
            ));
        }
        input.push_str("[INFO] BUILD FAILURE\n");
        input.push_str(
            "[ERROR] Failed to execute goal org.codehaus.mojo:exec-maven-plugin:3.3.0:exec \
             (bundle-install) on project api: Command execution failed.\n",
        );
        for i in 0..50 {
            input.push_str(&format!(
                "[ERROR] /src/Bar{i}.java:[{i},5] cannot find symbol\n"
            ));
        }
        let output = filter_mvn_compile(&input);

        assert!(
            output.contains("... +"),
            "elision line must report suppressed line count, got:\n{output}"
        );
        let tail: Vec<&str> = output.lines().rev().take(3).collect();
        assert!(
            tail.iter().any(|l| l.contains("BUILD FAILURE")),
            "BUILD FAILURE must be re-emitted at the end, got tail:\n{tail:?}"
        );
        assert!(
            tail.iter().any(|l| l.contains("Failed to execute goal")),
            "the failure cause must be re-emitted at the end, got tail:\n{tail:?}"
        );
    }

    #[test]
    fn test_compile_quiet_springboot_logs_dropped() {
        // Real `./mvnw verify -q` from the api repo (2026-07-29): `-q` gates
        // the `T E S T S` marker, so the test filter falls back here — and the
        // application's Logback console lines have no Maven bracket, so they
        // used to stream through untouched. 7500/7500 billable tokens, and the
        // host's mid-blob truncation ate the `Failed to execute goal` cause.
        let input =
            include_str!("../../../tests/fixtures/mvn_verify_quiet_springboot_logs_raw.txt");
        let output = filter_mvn_compile(input);

        assert!(
            !output.lines().any(|l| LOGBACK_LOG_LINE_RE.is_match(l)),
            "Logback TRACE/DEBUG/INFO/WARN console lines must be dropped, got:\n{output}"
        );
        assert!(
            output.contains("BUILD FAILURE"),
            "the native verdict must survive, got:\n{output}"
        );
        assert!(
            output.contains("Failed to execute goal"),
            "the failure cause must survive, got:\n{output}"
        );
    }

    #[test]
    fn test_compile_quiet_contract_plugin_chatter_dropped() {
        // Real `./mvnw test -Dskip.npm -Dtest=… -q` from auth (2026-07-31
        // 10:29), lines copied verbatim out of what rtk actually rendered:
        // 16 lines / 1972 chars of spring-cloud-contract + Hibernate plugin
        // progress ahead of the 3-line compile error the agent was after —
        // 68% of that run. Same disease as the JUL and Logback cases: `-q`
        // suppresses the `[INFO] --- plugin ---` markers, so the noisy-segment
        // state never engages and plain `[INFO]` lines fall through to "keep".
        let input = include_str!("../../../tests/fixtures/mvn_test_quiet_contract_plugin_raw.txt");
        let output = filter_mvn_compile(input);

        for noise in [
            "Creating new stub [",
            "Creating new class file [",
            "Will use contracts provided",
            "Stub Server stubs mappings",
            "Hibernate compile-time tooling",
            "as base class for test classes",
        ] {
            assert!(
                !output.contains(noise),
                "plugin chatter {noise:?} must be dropped, got:\n{output}"
            );
        }
        assert!(
            output.contains("cannot find symbol"),
            "the compile error must survive, got:\n{output}"
        );
        assert!(
            output.contains("class InvitationActivationService"),
            "the unprefixed javac detail lines must survive, got:\n{output}"
        );
        assert!(
            output.contains("BUILD FAILURE") && output.contains("Failed to execute goal"),
            "the native verdict and cause must survive, got:\n{output}"
        );
    }

    #[test]
    fn test_compile_plugin_realm_dump_collapsed() {
        // Real auth `./mvnw test-compile -Dskip.npm -q` (2026-07-31): the
        // typescript-generator plugin aborted, and Plexus classworlds printed
        // its whole realm under `[ERROR]` — 70 lines listing every jar on the
        // plugin classpath. All of it sits below the single line that says
        // what broke, and it is `[ERROR]`-prefixed, so it sailed past the
        // compile filter untouched.
        let input =
            include_str!("../../../tests/fixtures/mvn_test_compile_plugin_realm_dump_raw.txt");
        let output = filter_mvn_compile(input);

        assert!(
            !output.contains("urls[") && !output.contains("classworlds"),
            "the realm dump must be gone, got:\n{output}"
        );
        assert!(
            output.contains("UnsupportedClassVersionError"),
            "the actual cause must survive, got:\n{output}"
        );
        assert!(
            output.contains("BUILD FAILURE"),
            "the native verdict must survive, got:\n{output}"
        );
        let savings = 100.0 - (output.len() as f64 / input.len() as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "expected >=60% savings, got {savings:.1}%:\n{output}"
        );
    }

    #[test]
    fn test_logback_error_level_kept() {
        // Only TRACE/DEBUG/INFO/WARN are noise — an app-level ERROR is the
        // failure signal. A correlation id like `[ERROR:…]` in a WARN line's
        // message body must NOT promote it.
        let input = "\
2026-07-29 10:19:14.426  WARN [ , ] --- [main] c.d.a.ExceptionController : [ERROR:08de5333] Unusual situation(code:404)
2026-07-29 10:19:15.001 ERROR [ , ] --- [main] c.d.a.Boom : context load failed
2026-07-29 10:19:15.002  INFO 12345 --- [main] c.d.a.Started : started in 3.1s
[INFO] BUILD FAILURE
";
        let output = filter_mvn_compile(input);

        assert!(
            output.contains("context load failed"),
            "ERROR-level app logs must be kept, got:\n{output}"
        );
        assert!(
            !output.contains("Unusual situation"),
            "a WARN line carrying an [ERROR:id] correlation id must still drop, got:\n{output}"
        );
        assert!(
            !output.contains("started in 3.1s"),
            "INFO without the tracing MDC field must drop too, got:\n{output}"
        );
    }

    #[test]
    fn test_compile_npm_codegen_snapshot() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_npm_codegen.txt");
        let output = filter_mvn_compile(input);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn test_compile_npm_codegen_collapses_noise() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_npm_codegen.txt");
        let output = filter_mvn_compile(input);

        assert!(
            !output.contains("npm warn deprecated"),
            "npm deprecation spam must be dropped"
        );
        assert!(
            !output.contains("build/static/js/"),
            "webpack bundle-size listing must be dropped"
        );
        assert!(
            !output.contains("Generating table"),
            "jooq per-table codegen lines must be dropped"
        );
        assert!(
            !output.contains("Missing name"),
            "jooq missing-name chatter must be dropped"
        );
        assert!(output.contains("BUILD SUCCESS"), "verdict must stay");
    }

    #[test]
    fn test_compile_map_liquibase_jooq_snapshot() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_map_liquibase_jooq.txt");
        let output = filter_mvn_compile(input);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn test_compile_map_drops_bare_stderr_noise() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_map_liquibase_jooq.txt");
        let output = filter_mvn_compile(input);

        assert!(
            !output.contains("Running Changeset:"),
            "bare liquibase changeset lines must be dropped"
        );
        assert!(
            !output.contains("@@@@"),
            "liquibase ASCII banner must be dropped"
        );
        assert!(
            !output.contains("(?i:TIMESTAMP"),
            "jooq forcedType regex echo must be dropped"
        );
        assert!(
            !output.contains("</includeExpression>"),
            "jooq forcedType XML echo must be dropped"
        );
        assert!(
            !output.contains("JsonSchemaGenerator"),
            "timestamped SLF4J codegen warnings must be dropped"
        );
        assert!(
            !output.contains("> redocly"),
            "bare npm script banner lines must be dropped"
        );
        assert!(output.contains("BUILD SUCCESS"), "verdict must stay");
    }

    #[test]
    fn test_compile_unknown_phase_one_liner() {
        // `mvn build compile` — "build" is not a Maven 3 phase. The
        // informative error line ends with "-> [Help 1]", which the
        // boilerplate filter used to swallow whole, leaving a bare
        // BUILD FAILURE with no reason. Keep the first sentence, drop the
        // 30-phase listing and Help boilerplate.
        let input = include_str!("../../../tests/fixtures/mvn_unknown_phase_raw.txt");
        let output = filter_mvn_compile(input);
        assert!(
            output.contains("Unknown lifecycle phase \"build\"."),
            "the reason must survive filtering, got:\n{}",
            output
        );
        assert!(
            !output.contains("Available lifecycle phases are"),
            "the 30-phase listing must be dropped, got:\n{}",
            output
        );
        assert!(output.contains("BUILD FAILURE"));
    }

    #[test]
    fn test_compile_unknown_phase_snapshot() {
        let input = include_str!("../../../tests/fixtures/mvn_unknown_phase_raw.txt");
        let output = filter_mvn_compile(input);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn test_compile_success_only() {
        let input = "[INFO] BUILD SUCCESS\n[INFO] Total time: 2.5 s\n";
        let output = filter_mvn_compile(input);
        assert!(output.contains("BUILD SUCCESS"));
        assert!(!output.contains("Total time:"));
    }

    #[test]
    fn test_compile_strips_stdout_lines() {
        let input = "[INFO] [stdout] Parsing 'com.example.Foo'\n\
                      [INFO] [stdout] Loading class java.lang.String\n\
                      [INFO] [stdout] Writing declarations to: /tmp/out.d.ts\n\
                      [INFO] BUILD SUCCESS\n\
                      [INFO] Total time: 1.0 s\n";
        let output = filter_mvn_compile(input);
        assert!(
            !output.contains("[stdout]"),
            "should strip all [stdout] lines"
        );
        assert!(output.contains("BUILD SUCCESS"));
    }

    #[test]
    fn test_compile_strips_codegen_config() {
        let input = "[INFO]   dialect                : POSTGRES_15\n\
                      [INFO]   generated              : false\n\
                      [INFO]   JPA                    : false\n\
                      [INFO] BUILD SUCCESS\n\
                      [INFO] Total time: 1.0 s\n";
        let output = filter_mvn_compile(input);
        assert!(!output.contains("dialect"), "should strip codegen config");
        assert!(!output.contains("JPA"), "should strip codegen config");
        assert!(output.contains("BUILD SUCCESS"));
    }

    #[test]
    fn test_compile_strips_bundle_sizes() {
        let input = "[INFO]   257.55 kB  build/static/js/main.js\n\
                      [INFO]   40.41 kB   build/static/js/962.chunk.js\n\
                      [INFO]   918 B      build/static/js/636.chunk.js\n\
                      [INFO] BUILD SUCCESS\n\
                      [INFO] Total time: 1.0 s\n";
        let output = filter_mvn_compile(input);
        assert!(!output.contains("kB"), "should strip bundle sizes");
        assert!(!output.contains("918 B"), "should strip small bundle sizes");
        assert!(output.contains("BUILD SUCCESS"));
    }

    #[test]
    fn test_compile_preserves_errors() {
        let input = "[INFO] Compiling 42 source files\n\
                      [ERROR] /src/Foo.java:[10,5] cannot find symbol\n\
                      [INFO] BUILD FAILURE\n\
                      [INFO] Total time: 1.0 s\n";
        let output = filter_mvn_compile(input);
        assert!(
            output.contains("[ERROR]"),
            "should preserve [ERROR] lines, got: {}",
            output
        );
        assert!(output.contains("cannot find symbol"));
        assert!(output.contains("BUILD FAILURE"));
    }

    #[test]
    fn snapshot_compile_auth() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_auth.txt");
        let output = filter_mvn_compile(input);
        insta::assert_snapshot!(output);
    }

    // --- clean filter tests ---

    #[test]
    fn test_filter_mvn_clean_real_fixture() {
        // Exact output shape covered by snapshot_clean_auth; here we guard the
        // core invariant: a single-module success collapses to exactly one line.
        let input = include_str!("../../../tests/fixtures/mvn_clean_auth.txt");
        let output = filter_mvn_clean(input);
        assert_eq!(
            output.lines().count(),
            1,
            "single-module clean should collapse to one line, got: {}",
            output
        );
    }

    #[test]
    fn test_filter_mvn_clean_no_deletions() {
        // First clean of a never-built project: no `Deleting` lines, but BUILD SUCCESS.
        // Hard subset: a passing clean run collapses to exactly the native build line.
        let input = "[INFO] Scanning for projects...\n\
                     [INFO] Building sample 1.0\n\
                     [INFO] BUILD SUCCESS\n\
                     [INFO] Total time:  0.523 s\n";
        let output = filter_mvn_clean(input);
        assert_eq!(output, "[INFO] BUILD SUCCESS");
    }

    #[test]
    fn test_filter_mvn_clean_multi_module() {
        // Hard subset: deletion count no longer surfaces — a passing clean run
        // collapses to exactly the native build line regardless of module count.
        let input = "[INFO] Deleting /repo/mod-a/target\n\
                     [INFO] Deleting /repo/mod-b/target\n\
                     [INFO] Deleting /repo/mod-c/target\n\
                     [INFO] BUILD SUCCESS\n\
                     [INFO] Total time:  2.101 s\n";
        let output = filter_mvn_clean(input);
        assert_eq!(output, "[INFO] BUILD SUCCESS");
    }

    #[test]
    fn test_filter_mvn_clean_build_failure_keeps_errors() {
        // `mvn clean compile` failing at compile — clean filter must still surface [ERROR] lines.
        let input = "[INFO] Deleting /repo/target\n\
                     [ERROR] COMPILATION ERROR\n\
                     [ERROR] /repo/src/main/java/Foo.java:[12,5] cannot find symbol\n\
                     [ERROR] symbol:   method bar()\n\
                     [INFO] BUILD FAILURE\n\
                     [INFO] Total time:  0.9 s\n";
        let output = filter_mvn_clean(input);
        assert!(output.starts_with("[INFO] BUILD FAILURE"));
        assert!(output.contains("COMPILATION ERROR"));
        assert!(output.contains("cannot find symbol"));
    }

    #[test]
    fn snapshot_clean_auth() {
        let input = include_str!("../../../tests/fixtures/mvn_clean_auth.txt");
        let output = filter_mvn_clean(input);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn clean_pass_is_native_build_line() {
        let out = filter_mvn_clean(
            "[INFO] Deleting /p/target\n[INFO] BUILD SUCCESS\n[INFO] Total time: 0.4 s\n",
        );
        assert_eq!(out, "[INFO] BUILD SUCCESS");
    }

    /// `mvn clean` that dies before the reactor prints `[ERROR]` lines but no
    /// `BUILD FAILURE`; the filter used to answer `BUILD SUCCESS` to it.
    #[test]
    fn clean_bootstrap_failure_reports_the_error_not_a_fabricated_success() {
        for (fixture, needle) in [
            (
                include_str!("../../../tests/fixtures/mvn_extension_resolution_failure_raw.txt"),
                "could not be resolved",
            ),
            (
                include_str!("../../../tests/fixtures/mvn_no_pom_raw.txt"),
                "there is no POM in this directory",
            ),
        ] {
            let out = filter_mvn_clean(fixture);
            assert!(!out.contains("BUILD SUCCESS"), "\n{out}");
            assert!(out.contains(needle), "lost {needle:?}:\n{out}");
        }
    }

    // --- goal routing (dispatch / route_goal) ---

    #[test]
    fn test_route_goal() {
        assert_eq!(route_goal("compile"), GoalRouting::Compile);
        assert_eq!(route_goal("process-classes"), GoalRouting::Compile);
        assert_eq!(route_goal("test-compile"), GoalRouting::Compile);
        assert_eq!(route_goal("checkstyle:check"), GoalRouting::Checkstyle);
        assert_eq!(route_goal("checkstyle"), GoalRouting::Checkstyle);
        // Test-output state-machine goals (surefire/failsafe + XML enrichment):
        assert_eq!(
            route_goal("test"),
            GoalRouting::TestsLike(TestLikeGoal::Test)
        );
        assert_eq!(
            route_goal("verify"),
            GoalRouting::TestsLike(TestLikeGoal::Verify)
        );
        // Lifecycle goals run the full test phase, so they share the same
        // test-output filter — each running its OWN goal name, not "verify":
        assert_eq!(
            route_goal("integration-test"),
            GoalRouting::TestsLike(TestLikeGoal::IntegrationTest)
        );
        assert_eq!(
            route_goal("package"),
            GoalRouting::TestsLike(TestLikeGoal::Package)
        );
        assert_eq!(
            route_goal("install"),
            GoalRouting::TestsLike(TestLikeGoal::Install)
        );
        assert_eq!(
            route_goal("deploy"),
            GoalRouting::TestsLike(TestLikeGoal::Deploy)
        );
        assert_eq!(route_goal("clean"), GoalRouting::Clean);
        assert_eq!(route_goal("dependency:tree"), GoalRouting::DepTree);
        assert_eq!(route_goal("dependency:list"), GoalRouting::DepList);
        // Direct plugin-goal invocations run the same test machinery, so they
        // share the test-output filter — invoked verbatim (plugin goal, not a
        // lifecycle phase):
        assert_eq!(
            route_goal("failsafe:integration-test"),
            GoalRouting::TestsLike(TestLikeGoal::FailsafeIntegrationTest)
        );
        assert_eq!(
            route_goal("failsafe:verify"),
            GoalRouting::TestsLike(TestLikeGoal::FailsafeVerify)
        );
        assert_eq!(
            route_goal("surefire:test"),
            GoalRouting::TestsLike(TestLikeGoal::SurefireTest)
        );
        // Still passthrough — no dedicated filter / long-running goals:
        assert_eq!(route_goal("spring-boot:run"), GoalRouting::Passthrough);
        assert_eq!(route_goal("quarkus:dev"), GoalRouting::Passthrough);
        assert_eq!(route_goal("compilee"), GoalRouting::Passthrough);
        assert_eq!(route_goal(""), GoalRouting::Passthrough);
    }

    #[test]
    fn test_testlikegoal_as_str() {
        assert_eq!(TestLikeGoal::Test.as_str(), "test");
        assert_eq!(TestLikeGoal::Verify.as_str(), "verify");
        assert_eq!(TestLikeGoal::IntegrationTest.as_str(), "integration-test");
        assert_eq!(TestLikeGoal::Package.as_str(), "package");
        assert_eq!(TestLikeGoal::Install.as_str(), "install");
        assert_eq!(TestLikeGoal::Deploy.as_str(), "deploy");
        assert_eq!(
            TestLikeGoal::FailsafeIntegrationTest.as_str(),
            "failsafe:integration-test"
        );
        assert_eq!(TestLikeGoal::FailsafeVerify.as_str(), "failsafe:verify");
        assert_eq!(TestLikeGoal::SurefireTest.as_str(), "surefire:test");
    }

    #[test]
    fn test_testlikegoal_tee_slugs_are_filesystem_safe() {
        // Tee labels become filenames — plugin goals must not leak ':' into them.
        assert_eq!(
            TestLikeGoal::FailsafeIntegrationTest.tee_slug(),
            "failsafe_integration-test"
        );
        assert_eq!(TestLikeGoal::FailsafeVerify.tee_slug(), "failsafe_verify");
        assert_eq!(TestLikeGoal::SurefireTest.tee_slug(), "surefire_test");
        assert_eq!(TestLikeGoal::Test.tee_slug(), "test");
    }

    #[test]
    fn test_compile_like_goals_have_sanitized_tee_slugs() {
        // tee_slug becomes part of a filesystem path (e.g. `mvnd_test_compile.log`),
        // so hyphens in Maven goal names must be rewritten to underscores.
        for (goal, slug) in COMPILE_LIKE_GOALS {
            assert!(
                !slug.contains('-'),
                "tee_slug for goal {goal:?} must not contain '-' (got {slug:?})"
            );
            assert!(
                !slug.contains(':'),
                "tee_slug for goal {goal:?} must not contain ':' (got {slug:?})"
            );
        }
    }

    // --- checkstyle filter tests ---

    #[test]
    fn checkstyle_debug_x_drops_debug_noise() {
        let input = include_str!("../../../tests/fixtures/mvn_checkstyle_debug_x_auth.txt");
        let output = filter_mvn_checkstyle(input);

        assert!(
            !output.contains("[DEBUG]"),
            "-X [DEBUG] lines must be dropped (tee log keeps raw):\n{}",
            &output[..output.len().min(2000)]
        );
        // Untagged continuation lines inside [DEBUG] blocks (repository
        // listings, mojo config dumps) must go with them.
        for noise in [
            "central (https://repo.maven.apache.org",
            "apache.snapshots (",
            "maven-default-http-blocker",
            "Command line:",
            "Terminal: ",
        ] {
            assert!(
                !output.contains(noise),
                "-X untagged debug noise '{noise}' leaked:\n{output}"
            );
        }
        // The real signal survives verbatim.
        assert!(
            output.contains("[INFO] You have 0 Checkstyle violations."),
            "violation summary must survive:\n{output}"
        );
        assert!(output.contains("BUILD SUCCESS"));

        let input_tokens = count_tokens(input);
        let output_tokens = count_tokens(&output);
        let savings = 100.0 - (output_tokens as f64 / input_tokens as f64 * 100.0);
        assert!(
            savings >= 95.0,
            "checkstyle -X: expected >=95% savings, got {:.1}% ({} -> {})",
            savings,
            input_tokens,
            output_tokens,
        );
        insta::assert_snapshot!(output);
    }

    #[test]
    fn test_filter_checkstyle_clean() {
        let input = include_str!("../../../tests/fixtures/mvn_checkstyle_clean.txt");
        let output = filter_mvn_checkstyle(input);

        // Keep success summary
        assert!(
            output.contains("0 Checkstyle violations"),
            "should keep violation-count summary, got: {}",
            output
        );
        assert!(
            output.contains("BUILD SUCCESS"),
            "should keep BUILD SUCCESS"
        );
        // Total time is dropped uniformly across every mvn surface.
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );

        // Strip ANSI escapes (fixture has them)
        assert!(!output.contains('\x1b'), "should strip ANSI escape codes");

        // Strip mvnd/maven 3.9+ startup noise
        assert!(
            !output.contains("auto-discovered prefixes"),
            "should strip 'Loaded N auto-discovered prefixes' lines"
        );
        assert!(
            !output.contains("Scanning for projects"),
            "should strip 'Scanning for projects'"
        );

        // Savings ≥60%
        let input_tokens = count_tokens(input);
        let output_tokens = count_tokens(&output);
        let savings = 100.0 - (output_tokens as f64 / input_tokens as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "mvn checkstyle clean: expected >=60% savings, got {:.1}% ({} -> {})\nOutput:\n{}",
            savings,
            input_tokens,
            output_tokens,
            output,
        );
    }

    #[test]
    fn test_filter_checkstyle_clean_native_warnings() {
        let input = include_str!("../../../tests/fixtures/mvn_checkstyle_clean_native.txt");
        let output = filter_mvn_checkstyle(input);

        assert!(output.contains("0 Checkstyle violations"));
        assert!(output.contains("BUILD SUCCESS"));

        // Strip JVM restricted-method / native-access warnings (non-prefixed WARNING:)
        assert!(
            !output.contains("sun.misc.Unsafe"),
            "should strip JVM native-access warnings"
        );
        assert!(
            !output.contains("native-access"),
            "should strip --enable-native-access hints"
        );

        // Strip os-maven-plugin detection lines
        assert!(
            !output.contains("os.detected"),
            "should strip [INFO] os.detected.* lines"
        );

        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "mvn checkstyle clean (native): expected >=60% savings, got {:.1}%",
            savings
        );
    }

    #[test]
    fn test_filter_checkstyle_drops_agent_and_final_field_warnings() {
        // Real leak observed 2026-07-30: Maven 4.0.0-rc-5 on Java 25 appends
        // final-field-mutation warnings after BUILD SUCCESS (stderr is
        // concatenated after stdout), and byte-buddy/Mockito dynamic-agent
        // warnings ride along on any goal that forks a test JVM. None of it
        // is actionable; it was appended verbatim to every auth run.
        let input = "\
[INFO] You have 0 Checkstyle violations.
[INFO] BUILD SUCCESS
WARNING: A Java agent has been loaded dynamically (/home/x/.m2/repository/net/bytebuddy/byte-buddy-agent/1.17.8/byte-buddy-agent-1.17.8.jar)
WARNING: If a serviceability tool is in use, please run with -XX:+EnableDynamicAgentLoading to hide this warning
WARNING: If a serviceability tool is not in use, please run with -Djdk.instrument.traceUsage for more information
WARNING: Dynamic loading of agents will be disallowed by default in a future release
Mockito is currently self-attaching to enable the inline-mock-maker. This will no longer work in future releases of the JDK. Please add Mockito as an agent to your build as described in Mockito's documentation: https://javadoc.io/doc/org.mockito/mockito-core/latest/org.mockito/org/mockito/Mockito.html#0.3
WARNING: Final field modelId in class org.apache.maven.api.model.InputSource has been mutated reflectively by class org.apache.maven.impl.model.DefaultModelBuilder$ModelBuilderSessionState in unnamed module @6dddd4d9 (file:/home/x/.m2/wrapper/dists/apache-maven-4.0.0-rc-5/1d86e591/lib/maven-impl-4.0.0-rc-5.jar)
WARNING: Use --enable-final-field-mutation=ALL-UNNAMED to avoid a warning
WARNING: Mutating final fields will be blocked in a future release unless final field mutation is enabled
";
        let output = filter_mvn_checkstyle(input);

        assert!(output.contains("0 Checkstyle violations"));
        assert!(output.contains("BUILD SUCCESS"));
        assert!(
            !output.contains("WARNING:"),
            "JVM/agent warnings leaked: {output}"
        );
        assert!(
            !output.contains("Mockito"),
            "Mockito self-attach banner leaked: {output}"
        );
    }

    #[test]
    fn test_should_keep_compile_line_drops_agent_warnings() {
        // Same noise family on the compile path (shared is_mvn_startup_noise).
        for line in [
            "WARNING: A Java agent has been loaded dynamically (/x/byte-buddy-agent-1.17.8.jar)",
            "WARNING: If a serviceability tool is in use, please run with -XX:+EnableDynamicAgentLoading to hide this warning",
            "WARNING: Dynamic loading of agents will be disallowed by default in a future release",
            "WARNING: Final field modelId in class org.apache.maven.api.model.InputSource has been mutated reflectively by class X",
            "WARNING: Use --enable-final-field-mutation=ALL-UNNAMED to avoid a warning",
            "WARNING: Mutating final fields will be blocked in a future release unless final field mutation is enabled",
            "Mockito is currently self-attaching to enable the inline-mock-maker. This will no longer work in future releases of the JDK.",
            "OpenJDK 64-Bit Server VM warning: Sharing is only supported for boot loader classes because bootstrap classpath has been appended",
        ] {
            assert!(
                !should_keep_compile_line(line),
                "compile filter kept JVM/agent noise: {line}"
            );
        }
    }

    #[test]
    fn test_filter_checkstyle_violations() {
        let input = include_str!("../../../tests/fixtures/mvn_checkstyle_violations.txt");
        let output = filter_mvn_checkstyle(input);

        // Keep: error-count summary
        assert!(
            output.contains("4 errors reported by Checkstyle"),
            "should keep '4 errors reported' summary, got:\n{}",
            output
        );

        // Keep: final result
        assert!(output.contains("BUILD FAILURE"));
        // Total time is dropped uniformly across every mvn surface.
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );

        // Keep: each of 4 violations (rule name must survive the rewrite)
        for rule in &[
            "UnusedImports",
            "MethodName",
            "LineLength",
            "LocalVariableName",
        ] {
            assert!(
                output.contains(rule),
                "should keep violation rule {}, got:\n{}",
                rule,
                output
            );
        }

        // Strip: maven Help-link boilerplate
        assert!(
            !output.contains("To see the full stack trace"),
            "should strip 'To see the full stack trace' boilerplate"
        );
        assert!(
            !output.contains("MojoFailureException"),
            "should strip Help-link MojoFailureException reference"
        );
        // The `Failed to execute goal …` line is the verdict, not boilerplate:
        // it is where checkstyle states `You have N Checkstyle violations`.
        // Dropping it (as this surface used to) left a violation list with no
        // verdict once the list itself was capped — see
        // `checkstyle_violation_flood_is_capped`.
        assert!(
            output.contains("You have 4 Checkstyle violations"),
            "should keep the checkstyle verdict, got:\n{output}"
        );

        // Exactly 4 rewritten violation lines (one per rule above).
        // Our compact format is `  <path>:<line>:<col> [<Rule>] <msg>`.
        let violation_count = output
            .lines()
            .filter(|l| l.contains("ExternalAppId.java") && l.contains('['))
            .count();
        assert_eq!(
            violation_count, 4,
            "expected exactly 4 violation lines, got {}:\n{}",
            violation_count, output
        );

        // Strip: mvn startup noise (fixture has 7 `auto-discovered prefixes` lines)
        assert!(!output.contains("auto-discovered prefixes"));

        // Savings ≥60%
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "mvn checkstyle violations: expected >=60% savings, got {:.1}%\nOutput:\n{}",
            savings,
            output
        );
    }

    #[test]
    fn utility_goal_drops_jvm_warning_banner() {
        // Observed 2026-08-25 (map, skiller): `./mvnw -q help:evaluate
        // -Dexpression=jooq.version -DforceStdout | tail -2` rendered 85
        // chars, 6 of them the answer. `help:*` fell through to the unfiltered
        // passthrough route, so nothing stripped the JVM banner.
        let input = "\
WARNING: A terminally deprecated method in sun.misc.Unsafe has been called
WARNING: sun.misc.Unsafe::objectFieldOffset has been called by com.google.common.util.concurrent.AbstractFuture$UnsafeAtomicHelper (file:/home/user/.m2/repository/com/google/guava/guava/33.4.0-jre/guava-33.4.0-jre.jar)
WARNING: Please consider reporting this to the maintainers of class com.google.common.util.concurrent.AbstractFuture$UnsafeAtomicHelper
WARNING: sun.misc.Unsafe::objectFieldOffset will be removed in a future release
WARNING: Mutating final fields will be blocked in a future release unless final field mutation is enabled
3.21.7
";
        assert_eq!(filter_mvn_utility(input), "3.21.7");
    }

    #[test]
    fn utility_filter_keeps_everything_else_verbatim() {
        let input = "[INFO] BUILD SUCCESS\n[ERROR] Couldn't download artifact: org.jooq.pro:jooq:jar:3.21.7\n";
        assert_eq!(
            filter_mvn_utility(input),
            "[INFO] BUILD SUCCESS\n[ERROR] Couldn't download artifact: org.jooq.pro:jooq:jar:3.21.7"
        );
    }

    #[test]
    fn informational_goals_route_off_passthrough() {
        assert_eq!(route_goal("help:evaluate"), GoalRouting::Utility);
        assert_eq!(route_goal("help:effective-pom"), GoalRouting::Utility);
        assert_eq!(route_goal("help:describe"), GoalRouting::Utility);
        assert_eq!(route_goal("dependency:get"), GoalRouting::Utility);
        assert_eq!(route_goal("deploy:deploy-file"), GoalRouting::Utility);
        // Long-running / interactive goals must keep the raw streaming route.
        assert_eq!(route_goal("spring-boot:run"), GoalRouting::Passthrough);
        assert_eq!(route_goal("quarkus:dev"), GoalRouting::Passthrough);
    }

    #[test]
    fn utility_goal_args_keep_quiet_flag() {
        // `-q` is the caller's own noise control on `help:evaluate`; stripping
        // it (as the filtered-goal routes do) would dump the whole build log.
        let args = vec![
            "-q".to_string(),
            "help:evaluate".to_string(),
            "-Dexpression=jooq.version".to_string(),
        ];
        assert_eq!(
            drop_first_goal(&args, "help:evaluate"),
            vec!["-q".to_string(), "-Dexpression=jooq.version".to_string()]
        );
    }

    #[test]
    fn checkstyle_collapses_identical_per_module_summaries() {
        // Observed 2026-08-25 (skiller, three separate runs): a green
        // `./mvnw -q checkstyle:check` on a 7-module reactor rendered as seven
        // byte-identical `You have 0 Checkstyle violations.` lines — the whole
        // 240-char render, where one line plus a count says the same thing.
        let input = "[INFO] You have 0 Checkstyle violations.\n".repeat(7);
        let output = filter_mvn_checkstyle(&input);

        assert_eq!(
            output.matches("You have 0 Checkstyle violations.").count(),
            1,
            "identical per-module summaries must collapse:\n{output}"
        );
        assert!(
            output.contains("[INFO]   ... +6 identical lines omitted"),
            "the collapse must be counted, not silent:\n{output}"
        );
        assert!(
            output.len() * 2 < input.len(),
            "expected the collapse to more than halve the render, {} -> {}",
            input.len(),
            output.len()
        );
    }

    #[test]
    fn checkstyle_keeps_distinct_module_summaries() {
        // Only byte-identical lines collapse: a module that actually reported
        // violations still says so, and the count is singular for one repeat.
        let input = "\
[INFO] You have 0 Checkstyle violations.
[INFO] You have 3 Checkstyle violations.
[INFO] You have 0 Checkstyle violations.
[INFO] BUILD FAILURE
";
        let output = filter_mvn_checkstyle(input);
        assert!(
            output.contains("You have 3 Checkstyle violations."),
            "distinct summary lost:\n{output}"
        );
        assert_eq!(
            output.matches("You have 0 Checkstyle violations.").count(),
            1,
            "\n{output}"
        );
        assert!(
            output.contains("[INFO]   ... +1 identical line omitted"),
            "singular wording for a single repeat:\n{output}"
        );
        assert!(output.contains("BUILD FAILURE"), "verdict lost:\n{output}");
    }

    #[test]
    fn checkstyle_violation_flood_is_capped() {
        // Observed 2026-08-11 (beacon, `./mvnw test checkstyle:check`): the
        // checkstyle run reported 141 `LineLength` violations, every one of
        // them in `target/generated-sources/jooq/**`. Nothing capped them, so
        // the render blew past the host's 30k truncation limit and the agent
        // never saw the verdict — no violation count, no BUILD FAILURE, no
        // `Failed to execute goal` cause. All of that sits *after* the
        // violation list in Maven's output.
        let input = include_str!("../../../tests/fixtures/mvn_checkstyle_generated_flood.txt");
        let output = filter_mvn_checkstyle(input);

        let violation_lines = output
            .lines()
            .filter(|l| l.contains(".java:") && l.contains("[LineLength]"))
            .count();
        assert!(
            violation_lines <= MAX_CHECKSTYLE_VIOLATIONS,
            "expected at most {MAX_CHECKSTYLE_VIOLATIONS} violation lines, got {violation_lines}:\n{output}"
        );
        assert!(
            output.contains("... +16 more Checkstyle violations"),
            "elided violations must be counted:\n{output}"
        );
        assert!(
            output.contains("LineLength x16"),
            "elision must name the rules it dropped:\n{output}"
        );

        // The verdict is the whole point of the run and lives after the list.
        assert!(output.contains("BUILD FAILURE"), "verdict lost:\n{output}");
        assert!(
            output.contains("141 errors reported by Checkstyle"),
            "violation count lost:\n{output}"
        );
        assert!(
            output.contains("You have 141 Checkstyle violations"),
            "failure cause lost:\n{output}"
        );
    }

    #[test]
    fn snapshot_checkstyle_violations() {
        let input = include_str!("../../../tests/fixtures/mvn_checkstyle_violations.txt");
        let output = filter_mvn_checkstyle(input);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn checkstyle_pass_is_native_build_line() {
        let out =
            filter_mvn_checkstyle("[INFO] Starting audit...\nAudit done.\n[INFO] BUILD SUCCESS\n");
        assert_eq!(out, "[INFO] BUILD SUCCESS");
    }

    /// One test plugin's console section, in Surefire's own shape: marker,
    /// `T E S T S` banner, a `Running`/`Tests run:` pair per class, the
    /// `Results:` block and its aggregate line. `classes` are the passing
    /// classes the run announces, `failing` are `(<fqcn>.<method>, message)`
    /// pairs (announced too); `totals` is `[run, failures, errors, skipped]`
    /// and is the line the filter reads — the per-class lines are filler. A
    /// section with no classes is a plugin with nothing to run.
    pub(super) fn test_section(
        plugin: &str,
        classes: &[&str],
        failing: &[(&str, &str)],
        totals: [u32; 4],
    ) -> String {
        let (goal, id) = if plugin == "failsafe" {
            ("integration-test", "default")
        } else {
            ("test", "default-test")
        };
        let [run, failures, errors, skipped] = totals;
        let tag = if failures + errors > 0 {
            "ERROR"
        } else {
            "INFO"
        };
        let mut s =
            format!("[INFO]\n[INFO] --- maven-{plugin}-plugin:3.2.5:{goal} ({id}) @ app ---\n");
        if classes.is_empty() && failing.is_empty() {
            s.push_str("[INFO] No tests to run.\n");
            return s;
        }
        s.push_str("[INFO]\n[INFO] -------------------------------------------------------\n");
        s.push_str(
            "[INFO]  T E S T S\n[INFO] -------------------------------------------------------\n",
        );
        for class in classes {
            s.push_str(&format!(
                "[INFO] Running {class}\n[INFO] Tests run: 1, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 0.012 s -- in {class}\n"
            ));
        }
        let kind = if failures > 0 { "FAILURE" } else { "ERROR" };
        for (test, message) in failing {
            let class = test.rsplit_once('.').expect("<fqcn>.<method>").0;
            s.push_str(&format!(
                "[INFO] Running {class}\n[ERROR] Tests run: 1, Failures: {f}, Errors: {e}, Skipped: 0, Time elapsed: 0.033 s <<< {kind}! -- in {class}\n\
                 [ERROR] {test} -- Time elapsed: 0.025 s <<< {kind}!\n\
                 org.opentest4j.AssertionFailedError: {message}\n\
                 \tat {test}({simple}.java:25)\n\n",
                f = u32::from(failures > 0),
                e = u32::from(failures == 0),
                simple = class.rsplit('.').next().unwrap_or(class),
            ));
        }
        s.push_str("[INFO]\n[INFO] Results:\n[INFO]\n");
        if !failing.is_empty() {
            s.push_str(if failures > 0 {
                "[ERROR] Failures:\n"
            } else {
                "[ERROR] Errors:\n"
            });
            for (test, message) in failing {
                let (class, method) = test.rsplit_once('.').expect("<fqcn>.<method>");
                let simple = class.rsplit('.').next().unwrap_or(class);
                s.push_str(&format!("[ERROR]   {simple}.{method}:25 {message}\n"));
            }
            s.push_str("[INFO]\n");
        }
        s.push_str(&format!(
            "[{tag}] Tests run: {run}, Failures: {failures}, Errors: {errors}, Skipped: {skipped}\n[INFO]\n"
        ));
        s
    }

    /// A whole Maven run around test sections: the `Scanning` header, the
    /// sections, and the `BUILD SUCCESS`/`BUILD FAILURE` footer (with the
    /// `Failed to execute goal` line a failed run ends on).
    pub(super) fn build_log(sections: &[String], ok: bool) -> String {
        let mut s = String::from("[INFO] Scanning for projects...\n[INFO] Building app 1.0\n");
        for section in sections {
            s.push_str(section);
        }
        let rule =
            "[INFO] ------------------------------------------------------------------------\n";
        s.push_str(rule);
        s.push_str(if ok {
            "[INFO] BUILD SUCCESS\n"
        } else {
            "[INFO] BUILD FAILURE\n"
        });
        s.push_str(rule);
        s.push_str("[INFO] Total time:  2.345 s\n[INFO] Finished at: 2026-11-22T10:00:00Z\n");
        s.push_str(rule);
        if !ok {
            s.push_str("[ERROR] Failed to execute goal org.apache.maven.plugins:maven-surefire-plugin:3.2.5:test (default-test) on project app: There are test failures.\n");
        }
        s
    }

    /// Helper: tempdir with N copies of the real UsersTest fixture under
    /// target/surefire-reports, class names made distinct.
    pub(super) fn tmp_with_reports(n: usize) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&dir).unwrap();
        let xml = include_str!(
            "../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        );
        for i in 0..n {
            let renamed = xml.replace("UsersTest", &format!("Suite{i}Test"));
            std::fs::write(
                dir.join(format!("TEST-com.example.Suite{i}Test.xml")),
                renamed,
            )
            .unwrap();
        }
        tmp
    }

    /// A parallel `mvnd` reactor tags every plugin marker with its module, so
    /// none of the filters' unprefixed anchors can reach the build. Filtering
    /// it anyway collapsed the render to the reactor summary and destroyed the
    /// failing class, its assertion and the `Failed to execute goal` cause.
    #[test]
    fn mvnd_parallel_reactor_never_swallows_diagnostics() {
        let raw = include_str!("../../../tests/fixtures/mvnd_reactor_fail_raw.txt");
        assert!(
            is_untaggable_daemon_reactor(raw),
            "fixture must be a lane-tagged reactor"
        );

        let out = filter_mvn_piped(raw);
        for needle in [
            "com.example.rtk.ParallelFailTest",
            "expected: <1> but was: <2>",
            "Failed to execute goal",
        ] {
            assert!(out.contains(needle), "lost {needle:?} from: {out}");
        }
    }

    /// A sequential `mvnd` build emits unprefixed markers, so the guard must
    /// stay out of its way and the normal compression must still happen.
    #[test]
    fn mvnd_sequential_build_still_filters() {
        let raw = include_str!("../../../tests/fixtures/mvnd_test_fail_raw.txt");
        assert!(!is_untaggable_daemon_reactor(raw));
        let out = filter_mvn_piped(raw);
        assert!(
            out.len() < raw.len() / 2,
            "expected compression, got: {out}"
        );
        assert!(out.contains("CalcTest.failOne"), "got: {out}");
    }

    /// A build killed before its footer (timeout, OOM) has plugin markers but
    /// no verdict. Segmenting it anyway rendered a lone `You have 0 Checkstyle
    /// violations.` for a run that never finished — it has to stay raw.
    #[test]
    fn build_killed_before_footer_stays_raw() {
        let full =
            include_str!("../../../tests/fixtures/mvn_multi_clean_testcompile_checkstyle_pass.txt");
        let cut = full
            .lines()
            .position(|l| BUILD_FOOTER_RE.is_match(l))
            .expect("fixture has a footer");
        let raw = full.lines().take(cut - 1).collect::<Vec<_>>().join("\n");
        assert_eq!(filter_mvn_multi(&raw, &[]), raw);
    }

    /// The guard keyed off a plugin-marker shape whose `\s+` crossed newlines,
    /// so Maven's own bare `[INFO]` line followed by a marker read as a lane
    /// tag and every ordinary build fell back to raw.
    #[test]
    fn plain_maven_build_is_not_a_daemon_reactor() {
        assert!(!is_untaggable_daemon_reactor(
            "[INFO]\n[INFO] --- compiler:3.13.0:compile (default-compile) @ app ---\n"
        ));
    }

    /// A multi-goal run filtered its test segments with no application
    /// packages, so `rtk mvn clean verify` kept the JUnit framework frames
    /// `rtk mvn test` drops for the same failure.
    #[test]
    fn multi_goal_filter_drops_non_app_frames_when_app_packages_known() {
        let input = include_str!("../../../tests/fixtures/mvn_test_reactor_fail.txt");
        let output = filter_mvn_multi(input, &pkgs("com.edeal.frontline"));
        assert!(
            output.contains("FAILURE!"),
            "the failing test must still render:\n{output}"
        );
        assert!(
            !output.contains("org.junit.Assert.assertEquals"),
            "kept `org.junit.Assert` framework frame with app_packages known:\n{output}"
        );
    }

    fn render_real_report(xml: &str) -> String {
        let result = surefire_reports::parse_content(xml, &pkgs("com.example"))
            .expect("real surefire report parses");
        let mut out = String::new();
        super::render_failure_block(&mut out, &result.failures);
        out
    }

    /// Real 2026-09-23 auth run: an ArchUnit rule listed the 8 handler methods
    /// missing `@PreAuthorize` on the lines below its message, and the render
    /// kept only the rule's first 200 chars — the list went into `... 16
    /// framework frames omitted`, counted as frames. The list IS the answer,
    /// so a subagent grepped 10k chars of the tee log for it. Fixture: the
    /// same rule shape reproduced on ArchUnit 1.4.1 / Surefire 3.5.3.
    #[test]
    fn render_failure_block_keeps_an_archunit_violation_list() {
        let out = render_real_report(include_str!(
            "../../../tests/fixtures/surefire_xml/TEST-com.example.ApiArchTest.xml"
        ));
        let listed = out
            .lines()
            .filter(|l| l.starts_with("[ERROR]     Method <com.example.api."))
            .count();
        assert_eq!(
            listed, 10,
            "every violation must be listed exactly once, tagged:\n{out}"
        );
        assert!(
            out.contains("\t... 3 framework frames omitted"),
            "message lines must not be counted as framework frames:\n{out}"
        );
        assert!(
            out.contains(
                "ApiArchTest.api_controllers_must_declare_pre_authorize(ApiArchTest.java:16)"
            ),
            "the test's own frame must survive:\n{out}"
        );
    }

    /// AssertJ puts the answer last: `elements not found:` / `and elements
    /// not expected:`. The 200-char message cut landed inside the first list
    /// (2026-09-23 auth `UserImportSearchServiceTest`, seven failures, every
    /// one cut before its answer).
    #[test]
    fn render_failure_block_keeps_the_end_of_a_multiline_assertj_message() {
        let out = render_real_report(include_str!(
            "../../../tests/fixtures/surefire_xml/TEST-com.example.ImportsTest.xml"
        ));
        for needle in [
            "Expecting actual:",
            "elements not found:",
            "[\"manager-changed\"]",
            "and elements not expected:",
            "[\"error\", \"skipped\", \"no-field-changed\"]",
        ] {
            assert_eq!(
                out.matches(needle).count(),
                1,
                "{needle} must render once:\n{out}"
            );
        }
    }

    /// Real 2026-09-25 git run (`GitPushRulesTest`, three failures): a message
    /// past the 16-line cap is middle-elided in both the label and the trace
    /// header, and the trace's `... (N lines elided)` marker read as a frame.
    /// The header block ended there, only its head was matched against the
    /// label, and the tail of every message rendered a second time. The
    /// label's continuation lines also lost their `[ERROR]` tag. Fixture: the
    /// same assertion reproduced on AssertJ 3.27.3 / Surefire 3.5.3.
    #[test]
    fn render_failure_block_renders_an_elided_multiline_message_once() {
        let out = render_real_report(include_str!(
            "../../../tests/fixtures/surefire_xml/TEST-com.example.PushRulesTest.xml"
        ));
        for needle in [
            "To do so, use the following command.",
            "git commit -am 'Restoring forbidden files'",
            "to contain:",
            "\"Please use master branch only!\"",
        ] {
            assert_eq!(
                out.matches(needle).count(),
                1,
                "{needle} must render once:\n{out}"
            );
        }
        assert!(
            out.contains(
                "PushRulesTest.shouldRejectPushToBranchOtherThanMaster(PushRulesTest.java:29)"
            ),
            "the test's own frame must survive:\n{out}"
        );
        assert!(
            out.lines()
                .all(|l| l.is_empty() || l.starts_with("[ERROR]")),
            "every line keeps the [ERROR] tag:\n{out}"
        );
    }

    /// Real 2026-10-06 mattimplement run, reproduced on AssertJ: two 28-line
    /// lists that differ in one element. The 16-line cap kept the head of
    /// `expected:` and the tail of `but was:`, so neither the `but was:` line
    /// nor the one element that differed reached the agent, who grepped the
    /// tee log for `but was`. The lines both sides share are what can go.
    #[test]
    fn render_failure_block_keeps_where_expected_and_actual_differ() {
        let out = render_real_report(include_str!(
            "../../../tests/fixtures/surefire_xml/TEST-io.github.example.epicloop.core.RunLogTest.xml"
        ));
        for needle in [
            "expected:",
            "but was:",
            "Continue[instruction=committed it by hand?]",
            "FailedUnit[cause=NothingCommitted[]]",
        ] {
            assert_eq!(
                out.matches(needle).count(),
                1,
                "{needle} must render once:\n{out}"
            );
        }
        assert!(
            out.lines()
                .all(|l| l.is_empty() || l.starts_with("[ERROR]")),
            "every line keeps the [ERROR] tag:\n{out}"
        );
        assert!(out.len() < 3000, "got {} chars:\n{out}", out.len());
    }

    // --- pgp + multimodule + JVM banner/warning stripping ---
    // Maven environment banner (`mvn -V`), JVM 21+ restricted-method WARNINGs,
    // SLF4J init noise, pgpverify-maven-plugin chatter, resources-plugin copy
    // lines, clean-audit checkstyle output, and mvn 3.9.x Reactor Build Order
    // `<name> <version>` format without `[pom|jar]` suffix. Originally captured
    // from rtk-ai/rtk#1241.

    #[test]
    fn test_compile_pgp_strips_banner_and_jvm_warnings() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_pgp_multimodule.txt");
        let output = filter_mvn_compile(input);
        // Environment banner from `mvn -V`
        assert!(
            !output.contains("Apache Maven 3.9.6"),
            "kept Maven banner: {output}"
        );
        assert!(
            !output.contains("Java version:"),
            "kept Java version banner: {output}"
        );
        assert!(!output.contains("OS name:"), "kept OS banner: {output}");
        // JVM 21+ restricted-method warnings
        assert!(
            !output.contains("restricted method"),
            "kept JVM restricted-method WARNING: {output}"
        );
        assert!(!output.contains("SLF4J:"), "kept SLF4J noise: {output}");
        // pgpverify-maven-plugin chatter
        assert!(
            !output.contains("Verifying com.google.guava"),
            "kept pgp Verifying: {output}"
        );
        assert!(
            !output.contains("Key server(s)"),
            "kept pgp Key server line: {output}"
        );
        // maven-resources-plugin noise
        assert!(
            !output.contains("encoding to copy filtered"),
            "kept resources encoding line: {output}"
        );
        assert!(
            !output.contains("skip non existing resourceDirectory"),
            "kept skip resourceDirectory: {output}"
        );
        // clean-audit checkstyle pass
        assert!(!output.contains("Audit done"), "kept Audit done: {output}");
        assert!(
            !output.contains("Checkstyle violations"),
            "kept checkstyle 0-violations: {output}"
        );
        // Reactor Build Order modules (mvn 3.9.x `<name> <version>` format)
        assert!(
            !output.contains("parent-project 2.4.1-SNAPSHOT"),
            "kept Reactor Build Order entry: {output}"
        );
        // Must preserve the essentials
        assert!(output.contains("BUILD SUCCESS"));
        assert!(!output.contains("Total time"));
    }

    #[test]
    fn test_artifactregistry_and_gcp_auth_are_stripped() {
        let input = include_str!("../../../tests/fixtures/mvn_compile_artifactregistry.txt");
        let output = filter_mvn_compile(input);
        // `artifactregistry-maven-wagon` emits ~20 copies of
        // "Artifact X:Y:Z is present in the local repository, but cached
        // from a remote repository ID that is unavailable in current build
        // context…" — non-actionable, must collapse.
        assert!(
            !output.contains("is present in the local repository, but cached"),
            "kept artifactregistry 'is present … cached from' chatter:\n{output}"
        );
        // GCP auth startup chatter
        assert!(!output.contains("Initializing Credentials"));
        assert!(!output.contains("Application Default Credentials"));
        assert!(!output.contains("Refreshing Credentials"));
        // End-of-build JUL-format Google auth warning
        assert!(
            !output.contains("warnAboutProblematicCredentials"),
            "kept Google auth JUL warning header:\n{output}"
        );
        assert!(
            !output.contains("Your application has authenticated using end user credentials"),
            "kept Google auth JUL warning body:\n{output}"
        );
        // Sanity: the real compile errors must be preserved.
        assert!(output.contains("COMPILATION ERROR"));
        assert!(output.contains("BUILD FAILURE"));
    }

    #[test]
    fn test_plugin_boilerplate_is_stripped() {
        // maven-enforcer per-rule `passed` lines, githook plugin hook
        // install chatter, and maven-compiler `Changes detected` trivia
        // are plugin wiring noise that the user never acts on.
        let input = include_str!("../../../tests/fixtures/mvn_compile_artifactregistry.txt");
        let output = filter_mvn_compile(input);
        assert!(
            !output.contains("RequireMavenVersion passed"),
            "kept enforcer 'Rule N: …passed' line:\n{output}"
        );
        assert!(
            !output.contains("Installing commit-msg hook"),
            "kept githook plugin install line:\n{output}"
        );
        assert!(
            !output.contains("Changes detected - recompiling"),
            "kept compiler-plugin 'Changes detected' trivia:\n{output}"
        );
        // Real errors must still be there.
        assert!(output.contains("COMPILATION ERROR"));
        assert!(output.contains("BUILD FAILURE"));
    }

    #[test]
    fn multi_goal_epilogue_drops_already_rendered_javac_continuations() {
        // Same duplication on the multi-goal path, via a different mechanism:
        // `footer_error_already_rendered` compared the raw epilogue line
        // (`[ERROR]   symbol:   …`) against a body that renders it bare and
        // unindented, so `contains` never matched. Worse, the junk ate the
        // MAX_FOOTER_ERRORS budget and evicted real causes behind a dangling
        // `... +N more failed goals`.
        let input = include_str!("../../../tests/fixtures/mvn_test_compile_overload_failure.txt");
        let output = filter_mvn_piped(input);

        let footer = output.split("BUILD FAILURE").nth(1).unwrap_or("");
        assert!(
            !footer.contains("is not applicable")
                && !footer.contains("(actual and formal argument lists differ")
                && !footer.contains("symbol:")
                && !footer.contains("location:"),
            "epilogue reprinted javac continuations already rendered inline:\n{output}"
        );
        assert!(
            !footer.contains("more failed goals"),
            "dangling truncation marker with no causes behind it:\n{output}"
        );
        // The inline body must be untouched — this is a post-footer fix only.
        assert_eq!(
            output
                .lines()
                .filter(|l| l.contains("is not applicable"))
                .count(),
            4,
            "inline javac body was damaged:\n{output}"
        );
    }

    #[test]
    fn footer_cap_survives_the_already_rendered_filter() {
        // The cap must apply to what actually renders, not to the raw
        // epilogue: filtering after truncation lets suppressed noise consume
        // the budget and push genuine causes out.
        let mut raw = String::from("[INFO] BUILD FAILURE\n");
        for i in 0..14 {
            raw.push_str(&format!(
                "[ERROR] Failed to execute goal g{i} on project p{i}: boom\n"
            ));
        }
        let errs = extract_footer_errors(&raw);
        assert_eq!(errs.len(), 14, "extraction must not truncate: {errs:?}");

        let kept = cap_footer_errors(errs);
        assert_eq!(kept.len(), MAX_FOOTER_ERRORS + 1);
        assert!(
            kept.last()
                .is_some_and(|l| l.contains("+4 more failed goals")),
            "{kept:?}"
        );
    }

    #[test]
    fn test_resources_plugin_encoding_advisory_is_stripped() {
        // maven-resources-plugin emits a ~100-word `[INFO]` advisory when
        // it encounters `.properties` files without an explicit filtering
        // encoding set. Pure documentation-pointer noise on success.
        let input = include_str!("../../../tests/fixtures/mvn_resources_encoding_warning.txt");
        let output = filter_mvn_compile(input);
        assert!(
            !output.contains("encoding used to copy"),
            "kept resources-plugin encoding advisory:\n{output}"
        );
        assert!(output.contains("BUILD SUCCESS"));
        assert!(
            !output.contains("Total time"),
            "Total time must be dropped:\n{output}"
        );
    }

    #[test]
    fn test_split_segments_classifies() {
        let raw = "\
[INFO] Scanning for projects...
[INFO] --- maven-clean-plugin:3.2.0:clean (default-clean) @ app ---
[INFO] Deleting /app/target
[INFO] --- maven-compiler-plugin:3.13.0:testCompile (default-testCompile) @ app ---
[INFO] Compiling 12 source files
[INFO] --- maven-checkstyle-plugin:3.6.0:check (default-cli) @ app ---
[INFO] You have 0 Checkstyle violations.
[INFO] BUILD SUCCESS
[INFO] Total time:  3.0 s";
        let segs = split_segments(raw);
        let kinds: Vec<SegmentKind> = segs.iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            vec![
                SegmentKind::Preamble,
                SegmentKind::Clean,
                SegmentKind::Compile,
                SegmentKind::Checkstyle,
            ]
        );
        // The checkstyle segment carries its body up to (not including) the BUILD block.
        assert!(segs[3].body.contains("0 Checkstyle violations"));
    }

    #[test]
    fn test_filter_mvn_multi_success() {
        let input =
            include_str!("../../../tests/fixtures/mvn_multi_clean_testcompile_checkstyle_pass.txt");
        let output = filter_mvn_multi(input, &[]);
        assert!(
            !output.contains("(multi-goal)"),
            "(multi-goal) marker leaked: {output}"
        );
        assert!(
            output.contains("[INFO] BUILD SUCCESS"),
            "lost BUILD line: {output}"
        );
        assert!(
            output.contains("0 Checkstyle violations") || output.contains("0 violations"),
            "lost checkstyle signal: {output}"
        );
        // clean noise must be gone
        assert!(!output.contains("Deleting"), "clean noise leaked: {output}");
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );
        // Single-module fixture — no per-module Reactor Summary line contains
        // the substring "BUILD SUCCESS", so a plain count is meaningful here
        // (mirrors the failure-path sibling's `multi_goal_has_no_rtk_markers`
        // exactly-one-BUILD-line fence).
        assert_eq!(
            output.matches("BUILD SUCCESS").count(),
            1,
            "duplicate BUILD lines:\n{output}"
        );
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(savings >= 85.0, "expected ≥85%, got {:.1}%", savings);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn test_filter_mvn_multi_compile_failure() {
        let input = include_str!("../../../tests/fixtures/mvn_multi_compile_failure.txt");
        let output = filter_mvn_multi(input, &[]);
        assert!(
            !output.contains("(multi-goal)"),
            "(multi-goal) marker leaked: {output}"
        );
        assert!(
            output.contains("[INFO] BUILD FAILURE"),
            "lost failure signal: {output}"
        );
        assert!(
            output.contains("cannot find symbol"),
            "lost compile error detail: {output}"
        );
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "failure path still expected ≥60%, got {:.1}%",
            savings
        );
        insta::assert_snapshot!(output);
    }

    /// A plugin abort with no per-file javac diagnostic puts the whole
    /// diagnosis in the `[ERROR]` epilogue *after* the build footer. Real
    /// 2026-08-05 regression: `./mvnw -B clean test-compile` rendered as a bare
    /// `[INFO] BUILD FAILURE` and the agent had to grep the tee log to learn
    /// anything at all.
    #[test]
    fn test_filter_mvn_multi_keeps_post_footer_failure_cause() {
        let input =
            include_str!("../../../tests/fixtures/mvn_multi_plugin_abort_after_footer_raw.txt");
        let output = filter_mvn_multi(input, &[]);
        assert!(
            output.contains("[INFO] BUILD FAILURE"),
            "lost failure signal: {output}"
        );
        assert!(
            output.contains("Failed to execute goal") && output.contains("release version 99"),
            "lost the only carrier of the failure cause: {output}"
        );
        // The epilogue's own boilerplate must not come back with it.
        assert!(
            !output.contains("Re-run Maven"),
            "epilogue boilerplate leaked: {output}"
        );
        assert!(
            !output.contains("cwiki.apache.org"),
            "Help link leaked: {output}"
        );
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(savings >= 60.0, "expected ≥60% savings, got {savings:.1}%");
        insta::assert_snapshot!(output);
    }

    #[test]
    fn test_strip_quiet_flags() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(strip_quiet_flags(&v("clean verify -q")), v("clean verify"));
        assert_eq!(strip_quiet_flags(&v("--quiet clean test")), v("clean test"));
        assert_eq!(
            strip_quiet_flags(&v("clean test -Dq=1")),
            v("clean test -Dq=1")
        );
    }

    #[test]
    fn test_filtered_goal_args() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        // Drops the matched goal token AND strips -q so the filter sees full output.
        assert_eq!(
            filtered_goal_args(&v("-q test -DskipTests"), "test"),
            v("-DskipTests")
        );
        assert_eq!(
            filtered_goal_args(&v("--quiet install -Pprod"), "install"),
            v("-Pprod")
        );
        // Only the first goal token is dropped; -q removed even in tail position.
        assert_eq!(
            filtered_goal_args(&v("verify -q"), "verify"),
            Vec::<String>::new()
        );
        // -Dq=1 is not a quiet flag — kept.
        assert_eq!(
            filtered_goal_args(&v("package -Dq=1"), "package"),
            v("-Dq=1")
        );
    }

    #[test]
    fn test_classify_marker_both_forms() {
        // Full artifact-id form
        assert_eq!(classify_marker("maven-clean-plugin"), SegmentKind::Clean);
        assert_eq!(
            classify_marker("maven-compiler-plugin"),
            SegmentKind::Compile
        );
        assert_eq!(
            classify_marker("maven-surefire-plugin"),
            SegmentKind::Surefire
        );
        assert_eq!(
            classify_marker("maven-failsafe-plugin"),
            SegmentKind::Failsafe
        );
        assert_eq!(
            classify_marker("maven-checkstyle-plugin"),
            SegmentKind::Checkstyle
        );
        // Short goal-prefix form (as seen in real logs)
        assert_eq!(classify_marker("surefire"), SegmentKind::Surefire);
        assert_eq!(classify_marker("failsafe"), SegmentKind::Failsafe);
        assert_eq!(classify_marker("checkstyle"), SegmentKind::Checkstyle);
        assert_eq!(classify_marker("clean"), SegmentKind::Clean);
        // Unrelated plugins → Other
        assert_eq!(
            classify_marker("maven-resources-plugin"),
            SegmentKind::Other
        );
        assert_eq!(classify_marker("spring-boot"), SegmentKind::Other);
        assert_eq!(classify_marker("maven-jar-plugin"), SegmentKind::Other);
    }

    #[test]
    fn test_filter_mvn_multi_verify_failure_stdout() {
        let input = include_str!("../../../tests/fixtures/mvn_multi_clean_verify_fail.txt");
        let output = filter_mvn_multi(input, &[]);
        assert!(
            !output.contains("(multi-goal)"),
            "(multi-goal) marker leaked: {output}"
        );
        assert!(
            output.contains("[INFO] BUILD FAILURE"),
            "lost build failure: {output}"
        );
        assert!(
            output.contains("UserProvisioningIT") || output.contains("failed"),
            "lost IT failure signal: {output}"
        );
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(savings >= 80.0, "expected ≥80%, got {:.1}%", savings);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn multi_goal_has_no_rtk_markers() {
        let input = include_str!("../../../tests/fixtures/mvn_multi_clean_verify_fail.txt");
        let out = filter_mvn_multi(input, &[]);
        assert!(
            !out.contains("(multi-goal)"),
            "(multi-goal) marker leaked:\n{out}"
        );
        assert!(!out.contains("mvn: ok"), "mvn: ok marker leaked:\n{out}");
        assert!(!out.contains("Total time"), "Total time leaked:\n{out}");
        assert!(
            out.contains("[INFO] BUILD FAILURE") || out.contains("[INFO] BUILD SUCCESS"),
            "native BUILD line missing:\n{out}"
        );
        assert_eq!(
            out.matches("BUILD FAILURE").count(),
            1,
            "duplicate BUILD lines:\n{out}"
        );
    }

    #[test]
    fn multi_verify_keeps_surefire_and_failsafe_totals_apart() {
        // Reactor: two surefire executions (core 18 + app 44) sum into one
        // surefire line under the FIRST surefire marker; failsafe stays its
        // own line and keeps Maven's [ERROR] prefix because that is where the
        // failure is.
        let input = include_str!("../../../tests/fixtures/mvn_multi_clean_verify_fail.txt");
        let output = filter_mvn_multi(input, &[]);
        assert!(
            output.contains("[INFO] --- surefire:3.5.5:test (default-test) @ core ---\n[INFO] Tests run: 62, Failures: 0, Errors: 0, Skipped: 0\n"),
            "surefire total under its marker:\n{output}"
        );
        assert!(
            output.contains("[INFO] --- failsafe:3.5.5:integration-test (default) @ app ---\n[ERROR] Tests run: 6, Failures: 1, Errors: 0, Skipped: 0\n"),
            "failsafe total under its marker:\n{output}"
        );
        assert!(
            !output.contains("Tests run: 68,"),
            "summed total must go:\n{output}"
        );
    }
}

/// Truncation-aware savings audit over every mvn fixture.
///
/// `rtk gain` historically measured savings against the full raw output. That
/// baseline is a counterfactual: the host agent truncates a tool result before
/// the model ever sees it, so characters past the limit were never going to be
/// billed and cannot be "saved". This module re-scores every fixture against
/// `min(raw, limit)` — the honest baseline — so a filter change that only
/// looks good on paper is visible.
///
/// Reporting run (prints the per-fixture table):
/// ```text
/// cargo test truncation_audit -- --ignored --nocapture
/// RTK_AUDIT_LIMIT=10000 cargo test truncation_audit -- --ignored --nocapture
/// ```
#[cfg(test)]
mod truncation_audit {
    use super::*;
    use crate::core::tracking::billable_tokens_with_limit;
    use std::fs;
    use std::path::Path;

    fn limit() -> usize {
        std::env::var("RTK_AUDIT_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(crate::core::tracking::DEFAULT_AGENT_OUTPUT_LIMIT)
    }

    /// Route a fixture to the filter the dispatcher would pick for its goal.
    fn apply(name: &str, raw: &str) -> Option<(&'static str, String)> {
        let out = if name.starts_with("mvn_dep_tree_") {
            ("dependency:tree", filter_mvn_dep_tree(raw))
        } else if name.starts_with("mvn_dependency_list_") {
            ("dependency:list", filter_mvn_dep_list(raw))
        } else if name.starts_with("mvn_checkstyle_") {
            ("checkstyle", filter_mvn_checkstyle(raw))
        } else if name.starts_with("mvn_clean_") {
            ("clean", filter_mvn_clean(raw))
        } else if name.starts_with("mvn_compile_") {
            ("compile", filter_mvn_compile(raw))
        } else if name.starts_with("mvn_multi_") {
            ("multi-goal", filter_mvn_multi(raw, &[]))
        } else if name.starts_with("mvn_verify_") {
            ("verify", parse_test_run(raw, &[]).into_text())
        } else if name.starts_with("mvn_test_") || name.starts_with("mvn4_test_") {
            ("test", parse_test_run(raw, &[]).into_text())
        } else if name.starts_with("mvn_") {
            // edge cases: no_pom, locale, quiet_fail, unknown_phase, ...
            ("misc", parse_test_run(raw, &[]).into_text())
        } else {
            return None;
        };
        Some(out)
    }

    #[test]
    #[ignore = "reporting tool — run explicitly with --ignored --nocapture"]
    fn truncation_audit() {
        let lim = limit();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");

        let mut names: Vec<String> = fs::read_dir(&dir)
            .expect("fixtures dir must exist")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".txt"))
            .collect();
        names.sort();

        let mut rows: Vec<(String, &'static str, usize, usize)> = Vec::new();
        for name in names {
            let Ok(raw) = fs::read_to_string(dir.join(&name)) else {
                continue;
            };
            let Some((goal, filtered)) = apply(&name, &raw) else {
                continue;
            };
            rows.push((name, goal, raw.len(), filtered.len()));
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.2));

        // OLD%    — the inflated baseline: full raw output, uncapped.
        // HONEST% — what the agent's bill actually changes by: both sides
        //           capped at the limit, because the host truncates rtk's
        //           output exactly as it truncates Maven's.
        println!("\n=== mvn truncation-aware savings audit (limit={lim} chars) ===");
        println!("FIXTURE\tGOAL\tRAW\tFILTERED\tBILL_RAW\tBILL_OUT\tOLD%\tHONEST%");
        let (mut sum_bill_raw, mut sum_bill_out) = (0usize, 0usize);
        let (mut sum_raw, mut sum_filtered) = (0usize, 0usize);
        for (name, goal, raw_len, filtered_len) in &rows {
            let raw = fs::read_to_string(dir.join(name)).expect("fixture re-read");
            let (_, filtered) = apply(name, &raw).expect("routed above");
            let bill_raw = billable_tokens_with_limit(&raw, lim);
            let bill_out = billable_tokens_with_limit(&filtered, lim);

            // The one hard invariant: filtering must never cost the agent
            // MORE than not filtering, measured the way it is billed.
            assert!(
                bill_out <= bill_raw,
                "{name} ({goal}): filtered output is billed more than raw \
                 ({bill_out} vs {bill_raw} tokens, limit {lim})"
            );

            let old = 100.0 - (*filtered_len as f64 / *raw_len as f64 * 100.0);
            let honest = 100.0 - (bill_out as f64 / bill_raw as f64 * 100.0);
            println!(
                "{name}\t{goal}\t{raw_len}\t{filtered_len}\t{bill_raw}\t{bill_out}\t{old:.1}\t{honest:.1}"
            );

            sum_bill_raw += bill_raw;
            sum_bill_out += bill_out;
            sum_raw += raw_len;
            sum_filtered += filtered_len;
        }

        println!(
            "\nTOTAL chars raw={sum_raw} filtered={sum_filtered}\n\
             TOTAL billable tokens raw={sum_bill_raw} filtered={sum_bill_out}\n\
             TOTAL old savings = {:.1}%   truncation-aware = {:.1}%\n\
             fixtures over the truncation limit: {}/{}",
            100.0 - (sum_filtered as f64 / sum_raw as f64 * 100.0),
            100.0 - (sum_bill_out as f64 / sum_bill_raw as f64 * 100.0),
            rows.iter().filter(|r| r.2 > lim).count(),
            rows.len(),
        );
    }
}
