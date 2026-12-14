//! Parses Maven Surefire/Failsafe XML test reports from
//! `target/surefire-reports/TEST-*.xml` and `target/failsafe-reports/*.xml`.
//! Uses quick-xml streaming parser. Time-gated by `started_at` to skip stale
//! reports from previous runs.

use crate::cmds::dotnet::dotnet_trx::{push_content, xml_reader};
use crate::cmds::jvm::{jvm_warnings, stack_trace};
use quick_xml::events::{BytesStart, Event};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;
use std::time::SystemTime;

pub const DEFAULT_STACK_TRACE_LINES: usize = 50;
pub const DEFAULT_PER_TEST_OUTPUT_LIMIT: usize = 2000;
/// Line budget for captured output, on top of the char limit. A Spring context
/// failure dumps its `CONDITIONS EVALUATION REPORT` into `system-out`: short
/// lines, so the char cap alone still lets ~70 of them through.
pub const DEFAULT_PER_TEST_OUTPUT_LINES: usize = 12;

#[derive(Debug, Default, PartialEq)]
pub struct TestSummary {
    pub run: u32,
    pub failures: u32,
    pub errors: u32,
    pub skipped: u32,
}

impl TestSummary {
    pub(crate) fn add(&mut self, other: &Self) {
        self.run += other.run;
        self.failures += other.failures;
        self.errors += other.errors;
        self.skipped += other.skipped;
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum FailureKind {
    Failure,
    Error,
}

#[derive(Debug, PartialEq)]
pub struct TestFailure {
    pub test_class: String,
    pub test_method: String,
    pub kind: FailureKind,
    pub message: Option<String>,
    pub failure_type: Option<String>,
    pub stack_trace: Option<stack_trace::Trace>,
    pub test_output: Option<String>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct SuiteStat {
    pub class_name: String,
    pub tests: u32,
    pub skipped: u32,
    pub time_secs: f64,
    pub module: Option<String>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct SkippedTest {
    pub class: String,
    pub method: String,
    pub reason: Option<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct SurefireResult {
    pub summary: TestSummary,
    pub failures: Vec<TestFailure>,
    pub suites: Vec<SuiteStat>,
    pub skipped_tests: Vec<SkippedTest>,
    pub files_read: usize,
    pub files_skipped_stale: usize,
    pub files_malformed: usize,
}

fn extract_attr(start: &BytesStart<'_>, key: &str) -> Option<String> {
    for attr in start.attributes().flatten() {
        if attr.key.local_name().as_ref() != key {
            continue;
        }
        // Normalization turns a literal newline into a space; Surefire writes
        // the newlines of a multi-line message as `&#10;`, which survive.
        if let Ok(value) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) {
            return Some(value.into_owned());
        }
    }
    None
}

/// A dotted Java binary class name (`com.example.Foo`, `Foo$Bar`), as opposed
/// to a JUnit display name (`GET /{id} - getPDF`).
fn is_java_class_name(name: &str) -> bool {
    let is_identifier = |part: &str| {
        let mut chars = part.chars();
        chars
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
            && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
    };
    name.split('.').all(is_identifier)
}

fn parse_u32_attr(start: &BytesStart<'_>, key: &str) -> u32 {
    extract_attr(start, key)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0)
}

/// Parse a single Surefire XML testsuite string into a partial result.
/// `app_packages` is passed to `stack_trace::process` for frame classification.
///
/// Returns `None` only if the XML is completely malformed; otherwise a
/// best-effort result is returned.
pub(crate) fn parse_content(xml: &str, app_packages: &[String]) -> Option<SurefireResult> {
    #[derive(Clone, Copy, PartialEq)]
    enum CaptureField {
        StackTrace,
        SystemOut,
        SystemErr,
    }

    let mut reader = xml_reader(xml);
    // `<failure …/>` carries no trace body and would otherwise fire only
    // `Event::Empty`, never the `End` that records the failure.
    reader.config_mut().expand_empty_elements = true;
    let mut buf = Vec::new();

    let mut result = SurefireResult::default();
    let mut saw_testsuite = false;
    let mut suite_class: Option<String> = None;
    let mut current_class: Option<String> = None;
    let mut current_method: Option<String> = None;
    let mut current_has_failure = false;

    let mut pending_message: Option<String> = None;
    let mut pending_type: Option<String> = None;
    let mut pending_kind: Option<FailureKind> = None;
    let mut stack_buf = String::new();
    let mut stdout_buf = String::new();
    let mut stderr_buf = String::new();
    let mut capture: Option<CaptureField> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                match e.local_name().as_ref() {
                    "testsuite" => {
                        saw_testsuite = true;
                        let file_summary = TestSummary {
                            run: parse_u32_attr(&e, "tests"),
                            failures: parse_u32_attr(&e, "failures"),
                            errors: parse_u32_attr(&e, "errors"),
                            skipped: parse_u32_attr(&e, "skipped"),
                        };
                        suite_class = extract_attr(&e, "name");
                        result.suites.push(SuiteStat {
                            class_name: suite_class.clone().unwrap_or_default(),
                            tests: file_summary.run,
                            skipped: file_summary.skipped,
                            time_secs: extract_attr(&e, "time")
                                .and_then(|v| v.parse::<f64>().ok())
                                .unwrap_or(0.0),
                            module: None,
                        });
                        result.summary.add(&file_summary);
                    }
                    "testcase" => {
                        // `@Nested` + `@DisplayName` puts the display name in
                        // `classname`; the suite's FQCN is what stdout prints.
                        current_class = extract_attr(&e, "classname")
                            .filter(|c| is_java_class_name(c))
                            .or_else(|| suite_class.clone());
                        current_method = extract_attr(&e, "name");
                        current_has_failure = false;
                    }
                    "failure" | "error" => {
                        let kind = if e.local_name().as_ref() == "failure" {
                            FailureKind::Failure
                        } else {
                            FailureKind::Error
                        };
                        pending_message = extract_attr(&e, "message");
                        pending_type = extract_attr(&e, "type");
                        pending_kind = Some(kind);
                        stack_buf.clear();
                        capture = Some(CaptureField::StackTrace);
                        current_has_failure = true;
                    }
                    "system-out" if current_has_failure => {
                        stdout_buf.clear();
                        capture = Some(CaptureField::SystemOut);
                    }
                    "system-err" if current_has_failure => {
                        stderr_buf.clear();
                        capture = Some(CaptureField::SystemErr);
                    }
                    "skipped" => {
                        result.skipped_tests.push(SkippedTest {
                            class: current_class.clone().unwrap_or_default(),
                            method: current_method.clone().unwrap_or_default(),
                            reason: extract_attr(&e, "message").filter(|s| !s.is_empty()),
                        });
                    }
                    _ => {}
                }
            }
            // quick-xml 0.42 splits text around every reference (`&lt;`,
            // `&#27;`) into `GeneralRef` events of its own. Surefire also wraps
            // most real traces in `<![CDATA[…]]>` (generics, `<init>`, `&`);
            // without the `CData` arm those reports lose their trace and the
            // failure is rendered from the `message` attribute alone.
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                if let Some(field) = capture {
                    let buf = match field {
                        CaptureField::StackTrace => &mut stack_buf,
                        CaptureField::SystemOut => &mut stdout_buf,
                        CaptureField::SystemErr => &mut stderr_buf,
                    };
                    push_content(&event, buf);
                }
            }
            Ok(Event::End(e)) => {
                match e.local_name().as_ref() {
                    "failure" | "error" => {
                        let processed = stack_trace::process(
                            stack_buf.trim(),
                            app_packages,
                            DEFAULT_STACK_TRACE_LINES,
                        );
                        result.failures.push(TestFailure {
                            test_class: current_class.clone().unwrap_or_default(),
                            test_method: current_method.clone().unwrap_or_default(),
                            kind: pending_kind.take().unwrap_or(FailureKind::Failure),
                            message: pending_message.take().filter(|s| !s.is_empty()).map(|s| {
                                // AssertJ opens and closes its message
                                // with a newline.
                                stack_trace::truncate_header(
                                    s.trim_matches(|c| c == '\n' || c == '\r'),
                                )
                            }),
                            failure_type: pending_type.take().filter(|s| !s.is_empty()),
                            stack_trace: processed,
                            test_output: None,
                        });
                        capture = None;
                    }
                    "system-out" | "system-err" => {
                        capture = None;
                    }
                    "testcase" => {
                        let combined = combine_test_output(
                            &stdout_buf,
                            &stderr_buf,
                            DEFAULT_PER_TEST_OUTPUT_LIMIT,
                        );
                        stdout_buf.clear();
                        stderr_buf.clear();
                        if let Some(combined) = combined
                            && let Some(last) = result.failures.last_mut()
                            && current_class.as_deref() == Some(last.test_class.as_str())
                            && current_method.as_deref() == Some(last.test_method.as_str())
                        {
                            last.test_output = Some(combined);
                        }
                        current_class = None;
                        current_method = None;
                        current_has_failure = false;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }

    if !saw_testsuite {
        return None;
    }

    Some(result)
}

fn combine_test_output(stdout: &str, stderr: &str, per_test_limit: usize) -> Option<String> {
    // Drop per-JVM-launch warning boilerplate (byte-buddy/Mockito agent
    // banners) first: with the 12-line tail budget they would otherwise
    // crowd out the content the agent actually needs.
    let stdout = clean_captured(&drop_jvm_runtime_noise(stdout));
    let stderr = clean_captured(&drop_jvm_runtime_noise(stderr));
    let stdout = stdout.trim();
    let stderr = stderr.trim();
    if stdout.is_empty() && stderr.is_empty() {
        return None;
    }
    let mut combined = String::new();
    if !stdout.is_empty() {
        combined.push_str(stdout);
    }
    if !stderr.is_empty() {
        if !combined.is_empty() {
            combined.push_str("\n[STDERR]\n");
        } else {
            combined.push_str("[STDERR]\n");
        }
        combined.push_str(stderr);
    }
    Some(truncate_test_output(
        &collapse_blank_runs(&combined),
        per_test_limit,
    ))
}

/// Console colour codes as they survive into a surefire report. Surefire
/// escapes the ESC byte into the literal text `&amp#27;` — its own form, note
/// the missing `;` after `amp` — so a Spring Boot log line arrives as
/// `&amp#27;[35m2026-07-31 12:07:37.523&amp#27;[0;39m …`: nine bytes of noise
/// per code, ~10 codes per line. Real ESC bytes and the well-formed `&#27;`
/// spelling are matched too, since which one appears depends on the surefire
/// version and on whether the report was written through CDATA.
static CAPTURED_ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:\x1b|&amp#27;|&#27;)\[[0-9;]*[A-Za-z]").unwrap());

/// Application log lines at the two lowest levels inside captured output.
/// Two console layouts show up in practice: Spring Boot's default
/// (`2026-07-31 12:07:37.523 DEBUG [main] c.d.Foo : msg`) and Logback's stock
/// pattern (`11:54:21.931 [main] DEBUG c.d.Foo - msg`), so the optional
/// thread field is allowed on either side of the level. Only TRACE/DEBUG are
/// dropped: with a 12-line budget an INFO or WARN line is routinely the one
/// that explains the failure (`Cannot find requested user …`).
static CAPTURED_DEBUG_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:\d{4}-\d{2}-\d{2}[ T])?\d{2}:\d{2}:\d{2}[.,]\d{1,9}\s+(?:\[[^\]]*\]\s+)?(?:TRACE|DEBUG)\b",
    )
    .unwrap()
});

/// The header line of a java.util.logging record as it lands in captured
/// output: `Sep 16, 2026 10:15:58 AM io.fabric8.mockwebserver.MockWebServer
/// info`. It carries the logger and the method but no level — the level is on
/// the line below — so it is only dropped together with a low-level body.
static CAPTURED_JUL_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\w{3} \d{1,2}, \d{4} \d{1,2}:\d{2}:\d{2} [AP]M \S").unwrap());

/// The message line of a java.util.logging record, at a level that never
/// diagnoses a failure. `WARNING:` and `SEVERE:` are deliberately absent: a
/// fabric8 mockwebserver suite floods the block with `INFO:` accept/close
/// chatter (11k chars over the 2026-09-15..18 window, never a diagnosis)
/// while its `SEVERE:` records are exactly what the agent came for.
static CAPTURED_JUL_LOW_LEVEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:FINEST|FINER|FINE|CONFIG|INFO):\s").unwrap());

/// Banner Spring's `ConditionEvaluationReportLogger` prints when a context
/// fails to load. Everything from it on is the report: `Positive matches`,
/// `Negative matches`, `Exclusions`, `Unconditional classes` — either bare
/// `None`s or thousands of indented auto-configuration class names, never a
/// clue about why the context failed. It is emitted on the failure path, so
/// it is terminal within the block; cutting at the banner puts the tail
/// budget back on the application's own log lines above it.
const CONDITIONS_REPORT_BANNER: &str = "CONDITIONS EVALUATION REPORT";

/// Spring Boot's own words for "the application context is up":
/// `Started SettlementServiceIntegrationTest in 2.206 seconds (process running
/// for 9.61)`. Everything above it is context startup — the banner,
/// Testcontainers, Flyway, Hikari, the Hibernate connection-pool dump —
/// printed identically for every test class and never about the test that
/// failed. A real report spent all 128 lines of its `<system-out>` on it. The
/// marker is self-delimiting in the direction that matters: a context that
/// *fails* to start never prints it, and there the startup log IS the
/// diagnostic, so nothing is cut.
static SPRING_STARTUP_COMPLETE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Started \S+ in [\d.]+ seconds \(process running for [\d.]+\)").unwrap()
});

/// Chatter the TestContext framework prints once per test class before the
/// context is even looked up ("Could not detect default configuration classes
/// for test class …", "Found @SpringBootConfiguration …"). It appears with no
/// startup marker after it when the context is reused across classes, so the
/// marker cut alone does not reach it.
const CAPTURED_BOOTSTRAP_NOISE: &[&str] = &[
    "AnnotationConfigContextLoaderUtils",
    "SpringBootTestContextBootstrapper",
    "DefaultTestContextBootstrapper",
];

/// Micrometer's shaded reactor-netty client — the transport under a statsd /
/// StatsD-family metrics registry. In a test JVM there is nothing listening on
/// the collector port, so every export attempt logs a ~380-char WARN
/// (`PortUnreachableException`, `An exception has been observed post
/// termination`). Over 2026-08-03..07 real traffic that single sender was
/// 8.5k chars — 10.1% of every character rtk rendered for `mvn` — and was
/// never the diagnosis of anything.
///
/// It escapes [`collapse_repeated_log_lines`]: it lands once per test rather
/// than in a burst, and the connection identity in the message differs per
/// fork, so neither within-block dedup nor verbatim matching catches it. The
/// sender is the only stable signal. Matched on the shaded package in both
/// spellings that appear in practice — logback's abbreviation (`i.m.s.r.`)
/// and Spring Boot's (`i.m.s.reactor.`) — plus the unabbreviated form.
///
/// Newer Micrometer reports the same unreachable collector from the registry
/// itself (`StatsdMeterRegistry : Failed to send metrics … Is the StatsD
/// server running?`) and logs the exception as a trace of its own under the
/// record: 11.6k chars over 31 renders of 2026-11-12..20, hand-filtered by an
/// agent with `grep -v 'StatsD\|PortUnreachable'`. The trace's header is not
/// a log record, so [`clean_captured`] drops it as part of the noise record.
const CAPTURED_METRICS_EXPORT_NOISE: &[&str] = &[
    "i.m.s.r.netty",
    "i.m.s.reactor.netty",
    "io.micrometer.shaded",
    "i.micrometer.statsd.StatsdMeterRegistry",
    "io.micrometer.statsd.StatsdMeterRegistry",
    // logback `%logger{36}` abbreviates by width: auth prints these two.
    "i.m.statsd.StatsdMeterRegistry",
    "i.m.s.StatsdMeterRegistry",
];

/// The header of a trace logged under a record: `java.net.FooException: …`
/// or `Caused by: …`. Frames are already covered by [`CAPTURED_FRAME_RE`].
static CAPTURED_TRACE_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:Caused by: )?[\w$]+(?:\.[\w$]+)+(?:Exception|Error)(?::|$)").unwrap()
});

/// Logback's own status messages (`13:47:27,382 |-WARN in
/// ch.qos.logback.core.model.processor.AppenderModelHandler - Appender named
/// [FILE] not referenced`), printed to stderr when the test JVM configures
/// logging: 5.7k chars over 35 renders of 2026-11-12..20, never a test's
/// diagnosis. `|-ERROR` stays — a broken logging config can be the cause.
static CAPTURED_LOGBACK_STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\d{2}:\d{2}:\d{2},\d{3} \|-(?:INFO|WARN) in ch\.qos\.logback\.").unwrap()
});

/// A stack frame, or the frame-elision counter that closes a segment, as it
/// appears *inside* captured output. When a context fails to load, the logged
/// trace lands in `system-out` in full while the report's own `<failure>`
/// element carries the same chain — which the trace renderer already prints
/// elided. The tail budget then went entirely to frames: three real renders
/// spent their whole captured-output block on `at org.springframework…`
/// repeats of the exception rendered directly above them. Headers
/// (`Caused by: …`) are kept: those are the diagnosis, the frames are the
/// duplicate.
static CAPTURED_FRAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:at [\w$.<>]+[.(]|\.\.\. \d+ (?:common|framework) frames omitted)").unwrap()
});

/// A log line's timestamp prefix, with Spring Boot 3.4's zone offset
/// (`08:11:15.191+01:00`). The remainder is what [`log_dedup_key`] keys on.
static CAPTURED_LOG_STAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:\d{4}-\d{2}-\d{2}[ T])?\d{2}:\d{2}:\d{2}[.,]\d{1,9}(?:Z|[+-]\d{2}:?\d{2})?\s+(?<rest>.+)$",
    )
    .unwrap()
});

/// A bracketed field in a log line's head: the thread (`[o-auto-1-exec-3]`,
/// `[udp-epoll-2]`), Spring Boot's application name, a logback MDC.
static LOG_HEAD_FIELD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[^\]]*\]").unwrap());

/// What two emissions of one logger event share: the line without its stamp,
/// and with the bracketed fields of its head blanked. A request pool logs the
/// same record from a different thread each time, and pads the name to a
/// width that cuts it from the left (`[o-auto-1-exec-3]`, `[-auto-1-exec-10]`).
/// The head ends at the logger's separator (` : ` Spring Boot, ` - ` logback);
/// brackets in the message are the message, and stay in the key.
fn log_dedup_key(line: &str) -> Option<String> {
    let rest = CAPTURED_LOG_STAMP_RE.captures(line)?.name("rest")?.as_str();
    let sep = [" : ", " - "]
        .iter()
        .filter_map(|s| rest.find(s))
        .min()
        .unwrap_or(0);
    let (head, message) = rest.split_at(sep);
    Some(format!(
        "{}{message}",
        LOG_HEAD_FIELD_RE.replace_all(head, "[]")
    ))
}

/// Render a log line that an infrastructure component repeats verbatim once,
/// keeping its **last** emission. A statsd client with nothing listening
/// logged the identical netty `PortUnreachableException` WARN 19 times inside
/// one test's 43-line `system-out`, interleaved with the 24 lines the
/// application itself logged — so the flood did not merely cost chars, it
/// evicted the diagnostic from the 12-line tail budget. The last emission is
/// the one kept because the block is cut from the end: keeping the first would
/// hand the tail an elision marker for a line the agent never sees.
///
/// Only timestamped log lines are eligible; repeated plain text (a data dump,
/// an assertion table) is left alone.
fn collapse_repeated_log_lines(lines: Vec<&str>) -> (Vec<&str>, usize) {
    let keys: Vec<Option<String>> = lines.iter().map(|l| log_dedup_key(l)).collect();
    let mut last_seen: HashMap<&str, usize> = HashMap::new();
    for (i, key) in keys.iter().enumerate() {
        if let Some(key) = key {
            last_seen.insert(key.as_str(), i);
        }
    }
    let mut dropped = 0usize;
    let kept = lines
        .iter()
        .zip(&keys)
        .enumerate()
        .filter(|(i, (_, key))| {
            let repeat = key.as_deref().is_some_and(|k| last_seen.get(k) != Some(i));
            if repeat {
                dropped += 1;
            }
            !repeat
        })
        .map(|(_, (line, _))| *line)
        .collect();
    (kept, dropped)
}

/// Strip console colour codes, cut Spring's conditions report, and drop
/// TRACE/DEBUG log lines from a captured output block, so the tail budget is
/// spent on lines that carry meaning. ANSI goes first: the level field is
/// only findable once the colour codes wrapped around it are gone.
fn clean_captured(text: &str) -> String {
    let text = CAPTURED_ANSI_RE.replace_all(text, "");
    let lines: Vec<&str> = text.lines().collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut skip_next_jul_body = false;
    // Set by a dropped metrics-noise record, so the trace it logged under
    // itself goes with it; any line that is neither a frame nor a trace
    // header ends the record.
    let mut in_noise_trace = false;
    for (i, line) in lines.iter().copied().enumerate() {
        // A java.util.logging record is two lines: a `Mon DD, YYYY h:mm:ss AM
        // <logger> <method>` header and the message under a bare level. The
        // header carries no level of its own, so the decision has to look at
        // the line below it — and only the low levels go, because a WARNING
        // or SEVERE record is routinely the diagnosis.
        if skip_next_jul_body {
            // Validated by the lookahead that dropped the header above.
            skip_next_jul_body = false;
            continue;
        }
        if CAPTURED_JUL_HEADER_RE.is_match(line)
            && lines
                .get(i + 1)
                .is_some_and(|next| CAPTURED_JUL_LOW_LEVEL_RE.is_match(next))
        {
            skip_next_jul_body = true;
            in_noise_trace = false;
            continue;
        }
        if line.trim() == CONDITIONS_REPORT_BANNER {
            // The `====` rule printed directly above the banner belongs to it.
            if kept.last().is_some_and(|l| is_banner_rule(l)) {
                kept.pop();
            }
            break;
        }
        if SPRING_STARTUP_COMPLETE_RE.is_match(line) {
            // Startup finished here: everything collected so far was getting
            // the application up, marker line included.
            kept.clear();
            in_noise_trace = false;
            continue;
        }
        if in_noise_trace && CAPTURED_TRACE_HEADER_RE.is_match(line) {
            // The exception a noise sender logged under its own record.
            continue;
        }
        if CAPTURED_METRICS_EXPORT_NOISE
            .iter()
            .any(|p| line.contains(p))
        {
            in_noise_trace = true;
            continue;
        }
        if CAPTURED_FRAME_RE.is_match(line) {
            continue;
        }
        in_noise_trace = false;
        if CAPTURED_DEBUG_LINE_RE.is_match(line)
            || CAPTURED_LOGBACK_STATUS_RE.is_match(line)
            || CAPTURED_BOOTSTRAP_NOISE.iter().any(|p| line.contains(p))
        {
            continue;
        }
        kept.push(line);
    }
    let (kept, repeats) = collapse_repeated_log_lines(kept);
    let mut out = kept.join("\n");
    if repeats > 0 {
        // Marker in the `...` family the rest of the block already uses, and
        // last so the tail cut cannot eat it: a silent collapse would read as
        // "this is everything the test logged".
        let plural = if repeats == 1 { "" } else { "s" };
        out.push_str(&format!(
            "\n... ({repeats} repeated log line{plural} omitted)"
        ));
    }
    out
}

/// A `====…` rule line, the separator Spring prints around the banner.
fn is_banner_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 4 && t.bytes().all(|b| b == b'=')
}

/// Remove bare-text JVM agent/self-attach warning lines from a captured
/// output block. Returns the input unchanged (no reallocation churn beyond
/// the single rebuild) when nothing matches.
fn drop_jvm_runtime_noise(text: &str) -> String {
    if !text.lines().any(jvm_warnings::is_jvm_runtime_noise) {
        return text.to_string();
    }
    text.lines()
        .filter(|l| !jvm_warnings::is_jvm_runtime_noise(l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Split a block into the head kept whatever happens — a `... (N lines
/// truncated)` marker plus the lines [`rescued_from_cut`] pulls back out of
/// the cut region — and its last `max_lines` lines. The head is empty when
/// nothing is cut.
fn keep_last_lines(text: &str, max_lines: usize) -> (String, String) {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return (String::new(), text.to_string());
    }
    let dropped = lines.len() - max_lines;
    let rescued = rescued_from_cut(&lines[..dropped]);
    let mut head = format!("... ({} lines truncated)\n", dropped - rescued.len());
    for line in rescued {
        head.push_str(line);
        head.push('\n');
    }
    (head, lines[dropped..].join("\n"))
}

/// Lines the tail cut must not eat. Spring MockMvc's `print()` block is ~40
/// lines with the request first and the response last; the window keeps
/// the response (`Status = 400`, the problem body) but the one line that
/// says *why* — `Resolved Exception:` / `Type = HttpMessageNotReadable…` —
/// sits in the middle. A real 2026-09-04 run cost three raw-log reads for
/// it. `Type = null` (printed on every request) carries nothing and stays
/// cut.
///
/// The root of a chain an application logged is kept too: the deepest
/// `Caused by:`, the one no other follows. Hibernate logs the JDBC failure
/// behind `Unable to determine Dialect without JDBC metadata` mid-way through
/// the block (`PSQLException: … SCRAM-based authentication, but no password
/// was provided`), while the trace stops at the symptom and the tail is the
/// context-failure chain the trace already prints. Three 2026-10-08/09 auth
/// sessions read the tee log 13 times for that one line. The roots the trace
/// does print are dropped again where the block is rendered.
pub(crate) fn rescued_from_cut<'a>(cut: &[&'a str]) -> Vec<&'a str> {
    let mut rescued = Vec::new();
    let mut roots = 0usize;
    for (i, line) in cut.iter().enumerate() {
        let t = line.trim();
        let next = cut.get(i + 1).map(|l| l.trim());
        if t == "Resolved Exception:"
            && let Some(next) = next
            && next.starts_with("Type = ")
            && !next.ends_with("= null")
        {
            rescued.push(*line);
            rescued.push(cut[i + 1]);
        }
        if t.starts_with("Caused by:")
            && !next.is_some_and(|n| n.starts_with("Caused by:"))
            && roots < MAX_RESCUED_ROOT_CAUSES
            && !rescued.iter().any(|r| r.trim() == t)
        {
            rescued.push(*line);
            roots += 1;
        }
    }
    rescued
}

/// Logged chain roots [`rescued_from_cut`] keeps, earliest first: the first
/// failure an application logs is the one the rest cascade from.
const MAX_RESCUED_ROOT_CAUSES: usize = 3;

/// Collapse runs of blank lines to a single one. Spring's
/// `CONDITIONS EVALUATION REPORT`, dumped into `system-out` on every context
/// load failure, is ~80 lines of which most are blank — the char cap alone
/// lets it through as lines the agent still pays for.
fn collapse_blank_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            if blank_run {
                continue;
            }
            blank_run = true;
        } else {
            blank_run = false;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.truncate(out.trim_end().len());
    out
}

/// The char cut applies to the tail alone: it starts from the top, where the
/// rescued lines sit, and would otherwise be the first thing to eat them.
fn truncate_test_output(output: &str, max_chars: usize) -> String {
    let (head, tail) = keep_last_lines(output, DEFAULT_PER_TEST_OUTPUT_LINES);
    let budget = max_chars.saturating_sub(head.chars().count());
    let char_count = tail.chars().count();
    if char_count <= budget {
        return head + &tail;
    }
    let skip = char_count - budget;
    let tail: String = tail.chars().skip(skip).collect();
    format!("{head}... ({skip} chars truncated)\n{tail}")
}

/// `[INFO] Running com.example.FooTest`, optionally behind mvnd `[module]`
/// tags. Surefire prints `"Running " + class.getName()`.
static RUNNING_CLASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(?:\[[^\]\n]*\] )*\[INFO\] Running ([\w.$]+)\s*$").unwrap());

/// Which report files belong to the run being rendered. `since` alone keeps
/// out a previous run's files; `until` and `suites` keep out a concurrent
/// build's (`-pl other-module` from an IDE or a second agent in the same
/// checkout), whose fresh reports would otherwise pass as this run's.
#[derive(Debug, Clone)]
pub struct ReportScope {
    pub since: SystemTime,
    /// The child's exit: nothing this run wrote is newer.
    pub until: Option<SystemTime>,
    /// Test classes the run announced on stdout; `None` when it announced
    /// none (`-q`), so class scoping is off.
    pub suites: Option<HashSet<String>>,
}

impl ReportScope {
    /// Scope for a run started at `started_at` whose child has just exited,
    /// with `raw` its stdout.
    pub fn for_run(started_at: SystemTime, raw: &str) -> Self {
        let suites: HashSet<String> = RUNNING_CLASS
            .captures_iter(&crate::core::utils::strip_ansi(raw))
            .map(|c| c[1].to_string())
            .collect();
        Self {
            since: started_at,
            until: Some(SystemTime::now()),
            suites: (!suites.is_empty()).then_some(suites),
        }
    }

    /// The run announced classes, but none by its qualified name — the
    /// `Running` lines carry phrased names (`usePhrasedClassNameInRunning`),
    /// which no report filename can match. A qualified name proves the run
    /// names classes the way the report files do.
    pub fn suites_are_phrased(&self) -> bool {
        self.suites
            .as_ref()
            .is_some_and(|s| !s.iter().any(|name| name.contains('.')))
    }

    /// The same window without class scoping.
    pub fn without_suites(&self) -> Self {
        Self {
            suites: None,
            ..self.clone()
        }
    }

    fn admits(&self, suite: &str, mtime: SystemTime) -> bool {
        mtime >= self.since
            && self.until.is_none_or(|until| mtime <= until)
            && self.suites.as_ref().is_none_or(|s| s.contains(suite))
    }
}

/// Time gate only: everything written at or after `since`.
impl From<SystemTime> for ReportScope {
    fn from(since: SystemTime) -> Self {
        Self {
            since,
            until: None,
            suites: None,
        }
    }
}

/// Scan a directory for `TEST-*.xml` files and merge their parsed results.
///
/// - Files outside `scope` (stale, written after the run, or a suite the run
///   did not announce) are skipped and counted in `files_skipped_stale`.
/// - Files that parse to `None` (malformed) count in `files_malformed`.
/// - Returns `None` only if the directory does not exist or is empty.
pub fn parse_dir(
    dir: &Path,
    scope: Option<&ReportScope>,
    app_packages: &[String],
) -> Option<SurefireResult> {
    if !dir.exists() || !dir.is_dir() {
        return None;
    }

    let entries = std::fs::read_dir(dir).ok()?;
    let mut aggregate = SurefireResult::default();
    let mut any_candidate = false;

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(suite) = name
            .strip_prefix("TEST-")
            .and_then(|n| n.strip_suffix(".xml"))
        else {
            continue;
        };
        any_candidate = true;

        if let Some(scope) = scope {
            let modified = entry.metadata().ok().and_then(|m| m.modified().ok());
            if !modified.is_some_and(|m| scope.admits(suite, m)) {
                aggregate.files_skipped_stale += 1;
                continue;
            }
        }

        let Ok(content) = std::fs::read_to_string(&path) else {
            aggregate.files_malformed += 1;
            eprintln!("rtk mvn: skipping unreadable {}", name);
            continue;
        };

        match parse_content(&content, app_packages) {
            Some(file_result) => {
                aggregate.files_read += 1;
                aggregate.summary.add(&file_result.summary);
                aggregate.failures.extend(file_result.failures);
                aggregate.suites.extend(file_result.suites);
                aggregate.skipped_tests.extend(file_result.skipped_tests);
            }
            None => {
                aggregate.files_malformed += 1;
                eprintln!("rtk mvn: skipping malformed {}", name);
            }
        }
    }

    if !any_candidate {
        return None;
    }

    // No run-wide captured-output cap here: `mvn_cmd`'s render budget shrinks
    // every failure's block alike, where a cap at parse time dropped the
    // later failures' output whole.
    Some(aggregate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn copy_fixture(
        tmp: &tempfile::TempDir,
        fixture_name: &str,
        mtime: Option<SystemTime>,
    ) -> std::path::PathBuf {
        let src = std::path::Path::new("tests/fixtures/java/surefire-reports").join(fixture_name);
        let dst = tmp.path().join(fixture_name);
        std::fs::copy(&src, &dst).expect("copy fixture");
        if let Some(mtime) = mtime {
            std::fs::File::options()
                .write(true)
                .open(&dst)
                .and_then(|f| f.set_modified(mtime))
                .expect("set mtime");
        }
        dst
    }

    #[test]
    fn parse_dir_missing_returns_none() {
        assert!(
            super::parse_dir(
                std::path::Path::new("/definitely/does/not/exist/rtk-test"),
                None,
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn parse_dir_empty_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(super::parse_dir(tmp.path(), None, &[]).is_none());
    }

    #[test]
    fn parse_dir_ignores_non_test_prefix_files() {
        let tmp = tempfile::tempdir().unwrap();
        copy_fixture(&tmp, "TEST-com.example.PassingTest.xml", None);
        std::fs::write(tmp.path().join("summary.xml"), "<x/>").unwrap();
        std::fs::write(tmp.path().join("other.txt"), "hi").unwrap();

        let result = super::parse_dir(tmp.path(), None, &[]).expect("parses");
        assert_eq!(result.files_read, 1);
    }

    #[test]
    fn parse_dir_aggregates_multi_file_counts() {
        let tmp = tempfile::tempdir().unwrap();
        copy_fixture(&tmp, "TEST-com.example.PassingTest.xml", None);
        copy_fixture(&tmp, "TEST-com.example.FailingTest.xml", None);
        copy_fixture(&tmp, "TEST-com.example.SkippedTest.xml", None);

        let result = super::parse_dir(tmp.path(), None, &[]).expect("parses");
        assert_eq!(result.files_read, 3);
        assert!(result.summary.run >= 3);
        assert!(result.summary.failures >= 2);
        assert!(result.summary.skipped >= 1);
    }

    #[test]
    fn parse_dir_time_gate_skips_stale_files() {
        let tmp = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let stale = now - Duration::from_secs(60 * 60); // 1h ago
        let fresh = now + Duration::from_millis(50);

        copy_fixture(&tmp, "TEST-com.example.PassingTest.xml", Some(stale));
        copy_fixture(&tmp, "TEST-com.example.FailingTest.xml", Some(fresh));

        let since = now;
        let result = super::parse_dir(tmp.path(), Some(&since.into()), &[]).expect("parses");
        assert_eq!(result.files_read, 1, "only the fresh file counts");
        assert_eq!(result.files_skipped_stale, 1);
        assert_eq!(result.summary.failures, 2, "from FailingTest only");
    }

    #[test]
    fn parse_dir_scope_skips_files_written_after_the_run() {
        let tmp = tempfile::tempdir().unwrap();
        let end = SystemTime::now();
        copy_fixture(
            &tmp,
            "TEST-com.example.PassingTest.xml",
            Some(end - Duration::from_secs(1)),
        );
        // A concurrent build wrote this one after our process exited.
        copy_fixture(
            &tmp,
            "TEST-com.example.FailingTest.xml",
            Some(end + Duration::from_secs(5)),
        );
        let scope = ReportScope {
            since: end - Duration::from_secs(60),
            until: Some(end),
            suites: None,
        };

        let result = super::parse_dir(tmp.path(), Some(&scope), &[]).expect("parses");
        assert_eq!(result.files_read, 1);
        assert_eq!(result.files_skipped_stale, 1);
        assert_eq!(result.summary.failures, 0, "late report ignored");
    }

    #[test]
    fn parse_dir_scope_skips_suites_the_run_did_not_announce() {
        let tmp = tempfile::tempdir().unwrap();
        copy_fixture(&tmp, "TEST-com.example.PassingTest.xml", None);
        copy_fixture(&tmp, "TEST-com.example.FailingTest.xml", None);
        let scope = ReportScope::for_run(
            SystemTime::now() - Duration::from_secs(60),
            "[INFO] Running com.example.PassingTest\n",
        );

        let result = super::parse_dir(tmp.path(), Some(&scope), &[]).expect("parses");
        assert_eq!(result.files_read, 1);
        assert_eq!(result.summary.failures, 0, "FailingTest was not announced");
    }

    #[test]
    fn report_scope_reads_running_lines_behind_ansi_and_mvnd_tags() {
        let raw = "[service-a] \x1b[1;34m[INFO]\x1b[m Running com.example.FooTest\n\
                   [\x1b[1;34mINFO\x1b[m] Running com.example.Outer$InnerTest\n\
                   [INFO] Running the widget pipeline\n";
        let suites = ReportScope::for_run(SystemTime::now(), raw)
            .suites
            .expect("classes announced");
        assert_eq!(
            suites,
            HashSet::from([
                "com.example.FooTest".to_string(),
                "com.example.Outer$InnerTest".to_string(),
            ])
        );
    }

    #[test]
    fn report_scope_without_running_lines_does_not_scope_by_class() {
        let raw = "[ERROR] Tests run: 1, Failures: 1\n[INFO] BUILD FAILURE\n";
        assert!(
            ReportScope::for_run(SystemTime::now(), raw)
                .suites
                .is_none()
        );
    }

    #[test]
    fn parse_dir_malformed_counts_but_continues() {
        let tmp = tempfile::tempdir().unwrap();
        copy_fixture(&tmp, "TEST-com.example.PassingTest.xml", None);
        std::fs::write(
            tmp.path().join("TEST-com.example.Broken.xml"),
            "<not-xml>>>>",
        )
        .unwrap();

        let result = super::parse_dir(tmp.path(), None, &[]).expect("parses");
        assert_eq!(result.files_read, 1);
        assert_eq!(result.files_malformed, 1);
    }

    #[test]
    fn parse_content_single_passing() {
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.PassingTest.xml"
        );
        let result = parse_content(xml, &[]).expect("passing testsuite parses");
        assert!(result.summary.run >= 1);
        assert_eq!(result.summary.failures, 0);
        assert_eq!(result.summary.errors, 0);
        assert!(result.failures.is_empty());
    }

    #[test]
    fn parse_content_cdata_stack_trace_extracted() {
        // Real report from a Spring context load failure. Surefire wraps the
        // trace in CDATA, which quick-xml reports as `CData` and never as
        // `Text` — without that arm the trace was silently dropped and the
        // failure rendered from the `message` attribute alone. Every real
        // report on disk uses CDATA; the hand-written fixtures do not, which
        // is why the unit tests stayed green while the feature was dead.
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.selfie.domain.CandidateServiceSpec.xml"
        );
        let result = parse_content(xml, &["com.example".to_string()])
            .expect("context failure testsuite parses");
        assert_eq!(result.failures.len(), 1);
        let f = &result.failures[0];

        let trace = f
            .stack_trace
            .as_ref()
            .map(ToString::to_string)
            .expect("CDATA stack trace must be captured");
        assert!(
            trace.contains("Caused by:"),
            "the Caused by chain must survive, got:\n{trace}"
        );
        assert!(
            trace.contains("could not resolve package for GenericFeatureAwareVersion"),
            "the ROOT cause is the line agents grep the tee log for, got:\n{trace}"
        );
        assert!(
            trace.lines().count() <= DEFAULT_STACK_TRACE_LINES,
            "framework collapsing must keep the trace short, got {} lines",
            trace.lines().count()
        );
    }

    #[test]
    fn parse_content_resolves_references_in_escaped_trace_text() {
        // quick-xml 0.42 hands every reference in element text over as its own
        // `GeneralRef` event; a parser that reads only `Text` keeps the pieces
        // between them and loses `<init>`. A bare `&` is ill-formed and 0.42
        // rejects it, which would discard the whole report.
        let xml = r#"<testsuite name="com.example.FooTest" tests="1" failures="1">
<testcase classname="com.example.FooTest" name="breaks">
<failure message="boom" type="java.lang.IllegalStateException">java.lang.IllegalStateException: a &amp; b &lt;x&gt; R&D
	at com.example.Foo.&lt;init&gt;(Foo.java:7)
</failure>
</testcase>
</testsuite>"#;
        let result = parse_content(xml, &["com.example".to_string()]).expect("parses");
        let trace = result.failures[0]
            .stack_trace
            .as_ref()
            .map(ToString::to_string)
            .expect("escaped trace must be captured");
        assert!(
            trace.contains("a & b <x> R&D"),
            "references resolved, bare & kept, got:\n{trace}"
        );
        assert!(
            trace.contains("com.example.Foo.<init>(Foo.java:7)"),
            "got:\n{trace}"
        );
    }

    #[test]
    fn parse_content_cdata_captured_output_line_capped() {
        // Enabling CDATA also switches on `system-out`, where Spring dumps its
        // CONDITIONS EVALUATION REPORT: short lines, so the char cap alone let
        // ~70 of them through.
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.selfie.domain.CandidateServiceSpec.xml"
        );
        let result = parse_content(xml, &["com.example".to_string()]).expect("parses");
        let output = result.failures[0]
            .test_output
            .as_deref()
            .expect("captured output present");
        assert!(
            output.lines().count() <= DEFAULT_PER_TEST_OUTPUT_LINES + 1,
            "captured output must be line-capped, got {} lines:\n{output}",
            output.lines().count()
        );
    }

    #[test]
    fn captured_output_strips_surefire_escaped_ansi_and_debug() {
        // Real `<system-out>` bytes from a skiller run (services module,
        // 2026-07-31): Spring Boot logs to a colour console, and surefire
        // escapes each ESC byte as the literal text `&amp#27;`. Rendered
        // verbatim, one 4-test class spent 4282 of its 5432 output chars on
        // this — DEBUG chatter wrapped in nine-byte colour codes — while the
        // two lines that explain the failure sat just above the tail window.
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.answers.ExamFinishedReceiverTest.xml"
        );
        let result = parse_content(xml, &["com.example".to_string()]).expect("parses");
        let output = result.failures[0]
            .test_output
            .as_deref()
            .expect("captured output present");

        assert!(
            !output.contains("&amp#27;") && !output.contains('\u{1b}'),
            "colour codes must not reach the agent:\n{output}"
        );
        assert!(
            !output.contains("DEBUG"),
            "DEBUG chatter must not spend the tail budget:\n{output}"
        );
        assert!(
            output.contains("Ignoring answers from eval for TOKN-1234-ABCD"),
            "the WARN line that explains the failure must survive:\n{output}"
        );
        assert!(
            output.len() < 700,
            "captured output should collapse to a few informative lines, got {} chars:\n{output}",
            output.len()
        );
    }

    #[test]
    fn captured_output_cuts_application_startup_chatter() {
        // Real report (projects/rozrachunki-app, 2026-07-31): 128 lines of
        // `<system-out>`, all of it Testcontainers + Spring Boot + Flyway +
        // Hikari + Hibernate startup, ending on Spring's own "Started … in N
        // seconds (process running for M)". The whole 12-line tail budget went
        // to it — 1622 of that run's 2474 chars — and none of it says anything
        // about the assertion that failed.
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.settlements.service.SettlementServiceIntegrationTest.xml"
        );
        let result = parse_content(xml, &["com.example".to_string()]).expect("parses");
        let failure = &result.failures[0];

        assert!(
            failure
                .test_output
                .as_deref()
                .map(|o| o.trim().is_empty())
                .unwrap_or(true),
            "a block that is nothing but startup chatter must not be rendered: {:?}",
            failure.test_output
        );
        assert!(
            failure
                .message
                .as_deref()
                .is_some_and(|m| m.contains("expected: 156.01")),
            "the assertion itself must survive: {:?}",
            failure.message
        );
    }

    #[test]
    fn captured_output_keeps_what_the_test_logged_after_startup() {
        // The cut is anchored on Spring's own startup-complete marker, so
        // whatever the test logs afterwards — the part that can explain a
        // failure — is exactly what is left.
        let stdout = "\
2026-07-31T23:17:33.564+02:00  INFO 1344785 --- [           main] c.e.s.SettlementTest     : Starting SettlementTest using Java 25.0.2
2026-07-31T23:17:34.298+02:00  INFO 1344785 --- [           main] com.zaxxer.hikari.HikariDataSource       : HikariPool-1 - Starting...
2026-07-31T23:17:35.682+02:00  INFO 1344785 --- [           main] c.e.s.SettlementTest     : Started SettlementTest in 2.206 seconds (process running for 9.61)
2026-07-31T23:17:36.100+02:00  WARN 1344785 --- [           main] org.hibernate.orm.jdbc.error             : ERROR: new row for relation \"invoice\" violates check constraint";
        let cleaned = clean_captured(stdout);
        assert!(
            !cleaned.contains("HikariPool-1") && !cleaned.contains("Started SettlementTest"),
            "startup must be cut up to and including the marker:\n{cleaned}"
        );
        assert!(
            cleaned.contains("violates check constraint"),
            "what the test logged after startup must survive:\n{cleaned}"
        );
    }

    #[test]
    fn captured_output_keeps_startup_when_the_context_never_started() {
        // No startup-complete marker means the context failed while starting —
        // there the startup log IS the diagnostic and nothing may be cut.
        let stdout = "\
2026-07-31T23:17:33.564+02:00  INFO 1344785 --- [           main] c.e.s.SettlementTest     : Starting SettlementTest using Java 25.0.2
2026-07-31T23:17:34.298+02:00  INFO 1344785 --- [           main] com.zaxxer.hikari.HikariDataSource       : HikariPool-1 - Starting...
2026-07-31T23:17:34.900+02:00 ERROR 1344785 --- [           main] o.s.boot.SpringApplication               : Application run failed";
        let cleaned = clean_captured(stdout);
        assert!(
            cleaned.contains("HikariPool-1") && cleaned.contains("Application run failed"),
            "a context that never started keeps its whole log:\n{cleaned}"
        );
    }

    #[test]
    fn captured_output_drops_test_context_bootstrap_chatter() {
        // Printed per test class by the TestContext framework, never about the
        // test: four lines / ~1000 chars ahead of the two Hibernate WARNs that
        // actually explained the failure (projects/najemnik, 2026-08-01).
        let stdout = "\
2026-08-01T12:16:11.425+02:00  INFO 224826 --- [           main] t.c.s.AnnotationConfigContextLoaderUtils : Could not detect default configuration classes for test class [com.example.app.InvoiceServiceTest]: InvoiceServiceTest does not declare any static, non-private, non-final, nested classes annotated with @Configuration.
2026-08-01T12:16:11.429+02:00  INFO 224826 --- [           main] .b.t.c.SpringBootTestContextBootstrapper : Found @SpringBootConfiguration com.example.app.ExampleApplication for test class com.example.app.InvoiceServiceTest
2026-08-01T12:16:11.436+02:00  WARN 224826 --- [           main] org.hibernate.orm.jdbc.error             : HHH000247: ErrorCode: 0, SQLState: 23514
2026-08-01T12:16:11.436+02:00  WARN 224826 --- [           main] org.hibernate.orm.jdbc.error             : ERROR: new row for relation \"invoice_section\" violates check constraint";
        let cleaned = clean_captured(stdout);
        assert!(
            !cleaned.contains("AnnotationConfigContextLoaderUtils")
                && !cleaned.contains("SpringBootTestContextBootstrapper"),
            "bootstrap chatter must not spend the tail budget:\n{cleaned}"
        );
        assert_eq!(
            cleaned.lines().count(),
            2,
            "the two lines that explain the failure are what is left:\n{cleaned}"
        );
    }

    #[test]
    fn captured_output_cuts_spring_conditions_report() {
        // Two independent real shapes: the selfie report on disk carries a
        // degenerate all-`None` report twice in `<system-err>` (590 chars of
        // pure banner), while an auth integration failure rendered the other
        // extreme — the `Unconditional classes` listing, thousands of indented
        // auto-configuration class names alternating with blank lines, which
        // `collapse_blank_runs` cannot touch because the blanks are not
        // consecutive. Neither says why the context failed.
        let stdout = "\
11:54:22.212 [main] WARN  c.d.a.u.p.PasswordResetService - Cannot find requested user
============================
CONDITIONS EVALUATION REPORT
============================


Positive matches:
-----------------

    None


Unconditional classes:
----------------------

    org.springframework.boot.autoconfigure.info.ProjectInfoAutoConfiguration

    org.springframework.boot.autoconfigure.availability.ApplicationAvailabilityAutoConfiguration";
        let out = super::combine_test_output(stdout, "", 2000).expect("captured output");
        assert_eq!(
            out,
            "11:54:22.212 [main] WARN  c.d.a.u.p.PasswordResetService - Cannot find requested user"
        );
    }

    #[test]
    fn captured_output_is_dropped_when_only_the_conditions_report_remains() {
        // The selfie shape: `<system-err>` holds nothing but the report, so
        // there is no captured output left to show.
        let stderr = "\n\n============================\nCONDITIONS EVALUATION REPORT\n\
                      ============================\n\n\nExclusions:\n-----------\n\n    None\n";
        assert!(super::combine_test_output("", stderr, 2000).is_none());
    }

    #[test]
    fn captured_output_keeps_info_and_warn_lines() {
        // The auth counterpart: Logback's stock pattern puts the thread
        // before the level. INFO/WARN carry the diagnosis (`Cannot find
        // requested user …`) and must never be dropped with the DEBUG noise.
        let stdout = "\
11:54:21.900 [main] DEBUG c.d.auth.user.UserLookupService - loading user cache
11:54:22.211 [main] INFO  c.d.a.u.p.PasswordResetService - Password reset requested. Email=test.user@no-encryptor.example.com
11:54:22.212 [main] WARN  c.d.a.u.p.PasswordResetService - Cannot find requested user test.user@no-encryptor.example.com";
        let out = super::combine_test_output(stdout, "", 2000).expect("captured output");
        assert!(!out.contains("loading user cache"), "DEBUG kept: {out}");
        assert!(
            out.contains("Password reset requested"),
            "INFO dropped: {out}"
        );
        assert!(
            out.contains("Cannot find requested user"),
            "WARN dropped: {out}"
        );
    }

    #[test]
    fn captured_output_collapses_a_repeated_log_line_flood() {
        // Real `<system-out>` of one failing test from an auth failsafe report:
        // 43 lines, 19 of them the identical micrometer/netty statsd WARN
        // (`PortUnreachableException`, statsd not listening on :8125), differing
        // only in the millisecond stamp. They are *interleaved* with the 24
        // lines the application itself logged, so the flood does not just cost
        // chars — with the 12-line tail budget it evicts the diagnostic.
        let stdout = include_str!("../../../tests/fixtures/surefire_captured_log_flood_raw.txt");
        let out = super::combine_test_output(stdout, "", 2000).expect("captured output");
        // Once collapsed to a single emission; now dropped outright — the
        // sender is micrometer's statsd exporter, see the metrics-noise test.
        assert_eq!(
            out.matches("FluxReceive").count(),
            0,
            "statsd exporter noise must not reach the render:\n{out}"
        );
        assert!(
            out.contains("repeated log lines omitted"),
            "elision marker missing:\n{out}"
        );
        // The point of the fix: the tail budget now holds what the application
        // logged. Before it, 6 of the 12 kept lines were the flood.
        assert!(
            out.contains("remains without owner") && out.contains("get user"),
            "application log lines evicted by the flood:\n{out}"
        );
        let savings = 100.0 - (out.len() as f64 / stdout.len() as f64 * 100.0);
        assert!(savings >= 60.0, "expected >=60% savings, got {savings:.1}%");
    }

    /// Spring Boot 3.4's console format stamps with a zone offset and pads the
    /// thread name, which a request pool varies per emission
    /// (`[o-auto-1-exec-1]`, `[-auto-1-exec-10]`). Usage review 2026-12-14: one
    /// failing retrofit test carried the same `Request refused … 401` record
    /// four times from four threads, and the 19 failures of one run spent 4.6k
    /// of its 8.9k chars on them. Real lines.
    #[test]
    fn captured_output_collapses_a_record_repeated_across_threads() {
        let stdout = "\
2026-12-09T08:11:15.191+01:00  INFO 207625 --- [retrofit] [o-auto-1-exec-1] app.retrofit.auth.SecurityConfig         : Request refused: GET /api/auth/session -> 401 https://retrofit.app/problems/auth/unauthenticated principal=none
2026-12-09T08:11:15.456+01:00  INFO 207625 --- [retrofit] [o-auto-1-exec-3] app.retrofit.auth.SecurityConfig         : Request refused: GET /api/auth/session -> 401 https://retrofit.app/problems/auth/unauthenticated principal=none
2026-12-09T08:11:15.507+01:00  INFO 207625 --- [retrofit] [o-auto-1-exec-5] app.retrofit.auth.SecurityConfig         : Request refused: GET /api/auth/session -> 401 https://retrofit.app/problems/auth/unauthenticated principal=none
2026-12-09T08:11:16.459+01:00  INFO 207625 --- [retrofit] [-auto-1-exec-10] app.retrofit.auth.SecurityConfig         : Request refused: GET /api/auth/session -> 401 https://retrofit.app/problems/auth/unauthenticated principal=none
2026-12-09T08:11:16.460+01:00  INFO 207625 --- [retrofit] [-auto-1-exec-10] app.retrofit.auth.SecurityConfig         : Request refused: GET /api/triage/7 -> 401 https://retrofit.app/problems/auth/unauthenticated principal=none
";
        let out = super::combine_test_output(stdout, "", 2000).expect("captured output");
        assert_eq!(
            out.matches("/api/auth/session").count(),
            1,
            "the same record from four threads must render once:\n{out}"
        );
        assert!(
            out.contains("/api/triage/7"),
            "a different record was merged:\n{out}"
        );
        assert!(out.contains("repeated log lines omitted"), "{out}");
    }

    /// The statsd exporter's UDP client logs a ~380-char WARN every time it
    /// cannot reach a collector — which, in a test JVM, is always. Measured
    /// over 2026-08-03..07 real traffic it was 8.5k chars, 10.1% of every
    /// character rtk rendered for `mvn`, and never once the diagnosis. It
    /// escapes [`collapse_repeated_log_lines`] because it lands once per test
    /// and the socket identity differs per fork, so only a sender-level rule
    /// catches it. Both logback's abbreviation and Spring Boot's are seen.
    #[test]
    fn captured_output_drops_statsd_exporter_noise() {
        let stdout = "\
11:54:21.931 [main] INFO  c.e.auth.user.UserSearchService - Found 0 users
12:54:37.711 [udp-epoll-2] WARN  i.m.s.r.netty.channel.FluxReceive - [fc96a1ff, L:/127.0.0.1:56204 - R:localhost/127.0.0.1:8125] An exception has been observed post termination, use DEBUG level to see the full stack: java.net.PortUnreachableException: recvAddress(..) failed with error(-111): Connection refused
2026-08-04T12:54:37.712+02:00  WARN 12345 --- [    udp-epoll-1] [                    ] i.m.s.reactor.netty.channel.FluxReceive  : An exception has been observed post termination
11:54:21.940 [main] INFO  c.e.auth.user.UserSearchService - Using encryptor: Fallback
";
        let out = super::combine_test_output(stdout, "", 2000).expect("captured output");
        assert!(
            !out.contains("FluxReceive") && !out.contains("PortUnreachableException"),
            "statsd exporter noise survived:\n{out}"
        );
        // The application's own lines are what the budget is for.
        assert!(
            out.contains("Found 0 users") && out.contains("Using encryptor"),
            "application log lines lost:\n{out}"
        );
    }

    /// Newer Micrometer reports the unreachable collector from the registry
    /// itself, not from the shaded netty channel, and logs the exception as
    /// its own trace under the WARN. Real `<system-out>`/`<system-err>` tail
    /// of a skiller integration test (2026-11-18): the sender line plus the
    /// bare `java.net.PortUnreachableException` header were 11.6k chars over
    /// 31 renders of 2026-11-12..20, and an agent hand-filtered them with
    /// `grep -v 'StatsD\|PortUnreachable'`. Logback's own `|-WARN in
    /// ch.qos.logback…` status line about an unused appender (5.7k over 35
    /// renders) is configuration chatter, never a test's diagnosis.
    #[test]
    fn captured_output_drops_statsd_registry_and_logback_status_noise() {
        let stdout = "\
2026-11-18 12:47:28.292 INFO  [main           ] d.s.c.CompanyActivityStopIntegrationTest : Started CompanyActivityStopIntegrationTest in 0.919 seconds (process running for 42.263)
2026-11-18 12:47:28.308 WARN  [udp-epoll-6    ] i.micrometer.statsd.StatsdMeterRegistry  : Failed to send metrics to localhost/127.0.0.1:8125. Is the StatsD server running? Note that subsequent logs will be logged at debug level.
java.net.PortUnreachableException: recvAddress(..) failed with error(-111): Connection refused
	at io.micrometer.shaded.io.netty.channel.epoll.EpollDatagramChannel.translateForConnected(EpollDatagramChannel.java:669)
	at java.base/java.lang.Thread.run(Thread.java:1474)
Caused by: io.micrometer.shaded.io.netty.channel.unix.Errors$NativeIoException: recvAddress(..) failed with error(-111): Connection refused
2026-11-18 12:47:28.325 INFO  [main           ] c.e.s.companypurge.CompanyPurgeService   : Company purge f57bfbe4-28ec-4eba-82a8-1b9c42a232fe of company 49b2f65c-fa86-446c-9388-9f962f8a5462 requested by 5a000000-0000-4000-8000-00000000ad01
";
        let stderr = "13:47:27,382 |-WARN in ch.qos.logback.core.model.processor.AppenderModelHandler - Appender named [FILE] not referenced. Skipping further processing.\n";
        let out = super::combine_test_output(stdout, stderr, 2000).expect("captured output");
        assert!(
            !out.contains("StatsdMeterRegistry") && !out.contains("PortUnreachableException"),
            "statsd registry noise survived:\n{out}"
        );
        assert!(
            !out.contains("AppenderModelHandler") && !out.contains("[STDERR]"),
            "logback status noise survived:\n{out}"
        );
        assert!(
            out.contains("Company purge f57bfbe4"),
            "application log line lost:\n{out}"
        );
    }

    /// Logback's `%logger{36}` abbreviates the registry per its width, so auth
    /// prints `i.m.statsd.StatsdMeterRegistry` where skiller prints
    /// `i.micrometer.statsd.…`: usage review 2026-12-14 found the sender and
    /// its `PortUnreachableException` header in 6 auth renders. Real lines.
    #[test]
    fn captured_output_drops_statsd_registry_under_every_logger_abbreviation() {
        let stdout = "\
10:03:50.760 [udp-epoll-2] WARN  i.m.statsd.StatsdMeterRegistry - Failed to send metrics to localhost/127.0.0.1:8125. Is the StatsD server running? Note that subsequent logs will be logged at debug level.
java.net.PortUnreachableException: recvAddress(..) failed with error(-111): Connection refused
10:03:50.761 [udp-epoll-3] WARN  i.m.s.StatsdMeterRegistry - Failed to send metrics to localhost/127.0.0.1:8125. Is the StatsD server running? Note that subsequent logs will be logged at debug level.
10:03:51.004 [main] INFO  c.d.a.a.AssistantFeedbackFacade - Assistant feedback given | product=BOOST
";
        let out = super::combine_test_output(stdout, "", 2000).expect("captured output");
        assert!(
            !out.contains("StatsdMeterRegistry") && !out.contains("PortUnreachableException"),
            "statsd registry noise survived:\n{out}"
        );
        assert!(out.contains("Assistant feedback given"), "{out}");
    }

    /// An application exception logged under its own record is the diagnosis
    /// and keeps its header, and a logback `|-ERROR` (a broken config) is
    /// kept too — only the noise senders' traces and the low status levels go.
    #[test]
    fn captured_output_keeps_application_exception_and_logback_error() {
        let stdout = "\
2026-11-18 12:47:28.308 WARN  [udp-epoll-6    ] i.micrometer.statsd.StatsdMeterRegistry  : Failed to send metrics to localhost/127.0.0.1:8125. Is the StatsD server running? Note that subsequent logs will be logged at debug level.
java.net.PortUnreachableException: recvAddress(..) failed with error(-111): Connection refused
2026-11-18 12:47:28.325 ERROR [main           ] c.e.s.companypurge.CompanyPurgeRunner    : Company purge failed
java.lang.IllegalStateException: billing step refused the purge
";
        let stderr = "13:47:27,382 |-ERROR in ch.qos.logback.core.joran.action.AppenderAction - Could not create an Appender of type [x.Missing].\n";
        let out = super::combine_test_output(stdout, stderr, 2000).expect("captured output");
        assert!(
            out.contains("IllegalStateException: billing step refused the purge"),
            "application exception header lost:\n{out}"
        );
        assert!(
            out.contains("|-ERROR in ch.qos.logback"),
            "logback ERROR status lost:\n{out}"
        );
        assert!(!out.contains("PortUnreachableException"), "{out}");
    }

    #[test]
    fn captured_output_drops_stack_frames_the_trace_already_carries() {
        // Verbatim tail of a real captured-output block (najemnik,
        // MeterReadingRepositoryFilterTest): after `... (348 lines truncated)`
        // every kept line was a raw framework frame repeating the exception
        // chain that the `<failure>` trace already renders above in elided
        // form. Headers stay — they are the diagnosis; frames are the
        // duplicate.
        let stdout = "\
17:15:33.101 [main] INFO  c.m.n.NajemnikApplication - starting reading import
Caused by: java.lang.IllegalArgumentException: Maximum capacity has to be at least twice the concurrencyLevel
\tat org.hibernate.internal.util.cache.InternalCacheFactoryImpl.createInternalCache(InternalCacheFactoryImpl.java:11) ~[hibernate-core-7.4.1.Final.jar:7.4.1.Final]
\tat org.hibernate.query.internal.QueryEngineImpl.<init>(QueryEngineImpl.java:81) ~[hibernate-core-7.4.1.Final.jar:7.4.1.Final]
\tat org.springframework.orm.jpa.AbstractEntityManagerFactoryBean.buildNativeEntityManagerFactory(AbstractEntityManagerFactoryBean.java:436) ~[spring-orm-7.0.8.jar:7.0.8]
\t... 110 common frames omitted";
        let out = super::combine_test_output(stdout, "", 2000).expect("captured output");
        assert!(
            !out.contains("\tat org.hibernate") && !out.contains("at org.springframework"),
            "framework frames kept in captured output:\n{out}"
        );
        assert!(
            !out.contains("common frames omitted"),
            "frame-elision counter kept in captured output:\n{out}"
        );
        assert!(
            out.contains("Maximum capacity has to be at least twice"),
            "exception header dropped — that is the diagnosis:\n{out}"
        );
        assert!(
            out.contains("starting reading import"),
            "application log line dropped:\n{out}"
        );
    }

    #[test]
    fn combine_output_drops_jvm_agent_noise() {
        // byte-buddy/Mockito self-attach banners open every forked test JVM's
        // stderr; with the 12-line tail budget they crowd out real content.
        let stderr = "\
Mockito is currently self-attaching to enable the inline-mock-maker. This will no longer work in future releases of the JDK.
WARNING: A Java agent has been loaded dynamically (/x/.m2/repository/net/bytebuddy/byte-buddy-agent/1.17.8/byte-buddy-agent-1.17.8.jar)
WARNING: If a serviceability tool is in use, please run with -XX:+EnableDynamicAgentLoading to hide this warning
WARNING: If a serviceability tool is not in use, please run with -Djdk.instrument.traceUsage for more information
WARNING: Dynamic loading of agents will be disallowed by default in a future release
real stderr content the agent needs";
        let out = super::combine_test_output("", stderr, 2000).expect("captured output");
        assert!(
            out.contains("real stderr content"),
            "real line dropped: {out}"
        );
        assert!(
            !out.contains("Mockito is currently self-attaching"),
            "Mockito banner leaked: {out}"
        );
        assert!(
            !out.contains("Java agent has been loaded"),
            "agent-load warning leaked: {out}"
        );
        assert!(
            !out.contains("serviceability tool"),
            "serviceability hint leaked: {out}"
        );
    }

    #[test]
    fn combine_output_drops_jul_info_records() {
        // Real 2026-09-16 workspace-manager traffic: a fabric8 mockwebserver
        // suite logs through java.util.logging, which prints every record as
        // two lines — a `Mon DD, YYYY h:mm:ss AM <logger> <method>` header and
        // the message under a bare `INFO:` level. 11k chars over the window,
        // never a diagnosis. The compile filter and the build footer already
        // drop these; captured output did not. WARNING/SEVERE records stay:
        // there the record IS the diagnostic.
        let stderr = "\
Sep 16, 2026 10:15:58 AM io.fabric8.mockwebserver.MockWebServer info
INFO: MockWebServer[39365] starting to accept connections on localhost
Sep 16, 2026 10:15:59 AM io.fabric8.mockwebserver.MockWebServer info
INFO: MockWebServer[39365] received request: GET /apis/apps/v1/namespaces/projector/deployments HTTP/1.1 and responded: HTTP/1.1 200 OK
Sep 16, 2026 10:15:59 AM com.example.app.ProjectorClient warn
WARNING: rolling back the deployment
Sep 16, 2026 10:15:59 AM com.example.app.ProjectorClient severe
SEVERE: the namespace is gone";
        let out = super::combine_test_output("", stderr, 4000).expect("captured output");
        assert!(
            !out.contains("MockWebServer[39365]"),
            "JUL INFO record leaked:\n{out}"
        );
        assert!(
            !out.contains("io.fabric8.mockwebserver.MockWebServer info"),
            "the dropped record's own header leaked:\n{out}"
        );
        assert!(
            out.contains("WARNING: rolling back the deployment")
                && out.contains("SEVERE: the namespace is gone"),
            "WARNING/SEVERE records must stay:\n{out}"
        );
        assert!(
            out.matches("com.example.app.ProjectorClient").count() == 2,
            "a kept record must keep its own logger header:\n{out}"
        );
    }

    #[test]
    fn combine_output_all_noise_yields_none_marker_free_stderr() {
        // If stderr is nothing but agent noise, the [STDERR] marker must not
        // appear for an effectively-empty block.
        let stderr = "\
WARNING: A Java agent has been loaded dynamically (/x/byte-buddy-agent.jar)
WARNING: Dynamic loading of agents will be disallowed by default in a future release";
        let out = super::combine_test_output("stdout line", stderr, 2000).expect("captured output");
        assert!(out.contains("stdout line"));
        assert!(
            !out.contains("[STDERR]"),
            "empty STDERR block leaked: {out}"
        );
    }

    #[test]
    fn collapse_blank_runs_keeps_one_separator() {
        let input = "alpha\n\n\n\nbeta\n\ngamma";
        assert_eq!(super::collapse_blank_runs(input), "alpha\n\nbeta\n\ngamma");
    }

    #[test]
    fn parse_content_single_failing_extracts_details() {
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.FailingTest.xml"
        );
        let result = parse_content(xml, &[]).expect("failing testsuite parses");
        assert_eq!(result.summary.failures, 2);
        assert_eq!(result.failures.len(), 2);
        let first = &result.failures[0];
        assert_eq!(first.test_class, "com.example.FailingTest");
        assert!(first.message.as_deref().unwrap_or("").contains("expected"));
        assert!(first.stack_trace.is_some());
        assert_eq!(first.kind, FailureKind::Failure);
    }

    /// Real 2026-09-14 Spock + MockMvc run: the root cause is a 326-char
    /// `AssertionError: … expected:<URL> but was:<URL>`, and the 200-char
    /// header cap landed between the two URLs. The render showed what the test
    /// wanted but not what it got, and the agent grepped the raw log for
    /// `but was:` — the one thing a failing assertion is read for.
    #[test]
    fn parse_content_keeps_the_actual_value_of_a_long_root_cause() {
        let xml = include_str!(
            "../../../tests/fixtures/surefire_xml/TEST-com.example.api.v2.candidate.CandidatesDocumentationV2Spec.xml"
        );
        let result = parse_content(xml, &["com.example".to_string()]).expect("parses");
        let failure = result
            .failures
            .iter()
            .find(|f| f.test_method == "addAssessment")
            .expect("addAssessment failed");
        let trace = failure
            .stack_trace
            .as_ref()
            .map(ToString::to_string)
            .expect("trace parsed");
        assert!(
            trace.contains(
                "but was:<https://api.example.com/candidates/575d83f6-4be6-1075-516b-be2cb327acd3/assessments/90224982-2017-4098-bfc8-48f7b60ec01d>"
            ),
            "{trace}"
        );
    }

    #[test]
    fn parse_content_captures_system_out_err_only_for_failed_tests() {
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.FailingTestWithLogs.xml"
        );
        let result = parse_content(xml, &[]).expect("parses");
        assert_eq!(result.failures.len(), 2);
        let with_both_streams = result
            .failures
            .iter()
            .find(|f| f.test_method == "shouldConnectToDb")
            .expect("shouldConnectToDb present");
        let output = with_both_streams
            .test_output
            .as_deref()
            .expect("test_output captured");
        assert!(output.contains("Initializing connection pool"));
        assert!(output.contains("[STDERR]"));
        assert!(output.contains("Connection refused"));

        let with_stdout_only = result
            .failures
            .iter()
            .find(|f| f.test_method == "shouldProcessData")
            .expect("shouldProcessData present");
        let output = with_stdout_only.test_output.as_deref().unwrap_or("");
        assert!(output.contains("Processing batch"));
        assert!(!output.contains("[STDERR]"));

        // Passing test's <system-out> must NOT be captured
        let passing_system_out_text = "This output belongs to a passing test";
        for failure in &result.failures {
            if let Some(out) = &failure.test_output {
                assert!(
                    !out.contains(passing_system_out_text),
                    "passing-test stdout must not leak into a failure's test_output"
                );
            }
        }
    }

    /// A `<failure/>` with no trace body is legal XML and fires only
    /// `Event::Empty`, never `Event::End` — it used to be counted in the
    /// suite total but never listed.
    #[test]
    fn parse_content_self_closing_failure_is_listed() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.example.EmptyTraceTest" tests="2" failures="1" errors="1" skipped="0">
  <testcase name="fails" classname="com.example.EmptyTraceTest">
    <failure message="expected: &lt;1&gt; but was: &lt;2&gt;" type="org.opentest4j.AssertionFailedError"/>
  </testcase>
  <testcase name="errors" classname="com.example.EmptyTraceTest">
    <error type="java.lang.IllegalStateException"/>
  </testcase>
</testsuite>"#;
        let result = parse_content(xml, &[]).expect("parses");
        assert_eq!(result.failures.len(), 2, "{:?}", result.failures);
        assert_eq!(result.failures[0].test_method, "fails");
        assert_eq!(result.failures[0].kind, FailureKind::Failure);
        assert_eq!(
            result.failures[0].message.as_deref(),
            Some("expected: <1> but was: <2>")
        );
        assert_eq!(result.failures[1].test_method, "errors");
        assert_eq!(result.failures[1].kind, FailureKind::Error);
        assert!(
            result.failures[1].stack_trace.is_none(),
            "{:?}",
            result.failures[1]
        );
    }

    /// JUnit 5 `@Nested` classes with a `@DisplayName`: Surefire writes the
    /// display name into `classname` (shape from a real skiller report), while
    /// `<testsuite name>` and stdout keep the FQCN. A display name is not a
    /// class the agent can grep for or pass to `-Dtest`.
    #[test]
    fn parse_content_nested_display_name_falls_back_to_suite_class() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.example.web.ReportControllerTest" tests="3" failures="1" errors="0" skipped="1">
  <testcase name="shouldReturnSharedReport" classname="GET /{shareId} - getSharedReport"/>
  <testcase name="shouldReturnConflict" classname="GET /{companyId}/{objectId}/pdf - getPDF">
    <failure message="expected: &lt;409&gt; but was: &lt;500&gt;" type="org.opentest4j.AssertionFailedError"/>
  </testcase>
  <testcase name="shouldRender" classname="Rendering the PDF">
    <skipped message="not ready"/>
  </testcase>
</testsuite>"#;
        let result = parse_content(xml, &[]).expect("parses");
        assert_eq!(result.failures.len(), 1, "{:?}", result.failures);
        assert_eq!(
            result.failures[0].test_class,
            "com.example.web.ReportControllerTest"
        );
        assert_eq!(result.failures[0].test_method, "shouldReturnConflict");
        assert_eq!(
            result.skipped_tests[0].class,
            "com.example.web.ReportControllerTest"
        );
    }

    #[test]
    fn parse_content_error_testsuite_marks_failure_kind_error() {
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.ErrorTest.xml"
        );
        let result = parse_content(xml, &[]).expect("parses");
        assert!(result.failures.iter().any(|f| f.kind == FailureKind::Error));
    }

    #[test]
    fn parse_content_skipped_testsuite_counts_skipped() {
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.SkippedTest.xml"
        );
        let result = parse_content(xml, &[]).expect("parses");
        assert!(result.summary.skipped > 0);
    }

    #[test]
    fn parse_content_collects_suite_stats() {
        let xml = include_str!(
            "../../../tests/fixtures/surefire_xml/TEST-com.example.auth.user.UsersTest.xml"
        );
        let r = parse_content(xml, &[]).expect("real fixture must parse");
        assert_eq!(r.suites.len(), 1);
        let s = &r.suites[0];
        assert_eq!(s.class_name, "com.example.auth.user.UsersTest");
        assert_eq!(s.tests, r.summary.run);
        assert_eq!(s.skipped, r.summary.skipped);
        assert!(s.time_secs > 0.0, "testsuite time attr must be parsed");
        assert_eq!(s.module, None);
    }

    #[test]
    fn parse_content_collects_skipped_test_names() {
        let xml = include_str!(
            "../../../tests/fixtures/surefire_xml/TEST-com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test.xml"
        );
        let r = parse_content(xml, &[]).expect("real fixture must parse");
        assert_eq!(r.skipped_tests.len(), 8);
        let st = &r.skipped_tests[0];
        assert_eq!(
            st.class,
            "com.example.auth.partners.entraid.MicrosoftEntraIdClient2Test"
        );
        assert!(!st.method.is_empty());
    }

    #[test]
    fn captured_output_tail_cut_keeps_resolved_exception() {
        // Real 2026-09-04 auth run (AdGroupSyncControllerTest, MockMvc
        // `.andDo(print())`): the block is ~40 lines and the 12-line tail
        // window kept only FlashMap + MockHttpServletResponse — `Status = 400`
        // and `"detail":"Failed to read request"`, but not *why*. The one line
        // that says why, `Resolved Exception: Type = HttpMessageNotReadable…`,
        // sat 15 lines above the window, and the agent spent three reads of
        // the raw tee log (grep, grep, sed) to fetch it.
        let xml = include_str!(
            "../../../tests/fixtures/java/surefire-reports/TEST-com.example.scim.api.AdGroupSyncControllerTest.xml"
        );
        let result = parse_content(xml, &["com.example".to_string()]).expect("parses");
        let output = result.failures[0]
            .test_output
            .as_deref()
            .expect("captured output present");
        assert!(
            output.contains("Resolved Exception:")
                && output.contains(
                    "Type = org.springframework.http.converter.HttpMessageNotReadableException"
                ),
            "the resolved exception must survive the tail cut:\n{output}"
        );
        assert!(
            output.contains("Status = 400") && output.contains("Failed to read request"),
            "the response block must still be there:\n{output}"
        );
        assert!(
            output.contains("lines truncated"),
            "the block is still cut, so the marker stays:\n{output}"
        );
        assert!(
            output.lines().count() <= DEFAULT_PER_TEST_OUTPUT_LINES + 3,
            "promoting the diagnosis must not reopen the window, got {} lines:\n{output}",
            output.lines().count()
        );
        // Order: the marker first, then what was rescued from the cut region,
        // then the untouched tail.
        let i_marker = output.find("lines truncated").expect("marker");
        let i_resolved = output.find("Resolved Exception:").expect("resolved");
        let i_flash = output.find("FlashMap:").expect("tail");
        assert!(
            i_marker < i_resolved && i_resolved < i_flash,
            "order:\n{output}"
        );
    }

    #[test]
    fn keep_last_lines_ignores_a_null_resolved_exception() {
        // MockMvc prints the section on every request; `Type = null` carries
        // nothing and must not spend two lines of the window.
        let block: String = (0..20)
            .map(|i| format!("line {i}"))
            .chain([
                "Resolved Exception:".to_string(),
                "             Type = null".to_string(),
            ])
            .chain((20..40).map(|i| format!("line {i}")))
            .collect::<Vec<_>>()
            .join("\n");
        let (head, tail) = keep_last_lines(&block, 12);
        let out = head + &tail;
        assert!(
            !out.contains("Resolved Exception"),
            "null section promoted:\n{out}"
        );
        assert_eq!(out.lines().count(), 13, "{out}");
    }
}
