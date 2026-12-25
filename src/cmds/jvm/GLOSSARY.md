# JVM filters (Maven)

The language of rtk's Maven filter: what a build printed, what rtk makes of it,
and what the agent is shown instead. Fork-only file; upstream has no
counterpart.

## Language

### The run

**Test run**:
The part of a Maven build in which Surefire or Failsafe executed tests: from
the `T E S T S` banner to the `Results:` totals.
_Avoid_: test phase, test output

**Test run outcome**:
What the stdout reported about a test run: the totals per test plugin, the
failures it printed, and whether it passed.
_Avoid_: summary, text summary

**Delegated output**:
A build rendered by a filter other than the test filter because it produced
no test result: it failed before its tests, its fork crashed, or Maven died
before the reactor started. Never treated as a test run.
_Avoid_: fallback output, compile fallback

**Mojo failure after green tests**:
A build whose test run passed and which then failed in a later plugin
execution (an `exec` step, a packager). Shown per plugin, the test run with
its own outcome.

### Reports

**Report**:
One `TEST-<class>.xml` file Surefire or Failsafe wrote for a test class.
_Avoid_: XML, surefire XML

**Report scope**:
Which reports belong to the run being rendered: those written while it ran,
for the classes it announced.
_Avoid_: time gate (that is only half of it)

**Enrichment**:
Adding what this run's reports know and the stdout does not — the full
failure with its captured output, the per-class breakdown — to a test run's
render.
_Avoid_: XML merge, decoration

**Run context**:
What rendering a test run needs from outside its output: the application
packages and where and since when to look for its reports.

**Application packages**:
The Java packages that are the project's own code, as opposed to framework
code, used to tell application stack frames from framework ones.
_Avoid_: groupId (only one of its sources)

**Compacted trace**:
A failure's stack trace after `stack_trace::process`: framework frames
collapsed, wrapper messages dropped, the root cause kept. Every line is
tagged with its part — the top header, a cause, a message line, a frame, or
a marker for what was dropped — so the renderer reads the parts, never the
rendered text.
_Avoid_: processed trace, trace string

**Label**:
The `Type: message` line of a failing test, under its name and what it
printed, built from the report's `type` and `message` attributes. The compacted trace's top header
usually repeats it and is then not rendered.
_Avoid_: kind label (that is the function's name)

**Digest**:
The per-class report of a test run, one line per class, written beside the
tee log instead of inline when it does not fit.
_Avoid_: classes log, class report
