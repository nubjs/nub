//! Output-verbosity flags for the install family, forwarded to the embedded
//! engine's existing text-mode renderers.
//!
//! nub dispatches the engine's command impls directly and never runs aube's
//! `async_main`, so the reporter/verbosity setup `async_main` performs (force
//! the progress UI to text, retune the log level, install the silent-stderr
//! redirect) does not happen for nub — leaving no way to quiet `nub install`.
//! This module mirrors that setup for the spellings real pnpm accepts:
//! `--reporter <default|append-only|silent>`, `--silent`/`-s`, and
//! `--loglevel <level>`. Each maps onto the engine's own switch — there are no
//! nub-specific output knobs.
//!
//! Mapping (mirrors `vendor/aube/crates/aube/src/startup.rs`):
//! - silent (`--silent`/`-s`, `--reporter=silent`, `--loglevel silent`) →
//!   progress to text + engine logs off + [`aube::silence_own_output`] (skips
//!   the install summary; redirects fd 2 on Unix). Matches `pnpm --silent`:
//!   nothing on stderr but fatal errors.
//! - `--reporter=append-only` → progress to text (the engine drops its
//!   progress object; the dependency summary still prints).
//! - `--loglevel <error|warn|info|debug>` → retune the engine log level
//!   (`error` hides warnings; `info`/`debug` surface more). `debug` also
//!   forces text so logs don't collide with the progress display.

use std::sync::OnceLock;

use super::log;
use super::publish_family::Parsed;

/// The output options written ahead of the command (`nub --loglevel=error add
/// foo`), which one behind it overrides. `--silent` is kept as the reporter it is
/// an alias of, so that `--reporter` overrides it too.
static AHEAD: OnceLock<OutputFlags> = OnceLock::new();

/// The options of the command that is running.
static IN_EFFECT: OnceLock<OutputFlags> = OnceLock::new();

/// [`OutputFlags::words`] of the running command.
pub fn in_effect() -> Option<String> {
    IN_EFFECT.get()?.words()
}

fn ahead() -> OutputFlags {
    AHEAD.get().copied().unwrap_or_default()
}

// Parses them as a command with these options does, so that both places accept the
// same values.
super::publish_family::verb_cli! {
    AheadCli, "nub", {
        #[usage(flatten)]
        output: OutputFlags,
    }
}

/// Records the output options of `words`, which stand ahead of the command. `Err` is
/// the exit code of a usage error, already printed.
pub fn set_ahead(silent: bool, words: &[String]) -> Result<(), i32> {
    let mut output = match AheadCli::parse_argv("nub", words) {
        Parsed::Ok(cli) => cli.output,
        Parsed::Exit(code) => return Err(code),
    };
    if silent {
        output.reporter.get_or_insert(Reporter::Silent);
    }
    let _ = AHEAD.set(output);
    Ok(())
}

/// pnpm's reporters: the one list for every command with a `--reporter`, `run`
/// included.
// Variant names kebab-case into the accepted words, which is what makes
// `AppendOnly` spell `append-only` without a rename attribute.
#[derive(Copy, Clone, Debug, PartialEq, Eq, usage_rs::ValueEnum)]
pub enum Reporter {
    /// The default progress display.
    Default,
    /// Plain, append-only output (no progress object).
    AppendOnly,
    /// Suppress all non-error output.
    Silent,
    /// One JSON object per line. `run` alone writes it.
    Ndjson,
}

/// `--loglevel` values nub accepts, mirroring pnpm's documented set (`debug`,
/// `info`, `warn`, `error`) plus `silent` (what `--silent` resolves to).
#[derive(Copy, Clone, Debug, PartialEq, Eq, usage_rs::ValueEnum)]
pub enum LogLevel {
    Silent,
    Error,
    Warn,
    Info,
    Debug,
}

// The forwarded output flags, flattened into the install/ci surfaces and the
// engine-verb globals (and embedded in the install/ci flag structs).
// Default = no override (the engine's normal output). Spellings mirror pnpm's;
// each field's `///` doc is its `--help` text. (Plain `//` on the struct: a
// rustdoc comment here would clobber the flattened command's about-text.)
#[derive(Debug, Default, Clone, Copy, usage_rs::Args)]
pub struct OutputFlags {
    /// Output format: `default`, `append-only`, or `silent`. `nub run` has `ndjson`
    /// too.
    // Refused rather than ignored: whatever asks for JSON would be given text.
    #[usage(
        long,
        value_name = "NAME",
        value_enum,
        hide_possible_values,
        validate = "value != 'ndjson'",
        validate_error = "`nub run` is the only command that writes its log as JSON"
    )]
    pub reporter: Option<Reporter>,

    /// Suppress all output except errors (alias for `--reporter=silent`).
    #[usage(short = 's', long)]
    pub silent: bool,

    /// Log level: logs at or above this level are shown. One of `debug`,
    /// `info`, `warn`, `error`, `silent`.
    #[usage(long, value_name = "LEVEL", value_enum)]
    pub loglevel: Option<LogLevel>,
}

impl OutputFlags {
    /// The reporter in effect: the command's, else the one ahead of it.
    fn eff_reporter(&self) -> Option<Reporter> {
        self.reporter.or(ahead().reporter)
    }

    /// The log level in effect: the command's, else the one ahead of it.
    fn eff_loglevel(&self) -> Option<LogLevel> {
        self.loglevel.or(ahead().loglevel)
    }

    /// True when any spelling resolves to full silence (`pnpm --silent`),
    /// including the pre-verb global forms (`nub --silent <verb>`,
    /// `nub --reporter=silent <verb>`). Public so command impls that print
    /// their own (non-engine) summary — e.g. `import` — can suppress it.
    pub fn is_silent(&self) -> bool {
        self.silent
            || self.eff_reporter() == Some(Reporter::Silent)
            || self.eff_loglevel() == Some(LogLevel::Silent)
    }

    /// True at `--loglevel debug`, in either position. nub's own install report
    /// reads this to expand its materialization digest into per-package detail;
    /// the engine's tracing filter is the separate concern `engine_level`
    /// handles.
    pub fn is_debug(&self) -> bool {
        !self.is_silent() && self.eff_loglevel() == Some(LogLevel::Debug)
    }

    /// True when the progress UI must drop to plain text — silent, the
    /// append-only reporter, or a debug log level (whose lines would
    /// otherwise collide with the progress display). Mirrors the engine's
    /// `force_text`.
    fn force_text(&self) -> bool {
        self.is_silent()
            || self.eff_reporter() == Some(Reporter::AppendOnly)
            || self.eff_loglevel() == Some(LogLevel::Debug)
    }

    /// The engine log level to apply, as a tracing token, or `None` to leave
    /// the default. Silent turns logging off entirely.
    fn engine_level(&self) -> Option<&'static str> {
        if self.is_silent() {
            return Some("off");
        }
        match self.eff_loglevel() {
            Some(LogLevel::Error) => Some("error"),
            Some(LogLevel::Info) => Some("info"),
            Some(LogLevel::Debug) => Some("debug"),
            // `warn` is already the default filter, so no reload is needed.
            // Silent is handled above; `None` leaves the default intact.
            Some(LogLevel::Warn | LogLevel::Silent) | None => None,
        }
    }

    /// These options as words for a Nub process that does a part of this
    /// command's work and leaves the progress display to it.
    fn words(&self) -> Option<String> {
        Some(match self.engine_level()? {
            "off" => "--reporter=silent".to_string(),
            level => format!("--loglevel={level}"),
        })
    }

    /// Apply the resolved output mode for the rest of this command. Returns a
    /// guard ([`OutputGuard`] is itself `#[must_use]`) that MUST be held across
    /// the engine run — when silent, its `Drop` restores stderr (so a final
    /// error report still prints). Idempotent and cheap when no flag is set (the
    /// common path): it does nothing.
    pub fn apply(&self) -> OutputGuard {
        let _ = IN_EFFECT.set(*self);
        if self.force_text() {
            clx::progress::set_output(clx::progress::ProgressOutput::Text);
        }
        if let Some(level) = self.engine_level() {
            log::set_engine_loglevel(level);
        }
        let silencer = self.is_silent().then(aube::silence_own_output);
        OutputGuard {
            _silencer: silencer,
        }
    }
}

/// Holds the engine's silent-output guard for the duration of a command. Drop
/// restores stderr. Inert (no guard) when the command isn't silent.
#[must_use]
pub struct OutputGuard {
    _silencer: Option<aube::OwnOutputSilencer>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(reporter: Option<Reporter>, silent: bool, loglevel: Option<LogLevel>) -> OutputFlags {
        OutputFlags {
            reporter,
            silent,
            loglevel,
        }
    }

    #[test]
    fn silent_spellings_all_resolve_to_silence() {
        assert!(flags(None, true, None).is_silent());
        assert!(flags(Some(Reporter::Silent), false, None).is_silent());
        assert!(flags(None, false, Some(LogLevel::Silent)).is_silent());
        // append-only is text, not silence.
        assert!(!flags(Some(Reporter::AppendOnly), false, None).is_silent());
        assert!(!flags(None, false, Some(LogLevel::Error)).is_silent());
    }

    #[test]
    fn force_text_covers_silent_append_only_and_debug() {
        assert!(flags(None, true, None).force_text());
        assert!(flags(Some(Reporter::AppendOnly), false, None).force_text());
        assert!(flags(None, false, Some(LogLevel::Debug)).force_text());
        // default reporter / info level keep the rich display.
        assert!(!flags(Some(Reporter::Default), false, None).force_text());
        assert!(!flags(None, false, Some(LogLevel::Info)).force_text());
        assert!(!flags(None, false, None).force_text());
    }

    #[test]
    fn engine_level_maps_each_level_and_silence_to_off() {
        assert_eq!(flags(None, true, None).engine_level(), Some("off"));
        assert_eq!(
            flags(None, false, Some(LogLevel::Error)).engine_level(),
            Some("error")
        );
        assert_eq!(
            flags(None, false, Some(LogLevel::Debug)).engine_level(),
            Some("debug")
        );
        // No level flag — and an explicit `warn`, which equals the default —
        // both leave the filter untouched (no redundant reload).
        assert_eq!(flags(None, false, None).engine_level(), None);
        assert_eq!(
            flags(None, false, Some(LogLevel::Warn)).engine_level(),
            None
        );
        assert_eq!(
            flags(Some(Reporter::AppendOnly), false, None).engine_level(),
            None
        );
    }
}
