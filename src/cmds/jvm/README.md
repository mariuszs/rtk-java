# JVM Ecosystem (Maven, Gradle)

> Part of [`src/cmds/`](../README.md) — see also [docs/contributing/TECHNICAL.md](../../../docs/contributing/TECHNICAL.md)

## Specifics

- **mvn_cmd.rs** handles Maven (`mvn`), Maven Wrapper (`mvnw`), and Maven Daemon (`mvnd`) commands
- **mvn_cmd/test_run.rs** is the test run: the stdout parser, which returns a typed outcome rather than text, the Surefire/Failsafe enrichment and the failure render. Both test runners enter through `render_test_run`; the terms are in [GLOSSARY.md](GLOSSARY.md)
- `rtk mvn`: auto-detects `mvnw` wrapper in project root; falls back to system `mvn`
- `rtk mvnd`: always invokes the Maven Daemon (`mvnd`) — the wrapper is bypassed because `mvnd` is a separate long-lived JVM daemon; metrics are tracked as `mvnd <goal>` in `rtk gain` so mvn/mvnd savings stay separate
- `mvn test` uses a state-machine parser (Preamble → Testing → Summary → Done) for 97-99%+ savings on real-world output
- `mvn verify` shares the same state-machine filter as `test`; surefire's and failsafe's totals are rendered apart, each under its own `[INFO] --- plugin ---` marker line (under `-q`, with no markers, they fall back to one summed line). This is the canonical goal that produces `target/failsafe-reports/` (integration tests), so XML enrichment surfaces both unit- and integration-test failures
- `mvn compile` uses line filtering to strip `[INFO]` noise, download progress, JVM/native-access warnings, and plugin chatter (jOOQ codegen, Liquibase, npm/React builds, typescript-generator). Also routes `process-classes` and `test-compile` through the same filter (same noise profile)
- `mvn checkstyle:check` (aliased as `checkstyle`) compacts violation lines to `path:line:col [Rule] message`, strips mvn startup noise and Help-link boilerplate, keeps `N Checkstyle violations` summary and BUILD SUCCESS/FAILURE
- `mvn dependency:tree` strips "omitted for duplicate" lines and download noise, and keeps every transitive line verbatim, `(version managed from …)` annotations included — it never collapses a branch into an invented `(N transitive)` count
- `mvn clean` collapses to one line `mvn clean: deleted <path> (time)`; multi-module builds report `deleted N targets` (goal chains like `mvn clean verify` are handled by the multi-goal filter below)
- **Single-goal routing** (`dispatch` → `route_goal`): `test`, `verify`, and the lifecycle goals that run the test phase (`integration-test`, `package`, `install`, `deploy`) route to the shared surefire/failsafe state-machine filter (+ XML enrichment), each running its OWN goal name (not `verify`); `clean`, compile-likes, `checkstyle`/`checkstyle:check`, and `dependency:tree` route to their dedicated filters; any other goal (e.g. `spring-boot:run`, `quarkus:dev`) streams via unfiltered `cmd.status()` passthrough — safe for long-running goals. For every filtered single-goal route, `-q`/`--quiet` is stripped (via `filtered_goal_args`) so rtk receives full output and does the compression itself — the same "smart quiet" as multi-goal; the Passthrough route keeps `-q` since it streams raw. _Future: a thin lifecycle-tail keep-rule (`Building jar`, `Installing … to ~/.m2`, `Uploading …` + artifact path) could surface package/install/deploy signal the test filter currently drops — preferred over porting upstream's `filter_package`, which lacks XML enrichment._
- **Multi-goal chains** (≥2 goals, e.g. `mvn clean test-compile checkstyle:check`, `mvn clean verify`, `mvn clean install`): a signal-aware filter splits output by Maven plugin boundary markers, runs each segment group through its matching single-goal filter, and always preserves the BUILD signal — all `[ERROR]` lines, `BUILD SUCCESS`/`BUILD FAILURE` + `Total time`, per-module test counts, checkstyle violation counts, and (on failure) the Reactor Summary failing module. `-q`/`--quiet` is automatically stripped in multi-goal mode so rtk receives full output and does the compression itself. When the chain includes `test`/`verify`/`install`, surefire/failsafe XML enrichment applies exactly as for single-goal `verify`.
- **0 goals** (e.g. `mvn -version`, `mvn --help`): unfiltered passthrough
- **gradlew_cmd.rs** handles Gradle Wrapper (`gradlew`) command output

## Output enrichment from Surefire/Failsafe XML reports

When `mvn test` (or verify/integration-test) reports failures, rtk reads
`target/surefire-reports/TEST-*.xml` and `target/failsafe-reports/*.xml`
**after** the build finishes and appends a structured Failures section
with:

- Full stack trace per failure, with framework frames collapsed and the
  root-cause segment preserved (up to 50 lines per trace). Two values an
  assertion compares, too long to be shown whole, start 40 characters before
  they differ (`expected: ... (353 identical characters elided) …`).
- Captured stdout + stderr from failing tests only, capped at 2000 chars
  per test and 10000 chars total. It stands above the failure's message and
  trace: a report is read from its end.
- File counters in the footer: `(reports: N surefire, M failsafe, K stale files skipped)`.

Only a test run is enriched. Delegated output — a build that failed before
its tests, a crashed fork, a Maven that died before the reactor, a parallel
`mvnd` reactor rendered raw — is left as its filter rendered it: no report
lookup, no footer, no "no XML reports" warning. A build whose tests passed
and which then failed in a later mojo is rendered per plugin, its test part
enriched like a passing run's (classes inline under the totals), before the
failing mojo.

### Application-package detection

rtk classifies stack frames as *application* vs *framework* by comparing
frame class names against the Java `groupId` from `pom.xml`:

1. `<project>/<groupId>` from the pom.xml in the current working directory.
2. Fallback: `<project>/<parent>/<groupId>`.
3. Otherwise: no filtering — full stack traces are preserved.

### Where reports are looked for

`target/` of the working directory and of its direct child modules, plus the
directory a failing plugin names (`See <dir> for the individual test
results.`), which covers a module nested deeper (`-pl tools/plugin`).

### Scoped report reads

Only this run's XML reports are parsed (`ReportScope`):

- **Time window** — `started_at` (captured just before `mvn` executes) up
  to the child's exit. Keeps out a previous run's files and anything a
  concurrent build writes after this one finished.
- **Announced classes** — when stdout carries `[INFO] Running <class>`
  lines, only `TEST-<class>.xml` for those classes counts. Keeps out a
  concurrent `-pl other-module` build in the same checkout (IDE, second
  agent), whose fresh reports otherwise pass the time window. Without
  `Running` lines (`-q`) the window is the only gate; if the announced names
  are all unqualified (`usePhrasedClassNameInRunning`) and match no report,
  the read falls back to the window rather than lose every report. Qualified
  names that match nothing (a crashed fork) keep the class scope.

### Red-flag heuristic for "0 tests"

If the summary says `no tests run` but surefire reports are empty or
absent, rtk emits a diagnostic instead of the silent summary:

```
[WARNING] No tests were executed! (surefire detected no tests — check pom.xml)
[INFO] BUILD SUCCESS
```

Tests skipped on request (`-DskipTests`, `-Dmaven.test.skip`) render as
Surefire's own `[INFO] Tests are skipped.` and the verdict.

### Bypass

For the rare cases where you need the full raw Maven output:

```bash
rtk bypass mvn test
```

### Integrity-check whitelist

`Commands::Aws`, `Commands::Psql`, `Commands::Wc`, `Commands::Mypy`, `Commands::Gradlew`, `Commands::Mvn`, and `Commands::Mvnd` are included in `is_operational_command` in `src/lib.rs` because hook rewrites invoke them as RTK subcommands. The whitelist is intentionally opt-in: a newly added rewritten command must be listed or it will not receive the runtime SHA-256 hook-integrity check.
