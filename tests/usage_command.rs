//! `tower usage [--json]` and the usage cache shared with the TUI
//! (doc/0054): the cache's round trip and lenient read, the due rules, at
//! most one probe per call, nothing probed when nothing is due or another
//! process holds the probe lock, a rate-limit hold honoured by the command
//! and the TUI, the JSON and text forms, and, as the real binary, the
//! arguments, the refusal inside a Claude Code session and the help.
//!
//! Every probe is a fake `claude` that prints a usage fixture; nothing here
//! starts a real Claude Code.

mod common;
#[path = "support/fake_claude.rs"]
mod fake_claude;

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use fake_claude::{Fake, cat};
use serde_json::{Value, json};
use watchtower::app::{App, Effect};
use watchtower::cli::CliRunner;
use watchtower::config::Config;
use watchtower::sidecar::{Sidecar, now_ms};
use watchtower::usage::{self, Clock, LOCK_RETRY, Shown, UsageJob, UsageOutcome};
use watchtower::usagecache::{self, Cache, Entry, cache_path, lock_path, try_lock};
use watchtower::usagecmd;

const MIN: Duration = Duration::from_secs(60);
const HOUR_MS: i64 = 3_600_000;

/// How long a call waits for a probe lock this process released to be free
/// in fact. A child forked by another test's thread holds a copy of every
/// open descriptor of this process, the lock's among them, until its exec,
/// and an `flock` lasts until its last copy closes: on a loaded machine a
/// call right after a release can still find the lock held and, as
/// shipped, probe nothing.
const LOCK_FREED: Duration = Duration::from_secs(5);

/// A temp config dir and one fake per account: `main` (`claude`) and `alt`
/// (`claude-alt`), each printing `fixture`.
struct Setup {
    home: tempfile::TempDir,
    main: Fake,
    alt: Fake,
}

impl Setup {
    fn new(main_fixture: &str, alt_fixture: &str) -> Setup {
        let _guard = fake_claude::lock();
        let setup = Setup {
            home: tempfile::tempdir().unwrap(),
            main: Fake::new("claude", &cat(main_fixture)),
            alt: Fake::new("claude-alt", &cat(alt_fixture)),
        };
        std::fs::create_dir_all(setup.config_dir()).unwrap();
        setup
    }

    fn config_dir(&self) -> PathBuf {
        self.home.path().join(".config/watchtower")
    }

    fn cache(&self) -> PathBuf {
        cache_path(&self.config_dir())
    }

    /// The config, the accounts' commands the fakes' absolute paths.
    fn config_text(&self) -> String {
        format!(
            "[usage]\nrefresh_secs = 300\n\
             [[accounts]]\nname = \"main\"\ncommand = \"'{}'\"\n\
             [[accounts]]\nname = \"alt\"\ncommand = \"'{}'\"\nconfig_dir = \"~/.claude-alt\"\n",
            self.main.program().display(),
            self.alt.program().display()
        )
    }

    fn config(&self) -> Config {
        Config::parse(&self.config_text(), self.home.path()).unwrap()
    }

    /// One `tower usage` call in the library: its cache and errors.
    fn refresh(&self) -> (Cache, Vec<usagecmd::ErrorOut>) {
        usagecmd::refresh(
            &self.config(),
            &self.config_dir(),
            &CliRunner::new(),
            Clock::UTC,
            now_ms(),
        )
    }

    /// [`Setup::refresh`] for a call that must probe, after a lock this
    /// process held was released: again, after a short sleep, while it
    /// probes nothing, for at most [`LOCK_FREED`].
    fn refresh_probing(&self) -> (Cache, Vec<usagecmd::ErrorOut>) {
        let before = self.probes();
        let deadline = Instant::now() + LOCK_FREED;
        loop {
            let out = self.refresh();
            if self.probes() != before || Instant::now() >= deadline {
                return out;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn probes(&self) -> (usize, usize) {
        (self.main.calls(), self.alt.calls())
    }

    /// An entry for `name` as its own command wrote it.
    fn entry(&self, name: &str) -> Entry {
        let config = self.config();
        Entry {
            command: Some(config.account(name).unwrap().command.clone()),
            ..Entry::default()
        }
    }

    fn write_cache(&self, entries: &[(&str, Entry)]) {
        let mut cache = Cache::default();
        for (name, e) in entries {
            cache.accounts.insert((*name).to_owned(), e.clone());
        }
        cache.write(&self.cache()).unwrap();
    }

    /// The real binary with this home, the fakes on `PATH`, and `env`.
    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        std::fs::write(self.config_dir().join("config.toml"), self.config_text()).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tower"));
        cmd.args(args)
            .env_clear()
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

fn plan_entry(setup: &Setup, name: &str, read_ms: i64) -> Entry {
    let probed =
        usage::parse_probe(&common::fixture("usage/plan.jsonl"), read_ms, Clock::UTC).unwrap();
    let mut e = setup.entry(name);
    e.record(Ok(probed), read_ms, Duration::from_secs(300));
    e.attempt_ms = Some(read_ms);
    e
}

// ---- the cache ------------------------------------------------------------------

#[test]
fn the_cache_round_trips_with_mode_0600() {
    use std::os::unix::fs::PermissionsExt;
    let setup = Setup::new("usage/plan.jsonl", "usage/no-plan.jsonl");
    let t = now_ms();
    let main = plan_entry(&setup, "main", t);
    let mut alt = setup.entry("alt");
    alt.record(Err("/usage failed (exit 1)".into()), t, MIN);
    alt.hold_until_ms = Some(t + HOUR_MS);
    setup.write_cache(&[("main", main.clone()), ("alt", alt.clone())]);
    let read = Cache::read(&setup.cache());
    assert_eq!(read.accounts["main"], main);
    assert_eq!(read.accounts["alt"], alt);
    let mode = std::fs::metadata(setup.cache())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let raw: Value = serde_json::from_slice(&std::fs::read(setup.cache()).unwrap()).unwrap();
    assert_eq!(raw["version"], 1);
    assert_eq!(
        raw["accounts"]["main"]["usage"]["limits"][0]["kind"],
        "session"
    );
    // Nothing is written into the probe's folder.
    assert!(!usage::dir(&setup.config_dir()).exists());
    // No temp file is left behind.
    let names: Vec<String> = std::fs::read_dir(setup.config_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["usage.json"], "{names:?}");
}

#[test]
fn a_corrupt_or_missing_cache_is_empty_and_a_bad_entry_is_left_out() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    assert_eq!(Cache::read(&setup.cache()), Cache::default());
    std::fs::write(setup.cache(), "{ not json").unwrap();
    assert_eq!(Cache::read(&setup.cache()), Cache::default());
    std::fs::write(setup.cache(), "[1, 2]").unwrap();
    assert_eq!(Cache::read(&setup.cache()), Cache::default());
    std::fs::write(
        setup.cache(),
        json!({"version": 1, "accounts": {
            "main": {"readMs": "yesterday"},
            "alt": {"readMs": 5, "futureField": true}
        }})
        .to_string(),
    )
    .unwrap();
    let cache = Cache::read(&setup.cache());
    assert!(!cache.accounts.contains_key("main"));
    assert_eq!(cache.accounts["alt"].read_ms, Some(5));
    // A call over a corrupt cache probes and writes a good one.
    std::fs::write(setup.cache(), "garbage").unwrap();
    let (cache, errors) = setup.refresh();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(cache.accounts["main"].usage.is_some());
    assert_eq!(Cache::read(&setup.cache()), cache);
}

#[test]
fn an_entry_of_another_command_is_not_the_accounts() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    let mut e = plan_entry(&setup, "main", now_ms());
    e.command = Some("claude-old".into());
    setup.write_cache(&[("main", e)]);
    let config = setup.config();
    let cache = Cache::read(&setup.cache());
    assert!(cache.entry(config.account("main").unwrap()).is_none());
    assert_eq!(cache.pick(&config, now_ms()).unwrap().name, "main");
}

#[test]
fn due_follows_the_value_the_attempt_and_the_hold() {
    let t = 10 * HOUR_MS;
    let five = Duration::from_secs(300);
    let fresh = 300_000;
    assert!(Entry::default().due(t, five), "never probed");
    let value = Entry {
        read_ms: Some(t - fresh + 1),
        attempt_ms: Some(t - fresh + 1),
        ..Entry::default()
    };
    assert!(!value.due(t, five));
    assert!(value.due(t + 1, five));
    // A failing account waits for its last attempt's interval too.
    let failing = Entry {
        attempt_ms: Some(t - 1000),
        error: Some("boom".into()),
        ..Entry::default()
    };
    assert!(!failing.due(t, five));
    assert!(failing.due(t - 1000 + fresh, five));
    // A hold wins over an old value.
    let held = Entry {
        read_ms: Some(t - 10 * fresh),
        hold_until_ms: Some(t + 1),
        ..Entry::default()
    };
    assert!(!held.due(t, five));
    assert!(held.due(t + 1, five));
}

#[test]
fn the_oldest_value_is_picked_first() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    let config = setup.config();
    let t = now_ms();
    let mut cache = Cache::default();
    assert_eq!(cache.pick(&config, t).unwrap().name, "main", "config order");
    cache
        .accounts
        .insert("main".into(), plan_entry(&setup, "main", t - 3 * HOUR_MS));
    assert_eq!(cache.pick(&config, t).unwrap().name, "alt", "missing first");
    cache
        .accounts
        .insert("alt".into(), plan_entry(&setup, "alt", t - 2 * HOUR_MS));
    assert_eq!(cache.pick(&config, t).unwrap().name, "main", "oldest");
    cache
        .accounts
        .insert("main".into(), plan_entry(&setup, "main", t));
    assert_eq!(cache.pick(&config, t).unwrap().name, "alt");
    cache
        .accounts
        .insert("alt".into(), plan_entry(&setup, "alt", t));
    assert_eq!(cache.pick(&config, t), None);
}

// ---- the command --------------------------------------------------------------

#[test]
fn a_call_probes_at_most_one_account_and_then_none() {
    let setup = Setup::new("usage/plan.jsonl", "usage/no-plan.jsonl");
    let (cache, errors) = setup.refresh();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(setup.probes(), (1, 0));
    assert_eq!(
        setup.main.argv(),
        usage::PROBE_ARGS.map(str::to_owned).to_vec()
    );
    assert_eq!(
        setup.main.cwd(),
        std::fs::canonicalize(usage::dir(&setup.config_dir())).unwrap()
    );
    assert!(cache.accounts["main"].usage.is_some());
    assert!(!cache.accounts.contains_key("alt"));
    let (cache, _) = setup.refresh_probing();
    assert_eq!(setup.probes(), (1, 1));
    assert!(cache.accounts["alt"].no_plan);
    // Both fresh: nothing runs.
    let (cache, errors) = setup.refresh();
    assert!(errors.is_empty());
    assert_eq!(setup.probes(), (1, 1));
    assert_eq!(cache, Cache::read(&setup.cache()));
}

#[test]
fn a_failed_probe_is_not_retried_within_the_interval() {
    let setup = {
        let _guard = fake_claude::lock();
        Setup {
            home: tempfile::tempdir().unwrap(),
            main: Fake::new("claude", "echo 'cannot reach the service' >&2; exit 1"),
            alt: Fake::new("claude-alt", &cat("usage/plan.jsonl")),
        }
    };
    std::fs::create_dir_all(setup.config_dir()).unwrap();
    let (cache, errors) = setup.refresh();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].account.as_deref(), Some("main"));
    let main = &cache.accounts["main"];
    assert!(main.attempt_ms.is_some());
    assert_eq!(
        main.error.as_deref(),
        Some("/usage failed (exit 1): cannot reach the service")
    );
    setup.refresh_probing();
    assert_eq!(setup.probes(), (1, 1), "alt next, main not again");
    setup.refresh();
    assert_eq!(setup.probes(), (1, 1));
}

#[test]
fn a_held_lock_means_no_probe() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    let held = try_lock(&lock_path(&setup.cache())).unwrap().expect("free");
    assert!(try_lock(&lock_path(&setup.cache())).unwrap().is_none());
    let (cache, errors) = setup.refresh();
    assert!(errors.is_empty());
    assert_eq!(cache, Cache::default());
    assert_eq!(setup.probes(), (0, 0));
    // Free once every copy of its descriptor is closed: the next call
    // probes.
    drop(held);
    setup.refresh_probing();
    assert_eq!(setup.probes(), (1, 0));
}

#[test]
fn a_rate_limit_hold_is_honoured_by_the_command() {
    let setup = Setup::new("usage/odd.jsonl", "usage/plan.jsonl");
    let t = now_ms();
    // An old value, held for an hour, and a fresh alt: nothing is due.
    let mut main = plan_entry(&setup, "main", t - 3 * HOUR_MS);
    main.hold_until_ms = Some(t + HOUR_MS);
    setup.write_cache(&[("main", main), ("alt", plan_entry(&setup, "alt", t))]);
    let (cache, _) = setup.refresh();
    assert_eq!(setup.probes(), (0, 0));
    let report = usagecmd::report(&setup.config(), &cache, t, Vec::new());
    assert_eq!(
        report.accounts[0].rate_limited_until,
        Some((t + HOUR_MS) / 1000)
    );
    // A probe that says "rate limited until …" writes a hold.
    setup.write_cache(&[("alt", plan_entry(&setup, "alt", t))]);
    let (cache, _) = setup.refresh();
    assert_eq!(setup.probes(), (1, 0));
    let main = &cache.accounts["main"];
    assert!(main.last_known);
    assert!(main.rate_limited.is_some());
    assert!(
        main.hold_until_ms.unwrap() >= t + 300_000,
        "at least one interval"
    );
    // Even with the value gone stale, the hold keeps it from being probed.
    let mut old = main.clone();
    old.read_ms = Some(t - 3 * HOUR_MS);
    old.attempt_ms = Some(t - 3 * HOUR_MS);
    setup.write_cache(&[("main", old), ("alt", plan_entry(&setup, "alt", t))]);
    setup.refresh();
    assert_eq!(setup.probes(), (1, 0));
}

#[test]
fn the_json_repeats_what_claude_code_reported() {
    let setup = Setup::new("usage/plan.jsonl", "usage/no-plan.jsonl");
    let config = setup.config();
    let t = now_ms();
    let mut cache = Cache::default();
    let main = plan_entry(&setup, "main", t - 60_000);
    let resets = main.usage.as_ref().unwrap().limits[0].resets_at_ms.unwrap();
    cache.accounts.insert("main".into(), main);
    let json: Value = serde_json::from_str(&usagecmd::to_json(&usagecmd::report(
        &config,
        &cache,
        t,
        Vec::new(),
    )))
    .unwrap();
    let main = &json["accounts"][0];
    assert_eq!(main["account"], "main");
    assert_eq!(main["planData"], true);
    assert_eq!(main["stale"], false);
    assert_eq!(main["lastKnown"], false);
    assert_eq!(main["readAt"], (t - 60_000) / 1000);
    assert_eq!(main["probedAt"], (t - 60_000) / 1000);
    assert_eq!(main["rateLimitedUntil"], Value::Null);
    assert_eq!(main["lastError"], Value::Null);
    assert_eq!(
        main["limits"][0],
        json!({
            "kind": "session", "group": "session", "percent": 24,
            "resetsAt": resets / 1000, "severity": "normal",
            "model": null, "surface": null, "active": true
        })
    );
    assert_eq!(main["limits"][1]["kind"], "weekly_all");
    assert_eq!(main["limits"][2]["kind"], "weekly_scoped");
    assert_eq!(main["limits"][2]["model"], "Fable");
    assert_eq!(main["extraUsage"]["enabled"], false);
    // Never asked yet: still listed, with what is known.
    let alt = &json["accounts"][1];
    assert_eq!(alt["account"], "alt");
    assert_eq!(alt["planData"], Value::Null);
    assert_eq!(alt["limits"], json!([]));
    assert_eq!(alt["readAt"], Value::Null);
    assert_eq!(json["errors"], json!([]));
    // No plan data, and an old value that is stale.
    let mut alt = setup.entry("alt");
    alt.record(
        Ok(usage::parse_probe(&common::fixture("usage/no-plan.jsonl"), t, Clock::UTC).unwrap()),
        t,
        MIN,
    );
    cache.accounts.insert("alt".into(), alt);
    let report = usagecmd::report(&config, &cache, t + 20 * 60_000, Vec::new());
    assert_eq!(report.accounts[1].plan_data, Some(false));
    assert!(report.accounts[0].stale, "older than twice five minutes");
    // Floats stay floats; `kind` and `severity` are not renamed.
    let odd = usage::parse_probe(&common::fixture("usage/odd.jsonl"), t, Clock::UTC).unwrap();
    let mut e = setup.entry("main");
    e.record(Ok(odd), t, MIN);
    cache.accounts.insert("main".into(), e);
    let json: Value = serde_json::from_str(&usagecmd::to_json(&usagecmd::report(
        &config,
        &cache,
        t,
        Vec::new(),
    )))
    .unwrap();
    let main = &json["accounts"][0];
    assert_eq!(main["limits"][0]["percent"], 81.6);
    assert_eq!(main["limits"][0]["severity"], "warning");
    assert_eq!(main["lastKnown"], true);
    assert_eq!(main["stale"], true);
}

#[test]
fn the_text_has_one_line_per_account() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    let config = setup.config();
    let t = now_ms();
    let mut cache = Cache::default();
    assert_eq!(usagecmd::to_text(&config, &cache, t), "main  …\nalt   …\n");
    cache
        .accounts
        .insert("main".into(), plan_entry(&setup, "main", t));
    let mut alt = setup.entry("alt");
    alt.record(Err("/usage timed out after 20s".into()), t, MIN);
    cache.accounts.insert("alt".into(), alt);
    assert_eq!(
        usagecmd::to_text(&config, &cache, t),
        "main  5h 24% · 7d 12%\nalt   — · /usage timed out after 20s\n"
    );
    assert_eq!(
        usagecmd::to_text(&config, &cache, t + 20 * 60_000)
            .lines()
            .next(),
        Some("main  5h 24% · 7d 12% · 20m ago")
    );
}

// ---- the TUI shares the cache ----------------------------------------------

fn job(setup: &Setup, name: &str, forced: bool) -> UsageJob {
    UsageJob {
        account: setup.config().account(name).unwrap().clone(),
        dir: usage::dir(&setup.config_dir()),
        cache: setup.cache(),
        interval: Duration::from_secs(300),
        forced,
    }
}

/// [`usagecache::run_job`] after a lock this process held was released:
/// again, after a short sleep, while it finds the lock held, for at most
/// [`LOCK_FREED`].
fn run_job_freed(job: &UsageJob) -> (Option<PathBuf>, UsageOutcome) {
    let deadline = Instant::now() + LOCK_FREED;
    loop {
        let out = usagecache::run_job(&CliRunner::new(), job, Clock::UTC);
        if out.1 != UsageOutcome::Busy || Instant::now() >= deadline {
            return out;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_tuis_job_takes_a_fresh_cached_value_and_probes_a_due_one() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    let t = now_ms();
    let main = plan_entry(&setup, "main", t - 120_000);
    setup.write_cache(&[("main", main.clone())]);
    let (_, outcome) =
        usagecache::run_job(&CliRunner::new(), &job(&setup, "main", false), Clock::UTC);
    assert_eq!(outcome, UsageOutcome::Cached(main.clone()));
    assert_eq!(setup.probes(), (0, 0));
    // `r`: a value older than a minute is asked again.
    let (folder, outcome) = run_job_freed(&job(&setup, "main", true));
    assert!(
        matches!(outcome, UsageOutcome::Probed(Ok(_))),
        "{outcome:?}"
    );
    assert!(folder.is_some());
    assert_eq!(setup.probes(), (1, 0));
    // A due account is probed and its result written for `tower usage`.
    let (_, outcome) = run_job_freed(&job(&setup, "alt", false));
    assert!(matches!(outcome, UsageOutcome::Probed(Ok(_))));
    assert_eq!(setup.probes(), (1, 1));
    let cache = Cache::read(&setup.cache());
    assert!(cache.accounts["alt"].read_ms.unwrap() >= t);
    assert!(cache.accounts["main"].read_ms.unwrap() >= t);
    // The lock held elsewhere: no probe.
    let _held = try_lock(&lock_path(&setup.cache())).unwrap().unwrap();
    let (_, outcome) =
        usagecache::run_job(&CliRunner::new(), &job(&setup, "alt", true), Clock::UTC);
    assert_eq!(outcome, UsageOutcome::Busy);
    assert_eq!(setup.probes(), (1, 1));
}

fn app(setup: &Setup) -> App {
    let config = Config::parse(
        &format!("{}\n", setup.config_text()).replace("[usage]\n", "[usage]\nshow = true\n"),
        setup.home.path(),
    )
    .unwrap();
    let mut app = App::new(
        config,
        setup.home.path().to_path_buf(),
        Sidecar::default(),
        Box::new(common::NoEnviron),
    );
    app.set_config_dir(&setup.config_dir());
    app
}

fn probe_jobs(effects: &[Effect]) -> Vec<UsageJob> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::ProbeUsage(job) => Some(job.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn the_tui_honours_a_hold_written_by_the_command() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    let t = now_ms();
    let mut main = plan_entry(&setup, "main", t - 3 * HOUR_MS);
    main.hold_until_ms = Some(t + HOUR_MS);
    setup.write_cache(&[("main", main)]);
    let mut app = app(&setup);
    let now = Instant::now();
    let jobs = probe_jobs(&app.tick(now));
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].cache, setup.cache());
    let (folder, outcome) = usagecache::run_job(&CliRunner::new(), &jobs[0], Clock::UTC);
    assert!(matches!(outcome, UsageOutcome::Cached(_)));
    app.usage_finished(&jobs[0], folder, outcome);
    assert!(matches!(
        app.usage_shown("main", t),
        Some(Shown::Plan { stale: true, .. })
    ));
    // alt next; main stays held for the hour, `r` included.
    let jobs = probe_jobs(&app.tick(now));
    assert_eq!(jobs[0].account.name, "alt");
    app.usage_received("alt", Err("x".into()), now, t);
    app.handle_key(common::ch('r'));
    for later in [now, now + Duration::from_secs(1800)] {
        let names: Vec<String> = probe_jobs(&app.tick(later))
            .iter()
            .map(|j| j.account.name.clone())
            .collect();
        assert!(!names.contains(&"main".to_owned()), "{names:?}");
    }
    assert_eq!(setup.probes(), (0, 0));
}

#[test]
fn the_tui_asks_again_soon_when_the_lock_is_held() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    let mut app = app(&setup);
    let now = Instant::now();
    let jobs = probe_jobs(&app.tick(now));
    assert_eq!(jobs[0].account.name, "main");
    app.usage_finished(&jobs[0], None, UsageOutcome::Busy);
    assert!(!app.usage_board().get("main").unwrap().running());
    // alt is asked meanwhile; main again once the retry wait is over.
    let jobs = probe_jobs(&app.tick(now));
    assert_eq!(jobs[0].account.name, "alt");
    app.usage_finished(&jobs[0], None, UsageOutcome::Busy);
    assert!(probe_jobs(&app.tick(now + LOCK_RETRY - Duration::from_millis(1))).is_empty());
    let jobs = probe_jobs(&app.tick(now + LOCK_RETRY + Duration::from_millis(200)));
    assert_eq!(jobs[0].account.name, "main");
    assert!(!jobs[0].forced, "a retry is no `r`");
}

#[test]
fn a_cached_value_newer_than_the_tuis_own_is_taken_and_scheduled() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    let mut app = app(&setup);
    let now = Instant::now();
    let t = now_ms();
    let jobs = probe_jobs(&app.tick(now));
    // Two minutes old: due again three minutes from now.
    let cached = plan_entry(&setup, "main", t - 120_000);
    app.usage_finished(&jobs[0], None, UsageOutcome::Cached(cached));
    match app.usage_shown("main", t) {
        Some(Shown::Plan {
            stale: false,
            snapshot,
            ..
        }) => assert_eq!(snapshot.at_ms, t - 120_000),
        other => panic!("{other:?}"),
    }
    let jobs = probe_jobs(&app.tick(now));
    assert_eq!(jobs[0].account.name, "alt");
    app.usage_received("alt", Err("x".into()), now, t);
    assert!(probe_jobs(&app.tick(now + Duration::from_secs(170))).is_empty());
    let due = probe_jobs(&app.tick(now + Duration::from_secs(181)));
    assert_eq!(due[0].account.name, "main");
}

// ---- the binary ----------------------------------------------------------------

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn inside_a_claude_code_session_it_refuses_with_exit_4() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    for args in [&["usage"][..], &["usage", "--json"]] {
        let out = setup.run(args, &[("CLAUDECODE", "1")]);
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        assert!(out.stdout.is_empty());
        let err = stderr(&out);
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.starts_with("tower: `tower usage` does not run inside a Claude Code session"));
    }
    assert_eq!(setup.probes(), (0, 0));
    assert!(!setup.cache().exists());
    // An empty value is not a session.
    let out = setup.run(&["usage", "--json"], &[("CLAUDECODE", "")]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn the_binary_prints_json_and_probes_one_account() {
    let setup = Setup::new("usage/plan.jsonl", "usage/no-plan.jsonl");
    let out = setup.run(&["usage", "--json"], &[]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["accounts"][0]["account"], "main");
    assert_eq!(json["accounts"][0]["limits"][0]["percent"], 24);
    assert_eq!(json["accounts"][1]["account"], "alt");
    assert_eq!(json["accounts"][1]["planData"], Value::Null);
    assert_eq!(setup.probes(), (1, 0));
    let out = setup.run(&["usage"], &[]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "main  5h 24% · 7d 12%\nalt   —\n"
    );
    assert_eq!(setup.probes(), (1, 1));
}

#[test]
fn bad_arguments_and_config_exit_2_and_help_lists_usage() {
    let setup = Setup::new("usage/plan.jsonl", "usage/plan.jsonl");
    let out = setup.run(&["usage", "--yaml"], &[]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains("see `tower usage --help`"), "{err}");
    let out = setup.run(&["usage", "--help"], &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("Usage: tower usage [--json]"));
    let out = setup.run(&["--help"], &[]);
    let help = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(help.contains("tower usage [--json]"), "{help}");
    assert!(help.contains("\n  usage          Print each account's plan limits"));
    // A broken config.
    let out = {
        std::fs::write(
            setup.config_dir().join("config.toml"),
            "[usage]\nrefresh_secs = 5\n",
        )
        .unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tower"));
        cmd.arg("usage")
            .env_clear()
            .env("HOME", setup.home.path())
            .env("XDG_CONFIG_HOME", setup.home.path().join(".config"))
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(setup.probes(), (0, 0));
}

#[test]
fn features_name_usage() {
    assert!(watchtower::status::FEATURES.contains(&"usage"));
}
