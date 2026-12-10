# 0055. `tower answer` and `tower send`: a session's permission prompt and next prompt from the command line

- Status: Accepted · 2026-12-04 · the hint row found by `Esc to cancel` among its parts, 2026-12-08 · `Esc to cancel` matched with ASCII case ignored, 2026-12-10 · questions (`--choose`, `--text`), `kind` in `--show` and plan approval refused by [0056](0056-answer-questions.md) · `tower send` to a row busy only with background work confirmed as an idle one, 2026-12-08 · `tower send` types into an attach when `--resume` refuses a session on another Claude Code build, with exit 6, by [0057](0057-send-to-another-build.md)
- Related: [0001](0001-thin-wrapper-over-claude-cli.md), [0003](0003-accounts-and-session-ownership.md), [0007](0007-visual-only-attention.md), [0010](0010-orchestrator.md), [0014](0014-v1-scope.md), [0016](0016-do-not-change-claude-code-defaults.md), [0017](0017-ownership-evidence-rules.md), [0018](0018-account-groups-and-handoff-guard.md), [0025](0025-session-terminal-size-for-logs.md), [0040](0040-quick-reply.md), [0044](0044-orchestrator-starts-and-wakes-sessions.md), [0045](0045-workspace-style.md), [0053](0053-open-one-session.md), [CLI reference](reference/claude-code-cli.md#answering-a-permission-prompt-through-an-attach)
- Amends: the non-goal "PTY handling" of [0014](0014-v1-scope.md) (a second, headless use of the PTY client); [0045](0045-workspace-style.md), whose PTY client and `vt100` screen these commands reuse without a pane; the `features` of `tower status --json` ([0010](0010-orchestrator.md), [0053](0053-open-one-session.md)), which gain `"answer"` and `"send"`

## Context

A companion app on another machine runs tower over SSH. It answers a session's
permission prompt and sends a session its next prompt by reading Claude Code's screen
itself, and wants tower to do both, with tower's account routing and without a screen
of its own. What Claude Code does (verified 2.1.336,
[reference](reference/claude-code-cli.md#answering-a-permission-prompt-through-an-attach)):

- The permission dialog takes the prompt box's place. A digit chooses its option at once,
  whatever is highlighted; `Enter` chooses the highlighted one, which another attached
  client may have moved; `Esc` declines. The options differ per prompt ("No" is option 4
  of a Bash prompt and 3 of a Write prompt), and every option but "Yes" and "No" writes a
  permission rule or changes the session's permission mode.
- `--resume <sessionId> <text>` without `--bg`, from a terminal, gives a live idle session
  the text as its next prompt and queues it behind a busy session's turn, then turns into
  an attach. On a stopped session it opens a foreground copy without the session's saved
  options. Behind a permission dialog the text only waits. A trust dialog declined there
  exits 0 with nothing sent.
- An attach resizes the session's terminal to the client's size, and the session keeps
  the last client's size.

## Decision

**Both commands.** Matching, owners and `--account` are `tower wake`'s and `tower
open`'s, with their code ([0044](0044-orchestrator-starts-and-wakes-sessions.md),
[0053](0053-open-one-session.md)): one poll of every account, the short id, the
`sessionId` or the exact name, the owner's command ([0003](0003-accounts-and-session-ownership.md)),
`--account` only for an unknown owner (recorded as `asked`), within the group guard of
[0018](0018-account-groups-and-handoff-guard.md); the owner's command must be on `PATH`.

- **Refused inside a Claude Code session**: with `CLAUDECODE` set and not empty, one line
  and exit 4, before anything runs. Otherwise any agent on the machine could approve
  another session's prompts, which Claude Code never allows by message. This stops
  accidents, not a determined agent, which can unset the variable. Neither command is
  named in the orchestrator's instructions.
- **The PTY** is the workspace style's client and its `vt100` screen
  ([0045](0045-workspace-style.md)), without a pane (`headless`): `TERM=xterm-256color`,
  no `TERM_PROGRAM` or other variable that names a terminal, never a mouse sequence. It
  has the session's **current size**, read as [0025](0025-session-terminal-size-for-logs.md)
  reads it, so other attached clients see no change; 50 × 200, the size before any
  attach, when it cannot be read. It is closed when done (hang-up, then reaped); the
  session keeps running.
- **Exit codes**: 0 done; 1 failed (the attach or `--resume` failed or timed out, the
  result could not be confirmed, no account could be listed); 2 bad arguments, config,
  an unknown `--account`, the owner's command not on `PATH`; 4 refused (not found,
  several matches, owner unknown or another account, inside Claude Code, the folder
  gone); 5 the session is not in a state for it. Every non-zero exit is one line on
  stderr, except on `tower send`'s wake path, which prints what `tower wake` prints. Each
  command takes about 15 s at most. *Amended by [0057](0057-send-to-another-build.md):*
  `tower send` also exits 6 when the session runs another Claude Code build and tower typed
  nothing, and takes about 30 s at most when it types into an attach.

**`tower answer <id or name> (--option <n|yes|no> [--expect <text>] | --show)
[--account <name>]`**

1. The row must be live, `status: waiting`, `waitingFor: "permission prompt"`;
   otherwise 5, `no permission prompt waiting (<state>/<status>[/<waitingFor>])`.
2. `<owner> attach <id>` in the PTY. Within 5 s the dialog must show, the same twice in a
   row. It is read bottom-up (`permission::parse`): the hint row starting with `Esc to
   cancel` right above the bottom rule; above it, after blank rows and an `↑ N more
   lines` row, the options `^ (❯| ) (\d+)\. (.*)` numbered from 1, six-space continuation
   rows joined into the label by single spaces; directly above them the question, ending
   in `?`; the top is the nearest row of `─` alone, as wide as the bottom rule. With no
   such row the top is cut off. Anchoring on the hint and the bottom rule keeps a
   numbered list in the conversation from being taken for the options.
   *Amended 2026-12-08:* the hint row is the one with `Esc to cancel` as one of its
   ` · `-separated parts, wherever it is in the row. Claude Code 2.1.339 puts it last
   (`Tab to amend · ctrl+x r to report unwanted prompt · Esc to cancel`), on a plain
   prompt and on one a `PreToolUse` hook asked for in auto mode
   ([reference](reference/claude-code-cli.md#answering-a-permission-prompt-through-an-attach));
   tower 0.7.3 found no prompt there. It must still be the row right above the bottom
   rule, so a line in the conversation that mentions it is not taken for the hint.
   *Amended 2026-12-10:* that part is `Esc to cancel` with ASCII case ignored. Claude Code
   2.1.341 writes the hint row in lowercase (`tab to amend · ctrl+x r to report unwanted
   prompt · esc to cancel`), on a plain prompt and on one a hook asked for
   ([reference](reference/claude-code-cli.md#answering-a-permission-prompt-through-an-attach));
   tower 0.7.5 found no prompt there. The rest stands: the hint is the row right above the
   bottom rule, with the numbered options and the question ending in `?` above it, and the
   top rule bounds the dialog when it is on the screen; so a sentence in the conversation
   is still not taken for a dialog.
3. `--option` is a number, or `yes` / `no` in any case for the option labelled exactly
   `Yes` / `No`. **Only an option labelled exactly `Yes` or `No` is pressed**: any other
   is 5, `option 2 is "Yes, and always allow …"; tower answers only Yes or No (0016)`;
   so is a number not shown.
4. `--expect <text>`: the dialog's text from below its top through the question, with
   the `│ ` gutters stripped and the `╌` rules left out, joined, must contain the text,
   all whitespace removed from both (a long path is cut mid-word where its row ends). No
   match is 5; when the top is cut off the line says so, with the session's size.
5. The screen is read again right before the key: the same dialog. Then **the digit
   alone** is sent: never `Enter`, which takes the highlight, never `Esc`.
6. Confirmed when the dialog has left the screen (3 s) and the owner's listing shows the
   row without `waitingFor` (5 s; a new, different dialog already on the screen counts
   too). Then `answered <id> · <name>: <n>. <label>`, exit 0; otherwise 1 with what was
   seen.
7. `--show` presses nothing and prints JSON in the naming of `tower status --json`: `id`,
   `sessionId`, `name`, `account`, `lines` (the dialog's text rows, gutters stripped),
   `question`, `options` (`number`, `label`, `pressable`) and `cutOff`.
   *Amended by [0056](0056-answer-questions.md):* the JSON starts with `"kind":
   "permission"`, the other fields unchanged; `tower answer` also answers the question
   tool's dialog (`--choose`, `--text`, `kind: "question"`), and refuses plan approval,
   which Claude Code lists as a `permission prompt` too, with exit 5.

**`tower send <id or name> [--account <name>] (--text <text> | -- <text>)`**. The text
follows `wake --text`'s rules: trimmed, at most 100 KiB, no NUL, not blank (exit 2).

- **No live process** (stopped, done, failed): exactly `tower wake --text`
  (`control::run_wake`): `--resume <sessionId> --bg -- <text>`, its checks, output
  (`woke …`) and exit codes, 3 for an untrusted folder included. Never `--resume` without
  `--bg` there.
- **Live and waiting** (`status: waiting` or any `waitingFor`): 5, `<name> is waiting on a
  <waitingFor>; answer it first`.
- **Live, idle or busy**: `<owner> --resume <sessionId> -- <text>` (no `--bg`; always
  `--`) in the row's `cwd`, in the PTY. Its exit code says nothing, so:
  - idle: confirmed when the owner's listing shows the row busy, waiting, or in another
    state (10 s); busy: when the screen shows `Queued`;
  - *amended 2026-12-08:* busy in a `state` other than `working` is a turn that has
    ended while background work, such as a shell, still runs
    ([0032](0032-background-task-after-a-finished-turn.md)). Claude Code 2.1.339 takes
    the text at once as a new turn, not queued
    ([reference](reference/claude-code-cli.md#sending-a-prompt-to-a-background-session)),
    so it is confirmed as an idle row is, except that being busy proves nothing: the
    listing must show another `state` or a dialog (10 s), and the output says `· its
    next prompt`. `Queued` on the screen still means queued (a real turn may have started
    meanwhile). Tower 0.7.3 waited for `Queued` there and exited 1 though the text had
    been sent;
  - a trust dialog on the screen is closed at once, unanswered: exit 1, the folder is not
    trusted for that account;
  - a new row with another id for the same `sessionId` is a copy: recorded as `started`
    under the owner, exit 1, as `wake` reports one;
  - before closing, tower waits (3 s at most) until the client has drawn the session's
    prompt box: closed while it still said `Sent your prompt …; opening it…`, it left
    the session's terminal at another size
    ([reference](reference/claude-code-cli.md#sending-a-prompt-to-a-background-session)).
  - Output: `sent to <id> · <name> under <account> · its next prompt` or `· queued after
    the current turn`.
  - *Amended by [0057](0057-send-to-another-build.md):* when `--resume` ends refused because
    the session runs another Claude Code build (its message on the screen, or a non-zero exit
    while both builds are known and differ), tower types the text into an attach instead: one
    bracketed paste and `Enter`, only while the prompt box is empty and no dialog shows,
    confirmed from the screen and the listing. Exit 6 when it typed nothing.

**Discovery.** `"answer"` and `"send"` join `status::FEATURES`. `tower --help` lists
both under Commands, one line each; `tower answer --help` and `tower send --help` print
their usage.

## Consequences

- The app calls `tower answer <id> --show` to draw the prompt's buttons, then `tower
  answer <id> --option yes --expect <command>`; it no longer reads Claude Code's screen.
  It can only ever answer Yes or No, and never by a key another client's highlight
  changes.
- `tower send` is one command for every state a text can go to; a stopped session
  takes exactly the wake path, so it is never opened in the foreground by mistake.
- Each answer or live send briefly attaches a client at the session's own size; another
  client attached meanwhile sees no resize.
- Agents in Claude Code sessions, the orchestrator included, cannot run either command
  by accident.

## Alternatives considered

- **Typing the text into an attach as a bracketed paste.** It works on an idle session,
  but with a dialog open the keys go to the dialog: a digit in the text would choose an
  option. *[0057](0057-send-to-another-build.md) uses it only when `--resume` refuses a
  session on another build, with the screen read for a dialog right before each key.*
- **Pressing `Enter` to answer.** It chooses the highlighted option, which another
  attached client may have moved to "Yes, and always allow …".
- **Allowing every option.** The other options write permission rules or change the
  session's permission mode, which [0016](0016-do-not-change-claude-code-defaults.md)
  forbids tower to cause.
- **No guard against agents.** The owner chose the `CLAUDECODE` guard.
- **Screen reading in the client.** It is what the app does today; it has to know Claude
  Code's screen and its account routing, which tower already has.

## Open items

- Not yet run from the companion app over a real `ssh`; the tests use a fake `claude`, and
  one real session checked both commands (2026-12-04).
- A busy session whose turn ends just as the text arrives runs it as its next prompt
  without `Queued`; `tower send` then reports exit 1 though the text was sent. (A row
  already listed busy outside `working` is handled since 2026-12-08, above.)
