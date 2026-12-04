//! `tower usage [--json]` (doc/0054): each account's plan limits, from the
//! shared cache ([`crate::usagecache`]), for a client that polls it.
//!
//! - Refused inside a Claude Code session: `CLAUDECODE` set and not empty
//!   ([`refused`]) is one line on stderr and exit [`EXIT_REFUSED`]. This
//!   keeps agents from running it by accident, in the spirit of doc/0043's
//!   rules 4 and 6; it does not stop one that unsets the variable.
//! - `[usage] show` does not gate it: running it is the opt-in.
//! - A call probes at most one due account, the one with the oldest value,
//!   synchronously and under the probe lock taken without waiting; when
//!   another process holds the lock it probes nothing. Everything else
//!   comes from the cache. A call that probes nothing reads no listing and
//!   runs no process.
//! - The JSON ([`Report`]) repeats Claude Code's own `kind`, `severity` and
//!   percent; times are Unix seconds; names follow `tower status --json`.

use std::path::Path;

use serde::Serialize;

use crate::attach::printable;
use crate::cli::CliRunner;
use crate::config::Config;
use crate::usage::{self, Clock, ExtraUsage, Limit, Shown};
use crate::usagecache::{self, Cache};

/// The environment variable Claude Code sets in the processes its tools
/// run.
pub const CLAUDECODE_VAR: &str = "CLAUDECODE";

/// Exit code inside a Claude Code session.
pub const EXIT_REFUSED: u8 = 4;

/// Exit code for bad arguments or an unusable config.
pub const EXIT_USAGE: u8 = crate::control::EXIT_USAGE;

/// The refusal's line on stderr (after `tower: `).
pub const REFUSAL: &str = "`tower usage` does not run inside a Claude Code session (CLAUDECODE \
                           is set); run it from your own shell";

/// Whether the command is refused: `CLAUDECODE` is set and not empty.
pub fn refused(claudecode: Option<&std::ffi::OsStr>) -> bool {
    claudecode.is_some_and(|v| !v.is_empty())
}

/// One limit, as Claude Code reported it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitOut {
    /// `kind`, raw (`session`, `weekly_all`, `weekly_scoped`, …).
    pub kind: String,
    /// `group`, raw.
    pub group: Option<String>,
    /// `percent` as reported: whole numbers as integers.
    pub percent: Option<serde_json::Number>,
    /// `resets_at`, Unix seconds.
    pub resets_at: Option<i64>,
    /// `severity`, raw.
    pub severity: Option<String>,
    /// The model of a scoped limit.
    pub model: Option<String>,
    /// The surface of a scoped limit.
    pub surface: Option<String>,
    /// `is_active`.
    pub active: Option<bool>,
}

/// The extra usage, as reported.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtraOut {
    pub enabled: bool,
    pub monthly_limit: Option<serde_json::Number>,
    pub used_credits: Option<serde_json::Number>,
    pub utilization: Option<serde_json::Number>,
    pub currency: Option<String>,
}

/// One account of the report, in config order.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountOut {
    pub account: String,
    /// `true` with limits, `false` when the last answer had no plan data
    /// (`usage_report: null`), `null` before any answer.
    pub plan_data: Option<bool>,
    /// In Claude Code's order; empty without a value.
    pub limits: Vec<LimitOut>,
    pub extra_usage: Option<ExtraOut>,
    /// When the value was read, Unix seconds.
    pub read_at: Option<i64>,
    /// doc/0043's rule: older than twice `refresh_secs`, the last probe
    /// failed, or Claude Code showed its last-known numbers.
    pub stale: bool,
    /// Claude Code showed its last-known numbers.
    pub last_known: bool,
    /// The rate-limit hold in force, Unix seconds.
    pub rate_limited_until: Option<i64>,
    /// When a probe last started, Unix seconds.
    pub probed_at: Option<i64>,
    /// Why the last probe failed.
    pub last_error: Option<String>,
}

/// Something that went wrong in this call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorOut {
    /// The account it concerns, `null` for the cache or the lock.
    pub account: Option<String>,
    pub error: String,
}

/// The whole `tower usage --json` output.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub accounts: Vec<AccountOut>,
    pub errors: Vec<ErrorOut>,
}

fn number(v: Option<f64>) -> Option<serde_json::Number> {
    let v = v.filter(|v| v.is_finite())?;
    if v.fract() == 0.0 && v.abs() < 9.0e15 {
        Some(serde_json::Number::from(v as i64))
    } else {
        serde_json::Number::from_f64(v)
    }
}

fn limit_out(l: &Limit) -> LimitOut {
    LimitOut {
        kind: l.kind.as_str().to_owned(),
        group: l.group.clone(),
        percent: number(l.percent),
        resets_at: l.resets_at_ms.map(|m| m.div_euclid(1000)),
        severity: l.severity.clone(),
        model: l.model.clone(),
        surface: l.surface.clone(),
        active: l.active,
    }
}

fn extra_out(e: &ExtraUsage) -> ExtraOut {
    ExtraOut {
        enabled: e.enabled,
        monthly_limit: number(e.monthly_limit),
        used_credits: number(e.used_credits),
        utilization: number(e.utilization),
        currency: e.currency.clone(),
    }
}

fn secs(ms: Option<i64>) -> Option<i64> {
    ms.map(|m| m.div_euclid(1000))
}

/// The report of every configured account from `cache` at wall-clock
/// `now_ms`, with this call's `errors`.
pub fn report(config: &Config, cache: &Cache, now_ms: i64, errors: Vec<ErrorOut>) -> Report {
    let interval = config.usage_interval();
    let accounts = config
        .accounts
        .iter()
        .map(|account| {
            let entry = cache.entry(account).cloned().unwrap_or_default();
            let stale = matches!(
                entry.account_usage().shown(now_ms, interval),
                Shown::Plan { stale: true, .. }
            );
            let plan_data = if entry.usage.is_some() {
                Some(true)
            } else if entry.no_plan {
                Some(false)
            } else {
                None
            };
            let usage = entry.usage.as_ref();
            AccountOut {
                account: account.name.clone(),
                plan_data,
                limits: usage
                    .map(|u| u.limits.iter().map(limit_out).collect())
                    .unwrap_or_default(),
                extra_usage: usage.and_then(|u| u.extra.as_ref()).map(extra_out),
                read_at: secs(entry.read_ms),
                stale,
                last_known: usage.is_some() && entry.last_known,
                rate_limited_until: secs(entry.hold_at(now_ms)),
                probed_at: secs(entry.attempt_ms),
                last_error: entry.error.clone(),
            }
        })
        .collect();
    Report { accounts, errors }
}

/// The report as pretty-printed JSON with a trailing newline.
pub fn to_json(report: &Report) -> String {
    let mut text = serde_json::to_string_pretty(report).expect("the report always serialises");
    text.push('\n');
    text
}

/// One line per account, in the spirit of the header (doc/0043):
/// `main  5h 24% · 7d 12%`, ` · 20m ago` when stale, `…` before the first
/// answer, `—` without plan data, and `— · <error>` after a failure with no
/// earlier value. Every cell is made printable (doc/0007).
pub fn to_text(config: &Config, cache: &Cache, now_ms: i64) -> String {
    use unicode_width::UnicodeWidthStr;
    let interval = config.usage_interval();
    let names: Vec<String> = config.accounts.iter().map(|a| printable(&a.name)).collect();
    let width = names.iter().map(|n| n.width()).max().unwrap_or(0);
    let mut out = String::new();
    for (account, name) in config.accounts.iter().zip(&names) {
        let entry = cache.entry(account).cloned().unwrap_or_default();
        let state = entry.account_usage();
        let value = match state.shown(now_ms, interval) {
            Shown::Waiting => "…".to_owned(),
            Shown::NoPlan => "—".to_owned(),
            Shown::Failed(err) => format!("— · {}", printable(err)),
            Shown::Plan {
                snapshot,
                stale,
                age_ms,
                ..
            } => {
                let parts: Vec<String> = [snapshot.usage.session(), snapshot.usage.weekly()]
                    .into_iter()
                    .flatten()
                    .map(|l| format!("{} {}", l.window(), l.percent_text()))
                    .collect();
                let mut text = if parts.is_empty() {
                    "—".to_owned()
                } else {
                    parts.join(" · ")
                };
                if stale {
                    text.push_str(&format!(" · {} ago", usage::age_text(age_ms)));
                }
                text
            }
        };
        out.push_str(name);
        out.push_str(&" ".repeat(width - name.width() + 2));
        out.push_str(&value);
        out.push('\n');
    }
    out
}

/// The probe of this call, if any: the due account with the oldest value,
/// under the probe lock taken without waiting (doc/0054). Returns the
/// cache to print and this call's errors.
pub fn refresh(
    config: &Config,
    config_dir: &Path,
    runner: &CliRunner,
    clock: Clock,
    now_ms: i64,
) -> (Cache, Vec<ErrorOut>) {
    let cache_path = usagecache::cache_path(config_dir);
    let cache = Cache::read(&cache_path);
    let mut errors = Vec::new();
    if cache.pick(config, now_ms).is_none() {
        return (cache, errors);
    }
    let lock = match usagecache::try_lock(&usagecache::lock_path(&cache_path)) {
        Ok(Some(lock)) => lock,
        // Another tower probes: print what the cache holds.
        Ok(None) => return (cache, errors),
        Err(err) => {
            errors.push(ErrorOut {
                account: None,
                error: format!("cannot take the usage lock: {err}"),
            });
            return (cache, errors);
        }
    };
    // Under the lock, again: another process may just have probed.
    let cache = Cache::read(&cache_path);
    let Some(account) = cache.pick(config, now_ms) else {
        return (cache, errors);
    };
    let dir = usage::dir(config_dir);
    match usagecache::probe_locked(
        &lock,
        runner,
        account,
        &dir,
        &cache_path,
        config.usage_interval(),
        clock,
    ) {
        Ok(done) => {
            if let Err(err) = &done.result {
                errors.push(ErrorOut {
                    account: Some(account.name.clone()),
                    error: err.clone(),
                });
            }
            if let Some(err) = done.write_error {
                errors.push(ErrorOut {
                    account: None,
                    error: format!("cannot write {}: {err}", cache_path.display()),
                });
            }
            (done.cache, errors)
        }
        Err(err) => {
            errors.push(ErrorOut {
                account: None,
                error: format!(
                    "cannot write {}: {err}; nothing was probed",
                    cache_path.display()
                ),
            });
            (cache, errors)
        }
    }
}

/// `tower usage [--json]` after the refusal check and the config: probes
/// at most one account, prints the report to `out` and this call's errors
/// to `err` (in the text form; the JSON carries them). Returns the exit
/// code: 0 printed, 1 the output could not be written.
pub fn run(
    config: &Config,
    config_dir: &Path,
    runner: &CliRunner,
    json: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> u8 {
    let (cache, errors) = refresh(
        config,
        config_dir,
        runner,
        Clock::LOCAL,
        crate::sidecar::now_ms(),
    );
    let now_ms = crate::sidecar::now_ms();
    let text = if json {
        to_json(&report(config, &cache, now_ms, errors))
    } else {
        for e in &errors {
            let _ = match &e.account {
                Some(a) => writeln!(
                    err,
                    "tower: account `{}`: {}",
                    printable(a),
                    printable(&e.error)
                ),
                None => writeln!(err, "tower: {}", printable(&e.error)),
            };
        }
        to_text(config, &cache, now_ms)
    };
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => 0,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => 1,
        Err(e) => {
            let _ = writeln!(err, "tower: cannot write the usage: {e}");
            1
        }
    }
}
