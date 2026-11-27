//! Opt-in diagnostics and overlay trace control.
use std::{
    io::Write,
    sync::atomic::{AtomicU8, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// CLI flag that enables both the developer diagnostics panel and overlay trace logging.
pub const DEV_FLAG: &str = "--dev";
/// Environment variable (`1`) that enables both the developer diagnostics panel and overlay trace logging.
pub const DEV_ENV: &str = "DITOVR_DEV";
/// Environment variable (`1`) that enables overlay trace logging only (keeps dev panel off).
pub const OVERLAY_TRACE_ENV: &str = "DITOVR_OVERLAY_TRACE";

/// Startup diagnostic flags resolved once from process arguments and environment variables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiagnosticFlags {
    pub dev_panel: bool,
    pub overlay_trace: bool,
}

const STATE_UNINIT: u8 = 0;
const STATE_DISABLED: u8 = 1;
const STATE_ENABLED: u8 = 2;

struct TraceState(AtomicU8);

impl TraceState {
    const fn new() -> Self {
        Self(AtomicU8::new(STATE_UNINIT))
    }

    fn set(&self, enabled: bool) {
        self.0.store(
            if enabled {
                STATE_ENABLED
            } else {
                STATE_DISABLED
            },
            Ordering::Release,
        );
    }

    fn init_from_startup_with<S: AsRef<str>>(
        &self,
        args: impl IntoIterator<Item = S>,
        dev_env: Option<&str>,
        overlay_trace_env: Option<&str>,
    ) -> DiagnosticFlags {
        let flags = resolve_flags(args, dev_env, overlay_trace_env);
        // Startup CLI/env resolution is authoritative even if a fallback reader ran earlier.
        self.set(flags.overlay_trace);
        flags
    }

    fn get_or_init(&self, fallback: impl FnOnce() -> bool) -> bool {
        match self.0.load(Ordering::Acquire) {
            STATE_ENABLED => true,
            STATE_DISABLED => false,
            _ => {
                let enabled = fallback();
                let target = if enabled {
                    STATE_ENABLED
                } else {
                    STATE_DISABLED
                };
                match self.0.compare_exchange(
                    STATE_UNINIT,
                    target,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => enabled,
                    Err(actual) => actual == STATE_ENABLED,
                }
            }
        }
    }
}

static STATE: TraceState = TraceState::new();

/// Resolve developer panel and overlay trace flags from startup arguments and environment variables.
///
/// Rules:
/// - `--dev` or `DITOVR_DEV=1` enables both `dev_panel` and `overlay_trace`.
/// - `DITOVR_OVERLAY_TRACE=1` enables `overlay_trace` only (`dev_panel` stays `false`).
pub fn resolve_flags<S: AsRef<str>>(
    args: impl IntoIterator<Item = S>,
    dev_env: Option<&str>,
    overlay_trace_env: Option<&str>,
) -> DiagnosticFlags {
    let dev_arg = args.into_iter().any(|arg| arg.as_ref() == DEV_FLAG);
    let dev_panel = dev_arg || dev_env == Some("1");
    let overlay_trace = dev_panel || overlay_trace_env == Some("1");
    DiagnosticFlags {
        dev_panel,
        overlay_trace,
    }
}

fn read_process_env() -> (Option<String>, Option<String>) {
    (
        std::env::var(DEV_ENV).ok(),
        std::env::var(OVERLAY_TRACE_ENV).ok(),
    )
}

fn read_fallback_enabled() -> bool {
    let (dev_env, trace_env) = read_process_env();
    // Inspect process args too so `--dev` still enables tracing even if a caller
    // triggers `init()` or `enabled()` before calling `init_from_startup()`.
    resolve_flags(
        std::env::args().skip(1),
        dev_env.as_deref(),
        trace_env.as_deref(),
    )
    .overlay_trace
}

/// Capture startup CLI flags and environment at process launch, authoritatively setting the overlay trace state.
pub fn init_from_startup<S: AsRef<str>>(args: impl IntoIterator<Item = S>) -> DiagnosticFlags {
    let (dev_env, trace_env) = read_process_env();
    STATE.init_from_startup_with(args, dev_env.as_deref(), trace_env.as_deref())
}

/// Capture startup arguments and environment if not already initialized by the host process.
pub fn init() {
    let _ = STATE.get_or_init(read_fallback_enabled);
}

pub fn enabled() -> bool {
    STATE.get_or_init(read_fallback_enabled)
}

fn startup_message(flags: DiagnosticFlags) -> String {
    format!(
        "enabled dev_panel={} overlay_trace={}",
        flags.dev_panel, flags.overlay_trace
    )
}

/// Emit a single `[overlay-trace ...]` startup confirmation line to stderr when tracing is active.
pub fn log_startup(flags: DiagnosticFlags) {
    if enabled() {
        let _ = write(true, &mut std::io::stderr().lock(), || {
            startup_message(flags)
        });
    }
}

fn write(
    enabled: bool,
    out: &mut impl Write,
    message: impl FnOnce() -> String,
) -> std::io::Result<()> {
    if enabled {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        writeln!(out, "[overlay-trace {millis}] {}", message())?;
    }
    Ok(())
}

pub(crate) fn log(message: impl FnOnce() -> String) {
    if enabled() {
        let _ = write(true, &mut std::io::stderr().lock(), message);
    }
}

pub(super) fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

pub(super) fn elapsed(start: Option<Instant>) -> u128 {
    start.map_or(0, |time| time.elapsed().as_micros())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_trace_writes_nothing_and_does_not_evaluate_message() {
        let mut output = Vec::new();
        super::write(false, &mut output, || {
            panic!("disabled trace evaluated message")
        })
        .unwrap();
        assert!(output.is_empty());
    }

    #[test]
    fn resolve_flags_handles_normal_dev_arg_dev_env_and_trace_env_independently() {
        assert_eq!(
            resolve_flags(std::iter::empty::<&str>(), None, None),
            DiagnosticFlags {
                dev_panel: false,
                overlay_trace: false,
            }
        );
        assert_eq!(
            resolve_flags(["--setup", "--normal"], Some("0"), Some("0")),
            DiagnosticFlags {
                dev_panel: false,
                overlay_trace: false,
            }
        );
        assert_eq!(
            resolve_flags(["--dev"], None, None),
            DiagnosticFlags {
                dev_panel: true,
                overlay_trace: true,
            }
        );
        assert_eq!(
            resolve_flags(std::iter::empty::<&str>(), Some("1"), None),
            DiagnosticFlags {
                dev_panel: true,
                overlay_trace: true,
            }
        );
        assert_eq!(
            resolve_flags(std::iter::empty::<&str>(), None, Some("1")),
            DiagnosticFlags {
                dev_panel: false,
                overlay_trace: true,
            }
        );
        assert_eq!(
            resolve_flags(["--debug"], None, Some("1")),
            DiagnosticFlags {
                dev_panel: false,
                overlay_trace: true,
            }
        );
        assert_eq!(
            resolve_flags(["--dev"], Some("0"), Some("0")),
            DiagnosticFlags {
                dev_panel: true,
                overlay_trace: true,
            }
        );
    }

    #[test]
    fn startup_dev_flag_and_dev_env_enable_trace_before_and_after_fallback_init() {
        // Case 1: Normal startup order (init_from_startup before OverlayService's init()).
        let state = TraceState::new();
        let flags = state.init_from_startup_with(["--dev"], None, None);
        assert_eq!(
            flags,
            DiagnosticFlags {
                dev_panel: true,
                overlay_trace: true,
            }
        );
        assert!(state.get_or_init(|| false));
        let mut output = Vec::new();
        super::write(state.get_or_init(|| false), &mut output, || {
            startup_message(flags)
        })
        .unwrap();
        let line = String::from_utf8(output).unwrap();
        assert!(line.starts_with("[overlay-trace "));
        assert!(line.contains("enabled dev_panel=true overlay_trace=true"));

        // Case 2: Even if a fallback init/read ran first and observed false,
        // startup initialization with `--dev` still authoritatively enables tracing.
        let late = TraceState::new();
        assert!(!late.get_or_init(|| false));
        let late_flags = late.init_from_startup_with(["--dev"], None, None);
        assert!(late_flags.overlay_trace);
        assert!(late.get_or_init(|| false));

        // Case 3: DITOVR_DEV=1 enables both dev panel and overlay trace.
        let env_state = TraceState::new();
        let env_flags =
            env_state.init_from_startup_with(std::iter::empty::<&str>(), Some("1"), None);
        assert_eq!(
            env_flags,
            DiagnosticFlags {
                dev_panel: true,
                overlay_trace: true,
            }
        );
        assert!(env_state.get_or_init(|| false));

        // Case 4: DITOVR_OVERLAY_TRACE=1 enables trace only and keeps dev_panel off.
        let trace_only = TraceState::new();
        let trace_flags =
            trace_only.init_from_startup_with(std::iter::empty::<&str>(), None, Some("1"));
        assert_eq!(
            trace_flags,
            DiagnosticFlags {
                dev_panel: false,
                overlay_trace: true,
            }
        );
        assert!(trace_only.get_or_init(|| false));

        // Case 5: Normal startup leaves trace disabled and writes nothing.
        let normal = TraceState::new();
        let normal_flags = normal.init_from_startup_with(std::iter::empty::<&str>(), None, None);
        assert_eq!(normal_flags, DiagnosticFlags::default());
        assert!(!normal.get_or_init(|| true));
        let mut empty = Vec::new();
        super::write(normal.get_or_init(|| true), &mut empty, || {
            startup_message(normal_flags)
        })
        .unwrap();
        assert!(empty.is_empty());
    }
}
