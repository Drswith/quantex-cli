//! Per-invocation settings resolved from global options and the environment.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::protocol::{CommandError, ErrorCode, Outcome, OutputMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheMode {
    Default,
    Refresh,
}

/// Freshness of cached metadata used to build a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Freshness {
    pub fetched_at: String,
    pub source: &'static str,
    pub stale_after: String,
}

/// Raw global options as parsed from argv.
#[derive(Debug, Clone, Default)]
pub struct GlobalArgs {
    pub json: bool,
    pub non_interactive: bool,
    pub yes: bool,
    pub quiet: bool,
    pub color: Option<String>,
    pub dry_run: bool,
    pub refresh: bool,
    pub timeout: Option<String>,
}

impl GlobalArgs {
    /// The output mode these options select: JSON with `--json`, human otherwise (see
    /// `contract/README.md`).
    pub fn output_mode(&self) -> OutputMode {
        if self.json { OutputMode::Json } else { OutputMode::Human }
    }
}

#[derive(Debug, Clone)]
pub struct Context {
    pub output_mode: OutputMode,
    pub color_mode: ColorMode,
    pub quiet: bool,
    pub yes: bool,
    pub dry_run: bool,
    pub non_interactive: bool,
    /// True when prompts may be shown: not disabled and both streams are terminals.
    pub interactive: bool,
    pub cache_mode: CacheMode,
    pub timeout_ms: Option<u64>,
    pub home: PathBuf,
    started: Instant,
    freshness: Arc<Mutex<Option<Freshness>>>,
    cancelled: Arc<AtomicBool>,
    deadline_hit: Arc<AtomicBool>,
    progress: Arc<Mutex<Option<Outcome>>>,
}

impl Context {
    pub fn resolve(args: &GlobalArgs) -> Result<Self, CommandError> {
        let color_mode = match args.color.as_deref() {
            None | Some("auto") => ColorMode::Auto,
            Some("always") => ColorMode::Always,
            Some("never") => ColorMode::Never,
            Some(other) => {
                return Err(invalid(format!("Invalid color mode: {other}"), "color", other));
            }
        };
        let timeout_ms = match args.timeout.as_deref() {
            None => None,
            Some(text) => match parse_duration_ms(text) {
                Some(ms) => Some(ms),
                None => {
                    return Err(invalid(format!("Invalid timeout value: {text}"), "timeout", text));
                }
            },
        };
        let terminals = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        Ok(Self {
            output_mode: args.output_mode(),
            color_mode,
            quiet: args.quiet,
            yes: args.yes,
            dry_run: args.dry_run,
            non_interactive: args.non_interactive,
            interactive: !args.non_interactive && terminals,
            cache_mode: if args.refresh {
                CacheMode::Refresh
            } else {
                CacheMode::Default
            },
            timeout_ms,
            home: home_dir(),
            started: Instant::now(),
            freshness: Arc::default(),
            cancelled: Arc::default(),
            deadline_hit: Arc::default(),
            progress: Arc::default(),
        })
    }

    /// A context for reporting errors when the options themselves are invalid: the
    /// output mode is honoured and every other invalid value falls back to its default.
    pub fn lenient(args: &GlobalArgs) -> Self {
        let mut relaxed = args.clone();
        relaxed.color = None;
        relaxed.timeout = None;
        Self::resolve(&relaxed).expect("default options always resolve")
    }

    /// The `~/.quantex` directory.
    pub fn quantex_dir(&self) -> PathBuf {
        self.home.join(".quantex")
    }

    pub fn freshness(&self) -> Option<Freshness> {
        self.freshness.lock().unwrap().clone()
    }

    /// Merges freshness the way v1 did: the oldest fetch and earliest staleness win,
    /// and the source stays `network` only if every contribution came from the network.
    pub fn record_freshness(&self, next: Freshness) {
        let mut guard = self.freshness.lock().unwrap();
        *guard = Some(match guard.take() {
            None => next,
            Some(current) => Freshness {
                fetched_at: std::cmp::min(current.fetched_at, next.fetched_at),
                source: if current.source == "network" && next.source == "network" {
                    "network"
                } else {
                    "cache"
                },
                stale_after: std::cmp::min(current.stale_after, next.stale_after),
            },
        });
    }

    /// Share cancellation, progress and metadata. Only this agent's own work
    /// counts against its deadline, including time already spent planning.
    pub fn for_agent(&self, spent: Duration) -> Self {
        Self {
            started: Instant::now() - spent,
            deadline_hit: Arc::default(),
            ..self.clone()
        }
    }

    /// When `--timeout` expires, if one was given.
    pub fn deadline(&self) -> Option<Instant> {
        self.timeout_ms.map(|ms| self.started + Duration::from_millis(ms))
    }

    /// Time left before `--timeout` expires.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// Whether `--timeout` has expired.
    pub fn deadline_passed(&self) -> bool {
        self.remaining().is_some_and(|left| left.is_zero())
    }

    /// Records that work was cut short by `--timeout`, so the command reports `TIMEOUT`
    /// instead of treating partial work as a completed command.
    pub fn mark_deadline_hit(&self) {
        self.deadline_hit.store(true, Ordering::SeqCst);
    }

    pub fn deadline_hit(&self) -> bool {
        self.deadline_hit.load(Ordering::SeqCst)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// A command-owned snapshot suitable for reporting if execution is interrupted.
    pub fn record_progress(&self, outcome: Outcome) {
        let mut progress = self.progress.lock().unwrap();
        if !self.is_cancelled() {
            *progress = Some(outcome);
        }
    }

    pub fn progress(&self) -> Option<Outcome> {
        self.progress.lock().unwrap().clone()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        crate::process::kill_tracked_children();
    }
}

fn invalid(message: String, option: &str, value: &str) -> CommandError {
    CommandError::new(ErrorCode::InvalidArgument, message)
        .details(serde_json::json!({ "option": format!("--{option}"), "value": value }))
}

/// Parses `500`, `500ms`, `30s`, `5m`, `1h` into milliseconds.
pub fn parse_duration_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    let digits_end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    if digits_end == 0 {
        return None;
    }
    let amount: u64 = text[..digits_end].parse().ok()?;
    let factor = match &text[digits_end..] {
        "" | "ms" => 1,
        "s" => 1000,
        "m" => 60_000,
        "h" => 3_600_000,
        _ => return None,
    };
    amount.checked_mul(factor)
}

/// The user's home directory: `HOME`, then `USERPROFILE`, as v1 resolved it.
pub fn home_dir() -> PathBuf {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(key).filter(|value| !value.is_empty()) {
            return PathBuf::from(value);
        }
    }
    PathBuf::from(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_parse_like_v1() {
        assert_eq!(parse_duration_ms("500"), Some(500));
        assert_eq!(parse_duration_ms("500ms"), Some(500));
        assert_eq!(parse_duration_ms("30s"), Some(30_000));
        assert_eq!(parse_duration_ms("5m"), Some(300_000));
        assert_eq!(parse_duration_ms("1h"), Some(3_600_000));
        assert_eq!(parse_duration_ms(" 2s "), Some(2000));
        assert_eq!(parse_duration_ms("soon"), None);
        assert_eq!(parse_duration_ms("1.5s"), None);
        assert_eq!(parse_duration_ms(""), None);
    }
}
