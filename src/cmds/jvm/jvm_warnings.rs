//! Bare-text warnings the JVM prints on every launch, with no Maven
//! `[INFO]`/`[WARNING]` tag: never a diagnosis, and appended verbatim even to
//! a clean `BUILD SUCCESS` because stderr follows stdout.
//!
//! Two lists, because the two surfaces drop different sets. Maven's own
//! output drops both ([`is_jvm_launch_warning`]); a failing test's captured
//! output drops only the runtime list ([`is_jvm_runtime_noise`]).

/// JVM warning lines emitted by Java 24+ (restricted methods, native access,
/// terminally-deprecated Unsafe). These have NO `[INFO]/[ERROR]/[WARNING]`
/// prefix — Maven wrappers surface them as bare text. They are always noise
/// for our purposes.
const JVM_STARTUP_WARNING_PREFIXES: &[&str] = &[
    "WARNING: A restricted method",
    "WARNING: java.lang.System::",
    "WARNING: sun.misc.Unsafe",
    "WARNING: Use --enable-native-access",
    "WARNING: Restricted methods will be blocked",
    "WARNING: A terminally deprecated",
    "WARNING: Please consider reporting",
];

/// Bare-text JVM runtime warnings that a forked test JVM (or Maven 4's own
/// process) writes to stderr on every run: byte-buddy/Mockito dynamic-agent
/// self-attach banners, JDK dynamic-agent-loading deprecation hints, and
/// Maven 4 final-field-mutation warnings. No `[INFO]/[ERROR]` prefix, never
/// actionable — and because stderr is concatenated after stdout they get
/// appended verbatim even to otherwise-clean `BUILD SUCCESS` output.
/// Matched by prefix on the already-trimmed line.
const JVM_RUNTIME_NOISE_PREFIXES: &[&str] = &[
    "WARNING: A Java agent has been loaded dynamically",
    "WARNING: If a serviceability tool is",
    "WARNING: Dynamic loading of agents will be disallowed",
    "WARNING: Final field ",
    "WARNING: Use --enable-final-field-mutation",
    "WARNING: Mutating final fields will be blocked",
    "Mockito is currently self-attaching",
    "OpenJDK 64-Bit Server VM warning",
];

/// The runtime list alone: what a failing test's captured output drops.
pub(crate) fn is_jvm_runtime_noise(line: &str) -> bool {
    let t = line.trim_start();
    JVM_RUNTIME_NOISE_PREFIXES.iter().any(|p| t.starts_with(p))
}

/// Either list: what the mvn stdout filters drop from Maven's own output.
pub(crate) fn is_jvm_launch_warning(line: &str) -> bool {
    let t = line.trim_start();
    JVM_STARTUP_WARNING_PREFIXES
        .iter()
        .any(|p| t.starts_with(p))
        || is_jvm_runtime_noise(t)
}
