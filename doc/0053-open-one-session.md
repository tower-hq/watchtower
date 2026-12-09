# 0053. `tower open`: start tower on one session, and `--solo`

- Status: Accepted · 2026-12-01 · `features` gains `"send-other-build"` by [0057](0057-send-to-another-build.md)
- Related: [0001](0001-thin-wrapper-over-claude-cli.md), [0003](0003-accounts-and-session-ownership.md), [0005](0005-attach-and-detach.md), [0007](0007-visual-only-attention.md), [0010](0010-orchestrator.md), [0011](0011-keybindings.md), [0016](0016-do-not-change-claude-code-defaults.md), [0017](0017-ownership-evidence-rules.md), [0018](0018-account-groups-and-handoff-guard.md), [0037](0037-git-summary-and-shell.md), [0044](0044-orchestrator-starts-and-wakes-sessions.md), [0045](0045-workspace-style.md), [0052](0052-remote-hosts.md) (draft), [CLI reference](reference/claude-code-cli.md)
- Amends: the `tower status --json` object of [0010](0010-orchestrator.md) (a `features` field); [0044](0044-orchestrator-starts-and-wakes-sessions.md), whose session matching and listing `tower open` shares; [0045](0045-workspace-style.md), whose pane `--solo` shows alone, without its 100 × 24 minimum

## Context

A companion app runs tower over SSH (`ssh -t host tower …`, a non-login shell,
`TERM=xterm-256color`, any size) and wants to show one session: either tower
opened on it, or only that session's terminal inside a pane of its own. Today a
session is opened only by picking it in tower's list. The app also needs to know
whether the tower it reached can do this.

`tower wake` ([0044](0044-orchestrator-starts-and-wakes-sessions.md)) already
finds a session from the command line: one poll of every account, merged with
the TUI's owner rules, then the row whose short id or `sessionId` is the
argument, else the only row with exactly that name. The workspace's pane
([0045](0045-workspace-style.md)) already runs the owner's `claude attach` in a
PTY, and zoom already draws it alone with one footer row.

## Decision

**`tower open <id or name> [--account <name>] [--solo]`** starts the TUI on one
session, as if the user had picked it.

- **Matching** is `tower wake`'s, with its code (`wake::find`, `wake::owner`,
  one shared listing): the short id as `tower status --json` and `claude agents`
  show it, the `sessionId`, or the exact name, across every account tower polls.
  `--account` is only for a session whose owner is unknown, under the same rules
  as `wake` (refused when it differs from a known owner, and for an unknown owner
  while the accounts span groups without `allow_cross_group_handoff`,
  [0018](0018-account-groups-and-handoff-guard.md)).
- **Before anything is drawn** the session is resolved. An account whose command
  is not on `PATH` fails to list like any other, as it does in tower's list: the
  session is resolved from the accounts that did list. Only the command that
  attaches it, the owner's (or `--account`'s for an unknown owner), must be found
  on `PATH`. Errors are one line on stderr, and nothing is drawn:
  - 2: bad arguments (with a pointer to `tower open --help`), the config, an
    unknown `--account`, or the attaching account's command not found on `PATH`
    (the line names the account and the command);
  - 4: refused: not found, several sessions with the name (their ids named), an
    interactive or id-less row, the owner unknown without `--account`, or another
    account than the owner's. When an account was not listed, the line ends
    `(not listed: alt)`, with `` (`claude-alt` not on PATH) `` after a name
    whose command is missing. So a session whose owner's command is missing,
    and which no other account lists, is "not found", exit 4;
  - 1: no account could be listed, whatever the reason (commands missing
    included).
  - An account that did not list also leaves the owners of the other rows
    open to doubt, as in the TUI ([0017](0017-ownership-evidence-rules.md)): a
    row tower has no record for may be refused as owner unknown, and
    `--account` names it.
- **Then the normal UI starts**, with no welcome window, and waits for its own
  polls to list the row (up to 15 s; if it never shows, the status line says so
  and the list stays usable). Once it is listed and no window or attach is in the
  way, the row is selected (a folded group opened) and:
  - **workspace style, drawn (100 × 24 or larger):** a running row attaches in the
    pane and its terminal gets the keys, as `Enter` on it does;
  - **list style, or a terminal below 100 × 24:** a running row gets `Enter`'s
    checked attach, the hand-over of [0005](0005-attach-and-detach.md); on detach
    the list shows with the row selected;
  - **no live process** (stopped, done): the row is only selected and shows as when
    it is picked by hand (the pane's `Enter wakes it here`, the dashboard's
    details); `Enter` wakes it as usual. So does a row tower is working on.
  - With `--account` for an unknown owner, that account's command attaches,
    through the checked attach, and the answer is recorded as `asked`, as the
    account picker's would be ([0003](0003-accounts-and-session-ownership.md)).
  - From there everything works as usual: other rows, the list, help, quit.

**`--solo`: one session, no list**, for an app that embeds tower in a pane.

- The workspace's pane, whatever `[ui] style` says (in memory only; nothing is
  written, and a reloaded config keeps it), filling the terminal as zoom does,
  with one footer row (a `SOLO` chip, the status line, the keys that end it). No
  list, card bar or Home; their keys (moving, `Tab`, `/`, `p`, `i`, `h`), zoom
  (`z`, `F2`), and the keys about other sessions or the layout (`n`, `o`, `R`,
  `c`, `Ctrl+U`, `Space`, `→`) do nothing. The row's own keys work where the list
  would have them (the session's panel): `Enter`, `s`, `d`, `a`, `e`, `t`, `m`,
  `P`, `U`, `!`, `r`, `?`, `q`.
- **Leaving.** `Ctrl+Z` and `F12`, which give the list the keys in the workspace,
  end tower with exit 0, from the terminal, the shell or the panel, as do `q` and
  `Ctrl+C` where the list would have the keys (with the hand-off question while
  one runs). When the session goes away (its terminal client ends by itself, or
  it leaves the listing), tower shows `… ; tower ends` for 1.5 s and exits 0. A
  terminal that cannot start at all ends it with exit 1.
- **Resize** works as in the pane: the PTY follows the caller's size.
- **Size.** No 100 × 24 minimum. Below 40 × 10 tower draws only `too small: tower
  needs 40x10 (now W×H)`; the pane keeps its last size and its client meanwhile.
- **A stopped session** shows the pane's "wake it here" panel with its details;
  `Enter` wakes it there through the checked attach.
- Everything else is unchanged: the owner's command
  ([0003](0003-accounts-and-session-ownership.md)), the `!` shell
  ([0037](0037-git-summary-and-shell.md), [0045](0045-workspace-style.md)), the
  clipboard, `[ui] mouse`, and attention stays visual
  ([0007](0007-visual-only-attention.md)).

**`tower status --json` gains `"features": ["open", "open-solo"]`**, a top-level
array next to `config`, so a program can tell what this tower can do before it
runs it. The list is one constant (`status::FEATURES`) with a test; a later
capability adds its name there and its decision says so. The text form of
`tower status` is unchanged.

**Help.** `tower --help` lists `open` under Commands in one line; `tower open
--help` prints its usage.

**Over SSH.** Tower changes nothing in its environment for this. A non-login
shell's `PATH` may lack an account's command. When it is the command that would
attach the session, `tower open` says which and exits 2 before drawing; another
account's missing command only keeps that account from being listed.

## Consequences

- A companion app runs `ssh -t host tower open <id> --solo` and gets the session's
  real terminal, with tower's account routing, or `tower open <id>` for the whole
  tower on that session. Its exit code says how it ended.
- `tower open` and `tower wake` cannot drift in what a session name or an owner
  means: they run the same code.
- A user can type `tower open fix-flaky-test` instead of finding the row.
- A host where one account's command is missing still opens the other accounts'
  sessions, as plain `tower` still lists them; only that account's sessions are
  out of reach, and the refusal says why.
- Exit 1 for a listing that failed everywhere differs from `tower wake`, which
  refuses that case with 4 ([0044](0044-orchestrator-starts-and-wakes-sessions.md));
  for `open`, which starts nothing, a listing failure is a failure, not a refusal.

## Alternatives considered

- **A partial name match.** Simpler to type, but `wake` matches the exact name, and
  two commands that pick different sessions for the same word would surprise the
  app and the user alike.
- **`--solo` as zoom started from `open`.** Zoom ends when the keys leave the
  terminal and on `Ctrl+Z`, and the dashboard takes over below 100 × 24; solo
  needs none of that, so it is its own layout over the same pane.
- **Ending `--solo` with the session's exit code, or 1 when its client fails.**
  The app only needs to know that the session's terminal is gone; a non-zero exit
  of `claude attach` at a session's end is not something tower can tell from a
  failure.
- **Waking a stopped session at once.** It would use quota on a mere look; `Enter`
  wakes it, as in the list.

## Related

The remote-hosts draft [0052](0052-remote-hosts.md) could use
`tower open <id> --solo` over `ssh -t` as its attach: the remote tower picks the
owner's command and the local tower only shows a PTY, so no remote command is named
by the local side.

## Open items

- Not yet run over a real `ssh -t` from the companion app; the tests use a PTY and a
  fake `claude`.
