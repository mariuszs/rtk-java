//! Java stack-trace compaction for test failures.
//!
//! Parses a trace into segments (the top exception and its `Caused by:`
//! chain, each a header, the message under it and its frames), classifies
//! frames as application or framework by package prefix, collapses framework
//! runs and keeps the root cause's frames. [`process`] returns the result as
//! a [`Trace`] whose lines are tagged with the part of the trace they are,
//! so callers never re-parse the rendered text.

use regex::Regex;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

const MAX_HEADER_LENGTH: usize = 200;
/// See `truncate_root_header`.
const MAX_ROOT_HEADER_LENGTH: usize = 600;
const DEFAULT_ROOT_CAUSE_APP_FRAMES: usize = 10;
/// The frames kept from the top of the stack of a thread that was stopped while
/// it waited, whoever's they are: they say what it waited for, which is all
/// there is to learn from a timeout. Collapsed with the framework frames, a
/// stalled HTTP call read `... 24 framework frames omitted` above the line of
/// the test, and the log was searched for `NioSocketImpl` to tell a read from a
/// connect (2026-12-11, rustven). Four, since the first two are often the
/// parking itself (`Unsafe.park`, `LockSupport.park`; `Net.poll`,
/// `NioSocketImpl.park`).
const STOPPED_THREAD_FRAMES: usize = 4;
/// The longest run of frames looked for as one that repeats: a recursion that goes round through that
/// many methods.
const LONGEST_REPEAT: usize = 16;
/// How many times in a row frames have to come for the repeats to be counted instead of shown. Two is
/// a method that calls itself once, which says something.
const FEWEST_REPEATS: usize = 3;

#[derive(Debug, PartialEq)]
struct Segment {
    header: String,
    frames: Vec<String>,
}

/// Split a stack trace into segments.
///
/// The first non-empty line becomes the header of segment 0. Each subsequent
/// line starting with the literal `"Caused by:"` (no leading whitespace) closes
/// the current segment and opens a new one. The other lines are the segment's
/// own: its message, then its frames ([`segment`] tells where one ends).
///
/// Indented `"\tCaused by:"` inside Suppressed blocks stays as a frame and
/// does NOT split segments — `is_structural_line` preserves it during frame
/// collapsing.
fn parse_segments(trace: &str) -> Vec<Segment> {
    let mut segments: Vec<Vec<&str>> = Vec::new();
    for line in trace.trim().lines() {
        match segments.last_mut() {
            Some(lines) if !line.starts_with("Caused by:") => lines.push(line),
            _ => segments.push(vec![line]),
        }
    }
    segments.iter().map(|lines| segment(lines)).collect()
}

/// A segment from its lines: the header with the message under it, and the
/// frames.
///
/// A message runs on until the frames: ArchUnit lists its violations there,
/// AssertJ its expected/actual. Counting those lines as frames folded them
/// into `... N framework frames omitted`. It does not end at the first line
/// shaped like a frame either, since a message has such lines of its own:
/// AssertJ's soft assertions close each failure with `at Test.method(Test.java:85)`
/// and print a throwable among the elements of a collection with its stack
/// trace. Ending the message there dropped the failures after the first, and
/// what the collection was expected to be (2026-12-11, rustven). The frames are
/// the lines shaped like one that close the segment, and those from a
/// `Suppressed:` on. Among them a frame is indented, as `printStackTrace`
/// writes it: one at the start of a line, above indented ones, is the
/// message's.
fn segment(lines: &[&str]) -> Segment {
    let (first, rest) = lines.split_first().expect("a segment has its header line");
    let indented = |line: &str| line.starts_with(char::is_whitespace);
    let any_indented = rest.iter().any(|l| indented(l) && is_frame_like(l));
    let frame = |line: &str| is_frame_like(line) && (indented(line) || !any_indented);
    let nested = rest
        .iter()
        .position(|l| is_structural_line(l))
        .unwrap_or(rest.len());
    let message = rest[..nested]
        .iter()
        .rposition(|l| !l.trim().is_empty() && !frame(l))
        .map_or(0, |last| last + 1);
    let mut header = first.to_string();
    for line in &rest[..message] {
        header.push('\n');
        header.push_str(line);
    }
    // Blank lines between the message and the frames are neither.
    let frames = rest[message..]
        .iter()
        .skip_while(|l| l.trim().is_empty())
        .map(|l| l.to_string())
        .collect();
    Segment {
        header: without_trailing_blank_lines(header),
        frames,
    }
}

/// Drop the blank lines a message ends with (AssertJ's does) — but not the
/// trailing space of a one-line header like `java.lang.AssertionError: `.
fn without_trailing_blank_lines(mut header: String) -> String {
    while let Some(nl) = header.rfind('\n') {
        if !header[nl + 1..].trim().is_empty() {
            break;
        }
        header.truncate(nl);
    }
    header
}

/// A frame (`at org.Foo.bar(Foo.java:12)`, `at java.base/java.lang.Thread…`)
/// or the counter that closes a run of them (`... 12 more`, `... 3 framework
/// frames omitted`). Only the shape counts, not the `at ` / `... ` prefix:
/// a message is prose, and prose has lines that open with those words. A
/// golden-file assertion broke on `  at the start of their subject, …`
/// (2026-10-10 mattimplement): the header ended there, the rest of the
/// message was counted as frames, and the label's copy no longer matched it.
static FRAME_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:at [\w$./<>-]+\(|\.\.\. \d+ )").unwrap());

/// A line that belongs to the frame section of a trace rather than to the
/// exception message above it. The `... (N lines elided)` marker that
/// `truncate_lines` leaves inside a capped message shares the frames' `... `
/// prefix but stands for message lines — read as a frame, it ended the
/// message block early and the tail below it rendered twice.
pub(crate) fn is_frame_like(line: &str) -> bool {
    FRAME_LINE_RE.is_match(line.trim_start()) || is_structural_line(line)
}

/// The marker `truncate_lines` puts in place of a capped message's middle,
/// or of the lines both sides of an `expected:` / `but was:` pair share.
fn is_message_elision(line: &str) -> bool {
    line.trim()
        .strip_prefix("... (")
        .and_then(|rest| rest.strip_suffix(" lines elided)"))
        .map(|rest| rest.strip_suffix(" identical").unwrap_or(rest))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Lines kept of a multi-line exception message; the middle of a longer one
/// is elided. Half from each end: ArchUnit lists its violations from the top,
/// AssertJ puts its answer (`elements not found:` …) at the bottom.
const MAX_MESSAGE_LINES: usize = 16;

/// Cap a multi-line message line by line: `first` for its first line,
/// `truncate_header` for the rest, and the middle lines elided past
/// `MAX_MESSAGE_LINES`. A 200-char cut over the whole text kept the first
/// line of an ArchUnit violation list and nothing of the list.
fn truncate_lines(text: &str, first: fn(&str) -> String) -> String {
    let lines = cap_lines(text, first).into_iter().map(|line| line.text);
    lines.collect::<Vec<_>>().join("\n")
}

fn cap_lines(text: &str, first: fn(&str) -> String) -> Vec<Line> {
    let thrown: Vec<&str> = text.lines().collect();
    let lines: Vec<Line> = start_at_the_difference(&thrown)
        .iter()
        .zip(&thrown)
        .enumerate()
        .map(|(i, (line, thrown))| {
            let cut = if i == 0 { first } else { truncate_line };
            Line {
                text: cut(line),
                thrown: thrown.to_string(),
            }
        })
        .collect();
    if lines.len() <= MAX_MESSAGE_LINES {
        return lines;
    }
    if let Some(out) = elide_shared_sides(&lines) {
        return out;
    }
    let half = MAX_MESSAGE_LINES / 2;
    let tail_start = lines.len() - half;
    let mut out = lines[..half].to_vec();
    out.push(format!("... ({} lines elided)", tail_start - half).into());
    out.extend_from_slice(&lines[tail_start..]);
    out
}

/// Cap an `expected:` / `but was:` message by what its two sides share.
///
/// AssertJ prints both values in full, one element per line, under a bare
/// `expected:` and a bare `but was:`. Two 28-line lists that differed in one
/// element (2026-10-06 mattimplement) kept the head of one and the tail of the
/// other under the plain cap: the `but was:` line and the difference were both
/// in the elided middle. The lines the sides share at either end go instead,
/// and each side keeps where it differs. `None` when the message has no such
/// pair, or the sides share nothing.
fn elide_shared_sides(lines: &[Line]) -> Option<Vec<Line>> {
    let thrown: Vec<&str> = lines.iter().map(|line| line.thrown.as_str()).collect();
    let (want, got) = sides(&thrown)?;
    let (expected, but_was, end) = (want.start - 1, want.end, got.end);
    let same = |(a, b): &(&&str, &&str)| a == b;
    let (a, b) = (&thrown[want.clone()], &thrown[got.clone()]);
    let prefix = a.iter().zip(b).take_while(same).count();
    let room = a.len().min(b.len()) - prefix;
    let ends = a.iter().rev().zip(b.iter().rev());
    let suffix = ends.take(room).take_while(same).count();
    if prefix + suffix == 0 {
        return None;
    }

    let elided = |lines: usize, which: &str| format!("... ({lines} {which}lines elided)").into();
    let capped = |out: &mut Vec<Line>, lines: &[Line]| {
        let half = MAX_MESSAGE_LINES / 4;
        if lines.len() <= 2 * half {
            out.extend_from_slice(lines);
        } else {
            out.extend_from_slice(&lines[..half]);
            out.push(elided(lines.len() - 2 * half, ""));
            out.extend_from_slice(&lines[lines.len() - half..]);
        }
    };
    let side = |out: &mut Vec<Line>, side: &[Line]| {
        if prefix > 0 {
            out.push(elided(prefix, "identical "));
        }
        capped(out, &side[prefix..side.len() - suffix]);
        if suffix > 0 {
            out.push(elided(suffix, "identical "));
        }
    };
    let mut out = vec![lines[0].clone()];
    if expected > 0 {
        capped(&mut out, &lines[1..expected]);
        out.push(lines[expected].clone());
    }
    side(&mut out, &lines[want]);
    out.push(lines[but_was].clone());
    side(&mut out, &lines[got]);
    capped(&mut out, &lines[end..]);
    Some(out)
}

/// The lines of the two values under a bare `expected:` and a bare `but was:`.
/// `None` when the message has no such labels.
///
/// AssertJ indents every line of a value, blank ones too, and none of what it
/// may say below the second: `when comparing values using …`, or the next of
/// several failures.
fn sides(lines: &[&str]) -> Option<(Range<usize>, Range<usize>)> {
    let expected = lines
        .iter()
        .position(|l| l.trim_end().ends_with("expected:"))?;
    let but_was = expected
        + 1
        + lines[expected + 1..]
            .iter()
            .position(|l| l.trim() == "but was:")?;
    let (want, below) = (&lines[expected + 1..but_was], &lines[but_was + 1..]);
    let indented = |lines: &[&str]| lines.iter().take_while(|l| l.starts_with(' ')).count();
    let got = match indented(want) == want.len() {
        true => indented(below),
        false => below.len(),
    };
    Some((expected + 1..but_was, but_was + 1..but_was + 1 + got))
}

/// Characters shown of what two lines share before they differ.
const SHARED_BEFORE_DIFFERENCE: usize = 40;

/// The lines of a message, two that are compared starting shortly before they
/// differ when a cut of both at `MAX_HEADER_LENGTH` would not show where.
///
/// AssertJ prints the values in full, each on the line of its label or under a
/// bare one. Of 50 such comparisons cut in the reports of auth and map
/// (2026-12-12 to 25, rustven), 21 read the same on both sides, and the log was
/// searched for `but was:`. Of blocks of lines those at the same place are
/// compared, which only blocks of the same length tell.
fn start_at_the_difference<'a>(lines: &[&'a str]) -> Vec<Cow<'a, str>> {
    const WANT: &str = "expected: ";
    const GOT: &str = "but was: ";
    let indent = |line: &str| line.len() - line.trim_start().len();
    let mut out: Vec<Cow<str>> = lines.iter().map(|line| Cow::Borrowed(*line)).collect();
    // Two lines compared, each with where its value starts.
    let mut pairs: Vec<((usize, usize), (usize, usize))> = Vec::new();
    for (at, line) in lines.iter().enumerate().skip(1) {
        let label = indent(line);
        if line[label..].starts_with(GOT)
            && let Some(want) = lines[at - 1].find(WANT)
        {
            pairs.push(((at - 1, want + WANT.len()), (at, label + GOT.len())));
        }
    }
    if let Some((want, got)) = sides(lines)
        && want.len() == got.len()
    {
        let value = |at: usize| (at, indent(lines[at]));
        pairs.extend(want.zip(got).map(|(want, got)| (value(want), value(got))));
    }
    for ((want, want_from), (got, got_from)) in pairs {
        let (want_label, want_value) = lines[want].split_at(want_from);
        let (got_label, got_value) = lines[got].split_at(got_from);
        let shared = || want_value.chars().zip(got_value.chars());
        let same = shared().take_while(|(a, b)| a == b).count();
        let left_out = same.saturating_sub(SHARED_BEFORE_DIFFERENCE);
        let marker = format!("... ({left_out} identical characters elided) ");
        let cut = |line: &str| line.chars().count() > MAX_HEADER_LENGTH;
        let label = want_label.chars().count().max(got_label.chars().count());
        let shown = label + same + SHARED_BEFORE_DIFFERENCE <= MAX_HEADER_LENGTH;
        // A marker longer than what it stands for would move the difference
        // away from the start.
        if want_value == got_value
            || shown
            || left_out <= marker.len()
            || !(cut(lines[want]) || cut(lines[got]))
        {
            continue;
        }
        let from_there = |label: &str, value: &str| {
            let rest: String = value.chars().skip(left_out).collect();
            Cow::Owned(format!("{label}{marker}{rest}"))
        };
        out[want] = from_there(want_label, want_value);
        out[got] = from_there(got_label, got_value);
    }
    out
}

/// Truncate a header to `MAX_HEADER_LENGTH` **Unicode characters** (not bytes),
/// appending "..." if truncated. A multi-line header is capped per line.
pub(crate) fn truncate_header(header: &str) -> String {
    if header.contains('\n') {
        return truncate_lines(header, truncate_line);
    }
    truncate_line(header)
}

fn truncate_line(header: &str) -> String {
    match cut_line(header) {
        (kept, true) => format!("{kept}..."),
        (kept, false) => kept,
    }
}

/// The first `MAX_HEADER_LENGTH` characters of a line, and whether the rest
/// was cut — the marker for it is the renderer's to add.
fn cut_line(line: &str) -> (String, bool) {
    if line.chars().count() <= MAX_HEADER_LENGTH {
        return (line.to_string(), false);
    }
    (line.chars().take(MAX_HEADER_LENGTH).collect(), true)
}

/// Truncate the root cause's header to `MAX_ROOT_HEADER_LENGTH` characters by
/// eliding its **middle**.
///
/// The root cause is the one line a failure is read for, and assertion
/// messages put the answer at the end: `expected:<X> but was:<Y>`. A real
/// Spock + MockMvc run had a 326-char root cause, the 200-char tail cut landed
/// between the two URLs, and the agent grepped the raw log for `but was:`.
/// Wrapper headers higher in the chain keep `truncate_header` — only the root
/// gets the wider, two-ended budget. Of a multi-line header only the first
/// line does: the lines below it are capped like any other message line.
pub(crate) fn truncate_root_header(header: &str) -> String {
    if header.contains('\n') {
        return truncate_lines(header, truncate_root_line);
    }
    truncate_root_line(header)
}

fn truncate_root_line(header: &str) -> String {
    let char_count = header.chars().count();
    if char_count <= MAX_ROOT_HEADER_LENGTH {
        return header.to_string();
    }
    let half = MAX_ROOT_HEADER_LENGTH / 2;
    let head: String = header.chars().take(half).collect();
    let tail: String = header.chars().skip(char_count - half).collect();
    format!("{head} ... {tail}")
}

/// A stack frame belongs to the application if, after stripping whitespace and
/// the leading `"at "` marker, the remainder starts with any of `app_packages`.
///
/// When `app_packages` is empty, every frame is considered an app frame
/// (framework collapsing disabled). Summary lines like `"\t... 42 more"` are
/// always framework artifacts.
fn is_application_frame(frame: &str, app_packages: &[String]) -> bool {
    if app_packages.is_empty() {
        return true;
    }
    let trimmed = frame.trim_start();
    let Some(after_at) = trimmed.strip_prefix("at ") else {
        return false;
    };
    is_app_target(after_at, app_packages)
}

/// Whether the text after a frame's `at ` names a method of `app_packages`.
/// Shared by every path that sorts frames by package, so they agree.
///
/// Java 9's `StackTraceElement.toString()` may put a class-loader name and a
/// module before the class (`app//com.example.Foo…`,
/// `com.example.app@1.0/com.example.Foo…`); matched raw, such a frame read
/// as framework and collapsed. A lambda proxy frame
/// (`Foo$$Lambda/0x….accept(Unknown Source)`) is never app: it is the frame
/// `StackWalker` hides by default, and the line it stands for is already in
/// the `lambda$…$0(Foo.java:12)` frame beside it.
pub(crate) fn is_app_target(after_at: &str, app_packages: &[String]) -> bool {
    let target = without_module_prefix(after_at);
    let class = target.split_once('(').map_or(target, |(class, _)| class);
    !class.contains("$$Lambda")
        && app_packages
            .iter()
            .any(|pkg| target.starts_with(pkg.as_str()))
}

/// Drop the `loader/` and `module[@version]/` segments a frame may open with.
/// A hidden class's own slash (`Foo$$Lambda/0x…`, Java 8's
/// `Foo$$Lambda$12/1234`) is part of the class name, not a segment: the text
/// before it has a `$`, the text after it a digit.
pub(crate) fn without_module_prefix(after_at: &str) -> &str {
    let mut rest = after_at;
    for _ in 0..2 {
        let Some((segment, tail)) = rest.split_once('/') else {
            break;
        };
        if segment.contains(['$', '(']) || tail.starts_with(|c: char| c.is_ascii_digit()) {
            break;
        }
        rest = tail;
    }
    rest
}

/// Structural lines must always be preserved even while collapsing framework
/// frames: Suppressed block headers and **indented** Caused-by lines (which
/// appear inside Suppressed blocks; top-level Caused-by is already a segment
/// boundary, not a frame).
fn is_structural_line(line: &str) -> bool {
    if line.is_empty() {
        return false;
    }
    let trimmed = line.trim_start();
    if trimmed.starts_with("Suppressed:") {
        return true;
    }
    if trimmed.starts_with("Caused by:") {
        // Only structural when indented (nested in suppressed). Top-level
        // Caused by: is handled by parse_segments, not here.
        return line.chars().next().is_some_and(char::is_whitespace);
    }
    false
}

/// Frames that come again and again, one run after another: `frames` of them, the first run ending at
/// the frame `last`, and `times` more runs after it, up to the frame `end`.
struct Repeat {
    frames: usize,
    times: usize,
    last: usize,
    end: usize,
}

/// The runs of frames that repeat without a break, as the frames of a recursion that never ends do: a
/// `StackOverflowError` is 1024 frames of one method, or of the few it goes round through, and all the
/// lines of a stack trace went on the same one (2026-12-11, rustven). The shortest run that repeats is
/// taken, from the first frame it starts at.
fn repeats(frames: &[String]) -> Vec<Repeat> {
    let mut found = Vec::new();
    let mut start = 0;
    while start < frames.len() {
        let run = (1..=LONGEST_REPEAT).find_map(|length| {
            let mut times = 0;
            while frames[start + times * length..]
                .get(length..2 * length)
                .is_some_and(|next| {
                    next == &frames[start..start + length]
                        && next.iter().all(|f| f.trim_start().starts_with("at "))
                })
            {
                times += 1;
            }
            (times + 1 >= FEWEST_REPEATS).then_some(Repeat {
                frames: length,
                times,
                last: start + length - 1,
                end: start + (times + 1) * length - 1,
            })
        });
        start = run.as_ref().map_or(start, |run| run.end) + 1;
        found.extend(run);
    }
    found
}

/// Whether the line that opens an exception (a header, a `Caused by:`, a
/// `Suppressed:`) names one whose stack is that of a thread stopped while it
/// waited: the `InterruptedException` it got, or what JUnit makes of the stack
/// of the thread a preemptive timeout gave up on (`ExecutionTimeoutException`,
/// nested in a class whose name changed between its versions).
fn names_a_stopped_thread(line: &str) -> bool {
    let line = line.lines().next().unwrap_or_default().trim_start();
    let line = ["Caused by: ", "Suppressed: "]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))
        .unwrap_or(line);
    let exception = line.split(':').next().unwrap_or(line).trim_end();
    exception == "java.lang.InterruptedException"
        || exception.ends_with("$ExecutionTimeoutException")
}

/// Push frames to `output`, collapsing runs of consecutive framework frames
/// into a single `"\t... N framework frames omitted"` marker.
///
/// When `app_packages` is empty, all frames are considered app frames and no
/// collapsing occurs — pass-through mode.
///
/// When `max_app_frames` is `Some(n)`, at most `n` non-structural application
/// frames are kept (root-cause mode). Structural lines bypass the cap.
///
/// Under a `header` that names a stopped thread, and under such a structural
/// line, the first [`STOPPED_THREAD_FRAMES`] frames are kept as they are.
fn add_frames(
    output: &mut Vec<Entry>,
    header: &str,
    frames: &[String],
    app_packages: &[String],
    max_app_frames: Option<usize>,
) {
    if app_packages.is_empty() {
        output.extend(frames.iter().cloned().map(Line::from).map(Entry::Frame));
        return;
    }

    let top_frames = |line: &str| match names_a_stopped_thread(line) {
        true => STOPPED_THREAD_FRAMES,
        false => 0,
    };
    let mut top = top_frames(header);
    let mut app_count: usize = 0;
    let mut framework_count: usize = 0;
    let repeated = repeats(frames);
    let mut index = 0;
    while index < frames.len() {
        let frame = &frames[index];
        // The frames a run of repeats ends with stand for all of it: the marker goes under them.
        let run = repeated.iter().find(|run| run.last == index);
        index = run.map_or(index, |run| run.end) + 1;
        let repeat = run.map(|run| Entry::FramesRepeated {
            frames: run.frames,
            times: run.times,
        });
        let before = output.len();
        let structural = is_structural_line(frame);
        let app = !structural && is_application_frame(frame, app_packages);
        if structural {
            top = top_frames(frame);
        } else if top > 0 {
            // Only frames stand at the top of a stack: a `... 3 more` ends it.
            let is_frame = frame.trim_start().starts_with("at ");
            top = if is_frame { top - 1 } else { 0 };
            if is_frame && !app {
                output.push(Entry::Frame(frame.clone().into()));
            }
        }
        if output.len() > before {
            // Kept as the top of a stopped thread's stack.
        } else if structural || app {
            if framework_count > 0 {
                output.push(Entry::FramesOmitted(framework_count));
                framework_count = 0;
            }
            if structural {
                output.push(Entry::Frame(Line {
                    text: truncate_header(frame),
                    thrown: frame.clone(),
                }));
            } else if max_app_frames.is_none_or(|cap| app_count < cap) {
                output.push(Entry::Frame(frame.clone().into()));
                app_count += 1;
            }
        } else {
            framework_count += 1;
        }
        if let Some(repeat) = repeat {
            if framework_count > 0 {
                output.push(Entry::FramesOmitted(framework_count));
                framework_count = 0;
            }
            output.push(repeat);
        }
    }
    if framework_count > 0 {
        output.push(Entry::FramesOmitted(framework_count));
    }
}

/// A stack trace as [`process`] compacted it. Every kept line is tagged with
/// the part of the trace it is, so a caller reads the parts instead of
/// re-parsing the rendered text by its prefixes. `Display` renders it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Trace {
    entries: Vec<Entry>,
}

/// What a line of a compacted [`Trace`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    /// The first line of the top exception.
    Header,
    /// The `Caused by:` line that opens a later exception of the chain.
    Cause,
    /// A message line under a header. Only the top and the root exception
    /// keep theirs; a wrapper's is [`Part::Omitted`].
    Message,
    /// The marker a capped message has in place of the lines it lost
    /// (`... (N lines elided)`).
    MessageElision,
    /// A line of a frame section as the trace had it: an `at` frame, a
    /// `... N more` counter, a `Suppressed:` block and the causes nested in it.
    Frame,
    /// The marker for what compaction dropped: a run of framework frames, a
    /// wrapper's message, the chain between the top and the root cause.
    Omitted,
}

/// A line of a compacted [`Trace`] and the one of the raw trace it was made
/// from, which it has cut or, where two values are compared, from their
/// difference on. The two are the same for any other, a marker included.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Line {
    pub(crate) text: String,
    pub(crate) thrown: String,
}

impl From<String> for Line {
    fn from(text: String) -> Line {
        Line {
            thrown: text.clone(),
            text,
        }
    }
}

/// One unit of the hard cap: a header stays whole with its message.
#[derive(Debug, Clone, PartialEq)]
enum Entry {
    Header {
        /// The first line as kept; when `cut`, the renderer marks the tail it
        /// lost with `...`.
        line: Line,
        cut: bool,
        cause: bool,
        message: Vec<Line>,
    },
    Frame(Line),
    FramesOmitted(usize),
    FramesRepeated {
        frames: usize,
        times: usize,
    },
    MessageOmitted(usize),
    ChainOmitted,
}

impl Entry {
    fn line_count(&self) -> usize {
        match self {
            Entry::Header { message, .. } => 1 + message.len(),
            _ => 1,
        }
    }

    fn push_lines<'a>(&'a self, out: &mut Vec<(Part, Cow<'a, str>)>) {
        match self {
            Entry::Header {
                line,
                cut,
                cause,
                message,
            } => {
                let part = if *cause { Part::Cause } else { Part::Header };
                let line = if *cut {
                    Cow::Owned(format!("{}...", line.text))
                } else {
                    Cow::Borrowed(line.text.as_str())
                };
                out.push((part, line));
                out.extend(message.iter().map(|l| {
                    let part = if is_message_elision(&l.text) {
                        Part::MessageElision
                    } else {
                        Part::Message
                    };
                    (part, Cow::Borrowed(l.text.as_str()))
                }));
            }
            Entry::Frame(line) => out.push((Part::Frame, Cow::Borrowed(line.text.as_str()))),
            Entry::FramesOmitted(n) => out.push((
                Part::Omitted,
                Cow::Owned(format!("\t... {n} framework frames omitted")),
            )),
            Entry::FramesRepeated { frames: 1, times } => out.push((
                Part::Omitted,
                Cow::Owned(format!("\t... the same frame {times} more times")),
            )),
            Entry::FramesRepeated { frames, times } => out.push((
                Part::Omitted,
                Cow::Owned(format!("\t... the same {frames} frames {times} more times")),
            )),
            Entry::MessageOmitted(n) => out.push((
                Part::Omitted,
                Cow::Owned(format!("\t... {n} message lines omitted")),
            )),
            Entry::ChainOmitted => out.push((
                Part::Omitted,
                Cow::Borrowed("\t... (intermediate frames truncated)"),
            )),
        }
    }
}

impl Trace {
    /// The lines it has of the raw trace, in order, with the markers that stand
    /// in a message among them.
    pub(crate) fn kept(&self) -> impl Iterator<Item = &Line> {
        self.entries.iter().flat_map(|entry| {
            let (line, message): (Option<&Line>, &[Line]) = match entry {
                Entry::Header { line, message, .. } => (Some(line), message),
                Entry::Frame(line) => (Some(line), &[]),
                _ => (None, &[]),
            };
            line.into_iter().chain(message)
        })
    }

    /// The rendered lines in order, each with the part of the trace it is.
    pub(crate) fn lines(&self) -> Vec<(Part, Cow<'_, str>)> {
        let mut out = Vec::new();
        for entry in &self.entries {
            entry.push_lines(&mut out);
        }
        out
    }

    /// The top exception's header and message lines, without the markers rtk
    /// put in them: the header line without the `...` a cut left on it, the
    /// message elision markers left out. A cut header is then a prefix of what
    /// the exception said.
    pub(crate) fn header_lines(&self) -> Vec<&Line> {
        match self.entries.first() {
            Some(Entry::Header {
                line,
                cause: false,
                message,
                ..
            }) => std::iter::once(line)
                .chain(message.iter().filter(|l| !is_message_elision(&l.text)))
                .collect(),
            _ => Vec::new(),
        }
    }
}

impl std::fmt::Display for Trace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, (_, line)) in self.lines().iter().enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            f.write_str(line)?;
        }
        Ok(())
    }
}

/// Process a Java stack trace:
///   - Top-level header preserved (truncated to 200 chars).
///   - Non-root segments: header + collapsed frames.
///   - Root (last) segment: header (middle-elided, `truncate_root_header`) +
///     capped root-cause frames. A single segment is its own root.
///   - If `max_lines > 0` and the collapsed output exceeds the cap,
///     `apply_hard_cap` is called to truncate while preserving the root cause.
///
/// Returns `None` iff `raw` is empty or whitespace-only.
pub(crate) fn process(raw: &str, app_packages: &[String], max_lines: usize) -> Option<Trace> {
    let segments = parse_segments(raw.trim());
    let (root, wrappers) = segments.split_last()?;

    let mut out: Vec<Entry> = Vec::new();
    for (i, seg) in wrappers.iter().enumerate() {
        push_wrapper_header(&mut out, &seg.header, i > 0);
        add_frames(&mut out, &seg.header, &seg.frames, app_packages, None);
    }
    // No `Caused by:` chain — the top header is the root cause.
    let root_idx = out.len();
    out.push(root_header(&root.header, !wrappers.is_empty()));
    let root_cap = (!wrappers.is_empty()).then_some(DEFAULT_ROOT_CAUSE_APP_FRAMES);
    add_frames(&mut out, &root.header, &root.frames, app_packages, root_cap);

    if max_lines > 0 && rendered_lines(&out) > max_lines {
        out = apply_hard_cap(out, segments.len(), root_idx, max_lines);
    }

    Some(Trace { entries: out })
}

/// The root cause's header, with its message capped line by line.
fn root_header(header: &str, cause: bool) -> Entry {
    let mut lines = cap_lines(header, truncate_root_line).into_iter();
    Entry::Header {
        line: lines.next().unwrap_or_default(),
        cut: false,
        cause,
        message: lines.collect(),
    }
}

/// A wrapper's header keeps its first line only. The lines below it are a
/// library's state dump more often than a diagnosis — flapdoodle prints ~20
/// `StateID{…}` lines, environment included, on every wrapper of an embedded
/// Mongo failure — and the root cause further down is the part that is read.
fn push_wrapper_header(out: &mut Vec<Entry>, header: &str, cause: bool) {
    let mut lines = header.lines();
    let thrown = lines.next().unwrap_or_default();
    let (text, cut) = cut_line(thrown);
    out.push(Entry::Header {
        line: Line {
            text,
            thrown: thrown.to_string(),
        },
        cut,
        cause,
        message: Vec::new(),
    });
    let rest = lines.filter(|l| !l.trim().is_empty()).count();
    if rest > 0 {
        out.push(Entry::MessageOmitted(rest));
    }
}

pub(crate) fn wrapper_header(header: &str) -> Vec<String> {
    let mut out = Vec::new();
    push_wrapper_header(&mut out, header, false);
    Trace { entries: out }
        .lines()
        .into_iter()
        .map(|(_, l)| l.into_owned())
        .collect()
}

/// Lines `out` renders to.
fn rendered_lines(out: &[Entry]) -> usize {
    out.iter().map(Entry::line_count).sum()
}

/// Keep whole entries while they fit in `max_lines` rendered lines.
fn truncate_to_lines(mut out: Vec<Entry>, max_lines: usize) -> Vec<Entry> {
    let mut used = 0;
    let keep = out
        .iter()
        .take_while(|entry| {
            used += entry.line_count();
            used <= max_lines
        })
        .count();
    out.truncate(keep);
    out
}

/// Apply a hard cap while preserving the root cause, `out[root_idx]`.
/// `max_lines` counts rendered lines, not `out` entries.
///
/// - For a single segment: straight truncate to `max_lines`.
/// - For multiple segments:
///   - If the root-cause header does not fit within the cap with room for a
///     frame, build a synthetic output: `[top_header, "... (intermediate
///     frames truncated)", root_header, root frames until cap]`.
///   - Otherwise: straight truncate.
fn apply_hard_cap(
    out: Vec<Entry>,
    segments: usize,
    root_idx: usize,
    max_lines: usize,
) -> Vec<Entry> {
    if segments <= 1 || rendered_lines(&out[..=root_idx]) < max_lines {
        return truncate_to_lines(out, max_lines);
    }

    // Root cause beyond the cap — build synthetic layout.
    let mut result: Vec<Entry> = Vec::with_capacity(max_lines);
    if let Some(top) = out.first() {
        result.push(top.clone());
    }
    if max_lines >= 3 {
        result.push(Entry::ChainOmitted);
    }
    result.push(out[root_idx].clone());

    let remaining = max_lines.saturating_sub(rendered_lines(&result));
    result.extend(out[(root_idx + 1)..].iter().take(remaining).cloned());
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The compacted trace as the text it renders to.
    fn process(raw: &str, app_packages: &[String], max_lines: usize) -> Option<String> {
        super::process(raw, app_packages, max_lines).map(|t| t.to_string())
    }

    fn pkgs(s: &str) -> Vec<String> {
        vec![s.to_string()]
    }

    #[test]
    fn parse_segments_empty_input_returns_empty() {
        assert!(parse_segments("").is_empty());
    }

    #[test]
    fn parse_segments_single_header_no_frames() {
        let trace = "java.lang.RuntimeException: boom";
        let segs = parse_segments(trace);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].header, "java.lang.RuntimeException: boom");
        assert!(segs[0].frames.is_empty());
    }

    #[test]
    fn parse_segments_single_segment_with_frames() {
        let trace = "java.lang.RuntimeException: boom\n\
                     \tat com.example.A.foo(A.java:1)\n\
                     \tat com.example.B.bar(B.java:2)";
        let segs = parse_segments(trace);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].frames.len(), 2);
    }

    #[test]
    fn parse_segments_caused_by_starts_new_segment() {
        let trace = "java.lang.RuntimeException: outer\n\
                     \tat com.example.A.foo(A.java:1)\n\
                     Caused by: java.io.IOException: inner\n\
                     \tat com.example.B.bar(B.java:2)";
        let segs = parse_segments(trace);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].header, "java.lang.RuntimeException: outer");
        assert_eq!(segs[0].frames, vec!["\tat com.example.A.foo(A.java:1)"]);
        assert_eq!(segs[1].header, "Caused by: java.io.IOException: inner");
        assert_eq!(segs[1].frames, vec!["\tat com.example.B.bar(B.java:2)"]);
    }

    #[test]
    fn parse_segments_indented_caused_by_stays_as_frame() {
        // Inside a Suppressed block, the "Caused by:" is indented and must NOT
        // split segments — it stays as a frame so structural handling keeps it.
        let trace = "java.lang.RuntimeException: outer\n\
                     \tSuppressed: java.io.IOException: suppressed\n\
                     \t\tat com.example.A.foo(A.java:1)\n\
                     \t\tCaused by: java.lang.Error: nested\n\
                     Caused by: java.io.IOException: real cause";
        let segs = parse_segments(trace);
        assert_eq!(segs.len(), 2, "indented Caused by must not split segments");
        assert_eq!(segs[0].frames.len(), 3, "Suppressed block stays in outer");
        assert_eq!(segs[1].header, "Caused by: java.io.IOException: real cause");
    }

    #[test]
    fn parse_segments_keeps_message_continuation_lines_in_the_header() {
        let trace = "java.lang.AssertionError: \n\
                     Rule 'r' was violated (2 times):\n\
                     Method <a.B.c()> is not annotated\n\
                     Method <a.B.d()> is not annotated\n\
                     \tat com.tngtech.archunit.lang.ArchRule.check(ArchRule.java:94)\n\
                     Caused by: java.lang.Error: first\n\
                     second\n\
                     \t... 3 more";
        let segs = parse_segments(trace);
        assert_eq!(segs.len(), 2);
        assert_eq!(
            segs[0].header,
            "java.lang.AssertionError: \nRule 'r' was violated (2 times):\n\
             Method <a.B.c()> is not annotated\nMethod <a.B.d()> is not annotated"
        );
        assert_eq!(segs[0].frames.len(), 1, "only real frames are frames");
        assert_eq!(segs[1].header, "Caused by: java.lang.Error: first\nsecond");
        assert_eq!(segs[1].frames, vec!["\t... 3 more"]);
    }

    #[test]
    fn parse_segments_keeps_the_lines_of_a_message_that_look_like_frames() {
        // AssertJ's soft assertions: a line per failure that says where, at
        // the start of a line, the last of them right above the real frames.
        let soft = "org.assertj.core.error.AssertJMultipleFailuresError: \n\
                    Multiple Failures (2 failures)\n\
                    -- failure 1 --\n\
                    expected: 2\n\
                    \x20but was: 1\n\
                    at ShopTest.sums(ShopTest.java:85)\n\
                    -- failure 2 --\n\
                    expected: \"y\"\n\
                    \x20but was: \"x\"\n\
                    at ShopTest.sums(ShopTest.java:86)\n\
                    \tat org.assertj.core.api.SoftAssertions.assertAll(SoftAssertions.java:35)\n\
                    \tat com.example.ShopTest.sums(ShopTest.java:88)";
        let segs = parse_segments(soft);
        assert_eq!(segs.len(), 1);
        assert!(
            segs[0]
                .header
                .ends_with("at ShopTest.sums(ShopTest.java:86)"),
            "{}",
            segs[0].header
        );
        assert_eq!(segs[0].header.lines().count(), 10);
        assert_eq!(segs[0].frames.len(), 2);

        // A throwable among the elements of a collection, printed with its
        // stack trace; what was expected of them comes after it.
        let nested = "java.lang.AssertionError: \n\
                      Expecting no elements of:\n\
                      \x20 [com.example.Unavailable: try again later\n\
                      \tat com.example.Client.call(Client.java:12)\n\
                      \tat com.example.ShopTest.lambda$calls$1(ShopTest.java:76)]\n\
                      to be instances of:\n\
                      \x20 com.example.Unavailable\n\
                      \n\
                      \tat com.example.ShopTest.carriesNoBody(ShopTest.java:163)\n\
                      \tSuppressed: java.lang.Error: late\n\
                      a second line of it\n\
                      \t\tat com.example.ShopTest.close(ShopTest.java:9)";
        let segs = parse_segments(nested);
        assert!(
            segs[0]
                .header
                .ends_with("to be instances of:\n  com.example.Unavailable"),
            "{}",
            segs[0].header
        );
        // The lines of a `Suppressed:` block stay frames, whatever their shape.
        assert_eq!(segs[0].frames.len(), 4);
        assert_eq!(
            segs[0].frames[0],
            "\tat com.example.ShopTest.carriesNoBody(ShopTest.java:163)"
        );

        // With no indented frame to tell them by, frames at the start of a line are frames.
        let flat =
            "java.lang.Error: boom\nat com.example.A.foo(A.java:1)\nat com.example.B.bar(B.java:2)";
        let segs = parse_segments(flat);
        assert_eq!(segs[0].header, "java.lang.Error: boom");
        assert_eq!(segs[0].frames.len(), 2);
    }

    #[test]
    fn process_keeps_the_message_lines_of_the_root_cause_only() {
        let trace = "java.lang.IllegalStateException: wrapper\n\
                     StateID{a}=1\n\
                     StateID{b}=2\n\
                     \tat com.example.A.foo(A.java:1)\n\
                     Caused by: java.lang.AssertionError: \n\
                     Method <a.B.c()> is not annotated\n\
                     \tat com.example.B.bar(B.java:2)";
        let out = process(trace, &pkgs("com.example"), 50).expect("non-empty trace");
        assert_eq!(
            out,
            "java.lang.IllegalStateException: wrapper\n\
             \t... 2 message lines omitted\n\
             \tat com.example.A.foo(A.java:1)\n\
             Caused by: java.lang.AssertionError: \n\
             Method <a.B.c()> is not annotated\n\
             \tat com.example.B.bar(B.java:2)"
        );
    }

    #[test]
    fn truncate_header_caps_each_line_of_a_multiline_message() {
        let s = format!("first\n{}\nlast", "a".repeat(250));
        let out = truncate_header(&s);
        assert_eq!(out, format!("first\n{}...\nlast", "a".repeat(200)));
    }

    #[test]
    fn truncate_header_elides_the_middle_lines_of_a_long_message() {
        let lines: Vec<String> = (1..=40).map(|i| format!("line {i}")).collect();
        let out = truncate_header(&lines.join("\n"));
        assert!(out.starts_with("line 1\nline 2\n"), "{out}");
        assert!(
            out.ends_with("line 39\nline 40"),
            "the end carries the answer: {out}"
        );
        assert!(out.contains("... (24 lines elided)"), "{out}");
        assert_eq!(out.lines().count(), MAX_MESSAGE_LINES + 1, "{out}");
    }

    /// `field0` to `field29`, one of them with another value.
    fn fields(other: &str) -> String {
        let field = |i| match i {
            20 => format!("\"field20\":\"{other}\""),
            _ => format!("\"field{i}\":\"value{i}\""),
        };
        let fields: Vec<String> = (0..30).map(field).collect();
        format!("\"{{{}}}\"", fields.join(","))
    }

    #[test]
    fn two_long_lines_compared_start_where_they_differ() {
        let message = |want: &str, got: &str| {
            truncate_header(&format!(
                "[the answer] \nexpected: {want}\n but was: {got}\nwhen comparing recursively"
            ))
        };
        assert_eq!(
            message(&fields("wanted"), &fields("actual")),
            "[the answer] \n\
             expected: ... (353 identical characters elided) value18\",\"field19\":\"value19\",\"field20\":\"wanted\",\
             \"field21\":\"value21\",\"field22\":\"value22\",\"field23\":\"value23\",\"field24\":\"value24\",\"field25\":\"value25\",\"fie...\n \
             but was: ... (353 identical characters elided) value18\",\"field19\":\"value19\",\"field20\":\"actual\",\
             \"field21\":\"value21\",\"field22\":\"value22\",\"field23\":\"value23\",\"field24\":\"value24\",\"field25\":\"value25\",\"fie...\n\
             when comparing recursively"
        );
        // Longer than a line may be, and one the beginning of the other.
        let (short, long) = ("日".repeat(300), "日".repeat(301));
        let shared = "日".repeat(40);
        assert_eq!(
            message(&short, &long),
            format!(
                "[the answer] \n\
                 expected: ... (260 identical characters elided) {shared}\n \
                 but was: ... (260 identical characters elided) {shared}日\n\
                 when comparing recursively"
            )
        );
        // One of them longer than a line may be, the other not.
        let short = "s".repeat(180);
        assert_eq!(
            message(&short, &format!("{short}{}", "x".repeat(100))),
            format!(
                "[the answer] \n\
                 expected: ... (140 identical characters elided) {}\n \
                 but was: ... (140 identical characters elided) {}{}\n\
                 when comparing recursively",
                "s".repeat(40),
                "s".repeat(40),
                "x".repeat(100)
            )
        );
        // However far the labels are indented.
        for indent in ["", "    "] {
            let (want, got) = (fields("wanted"), fields("actual"));
            let out = truncate_header(&format!(
                "not equal\n{indent}expected: {want}\n{indent}but was: {got}"
            ));
            for (label, value) in [("expected: ", "wanted"), ("but was: ", "actual")] {
                let start =
                    format!("\n{indent}{label}... (353 identical characters elided) value18");
                assert!(out.contains(&start) && out.contains(value), "{out}");
            }
        }
    }

    #[test]
    fn each_of_several_comparisons_starts_where_its_lines_differ() {
        let out = truncate_header(&format!(
            "Multiple Failures (2 failures)\n\
             -- failure 1 --\nexpected: {}\n but was: {}\n\
             -- failure 2 --\nexpected: {}\n but was: {}",
            fields("one"),
            fields("two"),
            fields("three"),
            fields("four")
        ));
        for value in ["one", "two", "three", "four"] {
            assert!(out.contains(&format!("\"field20\":\"{value}\"")), "{out}");
        }
    }

    #[test]
    fn a_comparison_that_shows_its_difference_from_the_start_is_cut_at_the_end() {
        let message = |want: &str, got: &str| format!("\nexpected: {want}\n but was: {got}");
        // Within a line, whole.
        let short = message(&"a".repeat(150), &format!("{}b", "a".repeat(150)));
        assert_eq!(truncate_header(&short), short);
        // A long description on the line of the label, which leaves no room for what the sides share.
        let described = format!("{} expected: {}", "d".repeat(170), "a".repeat(35));
        let out = truncate_header(&format!("\n{described}\n but was: {}b", "a".repeat(35)));
        assert!(!out.contains("identical characters"), "{out}");
        // Or one after which the marker would take more than what it stands for, and move the difference away.
        let shared = "s".repeat(60);
        let out = truncate_header(&format!(
            "\n{} expected: {shared}1{shared}\n but was: {shared}2{shared}",
            "d".repeat(120)
        ));
        assert!(!out.contains("identical characters"), "{out}");
        assert!(out.contains("s1s") && out.contains("s2s"), "{out}");
        // A label is as long as it has characters, whatever they take.
        let shared = "s".repeat(80);
        let out = truncate_header(&format!(
            "\n{} expected: {shared}1\n but was: {shared}2{}",
            "日".repeat(60),
            "x".repeat(200)
        ));
        assert!(!out.contains("identical characters"), "{out}");
        // As long as a line may be.
        let longest = message(
            &format!("{}a", "s".repeat(189)),
            &format!("{}b", "s".repeat(189)),
        );
        assert_eq!(truncate_header(&longest), longest);
        // They differ early on, further on but within what is shown, or not at all.
        let tail = "x".repeat(300);
        let shared = "s".repeat(100);
        for (want, got) in [
            (format!("1{tail}"), format!("2{tail}")),
            (format!("{shared}1{tail}"), format!("{shared}2{tail}")),
            (tail.clone(), tail.clone()),
        ] {
            let cut = |side: &str| side[..190].to_string();
            assert_eq!(
                truncate_header(&message(&want, &got)),
                format!("\nexpected: {}...\n but was: {}...", cut(&want), cut(&got))
            );
        }
    }

    #[test]
    fn each_line_kept_is_at_hand_as_it_was_thrown() {
        let long = |name: &str| format!("{name}: {}", "and more, ".repeat(70));
        let raw = [
            long("a.A"),
            "\tat a.A.m(A.java:1)".into(),
            "\tSuppressed: c.C: no".into(),
            long("\tCaused by: d.D"),
            long("Caused by: b.B"),
            long("Caused by: r.R"),
            format!("expected: {}1 ", "s".repeat(300)),
            format!(" but was: {}2", "s".repeat(300)),
            "\tat a.A.r(A.java:2)".into(),
        ];
        let trace = super::process(&raw.join("\n"), &pkgs("a"), 50).expect("non-empty trace");
        let kept: Vec<&Line> = trace.kept().collect();
        let thrown: Vec<&str> = kept.iter().map(|line| line.thrown.as_str()).collect();
        assert_eq!(thrown, raw);
        let same = kept.iter().filter(|line| line.text == line.thrown);
        assert_eq!(same.count(), 3, "the frames and the short line: {trace}");

        // What the trace leaves out is not among them: frames, lines of a message, causes.
        let lines: Vec<String> = (0..40).map(|i| format!("line {i}")).collect();
        let chain: String = (0..60).map(|i| format!("Caused by: b.B: {i}\n")).collect();
        let raw = format!(
            "a.A: top\n\tat b.B.m(B.java:1)\n{chain}Caused by: r.R: root\n{}",
            lines.join("\n")
        );
        let trace = super::process(&raw, &pkgs("a"), 50).expect("non-empty trace");
        let thrown: Vec<&str> = trace.kept().map(|line| line.thrown.as_str()).collect();
        assert_eq!(thrown[..3], ["a.A: top", "Caused by: r.R: root", "line 0"]);
        assert_eq!(thrown.last(), Some(&"line 39"));
        assert_eq!(thrown.len(), 2 + MAX_MESSAGE_LINES);
    }

    #[test]
    fn lines_alike_up_to_their_cut_are_not_called_identical() {
        let same = "s".repeat(250);
        let rest: String = (0..20).map(|i| format!("\n  {i}")).collect();
        // Of blocks of another length no line is held against the one at its place.
        let out = truncate_header(&format!(
            "\nexpected:\n  {same}A{rest}\n but was:\n  {same}B{rest}\n  20"
        ));
        assert!(!out.contains("identical"), "{out}");
    }

    #[test]
    fn the_lines_two_blocks_share_are_counted_at_either_end() {
        let lines =
            |from: usize, to: usize| (from..to).map(|i| format!("  {i}\n")).collect::<String>();
        // The label may stand behind the type, on the first line.
        for above in ["java.lang.AssertionError: ", "java.lang.AssertionError:\n"] {
            let message = |want: &str, got: &str| {
                let (start, end) = (lines(0, 7), lines(7, 10));
                truncate_header(&format!(
                    "{above}expected:\n{start}{want}{end} but was:\n{start}{got}{end}"
                ))
            };
            let (start, end) = (
                "... (7 identical lines elided)",
                "... (3 identical lines elided)",
            );
            assert_eq!(
                message("  wanted\n", "  actual\n"),
                format!(
                    "{above}expected:\n{start}\n  wanted\n{end}\n but was:\n{start}\n  actual\n{end}"
                )
            );
            // As many as eight that differ are shown.
            assert_eq!(
                message(&lines(20, 28), ""),
                format!(
                    "{above}expected:\n{start}\n{}{end}\n but was:\n{start}\n{end}",
                    lines(20, 28)
                )
            );
            let out = message(&lines(20, 29), "");
            let nine = format!("{}... (1 lines elided)\n{}", lines(20, 24), lines(25, 29));
            assert!(out.contains(&nine), "{out}");
        }
    }

    #[test]
    fn a_line_two_blocks_share_is_counted_once() {
        // One is the start of the other, and every line is like every other.
        let same = |times: usize| "  same\n".repeat(times);
        assert_eq!(
            truncate_header(&format!("\nexpected:\n{} but was:\n{}", same(9), same(11))),
            "\nexpected:\n... (9 identical lines elided)\n \
             but was:\n... (9 identical lines elided)\n  same\n  same"
        );
        // They are alike at their end alone.
        let end: String = (0..9).map(|i| format!("  {i}\n")).collect();
        assert_eq!(
            truncate_header(&format!(
                "\nexpected:\n  wanted\n{end} but was:\n  actual\n{end}"
            )),
            "\nexpected:\n  wanted\n... (9 identical lines elided)\n \
             but was:\n  actual\n... (9 identical lines elided)"
        );
    }

    #[test]
    fn the_lines_of_two_blocks_compared_start_where_they_differ() {
        let block = |other: &str| {
            let same = (0..12).map(|i| format!("    {i},\n")).collect::<String>();
            format!("  [first,\n{same}    {}]", fields(other))
        };
        let out = truncate_header(&format!(
            "\nexpected:\n{}\n but was:\n{}",
            block("wanted"),
            block("actual")
        ));
        for value in ["wanted", "actual"] {
            assert!(out.contains(&format!("\"field20\":\"{value}\"")), "{out}");
        }
        assert_eq!(out.matches("\n    ... (353 identical").count(), 2, "{out}");
        let others: Vec<&str> = out
            .lines()
            .filter(|line| !line.contains("field20"))
            .collect();
        let elided = "... (13 identical lines elided)";
        assert_eq!(others, ["", "expected:", elided, " but was:", elided]);
        // Below the values AssertJ may say how it compared them, not indented as they are.
        let using = "when comparing values using CaseInsensitiveStringComparator";
        let long = format!(
            "\nexpected:\n{}\n but was:\n{}",
            block("wanted"),
            block("actual")
        );
        let short = format!(
            "\nexpected:\n  {}\n but was:\n  {}",
            fields("wanted"),
            fields("actual")
        );
        for message in [&long, &short] {
            let below = truncate_header(&format!("{message}\n{using}"));
            assert_eq!(below, format!("{}\n{using}", truncate_header(message)));
        }
        // However much it says.
        let below: String = (0..100).map(|i| format!("\nline {i}")).collect();
        let out = truncate_header(&format!("{long}{below}"));
        assert!(
            out.ends_with("\nline 3\n... (92 lines elided)\nline 96\nline 97\nline 98\nline 99"),
            "{out}"
        );
        assert!(out.starts_with(&truncate_header(&long)), "{out}");
        // Values of others that are not indented, or not all through, end where the message does.
        for indent in ["", "  "] {
            let plain = |other: &str| {
                let same: String = (0..12).map(|i| format!("{i}\n")).collect();
                format!("{indent}{same}{other}")
            };
            let out = truncate_header(&format!(
                "\nexpected:\n{}\nbut was:\n{}",
                plain("wanted"),
                plain("actual")
            ));
            let elided = "... (12 identical lines elided)";
            assert_eq!(
                out,
                format!("\nexpected:\n{elided}\nwanted\nbut was:\n{elided}\nactual")
            );
        }
        // What stands above them is capped too.
        let above: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let out = truncate_header(&format!("{above}{}", &long[1..]));
        let start = "line 0\nline 1\nline 2\nline 3\nline 4\n... (91 lines elided)\nline 96\nline 97\nline 98\nline 99\nexpected:\n";
        assert!(out.starts_with(start), "{out}");
        assert!(out.ends_with(&truncate_header(&long)[1..]), "{out}");
        // One line under each label, which no lines around it are shared of.
        let out = truncate_header(&format!(
            "\nexpected:\n  {}\n but was:\n  {}",
            fields("wanted"),
            fields("actual")
        ));
        for value in ["wanted", "actual"] {
            assert!(out.contains(&format!("\"field20\":\"{value}\"")), "{out}");
        }
        // Of blocks of different length no line is known to be compared with another.
        let out = truncate_header(&format!(
            "\nexpected:\n  {}\n but was:\n  {}\n  and more",
            fields("wanted"),
            fields("actual")
        ));
        assert!(!out.contains("identical characters"), "{out}");
    }

    #[test]
    fn truncate_root_header_gives_only_the_first_line_the_wider_budget() {
        let s = format!("{}\n{}", "r".repeat(400), "c".repeat(400));
        let out = truncate_root_header(&s);
        let (first, rest) = out.split_once('\n').expect("still two lines");
        assert_eq!(first, "r".repeat(400));
        assert_eq!(rest, format!("{}...", "c".repeat(200)));
    }

    #[test]
    fn truncate_header_short_passes_through() {
        assert_eq!(truncate_header("short"), "short");
    }

    #[test]
    fn truncate_header_exact_200_chars_passes() {
        let s = "a".repeat(200);
        assert_eq!(truncate_header(&s), s);
    }

    #[test]
    fn truncate_header_over_200_chars_truncates_with_ellipsis() {
        let s = "a".repeat(250);
        let out = truncate_header(&s);
        assert_eq!(out.chars().count(), 203); // 200 + "..."
        assert!(out.ends_with("..."));
    }

    #[test]
    fn truncate_header_utf8_multibyte_safe() {
        // 100 4-byte chars = 400 bytes but 100 chars — must not panic
        let s = "日".repeat(100);
        assert_eq!(truncate_header(&s), s);
        let s = "日".repeat(250);
        let out = truncate_header(&s);
        assert_eq!(out.chars().count(), 203);
        assert!(out.ends_with("..."));
    }

    #[test]
    fn truncate_root_header_keeps_a_header_within_budget_whole() {
        let s = format!(
            "AssertionError: expected:<{}> but was:<{}>",
            "x".repeat(200),
            "y".repeat(200)
        );
        assert_eq!(truncate_root_header(&s), s);
    }

    #[test]
    fn truncate_root_header_elides_the_middle_so_the_actual_value_survives() {
        let s = format!(
            "AssertionError: expected:<{}> but was:<actual>",
            "x".repeat(2000)
        );
        let out = truncate_root_header(&s);
        assert!(out.starts_with("AssertionError: expected:<xxx"), "{out}");
        assert!(out.ends_with("> but was:<actual>"), "{out}");
        assert!(out.contains(" ... "), "{out}");
        assert!(out.chars().count() < 700, "{}", out.chars().count());
    }

    #[test]
    fn process_gives_the_root_cause_header_the_wider_budget() {
        let wrapper = format!("java.lang.IllegalStateException: {}", "w".repeat(400));
        let root = format!(
            "Caused by: java.lang.AssertionError: expected:<{}> but was:<b>",
            "a".repeat(250)
        );
        let trace = format!(
            "{wrapper}\n\tat com.example.A.foo(A.java:1)\n{root}\n\tat com.example.B.bar(B.java:2)"
        );
        let out = process(&trace, &pkgs("com.example"), 50).expect("non-empty");
        assert!(out.contains(&root), "root cause cut:\n{out}");
        // A wrapper header is not what the failure is read for: it keeps the cap.
        assert!(!out.contains(&wrapper), "wrapper header uncapped:\n{out}");
    }

    #[test]
    fn process_single_segment_header_is_the_root_cause() {
        let header = format!(
            "org.opentest4j.AssertionFailedError: expected: <{}> but was: <b>",
            "a".repeat(250)
        );
        let out = process(&header, &[], 50).expect("non-empty");
        assert!(out.contains(&header), "{out}");
    }

    #[test]
    fn is_app_frame_no_filter_accepts_everything() {
        assert!(is_application_frame(
            "\tat com.example.A.foo(A.java:1)",
            &[]
        ));
        assert!(is_application_frame(
            "\tat org.springframework.boot.Run(Run.java:1)",
            &[]
        ));
        assert!(is_application_frame("\t... 42 more", &[]));
    }

    #[test]
    fn is_app_frame_with_package_accepts_matching() {
        assert!(is_application_frame(
            "\tat com.example.A.foo(A.java:1)",
            &pkgs("com.example"),
        ));
        assert!(!is_application_frame(
            "\tat org.springframework.boot.Run(Run.java:1)",
            &pkgs("com.example"),
        ));
    }

    #[test]
    fn is_app_frame_rejects_summary_dots() {
        // "\t... 42 more" is a framework artifact, never app
        assert!(!is_application_frame("\t... 42 more", &pkgs("com.example")));
    }

    #[test]
    fn is_app_frame_rejects_empty_or_whitespace() {
        assert!(!is_application_frame("", &pkgs("com.example")));
        assert!(!is_application_frame("   ", &pkgs("com.example")));
    }

    #[test]
    fn is_app_frame_sees_past_module_and_loader_prefixes() {
        let app = pkgs("com.example");
        for frame in [
            "\tat com.example.app/com.example.A.foo(A.java:1)",
            "\tat com.example.app@1.0/com.example.A.foo(A.java:1)",
            "\tat app//com.example.A.foo(A.java:1)",
            "\tat loader/com.example.app@1.0/com.example.A.foo(A.java:1)",
        ] {
            assert!(is_application_frame(frame, &app), "{frame}");
        }
        assert!(!is_application_frame(
            "\tat java.base/java.lang.Thread.run(Thread.java:1583)",
            &app
        ));
        assert!(!is_application_frame(
            "\tat org.example.lib/org.example.Lib.run(Lib.java:1)",
            &app
        ));
    }

    #[test]
    fn is_app_frame_rejects_lambda_proxy_frames() {
        let app = pkgs("com.example");
        for frame in [
            "\tat com.example.FooTest$$Lambda/0x00000000383fd400.accept(Unknown Source)",
            "\tat com.example.FooTest$$Lambda$2721/0x00007f1ef9246b70.accept(Unknown Source)",
            "\tat com.example.FooTest$$Lambda$12/1234567890.accept(Unknown Source)",
            "\tat com.example.app/com.example.FooTest$$Lambda/0x00000000383fd400.run(Unknown Source)",
        ] {
            assert!(!is_application_frame(frame, &app), "{frame}");
        }
        // The synthetic method the proxy calls carries the line: kept.
        assert!(is_application_frame(
            "\tat com.example.FooTest.lambda$deleteRow$0(FooTest.java:110)",
            &app
        ));
    }

    #[test]
    fn lambda_proxy_frame_joins_the_framework_run() {
        // Shape of a real auth trace (2026-10-08, TeamFacadeConcurrentDeleteTeamTest).
        let trace = "java.lang.IllegalStateException: boom
\tat com.example.TeamTest.lambda$deleteRow$0(TeamTest.java:110)
\tat com.example.TeamTest$$Lambda/0x00000000383fd400.accept(Unknown Source)
\tat org.springframework.transaction.support.TransactionTemplate.execute(TransactionTemplate.java:140)
\tat com.example.TeamTest.deleteRow(TeamTest.java:110)";
        let out = process(trace, &pkgs("com.example"), 0).expect("non-empty");
        assert!(!out.contains("$$Lambda"), "{out}");
        assert!(out.contains("... 2 framework frames omitted"), "{out}");
        assert!(
            out.contains("lambda$deleteRow$0(TeamTest.java:110)"),
            "{out}"
        );
        assert!(
            out.contains("TeamTest.deleteRow(TeamTest.java:110)"),
            "{out}"
        );
    }

    #[test]
    fn is_structural_suppressed_top_level() {
        assert!(is_structural_line("\tSuppressed: java.io.IOException"));
        assert!(is_structural_line("Suppressed: foo"));
    }

    #[test]
    fn is_structural_indented_caused_by_only() {
        // Top-level "Caused by:" is a segment boundary, not structural
        assert!(!is_structural_line("Caused by: java.io.IOException"));
        // Indented "Caused by:" inside suppressed is structural
        assert!(is_structural_line("\tCaused by: java.io.IOException"));
        assert!(is_structural_line("  Caused by: nested"));
    }

    #[test]
    fn is_structural_regular_frame_no() {
        assert!(!is_structural_line("\tat com.example.A.foo(A.java:1)"));
        assert!(!is_structural_line(""));
    }

    fn collect_root_cause(frames: &[&str], app_packages: &[String]) -> Vec<String> {
        let frames: Vec<String> = frames.iter().map(|s| s.to_string()).collect();
        let mut out = Vec::new();
        add_frames(
            &mut out,
            "java.lang.Error: boom",
            &frames,
            app_packages,
            Some(DEFAULT_ROOT_CAUSE_APP_FRAMES),
        );
        rendered(out)
    }

    #[test]
    fn root_cause_caps_app_frames_at_ten() {
        let mut frames = Vec::new();
        for i in 0..15 {
            frames.push(format!("\tat com.example.A.m{i}(A.java:{i})"));
        }
        let frame_refs: Vec<&str> = frames.iter().map(|s| s.as_str()).collect();
        let out = collect_root_cause(&frame_refs, &pkgs("com.example"));
        // 10 kept, 5 dropped silently (no "framework" marker because these are app frames)
        assert_eq!(out.len(), 10);
    }

    #[test]
    fn root_cause_no_filter_keeps_all_frames() {
        let mut frames = Vec::new();
        for i in 0..15 {
            frames.push(format!("\tat com.example.A.m{i}(A.java:{i})"));
        }
        let frame_refs: Vec<&str> = frames.iter().map(|s| s.as_str()).collect();
        let out = collect_root_cause(&frame_refs, &[]);
        assert_eq!(out.len(), 15);
    }

    #[test]
    fn root_cause_structural_bypasses_cap() {
        // Structural lines are always preserved, even if we already hit the 10-app cap.
        let mut frames = Vec::new();
        for i in 0..10 {
            frames.push(format!("\tat com.example.A.m{i}(A.java:{i})"));
        }
        frames.push("\tSuppressed: x".to_string());
        frames.push("\tat com.example.Z.zzz(Z.java:99)".to_string()); // 11th app — dropped
        let frame_refs: Vec<&str> = frames.iter().map(|s| s.as_str()).collect();
        let out = collect_root_cause(&frame_refs, &pkgs("com.example"));
        assert_eq!(
            out.len(),
            11,
            "10 app frames + 1 structural, 11th app dropped"
        );
        assert!(out.contains(&"\tSuppressed: x".to_string()));
    }

    #[test]
    fn root_cause_collapses_framework_as_before() {
        let frames = [
            "\tat com.example.A.foo(A.java:1)",
            "\tat org.framework.X(X.java:1)",
            "\tat org.framework.Y(Y.java:2)",
            "\tat com.example.B.bar(B.java:2)",
        ];
        let out = collect_root_cause(&frames, &pkgs("com.example"));
        assert_eq!(
            out,
            vec![
                "\tat com.example.A.foo(A.java:1)",
                "\t... 2 framework frames omitted",
                "\tat com.example.B.bar(B.java:2)",
            ]
        );
    }

    #[test]
    fn process_empty_returns_none() {
        assert!(process("", &pkgs("com.example"), 0).is_none());
        assert!(process("   \n  ", &pkgs("com.example"), 0).is_none());
    }

    #[test]
    fn process_single_segment_no_filter_returns_verbatim() {
        let trace = "java.lang.RuntimeException: boom\n\tat com.example.A.foo(A.java:1)";
        let out = process(trace, &[], 0).unwrap();
        assert_eq!(out, trace);
    }

    #[test]
    fn process_single_segment_collapses_framework() {
        let trace = "java.lang.AssertionError: fail\n\
                     \tat com.example.Test.t(Test.java:5)\n\
                     \tat org.junit.runner.Run(Run.java:1)\n\
                     \tat org.junit.runner.Run(Run.java:2)";
        let out = process(trace, &pkgs("com.example"), 0).unwrap();
        assert_eq!(
            out,
            "java.lang.AssertionError: fail\n\
             \tat com.example.Test.t(Test.java:5)\n\
             \t... 2 framework frames omitted"
        );
    }

    #[test]
    fn process_multi_segment_preserves_root_cause() {
        let trace = "java.lang.RuntimeException: outer\n\
                     \tat org.spring.Foo(Foo.java:1)\n\
                     Caused by: java.io.IOException: middle\n\
                     \tat org.hibernate.Bar(Bar.java:2)\n\
                     Caused by: java.net.ConnectException: inner\n\
                     \tat com.example.DbService.connect(DbService.java:42)";
        let out = process(trace, &pkgs("com.example"), 0).unwrap();
        assert!(out.contains("java.lang.RuntimeException: outer"));
        assert!(out.contains("Caused by: java.io.IOException: middle"));
        assert!(out.contains("Caused by: java.net.ConnectException: inner"));
        assert!(out.contains("\tat com.example.DbService.connect(DbService.java:42)"));
        assert!(out.contains("framework frames omitted"));
    }

    #[test]
    fn keeps_the_top_of_the_stack_of_a_thread_a_timeout_gave_up_on() {
        // `assertTimeoutPreemptively` over an HTTP call that got no answer (2026-12-11, map).
        let trace = "org.opentest4j.AssertionFailedError: execution timed out after 5000 ms\n\
                     \tat org.junit.jupiter.api.Assertions.assertTimeoutPreemptively(Assertions.java:3570)\n\
                     \tat shop.ClientTest.givesUp(ClientTest.java:52)\n\
                     Caused by: org.junit.jupiter.api.timeout.PreemptiveTimeoutUtils$ExecutionTimeoutException: Execution timed out in thread junit-timeout-thread-1\n\
                     \tat java.base/sun.nio.ch.Net.poll(Native Method)\n\
                     \tat java.base/sun.nio.ch.NioSocketImpl.park(NioSocketImpl.java:190)\n\
                     \tat java.base/sun.nio.ch.NioSocketImpl.timedRead(NioSocketImpl.java:279)\n\
                     \tat java.base/sun.nio.ch.NioSocketImpl.implRead(NioSocketImpl.java:302)\n\
                     \tat java.base/sun.nio.ch.NioSocketImpl.read(NioSocketImpl.java:354)\n\
                     \tat java.base/java.net.HttpURLConnection.getResponseCode(HttpURLConnection.java:493)\n\
                     \tat shop.ClientTest.lambda$givesUp$0(ClientTest.java:53)\n\
                     \tat java.base/java.lang.Thread.run(Thread.java:1474)";
        assert_eq!(
            process(trace, &pkgs("shop."), 50).unwrap(),
            "org.opentest4j.AssertionFailedError: execution timed out after 5000 ms\n\
             \t... 1 framework frames omitted\n\
             \tat shop.ClientTest.givesUp(ClientTest.java:52)\n\
             Caused by: org.junit.jupiter.api.timeout.PreemptiveTimeoutUtils$ExecutionTimeoutException: Execution timed out in thread junit-timeout-thread-1\n\
             \tat java.base/sun.nio.ch.Net.poll(Native Method)\n\
             \tat java.base/sun.nio.ch.NioSocketImpl.park(NioSocketImpl.java:190)\n\
             \tat java.base/sun.nio.ch.NioSocketImpl.timedRead(NioSocketImpl.java:279)\n\
             \tat java.base/sun.nio.ch.NioSocketImpl.implRead(NioSocketImpl.java:302)\n\
             \t... 2 framework frames omitted\n\
             \tat shop.ClientTest.lambda$givesUp$0(ClientTest.java:53)\n\
             \t... 1 framework frames omitted"
        );
    }

    #[test]
    fn shows_once_the_frames_of_a_recursion_that_never_ends() {
        let mut trace = String::from("java.lang.StackOverflowError\n");
        trace.push_str("\tat java.base/java.lang.String.valueOf(String.java:4500)\n");
        trace.push_str(&"\tat shop.Tree.depth(Tree.java:32)\n".repeat(1000));
        trace.push_str("\tat shop.TreeTest.measures(TreeTest.java:9)");
        assert_eq!(
            process(&trace, &pkgs("shop."), 50).unwrap(),
            "java.lang.StackOverflowError\n\
             \t... 1 framework frames omitted\n\
             \tat shop.Tree.depth(Tree.java:32)\n\
             \t... the same frame 999 more times\n\
             \tat shop.TreeTest.measures(TreeTest.java:9)"
        );

        // Round through several methods, a library's among them, and cut where the stack ended.
        let round = "\tat shop.Node.visit(Node.java:12)\n\
                     \tat org.lib.Walker.walk(Walker.java:40)\n\
                     \tat org.lib.Walker.each(Walker.java:22)\n\
                     \tat shop.Leaf.accept(Leaf.java:7)\n";
        let trace = format!(
            "java.lang.StackOverflowError\n{}\tat shop.Node.visit(Node.java:12)\n\
             \tat shop.TreeTest.measures(TreeTest.java:9)",
            round.repeat(250)
        );
        assert_eq!(
            process(&trace, &pkgs("shop."), 50).unwrap(),
            "java.lang.StackOverflowError\n\
             \tat shop.Node.visit(Node.java:12)\n\
             \t... 2 framework frames omitted\n\
             \tat shop.Leaf.accept(Leaf.java:7)\n\
             \t... the same 4 frames 249 more times\n\
             \tat shop.Node.visit(Node.java:12)\n\
             \tat shop.TreeTest.measures(TreeTest.java:9)"
        );

        // A method that calls itself once is shown as it is.
        let twice = "java.lang.IllegalStateException: no\n\
                     \tat shop.Tree.depth(Tree.java:32)\n\
                     \tat shop.Tree.depth(Tree.java:32)\n\
                     \tat shop.TreeTest.measures(TreeTest.java:9)";
        assert_eq!(process(twice, &pkgs("shop."), 50).unwrap(), twice);
    }

    #[test]
    fn keeps_the_top_of_the_stack_of_an_interrupted_thread() {
        // `@Timeout` interrupts the thread of the test, and reports what that threw as suppressed.
        let trace = "java.util.concurrent.TimeoutException: waits() timed out after 300 milliseconds\n\
                     \tat java.base/java.util.ArrayList.forEach(ArrayList.java:1612)\n\
                     \tSuppressed: java.lang.InterruptedException: sleep interrupted\n\
                     \t\tat java.base/java.lang.Thread.sleepNanos0(Native Method)\n\
                     \t\tat java.base/java.lang.Thread.sleepNanos(Thread.java:562)\n\
                     \t\tat java.base/java.lang.Thread.sleep(Thread.java:593)\n\
                     \t\tat shop.ATest.waits(ATest.java:94)\n\
                     \t\tat java.base/java.lang.reflect.Method.invoke(Method.java:580)\n\
                     \t\t... 2 more";
        assert_eq!(
            process(trace, &pkgs("shop."), 50).unwrap(),
            "java.util.concurrent.TimeoutException: waits() timed out after 300 milliseconds\n\
             \t... 1 framework frames omitted\n\
             \tSuppressed: java.lang.InterruptedException: sleep interrupted\n\
             \t\tat java.base/java.lang.Thread.sleepNanos0(Native Method)\n\
             \t\tat java.base/java.lang.Thread.sleepNanos(Thread.java:562)\n\
             \t\tat java.base/java.lang.Thread.sleep(Thread.java:593)\n\
             \t\tat shop.ATest.waits(ATest.java:94)\n\
             \t... 2 framework frames omitted"
        );
        // Of a stack without frames there is no top.
        let none = "java.util.concurrent.TimeoutException: no\n\
                    \tSuppressed: java.lang.InterruptedException: sleep interrupted\n\
                    \t\t... 3 more";
        assert_eq!(
            process(none, &pkgs("shop."), 50).unwrap(),
            "java.util.concurrent.TimeoutException: no\n\
             \tSuppressed: java.lang.InterruptedException: sleep interrupted\n\
             \t... 1 framework frames omitted"
        );
        // The frames of any other exception go as before, the one that threw it among them.
        let other = "java.lang.IllegalStateException: no\n\
                     \tat org.lib.Check.state(Check.java:7)\n\
                     \tat shop.ATest.waits(ATest.java:94)";
        assert_eq!(
            process(other, &pkgs("shop."), 50).unwrap(),
            "java.lang.IllegalStateException: no\n\
             \t... 1 framework frames omitted\n\
             \tat shop.ATest.waits(ATest.java:94)"
        );
    }

    #[test]
    fn tells_the_exceptions_of_a_stopped_thread_by_their_type() {
        assert!(names_a_stopped_thread(
            "java.lang.InterruptedException: sleep interrupted"
        ));
        assert!(names_a_stopped_thread("java.lang.InterruptedException"));
        assert!(names_a_stopped_thread(
            "\tSuppressed: java.lang.InterruptedException"
        ));
        // JUnit 5.9 had it in `AssertTimeoutPreemptively`.
        assert!(names_a_stopped_thread(
            "Caused by: org.junit.jupiter.api.AssertTimeoutPreemptively$ExecutionTimeoutException: Execution timed out in thread junit-timeout-thread-1"
        ));
        assert!(!names_a_stopped_thread(
            "java.util.concurrent.TimeoutException: waits() timed out after 300 milliseconds"
        ));
        assert!(!names_a_stopped_thread(
            "java.lang.IllegalStateException: java.lang.InterruptedException"
        ));
    }

    fn collect_collapsed(frames: &[&str], app_packages: &[String]) -> Vec<String> {
        let frames: Vec<String> = frames.iter().map(|s| s.to_string()).collect();
        let mut out = Vec::new();
        add_frames(
            &mut out,
            "java.lang.Error: boom",
            &frames,
            app_packages,
            None,
        );
        rendered(out)
    }

    fn rendered(entries: Vec<Entry>) -> Vec<String> {
        Trace { entries }
            .lines()
            .into_iter()
            .map(|(_, l)| l.into_owned())
            .collect()
    }

    #[test]
    fn collapse_no_filter_keeps_everything() {
        let frames = [
            "\tat org.framework.Foo(Foo.java:1)",
            "\tat com.example.A.foo(A.java:1)",
            "\tat org.framework.Bar(Bar.java:2)",
        ];
        let out = collect_collapsed(&frames, &[]);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn collapse_all_framework_yields_single_summary() {
        let frames = [
            "\tat org.framework.Foo(Foo.java:1)",
            "\tat org.framework.Bar(Bar.java:2)",
            "\tat org.framework.Baz(Baz.java:3)",
        ];
        let out = collect_collapsed(&frames, &pkgs("com.example"));
        assert_eq!(out, vec!["\t... 3 framework frames omitted"]);
    }

    #[test]
    fn collapse_alternating_produces_multiple_summaries() {
        let frames = [
            "\tat org.framework.Foo(Foo.java:1)",
            "\tat com.example.A.one(A.java:10)",
            "\tat org.framework.Bar(Bar.java:2)",
            "\tat org.framework.Baz(Baz.java:3)",
            "\tat com.example.B.two(B.java:20)",
        ];
        let out = collect_collapsed(&frames, &pkgs("com.example"));
        assert_eq!(
            out,
            vec![
                "\t... 1 framework frames omitted",
                "\tat com.example.A.one(A.java:10)",
                "\t... 2 framework frames omitted",
                "\tat com.example.B.two(B.java:20)",
            ]
        );
    }

    #[test]
    fn collapse_preserves_structural_inline() {
        let frames = [
            "\tat org.framework.Foo(Foo.java:1)",
            "\tSuppressed: java.io.IOException",
            "\t\tat org.framework.Bar(Bar.java:2)",
            "\t\tCaused by: java.lang.Error: nested",
        ];
        let out = collect_collapsed(&frames, &pkgs("com.example"));
        assert_eq!(
            out,
            vec![
                "\t... 1 framework frames omitted",
                "\tSuppressed: java.io.IOException",
                "\t... 1 framework frames omitted",
                "\t\tCaused by: java.lang.Error: nested",
            ]
        );
    }

    #[test]
    fn hard_cap_single_segment_simple_truncate() {
        // Non-app frames collapse to one marker, so a 21-line input produces
        // a 2-line out. Verify cap-not-triggered behavior first.
        let mut trace = String::from("java.lang.RuntimeException: boom");
        for i in 0..20 {
            trace.push_str(&format!("\n\tat com.example.A.m{i}(A.java:{i})"));
        }
        // With app_package=&pkgs("com.example"), all frames are app frames.
        // out = [header, 20 app frames]. With cap=5, out.len()=21 > 5 →
        // straight-truncate to 5.
        let out = process(&trace, &pkgs("com.example"), 5).unwrap();
        assert_eq!(out.lines().count(), 5);
    }

    #[test]
    fn hard_cap_multi_segment_preserves_root_cause() {
        // Two segments, each with enough app frames that even after
        // framework-frame collapsing, the total pushed lines exceeds the cap
        // AND the root-cause header sits at/beyond (max_lines - 1), forcing
        // the synthetic "... (intermediate frames truncated)" layout.
        let trace = "java.lang.RuntimeException: outer\n\
                     \tat com.example.A.foo(A.java:1)\n\
                     \tat com.example.A.bar(A.java:2)\n\
                     \tat com.example.A.baz(A.java:3)\n\
                     \tat com.example.A.qux(A.java:4)\n\
                     Caused by: java.io.IOException: real cause\n\
                     \tat com.example.DbService.connect(Db.java:88)\n\
                     \tat com.example.DbService.prepare(Db.java:91)\n\
                     \tat com.example.DbService.execute(Db.java:94)";
        // out from process(): [top_header, 4 app frames, root_header, 3 app frames]
        // out.len() = 9. With max_lines = 5, root_idx = 5, 5 >= 5-1=4 → synthetic.
        let out = process(trace, &pkgs("com.example"), 5).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines.len(),
            5,
            "must fit exactly in max_lines=5, got: {out}"
        );
        assert_eq!(lines[0], "java.lang.RuntimeException: outer");
        assert_eq!(lines[1], "\t... (intermediate frames truncated)");
        assert_eq!(lines[2], "Caused by: java.io.IOException: real cause");
        assert!(
            lines[3].contains("com.example.DbService"),
            "first root frame must survive; got line 3: {:?}",
            lines[3]
        );
    }

    #[test]
    fn hard_cap_multi_segment_root_within_limit_straight_truncate() {
        // Root cause header at line 3 of output, cap at 10 → straight truncate.
        let trace = "java.lang.RuntimeException: outer\n\
                     \tat com.example.A.foo(A.java:1)\n\
                     Caused by: java.io.IOException: inner\n\
                     \tat com.example.B.bar(B.java:1)\n\
                     \tat com.example.B.baz(B.java:2)\n\
                     \tat com.example.B.qux(B.java:3)\n\
                     \tat com.example.B.quux(B.java:4)\n\
                     \tat com.example.B.corge(B.java:5)";
        let out = process(trace, &pkgs("com.example"), 6).unwrap();
        assert_eq!(out.lines().count(), 6);
    }

    /// A root message of ten lines, as ArchUnit or AssertJ print one.
    fn ten_line_root(header: &str) -> String {
        let mut s = String::from(header);
        for i in 1..10 {
            s.push_str(&format!("\n  - violation {i}"));
        }
        s
    }

    #[test]
    fn hard_cap_counts_the_lines_of_a_multi_line_root_message() {
        // The cap counted `out` entries, and a multi-line root message is one
        // entry: 10 message lines + 20 frames rendered 24 lines under a cap
        // of 15.
        let mut trace = ten_line_root("java.lang.AssertionError: rules broken");
        for i in 0..20 {
            trace.push_str(&format!("\n\tat com.example.A.m{i}(A.java:{i})"));
        }
        let out = process(&trace, &pkgs("com.example"), 15).unwrap();
        assert_eq!(out.lines().count(), 15, "{out}");
        assert!(out.contains("  - violation 9"), "{out}");
    }

    #[test]
    fn hard_cap_synthetic_layout_counts_the_root_message_lines() {
        let mut trace = String::from("java.lang.RuntimeException: outer");
        for i in 0..20 {
            trace.push_str(&format!("\n\tat com.example.A.m{i}(A.java:{i})"));
        }
        trace.push('\n');
        trace.push_str(&ten_line_root("Caused by: java.lang.AssertionError: rules"));
        for i in 0..20 {
            trace.push_str(&format!("\n\tat com.example.B.m{i}(B.java:{i})"));
        }
        let out = process(&trace, &pkgs("com.example"), 15).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 15, "{out}");
        assert_eq!(lines[1], "\t... (intermediate frames truncated)");
        assert_eq!(lines[11], "  - violation 9");
        assert!(lines[12].contains("com.example.B.m0"), "{out}");
    }

    #[test]
    fn process_real_world_spring_fixture() {
        let trace = include_str!("../../../tests/fixtures/java/stack-traces/multi-caused-by.txt");
        let out = process(trace, &pkgs("com.example"), 50).unwrap();
        assert!(out.contains("Caused by: org.springframework.beans.factory.BeanCreationException"));
        assert!(out.contains("Caused by: org.hibernate.HibernateException"));
        assert!(out.contains("com.example.DbIntegrationIT.shouldConnect"));
        assert!(out.contains("framework frames omitted"));
    }
}
