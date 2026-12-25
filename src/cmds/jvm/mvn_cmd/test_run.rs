//! The test run: what the text filter reads from Surefire/Failsafe console
//! output, enriched with this run's XML reports and rendered for the agent.
//! [`render_test_run`] is the entry both test runners share.

use super::*;
use crate::cmds::jvm::stack_trace::{Part, Trace};

const MAX_FAILURES_PER_SOURCE: usize = 10;

/// Failing test names listed (name line only, no diagnostic body) after the
/// body cap. Agents grep `<<< FAILURE!` to enumerate what broke; when the
/// overflow was a bare `... +6 more failures` counter they went to the tee log
/// and spent three greps recovering the names (real run, 2026-08-01).
const MAX_FAILURE_NAMES: usize = 40;

/// Chars an enriched failure render may take before its captured output is
/// shrunk. Claude Code middle-cuts a Bash result past ~10k chars (seen at
/// exactly 10039 on every oversized render since 2026-09), and the cut lands
/// on the middle failures — names and messages included. The margin leaves
/// room for the tee trailers appended after the render.
const RENDER_BUDGET: usize = 9_000;

/// Captured-output lines kept per failure, tried in order until the render
/// fits [`RENDER_BUDGET`]. The tail is kept: it is what ran right before the
/// assertion.
const CAPTURED_LINE_STEPS: [usize; 4] = [8, 4, 2, 0];

static TESTS_RUN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Tests run:\s*(\d+),\s*Failures:\s*(\d+),\s*Errors:\s*(\d+),\s*Skipped:\s*(\d+)")
        .unwrap()
});

/// The name may hold spaces: a parameter list (`test(Mojo, Path)`), a
/// parameterized invocation (`test(String)[2] a b`), a Spock feature.
static FAILURE_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[ERROR\]\s+(\S+\.\S.*?)\s+--\s+Time elapsed:.*<<<\s+(FAILURE|ERROR)!").unwrap()
});

/// A test Surefire lists under a failing class although it passed: the
/// failure header's shape without the `<<<`.
static PASSED_IN_FAILED_CLASS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[ERROR\]\s+\S+\.\S.*?\s+--\s+Time elapsed: [^<]*$").unwrap());

/// Where Surefire/Failsafe wrote the reports of the module that failed:
/// `See <dir> for the individual test results.` (`Please refer to` before 3.x).
static REPORT_DIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:See|Please refer to)\s+(\S.*?)\s+for the individual test results").unwrap()
});

/// Parse `Total time: <value>` from a Maven line already passed through
/// `strip_maven_prefix`. Returns the trimmed value borrowed from the input.
fn parse_total_time(stripped: &str) -> Option<&str> {
    TOTAL_TIME_RE
        .captures(stripped)
        .and_then(|caps| caps.get(1).map(|m| m.as_str().trim()))
}

// ---------------------------------------------------------------------------
// State machine parser for mvn test output
// ---------------------------------------------------------------------------

pub(super) const MAX_DETAIL_LINES: usize = 3;

/// `Caused by:` headers kept per failure, on top of MAX_DETAIL_LINES. The
/// root cause is what agents dig for after a failure — usage analysis showed
/// repeated `grep 'Caused by'` follow-ups on tee logs when it was cut off.
const MAX_CAUSE_LINES: usize = 4;

pub(super) const MAX_FAILURES_SHOWN: usize = 10;

pub(super) const MAX_LINE_LENGTH: usize = 200;

/// Bound on the message collected for one failure before the render caps
/// it — a library dumping its state into an exception message must not
/// grow the parser's buffer without limit.
const MAX_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq)]
enum TestParseState {
    Preamble,
    Testing,
    Summary,
    Done,
}

struct FailureEntry {
    name: String,
    details: Vec<String>,
    /// How many of `details` are `Caused by:` headers — they are capped
    /// separately from regular detail lines (see `MAX_CAUSE_LINES`).
    cause_lines: usize,
    /// Still between the exception header and its first frame: the lines
    /// there are the message, appended to the header (`details[0]`).
    in_message: bool,
}

/// Parse the four count fields from a `TESTS_RUN_RE` captures. The regex
/// guarantees four numeric groups so defaulting to 0 is only a safety net.
fn parse_counts(caps: &regex::Captures) -> TestSummary {
    TestSummary {
        run: caps.get(1).map_or(0, |m| m.as_str().parse().unwrap_or(0)),
        failures: caps.get(2).map_or(0, |m| m.as_str().parse().unwrap_or(0)),
        errors: caps.get(3).map_or(0, |m| m.as_str().parse().unwrap_or(0)),
        skipped: caps.get(4).map_or(0, |m| m.as_str().parse().unwrap_or(0)),
    }
}

/// Discover surefire/failsafe report directories under `cwd`.
///
/// Maven multi-module reactors write reports under each module's own
/// `target/` directory (`<cwd>/<module>/target/surefire-reports/`).
/// Single-module builds use `<cwd>/target/surefire-reports/`. We probe
/// both and return every directory that exists, so reactor and `-pl`
/// runs from the repo root surface failure details.
///
/// Walk depth is limited to 1 (direct child modules). A failing module
/// below that is found through [`report_dirs`].
fn discover_report_dirs(cwd: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut surefire: Vec<PathBuf> = Vec::new();
    let mut failsafe: Vec<PathBuf> = Vec::new();

    let mut probe_target = |target: PathBuf| {
        let sf = target.join("surefire-reports");
        if sf.is_dir() {
            surefire.push(sf);
        }
        let fs = target.join("failsafe-reports");
        if fs.is_dir() {
            failsafe.push(fs);
        }
    };

    // Single-module / direct: cwd/target/...
    probe_target(cwd.join("target"));

    // Reactor modules: cwd/<module>/target/...
    let Ok(entries) = std::fs::read_dir(cwd) else {
        return (surefire, failsafe);
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Skip dot-dirs, the cwd-level target itself (already probed),
        // and well-known non-module dirs to keep the walk cheap.
        if name.starts_with('.')
            || name == "target"
            || name == "src"
            || name == "node_modules"
            || name == "build"
            || name == "out"
        {
            continue;
        }
        probe_target(path.join("target"));
    }

    (surefire, failsafe)
}

/// The report directories under `cwd` ([`discover_report_dirs`]) plus those
/// the failing plugin named in `raw`, which the depth-1 walk misses for a
/// nested module (`-pl tools/plugin`) or a build started with `-f`.
fn report_dirs(cwd: &Path, raw: &str) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut surefire, mut failsafe) = discover_report_dirs(cwd);
    let clean = strip_ansi(raw);
    for caps in REPORT_DIR_RE.captures_iter(&clean) {
        let dir = PathBuf::from(caps.get(1).map_or("", |m| m.as_str()));
        let dirs = if dir.ends_with("failsafe-reports") {
            &mut failsafe
        } else {
            &mut surefire
        };
        // Resolved, so a directory named through a symlink is not read twice.
        let Ok(resolved) = dir.canonicalize() else {
            continue;
        };
        let known = |d: &PathBuf| d.canonicalize().is_ok_and(|d| d == resolved);
        if resolved.is_dir() && !dirs.iter().any(known) {
            dirs.push(dir);
        }
    }
    (surefire, failsafe)
}

/// Module name for a report dir: the path of `dir` relative to `cwd`, down to
/// its `target/` ("services/target/surefire-reports" -> "services",
/// "tools/plugin/target/…" -> "tools/plugin"); `None` for the root-level
/// `target/` or when the dir is outside `cwd`.
fn module_for_dir(dir: &std::path::Path, cwd: &std::path::Path) -> Option<String> {
    let rel = dir.strip_prefix(cwd).ok()?;
    let parts: Vec<&str> = rel
        .components()
        .map(|c| c.as_os_str().to_str())
        .take_while(|name| *name != Some("target"))
        .collect::<Option<_>>()?;
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Parse every report dir and merge results into one `SurefireResult`.
/// Returns `None` only when no dir produced any output.
fn collect_reports(
    dirs: &[PathBuf],
    scope: &ReportScope,
    app_packages: &[String],
    cwd: &std::path::Path,
) -> Option<SurefireResult> {
    let mut merged: Option<SurefireResult> = None;
    for dir in dirs {
        let Some(r) = surefire_reports::parse_dir(dir, Some(scope), app_packages) else {
            continue;
        };
        let module = module_for_dir(dir, cwd);
        let mut r = r;
        for s in r.suites.iter_mut() {
            s.module = module.clone();
        }
        match &mut merged {
            Some(acc) => {
                acc.summary.add(&r.summary);
                acc.failures.extend(r.failures);
                acc.suites.extend(r.suites);
                acc.skipped_tests.extend(r.skipped_tests);
                acc.files_read += r.files_read;
                acc.files_skipped_stale += r.files_skipped_stale;
                acc.files_malformed += r.files_malformed;
            }
            None => merged = Some(r),
        }
    }
    merged
}

/// What rendering a test run needs from outside its output: read once by the
/// runner, so the render itself stays pure apart from reading the reports.
pub(crate) struct RunContext {
    /// Application packages (`pom_groupid::detect`); empty keeps the legacy
    /// framework-frame whitelist alone.
    pub(crate) app_packages: Vec<String>,
    /// Where to look for this run's Surefire/Failsafe reports. `None` renders
    /// the stdout alone and never looks — a piped log, an audit, a test of the
    /// text path.
    pub(crate) reports: Option<ReportLookup>,
}

/// Where a run's reports live and when the run started (see [`ReportScope`]).
pub(crate) struct ReportLookup {
    pub(crate) root: PathBuf,
    pub(crate) started_at: std::time::SystemTime,
}

impl RunContext {
    /// Context of a run about to start in the user's working directory.
    pub(super) fn for_run(binary: MvnBinary, look_for_reports: bool) -> Self {
        let started_at = std::time::SystemTime::now();
        let root = crate::core::user_dirs::current_dir().unwrap_or_else(|e| {
            eprintln!("rtk {binary}: could not determine cwd: {e}");
            PathBuf::from(".")
        });
        let app_packages = crate::cmds::jvm::pom_groupid::detect(&root);
        Self {
            app_packages,
            reports: look_for_reports.then_some(ReportLookup { root, started_at }),
        }
    }

    /// No application packages, no reports: the stdout alone.
    #[cfg(test)]
    pub(crate) fn text_only() -> Self {
        Self {
            app_packages: Vec::new(),
            reports: None,
        }
    }
}

/// Render a test run's stdout: the text filter, then — when the context says
/// where — this run's XML reports. The one entry the test runners share.
pub(super) fn render_test_run(raw: &str, ctx: &RunContext) -> Enriched {
    enrich_test_run(parse_test_run(raw, &ctx.app_packages), raw, ctx)
}

/// The report half of [`render_test_run`], for a caller that parsed the
/// test stdout itself (a multi-goal run's test segments). `raw` is the whole
/// run's stdout: its `Running` lines scope the reports.
///
/// Delegated output is left as its filter rendered it: the run produced no
/// test result, so no report can belong to it.
pub(super) fn enrich_test_run(result: TestFilterResult, raw: &str, ctx: &RunContext) -> Enriched {
    let Some(lookup) = &ctx.reports else {
        return Enriched::plain(result.into_text());
    };
    let reports = || {
        let scope = ReportScope::for_run(lookup.started_at, raw);
        read_reports(&lookup.root, raw, &scope, &ctx.app_packages)
    };
    match result {
        TestFilterResult::Delegated(text) => Enriched::plain(text),
        TestFilterResult::Tests(outcome) => {
            let (sf, fs) = reports();
            let (sf, fs) = (sf.as_ref(), fs.as_ref());
            let text = outcome.render_text(true);
            let digest = render_classes_digest(sf, fs, &outcome.printed_markers());
            if outcome.passed() {
                // Fallback invariant: no parsed reports -> summary unchanged, silently.
                if digest.is_none() {
                    return Enriched::plain(text);
                }
                let (surefire, failsafe) = outcome.aggregate_blocks();
                let (text, reference) =
                    render_pass_inline(&surefire, failsafe.as_deref(), true, sf, fs);
                return Enriched {
                    text,
                    digest,
                    reference,
                };
            }
            if sf.is_none() && fs.is_none() {
                return Enriched::plain(format!("{text}\n{NO_REPORTS_WARNING}"));
            }
            Enriched {
                text: render_enriched(&text, &outcome.render_text(false), sf, fs),
                reference: digest.is_some(),
                digest,
            }
        }
        TestFilterResult::NoTests(run) => {
            if run.skipped {
                return Enriched::plain(run.render(NO_TESTS_LINE));
            }
            let (sf, fs) = reports();
            let (sf, fs) = (sf.as_ref(), fs.as_ref());
            if sf.is_none() && fs.is_none() {
                return Enriched::plain(run.render(NO_TESTS_HINT_LINE));
            }
            let digest = render_classes_digest(sf, fs, &PluginMarkers::default());
            Enriched {
                text: render_enriched(NO_TESTS_LINE, NO_TESTS_LINE, sf, fs),
                reference: digest.is_some(),
                digest,
            }
        }
        TestFilterResult::TestsThenMojoFailure(mut parts) => {
            match enrich_tests_part(&mut parts, raw, ctx) {
                Some(tests) => {
                    parts.tests = tests.text;
                    Enriched {
                        text: compose_multi(&parts),
                        digest: tests.digest,
                        reference: tests.reference,
                    }
                }
                None => Enriched::plain(compose_multi(&parts)),
            }
        }
    }
}

/// The test part of a run split per plugin, enriched from this run's
/// reports; `None` when the run printed no test result.
pub(super) fn enrich_tests_part(
    parts: &mut MultiParts,
    raw: &str,
    ctx: &RunContext,
) -> Option<Enriched> {
    let run = parts.tests_run.take()?;
    if parts.tests.trim().is_empty() {
        return None;
    }
    Some(enrich_test_run(run, raw, ctx))
}

/// Appended to a failed run's summary when no report of this run was found.
const NO_REPORTS_WARNING: &str = "[WARNING] no XML reports under target/surefire-reports/";

/// This run's Surefire and Failsafe reports: those under `root`, reactor
/// modules included, and those its stdout `raw` names.
fn read_reports(
    root: &Path,
    raw: &str,
    scope: &ReportScope,
    app_packages: &[String],
) -> (Option<SurefireResult>, Option<SurefireResult>) {
    let (sf_dirs, fs_dirs) = report_dirs(root, raw);
    let sf = collect_reports(&sf_dirs, scope, app_packages, root);
    let fs = collect_reports(&fs_dirs, scope, app_packages, root);
    // Class scoping matched nothing although the run announced classes: the
    // `Running` lines carry phrased names (`usePhrasedClassNameInRunning`),
    // not class names. Fall back to the time window rather than lose every
    // report. Qualified names that match nothing mean this run wrote no
    // report (a crashed fork), and the window alone would admit a concurrent
    // build's.
    if scope.suites_are_phrased() && counts(sf.as_ref()).0 + counts(fs.as_ref()).0 == 0 {
        let unscoped = scope.without_suites();
        return (
            collect_reports(&sf_dirs, &unscoped, app_packages, root),
            collect_reports(&fs_dirs, &unscoped, app_packages, root),
        );
    }
    (sf, fs)
}

/// Result of enrichment: the (possibly extended) text summary plus optional
/// digest content to write next to the tee log.
pub(crate) struct Enriched {
    pub(crate) text: String,
    /// Digest file content; `None` -> nothing to write.
    pub(crate) digest: Option<String>,
    /// Append a "[full per-class report: <path>]" line after writing the digest.
    pub(crate) reference: bool,
}

impl Enriched {
    /// Text alone: no digest to write, no reference line.
    fn plain(text: String) -> Self {
        Self {
            text,
            digest: None,
            reference: false,
        }
    }
}

/// Write the class digest (if any) through the tee infrastructure and append
/// the `[full per-class report: <path>]` reference line when the inline
/// output doesn't carry the full breakdown. Falls back to the enriched text
/// unchanged when tee is disabled or the write fails — the summary must
/// never degrade.
pub(super) fn finalize_enriched(enriched: Enriched, tee_label: &str) -> String {
    let Some(digest) = enriched.digest else {
        return enriched.text;
    };
    let slug = format!("{tee_label}_classes");
    match crate::core::tee::force_tee_display(&digest, &slug) {
        Some(path) if enriched.reference => {
            format!("{}\n[full per-class report: {}]", enriched.text, path)
        }
        _ => enriched.text,
    }
}

// ---------------------------------------------------------------------------
// Pure renderers for pass-run enrichment (Task 4)
// ---------------------------------------------------------------------------

const MAX_INLINE_CLASSES: usize = 5;

const MAX_INLINE_SKIPPED: usize = 3;

fn short_class(fqcn: &str) -> &str {
    fqcn.rsplit('.').next().unwrap_or(fqcn)
}

fn all_suites<'a>(
    surefire: Option<&'a SurefireResult>,
    failsafe: Option<&'a SurefireResult>,
) -> Vec<&'a surefire_reports::SuiteStat> {
    surefire
        .into_iter()
        .chain(failsafe)
        .flat_map(|r| r.suites.iter())
        .collect()
}

fn all_skipped<'a>(
    surefire: Option<&'a SurefireResult>,
    failsafe: Option<&'a SurefireResult>,
) -> Vec<&'a surefire_reports::SkippedTest> {
    surefire
        .into_iter()
        .chain(failsafe)
        .flat_map(|r| r.skipped_tests.iter())
        .collect()
}

/// Condensed per-class report written next to the tee log. `None` when no
/// suites were parsed (nothing worth writing).
///
/// The digest is written on every enriched run but billed only when an agent
/// opens it, so its format is tuned for being *read under a question* rather
/// than for size. Two properties earn their bytes, both learned from a real
/// 2026-08-25 session where an agent diffed two digests to explain a
/// 1243 -> 1238 test drop and got back two ~7 kB "modified" lines for 3913
/// billed tokens:
///
/// * **line-scoped** — one class per line, so a one-class delta diffs as one
///   line and `grep <Class>` returns that class instead of every class in its
///   module. The old format comma-joined a module's classes onto a single
///   line, which made both useless.
/// * **stable** — sorted by FQCN and carrying no elapsed time, so re-running
///   the same suite yields a byte-identical digest. Per-class timings drift
///   every run and would have marked every line modified on their own.
///
/// Module grouping goes with the timings: the FQCN identifies the class, and
/// a `module:` header line has no Maven-native equivalent to reconstruct.
///
/// With both plugin markers known (a `verify` run that printed them) the
/// digest mirrors the inline render: each plugin's marker, its own aggregate
/// line, then its classes — so "which of these are integration tests" is
/// answered by the grouping, and the per-plugin `Tests run:` lines agents
/// grep for are there.
fn render_classes_digest(
    surefire: Option<&SurefireResult>,
    failsafe: Option<&SurefireResult>,
    markers: &PluginMarkers,
) -> Option<String> {
    let mut suites = all_suites(surefire, failsafe);
    if suites.is_empty() {
        return None;
    }
    let mut skipped = all_skipped(surefire, failsafe);
    if let (true, Some(sf), Some(fs)) = (markers.is_dual(), surefire, failsafe) {
        let mut out = String::new();
        for (marker, result) in [(&markers.surefire, sf), (&markers.failsafe, fs)] {
            if let Some(m) = marker {
                out.push_str(m);
                out.push('\n');
            }
            out.push_str(&aggregate_line(&result.summary));
            out.push('\n');
            let mut group: Vec<_> = result.suites.iter().collect();
            group.sort_by(|a, b| a.class_name.cmp(&b.class_name));
            for s in group {
                push_digest_class_line(&mut out, s);
            }
        }
        push_digest_skipped(&mut out, &mut skipped);
        return Some(out);
    }
    // Maven-native aggregate line: agents grep tee logs with Maven's own
    // summary pattern, so the header must match it verbatim — no RTK label,
    // no goal prose. (The digest's own file-reference note lives in
    // `finalize_enriched`'s "[full per-class report: <path>]" line, not
    // here, so this header stays a pure Maven-native aggregate — keeping the
    // pre-existing `digest_header_uses_maven_native_format` regex, which
    // anchors on `Skipped: N` at end-of-line, passing.)
    let mut summary = surefire_reports::TestSummary::default();
    if let Some(sf) = surefire {
        summary.add(&sf.summary);
    }
    if let Some(fs) = failsafe {
        summary.add(&fs.summary);
    }
    let mut out = aggregate_line(&summary);
    out.push('\n');

    // One line per class, sorted by FQCN, in surefire's own
    // `Tests run: N -- in <FQCN>` shape (the same one `render_pass_inline`
    // reconstructs). Sorting is by class name rather than by the rendered
    // line so a class whose test count changes keeps its position.
    suites.sort_by(|a, b| a.class_name.cmp(&b.class_name));
    for s in &suites {
        push_digest_class_line(&mut out, s);
    }
    push_digest_skipped(&mut out, &mut skipped);
    Some(out)
}

/// Surefire's own per-class line, with the zero-valued `Skipped` field
/// trimmed on a clean class. Shared by the digest and the inline breakdown so
/// the two can never drift into different shapes — and so a class is described
/// by exactly one line on both surfaces, counts included.
fn class_line(s: &surefire_reports::SuiteStat) -> String {
    if s.skipped > 0 {
        format!(
            "[INFO] Tests run: {}, Skipped: {} -- in {}",
            s.tests, s.skipped, s.class_name
        )
    } else {
        format!("[INFO] Tests run: {} -- in {}", s.tests, s.class_name)
    }
}

fn push_digest_class_line(out: &mut String, s: &surefire_reports::SuiteStat) {
    out.push_str(&class_line(s));
    out.push('\n');
}

fn push_digest_skipped(out: &mut String, skipped: &mut [&surefire_reports::SkippedTest]) {
    if skipped.is_empty() {
        return;
    }
    // Sorted for the same reason as the suites: surefire emits skips in
    // fork-completion order, which would otherwise reshuffle the block
    // between two identical runs.
    skipped.sort_by(|a, b| (&a.class, &a.method).cmp(&(&b.class, &b.method)));
    out.push_str("skipped:\n");
    for st in skipped.iter() {
        match &st.reason {
            Some(reason) => {
                writeln!(
                    out,
                    "  {}.{} — {}",
                    short_class(&st.class),
                    st.method,
                    reason
                )
                .ok();
            }
            None => {
                writeln!(out, "  {}.{}", short_class(&st.class), st.method).ok();
            }
        }
    }
}

/// Hybrid inline rendering for passing runs. Returns the (possibly extended)
/// summary and whether the digest reference line is required — true when the
/// class list or skipped names exceed the inline caps.
///
/// `head` is the aggregate block — on a dual render the surefire part, with
/// the failsafe part (its marker and total) in `failsafe_block`; `footer`
/// says whether the summary ended in `BUILD SUCCESS`.
fn render_pass_inline(
    head: &str,
    failsafe_block: Option<&str>,
    footer: bool,
    surefire: Option<&SurefireResult>,
    failsafe: Option<&SurefireResult>,
) -> (String, bool) {
    let suites = all_suites(surefire, failsafe);
    let skipped = all_skipped(surefire, failsafe);
    let needs_reference = suites.len() > MAX_INLINE_CLASSES || skipped.len() > MAX_INLINE_SKIPPED;
    let inline_classes = !suites.is_empty() && suites.len() <= MAX_INLINE_CLASSES;
    let inline_skipped = !skipped.is_empty() && skipped.len() <= MAX_INLINE_SKIPPED;

    // Per-plugin breakdown, in surefire's own per-class line shape
    // (reactor-suppressed), zero-valued fields trimmed on a clean pass.
    let breakdown = |result: Option<&SurefireResult>| -> String {
        let mut block = String::new();
        if let Some(r) = result {
            // Always one line per *class*, never one per skipped test: two
            // skips in the same class are one class, and surefire's line shape
            // has no slot for a method name. The class line already carries the
            // skipped count, so the two cases only differ in which classes the
            // caps allow through — all of them, or just the ones with skips.
            let suites = r.suites.iter().filter(|s| inline_classes || s.skipped > 0);
            if inline_classes || inline_skipped {
                for s in suites {
                    write!(block, "\n{}", class_line(s)).ok();
                }
            }
        }
        block
    };

    // A dual render (surefire and failsafe totals under their markers) gets
    // each plugin's classes under its own total: surefire's before the
    // failsafe marker, failsafe's at the end. The breakdown slots in before
    // the maven-native "BUILD SUCCESS" footer, which stays the last line.
    let mut out = match failsafe_block {
        Some(failsafe_block) => format!(
            "{head}{}\n{failsafe_block}{}",
            breakdown(surefire),
            breakdown(failsafe)
        ),
        None => format!("{head}{}{}", breakdown(surefire), breakdown(failsafe)),
    };
    if footer {
        out.push_str("\n[INFO] BUILD SUCCESS");
    }
    (out, needs_reference)
}

/// A failed (or test-less) run's summary with its XML failures, footer and
/// hints. `summary` is the stdout render; `summary_without_failures` the
/// same without the failures stdout listed, used when XML lists its own.
fn render_enriched(
    summary: &str,
    summary_without_failures: &str,
    surefire: Option<&SurefireResult>,
    failsafe: Option<&SurefireResult>,
) -> String {
    let full = render_enriched_capped(summary, summary_without_failures, surefire, failsafe, None);
    let has_output = [surefire, failsafe].into_iter().flatten().any(|r| {
        r.failures
            .iter()
            .any(|f| f.test_output.as_deref().is_some_and(|o| !o.is_empty()))
    });
    if full.len() <= RENDER_BUDGET || !has_output {
        return full;
    }
    // Shrink every failure's captured output alike, so each failure keeps its
    // name, message and frames instead of the host cutting whole ones out.
    let mut capped = full;
    for cap in CAPTURED_LINE_STEPS {
        capped = render_enriched_capped(
            summary,
            summary_without_failures,
            surefire,
            failsafe,
            Some(cap),
        );
        if capped.len() <= RENDER_BUDGET {
            break;
        }
    }
    capped
}

fn render_enriched_capped(
    summary: &str,
    summary_without_failures: &str,
    surefire: Option<&SurefireResult>,
    failsafe: Option<&SurefireResult>,
    captured_cap: Option<usize>,
) -> String {
    let sf_has_failures = surefire.is_some_and(|sf| !sf.failures.is_empty());
    let fs_has_failures = failsafe.is_some_and(|fs| !fs.failures.is_empty());

    // XML enrichment is authoritative (stack trace, captured output) — drop the
    // text filter's `Failures:` block to avoid duplicating the same failures.
    let mut out = if sf_has_failures || fs_has_failures {
        summary_without_failures.to_string()
    } else {
        summary.to_string()
    };

    if let Some(sf) = surefire
        && !sf.failures.is_empty()
    {
        out.push_str("\n\n[ERROR] Failures:\n");
        render_failure_block_capped(&mut out, &sf.failures, captured_cap);
    }

    if let Some(fs) = failsafe
        && !fs.failures.is_empty()
    {
        out.push_str("\n\n[ERROR] Integration failures:\n");
        render_failure_block_capped(&mut out, &fs.failures, captured_cap);
    }

    let footer = render_footer(surefire, failsafe);
    if !footer.is_empty() {
        out.push_str("\n\n");
        out.push_str(&footer);
    }

    // `!out.contains(...)`: the text filter appends the same hint from stdout;
    // it normally sits past the stripped `Failures:` block, but a run whose
    // text pass rendered no failure header keeps it — don't double it.
    if (has_stale_ecj_failures(surefire) || has_stale_ecj_failures(failsafe))
        && !out.contains(STALE_ECJ_HINT)
    {
        out.push_str("\n\n");
        out.push_str(STALE_ECJ_HINT);
    }

    out
}

#[cfg(test)]
pub(super) fn render_failure_block(out: &mut String, failures: &[TestFailure]) {
    render_failure_block_capped(out, failures, None);
}

fn render_failure_block_capped(
    out: &mut String,
    failures: &[TestFailure],
    captured_cap: Option<usize>,
) {
    let shown = failures.iter().take(MAX_FAILURES_PER_SOURCE);
    // Diagnostic-body identity -> name of the first test that rendered it.
    // One broken dependency routinely fails many tests with the same cause;
    // the repeated bodies were 74% of a real 7-failure render.
    let mut seen_bodies: Vec<(String, String)> = Vec::new();
    for f in shown {
        // Maven's per-test marker — agents grep for `<<< FAILURE` / `FAILURE!`
        // to list failing test names. Every line keeps the `[ERROR]` prefix
        // so retained/reconstructed output stays greppable like Maven's own.
        writeln!(
            out,
            "[ERROR]   {}.{} <<< FAILURE!",
            f.test_class, f.test_method
        )
        .ok();
        // Spring's own words for a cascade: the context already failed for an
        // earlier test in this run and it is "skipping repeated attempt". The
        // trace and captured output are then a verbatim repeat of the first
        // failure's — a Spring Boot suite routinely turns one broken context
        // into a dozen of these. The name line still lands (agents grep it);
        // only the repeated body is dropped, so every emitted line stays a
        // native subset with no invented prose.
        // A cascade renders no body, so its label IS its body — and Spring
        // prints that label identically (down to the context's identity hash)
        // for every test after the first, ~230 chars each. Signing it on the
        // label collapses the repeats onto the same elision reference the
        // deduped bodies use; a different context has a different hash and so
        // keeps its own label.
        let signature = if is_context_failure_cascade(f) {
            failure_kind_label(f).map(|label| format!("[cascade] {label}"))
        } else {
            failure_body_signature(f)
        };
        let repeat_of = signature.as_ref().and_then(|sig| {
            seen_bodies
                .iter()
                .find(|(s, _)| s == sig)
                .map(|(_, first)| first.clone())
        });
        match repeat_of {
            // The label is part of the signature, so a repeat's label is
            // identical to the one printed above it — and an `Unresolved
            // compilation problem` label is two lines of javac text that a
            // real run repeated 13 times. The reference carries it instead.
            Some(first) => {
                // Elision reference in the `... ` marker family — the full
                // body is above under the named test.
                writeln!(out, "[ERROR]       ... same failure as {first} above").ok();
            }
            None => {
                // Above what the test failed with: a report is often read from
                // its end (`| tail -15`), and of 84 real ones with a captured
                // block (2026-11 and 12) the last 15 lines had a failure's
                // message in 40 with the block below it, and have it in 73.
                if !is_context_failure_cascade(f) {
                    render_captured_output(out, f, captured_cap);
                }
                // A multi-line message tags every line, as the stdout path
                // does: agents grep the render by its level prefix.
                if let Some(kind_label) = failure_kind_label(f) {
                    let frames_in_trace = label_frames_repeat_trace(&kind_label, f);
                    for line in kind_label.lines() {
                        // AssertJ's cut-frames note is a hint to reconfigure
                        // AssertJ, never a diagnostic. Since a message runs up
                        // to the frames that close the trace (stack_trace's
                        // `segment`), AssertJ's frames are the message's and
                        // are printed here, once; the note goes either way.
                        if ASSERTJ_REMAINING_FRAMES_RE.is_match(line)
                            || frames_in_trace && is_label_frame_line(line)
                        {
                            continue;
                        }
                        writeln!(out, "[ERROR]     {line}").ok();
                    }
                }
                if let Some(sig) = signature {
                    seen_bodies.push((sig, format!("{}.{}", f.test_class, f.test_method)));
                }
                if !is_context_failure_cascade(f) {
                    render_trace(out, f);
                }
            }
        }
        out.push('\n');
    }
    // Past the body cap the names alone still carry most of the value: they
    // are what the agent greps for, and one line is far cheaper than the
    // follow-up read of the tee log that a bare counter provokes.
    let named: Vec<&TestFailure> = failures
        .iter()
        .skip(MAX_FAILURES_PER_SOURCE)
        .take(MAX_FAILURE_NAMES)
        .collect();
    for f in &named {
        writeln!(
            out,
            "[ERROR]   {}.{} <<< FAILURE!",
            f.test_class, f.test_method
        )
        .ok();
    }
    let listed = MAX_FAILURES_PER_SOURCE + named.len();
    if failures.len() > listed {
        writeln!(
            out,
            "[ERROR]   ... +{} more failures",
            failures.len() - listed
        )
        .ok();
    }
}

/// One failure's diagnostic body, without the label between its two parts.
#[cfg(test)]
fn render_failure_body(out: &mut String, f: &TestFailure) {
    render_captured_output(out, f, None);
    render_trace(out, f);
}

/// AssertJ's note for the frames it cut from a message
/// (`...(85 remaining lines not displayed - this can be changed with
/// Assertions.setMaxStackTraceElementsDisplayed)`).
static ASSERTJ_REMAINING_FRAMES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\.\.\.\(\d+ remaining lines not displayed").unwrap());

/// A frame line, or AssertJ's cut-frames note, inside a failure message.
fn is_label_frame_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("at ") && stack_trace::is_frame_like(t) || ASSERTJ_REMAINING_FRAMES_RE.is_match(t)
}

/// True when the frames a failure message carries are rendered again by the
/// trace below it. AssertJ's `isInstanceOf` / `hasMessage…` print the actual
/// exception's top frames into the message, and surefire writes that message
/// into the trace too, so the compactor renders the same throw site a second
/// time (23.3k chars over 23 real renders of 2026-11-12..20). Judged on the
/// message's first frame — the throw site — so a message whose frames say
/// something the trace does not keeps them.
fn label_frames_repeat_trace(label: &str, f: &TestFailure) -> bool {
    let Some(trace) = &f.stack_trace else {
        return false;
    };
    let Some(first) = label
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("at ") && stack_trace::is_frame_like(l))
    else {
        return false;
    };
    trace
        .lines()
        .iter()
        .any(|(part, l)| *part == Part::Frame && l.trim() == first)
}

/// Render the enriched stack trace of one failure, under its label.
fn render_trace(out: &mut String, f: &TestFailure) {
    let lines = f.stack_trace.as_ref().map(Trace::lines).unwrap_or_default();
    // Surefire repeats the message in the trace header, so the label line
    // right above already said it: `AssertionError: Status expected:<400>`
    // then `java.lang.AssertionError: Status expected:<400>`. Drop the header
    // only when it adds nothing — same type, and a message the label already
    // carries in full (a header that says MORE, because surefire truncated
    // the message attribute, stays). A multi-line message makes the header a
    // block of lines, judged as a whole.
    let header_len = lines
        .iter()
        .take_while(|(part, _)| matches!(part, Part::Header | Part::Message | Part::MessageElision))
        .count();
    let header = f
        .stack_trace
        .as_ref()
        .map(Trace::header_text)
        .unwrap_or_default();
    let skip = if header_len > 0 && header_duplicates_label(&header, f) {
        header_len
    } else {
        0
    };
    for (_, line) in &lines[skip..] {
        writeln!(out, "[ERROR]       {line}").ok();
    }
}

/// Render what the test of one failure printed — with `captured_cap`, only its
/// last lines behind one `... (N lines truncated)` marker.
fn render_captured_output(out: &mut String, f: &TestFailure, captured_cap: Option<usize>) {
    // Cause headers the trace has. When a Spring context fails the framework
    // *logs* the same chain into `<system-out>`, so the report carries it
    // twice — once in `<failure>` (rendered below, elided) and once verbatim
    // in the captured block. Only repeats of the same cause are dropped: a
    // captured chain that says something the trace does not is the reason the
    // block is shown at all.
    let lines = f.stack_trace.as_ref().map(Trace::lines).unwrap_or_default();
    let trace_causes: HashSet<&str> = lines
        .iter()
        .map(|(part, line)| (part, line.trim()))
        // A nested cause sits in a `Suppressed:` block, among the frames.
        .filter(|(part, t)| {
            **part == Part::Cause || **part == Part::Frame && t.starts_with("Caused by:")
        })
        .map(|(_, t)| t)
        .collect();
    let root_cause = f.stack_trace.as_ref().and_then(Trace::root_cause_line);
    if let Some(output) = f.test_output.as_deref().filter(|s| !s.is_empty()) {
        let kept: Vec<&str> = output
            .lines()
            .filter(|l| !repeats_a_trace_cause(l, &trace_causes, root_cause))
            .collect();
        // Dropping the repeats can empty the block; a bare header would then
        // read as "the test logged nothing", which is not what happened.
        if kept.iter().any(|l| !l.trim().is_empty()) {
            writeln!(out, "[ERROR]     captured output:").ok();
            let lines = trim_blank_edges(&kept);
            let lines = match captured_cap {
                Some(cap) => keep_captured_tail(lines, cap),
                None => lines.iter().map(|l| l.to_string()).collect(),
            };
            for line in lines {
                writeln!(out, "[ERROR]       {line}").ok();
            }
        }
    }
}

/// True when a captured-output line is the same cause a line of the trace
/// below renders.
///
/// Exact matching alone could never catch the common case: the trace's copy
/// comes through `truncate_header` at 200 chars while the framework logs the
/// message whole, so the two differ by a `...` suffix and everything past it.
/// A real 2026-09-17 auth run (`CustomFieldPersistenceTest`) spent 2.3k of a
/// 5.6k-char render on four such near-duplicates. The trace's copy is the one
/// kept: it is the one rtk's truncation policy is applied to, and the root
/// cause there already gets the wider two-ended budget.
///
/// `root_cause` is the root's line as it was thrown. One that compares two
/// values may be in the trace only from where they differ: what stands before
/// that, another cause of the type may have as well, and the values of two
/// records may differ in what the trace leaves out alone.
fn repeats_a_trace_cause(
    line: &str,
    trace_causes: &HashSet<&str>,
    root_cause: Option<&str>,
) -> bool {
    let t = line.trim();
    if trace_causes.contains(t) || root_cause == Some(t) {
        return true;
    }
    if !t.starts_with("Caused by:") {
        return false;
    }
    // A truncated header ends in `...`; a middle-elided one carries ` ... `.
    // Both leave a prefix long enough to identify the cause on its own.
    let mut causes = trace_causes.iter();
    causes.any(|cause| {
        if stack_trace::leaves_out_shared(cause) {
            return false;
        }
        cause
            .split(" ... ")
            .next()
            .and_then(|head| head.strip_suffix("...").or(Some(head)))
            .is_some_and(|head| head.len() >= MIN_CAUSE_PREFIX_MATCH && t.starts_with(head))
    })
}

/// How much of a truncated cause header must line up before a captured line
/// counts as the same cause. A `Caused by: <type>: ` prefix is shared by every
/// cause in a Spring cascade, so the overlap has to reach into the message.
const MIN_CAUSE_PREFIX_MATCH: usize = 80;

/// Drop leading and trailing blank lines left behind after filtering.
/// `... (N lines truncated)` / `... (N repeated log lines omitted)` — markers
/// already standing for `N` captured lines.
static CAPTURED_ELISION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\.\.\. \((\d+) (?:lines truncated|repeated log lines? omitted)\)$").unwrap()
});

/// The last `cap` captured lines behind one `... (N lines truncated)` marker,
/// `N` counting the lines earlier markers in the cut stood for. The MockMvc
/// `Resolved Exception:` pair is pulled back out of the cut, as on the first
/// truncation.
fn keep_captured_tail(lines: &[&str], cap: usize) -> Vec<String> {
    if lines.len() <= cap {
        return lines.iter().map(|l| l.to_string()).collect();
    }
    let (cut, tail) = lines.split_at(lines.len() - cap);
    let rescued = surefire_reports::rescued_from_cut(cut);
    let dropped: usize = cut
        .iter()
        .map(|l| {
            CAPTURED_ELISION_RE
                .captures(l.trim())
                .and_then(|c| c[1].parse().ok())
                .unwrap_or(1)
        })
        .sum::<usize>()
        - rescued.len();
    std::iter::once(format!("... ({dropped} lines truncated)"))
        .chain(rescued.iter().chain(tail).map(|l| l.to_string()))
        .collect()
}

fn trim_blank_edges<'s, 'a>(lines: &'s [&'a str]) -> &'s [&'a str] {
    let start = lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(start, |i| i + 1);
    &lines[start..end]
}

/// True when a stack trace's header line says nothing the failure's own label
/// line has not already said: the simple type names match and the header's
/// message is either empty or a prefix of the label's (surefire truncates the
/// message attribute with a trailing `...`, and the untruncated header must
/// then survive).
///
/// `header` is the trace's text without rtk's markers (`Trace::header_text`):
/// a wrapper header cut at 200 chars of `type: message` keeps less of the
/// message than the label, cut at 200 chars of the message alone, and is then
/// a prefix of it. Spring's `Failed to load ApplicationContext for [...]`
/// rendered twice on every context failure while the cut header's `...` was
/// compared as text.
///
/// A multi-line message is judged line by line: the label and the header
/// are capped separately, so past 16 lines each elides a different middle
/// (the header carries the type's own line on top) and the two blocks never
/// match as a whole — every line the header shows must be in the label. One
/// that compares two values may start later there than in the label, which is
/// shorter by the type.
fn header_duplicates_label(header: &[&str], f: &TestFailure) -> bool {
    let header = header.join("\n");
    let header = header.trim();
    let (header_type, header_msg) = match header.split_once(':') {
        Some((ty, msg)) => (ty.trim(), msg.trim()),
        None => (header, ""),
    };
    fn simple(t: &str) -> &str {
        t.rsplit('.').next().unwrap_or(t)
    }
    let failure_type = f.failure_type.as_deref().unwrap_or("");
    if failure_type.is_empty() || simple(header_type) != simple(failure_type) {
        return false;
    }
    let label_msg = f.message.as_deref().unwrap_or("").trim();
    let said = |line: &str| {
        label_msg.contains(line)
            || label_msg
                .lines()
                .any(|whole| stack_trace::starts_later(line, whole.trim()))
    };
    header_msg
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .all(said)
}

/// `... (N lines truncated)` / `... (N chars truncated)` markers inserted by
/// the captured-output leash — the counts vary per test even when the
/// underlying output is the same, so they are excluded from the signature.
static OUTPUT_TRUNCATION_MARKER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.\.\. \(\d+ (?:lines|chars) truncated\)$").unwrap());

/// Digit runs in a captured-output line. A log block's numbers are stamps,
/// ports, pids and durations — a 2026-09-16 workspace-manager run failed four
/// tests with one NPE from one helper, and the only difference between their
/// captured blocks was a mock server's port and the clock, which was enough
/// to defeat the verbatim dedup and render all four bodies (~6k of a 10k-char
/// render). Applied to the captured output alone: the label and the exception
/// chain stay byte-exact, so `expected:<403> but was:<200>` still separates
/// two failures that differ only in an asserted number.
static VOLATILE_NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").unwrap());

/// `Type@1a2b3c4d` — a JVM identity hash. Spring names the context it failed
/// to load as `WebMergedContextConfiguration@77d4ac52 testClass = …`, so one
/// broken bean failing every test class gave each class a different header.
static IDENTITY_HASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@[0-9a-f]{6,8}\b").unwrap());

/// A signature line with what is only *where* the failure happened taken
/// out: the failing test's own class name, and identity hashes. What remains
/// — types, messages, asserted values — still has to match byte for byte.
///
/// Headers arrive already cut to a fixed raw length with `...`, so a longer
/// class name moves the cut by any amount: a cut line that named the test
/// keeps only what runs up to the end of the field holding the name — for
/// Spring, `… for [WebMergedContextConfiguration@H testClass = <test>`; the
/// `Caused by:` chain below still has to match byte for byte. A cut line that
/// did not name it is left alone — there the cut is at the same place in
/// both, and its last fragment may be the only difference.
///
/// Nor do they carry what the two values they compare share up to where they
/// differ: that is what did not fail, and a second body would read the same.
fn signature_line(line: &str, test_class: &str) -> String {
    let line = IDENTITY_HASH_RE.replace_all(line, "@H");
    let simple = test_class.rsplit('.').next().unwrap_or(test_class);
    if simple.is_empty() || !line.contains(simple) {
        return line.into_owned();
    }
    let mut line = line.replace(test_class, "<test>").replace(simple, "<test>");
    if line.ends_with("...")
        && let Some(at) = line.rfind("<test>")
    {
        let end = at + "<test>".len();
        let cut = line[end..].find(", ").map_or(end, |rel| end + rel);
        line.truncate(cut);
    }
    line
}

/// A conservative identity for a failure's diagnostic body, used to render
/// repeated bodies once. Built from the exception-chain message lines (top
/// header, `Caused by:` headers, inline assertion detail) plus the captured
/// output — with `at …` frames, frame-elision markers, and truncation
/// counters excluded, since those vary per test even when the cause is the
/// same. Returns None when the remaining identity is too weak to be safe
/// (a bare exception type with no message and no chain — there the frames
/// ARE the diagnostic, and different failures can share the type by
/// coincidence).
fn failure_body_signature(f: &TestFailure) -> Option<String> {
    let mut sig = String::new();
    // The label first: surefire routinely puts the whole diagnostic in the
    // message attribute and leaves the trace header bare (a javac
    // "Unresolved compilation problem" arrives as `java.lang.Error:`), so a
    // signature built from the trace alone read as a bare type and every
    // identical body was rendered in full — 13 of them in a real run.
    if let Some(label) = failure_kind_label(f) {
        sig.push_str(&signature_line(label.trim(), &f.test_class));
        sig.push('\n');
    }
    let mut chain_lines = 0usize;
    let mut chain_carries_message = false;
    if let Some(trace) = &f.stack_trace {
        for (part, line) in trace.lines() {
            let t = line.trim();
            // A message line is prose whatever it opens with; in the frame
            // section only what is not a frame (`Suppressed:`, a nested
            // cause) describes the chain.
            let in_chain = match part {
                Part::Header | Part::Cause | Part::Message => true,
                Part::Frame => !(t.starts_with("at ") || t.starts_with("... ")),
                Part::MessageElision | Part::Omitted => false,
            };
            if t.is_empty() || !in_chain {
                continue;
            }
            chain_lines += 1;
            chain_carries_message |= t
                .split_once(": ")
                .is_some_and(|(_, msg)| !msg.trim().is_empty());
            sig.push_str(&signature_line(t, &f.test_class));
            sig.push('\n');
        }
    }
    let mut has_output = false;
    if let Some(output) = f.test_output.as_deref() {
        // The line after a `... (N chars truncated)` marker starts wherever
        // the char budget fell — mid-line, at a different offset per test.
        let mut after_char_cut = false;
        for line in output.lines() {
            let t = line.trim();
            if OUTPUT_TRUNCATION_MARKER_RE.is_match(t) {
                after_char_cut = t.ends_with("chars truncated)");
                continue;
            }
            if std::mem::take(&mut after_char_cut) || t.is_empty() {
                continue;
            }
            has_output = true;
            let t = signature_line(t, &f.test_class);
            sig.push_str(&VOLATILE_NUMBER_RE.replace_all(&t, "N"));
            sig.push('\n');
        }
    }
    if sig.is_empty() {
        return None;
    }
    // Weak identity: bare exception types only — no message on the failure, no
    // message anywhere in the chain, no `Caused by:` depth and no captured
    // output to anchor them ("java.lang.NullPointerException"). There the
    // frames ARE the diagnostic, and unrelated failures share a type by
    // coincidence.
    let has_message = f.message.as_deref().is_some_and(|m| !m.trim().is_empty());
    if !has_message && !has_output && !chain_carries_message && chain_lines <= 1 {
        return None;
    }
    Some(sig)
}

/// True for Spring's `ApplicationContext failure threshold (N) exceeded:
/// skipping repeated attempt to load context …` — a follow-on of an earlier
/// context load failure in the same run, carrying no new diagnostic.
fn is_context_failure_cascade(f: &TestFailure) -> bool {
    f.message
        .as_deref()
        .is_some_and(|m| m.contains("ApplicationContext failure threshold"))
}

fn failure_kind_label(f: &TestFailure) -> Option<String> {
    let msg = f.message.as_deref().unwrap_or("").trim();
    let ty = f
        .failure_type
        .as_deref()
        .and_then(|t| t.rsplit('.').next())
        .unwrap_or("");
    // Surefire takes `type` from the text before the trace's first `:`. For
    // Mockito's `Wanted but not invoked:` or Spock's `Condition not
    // satisfied:` that is a sentence the message itself opens with.
    let ty = if msg.starts_with(ty) { "" } else { ty };
    match (ty.is_empty(), msg.is_empty()) {
        (true, true) => None,
        (true, false) => Some(msg.to_string()),
        (false, true) => Some(ty.to_string()),
        (false, false) => Some(format!("{ty}: {msg}")),
    }
    .map(|s| match f.kind {
        FailureKind::Error => format!("[error] {s}"),
        FailureKind::Failure => s,
    })
}

fn render_footer(surefire: Option<&SurefireResult>, failsafe: Option<&SurefireResult>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let (sf_read, sf_stale, sf_bad) = counts(surefire);
    let (fs_read, fs_stale, fs_bad) = counts(failsafe);

    if sf_read > 0 {
        parts.push(format!("{sf_read} surefire"));
    }
    if fs_read > 0 {
        parts.push(format!("{fs_read} failsafe"));
    }
    let stale = sf_stale + fs_stale;
    if stale > 0 {
        parts.push(format!("{stale} stale files skipped"));
    }
    let malformed = sf_bad + fs_bad;
    if malformed > 0 {
        parts.push(format!("{malformed} malformed"));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("(reports: {})", parts.join(", "))
}

pub(super) fn counts(r: Option<&SurefireResult>) -> (usize, usize, usize) {
    r.map(|x| (x.files_read, x.files_skipped_stale, x.files_malformed))
        .unwrap_or((0, 0, 0))
}

/// ECJ's proceed-on-error stub marker. Maven compiles with javac, so this
/// error at *test runtime* can only come from `.class` files an IDE language
/// server (Eclipse/JDTLS) compiled with errors and wrote into
/// `target/classes` — typically because it cannot see generated sources
/// (jOOQ, annotation processors). Maven's incremental compile then keeps the
/// poisoned classes; they must be deleted (or `mvn clean`).
const STALE_ECJ_MARKER: &str = "Unresolved compilation problem";

/// rtk-owned diagnosis line (same bracketed reference family as
/// `[full per-class report: …]`), appended after the failure section when
/// [`STALE_ECJ_MARKER`] shows up in a test failure. ECJ embeds the error
/// text in the stub's constant pool, so the grep lists the exact poisoned
/// files.
const STALE_ECJ_HINT: &str = "[hint: 'Unresolved compilation problem' at test runtime = stale IDE-compiled (ECJ/JDTLS) stubs in target/classes; locate: grep -rl \"Unresolved compilation\" --include=*.class . -- delete them or run mvn clean]";

fn has_stale_ecj_failures(r: Option<&SurefireResult>) -> bool {
    r.is_some_and(|x| {
        x.failures.iter().any(|f| {
            [&f.message, &f.test_output]
                .into_iter()
                .flatten()
                .any(|s| s.contains(STALE_ECJ_MARKER))
                || f.stack_trace
                    .as_ref()
                    .is_some_and(|t| t.lines().iter().any(|(_, l)| l.contains(STALE_ECJ_MARKER)))
        })
    })
}

/// Filter `mvn test` output using a state machine parser.
#[cfg(test)]
pub(crate) fn filter_mvn_test(output: &str) -> String {
    render_test_run(output, &RunContext::text_only()).text
}

/// First `[INFO] --- surefire… ---` / `--- failsafe… ---` marker line seen in
/// a run. They label the per-plugin totals on a `verify` render and group
/// the class digest; both stay `None` under `-q`, where Maven prints no
/// markers, and the render then falls back to one summed line.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PluginMarkers {
    pub(crate) surefire: Option<String>,
    pub(crate) failsafe: Option<String>,
}

impl PluginMarkers {
    fn record(&mut self, kind: SegmentKind, line: &str) {
        let slot = match kind {
            SegmentKind::Surefire => &mut self.surefire,
            SegmentKind::Failsafe => &mut self.failsafe,
            _ => return,
        };
        if slot.is_none() {
            *slot = Some(line.to_string());
        }
    }

    fn is_dual(&self) -> bool {
        self.surefire.is_some() && self.failsafe.is_some()
    }
}

/// Per-plugin `Results:` totals of one run, with how many blocks fed each.
#[derive(Debug, Default)]
struct PluginTotals {
    surefire: TestSummary,
    surefire_sections: usize,
    failsafe: TestSummary,
    failsafe_sections: usize,
}

impl PluginTotals {
    fn add(&mut self, kind: SegmentKind, section: &TestSummary) {
        match kind {
            SegmentKind::Failsafe => {
                self.failsafe.add(section);
                self.failsafe_sections += 1;
            }
            _ => {
                self.surefire.add(section);
                self.surefire_sections += 1;
            }
        }
    }

    fn combined(&self) -> TestSummary {
        let mut all = TestSummary::default();
        all.add(&self.surefire);
        all.add(&self.failsafe);
        all
    }

    /// The aggregate block split per plugin — `None` unless failsafe
    /// contributed a `Results:` block and both plugins are identifiable by a
    /// marker, in which case each plugin's total goes under its own (first)
    /// marker line: `(surefire part, failsafe part)`, the surefire part empty
    /// when surefire printed no `Results:`. Otherwise the render is one summed
    /// line; a reactor sums a plugin's modules into one line, as it always did.
    fn render_dual(&self, markers: &PluginMarkers) -> Option<(String, String)> {
        if self.failsafe_sections == 0 || !markers.is_dual() {
            return None;
        }
        let mut surefire: Vec<String> = Vec::with_capacity(2);
        if self.surefire_sections > 0 {
            if let Some(m) = &markers.surefire {
                surefire.push(m.clone());
            }
            surefire.push(aggregate_line(&self.surefire));
        }
        let mut failsafe: Vec<String> = Vec::with_capacity(2);
        if let Some(m) = &markers.failsafe {
            failsafe.push(m.clone());
        }
        failsafe.push(aggregate_line(&self.failsafe));
        Some((surefire.join("\n"), failsafe.join("\n")))
    }
}

/// Maven's own summary line, prefixed exactly as surefire prints it:
/// `[INFO]` on a clean pass, `[ERROR]` when there are failures/errors.
fn aggregate_line(counts: &TestSummary) -> String {
    let prefix = if counts.failures > 0 || counts.errors > 0 {
        "[ERROR]"
    } else {
        "[INFO]"
    };
    format!(
        "{prefix} Tests run: {}, Failures: {}, Errors: {}, Skipped: {}",
        counts.run, counts.failures, counts.errors, counts.skipped
    )
}

/// What the text filter made of a test run's stdout. Enrichment reads the
/// variant instead of guessing the run's shape from the rendered text.
pub(super) enum TestFilterResult {
    /// The run reached its test block and Surefire's `Results:` counts.
    Tests(TestRunOutcome),
    /// The build ran no test and did not fail.
    NoTests(NoTestsRun),
    /// The tests finished green and a later mojo failed the build: the run
    /// split per plugin as a multi-goal run is, which isolates that mojo.
    TestsThenMojoFailure(Box<MultiParts>),
    /// Output another filter rendered because the run never produced a test
    /// result: an `mvnd` lane-tagged reactor (raw), a build that failed
    /// before its tests or whose fork crashed (compile filter), a Maven that
    /// died before the reactor started (bootstrap block).
    Delegated(String),
}

impl TestFilterResult {
    /// The stdout-only render.
    pub(super) fn text(&self) -> String {
        match self {
            Self::Tests(outcome) => outcome.render_text(true),
            Self::NoTests(run) => run.render(NO_TESTS_LINE),
            Self::TestsThenMojoFailure(parts) => compose_multi(parts),
            Self::Delegated(text) => text.clone(),
        }
    }

    /// The stdout-only render, consuming the result.
    pub(super) fn into_text(self) -> String {
        match self {
            Self::Tests(outcome) => outcome.render_text(true),
            Self::NoTests(run) => run.render(NO_TESTS_LINE),
            Self::TestsThenMojoFailure(parts) => compose_multi(&parts),
            Self::Delegated(text) => text,
        }
    }
}

/// Surefire's own line for a run that executed no test.
const NO_TESTS_LINE: &str = "[WARNING] No tests were executed!";

/// The same line for a run whose reports were looked for and not found.
const NO_TESTS_HINT_LINE: &str =
    "[WARNING] No tests were executed! (surefire detected no tests — check pom.xml)";

/// Surefire's own line under `-DskipTests` / `-Dmaven.test.skip`.
const TESTS_SKIPPED_LINE: &str = "[INFO] Tests are skipped.";

/// What the stdout said about a run without tests.
#[derive(Clone, Copy)]
pub(super) struct NoTestsRun {
    /// Surefire skipped them on request, so their absence is no warning.
    skipped: bool,
    /// Maven printed `BUILD SUCCESS` (`-q` prints no verdict).
    succeeded: bool,
}

impl NoTestsRun {
    fn read(clean: &str) -> Self {
        Self {
            skipped: clean.lines().any(|l| l.trim_end() == TESTS_SKIPPED_LINE),
            succeeded: clean.contains("BUILD SUCCESS"),
        }
    }

    /// The reason no test ran — `warning` unless they were skipped — and the
    /// verdict: without it an `install -DskipTests` read as a build that did
    /// nothing.
    fn render(self, warning: &str) -> String {
        let reason = if self.skipped {
            TESTS_SKIPPED_LINE
        } else {
            warning
        };
        if self.succeeded {
            format!("{reason}\n[INFO] BUILD SUCCESS")
        } else {
            reason.to_string()
        }
    }
}

/// A test run as the stdout reported it: per-plugin totals, the failures it
/// printed, and what the render needs to label them.
pub(super) struct TestRunOutcome {
    totals: PluginTotals,
    markers: PluginMarkers,
    /// The first `MAX_FAILURES_SHOWN` failures, in stdout order.
    failures: Vec<FailureEntry>,
    /// Every failure stdout printed, shown or not.
    failures_seen: usize,
    /// A failure ran into stale IDE-compiled classes (see `STALE_ECJ_HINT`).
    stale_ecj: bool,
}

impl TestRunOutcome {
    fn passed(&self) -> bool {
        let counts = self.totals.combined();
        counts.failures == 0 && counts.errors == 0
    }

    /// The aggregate block, split where a dual render puts the failsafe
    /// marker: `(surefire part, Some(failsafe part))` when each plugin's
    /// total is printed under its marker, `(summed line, None)` otherwise.
    fn aggregate_blocks(&self) -> (String, Option<String>) {
        match self.totals.render_dual(&self.markers) {
            Some((surefire, failsafe)) => (surefire, Some(failsafe)),
            None => (aggregate_line(&self.totals.combined()), None),
        }
    }

    /// The plugin markers the render printed — only a dual render prints
    /// any; the class digest groups by them.
    fn printed_markers(&self) -> PluginMarkers {
        match self.totals.render_dual(&self.markers) {
            Some(_) => PluginMarkers {
                surefire: (self.totals.surefire_sections > 0)
                    .then(|| self.markers.surefire.clone())
                    .flatten(),
                failsafe: self.markers.failsafe.clone(),
            },
            None => PluginMarkers::default(),
        }
    }

    /// Maven's own summary line(s), the verdict and — with `failures_block`
    /// — the failures stdout printed. Without it a failed run ends at its
    /// verdict, for a render that lists the failures from XML instead.
    fn render_text(&self, failures_block: bool) -> String {
        let (surefire, failsafe) = self.aggregate_blocks();
        let aggregate = match failsafe {
            Some(failsafe) if surefire.is_empty() => failsafe,
            Some(failsafe) => format!("{surefire}\n{failsafe}"),
            None => surefire,
        };
        if self.passed() {
            // Frame only — enrichment (per-class breakdown) is slotted in by
            // render_pass_inline, before the BUILD footer.
            return format!("{aggregate}\n[INFO] BUILD SUCCESS");
        }
        if !failures_block && !self.failures.is_empty() {
            return format!("{aggregate}\n[INFO] BUILD FAILURE");
        }

        let mut result = format!("{aggregate}\n[INFO] BUILD FAILURE\n");
        if !self.failures.is_empty() {
            result.push_str("\n[ERROR] Failures:\n");
        }
        for failure in &self.failures {
            // Maven's per-test coord form: `Class.method <<< FAILURE!`, [ERROR]-prefixed.
            let name = truncate(&failure.name, MAX_LINE_LENGTH);
            writeln!(result, "[ERROR]   {name} <<< FAILURE!").ok();
            // Same root-cause budget as the XML path's `stack_trace::process`: the
            // last `Caused by:`, or the header itself when there is no chain.
            let root = failure
                .details
                .iter()
                .rposition(|d| d.starts_with("Caused by:"))
                .unwrap_or(0);
            for (di, detail) in failure.details.iter().enumerate() {
                let rendered = if di == 0 {
                    shorten_exception_header(detail)
                } else {
                    detail.clone()
                };
                let rendered = if di == root {
                    stack_trace::truncate_root_header(&rendered)
                } else if rendered.contains('\n') {
                    stack_trace::wrapper_header(&rendered).join("\n")
                } else {
                    truncate(&rendered, MAX_LINE_LENGTH)
                };
                for line in rendered.lines() {
                    writeln!(result, "[ERROR]     {line}").ok();
                }
            }
        }
        if self.failures_seen > MAX_FAILURES_SHOWN {
            // Same `[ERROR]`-prefixed shape as render_failure_block's overflow
            // line (which also follows a blank separator) — every emitted line
            // stays a Maven-prefixed subset.
            writeln!(
                result,
                "\n[ERROR]   ... +{} more failures",
                self.failures_seen - MAX_FAILURES_SHOWN
            )
            .ok();
        }
        if self.stale_ecj {
            result.push('\n');
            result.push_str(STALE_ECJ_HINT);
        }
        result.trim().to_string()
    }
}

/// Shared state machine parser for test-producing goals (`test`, `verify`).
///
/// States: Preamble -> Testing -> Summary -> Done
/// - Preamble: skip everything before "T E S T S" marker
/// - Testing: collect failure details from [ERROR] headers and assertion lines
/// - Summary: parse final "Tests run:" line, BUILD SUCCESS/FAILURE, Total time
/// - Done: stop at Help boilerplate
pub(super) fn parse_test_run(output: &str, app_packages: &[String]) -> TestFilterResult {
    if is_untaggable_daemon_reactor(output) {
        return TestFilterResult::Delegated(output.to_string());
    }
    let clean = strip_ansi(output);
    let mut state = TestParseState::Preamble;

    let mut failures: Vec<FailureEntry> = Vec::with_capacity(MAX_FAILURES_SHOWN);
    let mut current_failure: Option<FailureEntry> = None;

    // Totals are kept per test plugin. A `verify` run prints two `Results:`
    // blocks — surefire's unit tests, then failsafe's integration tests —
    // and the split is exactly what an agent asks after a green build; four
    // separate 2026-09 sessions grepped the raw log for it when the render
    // carried one summed line. Sections are attributed at the moment their
    // `Tests run:` line is parsed, under whichever surefire/failsafe marker
    // was seen last (surefire when there is none, e.g. under `-q`).
    let mut totals = PluginTotals::default();
    let mut markers = PluginMarkers::default();
    let mut current_plugin = SegmentKind::Surefire;
    let mut section: Option<(SegmentKind, TestSummary)> = None;
    let mut total_failures_seen: usize = 0;

    for line in clean.lines() {
        let trimmed = line.trim();
        let stripped = strip_maven_prefix(trimmed);

        if let Some(caps) = PLUGIN_MARKER_RE.captures(trimmed) {
            let kind = classify_marker(caps.get(1).map_or("", |m| m.as_str()));
            if matches!(kind, SegmentKind::Surefire | SegmentKind::Failsafe) {
                current_plugin = kind;
                markers.record(kind, trimmed);
            }
            continue;
        }

        // Global transition: T E S T S marker resets to Testing from any state
        // (multi-module builds emit this marker per module)
        if stripped.contains("T E S T S") {
            if let Some((kind, s)) = section.take() {
                totals.add(kind, &s);
            }
            state = TestParseState::Testing;
            continue;
        }

        match state {
            TestParseState::Preamble => {}
            TestParseState::Testing => {
                // Surefire's marker always carries Maven's level tag. A bare
                // `Results:` is a test printing its own report to stdout — a
                // real friendly-id run did, and the next per-class line was
                // taken for the total (`Tests run: 1` on a 7099-test run).
                let tagged = stripped.len() != trimmed.len();
                if tagged && stripped == "Results:" {
                    if let Some(f) = current_failure.take() {
                        total_failures_seen += 1;
                        if failures.len() < MAX_FAILURES_SHOWN {
                            failures.push(f);
                        }
                    }
                    state = TestParseState::Summary;
                    continue;
                }

                if let Some(caps) = FAILURE_HEADER_RE.captures(trimmed) {
                    if let Some(f) = current_failure.take() {
                        total_failures_seen += 1;
                        if failures.len() < MAX_FAILURES_SHOWN {
                            failures.push(f);
                        }
                    }
                    let test_name = caps.get(1).map_or("", |m| m.as_str()).to_string();
                    current_failure = Some(FailureEntry {
                        name: test_name,
                        details: Vec::new(),
                        cause_lines: 0,
                        in_message: false,
                    });
                    continue;
                }

                if PASSED_IN_FAILED_CLASS_RE.is_match(trimmed) {
                    if let Some(f) = current_failure.take() {
                        total_failures_seen += 1;
                        if failures.len() < MAX_FAILURES_SHOWN {
                            failures.push(f);
                        }
                    }
                    continue;
                }

                // Per-plugin summary line inside the Testing block:
                // "Tests run: N, Failures: N, Errors: N, Skipped: N" with no
                // "-- in <class>" suffix. Priority over any later Summary-state
                // match so that the reactor aggregate (which appears after the
                // LAST module's Summary block in multi-module builds) does not
                // overwrite the real per-module total.
                if !trimmed.contains("-- in")
                    && let Some(caps) = TESTS_RUN_RE.captures(stripped)
                {
                    section = Some((current_plugin, parse_counts(&caps)));
                    continue;
                }

                // The next test class starts — close the current failure so
                // its "Running <class>" marker does not bleed into the stack
                // block.
                if stripped.starts_with("Running ") {
                    if let Some(f) = current_failure.take() {
                        total_failures_seen += 1;
                        if failures.len() < MAX_FAILURES_SHOWN {
                            failures.push(f);
                        }
                    }
                    continue;
                }

                if let Some(ref mut f) = current_failure {
                    // A message runs on below its header until the first
                    // frame — ArchUnit's violation list, AssertJ's
                    // expected/actual. The detail budget cut it after its
                    // first line; the render caps it as the XML path does.
                    let is_cause = stripped.starts_with("Caused by:");
                    if f.in_message {
                        if !tagged && !is_cause && !stack_trace::is_frame_like(line) {
                            if let Some(header) = f.details.first_mut()
                                && !stripped.is_empty()
                                && header.len() < MAX_MESSAGE_BYTES
                            {
                                header.push('\n');
                                header.push_str(stripped);
                            }
                            continue;
                        }
                        f.in_message = false;
                    }
                    // `Caused by:` headers get their own budget on top of the
                    // detail cap — the root cause must never be cut off.
                    if is_cause {
                        if f.cause_lines >= MAX_CAUSE_LINES {
                            continue;
                        }
                    } else if f.details.len().saturating_sub(f.cause_lines) >= MAX_DETAIL_LINES {
                        continue;
                    }
                    if is_framework_frame_ext(stripped, app_packages)
                        || is_maven_boilerplate(trimmed)
                        || stripped.is_empty()
                        || (trimmed.starts_with(ERROR_TAG) && stripped.contains("<<<"))
                    {
                        continue;
                    }
                    f.details.push(stripped.to_string());
                    if is_cause {
                        f.cause_lines += 1;
                    }
                    f.in_message = f.details.len() == 1 && !is_cause;
                }
            }
            TestParseState::Summary => {
                if is_maven_boilerplate(trimmed) || stripped.starts_with("Failures:") {
                    continue;
                }

                if section.is_none()
                    && let Some(caps) = TESTS_RUN_RE.captures(stripped)
                {
                    section = Some((current_plugin, parse_counts(&caps)));
                }

                if parse_total_time(stripped).is_some() {
                    // Total time is no longer surfaced on the test path (the
                    // prefix-preserving frame drops it) — only the state
                    // transition is needed here.
                    state = TestParseState::Done;
                }
            }
            TestParseState::Done => break,
        }
    }

    if let Some((kind, s)) = section.take() {
        totals.add(kind, &s);
    }

    if state == TestParseState::Preamble {
        // The build never reached the `T E S T S` marker. That means either:
        //   (a) the goal ran something that produced no tests (validate,
        //       a plugin-only phase) — "no tests run" is correct; or
        //   (b) the build failed earlier (typically at the compile phase).
        //       In that case, returning a cheerful "no tests run" line
        //       would hide the actual errors from the user. Fall back to
        //       the compile filter so the error block reaches them.
        if clean.contains("BUILD FAILURE") {
            return TestFilterResult::Delegated(filter_mvn_compile(output));
        }
        //   (c) Maven died before the reactor ever started — an unresolvable
        //       build extension, a broken settings.xml, a bad -D argument. It
        //       prints `[ERROR] Error executing Maven.` and the cause chain,
        //       but never a reactor banner and never `BUILD FAILURE`. The
        //       no-tests line would then be the only thing the user sees, and
        //       it reads as "the build ran and had no tests" — the opposite of
        //       what happened. Keyed off a build that also never succeeded, so
        //       a plugin grumbling `[ERROR]` on a green build is unaffected.
        if !clean.contains("BUILD SUCCESS") {
            let block = bootstrap_error_block(&clean);
            if !block.is_empty() {
                return TestFilterResult::Delegated(block);
            }
        }
        return TestFilterResult::NoTests(NoTestsRun::read(&clean));
    }

    let counts = totals.combined();
    let has_failures = counts.failures > 0 || counts.errors > 0;

    // Guard: BUILD FAILURE while still in `Testing` (no `Results:` block,
    // or one that arrived after the build aborted) means a forked-VM
    // crash, surefire timeout, or plugin abort — the parser has no count
    // of failures, but the build is hard-failed. Without this guard the
    // success branch below would emit "0 passed", silently hiding the
    // failure. Fall back to the compile filter so the actual error block
    // (which the raw output still contains) reaches the user.
    if !has_failures && clean.contains("BUILD FAILURE") {
        // ...unless the test block did finish: a `Results:` block was parsed
        // and the build failed in a *later* mojo (an `exec` step, a packaging
        // plugin). The whole-output compile fallback then spends its head
        // budget on the green tests' console chatter and elides the failing
        // mojo — a real `verify` rendered 88 JUnit frames and `... +1981 more
        // lines`. Plugin boundaries isolate that mojo, so render per segment.
        // No recursion risk: the segmenter hands the test filter only what
        // precedes the build footer.
        // Line-wise: the marker regex is `^`-anchored without `(?m)`.
        let has_markers = clean.lines().any(|l| PLUGIN_MARKER_RE.is_match(l.trim()));
        if state != TestParseState::Testing && has_markers {
            if multi_goal_needs_raw(output) {
                return TestFilterResult::Delegated(output.to_string());
            }
            return TestFilterResult::TestsThenMojoFailure(Box::new(filter_segments(
                output,
                app_packages,
            )));
        }
        return TestFilterResult::Delegated(filter_mvn_compile(output));
    }

    // Stdout carries the marker only inside runtime stack traces, so a plain
    // substring check is safe here; XML enrichment (when it runs) drops the
    // stdout failures and re-derives the same hint from the parsed ones.
    TestFilterResult::Tests(TestRunOutcome {
        totals,
        markers,
        failures,
        failures_seen: total_failures_seen,
        stale_ecj: has_failures && clean.contains(STALE_ECJ_MARKER),
    })
}

/// Returns true for Java framework stack frames that should be stripped.
/// Expects pre-trimmed input (callers pass `stripped` or `trimmed`).
fn is_framework_frame(line: &str) -> bool {
    let check = line.strip_prefix("at ").unwrap_or(line);

    const FRAMEWORK_PREFIXES: &[&str] = &[
        "org.apache.maven.",
        "org.junit.platform.",
        "org.junit.jupiter.",
        "org.codehaus.plexus.",
        "java.base/",
        "sun.reflect.",
        "jdk.internal.",
    ];

    for prefix in FRAMEWORK_PREFIXES {
        if check.starts_with(prefix) {
            return true;
        }
    }

    // "... N more" truncation markers
    line.starts_with("...") && line.contains("more")
}

/// Extended framework-frame check driven by the legacy whitelist plus
/// `app_packages` when known. Any `at <pkg>...` frame whose package is not
/// in `app_packages` is treated as framework noise, matching the XML
/// enrichment path's filtering behavior.
///
/// When `app_packages` is empty, falls back to the whitelist only — this
/// preserves the pre-app_packages behavior for fixtures and callers that
/// do not supply a pom groupId.
fn is_framework_frame_ext(line: &str, app_packages: &[String]) -> bool {
    if is_framework_frame(line) {
        return true;
    }
    if app_packages.is_empty() {
        return false;
    }
    // Only `at ...` frames are framework-gated. Exception headers and
    // assertion messages (e.g. "expected:<X> but was:<Y>") never start with
    // `at ` after `strip_maven_prefix`, so they pass through unchanged.
    let Some(after_at) = line.strip_prefix("at ") else {
        return false;
    };
    !stack_trace::is_app_target(after_at, app_packages)
}

/// Strip the package prefix from an exception header, mirroring the XML
/// path's `failure_kind_label` (`rsplit('.').next()`). Turns
/// `"org.junit.ComparisonFailure: expected:<X> but was:<Y>"` into
/// `"ComparisonFailure: expected:<X> but was:<Y>"`. Passes non-exception
/// lines through unchanged.
fn shorten_exception_header(line: &str) -> String {
    let Some((fqn, rest)) = line.split_once(':') else {
        return line.to_string();
    };
    let fqn_trimmed = fqn.trim();
    // Must look like a Java FQN: non-empty, no spaces, contains a dot.
    if fqn_trimmed.is_empty()
        || fqn_trimmed.contains(char::is_whitespace)
        || !fqn_trimmed.contains('.')
    {
        return line.to_string();
    }
    // Every segment must be a valid Java identifier-ish token (letters,
    // digits, `_`, `$`). This rejects message bodies like "expected:<X>".
    let valid = fqn_trimmed.split('.').all(|seg| {
        !seg.is_empty()
            && seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    });
    if !valid {
        return line.to_string();
    }
    let short = fqn_trimmed.rsplit('.').next().unwrap_or(fqn_trimmed);
    format!("{short}:{rest}")
}

#[cfg(test)]
mod tests {
    use super::super::tests::{build_log, pkgs, test_section, tmp_with_reports};
    use super::*;
    use crate::core::utils::count_tokens;

    /// A trace as surefire's parser hands it over: compacted, here with no
    /// app packages, so the text passes through as written.
    fn compacted(text: &str) -> stack_trace::Trace {
        stack_trace::process(text, &[], 0).expect("non-empty trace")
    }

    // --- Reactor Summary collapse + javac error dedup ---
    // Multi-module reactor with aggregated Surefire output + dual-emitted
    // javac errors. Originally captured from rtk-ai/rtk#782.

    #[test]
    fn test_reactor_test_pass_accumulates_modules() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_reactor_pass.txt");
        let output = filter_mvn_test(input);
        // Fixture has 6 modules totalling 20 tests — accumulation must not
        // report only the first module's count.
        assert!(
            output.contains("Tests run: 20, Failures: 0, Errors: 0, Skipped: 0"),
            "multi-module accumulation broken, got: {output}"
        );
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(savings >= 95.0, "expected ≥95%, got {:.1}%", savings);
    }

    #[test]
    fn test_reactor_test_fail_accumulates_and_dedups() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_reactor_fail.txt");
        let output = filter_mvn_test(input);
        assert!(
            output.contains("Tests run: 20, Failures: 2, Errors: 0, Skipped: 0"),
            "got: {output}"
        );
        // Each failure appears once in the enumerated Failures block
        // (stack trace may still reference the method name — count Maven's
        // own `<<< FAILURE!` markers instead of the old "N. " numbering).
        let enumerated = output
            .lines()
            .filter(|l| l.ends_with("<<< FAILURE!"))
            .count();
        assert_eq!(
            enumerated, 2,
            "expected exactly 2 enumerated failures in: {output}"
        );
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(savings >= 85.0, "expected ≥85%, got {:.1}%", savings);
    }

    #[test]
    fn test_compilefail_strips_tsgen_chatter_and_profiler() {
        // eval project (Maven 4): test-compile fails after typescript-generator
        // ran in process-classes. The plugin streams unprefixed stdout
        // ("Running TypeScriptGenerator", "Loading class …", "Parsing '…'")
        // and the Build Time Profiler extension appends [INFO] timing blocks.
        // Usage analysis (2026-07-16) showed ~130 of 150 output lines were
        // this noise while the agent only needed the javac error.
        let input = include_str!("../../../../tests/fixtures/mvn_test_compilefail_eval.txt");
        let output = filter_mvn_test(input);
        // typescript-generator chatter gone
        assert!(
            !output.contains("Running TypeScriptGenerator"),
            "got: {output}"
        );
        assert!(!output.contains("Loading class"), "got: {output}");
        assert!(!output.contains("Parsing '"), "got: {output}");
        // Build Time Profiler blocks gone
        assert!(!output.contains("Build Time Profiler"), "got: {output}");
        assert!(!output.contains("Lifecycle Phase summary"), "got: {output}");
        assert!(!output.contains("ForkTime"), "got: {output}");
        assert!(!output.contains("ms : compile"), "got: {output}");
        // the actual failure survives, javac location deduped to one copy
        assert!(output.contains("BUILD FAILURE"), "got: {output}");
        assert_eq!(
            output
                .matches("VideoRecorderTest.java:[25,35] cannot find symbol")
                .count(),
            1,
            "javac error missing or duplicated: {output}"
        );
        assert!(
            output.contains("Failed to execute goal") && output.contains("Compilation failure"),
            "cause line missing: {output}"
        );
        insta::assert_snapshot!(output);
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(savings >= 85.0, "expected ≥85%, got {:.1}%", savings);
    }

    #[test]
    fn test_filter_pass_output() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_pass_mavenmcp.txt");
        let output = filter_mvn_test(input);
        // Native subset: Maven's own `[INFO] Tests run: ...` aggregate line,
        // no synthetic "mvn test:" prose, no invented "Total time".
        assert!(
            output.contains("[INFO] Tests run: 183, Failures: 0, Errors: 0, Skipped: 0"),
            "should contain maven-native aggregate line, got: {output}"
        );
        assert!(
            !output.contains("mvn test:"),
            "synthetic headline leaked: {output}"
        );
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );
    }

    // --- Maven-native summary trailer ---
    // Mined from real agent sessions: rtk's output gets piped through
    // `grep -E 'Tests run:|BUILD SUCCESS|BUILD FAILURE|<<< FAILURE'`, so the
    // summary must contain Maven's own patterns verbatim.

    #[test]
    fn test_pass_summary_emits_maven_native_trailer() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_pass_mavenmcp.txt");
        let output = filter_mvn_test(input);
        let aggregate =
            regex::Regex::new(r"(?m)^\[INFO\] Tests run: 183, Failures: 0, Errors: 0, Skipped: 0$")
                .expect("test regex");
        assert!(
            aggregate.is_match(&output),
            "maven-native aggregate line missing:\n{output}"
        );
        assert_eq!(
            output.lines().last(),
            Some("[INFO] BUILD SUCCESS"),
            "BUILD SUCCESS must be the final line:\n{output}"
        );
    }

    #[test]
    fn test_fail_summary_emits_maven_native_aggregate_and_failure_marks() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_reactor_fail.txt");
        let output = filter_mvn_test(input);
        let aggregate = regex::Regex::new(
            r"(?m)^\[ERROR\] Tests run: 20, Failures: \d+, Errors: \d+, Skipped: \d+$",
        )
        .expect("test regex");
        assert!(
            aggregate.is_match(&output),
            "maven-native aggregate line missing:\n{output}"
        );
        let marked = output
            .lines()
            .filter(|l| l.ends_with("<<< FAILURE!"))
            .count();
        assert_eq!(
            marked, 2,
            "each enumerated failure must carry Maven's <<< FAILURE! marker:\n{output}"
        );
    }

    #[test]
    fn test_filter_maven4_pass_smoke() {
        // Maven 4.0.0-rc output: short plugin names in markers
        // (`surefire:3.5.6:test`), `-- in <Class>` per-class summaries, and
        // JPMS/final-field WARNING preamble. The test state machine must
        // still produce the compact pass summary.
        let input = include_str!("../../../../tests/fixtures/mvn4_test_pass_auth.txt");
        let output = filter_mvn_test(input);
        assert!(
            output.contains("[INFO] Tests run: 13, Failures: 0, Errors: 0, Skipped: 0"),
            "should show maven-native aggregate line, got:\n{}",
            output
        );
        assert!(
            !output.contains("Total time"),
            "Total time leaked:\n{output}"
        );
        assert!(
            !output.contains("WARNING"),
            "Maven 4 JPMS warnings must be dropped, got:\n{}",
            output
        );
    }

    #[test]
    fn test_filter_maven4_pass_snapshot() {
        let input = include_str!("../../../../tests/fixtures/mvn4_test_pass_auth.txt");
        let output = filter_mvn_test(input);
        insta::assert_snapshot!(output);
    }

    /// Savings floor per real fixture, measured the way the bill is: both
    /// sides capped at the host's truncation limit (`billable_tokens`), so a
    /// raw log past 30k chars cannot buy phantom savings. Floors were set
    /// against those measurements on 2026-09-22; every row must also shrink
    /// its input.
    #[test]
    fn fixture_savings_floors() {
        use crate::core::tracking::{DEFAULT_AGENT_OUTPUT_LIMIT, billable_tokens_with_limit};
        type Filter = fn(&str) -> String;
        let billable = |s: &str| billable_tokens_with_limit(s, DEFAULT_AGENT_OUTPUT_LIMIT);
        #[rustfmt::skip]
        let rows: &[(&str, &str, Filter, f64)] = &[
            // --- test / verify ---
            ("mvn4_test_pass_auth", include_str!("../../../../tests/fixtures/mvn4_test_pass_auth.txt"), filter_mvn_test, 60.0),
            ("mvn_test_pass_mavenmcp", include_str!("../../../../tests/fixtures/mvn_test_pass_mavenmcp.txt"), filter_mvn_test, 90.0),
            ("mvn_test_fail_auth", include_str!("../../../../tests/fixtures/mvn_test_fail_auth.txt"), filter_mvn_test, 60.0),
            ("mvn_test_large_suite", include_str!("../../../../tests/fixtures/mvn_test_large_suite.txt"), filter_mvn_test, 60.0),
            // Below the 60% release floor (54.8%): the text-only fallback,
            // used when no Surefire XML exists, renders nine identical
            // `failure threshold exceeded` bodies — it has none of
            // `render_failure_block`'s body dedup. Open defect, not a target.
            ("mvn_test_many_failures", include_str!("../../../../tests/fixtures/mvn_test_many_failures.txt"), filter_mvn_test, 54.0),
            ("mvn_test_multimodule", include_str!("../../../../tests/fixtures/mvn_test_multimodule.txt"), filter_mvn_test, 60.0),
            ("mvn_test_pass_large_ansi", include_str!("../../../../tests/fixtures/mvn_test_pass_large_ansi.txt"), filter_mvn_test, 94.0),
            // A 2.8k-char slice: the two plugin markers that keep unit and
            // integration totals apart weigh points here and ~0 on a real run.
            ("mvn_verify_auth", include_str!("../../../../tests/fixtures/mvn_verify_auth.txt"), filter_mvn_test, 85.0),
            // --- compile-like ---
            ("mvn_compile_auth", include_str!("../../../../tests/fixtures/mvn_compile_auth.txt"), filter_mvn_compile, 90.0),
            ("mvn_compile_quiet_liquibase_jul_raw", include_str!("../../../../tests/fixtures/mvn_compile_quiet_liquibase_jul_raw.txt"), filter_mvn_compile, 90.0),
            ("mvn_test_quiet_contract_plugin_raw", include_str!("../../../../tests/fixtures/mvn_test_quiet_contract_plugin_raw.txt"), filter_mvn_compile, 60.0),
            ("mvn_verify_quiet_springboot_logs_raw", include_str!("../../../../tests/fixtures/mvn_verify_quiet_springboot_logs_raw.txt"), filter_mvn_compile, 90.0),
            // No -Dskip.npm: frontend npm ci/build, testcontainers + liquibase +
            // jooq codegen, typescript-generator. Such runs averaged 59% before.
            ("mvn_compile_npm_codegen", include_str!("../../../../tests/fixtures/mvn_compile_npm_codegen.txt"), filter_mvn_compile, 90.0),
            // liquibase + jooq on bare stderr, npm via exec-maven-plugin: 12
            // such runs in July 2026 leaked 70k tokens each at 57%.
            ("mvn_compile_map_liquibase_jooq", include_str!("../../../../tests/fixtures/mvn_compile_map_liquibase_jooq.txt"), filter_mvn_compile, 85.0),
            // 271k raw, Liquibase inside testcontainers-jooq-codegen: 22 changeset
            // records used to pass as error-ish on keywords in file names.
            // 11 classes gone from target/classes mid-build: 4-line `bad class
            // file` blocks plus the `cannot find symbol` behind them.
            ("mvn_test_compile_bad_class_files_raw", include_str!("../../../../tests/fixtures/mvn_test_compile_bad_class_files_raw.txt"), filter_mvn_compile, 95.0),
            ("mvn_test_compile_liquibase_changeset_records_raw", include_str!("../../../../tests/fixtures/mvn_test_compile_liquibase_changeset_records_raw.txt"), filter_mvn_compile, 98.0),
            ("mvn_compile_pgp_multimodule", include_str!("../../../../tests/fixtures/mvn_compile_pgp_multimodule.txt"), filter_mvn_compile, 85.0),
            ("mvn_compile_artifactregistry", include_str!("../../../../tests/fixtures/mvn_compile_artifactregistry.txt"), filter_mvn_compile, 80.0),
            ("mvn_clean_auth", include_str!("../../../../tests/fixtures/mvn_clean_auth.txt"), filter_mvn_clean, 90.0),
            // --- dependency:* — fidelity exception, see cli-testing.md: every
            // resolved line is kept verbatim, savings are boilerplate only ---
            ("mvn_dep_tree_beacon", include_str!("../../../../tests/fixtures/mvn_dep_tree_beacon.txt"), filter_mvn_dep_tree, 60.0),
            // 22 lines: too small for a percentage floor, shrinking is enough.
            ("mvn_dep_tree_simple", include_str!("../../../../tests/fixtures/mvn_dep_tree_simple.txt"), filter_mvn_dep_tree, 0.0),
            // Deep tree, transitive lines verbatim: measured 19.97%.
            ("mvn_dep_tree_large", include_str!("../../../../tests/fixtures/mvn_dep_tree_large.txt"), filter_mvn_dep_tree, 19.0),
            // 60k raw, filtered still past 30k: both sides bill the same
            // truncated window, so the floor is never-worse (0%). The window
            // now holds a dense verbatim subset instead of download noise.
            ("mvn_dependency_list_auth", include_str!("../../../../tests/fixtures/mvn_dependency_list_auth.txt"), filter_mvn_dep_list, 0.0),
        ];

        let mut misses = Vec::new();
        for &(name, input, filter, floor) in rows {
            let output = filter(input);
            let (raw, kept) = (billable(input), billable(&output));
            let savings = 100.0 - kept as f64 / raw as f64 * 100.0;
            if savings < floor || output.len() >= input.len() {
                misses.push(format!(
                    "{name}: {savings:.1}% < {floor}% ({raw} -> {kept} tokens, {} -> {} chars)",
                    input.len(),
                    output.len()
                ));
            }
        }
        assert!(
            misses.is_empty(),
            "savings floors missed:\n{}",
            misses.join("\n")
        );
    }

    #[test]
    fn test_filter_fail_keeps_caused_by_chain() {
        // Usage analysis: after failed runs, agents grep the tee log for
        // 'Caused by' — the text filter's 3-detail-line cap cut the root
        // cause off. Cause headers must survive the cap.
        let input = include_str!("../../../../tests/fixtures/mvn_test_fail_caused_by.txt");
        let output = filter_mvn_test(input);
        assert!(
            output.contains("Caused by: org.springframework.beans.factory.BeanCreationException"),
            "intermediate cause header must be kept, got:\n{}",
            output
        );
        assert!(
            output.contains("Missing required property 'auth.scim.encryption-key'"),
            "root cause header must be kept, got:\n{}",
            output
        );
    }

    #[test]
    fn test_filter_fail_caused_by_snapshot() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_fail_caused_by.txt");
        let output = filter_mvn_test(input);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn test_filter_fail_output() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_fail_auth.txt");
        let output = filter_mvn_test(input);
        assert!(
            output.contains("Tests run: 5, Failures: 2, Errors: 0, Skipped: 0"),
            "should show maven-native aggregate line, got: {}",
            output
        );
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );
        assert!(
            output.contains("EmailParserTest.should_extract_domain_from_email"),
            "should list first failure"
        );
        assert!(
            output.contains("ScoreTypeTest.shouldMapToRole"),
            "should list second failure"
        );
        assert!(
            output.contains("broken.example.com"),
            "should include assertion details"
        );
        assert!(
            !output.contains("surefire-reports"),
            "should strip boilerplate"
        );
        assert!(
            !output.contains("cwiki.apache.org"),
            "should strip help links"
        );
    }

    #[test]
    fn test_filter_large_suite() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_large_suite.txt");
        let output = filter_mvn_test(input);
        assert!(
            output.contains("Tests run: 3262, Failures: 3, Errors: 20, Skipped: 4"),
            "should show maven-native aggregate line, got: {}",
            output
        );
        assert!(
            output.contains("[ERROR]   ... +13 more failures"),
            "should cap at 10 and show remaining, [ERROR]-prefixed, got: {}",
            output
        );
        assert!(
            output.contains("SearchReadModelTest"),
            "should list assertion failures"
        );
        assert!(
            output.contains("PatchableFieldTest"),
            "should list compilation errors"
        );
    }

    #[test]
    fn stale_ecj_hint_on_unresolved_compilation_failures() {
        // Real shape: an IDE language server (JDTLS) compiled classes with
        // errors and wrote ECJ proceed-on-error stubs into target/classes;
        // surefire then throws `java.lang.Error: Unresolved compilation
        // problem` at test runtime. The agent otherwise burns a whole
        // debugging loop on red tests whose sources are fine.
        let input = include_str!("../../../../tests/fixtures/mvn_test_large_suite.txt");
        let output = filter_mvn_test(input);
        assert_eq!(
            output
                .matches("[hint: 'Unresolved compilation problem'")
                .count(),
            1,
            "exactly one stale-ECJ hint expected:\n{output}"
        );
        assert!(
            output.contains("grep -rl \"Unresolved compilation\" --include=*.class"),
            "hint must carry the locate command:\n{output}"
        );
    }

    #[test]
    fn no_stale_ecj_hint_without_the_marker() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_reactor_fail.txt");
        let output = filter_mvn_test(input);
        assert!(
            !output.contains("[hint:"),
            "hint must not fire without the ECJ marker:\n{output}"
        );
    }

    #[test]
    fn pass_frame_is_prefixed_maven_subset() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_pass_mavenmcp.txt");
        let out = filter_mvn_test(input);
        assert!(
            out.contains("[INFO] Tests run: 183, Failures: 0, Errors: 0, Skipped: 0"),
            "prefixed aggregate missing:\n{out}"
        );
        assert_eq!(out.lines().last(), Some("[INFO] BUILD SUCCESS"), "\n{out}");
        assert!(
            !out.contains("mvn test:"),
            "synthetic headline leaked:\n{out}"
        );
        assert!(!out.contains("Total time"), "Total time leaked:\n{out}");
    }

    #[test]
    fn fail_frame_is_prefixed_maven_subset() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_reactor_fail.txt");
        let out = filter_mvn_test(input);
        assert!(out.contains("[ERROR] Tests run: 20, Failures:"), "\n{out}");
        assert!(out.contains("[INFO] BUILD FAILURE"), "\n{out}");
        assert!(out.contains("[ERROR] Failures:"), "\n{out}");
        assert!(
            !out.contains("mvn test:"),
            "synthetic headline leaked:\n{out}"
        );
    }

    // --- Task 7: regression fences for native-format fidelity ---
    //
    // These pin the whole-branch invariant across every `mvn test` shape:
    // no synthetic `mvn <goal>:` prose, no RTK-only markers, and Maven's own
    // `[INFO]`/`[ERROR]`/`[WARNING]` prefixes survive on every retained or
    // reconstructed line.
    //
    // `"rtk"` is checked as a bare substring (not just a whole word) per the
    // brief's banned-marker list. Verified empirically first: none of the
    // three fixtures below contain "rtk" in any casing or substring form
    // (`grep -in rtk` on each returns zero matches), and `filter_mvn_test`
    // never invokes XML enrichment (no cwd/tee path is passed), so there is
    // no tee-log-reference source of a legitimate "rtk" substring on this
    // code path either. A plain `!out.contains("rtk")` is therefore safe
    // here with no false-positive risk — if a future fixture legitimately
    // needs to carry "rtk" (e.g. an artifact id), tighten this to the
    // specific leak shapes (`rtk proxy`, `rtk gain`) instead of loosening it.
    #[test]
    fn no_surface_emits_synthetic_or_rtk_markers() {
        let cases: &[&str] = &[
            include_str!("../../../../tests/fixtures/mvn_test_pass_mavenmcp.txt"),
            include_str!("../../../../tests/fixtures/mvn_test_reactor_fail.txt"),
            include_str!("../../../../tests/fixtures/mvn_test_compile_failure.txt"),
        ];
        for raw in cases {
            let out = filter_mvn_test(raw);
            for banned in [
                "mvn test:",
                "(from surefire-reports/)",
                "(from failsafe-reports/)",
                "(multi-goal)",
                "mvn: ok",
                "\nclasses:",
                "rtk",
                "Total time",
            ] {
                assert!(!out.contains(banned), "banned marker `{banned}` in:\n{out}");
            }
        }
    }

    #[test]
    fn retained_lines_keep_maven_prefixes() {
        let out = filter_mvn_test(include_str!(
            "../../../../tests/fixtures/mvn_test_reactor_fail.txt"
        ));
        assert!(
            out.lines().any(|l| l.starts_with("[ERROR] Tests run:")),
            "\n{out}"
        );
        assert!(
            out.lines().any(|l| l.starts_with("[INFO] BUILD FAILURE")),
            "\n{out}"
        );
    }

    #[test]
    fn no_tests_uses_native_surefire_warning() {
        let out = filter_mvn_test("[INFO] Building my-project 1.0\n[INFO] BUILD SUCCESS\n");
        assert_eq!(
            out,
            "[WARNING] No tests were executed!\n[INFO] BUILD SUCCESS"
        );
    }

    #[test]
    fn test_empty_input() {
        let output = filter_mvn_test("");
        assert_eq!(output, "[WARNING] No tests were executed!");
    }

    /// Maven can die before the reactor even starts: an unresolvable build
    /// *extension* produces no `T E S T S` marker, no reactor banner and no
    /// `BUILD FAILURE` line — only `[ERROR]` lines. Falling through to the
    /// surefire "no tests" warning there reads as "the build ran and had no
    /// tests" while dropping every line that carries the actual cause.
    #[test]
    fn bootstrap_failure_keeps_error_block() {
        let input =
            include_str!("../../../../tests/fixtures/mvn_extension_resolution_failure_raw.txt");
        let out = filter_mvn_test(input);
        assert!(
            !out.contains("No tests were executed"),
            "misleading no-tests verdict on a build that never started:\n{out}"
        );
        assert!(out.contains("Error executing Maven"), "\n{out}");
        assert!(out.contains("Caused by:"), "\n{out}");
        assert!(out.contains("could not be resolved"), "\n{out}");
        // Fidelity case, not a savings case: the whole raw output is the
        // diagnosis. The floor that applies here is never-worse.
        assert!(out.len() <= input.len(), "{} vs {}", out.len(), input.len());
    }

    /// `mvn test` in a directory with no POM is the same family: no reactor,
    /// no banner, and the single line that explains it ends in `-> [Help 1]`,
    /// which the shared boilerplate rule drops. Keeping the first `[ERROR]`
    /// line unconditionally is what saves it — and the compile filter must not
    /// be used here, since it would synthesize `[INFO] BUILD SUCCESS`.
    #[test]
    fn no_pom_reports_the_error_not_a_fabricated_success() {
        let out = filter_mvn_test(include_str!(
            "../../../../tests/fixtures/mvn_no_pom_raw.txt"
        ));
        assert!(!out.contains("BUILD SUCCESS"), "\n{out}");
        assert!(!out.contains("No tests were executed"), "\n{out}");
        assert!(out.contains("there is no POM in this directory"), "\n{out}");
    }

    /// Newer Maven prints the reactor banner even when there is no POM, so
    /// this one takes the `BUILD FAILURE` branch rather than the bootstrap
    /// one — and used to render the banner alone, with the reason dropped as
    /// `-> [Help 1]` boilerplate.
    #[test]
    fn no_pom_with_banner_keeps_the_reason() {
        let out = filter_mvn_test(include_str!(
            "../../../../tests/fixtures/mvn_no_pom_build_failure_raw.txt"
        ));
        assert!(out.contains("there is no POM in this directory"), "\n{out}");
        assert!(out.contains("BUILD FAILURE"), "\n{out}");
    }

    /// Third carrier of the same shape, real 2026-09-12 `./mvnw -q -o test`:
    /// a plugin missing from the local repository in offline mode. Maven's
    /// only diagnosis is the `[ERROR] Plugin … could not be resolved: … ->
    /// [Help 1]` summary line, and the render was a bare `[INFO] BUILD
    /// FAILURE` — the agent had to grep the tee log to learn why.
    #[test]
    fn offline_plugin_resolution_failure_keeps_the_reason() {
        let input = include_str!(
            "../../../../tests/fixtures/mvn_offline_plugin_resolution_failure_raw.txt"
        );
        let out = filter_mvn_test(input);
        assert!(out.contains("BUILD FAILURE"), "\n{out}");
        assert!(
            out.contains(
                "githook-maven-plugin:9.9.9 or one of its dependencies could not be resolved"
            ),
            "\n{out}"
        );
        assert!(out.contains("in offline mode"), "\n{out}");
        // The help-link epilogue around it stays boilerplate.
        assert!(!out.contains("Re-run Maven"), "\n{out}");
        assert!(!out.contains("cwiki.apache.org"), "\n{out}");
    }

    /// Stdout twin of `parse_content_keeps_the_actual_value_of_a_long_root_cause`
    /// (same real run, no XML reports): the `Caused by:` detail line was cut at
    /// 200 chars too, mid-URL, before `but was:`.
    #[test]
    fn stdout_path_keeps_the_actual_value_of_a_long_root_cause() {
        let out = filter_mvn_test(include_str!(
            "../../../../tests/fixtures/mvn_test_spock_long_assertion_raw.txt"
        ));
        assert!(
            out.contains(
                "but was:<https://api.example.com/candidates/575d83f6-4be6-1075-516b-be2cb327acd3/assessments/90224982-2017-4098-bfc8-48f7b60ec01d>"
            ),
            "\n{out}"
        );
    }

    /// Real 2026-09-12 `./mvnw -q verify -DskipITs`: all 139 tests pass, then
    /// `exec:exec (bundle-install)` fails because the child `bundle` dies on a
    /// Ruby `NameError` (on stderr, concatenated after Maven's footer). The
    /// render took the whole-output compile fallback and spent its head budget
    /// on the green tests' console chatter — 88 JUnit frames, then
    /// `... +1981 more lines` — so the test total, the failing mojo and the
    /// child's error were all elided. Four raw-log greps followed, and the
    /// NameError was never found.
    #[test]
    fn green_tests_then_a_failing_later_mojo_renders_that_mojo() {
        let input = include_str!(
            "../../../../tests/fixtures/mvn_verify_green_tests_then_exec_failure_slice_raw.txt"
        );
        let out = filter_mvn_test(input);
        assert!(
            out.contains("[INFO] Tests run: 139, Failures: 0, Errors: 0, Skipped: 1"),
            "\n{out}"
        );
        assert!(out.contains("[ERROR] Command execution failed."), "\n{out}");
        assert!(out.contains("[INFO] BUILD FAILURE"), "\n{out}");
        assert!(
            out.contains("exec-maven-plugin:3.3.0:exec (bundle-install) on project api"),
            "\n{out}"
        );
        // The child process's own diagnosis, from stderr after the footer.
        assert!(
            out.contains("uninitialized constant DidYouMean::SPELL_CHECKERS (NameError)"),
            "\n{out}"
        );
        // None of the green tests' console output, none of the stderr noise.
        assert!(!out.contains("org.junit.platform"), "\n{out}");
        assert!(!out.contains("more lines"), "\n{out}");
        assert!(!out.contains("ch.qos.logback"), "\n{out}");
        assert!(!out.contains("WARNING: A restricted method"), "\n{out}");
        assert!(out.len() < 1500, "{} chars:\n{out}", out.len());
    }

    /// Real 2026-09-15 friendly-id `mvn -Pjmh -pl friendly-id test`: a test
    /// prints its own report to stdout, and the report's heading is a bare
    /// `Results:` line. The parser took it for surefire's summary marker,
    /// then took the next class line (`Tests run: 1 … -- in
    /// AnalyzeGeneratedIdsTest`) for the total. The render said `Tests run:
    /// 1` for a 7099-test run, and the agent grepped the per-class digest
    /// four times to find out which tests had actually run.
    #[test]
    fn a_bare_results_line_from_test_stdout_is_not_the_summary() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_stdout_results_line_raw.txt");
        let out = filter_mvn_test(input);
        assert!(
            out.contains("[INFO] Tests run: 7099, Failures: 0, Errors: 0, Skipped: 0"),
            "\n{out}"
        );
        assert!(!out.contains("Tests run: 1,"), "\n{out}");
        assert!(out.contains("[INFO] BUILD SUCCESS"), "\n{out}");
    }

    /// Real 2026-09-15 git-client `clean verify` with one failing test: Brave's
    /// span reporter logs every HTTP span through java.util.logging, so its
    /// `INFO: {"traceId":…}` lines land on stderr after Maven's footer and the
    /// footer-stderr recovery rendered three of them under `BUILD FAILURE`.
    /// JUL records carry no diagnosis at `INFO`; the child process's own error
    /// line after them must still survive.
    #[test]
    fn footer_stderr_drops_jul_info_records() {
        let base = include_str!(
            "../../../../tests/fixtures/mvn_verify_green_tests_then_exec_failure_slice_raw.txt"
        );
        let jul = concat!(
            r#"INFO: {"traceId":"7c70267dba8b82fc","id":"7c70267dba8b82fc","kind":"CLIENT","name":"GET","timestamp":1789462582139544,"duration":332053,"localEndpoint":{"serviceName":"gitClient","ipv4":"172.20.1.2"},"tags":{"http.method":"GET","http.path":"/example/friendly-id.git/info/refs"}}"#,
            "\n",
            r#"INFO: {"traceId":"f623c432ede573df","id":"f623c432ede573df","kind":"CLIENT","name":"POST","timestamp":1789462582484836,"duration":304140,"localEndpoint":{"serviceName":"gitClient","ipv4":"172.20.1.2"},"tags":{"http.method":"POST","http.path":"/example/friendly-id.git/git-upload-pack"}}"#,
            "\n",
        );
        let marker = "/home/user/.local/share/gem/ruby/gems/bundler-2.2.22/lib/bundler/vendor/thor/lib/thor/error.rb:105:";
        assert_eq!(base.matches(marker).count(), 1, "fixture shape changed");
        let input = base.replacen(marker, &format!("{jul}{marker}"), 1);
        let out = filter_mvn_test(&input);
        assert!(!out.contains("traceId"), "\n{out}");
        assert!(
            out.contains("uninitialized constant DidYouMean::SPELL_CHECKERS (NameError)"),
            "\n{out}"
        );
    }

    /// The bootstrap guard keys off a *failed* build, not off the mere
    /// presence of an `[ERROR]` line — a plugin that grumbles on an
    /// otherwise green build still gets the native no-tests warning.
    #[test]
    fn stray_error_line_on_a_successful_build_still_reports_no_tests() {
        let out = filter_mvn_test(
            "[INFO] Building my-project 1.0\n[ERROR] plugin grumbled\n[INFO] BUILD SUCCESS\n",
        );
        assert_eq!(
            out,
            "[WARNING] No tests were executed!\n[INFO] BUILD SUCCESS"
        );
    }

    #[test]
    fn test_filter_many_failures_output() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_many_failures.txt");
        let output = filter_mvn_test(input);
        assert!(
            output.contains("Tests run: 28, Failures: 0, Errors: 28, Skipped: 0"),
            "should show maven-native aggregate line, got: {}",
            output
        );
        assert!(
            output.contains("[ERROR]   ... +4 more failures"),
            "should cap at 10 and show remaining count, [ERROR]-prefixed, got: {}",
            output
        );
    }

    #[test]
    fn test_filter_multimodule_output() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_multimodule.txt");
        let output = filter_mvn_test(input);
        assert!(
            output.contains("Tests run: 860, Failures: 0, Errors: 4, Skipped: 4"),
            "should show maven-native aggregate line across modules, got: {}",
            output
        );
        assert!(
            output.contains("GitDiffReaderTest.shouldBuildDiff"),
            "should list failure from services module"
        );
        assert!(
            output.contains("ServiceUnavailableException"),
            "should include error details"
        );
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );
    }

    #[test]
    fn test_filter_pass_large_ansi() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_pass_large_ansi.txt");
        let output = filter_mvn_test(input);
        assert!(
            output.contains("[INFO] Tests run: 959, Failures: 0, Errors: 0, Skipped: 9"),
            "should show maven-native aggregate line (959 run, 9 skipped), got: {}",
            output
        );
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );
        assert!(
            !output.contains("PortUnreachableException"),
            "should strip app log noise"
        );
        assert!(!output.contains("[stdout]"), "should strip [stdout] lines");
        assert!(
            !output.contains("liquibase"),
            "should strip liquibase stderr"
        );
    }

    #[test]
    fn test_no_test_section() {
        let input = "[INFO] Building my-project 1.0\n[INFO] BUILD SUCCESS\n";
        let output = filter_mvn_test(input);
        assert_eq!(
            output,
            "[WARNING] No tests were executed!\n[INFO] BUILD SUCCESS"
        );
    }

    /// `install -DskipTests` rendered as "No tests were executed! … check
    /// pom.xml" with no verdict; an agent then listed `~/.m2` to learn whether
    /// the install had worked (2026-12-14, 89 of 120 such builds since
    /// September). Real `mvn package -DskipTests` log.
    #[test]
    fn skipped_tests_keep_surefire_s_own_line_and_the_verdict() {
        let raw = include_str!("../../../../tests/fixtures/mvn_package_skip_tests_raw.txt");
        let tmp = tempfile::tempdir().expect("tempdir");
        let expected = "[INFO] Tests are skipped.\n[INFO] BUILD SUCCESS";
        assert_eq!(filter_mvn_test(raw), expected);
        assert_eq!(render_test_run(raw, &run_in(tmp.path())).text, expected);
    }

    /// Real 2026-12-14 stubborn-contract run: the failing test takes two
    /// parameters, and the space in `(GenerateTestsMojo, Path)` hid its
    /// header — the render said `Errors: 1` and named nothing.
    const NESTED_MODULE_PARAMS: &str =
        include_str!("../../../../tests/fixtures/mvn_test_nested_module_params_slice_raw.txt");

    #[test]
    fn a_failing_test_with_a_space_in_its_name_is_reported() {
        let out = filter_mvn_test(NESTED_MODULE_PARAMS);
        assert!(
            out.contains(
                "GenerateTestsMojoIntegrationTests.shouldRegenerateTestsWhenTheGenerationFailedOnTheSameContracts(GenerateTestsMojo, Path) <<< FAILURE!"
            ),
            "{out}"
        );
        assert!(out.contains("NoSuchFileException: "), "{out}");
        assert!(
            out.contains("GenerateTestsMojoIntegrationTests.java:158"),
            "{out}"
        );
    }

    /// Surefire lists the tests of a failing class that passed, tagged
    /// `[ERROR]` like the failing one but without `<<<`.
    #[test]
    fn a_passing_test_of_a_failing_class_is_not_a_failure_detail() {
        let out = filter_mvn_test(NESTED_MODULE_PARAMS);
        for passed in [
            "shouldGenerateTestsFromContracts",
            "shouldKeepGeneratedTestsInTheTestSourcesWhenNothingChanged",
        ] {
            assert!(!out.contains(passed), "{passed} rendered:\n{out}");
        }
        let one_frame = "[INFO]  T E S T S\n[INFO] Running com.example.ATest\n\
             [ERROR] com.example.ATest.fails(A, B) -- Time elapsed: 0.1 s <<< FAILURE!\n\
             java.lang.AssertionError: boom\n\n\
             [ERROR] com.example.ATest.passes(A, B) -- Time elapsed: 0.1 s\n\
             [INFO] Results:\n\
             [ERROR] Tests run: 2, Failures: 1, Errors: 0, Skipped: 0\n\
             [INFO] BUILD FAILURE\n";
        let out = filter_mvn_test(one_frame);
        assert!(out.contains("ATest.fails(A, B)"), "{out}");
        assert!(!out.contains("ATest.passes"), "{out}");
    }

    /// The module sits two levels down (`tools/plugin`), below the depth-1
    /// walk; Surefire names its report directory in the failure itself.
    #[test]
    fn reports_of_a_nested_module_are_found_where_surefire_names_them() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("tools/plugin/target/surefire-reports");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::copy(
            "tests/fixtures/java/surefire-reports/TEST-com.example.FailingTest.xml",
            dir.join("TEST-com.example.FailingTest.xml"),
        )
        .expect("copy");
        let raw = surefire_stdout(
            "surefire",
            &[],
            &[("com.example.FailingTest.shouldReturnUser", "boom")],
            [2, 2, 0, 0],
        );
        for wording in ["See", "Please refer to"] {
            let raw = format!(
                "{raw}[ERROR] {wording} {} for the individual test results.\n",
                dir.display()
            );
            let out = render_test_run(&raw, &run_in(tmp.path())).text;
            // Only the XML knows this second failure.
            assert!(out.contains("shouldHandleNull"), "{out}");
            assert!(!out.contains("no XML reports"), "{out}");
        }
    }

    #[test]
    fn a_report_directory_is_read_once_when_surefire_names_it_too() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let raw = format!(
            "[ERROR] See {} for the individual test results.\n",
            dir.display()
        );
        let (surefire, failsafe) = report_dirs(tmp.path(), &raw);
        assert_eq!(surefire, vec![dir]);
        assert!(failsafe.is_empty());
    }

    /// Read twice, it would list every failure twice.
    #[cfg(unix)]
    #[test]
    fn a_report_directory_named_through_a_symlink_is_read_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("real/target/surefire-reports");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path().join("real"), &link).expect("symlink");
        let raw = format!(
            "[ERROR] See {}/target/surefire-reports for the individual test results.\n",
            link.display()
        );
        let (surefire, _) = report_dirs(&tmp.path().join("real"), &raw);
        assert_eq!(surefire, vec![dir]);
    }

    #[test]
    fn module_name_is_the_path_down_to_its_target_directory() {
        let cwd = Path::new("/w");
        let module = |dir: &str| module_for_dir(Path::new(dir), cwd);
        assert_eq!(module("/w/target/surefire-reports"), None);
        assert_eq!(
            module("/w/services/target/surefire-reports").as_deref(),
            Some("services")
        );
        assert_eq!(
            module("/w/tools/plugin/target/surefire-reports").as_deref(),
            Some("tools/plugin")
        );
        assert_eq!(module("/elsewhere/target/surefire-reports"), None);
    }

    #[test]
    fn test_filter_verify_auth_counts() {
        let input = include_str!("../../../../tests/fixtures/mvn_verify_auth.txt");
        let output = filter_mvn_test(input);
        assert!(
            output.contains("[INFO] Tests run: 688, Failures: 0, Errors: 0, Skipped: 8")
                && output.contains("[INFO] Tests run: 262, Failures: 0, Errors: 0, Skipped: 1"),
            "surefire (688/8) and failsafe (262/1) totals must stay apart, got: {}",
            output
        );
        assert!(
            !output.contains("Total time"),
            "Total time leaked: {output}"
        );
        assert!(
            !output.contains("BUILD FAILURE"),
            "passing verify run should not say FAILURE, got: {}",
            output
        );
    }

    /// Every captured `mvn test` / `mvn verify` run rendered through the seam
    /// both test runners share, pinned byte for byte: the stdout alone, then
    /// with reports looked for and none found, then — where the capture came
    /// with its own XML — with those reports in scope. The text, the digest
    /// written beside the tee log and the reference flag are all pinned.
    #[test]
    fn test_run_render_golden() {
        type Reports = &'static [(&'static str, &'static str)];
        let runs: &[(&str, &str, Reports)] = &[
            (
                "mvn_test_archunit_assertj_raw",
                include_str!("../../../../tests/fixtures/mvn_test_archunit_assertj_raw.txt"),
                &[
                    (
                        "TEST-com.example.ApiArchTest.xml",
                        include_str!(
                            "../../../../tests/fixtures/surefire_xml/TEST-com.example.ApiArchTest.xml"
                        ),
                    ),
                    (
                        "TEST-com.example.ImportsTest.xml",
                        include_str!(
                            "../../../../tests/fixtures/surefire_xml/TEST-com.example.ImportsTest.xml"
                        ),
                    ),
                ],
            ),
            (
                "mvn_test_compile_bad_class_files_raw",
                include_str!("../../../../tests/fixtures/mvn_test_compile_bad_class_files_raw.txt"),
                &[],
            ),
            (
                "mvn_test_compile_fail_slice_raw",
                include_str!("../../../../tests/fixtures/mvn_test_compile_fail_slice_raw.txt"),
                &[],
            ),
            (
                "mvn_test_compile_failure",
                include_str!("../../../../tests/fixtures/mvn_test_compile_failure.txt"),
                &[],
            ),
            (
                "mvn_test_compile_liquibase_changeset_records_raw",
                include_str!(
                    "../../../../tests/fixtures/mvn_test_compile_liquibase_changeset_records_raw.txt"
                ),
                &[],
            ),
            (
                "mvn_test_compile_overload_failure",
                include_str!("../../../../tests/fixtures/mvn_test_compile_overload_failure.txt"),
                &[],
            ),
            (
                "mvn_test_compile_plugin_realm_dump_raw",
                include_str!(
                    "../../../../tests/fixtures/mvn_test_compile_plugin_realm_dump_raw.txt"
                ),
                &[],
            ),
            (
                "mvn_test_compile_repeated_errors_raw",
                include_str!("../../../../tests/fixtures/mvn_test_compile_repeated_errors_raw.txt"),
                &[],
            ),
            (
                "mvn_test_compilefail_eval",
                include_str!("../../../../tests/fixtures/mvn_test_compilefail_eval.txt"),
                &[],
            ),
            (
                "mvn_test_fail_auth",
                include_str!("../../../../tests/fixtures/mvn_test_fail_auth.txt"),
                &[],
            ),
            (
                "mvn_test_fail_caused_by",
                include_str!("../../../../tests/fixtures/mvn_test_fail_caused_by.txt"),
                &[],
            ),
            (
                "mvn_test_fail_slice_raw",
                include_str!("../../../../tests/fixtures/mvn_test_fail_slice_raw.txt"),
                &[],
            ),
            (
                "mvn_test_failure_stack_isolation",
                include_str!("../../../../tests/fixtures/mvn_test_failure_stack_isolation.txt"),
                &[],
            ),
            (
                "mvn_test_forked_vm_crash",
                include_str!("../../../../tests/fixtures/mvn_test_forked_vm_crash.txt"),
                &[],
            ),
            (
                "mvn_test_large_suite",
                include_str!("../../../../tests/fixtures/mvn_test_large_suite.txt"),
                &[],
            ),
            (
                "mvn_test_many_failures",
                include_str!("../../../../tests/fixtures/mvn_test_many_failures.txt"),
                &[],
            ),
            (
                "mvn_test_multifail_slice_raw",
                include_str!("../../../../tests/fixtures/mvn_test_multifail_slice_raw.txt"),
                &[],
            ),
            (
                "mvn_test_multimodule",
                include_str!("../../../../tests/fixtures/mvn_test_multimodule.txt"),
                &[],
            ),
            (
                "mvn_test_no_matching_tests",
                include_str!("../../../../tests/fixtures/mvn_test_no_matching_tests.txt"),
                &[],
            ),
            (
                "mvn_test_pass_large_ansi",
                include_str!("../../../../tests/fixtures/mvn_test_pass_large_ansi.txt"),
                &[],
            ),
            (
                "mvn_test_pass_mavenmcp",
                include_str!("../../../../tests/fixtures/mvn_test_pass_mavenmcp.txt"),
                &[],
            ),
            (
                "mvn_test_pass_slice_raw",
                include_str!("../../../../tests/fixtures/mvn_test_pass_slice_raw.txt"),
                &[],
            ),
            (
                "mvn_test_quiet_contract_plugin_raw",
                include_str!("../../../../tests/fixtures/mvn_test_quiet_contract_plugin_raw.txt"),
                &[],
            ),
            (
                "mvn_test_reactor_fail",
                include_str!("../../../../tests/fixtures/mvn_test_reactor_fail.txt"),
                &[],
            ),
            (
                "mvn_test_reactor_module_failure",
                include_str!("../../../../tests/fixtures/mvn_test_reactor_module_failure.txt"),
                &[],
            ),
            (
                "mvn_test_reactor_pass",
                include_str!("../../../../tests/fixtures/mvn_test_reactor_pass.txt"),
                &[],
            ),
            (
                "mvn_test_spock_long_assertion_raw",
                include_str!("../../../../tests/fixtures/mvn_test_spock_long_assertion_raw.txt"),
                &[(
                    "TEST-com.example.api.v2.candidate.CandidatesDocumentationV2Spec.xml",
                    include_str!(
                        "../../../../tests/fixtures/surefire_xml/TEST-com.example.api.v2.candidate.CandidatesDocumentationV2Spec.xml"
                    ),
                )],
            ),
            (
                "mvn_test_stdout_results_line_raw",
                include_str!("../../../../tests/fixtures/mvn_test_stdout_results_line_raw.txt"),
                &[],
            ),
            (
                "mvn_verify_auth",
                include_str!("../../../../tests/fixtures/mvn_verify_auth.txt"),
                &[],
            ),
            (
                "mvn_verify_green_tests_then_exec_failure_slice_raw",
                include_str!(
                    "../../../../tests/fixtures/mvn_verify_green_tests_then_exec_failure_slice_raw.txt"
                ),
                &[],
            ),
            (
                "mvn_verify_quiet_springboot_logs_raw",
                include_str!("../../../../tests/fixtures/mvn_verify_quiet_springboot_logs_raw.txt"),
                &[],
            ),
            (
                "mvn_verify_werror_raw_type_raw",
                include_str!("../../../../tests/fixtures/mvn_verify_werror_raw_type_raw.txt"),
                &[],
            ),
        ];
        for (name, raw, reports) in runs {
            let mut out = String::from("== stdout alone ==\n");
            out.push_str(&render_test_run(raw, &RunContext::text_only()).text);

            let empty = tempfile::tempdir().expect("tempdir");
            out.push_str("\n\n== reports looked for, none found ==\n");
            out.push_str(&golden_render(raw, empty.path()));

            if !reports.is_empty() {
                let root = tempfile::tempdir().expect("tempdir");
                let dir = root.path().join("target/surefire-reports");
                std::fs::create_dir_all(&dir).expect("report dir");
                for (file, xml) in *reports {
                    std::fs::write(dir.join(file), xml).expect("write report");
                }
                out.push_str("\n\n== this run's reports in scope ==\n");
                out.push_str(&golden_render(raw, root.path()));
            }
            insta::with_settings!({ snapshot_suffix => *name }, {
                insta::assert_snapshot!(out);
            });
        }
    }

    fn golden_render(raw: &str, root: &Path) -> String {
        let ctx = RunContext {
            app_packages: pkgs("com.example"),
            reports: Some(ReportLookup {
                root: root.to_path_buf(),
                started_at: std::time::SystemTime::now() - std::time::Duration::from_secs(60),
            }),
        };
        let enriched = render_test_run(raw, &ctx);
        format!(
            "{}\n-- reference line: {}\n-- digest:\n{}",
            enriched.text,
            enriched.reference,
            enriched.digest.as_deref().unwrap_or("(none)")
        )
    }

    /// Output another filter rendered is not a test run, and enrichment read
    /// it as one: a compile failure under `mvn test` got `no XML reports
    /// under target/surefire-reports/` appended — 93 of the 109 real
    /// renders that carried the warning (2026-09-22..11-20) were javac
    /// errors, none was a failed test run missing its reports. With fresh
    /// reports in the tree the same render grew a `(reports: …)` footer and
    /// a digest instead. Neither belongs under a build that never tested.
    #[test]
    fn delegated_output_is_rendered_as_its_filter_left_it() {
        let runs = [
            (
                "compile failure",
                include_str!("../../../../tests/fixtures/mvn_test_compile_fail_slice_raw.txt"),
            ),
            (
                "no POM",
                include_str!("../../../../tests/fixtures/mvn_no_pom_raw.txt"),
            ),
            (
                "unresolvable extension",
                include_str!("../../../../tests/fixtures/mvn_extension_resolution_failure_raw.txt"),
            ),
            (
                "crashed fork",
                include_str!("../../../../tests/fixtures/mvn_test_forked_vm_crash.txt"),
            ),
        ];
        for (case, raw) in runs {
            let expected = parse_test_run(raw, &pkgs("com.example"));
            assert!(
                matches!(expected, TestFilterResult::Delegated(_)),
                "{case}: fixture must take a delegated branch"
            );
            let expected = expected.into_text();
            let empty = tempfile::tempdir().expect("tempdir");
            let fresh = tmp_with_reports(2);
            for root in [empty.path(), fresh.path()] {
                let out = render_test_run(raw, &run_in(root));
                assert_eq!(out.text, expected, "{case}: enrichment touched the render");
                assert!(out.digest.is_none() && !out.reference, "{case}: digest");
            }
        }
    }

    /// Green tests followed by a failing mojo (here an `exec` step) kept
    /// their per-class breakdown only in the digest file, behind a
    /// `[full per-class report: …]` line: the agent had to open a file to
    /// see what the same tests show inline on a clean build.
    #[test]
    fn green_tests_before_a_failing_mojo_list_their_classes_inline() {
        let raw = include_str!(
            "../../../../tests/fixtures/mvn_verify_green_tests_then_exec_failure_slice_raw.txt"
        );
        let class = "com.example.api.candidates.CandidateControllerTest";
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&dir).expect("report dir");
        let xml = include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        )
        .replace("com.example.auth.user.UsersTest", class);
        std::fs::write(dir.join(format!("TEST-{class}.xml")), xml).expect("write report");

        let out = render_test_run(raw, &run_in(tmp.path()));
        let line = format!("[INFO] Tests run: 5 -- in {class}");
        let at = |needle: &str| {
            out.text
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} missing:\n{}", out.text))
        };
        assert!(
            at(&line) < at("[ERROR] Command execution failed."),
            "\n{}",
            out.text
        );
        assert!(at("[INFO] Tests run: 139") < at(&line), "\n{}", out.text);
        assert!(!out.reference, "one class fits inline:\n{}", out.text);
        assert!(out.digest.is_some(), "the digest is still written");
    }

    /// [`render_pass_inline`] on a stdout pass summary: the aggregate block
    /// split at the failsafe marker of a dual render, the footer peeled off.
    fn pass_inline(
        summary: &str,
        surefire: Option<&SurefireResult>,
        failsafe: Option<&SurefireResult>,
    ) -> (String, bool) {
        let (head, footer) = match summary.strip_suffix("\n[INFO] BUILD SUCCESS") {
            Some(head) => (head, true),
            None => (summary, false),
        };
        match head.find("\n[INFO] --- failsafe") {
            Some(idx) => render_pass_inline(
                &head[..idx],
                Some(&head[idx + 1..]),
                footer,
                surefire,
                failsafe,
            ),
            None => render_pass_inline(head, None, footer, surefire, failsafe),
        }
    }

    /// Class names a run announces, for `tmp_with_reports(n)`'s `Suite{i}Test`
    /// reports (their file names carry `com.example.`, not the class's package).
    const SUITES: [&str; 8] = [
        "com.example.Suite0Test",
        "com.example.Suite1Test",
        "com.example.Suite2Test",
        "com.example.Suite3Test",
        "com.example.Suite4Test",
        "com.example.Suite5Test",
        "com.example.Suite6Test",
        "com.example.Suite7Test",
    ];

    /// Console output of a run with a single test plugin (see [`test_section`]).
    fn surefire_stdout(
        plugin: &str,
        classes: &[&str],
        failing: &[(&str, &str)],
        totals: [u32; 4],
    ) -> String {
        let ok = totals[1] + totals[2] == 0;
        build_log(&[test_section(plugin, classes, failing, totals)], ok)
    }

    /// Context of a run that started a minute ago in `root`: its reports
    /// are fresh, and `app_packages` is `com.example`.
    fn run_in(root: &Path) -> RunContext {
        RunContext {
            app_packages: pkgs("com.example"),
            reports: Some(ReportLookup {
                root: root.to_path_buf(),
                started_at: std::time::SystemTime::now() - std::time::Duration::from_secs(60),
            }),
        }
    }

    #[test]
    fn enrich_pass_small_run_inlines_classes_and_carries_digest() {
        let tmp = tmp_with_reports(2);
        let raw = surefire_stdout("surefire", &SUITES[..2], &[], [24, 0, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        // Inline breakdown is rendered in surefire's own line shape, not the
        // old compact "Suite0Test:" form.
        assert!(
            out.text
                .contains("[INFO] Tests run: 5 -- in com.example.auth.user.Suite0Test"),
            "inline class list, got: {}",
            out.text
        );
        assert!(out.digest.is_some(), "digest written even for inline runs");
        assert!(
            !out.reference,
            "2 classes fit inline — no reference line needed"
        );
    }

    #[test]
    fn enrich_pass_inline_breakdown_precedes_build_success() {
        // The pass summary now ends with a maven-native trailer; the inline
        // class breakdown must slot in before it so BUILD SUCCESS stays the
        // final line (agents `tail` the output expecting the footer last).
        let tmp = tmp_with_reports(2);
        let raw = surefire_stdout("surefire", &SUITES[..2], &[], [24, 0, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(
            out.text
                .contains("[INFO] Tests run: 5 -- in com.example.auth.user.Suite0Test"),
            "inline class list, got: {}",
            out.text
        );
        assert_eq!(
            out.text.lines().last(),
            Some("[INFO] BUILD SUCCESS"),
            "BUILD SUCCESS must stay last, got: {}",
            out.text
        );
    }

    #[test]
    fn enrich_pass_large_run_defers_to_digest() {
        let tmp = tmp_with_reports(6);
        let raw = surefire_stdout("surefire", &SUITES[..6], &[], [72, 0, 0, 0]);
        let text = "[INFO] Tests run: 72, Failures: 0, Errors: 0, Skipped: 0\n[INFO] BUILD SUCCESS";
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert_eq!(out.text, text);
        assert!(out.reference);
        let digest = out.digest.expect("digest for large run");
        assert!(
            digest.contains("Suite5Test"),
            "all classes in digest, got: {digest}"
        );
    }

    #[test]
    fn enrich_clean_run_without_reports_passes_through() {
        // Replaces enrich_happy_path_passes_through_without_io: the pass path now
        // performs discovery I/O, but with no reports found the summary must come
        // back byte-identical and nothing is written. Native-format input (not
        // the old synthetic "mvn test: …" string) so this actually clears the
        // prefix gate and exercises the `passing && digest.is_none()`
        // passthrough branch instead of the early non-prefixed exit.
        let tmp = tempfile::tempdir().unwrap();
        let raw = surefire_stdout("surefire", &SUITES[..2], &[], [42, 0, 0, 0]);
        let text = "[INFO] Tests run: 42, Failures: 0, Errors: 0, Skipped: 0\n[INFO] BUILD SUCCESS";
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert_eq!(out.text, text);
        assert_eq!(out.digest, None);
    }

    #[test]
    fn enrich_pass_with_skipped_count_in_summary_still_enriches() {
        // "N passed, K skipped (t)" summaries used to bypass the old
        // `looks_clean` substring check; the new pass gate must catch them.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("TEST-com.example.MicrosoftEntraIdClient2Test.xml"),
            include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
            ),
        )
        .unwrap();
        let raw = surefire_stdout(
            "surefire",
            &["com.example.MicrosoftEntraIdClient2Test"],
            &[],
            [13, 0, 0, 8],
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(out.digest.is_some());
        let digest = out.digest.unwrap();
        assert!(
            digest.contains("skipped:"),
            "skipped names in digest, got: {digest}"
        );
        assert!(out.reference, "8 skipped > inline cap");
    }

    /// Surefire writes `type="Wanted but not invoked"` for Mockito — the text
    /// before the first `:` of the trace, not a class — and the message opens
    /// with that same sentence. 13 real auth renders printed it twice; Spock's
    /// `Condition not satisfied:` has the same shape.
    #[test]
    fn enrich_failure_does_not_double_a_sentence_type_label() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("TEST-com.example.audit.SecurityLogServiceTest.xml"),
            include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.audit.SecurityLogServiceTest.xml"
            ),
        )
        .unwrap();
        let raw = surefire_stdout(
            "surefire",
            &[],
            &[(
                "com.example.audit.SecurityLogServiceTest.loggedInFailed_storesTheReason",
                "Wanted but not invoked:",
            )],
            [1, 1, 0, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert_eq!(
            out.text.matches("Wanted but not invoked:").count(),
            1,
            "{}",
            out.text
        );
        assert!(
            out.text
                .contains("[ERROR]     Wanted but not invoked:\n[ERROR]     repository.save(\"u-1: bad password\");"),
            "{}",
            out.text
        );
    }

    /// AssertJ's `isInstanceOf` puts the actual exception's top frames and a
    /// `...(N remaining lines not displayed …)` note into the *message*.
    /// Surefire writes that message into the trace too, so the frames
    /// rendered twice: once under the label, once (compacted) as the trace.
    /// 23.3k chars over 23 real renders of 2026-11-12..20, mostly TDD RED runs
    /// against `UnsupportedOperationException` stubs. Fixture: real report of
    /// that shape (installed render 2449 chars). Since the trace's message
    /// runs up to the frames that close it, those frames are the message's and
    /// print once, under the label; AssertJ's cut-frames note does not.
    #[test]
    fn enrich_failure_does_not_repeat_assertj_message_frames() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("TEST-com.example.purge.PurgeClientTest.xml"),
            include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.purge.PurgeClientTest.xml"
            ),
        )
        .unwrap();
        let raw = surefire_stdout(
            "surefire",
            &[],
            &[
                (
                    "com.example.purge.PurgeClientTest.should_map_io_error_to_unavailable",
                    "Expecting actual throwable to be an instance of: java.io.IOException",
                ),
                (
                    "com.example.purge.PurgeClientTest.should_report_a_start_without_an_answer_as_unavailable",
                    "Expecting actual throwable to be an instance of: java.io.IOException",
                ),
            ],
            [2, 2, 0, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));
        let text = &out.text;
        // The throw site still lands once per test.
        assert_eq!(
            text.matches("PurgeClient.preview(PurgeClient.java:5)")
                .count(),
            1,
            "{text}"
        );
        assert_eq!(
            text.matches("PurgeClient.start(PurgeClient.java:9)")
                .count(),
            1,
            "{text}"
        );
        assert!(
            !text.contains("setMaxStackTraceElementsDisplayed"),
            "{text}"
        );
        // The message itself — what was expected and what was thrown — stays.
        assert!(
            text.contains(
                "[ERROR]     but was:\n[ERROR]       java.lang.UnsupportedOperationException\n"
            ),
            "{text}"
        );
        assert_eq!(text.matches("<<< FAILURE!").count(), 2, "{text}");
    }

    /// Real auth runs (09-29, 09-30): 7 and 8 failures, each with ~1.5k of
    /// captured app log, rendered 15k and 13.7k. Claude Code middle-cuts a
    /// Bash result past ~10k, which deleted the middle failures — names and
    /// messages included. Reproduced as 8 failing tests logging the same
    /// shape (installed render: 14240 chars).
    #[test]
    fn enrich_failure_shrinks_captured_output_to_fit_the_render_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("TEST-com.example.scim.ScimUserControllerIntegrationTest.xml"),
            include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.scim.ScimUserControllerIntegrationTest.xml"
            ),
        )
        .unwrap();
        let cases = [
            ("should_pick_the_work_email_from_a_pathless_patch", "a"),
            (
                "should_converge_when_userName_is_patched_onto_a_user_holding_mail",
                "b",
            ),
            (
                "should_create_a_user_with_the_login_from_userName_and_the_email_from_work_email",
                "c",
            ),
            (
                "should_keep_the_login_when_only_the_work_email_changes",
                "d",
            ),
            ("should_reject_a_duplicate_work_email", "e"),
            (
                "should_return_409_when_userName_is_another_users_login",
                "f",
            ),
            (
                "should_move_the_upn_held_in_email_to_login_when_work_email_is_patched",
                "g",
            ),
            ("should_clear_the_work_email_on_a_remove_patch", "h"),
        ];
        let tests: Vec<String> = cases
            .iter()
            .map(|(method, _)| {
                format!("com.example.scim.ScimUserControllerIntegrationTest.{method}")
            })
            .collect();
        let failing: Vec<(&str, &str)> = tests
            .iter()
            .map(|test| (test.as_str(), "expected: <409> but was: <200>"))
            .collect();
        let raw = surefire_stdout("surefire", &[], &failing, [8, 8, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path())).text;

        assert!(
            out.len() <= RENDER_BUDGET,
            "render must fit the host's window ({} chars):\n{out}",
            out.len()
        );
        for (method, email) in cases {
            assert!(
                out.contains(&format!(
                    "[ERROR]   com.example.scim.ScimUserControllerIntegrationTest.{method} <<< FAILURE!"
                )),
                "lost failure `{method}`:\n{out}"
            );
            assert!(
                out.contains(&format!(
                    "at com.example.scim.ScimUserControllerIntegrationTest.{method}("
                )),
                "lost the frame of `{method}`:\n{out}"
            );
            // The tail of the log is what ran right before the assertion.
            assert!(
                out.contains(&format!("email={email}@example.com")),
                "lost the last captured line of `{method}`:\n{out}"
            );
        }
        assert_eq!(out.matches("AssertionFailedError: ").count(), 8, "{out}");
        assert!(out.contains("lines truncated)"), "{out}");
        assert_eq!(out.matches("captured output:").count(), 8, "{out}");
    }

    #[test]
    fn enrich_failure_under_the_budget_keeps_captured_output_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&dir).unwrap();
        // Two of the eight failures: well inside the window.
        let xml = include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.scim.ScimUserControllerIntegrationTest.xml"
        );
        let start = xml.find("  <testcase name=\"should_converge").unwrap();
        let end = xml.find("</testsuite>").unwrap();
        let mut two = xml[..start].to_string();
        two.push_str(&xml[end..]);
        std::fs::write(
            dir.join("TEST-com.example.scim.ScimUserControllerIntegrationTest.xml"),
            two,
        )
        .unwrap();
        let raw = surefire_stdout(
            "surefire",
            &[],
            &[
                (
                    "com.example.scim.ScimUserControllerIntegrationTest.should_pick_the_work_email_from_a_pathless_patch",
                    "expected: <409> but was: <200>",
                ),
                (
                    "com.example.scim.ScimUserControllerIntegrationTest.should_clear_the_work_email_on_a_remove_patch",
                    "expected: <409> but was: <200>",
                ),
            ],
            [2, 2, 0, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path())).text;
        assert!(out.contains("<<< FAILURE!"), "{out}");
        assert!(!out.contains("lines truncated)"), "{out}");
    }

    #[test]
    fn enrich_no_tests_with_no_reports_emits_red_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = surefire_stdout("surefire", &[], &[], [0, 0, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(
            out.text.contains("No tests were executed"),
            "got: {}",
            out.text
        );
        assert!(out.text.contains("surefire"), "got: {}", out.text);
    }

    #[test]
    fn enrich_no_tests_native_warning_is_goal_independent() {
        // The native surefire warning carries no goal — a verify-goal call
        // must emit the same `[WARNING] No tests were executed!` line as test,
        // with no synthetic `mvn <goal>:` prose.
        let tmp = tempfile::tempdir().unwrap();
        let raw = surefire_stdout("surefire", &[], &[], [0, 0, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(
            out.text.contains("No tests were executed"),
            "zero-tests branch must fire for verify, got: {}",
            out.text
        );
        assert!(
            !out.text.contains("mvn verify"),
            "native warning must not reference the goal, got: {}",
            out.text
        );
    }

    #[test]
    fn snapshot_verify_auth() {
        let input = include_str!("../../../../tests/fixtures/mvn_verify_auth.txt");
        let output = filter_mvn_test(input);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn test_filter_mvn_test_still_emits_test_prefix() {
        // Renamed intent: goal parameterization must NOT reintroduce the old
        // synthetic 'mvn test:' prefix — the native subset starts with
        // Maven's own [INFO]/[ERROR] aggregate line instead.
        let input = include_str!("../../../../tests/fixtures/mvn_test_pass_mavenmcp.txt");
        let output = filter_mvn_test(input);
        assert!(
            !output.starts_with("mvn test:"),
            "synthetic 'mvn test:' prefix leaked after goal parameterization, got: {}",
            output
        );
        assert!(
            output.starts_with("[INFO]"),
            "test filter must emit Maven's own [INFO]-prefixed aggregate line, got: {}",
            output
        );
    }

    #[test]
    fn shorten_exception_header_strips_fqn_package() {
        // Standard Java exception header: `org.junit.ComparisonFailure: msg`
        assert_eq!(
            super::shorten_exception_header(
                "org.junit.ComparisonFailure: expected:<He[llo]!> but was:<He[re I am]!>",
            ),
            "ComparisonFailure: expected:<He[llo]!> but was:<He[re I am]!>",
        );
        assert_eq!(
            super::shorten_exception_header("java.lang.NullPointerException: x"),
            "NullPointerException: x",
        );
    }

    #[test]
    fn shorten_exception_header_passthrough_for_non_fqn() {
        // Messages without a package-qualified prefix stay untouched.
        assert_eq!(
            super::shorten_exception_header("expected:<200> but was:<404>"),
            "expected:<200> but was:<404>",
        );
        // Simple class name (no dots) — passthrough.
        assert_eq!(
            super::shorten_exception_header("AssertionError: boom"),
            "AssertionError: boom",
        );
        // FQN token with whitespace in it — not a class, passthrough.
        assert_eq!(
            super::shorten_exception_header("not fqn: value"),
            "not fqn: value",
        );
    }

    /// Without reports the stdout parser capped a failure at 3 detail lines,
    /// so the same two messages lost the same answers as on the XML path:
    /// one ArchUnit violation of ten, and AssertJ's `["error",`. Real raw
    /// log of the ArchUnit 1.4.1 / AssertJ 3.27 reproduction.
    #[test]
    fn text_filter_keeps_multiline_messages_up_to_the_first_frame() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_archunit_assertj_raw.txt");
        let output = parse_test_run(input, &pkgs("com.example")).into_text();
        let listed = output
            .lines()
            .filter(|l| l.contains("Method <com.example.api."))
            .count();
        assert_eq!(listed, 10, "every violation must be listed:\n{output}");
        for needle in [
            "elements not found:",
            "[\"manager-changed\"]",
            "and elements not expected:",
        ] {
            assert_eq!(
                output.matches(needle).count(),
                1,
                "{needle} must render once:\n{output}"
            );
        }
        assert!(
            output.contains(
                "ApiArchTest.api_controllers_must_declare_pre_authorize(ApiArchTest.java:16)"
            ),
            "the app frame still follows the message:\n{output}"
        );
        assert!(
            output.lines().all(|l| l.is_empty() || l.starts_with('[')),
            "every line keeps a Maven level tag:\n{output}"
        );
    }

    #[test]
    fn text_filter_shortens_exception_fqn_in_first_detail() {
        // Regression: before unification, stdout parser emitted the full FQN
        // (`org.junit.ComparisonFailure:`). XML path only shows the short
        // class name — text fallback must match so both sources render
        // identically.
        let input = include_str!("../../../../tests/fixtures/mvn_test_reactor_fail.txt");
        let output = filter_mvn_test(input);
        assert!(
            !output.contains("org.junit.ComparisonFailure:"),
            "text filter leaked FQN — must render short `ComparisonFailure:`:\n{output}"
        );
    }

    #[test]
    fn text_filter_drops_non_app_frames_when_app_packages_known() {
        // With `app_packages=["com.edeal.frontline"]`, `org.junit.Assert.*`
        // frames are not app code and must be dropped — same rule the XML
        // `stack_trace::process` path applies. Without this, the stdout
        // fallback kept `at org.junit.Assert.assertEquals(Assert.java:117)`
        // noise while XML output was clean.
        let input = include_str!("../../../../tests/fixtures/mvn_test_reactor_fail.txt");
        let output = parse_test_run(input, &pkgs("com.edeal.frontline")).into_text();
        assert!(
            !output.contains("org.junit.Assert.assertEquals"),
            "kept `org.junit.Assert` framework frame with app_packages known:\n{output}"
        );
    }

    #[test]
    fn text_filter_preserves_existing_behavior_without_app_packages() {
        // Empty app_packages falls back to the legacy whitelist — fixtures
        // that today rely on certain frames surviving must keep working.
        let input = include_str!("../../../../tests/fixtures/mvn_test_reactor_fail.txt");
        let with_empty = filter_mvn_test(input); // app_packages = &[]
        let with_pkgs = parse_test_run(input, &pkgs("com.edeal.frontline")).into_text();
        // Empty-packages mode keeps frames the legacy whitelist doesn't cover.
        assert!(
            with_empty.contains("org.junit.Assert.assertEquals"),
            "empty app_packages must NOT regress the legacy behavior:\n{with_empty}"
        );
        // App-packages mode drops them (covered above); sanity-check divergence.
        assert_ne!(with_empty, with_pkgs);
    }

    /// A project holding PassingTest's and FailingTest's fresh reports, as a
    /// concurrent `-pl other-module` build would leave them next to ours.
    fn project_with_passing_and_failing_reports() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let reports_dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&reports_dir).unwrap();
        for name in [
            "TEST-com.example.PassingTest.xml",
            "TEST-com.example.FailingTest.xml",
        ] {
            std::fs::copy(
                format!("tests/fixtures/java/surefire-reports/{name}"),
                reports_dir.join(name),
            )
            .unwrap();
        }
        tmp
    }

    #[test]
    fn enrich_ignores_reports_of_classes_this_run_did_not_announce() {
        let tmp = project_with_passing_and_failing_reports();
        let raw = surefire_stdout("surefire", &["com.example.PassingTest"], &[], [1, 1, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(
            !out.text.contains("FailingTest"),
            "a concurrent build's failures leaked in:\n{}",
            out.text
        );
    }

    #[test]
    fn enrich_falls_back_to_time_window_when_running_names_match_no_report() {
        // `usePhrasedClassNameInRunning`: the `Running` line carries a
        // display name, not a class name, so no report file matches it.
        let tmp = project_with_passing_and_failing_reports();
        let raw = surefire_stdout("surefire", &["Checkout"], &[], [1, 1, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(
            out.text.contains("shouldHandleNull"),
            "reports lost to class scoping:\n{}",
            out.text
        );
    }

    #[test]
    fn enrich_keeps_class_scoping_when_announced_classes_wrote_no_report() {
        // `Running` carries real class names, but this run wrote no report
        // for them (the forked JVM died first). The zero-match fallback is
        // for phrased names only; here it would hand a concurrent build's
        // failures to this run.
        let tmp = project_with_passing_and_failing_reports();
        let raw = surefire_stdout("surefire", &["com.example.CrashedTest"], &[], [1, 1, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(
            !out.text.contains("FailingTest"),
            "a concurrent build's failures leaked in:\n{}",
            out.text
        );
    }

    /// A JUnit 5 `@Suite` announces its member classes, yet Surefire writes a
    /// single report named after the suite (JUnit 4 `@RunWith(Suite.class)`
    /// does the same). Class scoping must still admit it — real run,
    /// 2026-09-22, Surefire 3.5.6; the report's `<properties>` env dump is
    /// stripped.
    #[test]
    fn enrich_admits_the_single_report_of_a_junit_suite() {
        let tmp = tempfile::tempdir().unwrap();
        let reports_dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&reports_dir).unwrap();
        std::fs::copy(
            "tests/fixtures/java/surefire-reports/TEST-com.example.AllTests.xml",
            reports_dir.join("TEST-com.example.AllTests.xml"),
        )
        .unwrap();
        let started = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let raw = surefire_stdout(
            "surefire",
            &["com.example.AllTests", "com.example.ATest"],
            &[("com.example.BTest.fails", "expected: <1> but was: <2>")],
            [2, 1, 0, 0],
        );
        let scope = ReportScope::for_run(started, &raw);
        // Admitted by the class scope itself, not rescued by the
        // matched-nothing fallback in `read_reports`.
        let direct = surefire_reports::parse_dir(&reports_dir, Some(&scope), &[]).unwrap();
        assert_eq!((direct.files_read, direct.files_skipped_stale), (1, 0));
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(
            out.text.contains("com.example.BTest.fails <<< FAILURE!"),
            "\n{}",
            out.text
        );
        assert!(
            out.text.contains("expected: <1> but was: <2>"),
            "\n{}",
            out.text
        );
    }

    #[test]
    fn enrich_drops_text_failures_block_when_xml_has_failures() {
        // Regression: before deduplication the user saw two "Failures"
        // blocks — one from stdout parsing, one from surefire XML —
        // listing the same test. XML is authoritative, so the text block
        // must be stripped whenever XML failures exist.
        let tmp = tempfile::tempdir().unwrap();
        let reports_dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&reports_dir).unwrap();
        std::fs::copy(
            "tests/fixtures/java/surefire-reports/TEST-com.example.FailingTest.xml",
            reports_dir.join("TEST-com.example.FailingTest.xml"),
        )
        .unwrap();

        let raw = surefire_stdout(
            "surefire",
            &[],
            &[(
                "com.example.FailingTest.shouldReturnUser",
                "expected:<200> but was:<404>",
            )],
            [2, 2, 0, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));

        // XML block present — shouldHandleNull only exists in the XML fixture,
        // not in the hand-written text block above, so its presence proves
        // the XML-sourced section rendered.
        assert!(
            out.text.contains("shouldHandleNull"),
            "missing XML failures section:\n{}",
            out.text
        );
        // Text block gone — only the XML variant remains (exactly one header).
        assert_eq!(
            out.text.matches("[ERROR] Failures:").count(),
            1,
            "text-filter 'Failures:' block leaked through — duplicate:\n{}",
            out.text
        );
        // Summary + BUILD FAILURE preserved.
        assert!(out.text.starts_with(
            "[ERROR] Tests run: 2, Failures: 2, Errors: 0, Skipped: 0\n[INFO] BUILD FAILURE"
        ));
    }

    #[test]
    fn enrich_keeps_text_failures_block_when_xml_unavailable() {
        // Fallback guarantee: if XML reports are missing, the text-filter
        // block is the only source of failure info — must survive.
        let tmp = tempfile::tempdir().unwrap();
        let raw = surefire_stdout(
            "surefire",
            &[],
            &[("com.example.LostTest.boom", "boom")],
            [1, 1, 0, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));

        assert!(
            out.text
                .contains("[ERROR] Failures:\n[ERROR]   com.example.LostTest.boom <<< FAILURE!"),
            "fallback dropped text failures when XML was absent:\n{}",
            out.text
        );
        assert!(
            out.text.contains("no XML reports"),
            "expected no-reports hint in fallback:\n{}",
            out.text
        );
    }

    #[test]
    fn enrich_with_surefire_fixture_appends_failures_section() {
        let tmp = tempfile::tempdir().unwrap();
        let reports_dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&reports_dir).unwrap();
        std::fs::copy(
            "tests/fixtures/java/surefire-reports/TEST-com.example.FailingTest.xml",
            reports_dir.join("TEST-com.example.FailingTest.xml"),
        )
        .unwrap();

        let raw = surefire_stdout(
            "surefire",
            &[],
            &[
                (
                    "com.example.FailingTest.shouldReturnUser",
                    "expected:<200> but was:<404>",
                ),
                (
                    "com.example.FailingTest.shouldHandleNull",
                    "Unexpected exception: NullPointerException",
                ),
            ],
            [4, 2, 0, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));

        assert!(out.text.contains("[ERROR] Failures:"));
        assert!(
            out.text
                .contains("com.example.FailingTest.shouldReturnUser")
        );
        assert!(out.text.contains("reports:"));
    }

    #[test]
    fn enrich_with_both_report_dirs_appends_both_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let sf = tmp.path().join("target/surefire-reports");
        let fs = tmp.path().join("target/failsafe-reports");
        std::fs::create_dir_all(&sf).unwrap();
        std::fs::create_dir_all(&fs).unwrap();
        std::fs::copy(
            "tests/fixtures/java/surefire-reports/TEST-com.example.FailingTest.xml",
            sf.join("TEST-com.example.FailingTest.xml"),
        )
        .unwrap();
        std::fs::copy(
            "tests/fixtures/java/failsafe-reports/TEST-com.example.DbIntegrationIT.xml",
            fs.join("TEST-com.example.DbIntegrationIT.xml"),
        )
        .unwrap();

        let raw = build_log(
            &[
                test_section(
                    "surefire",
                    &[],
                    &[(
                        "com.example.FailingTest.shouldReturnUser",
                        "expected:<200> but was:<404>",
                    )],
                    [6, 2, 0, 0],
                ),
                test_section(
                    "failsafe",
                    &[],
                    &[(
                        "com.example.DbIntegrationIT.shouldConnect",
                        "Failed to connect",
                    )],
                    [4, 1, 0, 0],
                ),
            ],
            false,
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(out.text.contains("[ERROR] Failures:"));
        assert!(out.text.contains("[ERROR] Integration failures:"));
        assert!(
            out.text
                .contains("Caused by: org.hibernate.HibernateException")
        );

        // The digest must combine both report dirs, not just one.
        let digest = out
            .digest
            .as_ref()
            .expect("digest for combined report dirs");
        assert!(
            digest.contains("FailingTest"),
            "missing surefire class: {digest}"
        );
        assert!(
            digest.contains("DbIntegrationIT"),
            "missing failsafe class: {digest}"
        );
    }

    #[test]
    fn enrich_reactor_finds_per_module_reports() {
        // Regression: in reactor builds (and `mvn -pl <module>` from the
        // root), Surefire writes reports under each module's `target/`,
        // not under the cwd. The enricher must walk depth-1 module dirs
        // so failure details still surface — otherwise the user gets
        // "no XML reports found" despite fresh reports existing.
        let tmp = tempfile::tempdir().unwrap();

        // Module A has the failing test (under <cwd>/module-a/target/...)
        let mod_a_sf = tmp.path().join("module-a/target/surefire-reports");
        std::fs::create_dir_all(&mod_a_sf).unwrap();
        std::fs::copy(
            "tests/fixtures/java/surefire-reports/TEST-com.example.FailingTest.xml",
            mod_a_sf.join("TEST-com.example.FailingTest.xml"),
        )
        .unwrap();

        // Module B has a passing suite (under <cwd>/module-b/target/...)
        let mod_b_sf = tmp.path().join("module-b/target/surefire-reports");
        std::fs::create_dir_all(&mod_b_sf).unwrap();
        std::fs::copy(
            "tests/fixtures/java/surefire-reports/TEST-com.example.PassingTest.xml",
            mod_b_sf.join("TEST-com.example.PassingTest.xml"),
        )
        .unwrap();

        // Module C has integration failure under failsafe-reports
        let mod_c_fs = tmp.path().join("module-c/target/failsafe-reports");
        std::fs::create_dir_all(&mod_c_fs).unwrap();
        std::fs::copy(
            "tests/fixtures/java/failsafe-reports/TEST-com.example.DbIntegrationIT.xml",
            mod_c_fs.join("TEST-com.example.DbIntegrationIT.xml"),
        )
        .unwrap();

        // No reports at <cwd>/target/ — the cwd-only check would miss everything.
        assert!(!tmp.path().join("target").exists());

        let raw = build_log(
            &[
                test_section(
                    "surefire",
                    &["com.example.PassingTest"],
                    &[(
                        "com.example.FailingTest.shouldReturnUser",
                        "expected:<200> but was:<404>",
                    )],
                    [10, 2, 0, 0],
                ),
                test_section(
                    "failsafe",
                    &[],
                    &[(
                        "com.example.DbIntegrationIT.shouldConnect",
                        "Failed to connect",
                    )],
                    [4, 1, 0, 0],
                ),
            ],
            false,
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));

        // Failure details from module-a's surefire reports must surface.
        assert!(
            out.text.contains("[ERROR] Failures:"),
            "missed module-a surefire reports:\n{}",
            out.text
        );
        assert!(
            out.text
                .contains("com.example.FailingTest.shouldReturnUser"),
            "missed FailingTest details:\n{}",
            out.text
        );

        // Integration failure from module-c must also surface.
        assert!(
            out.text.contains("[ERROR] Integration failures:"),
            "missed module-c failsafe reports:\n{}",
            out.text
        );

        // Negative: must NOT regress to the no-reports hint.
        assert!(
            !out.text.contains("no XML reports"),
            "discovered per-module reports yet still emitted no-reports hint:\n{}",
            out.text
        );
    }

    #[test]
    fn collect_reports_attaches_module_from_dir_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let xml = include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        );
        let root_dir = tmp.path().join("target/surefire-reports");
        let mod_dir = tmp.path().join("services/target/surefire-reports");
        std::fs::create_dir_all(&root_dir).unwrap();
        std::fs::create_dir_all(&mod_dir).unwrap();
        std::fs::write(root_dir.join("TEST-com.example.A.xml"), xml).unwrap();
        std::fs::write(mod_dir.join("TEST-com.example.B.xml"), xml).unwrap();

        let since = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let r = super::collect_reports(&[root_dir, mod_dir], &since.into(), &[], tmp.path())
            .expect("reports must parse");
        let modules: Vec<Option<String>> = r.suites.iter().map(|s| s.module.clone()).collect();
        assert_eq!(modules, vec![None, Some("services".to_string())]);
    }

    #[test]
    fn enrich_reactor_real_world_multi_module() {
        // Real reactor build (anonymized from a public 4-module example):
        // module1's `SpeakerTest.speak` fails, module2 is SKIPPED.
        // Surefire writes per-module reports under
        // `<module>/target/surefire-reports/`. End-to-end check: filter
        // the raw log, then enrich against a tmpdir mimicking the real
        // on-disk layout.
        let raw = include_str!("../../../../tests/fixtures/mvn_test_reactor_module_failure.txt");
        let text = filter_mvn_test(raw);

        // Sanity: filter must already report failure (Reactor Summary's
        // module-level FAILURE drives the parser even before XML enrichment).
        assert!(
            text.contains("BUILD FAILURE") || text.contains("failed"),
            "filter dropped failure signal:\n{text}"
        );

        let tmp = tempfile::tempdir().unwrap();
        // Mirror the real layout: <cwd>/<module>/target/surefire-reports/
        let m1 = tmp.path().join("module1/target/surefire-reports");
        let m2 = tmp.path().join("module2/target/surefire-reports");
        std::fs::create_dir_all(&m1).unwrap();
        std::fs::create_dir_all(&m2).unwrap();
        std::fs::copy(
            "tests/fixtures/java/surefire-reports-modules/module1/TEST-com.example.app.SpeakerTest.xml",
            m1.join("TEST-com.example.app.SpeakerTest.xml"),
        )
        .unwrap();
        std::fs::copy(
            "tests/fixtures/java/surefire-reports-modules/module2/TEST-com.example.app.AppTest.xml",
            m2.join("TEST-com.example.app.AppTest.xml"),
        )
        .unwrap();

        // Reports were just written — the run's start must be older than the copy.
        let ctx = RunContext {
            app_packages: pkgs("com.example.app"),
            ..run_in(tmp.path())
        };
        let out = render_test_run(raw, &ctx);

        // Failure details must surface from module1's report (not from cwd/target).
        assert!(
            out.text.contains("com.example.app.SpeakerTest.speak"),
            "missed real-world per-module failure surfacing:\n{}",
            out.text
        );
        assert!(
            out.text.contains("expected") || out.text.contains("ComparisonFailure"),
            "missed real failure message:\n{}",
            out.text
        );
        // No fallback hint — reports were found.
        assert!(
            !out.text.contains("no XML reports"),
            "discovered per-module reports yet still emitted no-reports hint:\n{}",
            out.text
        );
    }

    #[test]
    fn enrich_reactor_skips_dot_dirs_and_node_modules() {
        // Walker must skip noisy, expensive dirs commonly found alongside
        // pom.xml (`.git`, `node_modules`, `.idea`, etc.) so the depth-1
        // walk stays cheap.
        let tmp = tempfile::tempdir().unwrap();
        for skipped in [".git", ".idea", "node_modules", "target", "src"] {
            std::fs::create_dir_all(tmp.path().join(skipped).join("target/surefire-reports"))
                .unwrap();
            // Drop a malformed XML to prove the walker did NOT recurse here.
            std::fs::write(
                tmp.path()
                    .join(skipped)
                    .join("target/surefire-reports/TEST-Bogus.xml"),
                "<broken/>",
            )
            .unwrap();
        }
        let raw = surefire_stdout(
            "surefire",
            &["com.example.AppTest"],
            &[(
                "com.example.CheckoutTest.total",
                "expected: <5> but was: <4>",
            )],
            [5, 1, 0, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));
        // Should fall through to the no-reports hint — none of the skipped
        // dirs counted as a module.
        assert!(
            out.text.contains("no XML reports"),
            "walker recursed into a skipped dir:\n{}",
            out.text
        );
    }

    #[test]
    fn enrich_failures_without_xml_appends_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = surefire_stdout(
            "surefire",
            &[],
            &[
                (
                    "com.example.CheckoutTest.total",
                    "expected: <5> but was: <4>",
                ),
                ("com.example.CheckoutTest.tax", "expected: <1> but was: <0>"),
            ],
            [5, 2, 0, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert!(out.text.contains("no XML reports"));
        assert!(out.text.contains("under target/surefire-reports/"));
    }

    #[test]
    fn render_failure_block_collapses_context_cascades() {
        // One broken Spring context fails the first test and then turns every
        // later test in the same class into an "ApplicationContext failure
        // threshold (1) exceeded" repeat. Only the first carries a diagnostic;
        // the rest must keep their name line and lose the repeated body.
        let failure = |method: &str, message: &str| TestFailure {
            test_class: "com.example.app.GitServiceSpec".into(),
            test_method: method.into(),
            kind: FailureKind::Error,
            message: Some(message.into()),
            failure_type: Some("java.lang.IllegalStateException".into()),
            stack_trace: Some(compacted(
                "java.lang.IllegalStateException: Failed to load ApplicationContext\n\t... 53 framework frames omitted\nCaused by: java.lang.IllegalArgumentException: could not resolve package",
            )),
            test_output: Some("CONDITIONS EVALUATION REPORT".into()),
        };
        let failures = vec![
            failure(
                "should return url",
                "Failed to load ApplicationContext for [WebMergedContextConfiguration@3a3f3380 testClass = ...]",
            ),
            failure(
                "should return url for tasks",
                "ApplicationContext failure threshold (1) exceeded: skipping repeated attempt to load context for [WebMergedContextConfiguration@3a3f3380 ...]",
            ),
            failure(
                "should fail when git returns 500",
                "ApplicationContext failure threshold (1) exceeded: skipping repeated attempt to load context for [WebMergedContextConfiguration@3a3f3380 ...]",
            ),
        ];

        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);

        assert_eq!(
            out.matches("could not resolve package").count(),
            1,
            "the root cause must be rendered once, not per cascaded test:\n{out}"
        );
        assert_eq!(
            out.matches("<<< FAILURE!").count(),
            3,
            "every failing test name must still be greppable:\n{out}"
        );
        assert!(
            out.contains("ApplicationContext failure threshold (1) exceeded"),
            "Spring's own cascade wording stays as the label:\n{out}"
        );
        assert_eq!(
            out.matches("CONDITIONS EVALUATION REPORT").count(),
            1,
            "captured output must not repeat per cascade:\n{out}"
        );
    }

    #[test]
    fn render_failure_block_collapses_the_repeated_cascade_label() {
        // Real case 2026-08-03 (auth, ScimUserControllerIntegrationTest): 110
        // errors from one context failure. The bodies were already dropped,
        // but Spring's cascade wording is a ~230-char label carrying only the
        // context's identity hash — and it was paid once per cascaded test,
        // 1.7k chars over the review window. It says nothing the first one
        // did not; the elision reference carries it.
        let label = "ApplicationContext failure threshold (1) exceeded: skipping repeated \
                     attempt to load context for [WebMergedContextConfiguration@18d532a4 \
                     testClass = com.example.auth.scim.ScimUserControllerIntegrationTest, \
                     locations = [], classes = [com.example.auth.AuthApplication]]";
        let failure = |method: &str, message: &str| TestFailure {
            test_class: "com.example.auth.scim.ScimUserControllerIntegrationTest".into(),
            test_method: method.into(),
            kind: FailureKind::Error,
            message: Some(message.into()),
            failure_type: Some("java.lang.IllegalStateException".into()),
            stack_trace: None,
            test_output: None,
        };
        let failures = vec![
            failure(
                "should_return_empty_when_user_not_found",
                "Failed to load ApplicationContext for [WebMergedContextConfiguration@18d532a4 testClass = com.example.auth.scim.ScimUserControllerIntegrationTest]",
            ),
            failure("should_return_service_provider_config", label),
            failure("should_not_find_user_from_different_company", label),
            failure("should_update_employeeNumber_via_put", label),
        ];

        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);

        assert_eq!(
            out.matches("skipping repeated attempt").count(),
            1,
            "the cascade label must be paid once, not per cascaded test:\n{out}"
        );
        assert_eq!(
            out.matches("<<< FAILURE!").count(),
            4,
            "every failing test name must still be greppable:\n{out}"
        );
        // Three cascades: the first states Spring's wording, the other two
        // point at it.
        assert_eq!(
            out.matches("... same failure as").count(),
            2,
            "each collapsed cascade needs its reference to the first:\n{out}"
        );
        assert!(
            out.contains("should_return_service_provider_config"),
            "collapsed cascade lost its name line:\n{out}"
        );
    }

    #[test]
    fn render_failure_block_dedups_identical_cause_bodies() {
        // Real case 2026-07-30 (git/git Java 25 migration): 7 failures, one
        // cause (`NoClassDefFoundError: PropertyNamingStrategy$…`) repeated
        // 7x — bodies differed only in test-specific `at` frames and in the
        // `... (N lines truncated)` counters, and were 74% of a 14.3k-char
        // render. Identical diagnostic bodies must be rendered once; repeats
        // keep their name line + label and an elision reference.
        let failure = |method: &str, frame: &str, truncated: u32| TestFailure {
            test_class: "com.example.git.ContractVerifierTest".into(),
            test_method: method.into(),
            kind: FailureKind::Failure,
            message: Some(
                "Status expected:<201 CREATED> but was:<500 INTERNAL_SERVER_ERROR>".into(),
            ),
            failure_type: Some("java.lang.AssertionError".into()),
            stack_trace: Some(compacted(&format!(
                "java.lang.AssertionError: Status expected:<201 CREATED> but was:<500 INTERNAL_SERVER_ERROR>\n\tat com.example.git.ContractVerifierTest.{frame}(ContractVerifierTest.java:42)\n\t... 6 framework frames omitted\nCaused by: java.lang.ClassNotFoundException: com.fasterxml.jackson.databind.PropertyNamingStrategy$PropertyNamingStrategyBase"
            ))),
            test_output: Some(format!(
                "... ({truncated} lines truncated)\n{{\n  \"error\" : \"Handler dispatch failed: java.lang.NoClassDefFoundError: com/fasterxml/jackson/databind/PropertyNamingStrategy$PropertyNamingStrategyBase\"\n}}"
            )),
        };
        let failures = vec![
            failure("validate_getTaskRepo", "validate_getTaskRepo", 372),
            failure(
                "validate_createTasksGitRepo",
                "validate_createTasksGitRepo",
                194,
            ),
            failure(
                "validate_getCandidateRepo",
                "validate_getCandidateRepo",
                194,
            ),
        ];

        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);

        assert_eq!(
            out.matches("Caused by: java.lang.ClassNotFoundException")
                .count(),
            1,
            "identical cause chain must render once, not per test:\n{out}"
        );
        assert_eq!(
            out.matches("Handler dispatch failed").count(),
            1,
            "identical captured output must render once:\n{out}"
        );
        assert_eq!(
            out.matches("<<< FAILURE!").count(),
            3,
            "every failing test name must still be greppable:\n{out}"
        );
        assert_eq!(
            out.matches("... same failure as").count(),
            2,
            "repeats must carry an elision reference:\n{out}"
        );
        assert!(
            out.contains(
                "... same failure as com.example.git.ContractVerifierTest.validate_getTaskRepo"
            ),
            "the reference must name the first occurrence:\n{out}"
        );
    }

    /// When a Spring context fails, the same `Caused by:` chain reaches the
    /// render twice: once from the report's `<failure>` element (rendered as
    /// the trace, elided) and again inside `<system-out>`, because the test
    /// framework also logs it. Verbatim lines from a real 2026-08-07
    /// najemnik run — 430 of that render's 2864 chars were this repeat.
    #[test]
    fn captured_output_drops_cause_lines_the_trace_already_printed() {
        let chain = "Caused by: java.lang.IllegalStateException: Cannot bind to SpringApplication\n\
             Caused by: org.springframework.core.convert.ConversionFailedException: Failed to convert from type [java.lang.String] to type [org.springframework.boot.Banner$Mode] for value [INVALID]";
        let f = TestFailure {
            test_class: "com.example.app.ApplicationTests".into(),
            test_method: "contextLoads".into(),
            kind: FailureKind::Error,
            message: None,
            failure_type: Some("java.lang.IllegalStateException".into()),
            stack_trace: Some(compacted(&format!(
                "java.lang.IllegalStateException: Failed to load ApplicationContext\n{chain}"
            ))),
            test_output: Some(format!(
                "Update your application's configuration. The following values are valid:\n\n    CONSOLE\n    LOG\n    OFF\n\n{chain}"
            )),
        };
        let mut out = String::new();
        super::render_failure_body(&mut out, &f);
        assert_eq!(
            out.matches("Cannot bind to SpringApplication").count(),
            1,
            "cause line rendered twice:\n{out}"
        );
        assert_eq!(
            out.matches("No enum constant").count()
                + out.matches("ConversionFailedException").count(),
            1,
            "cause chain rendered twice:\n{out}"
        );
        // The part of the captured block that is NOT in the trace is the
        // whole reason the block is shown — Spring's own remediation text.
        assert!(
            out.contains("CONSOLE") && out.contains("The following values are valid"),
            "remediation text lost:\n{out}"
        );
    }

    /// Real 2026-09-16 workspace-manager run: four tests failed with the same
    /// NPE from the same helper, and the dedup missed every one — their
    /// captured blocks differed only in a mock server's port number and the
    /// log stamp. The four full bodies were ~6k of a 10k-char render. Fixture
    /// is a real surefire report produced by the shape (four tests, one
    /// helper, java.util.logging records carrying the port).
    #[test]
    fn render_failure_block_dedups_bodies_that_differ_only_in_volatile_log_values() {
        let xml = include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.app.MockServerFlowTest.xml"
        );
        let result = surefire_reports::parse_content(xml, &pkgs("com.example"))
            .expect("real surefire report parses");
        assert_eq!(result.failures.len(), 4, "fixture must carry 4 failures");

        let mut out = String::new();
        super::render_failure_block(&mut out, &result.failures);

        assert_eq!(
            out.matches("<<< FAILURE!").count(),
            4,
            "every failing test name must still be greppable:\n{out}"
        );
        assert_eq!(
            out.matches("MockServerFlowTest.domainFor").count(),
            1,
            "the identical NPE body must render once:\n{out}"
        );
        assert_eq!(
            out.matches("... same failure as").count(),
            3,
            "each repeat needs its elision reference:\n{out}"
        );
    }

    /// Real 2026-09-19 selfie run: a broken bean failed the context of every
    /// Spring test class, and the dedup rendered each chain in full — they
    /// differed only in the test's own class name and the identity hash of
    /// `WebMergedContextConfiguration@…` in the header (~1.3k per class of a
    /// 10k render; the agent then re-ran three times through `grep -v` to cut
    /// its own output down). Fixtures are real reports from three
    /// `@SpringBootTest` classes with distinct contexts and one broken bean.
    #[test]
    fn render_failure_block_dedups_one_broken_context_across_test_classes() {
        let mut failures = Vec::new();
        for xml in [
            include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.app.CandidateServiceTest.xml"
            ),
            include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.app.ExamServiceTest.xml"
            ),
            include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.app.RegisterExamTest.xml"
            ),
        ] {
            let result = surefire_reports::parse_content(xml, &pkgs("com.example"))
                .expect("real surefire report parses");
            failures.extend(result.failures);
        }
        assert_eq!(failures.len(), 3, "fixtures must carry 3 failures");

        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);

        assert_eq!(
            out.matches("<<< FAILURE!").count(),
            3,
            "every failing test name must still be greppable:\n{out}"
        );
        assert_eq!(
            out.matches("is not an instance of com.example.app.AsyncConfiguration")
                .count(),
            // The first body only: its root-cause line, and the tail of its
            // captured block (cut mid-line, so not recognised as a repeat).
            2,
            "the identical context-failure chain must render once:\n{out}"
        );
        assert_eq!(
            out.matches("... same failure as").count(),
            2,
            "each repeat needs its elision reference:\n{out}"
        );
    }

    /// Real 2026-10-10 mattimplement run (`GoldenPromptsTest`, reproduced on
    /// the same suite): a 75-line golden-file assertion whose two sides differ
    /// in one line. The label renders it as that one line per side, then the
    /// trace header printed ~20 lines of the same message again — ~1.4k chars
    /// per failure, most of a 10k render of six failures. The header ended at
    /// a prose line opening with `at `, read as a frame, so the label's copy
    /// of the message never matched it.
    #[test]
    fn render_failure_block_prints_a_long_message_once() {
        let result = surefire_reports::parse_content(
            include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-io.github.example.epicloop.adapters.GoldenPromptsTest.xml"
            ),
            &pkgs("io.github.example.epicloop"),
        )
        .expect("real surefire report parses");
        let mut out = String::new();
        super::render_failure_block(&mut out, &result.failures);
        // Both failures differ from their golden file in the same line, so
        // the second renders as a reference to the first.
        assert_eq!(
            out.matches("[update the fixtures with").count(),
            1,
            "the message renders once:\n{out}"
        );
        assert!(out.contains("... same failure as"), "{out}");
        assert!(
            out.contains("plus exactly one named risk below"),
            "the differing line survives:\n{out}"
        );
        assert!(
            out.contains("GoldenPromptsTest.java:74)"),
            "the test's own frame survives:\n{out}"
        );
        assert!(out.len() < 3000, "got {} chars:\n{out}", out.len());
    }

    /// Real 2026-10-08/09 auth runs (three sessions, 13 tee-log reads), reproduced
    /// with an empty datasource password: the trace ends at Hibernate's
    /// `Unable to determine Dialect without JDBC metadata`, a symptom. The
    /// cause — `PSQLException: … SCRAM-based authentication, but no password
    /// was provided` — is the root of a chain Hibernate logged mid-way through
    /// `system-out`, and the tail window kept only the context-failure chain
    /// that the trace already prints.
    #[test]
    fn captured_output_keeps_a_root_cause_the_trace_does_not_reach() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target/failsafe-reports");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("TEST-com.example.auth.security.SecurityHeadersIntegrationTest.xml"),
            include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.security.SecurityHeadersIntegrationTest.xml"
            ),
        )
        .unwrap();
        let raw = surefire_stdout(
            "failsafe",
            &[],
            &[(
                "com.example.auth.security.SecurityHeadersIntegrationTest.should_set_security_headers",
                "Unable to determine Dialect without JDBC metadata",
            )],
            [1, 0, 1, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path())).text;
        assert_eq!(
            out.matches("PSQLException: The server requested SCRAM-based authentication")
                .count(),
            1,
            "the logged root cause renders once:\n{out}"
        );
        assert!(
            out.lines()
                .all(|l| l.is_empty() || l.starts_with('[') || l.starts_with('(')),
            "every body line keeps its tag:\n{out}"
        );
    }

    #[test]
    fn signature_line_normalizes_only_where_the_failure_happened() {
        let a = "Failed to load ApplicationContext for [Web@77d4ac52 testClass = com.x.LongerNamedTest, locations = [], classes = [com.x.A...";
        let b = "Failed to load ApplicationContext for [Web@5568c66f testClass = com.x.ShortTest, locations = [], classes = [com.x.App], ctx...";
        assert_eq!(
            super::signature_line(a, "com.x.LongerNamedTest"),
            super::signature_line(b, "com.x.ShortTest")
        );
        // A cut line that does not name the test keeps its last fragment: it
        // may be the only visible difference between two failures.
        let c = "expected: <[a, b, c, d...";
        let d = "expected: <[a, b, c, x...";
        assert_ne!(
            super::signature_line(c, "com.x.OneTest"),
            super::signature_line(d, "com.x.OtherTest")
        );
    }

    /// Same real report: a `Caused by:` chain the trace already rendered is
    /// repeated verbatim inside the captured block, and the exact-match dedup
    /// could never catch it — the trace's copy is truncated to 200 chars
    /// while the logged copy is whole. 2.3k of a 5.6k-char auth render
    /// (2026-09-17 `CustomFieldPersistenceTest`) was that repeat.
    #[test]
    fn captured_output_drops_cause_lines_the_trace_printed_truncated() {
        let xml = include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.app.ContextCascadeTest.xml"
        );
        let result = surefire_reports::parse_content(xml, &pkgs("com.example"))
            .expect("real surefire report parses");
        let f = result.failures.first().expect("one failure in the fixture");

        let mut out = String::new();
        super::render_failure_body(&mut out, f);

        for cause in [
            "'scimConfigRepository'",
            "'jpaSharedEM_primaryEntityManagerFactory':",
            "[com/example/app/JpaConfig.class]",
        ] {
            assert_eq!(
                out.matches(cause).count(),
                1,
                "cause {cause} rendered twice — trace copy is truncated, logged copy whole:\n{out}"
            );
        }
        // The root cause is the line the failure is read for: it must survive
        // whole, once, whichever copy carries it.
        assert!(
            out.contains("but expecting [text[] (Types#JSON)]"),
            "root cause lost:\n{out}"
        );
    }

    /// The root cause of a failure may be a comparison, whose two values start
    /// where they differ; the copy the framework logged has them whole.
    #[test]
    fn captured_output_drops_a_cause_line_the_trace_starts_later() {
        // Whole after the difference, and cut in its middle.
        for rest in ["", &" and more".repeat(100)] {
            let value = |end: &str| format!("{}{end}{rest}", "same ".repeat(60));
            let cause = format!(
                "Caused by: com.example.app.NotEqual: expected: {}",
                value("wanted")
            );
            let f = TestFailure {
                test_class: "com.example.app.FooTest".into(),
                test_method: "bar".into(),
                kind: FailureKind::Error,
                message: None,
                failure_type: Some("java.lang.IllegalStateException".into()),
                stack_trace: Some(compacted(&format!(
                    "java.lang.IllegalStateException: wrapper\n{cause}\n but was: {}",
                    value("actual")
                ))),
                test_output: Some(format!("the job failed\n{cause}")),
            };
            let mut out = String::new();
            super::render_failure_body(&mut out, &f);
            assert!(
                out.contains("expected: ... (260 identical characters elided) "),
                "{out}"
            );
            assert_eq!(out.matches("com.example.app.NotEqual").count(), 1, "{out}");
            assert!(out.contains("the job failed"), "{out}");
        }
    }

    /// What the two have in common, down to the label of the values, is not
    /// what makes them one.
    #[test]
    fn captured_output_keeps_a_cause_that_compares_other_values() {
        let same = "s".repeat(300);
        for (wanted, another) in [
            (format!("{same}wanted"), format!("{same}another")),
            // A value may have the marks of a cut in it.
            (
                format!("{same}Loading ... wanted"),
                format!("{same}Loading ... another"),
            ),
            (
                format!("{same}wanted..."),
                format!("{same}wanted... another"),
            ),
            // And differ in what the trace leaves out.
            (
                format!("id=1041{same}wanted"),
                format!("id=1042{same}wanted"),
            ),
        ] {
            keeps_the_cause(&wanted, &another);
        }
    }

    fn keeps_the_cause(wanted: &str, another: &str) {
        let cause = |want: &str, got: &str| {
            format!(
                "Caused by: com.example.app.NotEqual: [the status a candidate has after the import] expected: {want}\n but was: {got}"
            )
        };
        let trace = format!(
            "java.lang.IllegalStateException: the job failed\n\tat com.example.app.FooTest.bar(FooTest.java:12)\n{}\n\tat com.example.app.Job.run(Job.java:7)",
            cause(wanted, &wanted.replace("wanted", "actual"))
        );
        let other = cause(another, "one");
        let f = TestFailure {
            test_class: "com.example.app.FooTest".into(),
            test_method: "bar".into(),
            kind: FailureKind::Error,
            message: Some("the job failed".into()),
            failure_type: Some("java.lang.IllegalStateException".into()),
            stack_trace: Some(compacted(&trace)),
            test_output: other.lines().next().map(str::to_string),
        };
        let mut out = String::new();
        super::render_failure_body(&mut out, &f);
        assert!(out.contains("identical characters elided"), "{out}");
        assert!(out.contains(&format!("expected: {another}")), "{out}");
    }

    /// The trace has the type before the message, so its line may be cut
    /// where the label's is not.
    #[test]
    fn a_comparison_the_label_shows_whole_is_not_shown_again_below_it() {
        let shared = "s".repeat(170);
        let message = format!("expected: {shared}1\n but was: {shared}2");
        let xml = format!(
            "<testsuite name=\"com.example.app.FooTest\" tests=\"1\" failures=\"1\"><testcase name=\"bar\" classname=\"com.example.app.FooTest\">\
             <failure message=\"{}\" type=\"com.example.app.NotEqual\"><![CDATA[com.example.app.NotEqual: {message}\n\tat com.example.app.FooTest.bar(FooTest.java:12)\n]]></failure></testcase></testsuite>",
            message.replace('\n', "&#10;")
        );
        let result = surefire_reports::parse_content(&xml, &pkgs("com.example")).expect("a report");
        let mut out = String::new();
        super::render_failure_block(&mut out, &result.failures);
        assert_eq!(out.matches("expected: ").count(), 1, "{out}");
        assert_eq!(out.matches("but was: ").count(), 1, "{out}");
    }

    /// What a report ends with is what is read of it, and that is the message
    /// and the frames.
    #[test]
    fn captured_output_stands_above_what_the_test_failed_with() {
        let trace = "java.lang.AssertionError: Status expected:<201> but was:<400>\n\tat com.example.app.FooTest.bar(FooTest.java:12)";
        let f = TestFailure {
            test_class: "com.example.app.FooTest".into(),
            test_method: "bar".into(),
            kind: FailureKind::Failure,
            message: Some("Status expected:<201> but was:<400>".into()),
            failure_type: Some("java.lang.AssertionError".into()),
            stack_trace: Some(compacted(trace)),
            test_output: Some("Resolved Exception:\n  Type = MissingParameter".into()),
        };
        let mut out = String::new();
        super::render_failure_block(&mut out, &[f]);
        assert_eq!(
            out,
            "[ERROR]   com.example.app.FooTest.bar <<< FAILURE!\n\
             [ERROR]     captured output:\n\
             [ERROR]       Resolved Exception:\n\
             [ERROR]         Type = MissingParameter\n\
             [ERROR]     AssertionError: Status expected:<201> but was:<400>\n\
             [ERROR]       \tat com.example.app.FooTest.bar(FooTest.java:12)\n\n"
        );
    }

    /// The label and the trace's header are cut apart, and both start the
    /// values where they differ: the header still repeats the label.
    #[test]
    fn two_long_values_compared_are_shown_once_and_where_they_differ() {
        let fields = |other: &str| {
            let fields: Vec<String> = (0..30)
                .map(|i| format!("field{i}={}", if i == 20 { other } else { "same" }))
                .collect();
            format!("[{}]", fields.join(", "))
        };
        let message = format!(
            "[the answer] \nexpected: {}\n but was: {}",
            fields("wanted"),
            fields("actual")
        );
        let xml = format!(
            "<testsuite name=\"com.example.app.FooTest\" tests=\"1\" failures=\"1\"><testcase name=\"bar\" classname=\"com.example.app.FooTest\">\
             <failure message=\"{}\" type=\"org.opentest4j.AssertionFailedError\"><![CDATA[org.opentest4j.AssertionFailedError: {message}\n\tat com.example.app.FooTest.bar(FooTest.java:12)\n]]></failure></testcase></testsuite>",
            message.replace('\n', "&#10;")
        );
        let result = surefire_reports::parse_content(&xml, &pkgs("com.example")).expect("a report");
        let mut out = String::new();
        super::render_failure_block(&mut out, &result.failures);
        for value in ["field20=wanted", "field20=actual", "[the answer]"] {
            assert_eq!(out.matches(value).count(), 1, "{value} in:\n{out}");
        }
        assert!(
            out.contains("expected: ... (") && out.contains(" but was: ... ("),
            "{out}"
        );
    }

    /// A captured block that is *only* a repeat of the trace must not leave
    /// an empty `captured output:` header behind.
    #[test]
    fn captured_output_header_dropped_when_nothing_survives_dedup() {
        let f = TestFailure {
            test_class: "com.example.app.FooTest".into(),
            test_method: "bar".into(),
            kind: FailureKind::Error,
            message: None,
            failure_type: Some("java.lang.IllegalStateException".into()),
            stack_trace: Some(compacted(
                "java.lang.IllegalStateException: boom\nCaused by: java.net.ConnectException: refused",
            )),
            test_output: Some("Caused by: java.net.ConnectException: refused".into()),
        };
        let mut out = String::new();
        super::render_failure_body(&mut out, &f);
        assert!(
            !out.contains("captured output:"),
            "empty captured block header kept:\n{out}"
        );
    }

    #[test]
    fn render_failure_block_keeps_distinct_and_weak_signature_bodies() {
        let npe = |method: &str, frame_line: u32| TestFailure {
            test_class: "com.example.app.FooTest".into(),
            test_method: method.into(),
            kind: FailureKind::Error,
            message: None,
            failure_type: Some("java.lang.NullPointerException".into()),
            stack_trace: Some(compacted(&format!(
                "java.lang.NullPointerException\n\tat com.example.app.Foo.bar(Foo.java:{frame_line})"
            ))),
            test_output: None,
        };
        // Same bare exception type, different frames — too weak an identity
        // to collapse: the frame IS the diagnostic.
        let failures = vec![npe("first", 10), npe("second", 99)];
        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);
        assert!(
            out.contains("Foo.java:10") && out.contains("Foo.java:99"),
            "bare-type traces must both keep their frames:\n{out}"
        );
        assert!(
            !out.contains("... same failure as"),
            "weak signatures must not dedup:\n{out}"
        );

        // Different cause chains — never collapsed.
        let distinct = |method: &str, cause: &str| TestFailure {
            test_class: "com.example.app.BarTest".into(),
            test_method: method.into(),
            kind: FailureKind::Error,
            message: Some("boom".into()),
            failure_type: Some("java.lang.IllegalStateException".into()),
            stack_trace: Some(compacted(&format!(
                "java.lang.IllegalStateException: boom\nCaused by: {cause}"
            ))),
            test_output: None,
        };
        let failures = vec![
            distinct("first", "java.io.IOException: disk full"),
            distinct("second", "java.net.ConnectException: refused"),
        ];
        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);
        assert!(
            out.contains("disk full") && out.contains("refused"),
            "distinct causes must both render:\n{out}"
        );
    }

    #[test]
    fn render_failure_body_drops_the_header_duplicated_by_the_label() {
        // Surefire repeats the message in the trace header, so every failure
        // paid for it twice: the `AssertionError: Status expected…` label line
        // and then `java.lang.AssertionError: Status expected…` right below.
        let assertion = |message: &str, trace: &str| TestFailure {
            test_class: "com.example.app.MeterReadingControllerTest".into(),
            test_method: "shouldReturn400ForNegativeValueOnUpdate".into(),
            kind: FailureKind::Failure,
            message: Some(message.into()),
            failure_type: Some("java.lang.AssertionError".into()),
            stack_trace: Some(compacted(trace)),
            test_output: None,
        };

        let dup = assertion(
            "Status expected:<400> but was:<200>",
            "java.lang.AssertionError: Status expected:<400> but was:<200>\n\t... 4 framework frames omitted\n\tat com.example.app.MeterReadingControllerTest.shouldReturn400ForNegativeValueOnUpdate(MeterReadingControllerTest.java:105)",
        );
        let mut out = String::new();
        super::render_failure_block(&mut out, std::slice::from_ref(&dup));
        assert_eq!(
            out.matches("Status expected:<400> but was:<200>").count(),
            1,
            "the message must be rendered once:\n{out}"
        );
        assert!(
            out.contains("MeterReadingControllerTest.java:105"),
            "the frames must survive:\n{out}"
        );

        // Bare header whose message lives only in the label — same duplication.
        let bare = assertion(
            "Expecting code to raise a throwable.",
            "java.lang.AssertionError: \n\t... 2 framework frames omitted\n\tat com.example.app.FooTest.bar(FooTest.java:76)",
        );
        let mut out = String::new();
        super::render_failure_block(&mut out, std::slice::from_ref(&bare));
        assert!(
            !out.contains("java.lang.AssertionError"),
            "a bare header adds nothing the label did not say:\n{out}"
        );
        assert!(
            out.contains("Expecting code to raise a throwable.") && out.contains("FooTest.java:76"),
            "label and frames must survive:\n{out}"
        );

        // A header carrying MORE than the label (label truncated by surefire)
        // is not a duplicate and must stay.
        let richer = assertion(
            "Expecting actual throwable to be an instance of: ...",
            "java.lang.AssertionError: Expecting actual throwable to be an instance of: java.lang.IllegalArgumentException but was: java.time.format.DateTimeParseException\n\tat com.example.app.FooTest.bar(FooTest.java:49)",
        );
        let mut out = String::new();
        super::render_failure_block(&mut out, std::slice::from_ref(&richer));
        assert!(
            out.contains("DateTimeParseException"),
            "a header that says more than the label must stay:\n{out}"
        );
    }

    #[test]
    fn render_failure_body_drops_the_duplicated_header_above_a_cut_chain() {
        // Past the 50-line cap the trace keeps its top header, a marker for
        // the cut chain and the root cause. The marker sat in the header
        // block, so the header was judged together with it, never matched the
        // label, and the message rendered twice.
        let mut raw = String::from("java.lang.RuntimeException: outer");
        for i in 0..4 {
            raw.push_str(&format!("\n\tat com.example.A.m{i}(A.java:{i})"));
        }
        raw.push_str("\nCaused by: java.io.IOException: real cause");
        for i in 0..3 {
            raw.push_str(&format!("\n\tat com.example.Db.m{i}(Db.java:{i})"));
        }
        let trace = stack_trace::process(&raw, &pkgs("com.example"), 5);
        let f = TestFailure {
            test_class: "com.example.FooTest".into(),
            test_method: "bar".into(),
            kind: FailureKind::Error,
            message: Some("outer".into()),
            failure_type: Some("java.lang.RuntimeException".into()),
            stack_trace: trace,
            test_output: None,
        };
        let mut out = String::new();
        super::render_failure_block(&mut out, std::slice::from_ref(&f));
        assert_eq!(out.matches("outer").count(), 1, "{out}");
        assert!(out.contains("(intermediate frames truncated)"), "{out}");
        assert!(
            out.contains("Caused by: java.io.IOException: real cause"),
            "{out}"
        );
    }

    #[test]
    fn render_failure_body_drops_a_cut_header_the_label_already_carries() {
        // Spring's context failure message runs past 200 chars. The label cuts
        // the message there, the wrapper header cuts `type: message` there —
        // ~33 chars earlier — so the header's text never sat inside the label
        // and the message rendered twice on every context failure (2026-11-22
        // auth `AuthPropertiesTest`).
        let message = "Failed to load ApplicationContext for [WebMergedContextConfiguration@24e80cdd \
            testClass = com.example.app.AuthPropertiesTest, locations = [], classes = \
            [com.example.AuthApplication], contextInitializerClasses = [], activeProfiles = [\"test\"]]";
        let mut raw = format!("java.lang.IllegalStateException: {message}");
        for i in 0..60 {
            raw.push_str(&format!(
                "\n\tat org.springframework.test.F{i}.m(F.java:{i})"
            ));
        }
        raw.push_str(
            "\nCaused by: org.springframework.beans.factory.NoSuchBeanDefinitionException: \
             No qualifying bean of type 'com.example.app.GrantRepository' available",
        );
        raw.push_str("\n\tat com.example.app.Config.grants(Config.java:12)");
        let f = TestFailure {
            test_class: "com.example.app.AuthPropertiesTest".into(),
            test_method: "shouldReturnEmptyForUnconfiguredDomain".into(),
            kind: FailureKind::Error,
            message: Some(stack_trace::truncate_header(message)),
            failure_type: Some("java.lang.IllegalStateException".into()),
            stack_trace: stack_trace::process(&raw, &pkgs("com.example"), 50),
            test_output: None,
        };
        let mut out = String::new();
        super::render_failure_block(&mut out, std::slice::from_ref(&f));
        assert_eq!(
            out.matches("Failed to load ApplicationContext").count(),
            1,
            "the message must be rendered once:\n{out}"
        );
        assert!(
            out.contains("NoSuchBeanDefinitionException") && out.contains("Config.java:12"),
            "the cause must survive:\n{out}"
        );
    }

    #[test]
    fn render_failure_body_keeps_a_root_header_longer_than_the_cut_label() {
        // The other side of the cut: a lone exception is its own root cause,
        // whose header keeps up to 600 chars. Past the label's 200 it says
        // more than the label, and stays.
        let message = format!("Status expected:<400> but was:<200> {}", "x".repeat(250));
        let f = TestFailure {
            test_class: "com.example.FooTest".into(),
            test_method: "bar".into(),
            kind: FailureKind::Failure,
            message: Some(stack_trace::truncate_header(&message)),
            failure_type: Some("java.lang.AssertionError".into()),
            stack_trace: stack_trace::process(
                &format!(
                    "java.lang.AssertionError: {message}\n\tat com.example.FooTest.bar(FooTest.java:1)"
                ),
                &pkgs("com.example"),
                50,
            ),
            test_output: None,
        };
        let mut out = String::new();
        super::render_failure_block(&mut out, std::slice::from_ref(&f));
        assert!(
            out.contains(&format!("java.lang.AssertionError: {message}")),
            "a header that says more than the label must stay:\n{out}"
        );
    }

    #[test]
    fn render_failure_block_keeps_bodies_that_differ_in_a_prose_at_line() {
        // A message line that opens with `at ` is prose, not a frame
        // (a220cc86); the signature dropped it like a frame, so two failures
        // that differ only there read as one and the second body was elided.
        let failure = |method: &str, line: &str| TestFailure {
            test_class: "com.example.FooTest".into(),
            test_method: method.into(),
            kind: FailureKind::Failure,
            message: None,
            failure_type: Some("java.lang.AssertionError".into()),
            stack_trace: Some(compacted(&format!(
                "java.lang.AssertionError: rules broken\n{line}\n\tat com.example.FooTest.{method}(FooTest.java:1)"
            ))),
            test_output: None,
        };
        let failures = [
            failure("first", "  at the start of the invoice table"),
            failure("second", "  at the end of the invoice table"),
        ];
        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);
        assert!(!out.contains("same failure as"), "{out}");
        assert!(out.contains("at the end of the invoice table"), "{out}");
    }

    #[test]
    fn render_failure_block_dedups_bodies_whose_message_is_the_diagnostic() {
        // Real case 2026-08-01 (projects/najemnik): one unresolvable assertj
        // call broke the test class's constructor, so all 13 tests failed with
        // the identical javac text — 4.5k of a 6.1k-char render. Surefire puts
        // that text in the message attribute and leaves the trace header bare
        // (`java.lang.Error:`), so a signature built from the trace alone saw
        // a bare type, judged it too weak, and rendered every body in full.
        let failure = |method: &str| {
            TestFailure {
            test_class: "com.example.app.GoldenScenarioTest".into(),
            test_method: method.into(),
            kind: FailureKind::Error,
            message: Some(
                "Unresolved compilation problem: \n\tThe method isLessThanOrEqualTo(YearMonth) is undefined for the type AbstractYearMonthAssert<capture#30-of ?>"
                    .into(),
            ),
            failure_type: Some("java.lang.Error".into()),
            stack_trace: Some(compacted("java.lang.Error: \n\t... 3 framework frames omitted\n\tat com.example.app.GoldenScenarioTest.<init>(GoldenScenarioTest.java:199)")),
            test_output: None,
        }
        };
        let failures = vec![
            failure("seedShouldCreateMeterReadings"),
            failure("seedShouldBeIdempotent"),
            failure("seedShouldCreateLease"),
        ];

        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);

        assert_eq!(
            out.matches("isLessThanOrEqualTo").count(),
            1,
            "the identical javac text must render once, not per test:\n{out}"
        );
        assert_eq!(
            out.matches("<<< FAILURE!").count(),
            3,
            "every failing test name must still be greppable:\n{out}"
        );
        assert_eq!(
            out.matches("... same failure as").count(),
            2,
            "repeats must carry an elision reference:\n{out}"
        );
    }

    #[test]
    fn render_failure_block_lists_names_past_the_body_cap() {
        // Real case 2026-08-01 (projects/najemnik): 16 failures, 10 bodies
        // rendered and `... +6 more failures` for the rest — the agent spent
        // three follow-up greps against the tee log just to learn the six
        // names. A name line is ~90 chars; the recovery turns cost far more.
        let failure = |n: usize| TestFailure {
            test_class: "com.example.app.InvoiceServiceTest".into(),
            test_method: format!("shouldReject{n}"),
            kind: FailureKind::Failure,
            message: Some(format!("expected:<{n}> but was:<0>")),
            failure_type: Some("java.lang.AssertionError".into()),
            stack_trace: Some(compacted(&format!(
                "java.lang.AssertionError: expected:<{n}> but was:<0>\n\tat com.example.app.InvoiceServiceTest.shouldReject{n}(InvoiceServiceTest.java:{n})"
            ))),
            test_output: None,
        };
        let failures: Vec<TestFailure> = (1..=16).map(failure).collect();

        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);

        assert_eq!(
            out.matches("<<< FAILURE!").count(),
            16,
            "every failing test name must be listed, not just the first ten:\n{out}"
        );
        assert!(
            out.contains(
                "[ERROR]   com.example.app.InvoiceServiceTest.shouldReject16 <<< FAILURE!"
            ),
            "the overflow names keep Maven's own per-test coord shape:\n{out}"
        );
        assert_eq!(
            out.matches("InvoiceServiceTest.java:").count(),
            10,
            "only the first ten carry a diagnostic body:\n{out}"
        );
        assert!(
            !out.contains("more failures"),
            "with every name listed there is no remainder left to count:\n{out}"
        );
    }

    #[test]
    fn render_failure_block_caps_the_overflow_name_list() {
        let failure = |n: usize| TestFailure {
            test_class: "com.example.app.WideTest".into(),
            test_method: format!("case{n}"),
            kind: FailureKind::Failure,
            message: Some("boom".into()),
            failure_type: Some("java.lang.AssertionError".into()),
            stack_trace: Some(compacted("java.lang.AssertionError: boom")),
            test_output: None,
        };
        let failures: Vec<TestFailure> = (1..=200).map(failure).collect();
        let mut out = String::new();
        super::render_failure_block(&mut out, &failures);
        assert!(
            out.matches("<<< FAILURE!").count() <= MAX_FAILURE_NAMES + MAX_FAILURES_PER_SOURCE,
            "a 200-failure run must stay bounded:\n{out}"
        );
        assert!(
            out.contains(&format!(
                "... +{} more failures",
                200 - MAX_FAILURES_PER_SOURCE - MAX_FAILURE_NAMES
            )),
            "the remainder is still counted:\n{out}"
        );
    }

    #[test]
    fn snapshot_enriched_surefire_only() {
        let tmp = tempfile::tempdir().unwrap();
        let reports = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&reports).unwrap();
        for name in [
            "TEST-com.example.FailingTest.xml",
            "TEST-com.example.PassingTest.xml",
        ] {
            std::fs::copy(
                format!("tests/fixtures/java/surefire-reports/{name}"),
                reports.join(name),
            )
            .unwrap();
        }

        let raw = surefire_stdout(
            "surefire",
            &["com.example.PassingTest"],
            &[
                (
                    "com.example.FailingTest.shouldReturnUser",
                    "expected:<200> but was:<404>",
                ),
                (
                    "com.example.FailingTest.shouldHandleNull",
                    "Unexpected exception: NullPointerException",
                ),
            ],
            [7, 2, 0, 0],
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));
        insta::assert_snapshot!(out.text);
    }

    #[test]
    fn snapshot_enriched_surefire_and_failsafe() {
        let tmp = tempfile::tempdir().unwrap();
        let sf = tmp.path().join("target/surefire-reports");
        let fs = tmp.path().join("target/failsafe-reports");
        std::fs::create_dir_all(&sf).unwrap();
        std::fs::create_dir_all(&fs).unwrap();
        std::fs::copy(
            "tests/fixtures/java/surefire-reports/TEST-com.example.FailingTest.xml",
            sf.join("TEST-com.example.FailingTest.xml"),
        )
        .unwrap();
        std::fs::copy(
            "tests/fixtures/java/failsafe-reports/TEST-com.example.DbIntegrationIT.xml",
            fs.join("TEST-com.example.DbIntegrationIT.xml"),
        )
        .unwrap();
        std::fs::copy(
            "tests/fixtures/java/failsafe-reports/TEST-com.example.PortConflictIT.xml",
            fs.join("TEST-com.example.PortConflictIT.xml"),
        )
        .unwrap();

        let raw = build_log(
            &[
                test_section(
                    "surefire",
                    &[],
                    &[
                        (
                            "com.example.FailingTest.shouldReturnUser",
                            "expected:<200> but was:<404>",
                        ),
                        (
                            "com.example.FailingTest.shouldHandleNull",
                            "Unexpected exception: NullPointerException",
                        ),
                    ],
                    [8, 2, 0, 0],
                ),
                test_section(
                    "failsafe",
                    &[],
                    &[
                        (
                            "com.example.PortConflictIT.shouldStartServer",
                            "Address already in use",
                        ),
                        (
                            "com.example.DbIntegrationIT.shouldConnect",
                            "Failed to load ApplicationContext",
                        ),
                    ],
                    [4, 2, 0, 0],
                ),
            ],
            false,
        );
        let out = render_test_run(&raw, &run_in(tmp.path()));
        insta::assert_snapshot!(out.text);
    }

    #[test]
    fn snapshot_red_flag_no_tests() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = surefire_stdout("surefire", &[], &[], [0, 0, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        insta::assert_snapshot!(out.text);
    }

    #[test]
    fn savings_happy_path_unchanged_by_enrichment() {
        // Happy path: with no reports discovered under `tmp`, the pass gate's
        // digest-is-none check falls back to the summary unchanged — savings
        // must match pre-enrichment. Native-format input so the prefix gate
        // is actually cleared (the old synthetic "mvn test: …" string took
        // the early non-prefixed passthrough and never reached the pass gate).
        let text =
            "[INFO] Tests run: 859, Failures: 0, Errors: 0, Skipped: 4\n[INFO] BUILD SUCCESS";
        let tmp = tempfile::tempdir().unwrap();
        let raw = surefire_stdout("surefire", &SUITES[..2], &[], [859, 0, 0, 4]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        assert_eq!(out.text, text, "happy path must not allocate or append");
    }

    #[test]
    fn savings_enriched_failures_stays_under_15_percent() {
        // Simulate a ~2000-line build log whose text filter produced a short
        // native-format summary, plus one big failsafe XML with system-err and
        // a 3-segment Caused-by chain. Total enriched output must be ≥85%
        // smaller than raw. The summary must clear the `[INFO]`/`[ERROR]`/
        // `[WARNING]` prefix gate — a synthetic "mvn verify: …" input (the old
        // shape) takes the early non-prefixed passthrough exit and the
        // failsafe XML below is never parsed, so the "enriched" savings figure
        // it measured was really just "short string vs. long string".
        let heavy: Vec<String> = (0..1000)
            .map(|i| format!("com.example.some.Heavy{i}Test"))
            .collect();
        let heavy: Vec<&str> = heavy.iter().map(String::as_str).collect();
        let raw_log = surefire_stdout(
            "failsafe",
            &heavy,
            &[(
                "com.example.DbIntegrationIT.shouldConnect",
                "Failed to connect",
            )],
            [1001, 0, 1, 0],
        );

        let tmp = tempfile::tempdir().unwrap();
        let fs = tmp.path().join("target/failsafe-reports");
        std::fs::create_dir_all(&fs).unwrap();
        std::fs::copy(
            "tests/fixtures/java/failsafe-reports/TEST-com.example.DbIntegrationIT.xml",
            fs.join("TEST-com.example.DbIntegrationIT.xml"),
        )
        .unwrap();

        let enriched = render_test_run(&raw_log, &run_in(tmp.path()));

        // Sanity: the failsafe XML was actually parsed into the output this
        // time — the old test's old-format input never reached this code.
        assert!(
            enriched.text.contains("[ERROR] Integration failures:"),
            "expected failsafe XML to be parsed into the enriched output, got: {}",
            enriched.text
        );
        assert!(
            enriched
                .text
                .contains("Caused by: org.hibernate.HibernateException"),
            "expected the 3-segment Caused-by chain to survive enrichment, got: {}",
            enriched.text
        );

        let raw_tokens = count_tokens(&raw_log);
        let enriched_tokens = count_tokens(&enriched.text);
        let savings = 100.0 - (enriched_tokens as f64 / raw_tokens as f64 * 100.0);
        assert!(
            savings >= 85.0,
            "expected ≥85% savings on enriched failure path, got {savings:.1}% \
             (raw={raw_tokens}, enriched={enriched_tokens})"
        );
    }

    #[test]
    fn test_failure_stack_does_not_bleed_into_next_test() {
        let input = include_str!("../../../../tests/fixtures/mvn_test_failure_stack_isolation.txt");
        let output = filter_mvn_test(input);
        // The next-class Running marker must NOT appear inside the failure
        // stack block (cosmetic bleed observed in diag).
        assert!(
            !output.contains("Running com.example.repository.UserRepositoryTest"),
            "failure stack bled into next test's Running marker:\n{output}"
        );
        // Sanity: we still have the real failure details.
        assert!(output.contains("UserServiceTest.testCreateUser_DuplicateEmail"));
        assert!(output.contains("AssertionError"));
    }

    #[test]
    fn test_mvn_test_compile_failure_surfaces_errors() {
        // Running `mvn test` on a project that fails to compile must NOT
        // return the cheerful "no tests run" line — users would miss the
        // actual compile errors. Fall back to the compile filter so the
        // error block reaches the user.
        let input = include_str!("../../../../tests/fixtures/mvn_test_compile_failure.txt");
        let output = filter_mvn_test(input);
        assert!(
            !output.trim().ends_with("No tests run")
                && output.len() > "mvn test: No tests run".len(),
            "mvn test hid compile errors with 'no tests run':\n{output}"
        );
        // Must expose at least one real compile error.
        assert!(
            output.contains("COMPILATION ERROR") || output.contains("cannot find symbol"),
            "mvn test output missing compile-error signal:\n{output}"
        );
        assert!(output.contains("BUILD FAILURE"));
    }

    #[test]
    fn javac_overload_continuations_render_once() {
        // Maven prints the javac diagnostic twice: bare under
        // `COMPILATION ERROR :`, then again `[ERROR]`-prefixed in the
        // epilogue after the build footer. The location lines are deduped by
        // (path, line, col), but their indented continuation lines used to
        // survive the second pass — on an overload-resolution failure that is
        // most of the body.
        let input =
            include_str!("../../../../tests/fixtures/mvn_test_compile_overload_failure.txt");
        let output = filter_mvn_test(input);

        for needle in [
            "(actual and formal argument lists differ in length)",
            "(argument mismatch; java.lang.String cannot be converted to \
             com.example.auth.password.ResetToken)",
            "symbol:   method assertTokenExpired(com.example.auth.password.ResetToken)",
        ] {
            let inline = output.lines().filter(|l| l.contains(needle.trim())).count();
            assert!(
                inline > 0,
                "continuation line vanished: `{needle}`\n{output}"
            );
        }

        // Each distinct continuation body appears once per error it explains —
        // never a second time from the epilogue.
        let dup = output
            .lines()
            .filter(|l| l.contains("(argument mismatch; java.lang.String cannot be converted"))
            .count();
        assert_eq!(
            dup, 1,
            "epilogue reprinted the javac continuation:\n{output}"
        );

        let applicable = output
            .lines()
            .filter(|l| l.contains("is not applicable"))
            .count();
        assert_eq!(
            applicable, 4,
            "expected the 4 inline `is not applicable` lines, got {applicable}:\n{output}"
        );
    }

    #[test]
    fn test_forked_vm_crash_never_emits_synthetic_pass() {
        // Surefire forked-VM crashes (System.exit, OOM kill, JVM segfault,
        // plugin timeout) emit `BUILD FAILURE` *without* a `Results:`
        // block. The state-machine parser leaves Testing with cumulative
        // counts at zero — without the BUILD FAILURE guard the success
        // branch would emit "0 passed", silently hiding a hard failure.
        // Must surface the actual error block via the compile-filter
        // fallback.
        let input = include_str!("../../../../tests/fixtures/mvn_test_forked_vm_crash.txt");
        let output = filter_mvn_test(input);

        // Must NOT emit a passing summary.
        assert!(
            !output.contains("0 passed"),
            "forked-VM crash reported as 0 passed:\n{output}"
        );
        assert!(
            !output.contains("mvn test: 0 passed"),
            "forked-VM crash reported as synthetic pass:\n{output}"
        );

        // Must surface the hard failure.
        assert!(
            output.contains("BUILD FAILURE"),
            "BUILD FAILURE missing from forked-VM crash output:\n{output}"
        );
        assert!(
            output.contains("forked VM terminated") || output.contains("Crashed tests"),
            "forked-VM error signal missing:\n{output}"
        );
    }

    #[test]
    fn test_no_matching_tests_keeps_failure_cause() {
        // When surefire aborts because -Dtest matched nothing, the ONLY
        // carrier of the cause is the `[ERROR] Failed to execute goal …:
        // No tests matching pattern …` line. Same shape as enforcer
        // failures (`…: Some Enforcer rules have failed`): the build dies
        // before `T E S T S`, the parser falls back to the compile filter,
        // and the cause line must survive — dropping it leaves only the
        // `-rf :module` resume hint (observed in real sessions, 2026-07-10).
        let input = include_str!("../../../../tests/fixtures/mvn_test_no_matching_tests.txt");
        let output = filter_mvn_test(input);

        assert!(
            output.contains("BUILD FAILURE"),
            "BUILD FAILURE missing:\n{output}"
        );
        assert!(
            output.contains("Failed to execute goal")
                && output.contains("No tests matching pattern"),
            "the 'Failed to execute goal … No tests matching pattern' cause \
             line must survive filtering:\n{output}"
        );
    }

    #[test]
    fn test_redundant_test_failures_goal_line_still_stripped() {
        // The `Failed to execute goal …: There are test failures.` variant
        // is redundant — the actual failures are shown separately — and
        // must stay stripped even after the cause-line fix above.
        let input = include_str!("../../../../tests/fixtures/mvn_quiet_fail_raw.txt");
        let output = filter_mvn_test(input);
        assert!(
            !output.contains("Failed to execute goal"),
            "redundant 'There are test failures' goal line leaked:\n{output}"
        );
    }

    // --- Pure renderers for pass-run enrichment (Task 4) ---

    fn parsed_fixture(xml: &str) -> super::surefire_reports::SurefireResult {
        super::surefire_reports::parse_content(xml, &[]).expect("fixture must parse")
    }

    #[test]
    fn digest_snapshot_from_real_fixtures() {
        let mut sf = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        ));
        let entra = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
        ));
        sf.suites.extend(entra.suites.clone());
        sf.skipped_tests.extend(entra.skipped_tests.clone());
        sf.summary.add(&entra.summary);
        sf.suites[0].module = Some("services".to_string());

        let digest =
            super::render_classes_digest(Some(&sf), None, &super::PluginMarkers::default())
                .expect("suites present -> digest");
        insta::assert_snapshot!("pass_digest_snapshot", digest);
    }

    #[test]
    fn digest_header_uses_maven_native_format() {
        // Agents grep tee digests with Maven's own summary pattern
        // (`Tests run: N, Failures: N, Errors: N, Skipped: N`); the header must
        // match it so those greps hit instead of coming back empty.
        let mut sf = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        ));
        let entra = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
        ));
        sf.suites.extend(entra.suites.clone());
        sf.skipped_tests.extend(entra.skipped_tests.clone());
        sf.summary.add(&entra.summary);

        let digest =
            super::render_classes_digest(Some(&sf), None, &super::PluginMarkers::default())
                .expect("suites present -> digest");
        let header = digest.lines().next().expect("digest has a header line");
        let maven_re =
            regex::Regex::new(r"Tests run: (\d+), Failures: (\d+), Errors: (\d+), Skipped: (\d+)$")
                .expect("valid regex");
        let caps = maven_re
            .captures(header)
            .unwrap_or_else(|| panic!("header not maven-native: {header}"));
        assert_eq!(&caps[1], sf.summary.run.to_string().as_str());
        assert_eq!(&caps[4], sf.summary.skipped.to_string().as_str());
    }

    /// Two runs of the same suite must render a byte-identical digest.
    ///
    /// Real 2026-08-25 auth session: an agent diffed two `*_classes.log`
    /// digests to explain a 1243 -> 1238 test drop and got back two ~7 kB
    /// "modified" lines (3913 billed tokens), reporting "diff jest
    /// nieczytelny wprost". Per-class elapsed time drifts on every run and
    /// surefire's fork order is not stable, so both had to leave the digest
    /// before a delta could be readable.
    #[test]
    fn digest_is_stable_across_reruns() {
        let build = |times: [f64; 2], reversed: bool| {
            let mut sf = parsed_fixture(include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
            ));
            let entra = parsed_fixture(include_str!(
                "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
            ));
            sf.suites.extend(entra.suites.clone());
            sf.skipped_tests.extend(entra.skipped_tests.clone());
            sf.summary.add(&entra.summary);
            for (s, t) in sf.suites.iter_mut().zip(times) {
                s.time_secs = t;
            }
            if reversed {
                sf.suites.reverse();
                sf.skipped_tests.reverse();
            }
            super::render_classes_digest(Some(&sf), None, &super::PluginMarkers::default())
                .expect("suites -> digest")
        };
        assert_eq!(
            build([0.8, 0.0], false),
            build([12.4, 3.1], true),
            "digest must not drift with fork order or elapsed time"
        );
    }

    /// One Maven-native, FQCN-keyed line per class, sorted by class name, so
    /// `grep <Class>` returns that class's own line. The old format packed a
    /// module's classes onto one comma-joined line, which forced the agent
    /// into `grep -oE '.{40}UsersTest [0-9]+'` to read a single entry.
    #[test]
    fn digest_emits_one_native_line_per_class() {
        let mut sf = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        ));
        let entra = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
        ));
        sf.suites.extend(entra.suites.clone());
        sf.skipped_tests.extend(entra.skipped_tests.clone());
        sf.summary.add(&entra.summary);

        let digest =
            super::render_classes_digest(Some(&sf), None, &super::PluginMarkers::default())
                .expect("suites present -> digest");
        let class_re =
            regex::Regex::new(r"^\[INFO\] Tests run: \d+(?:, Skipped: \d+)? -- in ([\w.$]+)$")
                .expect("valid regex");
        let matched: Vec<&str> = digest
            .lines()
            .filter_map(|l| {
                class_re
                    .captures(l)
                    .map(|c| c.get(1).expect("group").as_str())
            })
            .collect();
        assert_eq!(
            matched,
            vec![
                "com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test",
                "com.example.auth.user.UsersTest",
            ],
            "expected sorted FQCN-keyed native lines:\n{digest}"
        );
        let elapsed_re = regex::Regex::new(r"\(\d+\.\d+s\)").expect("valid regex");
        assert!(
            !elapsed_re.is_match(&digest),
            "elapsed time must not reach the digest:\n{digest}"
        );
    }

    /// One class dropping out of a run must render as one changed line (plus
    /// the aggregate header) — the exact question the 2026-08-25 diff failed
    /// to answer.
    #[test]
    fn digest_delta_is_line_scoped() {
        let users = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        ));
        let entra = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
        ));
        // `entra` owns the run's skipped tests, so drop the *other* class to
        // keep the delta down to a single suite.
        let mut both = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
        ));
        both.suites.extend(users.suites.clone());
        both.summary.add(&users.summary);

        let before =
            super::render_classes_digest(Some(&both), None, &super::PluginMarkers::default())
                .expect("digest");
        let after =
            super::render_classes_digest(Some(&entra), None, &super::PluginMarkers::default())
                .expect("digest");

        let kept: Vec<&str> = after.lines().collect();
        let dropped: Vec<&str> = before.lines().filter(|l| !kept.contains(l)).collect();
        assert_eq!(
            dropped.len(),
            2,
            "one dropped class == aggregate header + its own line, got:\n{dropped:#?}"
        );
        assert!(
            dropped
                .iter()
                .any(|l| l.ends_with("-- in com.example.auth.user.UsersTest")),
            "the dropped class must be named on its own line: {dropped:#?}"
        );
    }

    #[test]
    fn digest_none_without_suites() {
        assert_eq!(
            super::render_classes_digest(None, None, &super::PluginMarkers::default()),
            None
        );
        let empty = super::surefire_reports::SurefireResult::default();
        assert_eq!(
            super::render_classes_digest(Some(&empty), None, &super::PluginMarkers::default()),
            None
        );
    }

    #[test]
    fn pass_inline_small_run_lists_classes() {
        // Native-format input WITH the real "\n[INFO] BUILD SUCCESS" footer —
        // the old "mvn test: …" string had no footer to strip, so the
        // strip-then-reappend branch (~:1240-1258) was never exercised.
        let sf = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        ));
        let text = "[INFO] Tests run: 5, Failures: 0, Errors: 0, Skipped: 0\n[INFO] BUILD SUCCESS";
        let (out, needs_ref) = pass_inline(text, Some(&sf), None);
        assert!(
            out.starts_with("[INFO] Tests run: 5, Failures: 0, Errors: 0, Skipped: 0\n"),
            "got: {out}"
        );
        assert!(
            out.contains("[INFO] Tests run: 5 -- in com.example.auth.user.UsersTest"),
            "surefire-shaped breakdown line, got: {out}"
        );
        let idx_breakdown = out
            .find("[INFO] Tests run: 5 -- in com.example.auth.user.UsersTest")
            .expect("breakdown present");
        let idx_footer = out.rfind("[INFO] BUILD SUCCESS").expect("footer present");
        assert!(
            idx_breakdown < idx_footer,
            "breakdown must land before the BUILD SUCCESS footer, got: {out}"
        );
        assert_eq!(
            out.lines().last(),
            Some("[INFO] BUILD SUCCESS"),
            "footer must stay the last line, got: {out}"
        );
        assert!(!needs_ref, "1 class <= MAX_INLINE_CLASSES");
        insta::assert_snapshot!("pass_inline_small_snapshot", out);
    }

    #[test]
    fn pass_inline_large_run_defers_to_reference() {
        // Build >MAX_INLINE_CLASSES suites from the real fixture by cloning
        // its (real) suite stat under distinct class names.
        //
        // Native-format input WITH the real "\n[INFO] BUILD SUCCESS" footer —
        // even when no breakdown is inlined, the footer must survive the
        // strip-then-reappend round trip (~:1240-1258) as the last line.
        let base = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        ));
        let mut sf = super::surefire_reports::SurefireResult::default();
        for i in 0..6 {
            let mut s = base.suites[0].clone();
            s.class_name = format!("com.example.auth.Suite{i}Test");
            sf.suites.push(s);
            sf.summary.add(&base.summary);
        }
        let text = "[INFO] Tests run: 72, Failures: 0, Errors: 0, Skipped: 0\n[INFO] BUILD SUCCESS";
        let (out, needs_ref) = pass_inline(text, Some(&sf), None);
        assert_eq!(
            out, text,
            "no inline list for >5 classes; footer must stay last line unchanged"
        );
        assert_eq!(out.lines().last(), Some("[INFO] BUILD SUCCESS"));
        assert!(needs_ref);
    }

    /// Two skipped tests in ONE class used to render two byte-identical
    /// `Tests run: 0, Skipped: 1 -- in <class>` lines: the loop walked the
    /// skipped *tests* but labelled each line with the *class*, so the only
    /// thing telling them apart (the method name) never reached the output —
    /// and `Tests run: 0` contradicted the 8 tests the class actually ran.
    /// Reproduced on jfairy, whose PersonSpec skips two of its 45 tests.
    #[test]
    fn pass_inline_skipped_class_renders_one_truthful_line() {
        let base = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
        ));
        // Reshape the real parse into the shape that triggered it: one class
        // that ran 8 tests and skipped 2, among more classes than fit inline.
        let mut sf = super::surefire_reports::SurefireResult::default();
        let mut skipping = base.suites[0].clone();
        skipping.skipped = 2;
        sf.suites.push(skipping);
        for i in 0..6 {
            let mut s = base.suites[0].clone();
            s.class_name = format!("com.example.auth.Suite{i}Test");
            s.skipped = 0;
            sf.suites.push(s);
        }
        sf.skipped_tests = base.skipped_tests[..2].to_vec();

        let text = "[INFO] Tests run: 56, Failures: 0, Errors: 0, Skipped: 2\n[INFO] BUILD SUCCESS";
        let (out, needs_ref) = pass_inline(text, Some(&sf), None);

        let class = &base.suites[0].class_name;
        let line = format!("[INFO] Tests run: 8, Skipped: 2 -- in {class}");
        assert_eq!(
            out.matches(line.as_str()).count(),
            1,
            "one aggregated line per class, got: {out}"
        );
        assert!(
            !out.contains("Tests run: 0, Skipped: 1"),
            "no per-test line claiming the class ran nothing, got: {out}"
        );
        assert!(
            needs_ref,
            "7 classes > MAX_INLINE_CLASSES still needs the digest"
        );
        assert_eq!(out.lines().last(), Some("[INFO] BUILD SUCCESS"));
    }

    /// The companion defect: with the class list inlined, a class with skips
    /// got a bare `Tests run: N -- in X` line *and* a `Tests run: 0, Skipped: 1`
    /// one — the same class twice, with contradictory counts.
    #[test]
    fn pass_inline_class_line_carries_its_own_skipped_count() {
        let base = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
        ));
        let mut sf = super::surefire_reports::SurefireResult::default();
        let mut only = base.suites[0].clone();
        only.skipped = 2;
        sf.suites.push(only);
        sf.skipped_tests = base.skipped_tests[..2].to_vec();

        let (out, _) = pass_inline(
            "[INFO] Tests run: 8, Failures: 0, Errors: 0, Skipped: 2\n[INFO] BUILD SUCCESS",
            Some(&sf),
            None,
        );

        let class = &base.suites[0].class_name;
        assert_eq!(
            out.matches(format!(" -- in {class}").as_str()).count(),
            1,
            "a class appears on exactly one breakdown line, got: {out}"
        );
        assert!(
            out.contains(&format!("[INFO] Tests run: 8, Skipped: 2 -- in {class}")),
            "the class line carries its own skipped count, got: {out}"
        );
    }

    #[test]
    fn pass_inline_many_skipped_forces_reference() {
        let sf = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
        ));
        // 8 skipped > MAX_INLINE_SKIPPED: names go to the digest only.
        let (out, needs_ref) =
            pass_inline("mvn test: 5 passed, 8 skipped (2.0 s)", Some(&sf), None);
        assert!(
            needs_ref,
            "skipped names beyond inline cap require the digest reference"
        );
        assert!(
            !out.contains("skipped: "),
            "no skipped-name lines inline when count > cap, got: {out}"
        );
    }

    // --- Enrichment rendered in Maven's own line shape (Task 2) ---

    /// Two failures built the same way `surefire_reports`'s own
    /// `TestFailure` literal tests construct fixtures (no neighbouring
    /// `render_failure_block` test existed to reuse in this file).
    fn sf_result_with_two_failures() -> SurefireResult {
        SurefireResult {
            failures: vec![
                TestFailure {
                    test_class: "com.example.FooTest".to_string(),
                    test_method: "shouldWork".to_string(),
                    kind: FailureKind::Failure,
                    message: Some("expected:<true> but was:<false>".to_string()),
                    failure_type: Some("org.opentest4j.AssertionFailedError".to_string()),
                    stack_trace: Some(compacted(
                        "at com.example.FooTest.shouldWork(FooTest.java:42)",
                    )),
                    test_output: None,
                },
                TestFailure {
                    test_class: "com.example.BarTest".to_string(),
                    test_method: "shouldAlsoWork".to_string(),
                    kind: FailureKind::Error,
                    message: Some("boom".to_string()),
                    failure_type: Some("java.lang.IllegalStateException".to_string()),
                    stack_trace: None,
                    test_output: None,
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn breakdown_uses_surefire_line_shape() {
        let tmp = tmp_with_reports(2);
        let raw = surefire_stdout("surefire", &SUITES[..2], &[], [24, 0, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        // tmp_with_reports(2) clones the real UsersTest fixture (5 tests,
        // FQCN com.example.auth.user.UsersTest) under Suite{i}Test names —
        // the brief's illustrative "12"/"com.example.Suite0Test" don't match
        // this helper's actual fixture-derived numbers/FQCN; asserting the
        // real values here instead.
        assert!(
            out.text
                .contains("[INFO] Tests run: 5 -- in com.example.auth.user.Suite0Test"),
            "surefire-shaped breakdown missing:\n{}",
            out.text
        );
        assert_eq!(
            out.text.lines().last(),
            Some("[INFO] BUILD SUCCESS"),
            "\n{}",
            out.text
        );
        assert!(
            !out.text.contains("Suite0Test:"),
            "old compact form leaked:\n{}",
            out.text
        );
    }

    #[test]
    fn enriched_failures_header_is_native() {
        let out = super::render_enriched(
            "[ERROR] Tests run: 2, Failures: 2, Errors: 0, Skipped: 0\n[INFO] BUILD FAILURE",
            "[ERROR] Tests run: 2, Failures: 2, Errors: 0, Skipped: 0\n[INFO] BUILD FAILURE",
            Some(&sf_result_with_two_failures()),
            None,
        );
        assert!(out.contains("[ERROR] Failures:"), "\n{out}");
        assert!(
            !out.contains("(from surefire-reports/)"),
            "path-tell leaked:\n{out}"
        );
        assert!(!out.contains("1. "), "RTK numbering leaked:\n{out}");
    }

    #[test]
    fn enriched_appends_stale_ecj_hint_once() {
        // Real incident 2026-08-07: JDTLS could not see jOOQ generated
        // sources, wrote ECJ stubs into data/target/classes, and 14 tests
        // died at context load with `INVITATION cannot be resolved`.
        let failure = |method: &str| TestFailure {
            test_class: "com.example.app.JooqContextTest".to_string(),
            test_method: method.to_string(),
            kind: FailureKind::Error,
            message: Some(
                "Unresolved compilation problems: \n\tINVITATION cannot be resolved".to_string(),
            ),
            failure_type: Some("java.lang.Error".to_string()),
            stack_trace: Some(compacted(
                "java.lang.Error: \n\tat com.example.app.JooqContextTest.<init>(JooqContextTest.java:12)",
            )),
            test_output: None,
        };
        let sf = SurefireResult {
            failures: vec![failure("loadsContext"), failure("loadsBeans")],
            ..Default::default()
        };
        let out = super::render_enriched(
            "[ERROR] Tests run: 2, Failures: 0, Errors: 2, Skipped: 0\n[INFO] BUILD FAILURE",
            "[ERROR] Tests run: 2, Failures: 0, Errors: 2, Skipped: 0\n[INFO] BUILD FAILURE",
            Some(&sf),
            None,
        );
        assert_eq!(
            out.matches("[hint: 'Unresolved compilation problem'")
                .count(),
            1,
            "exactly one stale-ECJ hint expected:\n{out}"
        );
    }

    #[test]
    fn enriched_no_stale_ecj_hint_without_the_marker() {
        let out = super::render_enriched(
            "[ERROR] Tests run: 2, Failures: 2, Errors: 0, Skipped: 0\n[INFO] BUILD FAILURE",
            "[ERROR] Tests run: 2, Failures: 2, Errors: 0, Skipped: 0\n[INFO] BUILD FAILURE",
            Some(&sf_result_with_two_failures()),
            None,
        );
        assert!(
            !out.contains("[hint:"),
            "hint must not fire without the ECJ marker:\n{out}"
        );
    }

    #[test]
    fn digest_reference_uses_tee_hint_style() {
        let tmp = tmp_with_reports(8); // > MAX_INLINE_CLASSES -> reference line
        let raw = surefire_stdout("surefire", &SUITES, &[], [96, 0, 0, 0]);
        let out = render_test_run(&raw, &run_in(tmp.path()));
        let text = super::finalize_enriched(out, "mvn_test");
        assert!(
            text.contains("[full per-class report:"),
            "tee-hint-style ref missing:\n{text}"
        );
        assert!(!text.contains("classes:"), "old RTK ref leaked:\n{text}");
    }

    // -----------------------------------------------------------------------
    // surefire vs failsafe totals on `verify` (usage review 2026-09-10)
    // -----------------------------------------------------------------------

    /// Real 2026-09-08/09 auth sessions, four separate `./mvnw clean verify`
    /// runs: the render said `Tests run: 2192` and every agent then grepped
    /// the raw tee log for `surefire|failsafe` and the two aggregate
    /// `Tests run:` lines to split unit from integration tests — ~25 raw-log
    /// reads for a number Maven had already printed twice. Keep both totals
    /// apart, each under its own plugin marker, so the split is answered
    /// inline with four Maven-native lines.
    #[test]
    fn verify_keeps_surefire_and_failsafe_totals_apart() {
        let input = include_str!("../../../../tests/fixtures/mvn_verify_auth.txt");
        let output = filter_mvn_test(input);
        let expected = "[INFO] --- surefire:3.5.5:test (default-test) @ app ---\n\
[INFO] Tests run: 688, Failures: 0, Errors: 0, Skipped: 8\n\
[INFO] --- failsafe:3.5.5:integration-test (default) @ app ---\n\
[INFO] Tests run: 262, Failures: 0, Errors: 0, Skipped: 1\n\
[INFO] BUILD SUCCESS";
        assert_eq!(output, expected);
    }

    #[test]
    fn test_only_run_keeps_the_single_aggregate_line() {
        // No failsafe section -> nothing to split; the render must not grow
        // a marker line on the ~600 green `mvn test` runs a fortnight sees.
        let input = include_str!("../../../../tests/fixtures/mvn_test_pass_slice_raw.txt");
        let output = filter_mvn_test(input);
        assert!(
            !output.contains("--- surefire"),
            "marker leaked on a test-only run:\n{output}"
        );
        assert_eq!(output.matches("Tests run:").count(), 1, "{output}");
    }

    #[test]
    fn pass_inline_dual_plugins_groups_classes_under_their_marker() {
        let sf = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        ));
        let fs = parsed_fixture(include_str!(
            "../../../../tests/fixtures/java/failsafe-reports/TEST-com.example.DbIntegrationIT.xml"
        ));
        let text = "[INFO] --- surefire:3.5.5:test (default-test) @ app ---\n\
[INFO] Tests run: 5, Failures: 0, Errors: 0, Skipped: 0\n\
[INFO] --- failsafe:3.5.5:integration-test (default) @ app ---\n\
[INFO] Tests run: 3, Failures: 0, Errors: 0, Skipped: 0\n\
[INFO] BUILD SUCCESS";
        let (out, needs_ref) = pass_inline(text, Some(&sf), Some(&fs));
        assert!(!needs_ref);
        let lines: Vec<&str> = out.lines().collect();
        let pos = |needle: &str| {
            lines
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?} in:\n{out}"))
        };
        assert!(pos("Tests run: 5, Failures") < pos("-- in com.example.auth.user.UsersTest"));
        assert!(pos("-- in com.example.auth.user.UsersTest") < pos("--- failsafe:"));
        assert!(pos("Tests run: 3, Failures") < pos("-- in com.example.DbIntegrationIT"));
        assert_eq!(lines.last(), Some(&"[INFO] BUILD SUCCESS"));
    }

    #[test]
    fn digest_dual_plugins_groups_classes_under_their_marker() {
        let sf = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        ));
        let fs = parsed_fixture(include_str!(
            "../../../../tests/fixtures/java/failsafe-reports/TEST-com.example.DbIntegrationIT.xml"
        ));
        let markers = super::PluginMarkers {
            surefire: Some("[INFO] --- surefire:3.5.5:test (default-test) @ app ---".to_string()),
            failsafe: Some(
                "[INFO] --- failsafe:3.5.5:integration-test (default) @ app ---".to_string(),
            ),
        };
        let digest = super::render_classes_digest(Some(&sf), Some(&fs), &markers).expect("digest");
        let lines: Vec<&str> = digest.lines().collect();
        assert_eq!(
            lines[0],
            "[INFO] --- surefire:3.5.5:test (default-test) @ app ---"
        );
        assert!(
            lines[1].starts_with("[INFO] Tests run: 5, Failures: 0"),
            "{digest}"
        );
        let i_fs = lines
            .iter()
            .position(|l| l.starts_with("[INFO] --- failsafe:"))
            .expect("fs marker");
        assert!(
            lines[i_fs + 1].starts_with("[ERROR] Tests run: 2, Failures: 0, Errors: 1"),
            "{digest}"
        );
        let i_users = lines
            .iter()
            .position(|l| l.ends_with("com.example.auth.user.UsersTest"))
            .unwrap();
        let i_it = lines
            .iter()
            .position(|l| l.ends_with("com.example.DbIntegrationIT"))
            .unwrap();
        assert!(i_users < i_fs && i_fs < i_it, "{digest}");
        // Two aggregate lines, both in Maven's greppable shape.
        assert_eq!(digest.matches(", Failures: ").count(), 2, "{digest}");
    }

    #[test]
    fn digest_without_markers_keeps_the_single_header() {
        let sf = parsed_fixture(include_str!(
            "../../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        ));
        let fs = parsed_fixture(include_str!(
            "../../../../tests/fixtures/java/failsafe-reports/TEST-com.example.DbIntegrationIT.xml"
        ));
        let digest =
            super::render_classes_digest(Some(&sf), Some(&fs), &super::PluginMarkers::default())
                .expect("digest");
        assert!(
            digest.starts_with("[ERROR] Tests run: 7, Failures: 0, Errors: 1"),
            "{digest}"
        );
        assert_eq!(digest.matches(", Failures: ").count(), 1, "{digest}");
    }
}
