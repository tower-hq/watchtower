//! The shared cache of each account's last plan usage, and the probe lock
//! (doc/0054).
//!
//! **The cache** is `<config dir>/usage.json` ([`cache_path`]), next to
//! `state.json` and outside the probe's empty `usage/` folder. Every probe
//! writes it, the TUI's (while `[usage] show` is on) and `tower usage`'s.
//! Per account ([`Entry`]) it holds the parsed values and when they were
//! read, when a probe was last attempted, the last error, whether Claude
//! Code showed its last-known numbers, the stated rate limit and the hold
//! it puts on the next probe. An entry written for another command of the
//! same account name is ignored. Writes are atomic (a temp file, fsync,
//! rename) with mode `0600`; a missing or corrupt file, or a corrupt entry,
//! reads as empty.
//!
//! **The probe lock** is `usage.json.lock` ([`lock_path`]), an `flock` taken
//! without waiting ([`try_lock`]). It is held for the whole of a probe and
//! its cache writes, so there is one probe at a time across every tower on
//! the machine (doc/0043), and the cache's read-change-write never races.
//! A process that finds it held does not probe: `tower usage` prints the
//! cache, the TUI asks again on a later tick.
//!
//! **Due** ([`Entry::due`]): an account is probed when its value is missing
//! or older than `refresh_secs`, no rate-limit hold is in force, and no
//! probe for it started within `refresh_secs`, so a failing account is not
//! asked again on every call.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::CliRunner;
use crate::config::{Account, Config};
use crate::usage::{
    self, Clock, PlanUsage, Probed, REFRESH_AFTER, RateLimited, UsageJob, UsageOutcome,
};

/// The cache's file name, under tower's config dir.
pub const CACHE_FILE: &str = "usage.json";

/// The cache format's version.
pub const VERSION: u32 = 1;

/// `<config dir>/usage.json`.
pub fn cache_path(config_dir: &Path) -> PathBuf {
    config_dir.join(CACHE_FILE)
}

/// `<cache>.lock`, the probe lock. It is never removed: removing it would
/// let two processes lock different files.
pub fn lock_path(cache: &Path) -> PathBuf {
    crate::sidecar::lock_path(cache)
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// One account in the cache.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Entry {
    /// The account's command when it was written; an entry for another
    /// command is not this account's.
    pub command: Option<String>,
    /// When the last answer came, Unix ms: the time of `usage`, or of the
    /// answer that there is no plan data.
    pub read_ms: Option<i64>,
    /// The last plan data.
    pub usage: Option<PlanUsage>,
    /// The last answer was `usage_report: null`: no plan data.
    pub no_plan: bool,
    /// Claude Code showed its last-known numbers.
    pub last_known: bool,
    /// When the last probe started, Unix ms.
    pub attempt_ms: Option<i64>,
    /// Why the last probe failed; `None` when it worked.
    pub error: Option<String>,
    /// The last probe said "rate limited until …".
    pub rate_limited: Option<RateLimited>,
    /// No probe before this time, Unix ms (doc/0043's hold).
    pub hold_until_ms: Option<i64>,
}

impl Entry {
    /// Whether the account is to be probed at wall-clock `now_ms`, with a
    /// value fresh for `fresh`: no hold in force, no probe started within
    /// `fresh`, and the value missing or older than `fresh`.
    pub fn due(&self, now_ms: i64, fresh: Duration) -> bool {
        if self.hold_until_ms.is_some_and(|h| now_ms < h) {
            return false;
        }
        let fresh = ms(fresh);
        if self.attempt_ms.is_some_and(|a| now_ms - a < fresh) {
            return false;
        }
        self.read_ms.is_none_or(|r| now_ms - r >= fresh)
    }

    /// The hold in force at `now_ms`, Unix ms.
    pub fn hold_at(&self, now_ms: i64) -> Option<i64> {
        self.hold_until_ms.filter(|h| *h > now_ms)
    }

    /// Records a probe's result at wall-clock `now_ms`, as the TUI's board
    /// does (doc/0043): a value replaces the last one, no plan data
    /// forgets it, a failure keeps it with the error, and a stated rate
    /// limit holds the next probe.
    pub fn record(&mut self, result: Result<Probed, String>, now_ms: i64, interval: Duration) {
        match result {
            Ok(p) => {
                self.hold_until_ms = p
                    .rate_limited
                    .as_ref()
                    .map(|r| now_ms + ms(r.hold(now_ms, interval)));
                self.rate_limited = p.rate_limited.clone();
                match p.usage {
                    Some(usage) => {
                        self.usage = Some(usage);
                        self.read_ms = Some(now_ms);
                        self.last_known = p.last_known;
                        self.no_plan = false;
                        self.error = None;
                    }
                    None if p.rate_limited.is_some() => {
                        let stated = p.rate_limited.map(|r| r.stated).unwrap_or_default();
                        self.error = Some(format!("rate limited until {stated}"));
                    }
                    None => {
                        self.usage = None;
                        self.read_ms = Some(now_ms);
                        self.last_known = false;
                        self.no_plan = true;
                        self.error = None;
                    }
                }
            }
            Err(err) => self.error = Some(err),
        }
    }

    /// The entry as the TUI's per-account state, for [`usage::Shown`].
    pub fn account_usage(&self) -> usage::AccountUsage {
        let mut board = usage::UsageBoard::default();
        let at = self.read_ms.or(self.attempt_ms).unwrap_or(0);
        board.adopt("", self, std::time::Instant::now(), at);
        board.get("").cloned().unwrap_or_default()
    }
}

/// The whole cache: one [`Entry`] per account name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cache {
    pub accounts: BTreeMap<String, Entry>,
}

impl Cache {
    /// Reads `path` leniently: a missing, unreadable or corrupt file is an
    /// empty cache, and a corrupt entry is left out.
    pub fn read(path: &Path) -> Cache {
        let Ok(bytes) = std::fs::read(path) else {
            return Cache::default();
        };
        let Ok(Value::Object(top)) = serde_json::from_slice::<Value>(&bytes) else {
            return Cache::default();
        };
        let accounts = match top.get("accounts") {
            Some(Value::Object(map)) => map
                .iter()
                .filter_map(|(name, v)| {
                    serde_json::from_value::<Entry>(v.clone())
                        .ok()
                        .map(|e| (name.clone(), e))
                })
                .collect(),
            _ => BTreeMap::new(),
        };
        Cache { accounts }
    }

    /// Writes the cache to `path` atomically: a temp file of mode `0600`
    /// in the same folder (created when missing), fsync, rename, fsync of
    /// the folder.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let json = serde_json::to_vec_pretty(&serde_json::json!({
            "version": VERSION,
            "accounts": self.accounts,
        }))
        .map_err(std::io::Error::other)?;
        let (tmp, mut file) = loop {
            let tmp = crate::sidecar::tmp_path(path);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
            {
                Ok(file) => break (tmp, file),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        };
        let written = file
            .write_all(&json)
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(err) = written.and_then(|()| std::fs::rename(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }

    /// `account`'s entry, unless it was written for another command.
    pub fn entry(&self, account: &Account) -> Option<&Entry> {
        self.accounts
            .get(&account.name)
            .filter(|e| e.command.as_deref().is_none_or(|c| c == account.command))
    }

    /// `account`'s entry to change, a fresh one when there is none or it
    /// was written for another command.
    pub fn entry_mut(&mut self, account: &Account) -> &mut Entry {
        let e = self.accounts.entry(account.name.clone()).or_default();
        if e.command.as_deref() != Some(account.command.as_str()) {
            if e.command.is_some() {
                *e = Entry::default();
            }
            e.command = Some(account.command.clone());
        }
        e
    }

    /// The account of `config` to probe now, at wall-clock `now_ms`: of
    /// those due ([`Entry::due`] with `[usage] refresh_secs`), the one with
    /// the oldest value, a missing one first, ties in config order.
    pub fn pick<'a>(&self, config: &'a Config, now_ms: i64) -> Option<&'a Account> {
        let interval = config.usage_interval();
        config
            .accounts
            .iter()
            .filter(|a| self.entry(a).is_none_or(|e| e.due(now_ms, interval)))
            .min_by_key(|a| self.entry(a).and_then(|e| e.read_ms).unwrap_or(i64::MIN))
    }
}

/// The probe lock, held while the value lives.
#[derive(Debug)]
pub struct ProbeLock {
    _file: std::fs::File,
}

/// Takes the probe lock at `path` without waiting (its folder and the file
/// created when missing, the file with mode `0600`). `Ok(None)`: another
/// process holds it.
pub fn try_lock(path: &Path) -> std::io::Result<Option<ProbeLock>> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    loop {
        // SAFETY: flock on the open descriptor of `file`, which outlives
        // the call; no memory is passed.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(ProbeLock { _file: file }));
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EWOULDBLOCK) => return Ok(None),
            _ => return Err(err),
        }
    }
}

/// What [`probe_locked`] did.
#[derive(Debug)]
pub struct Locked {
    /// The usage folder's canonical path, when it could be made.
    pub folder: Option<PathBuf>,
    /// The probe's result.
    pub result: Result<Probed, String>,
    /// The cache with the result recorded.
    pub cache: Cache,
    /// Why the result could not be written to the cache.
    pub write_error: Option<std::io::Error>,
}

/// Probes `account` in `dir` while the caller holds the probe lock: first
/// records the attempt in the cache at `cache_path` (re-read under the
/// lock), then runs the probe ([`usage::run_probe`]) and records its
/// result. `Err`: the attempt could not be written, and nothing ran.
pub fn probe_locked(
    _lock: &ProbeLock,
    runner: &CliRunner,
    account: &Account,
    dir: &Path,
    cache_path: &Path,
    interval: Duration,
    clock: Clock,
) -> std::io::Result<Locked> {
    let mut cache = Cache::read(cache_path);
    cache.entry_mut(account).attempt_ms = Some(crate::sidecar::now_ms());
    cache.write(cache_path)?;
    let (folder, result) = usage::run_probe(runner, account, dir, clock);
    // Re-read: the lock keeps other probes out, but not a hand edit.
    let mut cache = Cache::read(cache_path);
    cache
        .entry_mut(account)
        .record(result.clone(), crate::sidecar::now_ms(), interval);
    let write_error = cache.write(cache_path).err();
    Ok(Locked {
        folder,
        result,
        cache,
        write_error,
    })
}

/// The TUI's probe job (doc/0054), on a worker thread: takes the probe
/// lock without waiting ([`UsageOutcome::Busy`] when another process holds
/// it), takes the cache's value when it is not due ([`UsageOutcome::Cached`];
/// for `r`, a value is fresh for [`REFRESH_AFTER`]), else probes and records
/// the result in the cache. A lock or cache that cannot be used does not
/// stop the probe: it runs as before the cache existed.
pub fn run_job(
    runner: &CliRunner,
    job: &UsageJob,
    clock: Clock,
) -> (Option<PathBuf>, UsageOutcome) {
    let unshared = || {
        let (folder, result) = usage::run_probe(runner, &job.account, &job.dir, clock);
        (folder, UsageOutcome::Probed(result))
    };
    let lock = match try_lock(&lock_path(&job.cache)) {
        Ok(Some(lock)) => lock,
        Ok(None) => return (None, UsageOutcome::Busy),
        Err(_) => return unshared(),
    };
    let fresh = if job.forced {
        REFRESH_AFTER
    } else {
        job.interval
    };
    let cache = Cache::read(&job.cache);
    if let Some(entry) = cache.entry(&job.account)
        && !entry.due(crate::sidecar::now_ms(), fresh)
    {
        return (None, UsageOutcome::Cached(entry.clone()));
    }
    match probe_locked(
        &lock,
        runner,
        &job.account,
        &job.dir,
        &job.cache,
        job.interval,
        clock,
    ) {
        Ok(done) => (done.folder, UsageOutcome::Probed(done.result)),
        // Still under the lock: one probe at a time either way.
        Err(_) => unshared(),
    }
}
