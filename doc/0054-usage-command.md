# 0054. `tower usage`: each account's plan limits for a polling client

- Status: Accepted · 2026-12-04
- Related: [0001](0001-thin-wrapper-over-claude-cli.md), [0002](0002-tech-stack-and-files.md), [0003](0003-accounts-and-session-ownership.md), [0007](0007-visual-only-attention.md), [0010](0010-orchestrator.md), [0016](0016-do-not-change-claude-code-defaults.md), [0043](0043-plan-usage-display.md), [0044](0044-orchestrator-starts-and-wakes-sessions.md), [0053](0053-open-one-session.md), [reference](reference/claude-code-cli.md#plan-usage-limits)
- Amends: [0043](0043-plan-usage-display.md) rule 1 (running `tower usage` is an opt-in of its own) and rule 6 (a command other than `tower status` prints usage; the orchestrator still gets none), and its schedule (the TUI shares a cache and a lock with the command); [0002](0002-tech-stack-and-files.md) (two files next to `state.json`); the `features` of `tower status --json` ([0053](0053-open-one-session.md)) gain `usage`

## Context

A client that polls `tower usage --json` over SSH every 5 seconds wants each
account's plan limits, to show them. Today it learns them by running small
model calls of its own per account, which cost tokens. Tower already reads the
limits for its display ([0043](0043-plan-usage-display.md)) with Claude Code's
`/usage` as a local command: no model turn and no tokens.

The client asked for the limits in `tower status --json`. The owner decided on
2026-12-04 to give them a command of their own instead, and to keep them away
from agents:

- [0043](0043-plan-usage-display.md) rule 6 says `tower status [--json]` runs no
  probe and has no usage fields: it is what the orchestrator reads
  ([0010](0010-orchestrator.md)), and rule 4 says usage feeds nothing in tower,
  the orchestrator included.
- Claude Code sets `CLAUDECODE` (not empty) in every process its tools run.

A probe is a short Claude Code process of a few hundred MB that takes about two
seconds, and Claude Code's usage endpoint is rate limited itself, so a call every
5 seconds cannot probe every account each time.

## Decision

**`tower usage [--json]`** prints every configured account's plan limits, in
config order.

- **Not for agents.** With `CLAUDECODE` set and not empty, it prints one line on
  stderr and exits 4, before it reads anything. This stops an agent from running
  it by accident; it does not stop one that unsets the variable, and it is not
  meant to. The orchestrator's instructions do not mention the command, and
  `tower status --json` still has no usage fields (rule 6 stands for it).
- **Running it is the opt-in.** `[usage] show` does not gate it (rule 1 amended
  for this command only); the display stays off by default. `refresh_secs`, the
  hold rules and the staleness rule of 0043 apply unchanged.
- **A shared cache.** `<config dir>/usage.json` holds, per account name, the
  parsed values and when they were read, when a probe last started, the last
  error, whether Claude Code showed its last-known numbers, the stated rate limit
  and the hold it puts on the next probe, and the account's command (an entry
  written for another command is ignored). Every probe writes it, the command's
  and the TUI's. It is written atomically (a temp file, fsync, rename) with mode
  `0600`, and read leniently: a missing or corrupt file is an empty cache, a
  corrupt entry is left out. It is not in the `usage/` folder, which stays empty
  because the probe runs there.
- **A probe lock.** `<config dir>/usage.json.lock`, an `flock` held for a probe
  and its cache writes, so one probe runs at a time across every tower on the
  machine. It is taken without waiting.
- **At most one probe per call.** An account is due when its value is missing or
  older than `refresh_secs`, no hold is in force, and no probe for it started
  within `refresh_secs` (a failing account is not asked again every 5 seconds). A
  call probes the due account with the oldest value (a missing one first, ties in
  config order), synchronously, with 0043's probe (same flags, folder and 20 s
  kill, no inherited `CLAUDE_CONFIG_DIR`). When the lock is held elsewhere it
  probes nothing. Everything else comes from the cache. A call that probes
  nothing reads no listing and starts no process.
- **The TUI shares it** while `[usage] show` is on. When its schedule makes an
  account due, its worker takes the lock without waiting; if another process holds
  it, the account is asked again 5 s later. Under the lock it reads the cache:
  a value that is not due (for `r`, one younger than a minute) or a hold is taken
  instead of probing, and the next probe is scheduled one interval after the
  cache's last answer or attempt; otherwise it probes and writes the attempt and
  the result. A cached value replaces the TUI's own only when it is newer. A lock
  or cache it cannot use does not stop its probe. Turning the display off forgets
  the TUI's values but leaves the cache, which the command still uses.
- **`--json`**: `{"accounts": [...], "errors": [...]}`, in `tower status --json`'s
  camelCase. Each account: `account`; `planData` (`true` with limits, `false`
  when `usage_report` was `null`, `null` before any answer); `limits`, in Claude
  Code's order, each with `kind`, `group`, `severity` and `active` as reported,
  `percent` as reported (a whole number as an integer), `resetsAt` in Unix
  seconds, and the `model` or `surface` of a scoped limit; `extraUsage` when
  reported (`enabled`, `monthlyLimit`, `usedCredits`, `utilization`,
  `currency`); `readAt` (Unix seconds of the value); `stale` by 0043's rule;
  `lastKnown`; `rateLimitedUntil` (Unix seconds of the hold in force);
  `probedAt` (the last attempt); `lastError`. An account with no value yet is
  listed with what is known. Nothing is renamed or mapped (rule 2): no `fiveHour`
  or `sevenDay`. `errors` is what went wrong in this call: the probe it ran
  (`account` and `error`), or the cache or the lock (`account: null`).
- **Text**: one line per account, as in the header, `main  5h 24% · 7d 12%`, with
  ` · 20m ago` when stale, `…` before the first answer, `—` without plan data and
  `— · <error>` after a failure with no earlier value. This call's errors go to
  stderr.
- **Exit codes**: 0 printed (also when some accounts have no value), 2 bad
  arguments, no home or a bad config, 4 inside a Claude Code session; 1 only
  when the output cannot be written. A bad argument is one line on stderr
  pointing to `tower usage --help`.
- **Discovery.** `"usage"` joins `features` in `tower status --json`; `tower
  --help` lists `usage` under Commands in one line, and `tower usage --help`
  prints its usage.

## Consequences

- The client stops its own model calls: tower's probe costs no tokens. Polled
  every 5 seconds with the default interval, each account is probed about every
  five minutes, one at a time, and most calls only read a small file.
- With the display on, the TUI and the command share their probes, so turning it
  on adds no probes, and `r` in the TUI also refreshes what the command prints.
- A call that probes waits for it (about two seconds, at most 20). Calls meanwhile
  find the lock held and print the cache at once.
- Agents can still read the numbers by other means (the file, or unsetting
  `CLAUDECODE`); the guard keeps an ordinary agent from stumbling on them, and
  nothing in tower hands them to the orchestrator.
- Two more files under the config dir. A rename of an account keeps no cache;
  a changed command starts a new entry.

## Alternatives considered

- **Usage in `tower status --json`**, as the client asked. Rejected by the
  owner: it is the orchestrator's command, and 0043 rule 6 keeps usage out of it.
- **Probing every account on each call.** Several processes of a few hundred MB
  every 5 seconds, against a rate-limited endpoint; 0043 probes one at a time.
- **A background daemon** that keeps the cache fresh. A process tower would have
  to start, supervise and stop, which it does nowhere else; the command and the
  TUI keep the cache fresh enough between them.
- **Waiting for the lock.** A polling client would pile up calls behind a 20 s
  probe; printing the cache at once is what it needs.
- **The cache in `state.json`.** Its merge-on-save rules and 2 s lock are for
  session records; a separate file keeps usage out of everything else tower
  reads, the orchestrator's `tower status` included.

## Open items

- Not yet run from the client over SSH; the tests use a fake `claude`.
