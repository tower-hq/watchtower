# The orchestrator and the `tower` commands

The orchestrator session, and the commands that report on, start, answer and send to sessions without the TUI. Back to the [README](../../README.md).

## The orchestrator

`o` attaches to the background session named `orchestrator`. If there is none, tower starts
one under `default_account` in `~/.config/watchtower/orchestrator/` with permission mode
`auto`, then attaches. It is started only when you press `o`, so it costs nothing until
then. It reports and relays: it runs `tower status --json` and `claude logs`, and uses
Claude Code's cross-session messaging to ask other sessions questions. It does not answer
prompts or approve permissions ([0010](../0010-orchestrator.md)), and it cannot run `tower
answer` or `tower send`: tower refuses both inside any Claude Code session
([0055](../0055-answer-and-send.md)).

Only when you explicitly ask, it starts a session with `tower dispatch` or wakes a stopped
one with `tower wake`: it first states the project, account, name and the exact task text
and waits for your yes. It never makes up a task, never wakes a session to answer that
session's question for you, and never runs `claude --bg` or `--resume` itself. Stopping,
removing, renaming and handing off stay yours, in tower
([0044](../0044-orchestrator-starts-and-wakes-sessions.md)).

There is one orchestrator, and its conversation grows like any session's. It keeps nothing
tower needs and reads the session list fresh each time, so you lose nothing about your
sessions by resetting it:

- `/clear` inside it starts a new conversation in the same row (same id, name and account).
  Its rules still apply: they live in `CLAUDE.md` in its folder, which Claude Code loads by
  itself, so the start prompt isn't needed again.
- `/compact` shrinks the conversation but keeps a summary.
- `d` on its row removes it; the next `o` starts a new one.

Its instructions are `~/.config/watchtower/orchestrator/CLAUDE.md`, written from the
template [`assets/orchestrator/CLAUDE.md`](../../assets/orchestrator/CLAUDE.md) (built into the
binary) when the file is missing. A file tower wrote and you did not edit is updated to
the current template at startup and before tower starts an orchestrator, so a new tower
brings the new rules; a running orchestrator reads them on its next start, or when you
tell it to re-read `CLAUDE.md`. Your edits stay: an edited file (or a symlink) is never
overwritten, and the status line says once that it lacks the new dispatch and wake
rules; delete it to get tower's version.

## `tower status`

`tower status` polls every account once and prints the merged sessions as a short table;
`tower status --json` prints them as JSON with `config` (the config file and whether it
was found), `features` (what this tower can do for a program that drives it, such as
`"open"`, `"open-solo"`, `"usage"`, `"answer"`, `"send"`, `"answer-question"` and `"send-other-build"`, [0053](../0053-open-one-session.md), [0054](../0054-usage-command.md), [0055](../0055-answer-and-send.md), [0056](../0056-answer-questions.md), [0057](../0057-send-to-another-build.md)), `accounts` (each account, its command and the Claude Code `version` that command runs now), `sessions` (id, name, folder, state, group, owning account and its command,
the Claude Code `version` its process runs, last change time, running subagents) and `errors` (accounts whose listing failed).
A `version` is `null` when it cannot be read: a stopped session, an npm install, macOS for now. The table starts with a
`config: <path>` line. It reads `state.json` but never writes it, so it is safe to run next to a running
tower. Exit code 0 when at least one account was listed, 1 when every listing failed, 2 for
a config error. The format is in [0010](../0010-orchestrator.md).

## `tower dispatch` and `tower wake`

Two commands start and wake sessions without the TUI, on the same paths as `n` and `t`
([0044](../0044-orchestrator-starts-and-wakes-sessions.md)):

```sh
tower dispatch --project ~/workspace/billing-ui [--account alt] [--name fix-flaky-test] \
    [--model opus] [--effort high] [--mode plan] [--json] -- 'fix the flaky test'
tower wake fix-flaky-test                       # wakes it; it waits for your prompt
tower wake 1a2b3c4d --text 'rebase on main'     # the text is its next prompt
```

- `tower dispatch` runs the account's command (`default_account` unless `--account`) in
  the folder, with the config's model, effort and permission mode unless given and tower's
  subagent hooks, records the owner and the recent project, and prints
  `started <id> · <name> under <account>` (`--json`: `id`, `sessionId`, `name`,
  `account`). Options come before the task; a task that starts with `-` goes after `--`.
  It runs no trust flow: in a folder the account has not trusted it exits 3 and says to
  start a session there once from tower (`n`, then `Ctrl+T`). Exit 0 started, 1 `claude`
  failed, 2 bad arguments or config, 3 untrusted.
- `tower wake <id or name>` wakes a session that has no live process, with the command of
  the account that owns it, keeping its id: `--resume <sessionId> --bg`, or with
  `--text` (or text after `--`) `--resume <sessionId> --bg -- <text>`. A running session
  is refused (for an idle one use `t`). `--account` is only for a session whose account
  is unknown (`?`), within one account group; it never moves a session to another
  account. Exit 0 woken, 1 failed or a copy started, 2 bad arguments or config,
  3 untrusted, 4 refused.

## `tower open`

`tower open` starts tower on one session, as if you had picked it in the list
([0053](../0053-open-one-session.md)):

```sh
tower open fix-flaky-test            # tower, with that session opened
tower open 1a2b3c4d --solo           # only that session's terminal, no list
tower open 1a2b3c4d --account alt    # a session whose account tower does not know
```

- The session is found as `tower wake` finds it: its short id (as `tower status --json`
  and `claude agents` show it), its `sessionId`, or its exact name, across every account.
  `--account` is only for a session whose account is unknown (`?`).
- Before anything is drawn, the session must be found and the command of its account
  (or of `--account`) must be on `PATH`. Another account whose command is not on `PATH`
  is simply not listed, as in tower's list, and a session only it could list is not
  found (the line says ``not listed: alt (`claude-alt` not on PATH)``). Otherwise one line
  on stderr and the exit code: 2 bad arguments, config or the session's account's
  command not on `PATH` (the line names it), 4 refused (not found, several sessions with
  the name, which it lists, or the account unknown or another one), 1 no account could
  be listed.
- In the workspace style, at 100 × 24 or larger, the row is selected and its terminal
  opens in the pane with the keys, as after `Enter`. In the other styles, or on a smaller
  terminal, tower hands the terminal over to `claude attach`, as `Enter` does, and
  `Ctrl+Z` brings you back to the list with the row selected. A session that is not
  running is only selected; `Enter` wakes it.
- `--solo` shows only the session's terminal, filling the window whatever `[ui] style`
  says, with one footer row: no list, cards or Home. `Ctrl+Z` or `F12` ends tower (exit
  0), and so does the session going away, after a short note. A session that is not
  running shows `Enter wakes it here`. Below 40 × 10 it only says the terminal is too
  small. It is meant for an app that runs tower in a pane of its own, for example over
  `ssh -t host tower open <id> --solo`.
- `tower open --help` prints its usage.

## `tower usage`

`tower usage [--json]` prints each account's plan limits for you or for a program that
polls it; see [Plan usage](plan-usage.md#tower-usage). It is not one of the orchestrator's
commands: inside a Claude Code session (where `CLAUDECODE` is set) it refuses with exit 4,
and the orchestrator's instructions do not mention it
([0054](../0054-usage-command.md)).

## `tower answer` and `tower send`

Two commands answer a session's permission prompt or the questions Claude asked it, and
send a session its next prompt, for you or for a program on another machine that runs tower
over SSH ([0055](../0055-answer-and-send.md), [0056](../0056-answer-questions.md)):

```sh
tower answer fix-flaky-test --show                         # the prompt or questions as JSON; presses nothing
tower answer 1a2b3c4d --option yes --expect 'touch a.txt'  # presses its "Yes"
tower answer 1a2b3c4d --option no                          # presses its "No"
tower answer 1a2b3c4d --choose 2                           # a question: its option 2
tower answer 1a2b3c4d --text 'Teal' --choose 1,3           # two questions: text, then two boxes
tower send fix-flaky-test -- 'rebase on main'              # its next prompt
```

- The session is found as `tower wake` and `tower open` find it, and every command runs
  with its owner's command; `--account` is only for a session whose account is unknown.
- **Not from inside Claude Code.** With `CLAUDECODE` set, as in every Claude Code session,
  both refuse with exit 4, so no agent, the orchestrator included, answers or prompts
  another session by accident. Run them from your own terminal.
- `tower answer` works only while the session waits on a permission prompt. It attaches in
  a terminal nobody sees, at the session's own size, reads the prompt from the screen and
  presses the option's digit alone, never `Enter` or `Esc`. **It presses only an option
  labelled exactly "Yes" or "No"** (`--option yes`, `no`, or its number): the others write a
  permission rule or change the session's permission mode, which tower never does.
  `--expect` presses only when the prompt shows that text, whitespace ignored. It waits until
  the prompt is gone from the screen and from the session list, then detaches. `--show`
  prints the prompt's text, question and options (each with `pressable`) as JSON, with
  `"kind": "permission"`.
- **Questions** (Claude's question tool; the session list shows `input needed`): give one
  `--choose <n>` or `--text <answer>` per question, in the dialog's order. `--choose`
  takes one option, or several separated by commas for a multi-select question; `--text`
  answers with "Type something else" and that text, one line. Tower reads every question
  first (moving between the dialog's tabs) and presses nothing unless every answer fits;
  it answers only a dialog nobody has started answering. `--expect` matches the questions'
  text. `--show` prints `"kind": "question"` and `questions`, each with `header`,
  `question`, `multiSelect` and `options` (`number`, `label`, `description`).
- **Plan approval** ("Ready to code?") is refused with exit 5: its options change the
  session's permission mode. Answer it yourself.
- `tower send` takes the text with `--text` or after `--`. A session that is not running
  is woken with it, exactly as `tower wake --text` does. A running, idle session gets it as
  its next prompt and a busy one queues it after the current turn; one whose turn has ended
  while background work (a shell) still runs, shown `· bg task`, gets it as its next
  prompt at once: tower runs `claude
  --resume <sessionId> -- <text>` in the session's folder in a hidden terminal and closes
  it once the session has the text. A session waiting on a prompt or a question is
  refused: answer it first. If Claude Code asks to trust the folder, tower answers nothing
  and fails.
- **A session on an older Claude Code build.** Claude Code updates itself, and a running
  session stays on the build it started with; `claude --resume` from the new build refuses
  it. Tower then attaches in its hidden terminal and types the text into the session's
  prompt box as a paste, then `Enter`, only while the box is empty and no dialog shows, and
  confirms it from the screen and the session list, never from Claude Code's files
  ([0057](../0057-send-to-another-build.md)). It types nothing into a box that already
  holds text, and no text with control characters other than line breaks and tabs (exit
  6). To bring the session onto the installed build, restart it when it is idle (`U` in
  tower, or `claude respawn <id>`).
- Exit codes: 0 done, 1 failed or not confirmed (after typing into a session on an older
  build, the text may have been sent: look before sending it again), 2 bad arguments or
  config, 3 folder not
  trusted (a session `tower send` wakes), 4 refused (not found, several, owner, inside Claude
  Code, the folder gone), 5 not in a state for it (no prompt or question waiting, an option
  other than Yes or No, answers that do not fit the questions, a question already partly
  answered, plan approval, `--expect` not shown, a session waiting on a dialog), 6 a session
  on another Claude Code build into which tower typed nothing. Every failure is one line
  on stderr, except that a woken session's says what `tower wake` says. `--help` after
  either prints its usage. `tower send` takes about 15 s at most, about 30 s when it types.
