//! Structured logging to the GammaBoard host.
//!
//! The framed protocol owns stdout, so logs travel on stderr. Lines written
//! with [`log`] are re-emitted by the host at the matching level; any other
//! stderr output is recorded at warn. Never print to stdout from a worker.

use std::io::Write;

use crate::wire::LOG_SENTINEL;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "trace" => Self::Trace,
            "debug" => Self::Debug,
            "info" => Self::Info,
            "warn" | "warning" => Self::Warn,
            "error" | "err" => Self::Error,
            _ => return None,
        })
    }
}

/// Lines below `GAMMABOARD_LOG_LEVEL` (default info) are dropped in the worker.
fn threshold() -> Level {
    std::env::var("GAMMABOARD_LOG_LEVEL")
        .ok()
        .and_then(|name| Level::parse(&name))
        .unwrap_or(Level::Info)
}

fn format(level: Level, message: &str) -> String {
    message
        .split('\n')
        .map(|line| format!("{LOG_SENTINEL}{}\t{line}\n", level.as_str()))
        .collect()
}

/// Emit a structured log line to the GammaBoard host.
pub fn log(level: Level, message: impl std::fmt::Display) {
    if level >= threshold() {
        // One write per message keeps lines of concurrent threads intact.
        let _ = std::io::stderr()
            .lock()
            .write_all(format(level, &message.to_string()).as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_carry_the_sentinel_and_level() {
        assert_eq!(
            format(Level::Warn, "a\nb"),
            "@gblog\twarn\ta\n@gblog\twarn\tb\n"
        );
        assert_eq!(Level::parse("WARNING"), Some(Level::Warn));
        assert_eq!(Level::parse("verbose"), None);
        assert!(Level::Error > Level::Info);
    }
}
