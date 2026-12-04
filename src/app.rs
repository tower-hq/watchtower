//! The TUI state machine (doc/0014 milestones 1–5): the merged session
//! list with its view controls (grouping by state or project, collapsed
//! groups, the interactive toggle and the text filter, doc/0006), the
//! selection over headers and rows, the help overlay, the account picker, confirmations, the
//! new-session dialog ([`crate::dialog`], doc/0008), stop and remove, the
//! logs panel and its scrolling (doc/0009, doc/0028), the hand-off to another account (doc/0004), the
//! rename window of `e` (doc/0027), the quick reply window of `t`
//! (doc/0040), pinning and restarting sessions (`P`, `U`, `Ctrl+U`,
//! doc/0047), the
//! orchestrator key `o` (doc/0010), the tracked activity times and the
//! attention highlight with `m` (doc/0006, doc/0007, via
//! [`crate::activity`]), and the key table (doc/0011).
//!
//! Nothing here touches the terminal, spawns processes or does file I/O
//! (apart from the `/proc` reads of ownership rule 1, and resolving the
//! accounts' config dirs once when the app is created). Key presses, poll
//! results and the outcomes of background jobs go in; [`Effect`]s come out
//! and the runtime (`tui`, `jobs`) carries them out. Every CLI call that can
//! take a while (dispatch, stop, remove, logs, hand-off, rename, reply) and every file
//! operation (sidecar saves and reloads, the project scan) is an effect the
//! runtime runs on a worker thread, reporting back through the `*_finished`
//! / [`App::logs_fetched`] / `sidecar_*` methods. That keeps the whole flow
//! testable without a terminal (doc/0015).
//!
//! Windows that a background result opens (the hand-off trust window, the
//! `rm` refusal) never replace one that is open: they wait in a queue and
//! open, in order, once nothing else is open (doc/0011).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::ListState;

use crate::actions::{Fallback, Removal, RemoveError, RespawnError, StopError};
use crate::activity;
use crate::commands::{CommandKey, CommandList, CommandLoad, Commands};
use crate::config::ConfigError;
use crate::config::{Account, ColorDepth, Config, ConfigSource, UiStyle, UiTheme};
use crate::config_edit::{self, ConfigCheck, ConfigSnapshot, EditSession, SaveError, SaveOutcome};
use crate::dialog::{
    Dialog, DialogAction, DialogStatus, Field, RenameAction, RenameWindow, ReplyAction,
    ReplyWindow, ResumeAction, ResumeWindow,
};
use crate::dispatch::{self, DispatchError, DispatchRequest, Dispatched};
use crate::gitinfo::{GitCache, GitJob, GitState, GitSummary};
use crate::groups::{self, Group, GroupKey, Grouping};
use crate::handoff::{self, HandoffError, HandoffRequest, Outcome, Resumed, Step};
use crate::layout;
use crate::listing::{Session, State, Status};
use crate::logfollow::{FollowSpec, MAX_STREAMS};
use crate::logview::{LogScreen, LogsError};
use crate::merge::{
    AccountListing, CanonCache, EnvironReader, KnownProcesses, MergedSession, Ownership, Resolver,
};
use crate::orchestrator::{self, StartError};
use crate::paths;
use crate::poller::PollUpdate;
use crate::projects::ProjectList;
use crate::ptysize::TtyProbe;
use crate::rename::{self, NameCheck, RenameError, RenameRequest, RenameStep, Renamed};
use crate::reply::{self, Replied, ReplyError, ReplyRequest, ReplyStep};
use crate::settings::{FolderResult, SettingsAction, SettingsWindow};
use crate::shell::{ShellOutcome, ShellRequest, ShellResult};
use crate::sidecar::{
    self, AccountSource, CheckJob, OwnerRecord, RecentProject, Reloaded, SaveJob, Saved, Sidecar,
    StateTuple,
};
use crate::subagents::{self, Subagent};
use crate::templates::{self, TemplateList, TemplateLoad, TemplatePicker};
use crate::usage::{self, Clock, ProbeFolder, Probed, Shown, UsageBoard, UsageJob, UsageOutcome};
use crate::welcome::{self, ClaudeProbe, Origin};

mod open;
mod workspace;

pub use open::{OPEN_PATIENCE, OpenRequest, SOLO_EXIT_DELAY, SOLO_EXIT_FAILED};
pub use workspace::{
    ATTACH_DEBOUNCE, DOUBLE_CLICK, PaneFocus, PaneOpen, PaneShellOpen, RELEASE_AFTER,
    WANTED_PATIENCE, coalesces,
};

/// How long a transient status message stays visible.
pub const MESSAGE_TTL: Duration = Duration::from_secs(6);

/// How long `Enter` waits for the refresh before an attach (doc/0005); then
/// tower attaches anyway and says so.
pub const ATTACH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Something the runtime must do on the app's behalf, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Leave tower.
    Quit,
    /// Poll every account now.
    PollNow,
    /// Poll every account now and report the poll's cycle to
    /// [`App::attach_poll_started`]: an attach waits for it (doc/0005).
    PollForAttach,
    /// Write the sidecar file; it changed. The runtime takes the job from
    /// [`App::start_save`] (none while another sidecar job runs; it is then
    /// queued) and runs it on a worker thread, then calls
    /// [`App::sidecar_saved`].
    SaveSidecar,
    /// Look for changes another tower made to the sidecar file: the job
    /// from [`App::start_sidecar_check`], run on a worker thread, then
    /// [`App::sidecar_checked`] (doc/0017 section 8).
    CheckSidecar,
    /// Hand the terminal to `<account command> attach <id>` (doc/0005).
    Attach(AttachRequest),
    /// Open the new-session dialog (doc/0008): [`App::begin_project_scan`]
    /// opens it while the projects are scanned on a worker thread, then
    /// [`App::projects_found`] fills the list.
    OpenDialog,
    /// Scan the projects on a worker thread for a window that is already
    /// open (the resume window of `R`, doc/0019), then call
    /// [`App::projects_found`].
    ScanProjects(ProjectScan),
    /// Hand the terminal to `<account command> --resume` in a folder, Claude
    /// Code's picker of past conversations, exactly like an attach, then
    /// call [`App::resume_finished`] (doc/0019).
    ResumePast(ResumeRequest),
    /// Run `claude --bg` on a worker thread, then call
    /// [`App::dispatch_finished`] (doc/0008).
    Dispatch(DispatchJob),
    /// Suspend tower like an attach and run the interactive account command
    /// in the untrusted folder ([`dispatch::trust_command`]), then call
    /// [`App::trust_finished`], which retries the dispatch once (doc/0008).
    Trust(DispatchJob),
    /// Suspend tower like an attach and edit this task text in `$VISUAL`,
    /// else `$EDITOR`, then call [`App::editor_finished`] (doc/0008).
    EditTask(String),
    /// Run `<owning account command> stop <id>` on a worker thread, then
    /// call [`App::stop_finished`] (doc/0009).
    Stop(SessionAction),
    /// Run `<owning account command> respawn <id>` for each session of the
    /// job on a worker thread, reporting to [`App::restart_step`], then call
    /// [`App::restart_finished`] (doc/0047).
    Restart(RestartJob),
    /// Run `<owning account command> rm <id>` on a worker thread, with the
    /// other accounts' commands as a fallback when the job allows it, then
    /// call [`App::remove_finished`] (doc/0009, doc/0034).
    Remove(RemoveJob),
    /// Fetch `<owning account command> logs <id>` into the session's
    /// followed stream ([`crate::logfollow`]) and call [`App::logs_fetched`]
    /// with its screen (doc/0009, doc/0030).
    FetchLogs(LogsTarget),
    /// Fetch the session's logs into its followed stream now, with no
    /// screen for the panel: right after a dispatch, the orchestrator's
    /// start or an attach, so the full repaint at the session's start or
    /// on attach is caught (doc/0030).
    FollowLogs(LogsTarget),
    /// Run the hand-off sequence ([`handoff::run`]) on a worker thread,
    /// reporting steps to [`App::handoff_step`], then call
    /// [`App::handoff_finished`] (doc/0004).
    Handoff(HandoffJob),
    /// Suspend tower like an attach and run the target account's
    /// interactive command in the session's folder
    /// ([`dispatch::trust_command`]), then call
    /// [`App::handoff_trust_finished`], which retries the hand-off once
    /// (doc/0004, doc/0008).
    HandoffTrust(HandoffJob),
    /// Prepare the orchestrator's folder and instruction file and run its
    /// `claude --bg` on a worker thread ([`orchestrator::start`]), then
    /// call [`App::orchestrator_finished`] (doc/0010).
    StartOrchestrator(OrchestratorJob),
    /// Suspend tower like an attach and run the default account's
    /// interactive command in the orchestrator's folder
    /// ([`dispatch::trust_command`]), then call
    /// [`App::orchestrator_trust_finished`], which retries the start once
    /// (doc/0008, doc/0010).
    OrchestratorTrust(OrchestratorJob),
    /// Look for changes to `config.toml`: the job from
    /// [`App::start_config_check`], run on a worker thread, then
    /// [`App::config_checked`] (doc/0022).
    CheckConfig,
    /// A reloaded config changed `poll_interval_secs`: the poller ticks at
    /// this interval from now on (doc/0022).
    SetPollInterval(Duration),
    /// A reloaded or saved config changed `logs_follow_secs`: the log
    /// follower fetches working and attached sessions at this interval from
    /// now on, or not at all with `None` ([`crate::logfollow::Follower::set_cadence`],
    /// doc/0031).
    SetLogsFollow(Option<Duration>),
    /// Save the Settings window's changes to `config.toml` on a worker
    /// thread ([`config_edit::SaveJob::run`]), then call
    /// [`App::config_saved`] (doc/0022).
    SaveConfig(config_edit::SaveJob),
    /// Suspend tower like an attach and open this config file in
    /// `$VISUAL`, else `$EDITOR` ([`config_edit::edit_in_editor`]), then
    /// call [`App::config_editor_finished`] (doc/0022).
    EditConfig(PathBuf),
    /// Read this config file into a [`config_edit::EditSession`] and open
    /// the Settings window with it: [`App::settings_opened`] (doc/0024).
    OpenSettings(PathBuf),
    /// Look at the list editor's folders or complete a folder name on a
    /// worker thread ([`crate::settings::FolderJob::run`]), then call
    /// [`App::folders_checked`] (doc/0024).
    CheckFolders(crate::settings::FolderJob),
    /// Ask this account's `--version` on a worker thread, then call
    /// [`App::claude_version_found`] (doc/0048).
    ProbeClaude(Account),
    /// Rename a stopped session on a worker thread ([`rename::run`]):
    /// wake it with `/rename`, confirm the name, stop it again; report
    /// steps to [`App::rename_step`], then call [`App::rename_finished`]
    /// (doc/0027).
    Rename(RenameJob),
    /// Suspend tower like an attach and run the owner's interactive
    /// command in the session's folder ([`dispatch::trust_command`]), then
    /// call [`App::rename_trust_finished`], which retries the rename once
    /// (doc/0008, doc/0027).
    RenameTrust(RenameJob),
    /// Poll every account now and report the poll's cycle to
    /// [`App::rename_poll_started`]: after an attach to rename a running
    /// session, tower compares the name a listing from that cycle shows
    /// with the requested one (doc/0027).
    PollForRename,
    /// Read the subagent files of the current rows (and now and then prune
    /// them): the job from [`App::start_subagent_read`], run on a worker
    /// thread, then [`App::subagents_read`] (doc/0029).
    ReadSubagents,
    /// List the templates folder on a worker thread ([`TemplateLoad::run`])
    /// for the picker that was just opened, then call
    /// [`App::templates_loaded`] (doc/0036).
    LoadTemplates(TemplateLoad),
    /// Read the slash commands of an account and a project folder on a
    /// worker thread ([`CommandLoad::run`]): the personal and project
    /// skill and command files and `<account command> plugin list --json`
    /// with the enabled plugins' files, then call [`App::commands_loaded`]
    /// (doc/0042). [`App::tick`] asks for it.
    LoadCommands(CommandLoad),
    /// Send a quick reply on a worker thread ([`reply::run`]): stop a live
    /// session, wait until it is gone, wake it under its owner with the
    /// text; report steps to [`App::reply_step`], then call
    /// [`App::reply_finished`] (doc/0040).
    Reply(ReplyJob),
    /// Suspend tower like an attach and run the owner's interactive
    /// command in the session's folder ([`dispatch::trust_command`]), then
    /// call [`App::reply_trust_finished`], which retries the reply once
    /// without a second stop (doc/0008, doc/0040).
    ReplyTrust(ReplyJob),
    /// Run `git status` in a session's folder on a worker thread
    /// ([`crate::gitinfo::GitRunner::status`]), then call
    /// [`App::git_finished`] (doc/0037).
    GitStatus(GitJob),
    /// Run one plan-usage job on a worker thread
    /// ([`crate::usagecache::run_job`]: the probe under the shared lock, or
    /// the shared cache's value), then call [`App::usage_finished`]
    /// (doc/0043, doc/0054).
    ProbeUsage(UsageJob),
    /// Hand the terminal to a shell in a session's folder exactly like an
    /// attach ([`crate::shell::run`]), then call [`App::shell_finished`]
    /// (doc/0037).
    Shell(ShellRequest),
    /// Start the workspace pane's PTY client, closing the one there is
    /// ([`crate::embed::Embed::open`]), then call [`App::pane_opened`] or
    /// [`App::pane_start_failed`] (doc/0045).
    PaneOpen(PaneOpen),
    /// Start the workspace's shell in its PTY, closing the one there is, then
    /// call [`App::pane_opened`] or [`App::pane_start_failed`] (doc/0045).
    PaneShellOpen(PaneShellOpen),
    /// Close the workspace's shell (doc/0045).
    PaneShellClose,
    /// Resize the shell's PTY and its emulator (doc/0045).
    PaneShellResize { rows: u16, cols: u16 },
    /// Queue bytes for the shell's PTY (doc/0045).
    PaneShellWrite(Vec<u8>),
    /// Close the pane's PTY client (doc/0045).
    PaneClose,
    /// Resize the pane's PTY and its emulator (doc/0045).
    PaneResize { rows: u16, cols: u16 },
    /// Queue bytes for the pane's PTY: a key, a paste, a mouse report, a
    /// focus report (doc/0045).
    PaneWrite(Vec<u8>),
    /// Write tower's copy of a selection in the pane to the real terminal: a
    /// whole `OSC 52` sequence, never a clipboard tool (doc/0045).
    PaneCopy(Vec<u8>),
}

/// The slash commands of one account and folder (doc/0042): the last list
/// and the load that refreshes it.
#[derive(Debug, Clone, Default)]
struct CommandCache {
    list: Option<Arc<CommandList>>,
    loading: Option<u64>,
}

/// Above this many cached account-and-folder lists, the idle ones no window
/// shows are dropped.
const COMMAND_CACHE_MAX: usize = 32;

/// The note shown while the config's accounts differ from the ones tower
/// started with: they are not applied live (doc/0022).
pub const RESTART_NOTE: &str = "accounts changed — restart tower to apply";

/// A look at `config.toml` for changes (doc/0022), run on a worker thread;
/// report with [`App::config_checked`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigCheckJob {
    /// The app's config epoch when the check started: a result from before
    /// a save or an editor run is dropped.
    pub epoch: u64,
    /// The check itself.
    pub check: ConfigCheck,
}

/// The start of the orchestrator session (doc/0010).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestratorJob {
    /// The request from [`orchestrator::request`]; its project is the
    /// orchestrator's folder.
    pub request: DispatchRequest,
    /// This is the retry after the trust flow.
    pub after_trust: bool,
}

/// An orchestrator start that failed with `Workspace not trusted`: `Ctrl+T`
/// runs the trust flow and retries once (doc/0008, doc/0010).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrustedOrchestrator {
    /// The start to retry.
    pub job: OrchestratorJob,
    /// The CLI's message.
    pub message: String,
}

/// A hand-off of one session to another account (doc/0004).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffJob {
    /// What to stop and resume, with which accounts.
    pub request: HandoffRequest,
    /// This is the retry after the trust flow.
    pub after_trust: bool,
    /// The session's owner record as this tower last read or wrote it in
    /// the sidecar file. Right before stopping and before waking, the job
    /// compares the file with it and does not wake the session when
    /// another tower recorded another owner meanwhile (doc/0017 section 8).
    pub recorded: Option<OwnerRecord>,
}

/// The rename of a stopped session (doc/0027).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameJob {
    /// What to wake, rename and stop, with the owner's command.
    pub request: RenameRequest,
    /// This is the retry after the trust flow.
    pub after_trust: bool,
    /// The session's owner record as this tower last read or wrote it in
    /// the sidecar file; right before the wake the job compares the file
    /// with it, as a hand-off does (doc/0017 section 8).
    pub recorded: Option<OwnerRecord>,
}

/// A rename that failed with `Workspace not trusted` (doc/0027): `Ctrl+T`
/// runs the trust flow for the owner and retries once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrustedRename {
    /// The rename to retry.
    pub job: RenameJob,
    /// The CLI's message.
    pub message: String,
}

/// A quick reply to one session (doc/0040).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyJob {
    /// What to stop and wake, with the owner's command, and the text.
    pub request: ReplyRequest,
    /// This is the retry after the trust flow.
    pub after_trust: bool,
    /// The session's owner record as this tower last read or wrote it in
    /// the sidecar file; right before the stop and before the wake the job
    /// compares the file with it, as a hand-off does (doc/0017 section 8).
    pub recorded: Option<OwnerRecord>,
}

/// A reply that failed with `Workspace not trusted` (doc/0040): `Ctrl+T`
/// runs the trust flow for the owner and retries once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrustedReply {
    /// The reply to retry.
    pub job: ReplyJob,
    /// The CLI's message.
    pub message: String,
}

/// Sidecar file work the runtime runs on a worker thread (doc/0002): at
/// most one at a time, numbered in the order started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarJob {
    /// A save; report with [`App::sidecar_saved`].
    Save { seq: u64, job: SaveJob },
    /// A check for another tower's changes; report with
    /// [`App::sidecar_checked`].
    Check { seq: u64, job: CheckJob },
}

/// The project scan of a new-session dialog, run on a worker thread
/// (doc/0008); report with [`App::projects_found`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectScan {
    /// Which dialog the scan is for.
    pub id: u64,
    /// `project_roots`, `~` expanded.
    pub roots: Vec<PathBuf>,
    /// `extra_projects`, `~` expanded.
    pub extras: Vec<PathBuf>,
    /// The sidecar's recent projects, for the order.
    pub recent: Vec<RecentProject>,
    /// For `~` in displayed paths.
    pub home: PathBuf,
}

/// A dispatch from the new-session dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchJob {
    /// The validated request.
    pub request: DispatchRequest,
    /// Attach to the new session once it has started (`Ctrl+Enter`).
    pub attach: bool,
    /// This is the automatic retry after the trust flow.
    pub after_trust: bool,
}

/// A stop or remove of one session, with the owning account (doc/0009).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAction {
    /// The owning account (doc/0003).
    pub account: Account,
    /// The short id; never the name.
    pub id: String,
    /// Display name, for messages.
    pub name: String,
}

/// Sessions to restart onto the installed Claude Code (doc/0047), in order;
/// each carries its own owner's account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartJob {
    /// Names this restart in what is reported about it.
    pub run: u64,
    pub items: Vec<SessionAction>,
}

/// What a restart costs a session (doc/0047), as the reference doc records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartCost {
    /// It is idle, or waits for its next prompt.
    Nothing,
    /// A turn runs: it is interrupted and does not continue.
    RunningTurn,
    /// It waits on this (`permission prompt`, `input needed`, …): the prompt
    /// is dropped and what it asked for does not run.
    PendingPrompt(String),
    /// A background task such as a shell outlived its turn (doc/0032); what
    /// happens to it is not verified.
    BackgroundTask,
}

impl RestartCost {
    /// What restarting `s` costs, from its row.
    pub fn of(s: &Session) -> RestartCost {
        if let (Some(Status::Waiting), Some(what)) = (&s.status, &s.waiting_for) {
            RestartCost::PendingPrompt(what.to_string())
        } else if groups::spins(s) {
            RestartCost::RunningTurn
        } else if groups::bg_task(s) {
            RestartCost::BackgroundTask
        } else {
            RestartCost::Nothing
        }
    }
}

/// A restart of several sessions, waiting for its stronger confirmation
/// (doc/0047): what it would do, per account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartPlan {
    /// `every running session`, `the Working group`, `the project ~/api`.
    pub scope: String,
    /// The sessions, each with its owner's command.
    pub items: Vec<SessionAction>,
    /// How many of them each account has, in config order.
    pub by_account: Vec<(String, usize)>,
    /// How many have a running turn, which is interrupted.
    pub turns: usize,
    /// How many wait on a prompt, which is dropped.
    pub prompts: usize,
    /// How many have a background task running.
    pub tasks: usize,
    /// Left out: no process to restart.
    pub stopped: usize,
    /// Left out: no account known to run the command with.
    pub unknown: usize,
    /// Left out: tower is working on them (hand-off, rename, reply, restart).
    pub busy: usize,
}

impl RestartPlan {
    /// What the plan leaves out, for the window and the status line.
    pub fn left_out(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.stopped > 0 {
            out.push(format!("{} stopped", self.stopped));
        }
        if self.unknown > 0 {
            out.push(format!("{} with an unknown account", self.unknown));
        }
        if self.busy > 0 {
            out.push(format!("{} tower is working on", self.busy));
        }
        out
    }
}

/// A remove of one session (doc/0009) and which other accounts' commands
/// may retry it if the owner's background service does not answer
/// (doc/0034).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveJob {
    /// The session and its owning account.
    pub action: SessionAction,
    /// Decided when the remove is confirmed, from the row and the hand-off
    /// guard (doc/0018).
    pub fallback: Fallback,
}

impl From<SessionAction> for RemoveJob {
    /// A remove with no fallback: the owner's answer is final.
    fn from(action: SessionAction) -> RemoveJob {
        RemoveJob {
            action,
            fallback: Fallback::Final,
        }
    }
}

/// Whose logs the panel shows: the owning account and the short id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsTarget {
    /// The owning account; `logs` only works with it (doc/0009).
    pub account: Account,
    /// The short id.
    pub id: String,
}

/// What to attach to, and with which account's command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachRequest {
    /// The owning account (doc/0003).
    pub account: Account,
    /// The short id; never the name (doc/0005).
    pub id: String,
    /// Display name, for the "attaching to …" line.
    pub name: String,
}

/// Claude Code's picker of past conversations to run (doc/0019).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeRequest {
    /// The account whose command runs `--resume`; a conversation resumed
    /// and backgrounded there runs under it.
    pub account: Account,
    /// The project folder the picker starts in.
    pub folder: PathBuf,
    /// `--settings`: tower's settings file with the subagent hooks
    /// (doc/0029), which the backgrounded copy keeps (doc/0039); `None`
    /// while tracking is off.
    pub settings: Option<PathBuf>,
}

/// How the picker of past conversations ended, reported back by the
/// runtime (doc/0019).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeOutcome {
    /// Account name whose command was used.
    pub account: String,
    /// The folder, as shown to the user.
    pub folder: String,
    /// As [`AttachOutcome::result`].
    pub result: Result<Option<i32>, String>,
    /// Why the settings file could not be used, so the picker ran without
    /// `--settings` (doc/0039); `None` when it was passed or not asked for.
    pub settings_error: Option<String>,
}

/// How an attach ended, reported back by the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachOutcome {
    /// Display name of the session.
    pub name: String,
    /// Account name whose command was used.
    pub account: String,
    /// `Ok(Some(code))` on exit, `Ok(None)` when killed by a signal, `Err`
    /// when the command could not be run at all.
    pub result: Result<Option<i32>, String>,
}

/// One line of the session list. Headers and rows can both be selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A group header (doc/0006, doc/0007).
    Header {
        /// The group: a state group, or a project in project mode.
        group: GroupKey,
        /// Its rows; with a filter, the matching ones.
        count: usize,
        /// How many of those rows are highlighted.
        highlighted: usize,
        /// The group is collapsed: its rows are not listed.
        collapsed: bool,
    },
    /// A session: index into [`App::sessions`].
    Row(usize),
}

/// What the selection is on, kept across rebuilds of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Selected {
    /// A session row, by [`row_key`].
    Row(String),
    /// A group header.
    Header(GroupKey),
}

/// Where the selection goes when the list is rebuilt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// The same session or header; a session whose group is collapsed
    /// gives its header; otherwise the same position.
    Same,
    /// The first session row (the filter changed).
    FirstRow,
}

/// The text filter of the list (doc/0006).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Filter {
    text: String,
    /// The input line has the keys.
    editing: bool,
}

/// The account picker shown before attaching to a session whose owner is
/// unknown (doc/0003 rule 4, doc/0005).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picker {
    /// Sidecar key of the session (`sessionId`, or the short id).
    pub key: String,
    /// Short id to attach to.
    pub id: String,
    /// Display name.
    pub name: String,
    /// `CLAUDE_CONFIG_DIR` of the live process when it matched no account.
    pub config_dir: Option<PathBuf>,
    /// Index into the configured accounts.
    pub selected: usize,
    /// What happens with the chosen account.
    pub purpose: Purpose,
    /// For [`Purpose::Rename`]: the new name.
    pub rename_to: Option<String>,
}

/// What a row action asks the account picker for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Attach (doc/0005).
    Attach,
    /// Stop (doc/0009).
    Stop,
    /// Remove (doc/0009).
    Remove,
    /// Rename a stopped session: wake it under the chosen account
    /// (doc/0027).
    Rename,
    /// Send a quick reply: stop and wake it under the chosen account
    /// (doc/0040).
    Reply,
    /// Restart it onto the installed Claude Code (doc/0047).
    Restart,
}

impl Purpose {
    /// The verb for messages: `attach`, `stop`, `remove`, `rename`,
    /// `reply`, `restart`.
    pub fn verb(self) -> &'static str {
        match self {
            Purpose::Attach => "attach",
            Purpose::Stop => "stop",
            Purpose::Remove => "remove",
            Purpose::Rename => "rename",
            Purpose::Reply => "reply",
            Purpose::Restart => "restart",
        }
    }
}

/// A destructive action waiting for `y` (doc/0009, doc/0011).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    /// Stop a working or blocked session; `detail` is its state label.
    Stop {
        action: SessionAction,
        detail: String,
    },
    /// Remove a session from the list.
    Remove { action: SessionAction },
    /// Hand off a session; every hand-off asks, since it moves the
    /// conversation and project context under the target account and its
    /// terms (doc/0004). `detail` is its state label; `interrupts` is set for
    /// a working or blocked session, whose stop interrupts the turn.
    Handoff {
        job: Box<HandoffJob>,
        detail: String,
        interrupts: bool,
    },
    /// Restart one session onto the installed Claude Code (doc/0047).
    Restart {
        action: SessionAction,
        cost: RestartCost,
    },
    /// Restart several sessions: only `Y` confirms (doc/0047).
    RestartMany(Box<RestartPlan>),
}

/// A running hand-off, for the status line and the row-action guard.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HandoffProgress {
    name: String,
    /// Short id of the session being handed off.
    id: String,
    /// Its `sessionId`.
    session_id: String,
    text: String,
}

/// A running restart, for the status line and the row-action guard
/// (doc/0047).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RestartRun {
    run: u64,
    /// Short ids of its sessions.
    ids: Vec<String>,
    text: String,
}

/// A running rename of a stopped session, for the status line and the
/// row-action guard (doc/0027).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RenameProgress {
    /// The current name.
    name: String,
    /// Short id of the session.
    id: String,
    /// Its `sessionId`.
    session_id: String,
    /// `renaming <old> → <new>`.
    head: String,
    text: String,
}

/// A running quick reply, for the status line and the row-action guard
/// (doc/0040).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplyProgress {
    /// The session's name.
    name: String,
    /// Short id of the session.
    id: String,
    /// Its `sessionId`.
    session_id: String,
    text: String,
}

/// A session whose wake for a rename is not tracked as activity
/// (doc/0027): its state tuples are not recorded while the rename runs,
/// and once it is listed stopped again its last tuple is taken without a
/// new change time. `done`: the rename reported back at that time.
///
/// A restart (doc/0047, `restart`) is quiet too: the row lists as stopped for a
/// moment, and that is no activity. Once it is listed live again its tuple is
/// compared with the one from before: the same keeps its time and its
/// acknowledgement, another (a turn it interrupted) is a change like any other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Quiet {
    done: Option<Instant>,
    restart: bool,
}

/// How long a finished rename keeps a session quiet while waiting for a
/// listing that shows it stopped again.
const QUIET_LINGER: Duration = Duration::from_secs(30);

/// A rename of a running session through an attach (doc/0027): once tower
/// is back, a listing from a poll started after the attach is compared
/// with the requested name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RenameIntent {
    /// Sidecar key of the session.
    key: String,
    /// Its short id.
    id: String,
    /// The name before.
    old: String,
    /// The requested name.
    new: String,
    /// The account whose command attached, once the attach is back.
    account: Option<String>,
    /// Cycle of the poll started after the attach, once reported.
    cycle: Option<u64>,
}

/// The question asked when the user quits while a hand-off runs (doc/0004,
/// doc/0011): quitting may leave the session stopped without having
/// continued, and the `handoff` record would be lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuitPrompt {
    /// Display name of the session being handed off.
    pub name: String,
}

impl QuitPrompt {
    /// The question, e.g. `a hand-off of say-ok is running; quitting may
    /// leave it stopped — quit?`.
    pub fn text(&self) -> String {
        format!(
            "a hand-off of {} is running; quitting may leave it stopped — quit?",
            self.name
        )
    }
}

/// The target picker of a hand-off with more than one candidate account
/// (doc/0004).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPicker {
    /// `sessionId` of the session.
    pub key: String,
    /// Display name.
    pub name: String,
    /// The owning account, `None` when unknown (`?`).
    pub owner: Option<String>,
    /// Candidate target accounts, in config order; never the owner, and
    /// only the owner's group unless `allow_cross_group_handoff` is set
    /// ([`handoff::targets`]).
    pub targets: Vec<String>,
    /// Index into `targets`.
    pub selected: usize,
}

/// A hand-off that failed with `Workspace not trusted` (doc/0004): `Ctrl+T`
/// runs the trust flow for the target account and retries once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrustedHandoff {
    /// The hand-off to retry.
    pub job: HandoffJob,
    /// The CLI's message.
    pub message: String,
}

/// What is drawn on top of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// Just the list.
    None,
    /// The key help.
    Help,
    /// The account picker.
    Picker(Picker),
    /// A yes/no confirmation.
    Confirm(Confirm),
    /// The hand-off target picker.
    Target(TargetPicker),
    /// A hand-off stopped at `Workspace not trusted`.
    Untrusted(Box<UntrustedHandoff>),
    /// The orchestrator's folder is not trusted by its account.
    OrchestratorUntrusted(Box<UntrustedOrchestrator>),
    /// A rename stopped at `Workspace not trusted` (doc/0027).
    RenameUntrusted(Box<UntrustedRename>),
    /// A quick reply stopped at `Workspace not trusted` (doc/0040).
    ReplyUntrusted(Box<UntrustedReply>),
}

/// A scrollable text window above everything else, e.g. the full text of
/// an `rm` refusal (doc/0009).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Popup {
    /// Window title.
    pub title: String,
    /// The text, one entry per line (the renderer wraps long lines).
    pub lines: Vec<String>,
    /// First visible (wrapped) line; the renderer clamps it.
    pub scroll: usize,
}

/// A window a background result opened while another window was open; it
/// waits until nothing else is open (doc/0011).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Waiting {
    Overlay(Box<Overlay>),
    Popup(Popup),
}

/// An attach waiting for its refresh (doc/0005): a poll that started after
/// `Enter` and a look at the sidecar file, at most
/// [`ATTACH_CHECK_TIMEOUT`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingAttach {
    /// Sidecar key of the session.
    key: String,
    /// What to attach to, with the account known at `Enter`.
    request: AttachRequest,
    /// The account is the picker's answer: recorded as `asked` once the
    /// refresh still shows no owner (doc/0003).
    asked: bool,
    deadline: Instant,
    /// Cycle of the poll started for it, once the runtime reports it.
    cycle: Option<u64>,
    /// The fresh listings so far, by account: whether each lists the
    /// short id, or why it failed.
    listed: Vec<(String, Result<bool, String>)>,
    /// Sidecar jobs numbered from here started after `Enter`.
    sidecar_from: u64,
    /// One of them has finished.
    sidecar_done: bool,
}

/// The orchestrator as this tower started it (doc/0010).
#[derive(Debug, Clone, Default)]
struct OrchestratorState {
    /// A start runs (or its trust flow); `o` waits for it.
    starting: bool,
    /// The session this tower just started, until a listing shows it: `o`
    /// attaches to it instead of starting a second one. Dropped after
    /// [`JUST_STARTED_POLLS`] good listings of its account without it.
    started: Option<JustStarted>,
}

/// A just started orchestrator not listed yet.
#[derive(Debug, Clone)]
struct JustStarted {
    account: Account,
    id: String,
    /// Good listings of `account` since, none of them showing `id`.
    misses: u32,
}

/// How many good listings of its account may miss a just started
/// orchestrator before `o` stops counting on it.
const JUST_STARTED_POLLS: u32 = 3;

/// Sidecar file jobs: one at a time, plus at most one queued save and one
/// queued check (doc/0002).
#[derive(Debug, Clone, Default)]
struct SidecarIo {
    /// Number of the job in flight.
    busy: Option<u64>,
    save_queued: bool,
    check_queued: bool,
    next_seq: u64,
}

impl PendingAttach {
    /// What the fresh listing of `account` said, once it arrived.
    fn listed_by(&self, account: &str) -> Option<&Result<bool, String>> {
        self.listed
            .iter()
            .find(|(a, _)| a == account)
            .map(|(_, r)| r)
    }
}

/// Where the subagent hooks and files live (doc/0029), once the runtime
/// enables them ([`App::enable_subagents`]).
#[derive(Debug, Clone)]
struct SubagentPaths {
    /// `<config dir>/claude-settings.json`, passed with `--settings`.
    settings: PathBuf,
    /// `<config dir>/subagents`.
    dir: PathBuf,
}

/// The subagent reads (doc/0029).
#[derive(Debug, Default)]
struct SubagentIo {
    /// A read runs; another is not started meanwhile.
    busy: bool,
    /// When the last read with pruning started.
    last_prune: Option<Instant>,
}

/// How often a subagent read also prunes stale files.
pub const SUBAGENT_PRUNE_EVERY: Duration = Duration::from_secs(60);

/// The config reload check in flight (doc/0022).
#[derive(Debug, Default)]
struct ConfigIo {
    /// A check runs; at most one at a time.
    busy: bool,
    /// Bumped by every save and editor run: a check that started before
    /// is stale and dropped.
    epoch: u64,
    /// The stamp of the config file version tower last read or wrote;
    /// `None` at start, so the first check reads the file once.
    stamp: Option<crate::sidecar::FileStamp>,
    /// Why the last reload was refused; shown until a reload succeeds.
    error: Option<String>,
    /// [`RESTART_NOTE`] while the file's accounts differ from tower's.
    restart_note: Option<&'static str>,
    /// The last finished save, for the Settings window to take.
    saved: Option<Result<SaveOutcome, SaveError>>,
}

impl SidecarIo {
    fn take_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.busy = Some(seq);
        seq
    }
}

/// What the logs panel shows.
#[derive(Debug, Clone, PartialEq)]
pub enum LogsView {
    /// A short note instead of output (stopped, interactive, unknown owner…).
    Note(String),
    /// The first fetch for this row is running.
    Loading,
    /// The replayed screen of the latest fetch, shared so drawing does not
    /// copy its history.
    Screen(Arc<LogScreen>),
    /// The latest fetch failed.
    Error(String),
}

/// The logs panel of the selected row (doc/0009), and its scrolling
/// (doc/0028).
#[derive(Debug, Clone, PartialEq)]
pub struct LogsPanel {
    /// Name and account of the row, for the panel title.
    pub title: String,
    /// What to draw.
    pub view: LogsView,
    /// The row the panel shows, when it has fetchable logs.
    target: Option<LogsTarget>,
    /// The fetch currently running, if any (at most one at a time).
    in_flight: Option<LogsTarget>,
    /// Fetch again as soon as the running fetch reports back.
    pending: bool,
    /// Whether the panel has the keys (`→`), not the list.
    focused: bool,
    /// Whether the panel takes the whole body (`f`); only with the focus.
    full: bool,
    /// The first line shown while scrolled up (paused on the current
    /// snapshot); `None` while following the output at the bottom.
    scroll: Option<usize>,
    /// Text rows inside the panel, as last drawn ([`App::set_logs_height`]).
    height: usize,
}

impl LogsPanel {
    fn new() -> LogsPanel {
        LogsPanel {
            title: String::new(),
            view: LogsView::Loading,
            target: None,
            in_flight: None,
            pending: false,
            focused: false,
            full: false,
            scroll: None,
            height: 10,
        }
    }

    /// The row whose logs are fetched, if any.
    pub fn target(&self) -> Option<&LogsTarget> {
        self.target.as_ref()
    }

    /// The fetch currently running, if any.
    pub fn in_flight(&self) -> Option<&LogsTarget> {
        self.in_flight.as_ref()
    }

    /// Whether the panel has the keys rather than the list (doc/0028).
    pub fn focused(&self) -> bool {
        self.focused
    }

    /// Whether the panel takes the whole body area (`f`, doc/0028).
    pub fn full_screen(&self) -> bool {
        self.full
    }

    /// The first line shown while paused (scrolled up); `None` while the
    /// panel follows the output (doc/0028).
    pub fn scroll(&self) -> Option<usize> {
        self.scroll
    }

    /// Whether the panel is scrolled up and frozen on its snapshot.
    pub fn paused(&self) -> bool {
        self.scroll.is_some()
    }

    /// Whether the panel shows a screen rebuilt without a full repaint
    /// since the stream started, which may lack parts of the screen
    /// ([`LogScreen::partial`], doc/0030).
    pub fn partial(&self) -> bool {
        matches!(&self.view, LogsView::Screen(screen) if screen.partial())
    }

    /// Text rows inside the panel, as last drawn.
    pub fn height(&self) -> usize {
        self.height
    }

    /// Where a paused panel is: the first and last line shown (1-based)
    /// and the number of lines it scrolls through. `None` while following
    /// or without a screen.
    pub fn position(&self) -> Option<(usize, usize, usize)> {
        let top = self.scroll?;
        let LogsView::Screen(screen) = &self.view else {
            return None;
        };
        let h = self.height.max(1);
        let len = screen.scroll_len(h);
        let top = top.min(len.saturating_sub(h));
        Some((top + 1, (top + h).min(len), len))
    }
}

/// A move of the logs panel's view (doc/0028).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scroll {
    Up(usize),
    Down(usize),
    Top,
    Bottom,
}

/// Whether a row is working: a live process with `state: working` or
/// `status: busy` (doc/0006). The log follower fetches those at its cadence
/// (doc/0030).
pub fn is_working(s: &Session) -> bool {
    s.has_live_process() && (s.state == Some(State::Working) || s.status == Some(Status::Busy))
}

/// The note for a row without a live process (doc/0009).
pub const NOTE_STOPPED: &str = "no live output — session stopped; attach to view it";
/// The note for an interactive row.
pub const NOTE_INTERACTIVE: &str =
    "interactive session in another terminal — tower shows no logs for it";
/// The note for a row whose owning account is unknown (doc/0009).
pub const NOTE_UNKNOWN_OWNER: &str = "owning account unknown (?) — logs need the account that hosts the session; attach once to choose it";

/// Severity of a status-line segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

/// One piece of the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusSegment {
    pub text: String,
    pub severity: Severity,
    /// The refresh time (`refreshed … ago`, `loading…`): the status line
    /// keeps it last and drops it first (doc/0020).
    pub refresh: bool,
}

#[derive(Debug, Clone)]
struct Message {
    text: String,
    severity: Severity,
    at: Instant,
}

/// Per-account poll state.
#[derive(Debug, Clone)]
struct AccountPoll {
    name: String,
    /// Last good rows; kept after a failed poll (doc/0001).
    rows: Option<Vec<Session>>,
    /// Error of the latest poll, when it failed.
    error: Option<String>,
    /// Warnings of the latest successful listing (skipped rows, …).
    warnings: Vec<String>,
    /// Poll cycle of the last good rows ([`PollUpdate::cycle`]).
    cycle: u64,
    /// When the last good rows arrived, as [`App::received`] numbered them.
    received: u64,
}

/// List actions, looked up from keys through [`list_action`] (doc/0011:
/// table-driven so remapping can be added later).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Up,
    Down,
    PageUp,
    PageDown,
    First,
    Last,
    Attach,
    NewSession,
    Stop,
    Remove,
    /// `a`: continue under another account (doc/0004).
    Handoff,
    /// `o`: attach to the orchestrator, starting it if missing (doc/0010).
    Orchestrator,
    /// `R`: resume a past conversation into the background through Claude
    /// Code's own picker (doc/0019).
    ResumePast,
    /// `m`: mark the highlighted row as seen (doc/0007).
    MarkSeen,
    ToggleLogs,
    /// `Esc`: cancel a waiting attach, else close the logs panel, else
    /// clear the filter.
    Close,
    Refresh,
    Help,
    Quit,
    /// `Ctrl+Z`: reserved for detaching inside a session; a no-op here.
    DetachKeyHint,
    /// `/`: type or edit the text filter (doc/0006).
    Filter,
    /// `p`: group by state / by project (doc/0006).
    ToggleGrouping,
    /// `i`: show / hide the Interactive group (doc/0006).
    ToggleInteractive,
    /// `Tab`: collapse / expand the group of the selected line (doc/0006).
    ToggleGroup,
    /// `c`: the Settings window (doc/0024).
    Settings,
    /// `e`: rename the session (doc/0027).
    Rename,
    /// `t`: send the session a quick reply (doc/0040).
    Reply,
    /// `→` / `l`: give the keys to the open logs panel (doc/0028).
    FocusLogs,
    /// `!`: a shell in the selected session's folder (doc/0037).
    Shell,
    /// `h`: the workspace's Home panel (doc/0045); nothing in other styles.
    PaneHome,
    /// `z`, `F2`: the workspace's terminal fills the window (doc/0045);
    /// nothing in other styles.
    PaneZoom,
    /// `P`: pin or unpin the session (doc/0047).
    Pin,
    /// `U`: restart the session, or a selected header's group, onto the
    /// installed Claude Code (doc/0047).
    Restart,
    /// `Ctrl+U`: restart every running session (doc/0047).
    RestartAll,
}

/// Keys of the logs panel while it has the focus (doc/0028), looked up
/// through [`logs_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogsAction {
    LineUp,
    LineDown,
    PageUp,
    PageDown,
    Top,
    /// `End` / `G`: the bottom, following the output again.
    Bottom,
    /// `f`: full screen on / off.
    FullScreen,
    /// `←` / `h` / `Esc`: the keys back to the list.
    Back,
    /// `Space`: close the panel.
    Close,
    Refresh,
    Help,
    Quit,
    DetachKeyHint,
}

/// Keys of the session list (doc/0011), for the help. Short enough that
/// the help fits a 24-row terminal: 14 rows, so with a blank row, a
/// heading and the 6 dialog or logs keys the help has 22 rows inside its
/// border.
pub const KEY_TABLE: &[(&str, &str)] = &[
    (
        "↑/↓, k/j",
        "move selection; PgUp/PgDn page; Home/End, g/G ends",
    ),
    ("Enter", "attach; on a group header: collapse / expand"),
    ("Tab", "collapse / expand the group of the selected line"),
    ("/", "filter by name, project, account; Esc clears it"),
    ("p, i", "group by state / project; show / hide interactive"),
    ("n, o", "new session; attach to the orchestrator (start it)"),
    ("R", "resume a past conversation (claude --resume)"),
    ("a, e", "continue under another account (hand-off); rename"),
    ("s, d", "stop (confirm when working or blocked); remove"),
    ("m, t", "mark the highlighted session as seen; quick reply"),
    ("P, U", "pin; restart (on a header: its group; Ctrl+U: all)"),
    (
        "Space, Esc, →",
        "toggle / close the logs panel; → scrolls it",
    ),
    (
        "!, c, r, ?",
        "shell in the folder; settings; refresh now; help",
    ),
    (
        "q/Ctrl+C, Ctrl+Z",
        "quit; inside a session: return to tower",
    ),
];

/// Keys of the logs panel while it has the focus (doc/0028), for the help,
/// which shows them instead of the dialog keys there.
pub const LOGS_KEY_TABLE: &[(&str, &str)] = &[
    ("↑/↓, k/j", "scroll one line"),
    ("PgUp/PgDn", "scroll one page (also Ctrl+U / Ctrl+D)"),
    ("Home/g, End/G", "top; bottom, following the output again"),
    ("f", "full screen on / off"),
    ("←, h, Esc", "back to the list"),
    ("Space", "close the logs panel"),
];

/// Keys of the workspace's terminal pane (doc/0045), for the help, which
/// shows them instead of the dialog keys there.
pub const PANE_KEY_TABLE: &[(&str, &str)] = &[
    (
        "↑↓, wheel, click",
        "select: shows it here; a stopped row stays stopped",
    ),
    ("click", "a group folds; the terminal gets the keys"),
    ("Enter", "gives its terminal the keys; wakes a stopped row"),
    (
        "Ctrl+Z, F12",
        "back to the list; other keys go to Claude Code",
    ),
    (
        "h, z or F2",
        "Home, nothing closes; zoom: the terminal fills all",
    ),
    (
        "drag, wheel, !",
        "copy, scroll a program without mouse; the shell",
    ),
];

/// Keys of the new-session dialog, for the help (doc/0011).
pub const DIALOG_KEY_TABLE: &[(&str, &str)] = &[
    ("Tab/Shift+Tab", "next / previous field"),
    ("Ctrl+S", "start in the background"),
    ("Ctrl+Enter, Alt+Enter", "start and attach"),
    (
        "Ctrl+G, Ctrl+P",
        "task in $VISUAL / $EDITOR; insert a template",
    ),
    ("Ctrl+T", "after \"not trusted\": open claude there, retry"),
    ("Esc", "cancel"),
];

/// Maps a key to a list action. Letters only match without Ctrl/Alt, so
/// `Ctrl+C` is never mistaken for `c`. `←` is never bound in the list (it
/// is Claude Code's key, doc/0011); `→` / `l` give the keys to the open
/// logs panel (doc/0028).
pub fn list_action(key: &KeyEvent) -> Option<Action> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if ctrl {
        return match key.code {
            KeyCode::Char('c') | KeyCode::Char('C') => Some(Action::Quit),
            KeyCode::Char('z') | KeyCode::Char('Z') => Some(Action::DetachKeyHint),
            KeyCode::Char('u') | KeyCode::Char('U') => Some(Action::RestartAll),
            _ => None,
        };
    }
    if alt {
        return None;
    }
    let action = match key.code {
        KeyCode::Up | KeyCode::Char('k') => Action::Up,
        KeyCode::Down | KeyCode::Char('j') => Action::Down,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        KeyCode::Home | KeyCode::Char('g') => Action::First,
        KeyCode::End | KeyCode::Char('G') => Action::Last,
        KeyCode::Enter => Action::Attach,
        KeyCode::Esc => Action::Close,
        KeyCode::Char('n') => Action::NewSession,
        KeyCode::Char('s') => Action::Stop,
        KeyCode::Char('d') => Action::Remove,
        KeyCode::Char(' ') => Action::ToggleLogs,
        KeyCode::Char('r') => Action::Refresh,
        KeyCode::Char('?') => Action::Help,
        KeyCode::Char('q') => Action::Quit,
        KeyCode::Char('a') => Action::Handoff,
        KeyCode::Char('o') => Action::Orchestrator,
        KeyCode::Char('R') => Action::ResumePast,
        KeyCode::Char('m') => Action::MarkSeen,
        KeyCode::Char('/') => Action::Filter,
        KeyCode::Char('p') => Action::ToggleGrouping,
        KeyCode::Char('i') => Action::ToggleInteractive,
        KeyCode::Tab => Action::ToggleGroup,
        KeyCode::Char('c') => Action::Settings,
        KeyCode::Char('e') => Action::Rename,
        KeyCode::Char('t') => Action::Reply,
        KeyCode::Right | KeyCode::Char('l') => Action::FocusLogs,
        KeyCode::Char('!') => Action::Shell,
        KeyCode::Char('h') => Action::PaneHome,
        KeyCode::Char('z') | KeyCode::F(2) => Action::PaneZoom,
        KeyCode::Char('P') => Action::Pin,
        KeyCode::Char('U') => Action::Restart,
        _ => return None,
    };
    Some(action)
}

/// Maps a key to a logs-panel action while the panel has the focus
/// (doc/0028). Letters only match without Ctrl/Alt; `Ctrl+U` / `Ctrl+D`
/// page as in a pager.
pub fn logs_action(key: &KeyEvent) -> Option<LogsAction> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if ctrl {
        return match key.code {
            KeyCode::Char('c' | 'C') => Some(LogsAction::Quit),
            KeyCode::Char('z' | 'Z') => Some(LogsAction::DetachKeyHint),
            KeyCode::Char('u' | 'U') => Some(LogsAction::PageUp),
            KeyCode::Char('d' | 'D') => Some(LogsAction::PageDown),
            _ => None,
        };
    }
    if alt {
        return None;
    }
    let action = match key.code {
        KeyCode::Up | KeyCode::Char('k') => LogsAction::LineUp,
        KeyCode::Down | KeyCode::Char('j') => LogsAction::LineDown,
        KeyCode::PageUp => LogsAction::PageUp,
        KeyCode::PageDown => LogsAction::PageDown,
        KeyCode::Home | KeyCode::Char('g') => LogsAction::Top,
        KeyCode::End | KeyCode::Char('G') => LogsAction::Bottom,
        KeyCode::Char('f') => LogsAction::FullScreen,
        KeyCode::Left | KeyCode::Char('h') | KeyCode::Esc => LogsAction::Back,
        KeyCode::Char(' ') => LogsAction::Close,
        KeyCode::Char('r') => LogsAction::Refresh,
        KeyCode::Char('?') => LogsAction::Help,
        KeyCode::Char('q') => LogsAction::Quit,
        _ => return None,
    };
    Some(action)
}

/// The application state.
pub struct App {
    config: Config,
    home: PathBuf,
    environ: Box<dyn EnvironReader>,
    /// Processes rule 1 accepted on earlier polls, in memory only
    /// (doc/0017).
    known: KnownProcesses,
    /// Canonical config dirs: the accounts' resolved once, process values
    /// once each (doc/0001: no `canonicalize` per poll).
    canon: CanonCache,
    /// Tower's sidecar state; the runtime saves it on [`Effect::SaveSidecar`].
    pub sidecar: Sidecar,
    polls: Vec<AccountPoll>,
    /// Number of successful listings received so far: orders the accounts'
    /// last good rows by arrival (doc/0017).
    received: u64,
    /// Every merged session, in the display order of the current grouping,
    /// including rows a filter, a collapsed group or `i` hides.
    sessions: Vec<MergedSession>,
    /// The visible lines: headers and rows.
    entries: Vec<Entry>,
    /// Index into `entries`.
    selected: usize,
    selected_key: Option<Selected>,
    /// Grouping by state or by project (`p`, doc/0006).
    grouping: Grouping,
    /// Whether the Interactive group is shown (`i`, doc/0006).
    show_interactive: bool,
    /// Groups the user collapsed or expanded, against their default; kept
    /// for the session only (doc/0006).
    folded: HashMap<GroupKey, bool>,
    /// The text filter (`/`, doc/0006).
    filter: Filter,
    overlay: Overlay,
    dialog: Option<Dialog>,
    /// The resume window of `R` (doc/0019), when open.
    resume: Option<ResumeWindow>,
    /// The rename window of `e` (doc/0027), when open.
    rename: Option<RenameWindow>,
    /// The rename of a stopped session running on a worker thread.
    renaming: Option<RenameProgress>,
    /// Sessions whose rename wake is not tracked as activity, by key.
    quiet: HashMap<String, Quiet>,
    /// A running session's rename through an attach, until the name is
    /// compared after it.
    rename_attach: Option<RenameIntent>,
    /// The quick reply window of `t` (doc/0040), when open.
    reply: Option<ReplyWindow>,
    /// Quick replies running on worker threads, in the order started.
    replying: Vec<ReplyProgress>,
    /// Every restart on its way (doc/0047).
    restarting: Vec<RestartRun>,
    /// Numbers the restarts.
    restart_runs: u64,
    /// Where the config came from, once the runtime says
    /// ([`App::set_config_source`]).
    config_source: Option<ConfigSource>,
    logs: Option<LogsPanel>,
    popup: Option<Popup>,
    /// Windows opened by background results while another was open.
    waiting: VecDeque<Waiting>,
    /// An attach waiting for its refresh.
    pending_attach: Option<PendingAttach>,
    /// Added to the message after the next attach (e.g. the refresh timed
    /// out).
    attach_note: Option<String>,
    /// Sidecar saves and checks on worker threads.
    sidecar_io: SidecarIo,
    /// Poll cycle of the last save a poll asked for: activity times are
    /// saved at most once per cycle (doc/0006).
    save_cycle: Option<u64>,
    /// Activity times changed after this cycle's save; the next cycle
    /// saves them.
    activity_pending: bool,
    /// Short id of the session the running attach went to: a successful
    /// attach acknowledges its highlight (doc/0007).
    attached_id: Option<String>,
    /// Why the last sidecar check failed; shown until one succeeds.
    check_error: Option<String>,
    /// `config.toml` reloads and saves (doc/0022).
    config_io: ConfigIo,
    /// The Settings window, when open (doc/0024).
    settings: Option<SettingsWindow>,
    /// The Settings window handed over to the editor (`e`): it opens again
    /// once the editor has saved a valid file.
    reopen_settings: bool,
    /// Number of the latest project scan; the open dialog waits for it.
    scan: u64,
    /// Whether tower runs as root (hides `bypassPermissions`, doc/0008).
    root: bool,
    /// The orchestrator's folder, `<config dir>/orchestrator` (doc/0010).
    orchestrator_dir: PathBuf,
    /// The templates folder, `<config dir>/templates` (doc/0036).
    templates_dir: PathBuf,
    /// Template loads started; a picker waits for the one it was opened
    /// with.
    template_loads: u64,
    /// The slash commands by account and folder (doc/0042), with the load
    /// that refreshes each.
    commands: HashMap<CommandKey, CommandCache>,
    /// Slash-command loads started.
    command_loads: u64,
    /// The subagent settings file and folder, when enabled (doc/0029).
    subagent_paths: Option<SubagentPaths>,
    /// Running subagents by `sessionId`, from the last read.
    subagents: HashMap<String, Vec<Subagent>>,
    subagent_io: SubagentIo,
    orchestrator: OrchestratorState,
    message: Option<Message>,
    handoff: Option<HandoffProgress>,
    /// Open while asking whether to quit during a hand-off; above
    /// everything else.
    quit_prompt: Option<QuitPrompt>,
    warnings: Vec<String>,
    last_refresh: Option<Instant>,
    /// Rows per page for PgUp/PgDn; the renderer keeps it current.
    pub page_size: usize,
    /// Scroll state of the list widget, kept between frames.
    pub list_state: ListState,
    /// Whether colours may be used (`NO_COLOR` unset).
    pub color: bool,
    /// The renderer (doc/0020). [`App::new`] starts with the minimal one;
    /// the runtime applies the config's `[ui] style`, as it applies
    /// `NO_COLOR` to [`App::color`].
    pub style: UiStyle,
    /// The dashboard's colour theme (doc/0021), from the config's
    /// `[ui] theme`; [`App::set_theme`] switches it live. `NO_COLOR`
    /// ([`App::color`]) overrides it.
    pub theme: UiTheme,
    /// The config's `[ui] color_depth` (doc/0038), or the Settings
    /// window's preview of it; [`App::depth`] resolves `auto`.
    pub color_depth: ColorDepth,
    /// The depth the environment announces ([`ColorDepth::detect`]),
    /// which `auto` stands for. [`App::new`] assumes truecolor; the
    /// runtime sets it from `COLORTERM` and `TERM`.
    pub detected_depth: ColorDepth,
    /// The dashboard fell back to the minimal layout on a small terminal
    /// and the status line said so; said once per run.
    style_fallback_noted: bool,
    /// The theme gave way to `ansi16` on a 16-colour terminal and the
    /// status line said so; said once per run (doc/0038).
    theme_fallback_noted: bool,
    /// Whether the terminal reports `Ctrl+Enter` distinctly (keyboard
    /// enhancement is on); the dialog footer then shows it instead of
    /// `Alt+Enter` (doc/0011).
    pub keyboard_enhanced: bool,
    /// `git status` results by folder, for the details panel (doc/0037).
    git: GitCache,
    /// Whether the last frame drew a details panel that shows the `git`
    /// line; only then is git asked (doc/0037).
    git_shown: bool,
    /// Each account's plan usage and its probes (doc/0043).
    usage: UsageBoard,
    /// Tower's usage folder: the probe's own row is hidden (doc/0043).
    usage_folder: ProbeFolder,
    /// The usage cache shared with `tower usage` (doc/0054).
    usage_cache: PathBuf,
    /// Local time for the usage texts; UTC in tests.
    pub clock: Clock,
    /// The workspace style's pane (doc/0045).
    pane: workspace::PaneState,
    /// `tower open` and `--solo` (doc/0053).
    open: open::OpenState,
}

impl App {
    /// Creates the app. `home` shortens paths for display; `environ` reads
    /// `/proc/<pid>/environ` for ownership (fakes in tests).
    pub fn new(
        config: Config,
        home: PathBuf,
        sidecar: Sidecar,
        environ: Box<dyn EnvironReader>,
    ) -> App {
        let polls = config
            .accounts
            .iter()
            .map(|a| AccountPoll {
                name: a.name.clone(),
                rows: None,
                error: None,
                warnings: Vec::new(),
                cycle: 0,
                received: 0,
            })
            .collect();
        let canon = CanonCache::for_accounts(&config.accounts, &home);
        let default_dir = paths::Dirs::new(home.clone(), None).config_dir;
        let orchestrator_dir = orchestrator::dir(&default_dir);
        let templates_dir = templates::dir(&default_dir);
        let theme = config.ui_theme;
        let color_depth = config.ui_color_depth;
        App {
            config,
            home,
            environ,
            known: KnownProcesses::default(),
            canon,
            sidecar,
            polls,
            received: 0,
            sessions: Vec::new(),
            entries: Vec::new(),
            selected: 0,
            selected_key: None,
            grouping: Grouping::State,
            show_interactive: true,
            folded: HashMap::new(),
            filter: Filter::default(),
            overlay: Overlay::None,
            dialog: None,
            resume: None,
            rename: None,
            renaming: None,
            quiet: HashMap::new(),
            rename_attach: None,
            reply: None,
            replying: Vec::new(),
            restarting: Vec::new(),
            restart_runs: 0,
            config_source: None,
            logs: None,
            popup: None,
            waiting: VecDeque::new(),
            pending_attach: None,
            attach_note: None,
            sidecar_io: SidecarIo::default(),
            save_cycle: None,
            activity_pending: false,
            attached_id: None,
            check_error: None,
            config_io: ConfigIo::default(),
            settings: None,
            reopen_settings: false,
            scan: 0,
            root: dispatch::is_root(),
            orchestrator_dir,
            templates_dir,
            template_loads: 0,
            commands: HashMap::new(),
            command_loads: 0,
            subagent_paths: None,
            subagents: HashMap::new(),
            subagent_io: SubagentIo::default(),
            orchestrator: OrchestratorState::default(),
            message: None,
            handoff: None,
            quit_prompt: None,
            warnings: Vec::new(),
            last_refresh: None,
            page_size: 10,
            list_state: ListState::default(),
            color: true,
            style: UiStyle::Minimal,
            theme,
            color_depth,
            detected_depth: ColorDepth::Truecolor,
            style_fallback_noted: false,
            theme_fallback_noted: false,
            keyboard_enhanced: false,
            git: GitCache::default(),
            git_shown: false,
            usage: UsageBoard::default(),
            usage_folder: ProbeFolder {
                path: usage::dir(&default_dir),
                canonical: None,
            },
            usage_cache: crate::usagecache::cache_path(&default_dir),
            clock: Clock::LOCAL,
            pane: workspace::PaneState::default(),
            open: open::OpenState::default(),
        }
    }

    /// Overrides the root check (tests; doc/0008 hides `bypassPermissions`
    /// for root).
    pub fn set_root(&mut self, root: bool) {
        self.root = root;
    }

    /// Sets tower's config dir; the orchestrator runs in its
    /// `orchestrator` folder (doc/0010) and the templates are read from its
    /// `templates` folder (doc/0036). Without it, `~/.config/watchtower`.
    pub fn set_config_dir(&mut self, config_dir: &std::path::Path) {
        self.orchestrator_dir = orchestrator::dir(config_dir);
        self.templates_dir = templates::dir(config_dir);
        self.usage_folder = ProbeFolder::for_config_dir(config_dir);
        self.usage_cache = crate::usagecache::cache_path(config_dir);
    }

    /// The templates folder (doc/0036).
    pub fn templates_dir(&self) -> &std::path::Path {
        &self.templates_dir
    }

    /// A new template picker, still loading, and the effect that loads the
    /// folder for it (doc/0036). The window that hosts the picker keeps it
    /// and gives it its keys; [`App::templates_loaded`] fills it.
    pub fn new_template_picker(&mut self) -> (TemplatePicker, Effect) {
        self.template_loads += 1;
        let id = self.template_loads;
        let picker = TemplatePicker::new(id, self.templates_dir.clone(), &self.home);
        let load = TemplateLoad {
            id,
            folder: self.templates_dir.clone(),
        };
        (picker, Effect::LoadTemplates(load))
    }

    /// The open template picker, whichever window hosts it: the
    /// new-session dialog (doc/0036) or the quick reply window (doc/0040).
    fn template_picker_mut(&mut self) -> Option<&mut TemplatePicker> {
        if let Some(picker) = self.dialog.as_mut().and_then(|d| d.templates.as_mut()) {
            return Some(picker);
        }
        self.reply.as_mut().and_then(|r| r.templates.as_mut())
    }

    /// Hands the finished load `id` to the open picker that waits for it;
    /// a load for a picker closed meanwhile is dropped. Skipped files are
    /// reported once, in the status line (doc/0036).
    pub fn templates_loaded(&mut self, id: u64, list: TemplateList) -> Vec<Effect> {
        let note = list.skipped_note();
        let Some(picker) = self.template_picker_mut() else {
            return Vec::new();
        };
        if picker.load_id() != id || !picker.is_loading() {
            return Vec::new();
        }
        picker.set_list(list);
        if let Some(note) = note {
            self.set_message(note, Severity::Warning);
        }
        Vec::new()
    }

    // ---- slash-command suggestions (doc/0042) -------------------------------

    /// The account and folder whose slash commands the open dialog's task
    /// field offers: the chosen account and project (none while no project
    /// is chosen).
    fn dialog_command_key(&self) -> Option<CommandKey> {
        let d = self.dialog.as_ref()?;
        let account = self.config.accounts.get(d.account.index())?;
        let project = d.selected_project()?;
        Some(CommandKey {
            account: account.name.clone(),
            folder: project.path.clone(),
        })
    }

    /// The account and folder of the open reply window: the owner and the
    /// session's folder.
    fn reply_command_key(&self) -> Option<CommandKey> {
        let r = self.reply.as_ref()?;
        Some(CommandKey {
            account: r.account.clone(),
            folder: r.folder.clone()?,
        })
    }

    /// What the cache has for `key`: the last list, else `Loading`.
    fn cached_commands(&self, key: &CommandKey) -> Commands {
        match self.commands.get(key).and_then(|c| c.list.clone()) {
            Some(list) => Commands::Ready(list),
            None => Commands::Loading,
        }
    }

    /// Points the dialog's and the reply window's menus at the account and
    /// folder they show now, and returns the load that refreshes the list
    /// of one whose account or folder changed, or that just opened
    /// (doc/0042): at most one load per tick and none while one for the
    /// same account and folder runs. The cached list shows meanwhile.
    pub fn start_command_load(&mut self) -> Option<CommandLoad> {
        let wanted = [self.dialog_command_key(), self.reply_command_key()];
        let mut start = None;
        for (host, want) in wanted.into_iter().enumerate() {
            let current = match host {
                0 => self.dialog.as_ref().map(|d| d.slash.key().cloned()),
                _ => self.reply.as_ref().map(|r| r.slash.key().cloned()),
            };
            let Some(current) = current else {
                continue;
            };
            if current == want {
                continue;
            }
            let commands = want
                .as_ref()
                .map_or(Commands::None, |k| self.cached_commands(k));
            match host {
                0 => {
                    if let Some(d) = self.dialog.as_mut() {
                        d.slash.set_source(want.clone(), commands);
                    }
                }
                _ => {
                    if let Some(r) = self.reply.as_mut() {
                        r.slash.set_source(want.clone(), commands);
                    }
                }
            }
            if start.is_none()
                && let Some(key) = want
                && let Some(account) = self.config.account(&key.account).cloned()
            {
                let entry = self.commands.entry(key.clone()).or_default();
                if entry.loading.is_none() {
                    self.command_loads += 1;
                    entry.loading = Some(self.command_loads);
                    start = Some(CommandLoad {
                        id: self.command_loads,
                        account,
                        folder: key.folder,
                    });
                }
            }
        }
        start
    }

    /// Takes a finished slash-command load (doc/0042): the list is cached
    /// for its account and folder and shown by the menus pointed at them.
    pub fn commands_loaded(&mut self, load: &CommandLoad, list: CommandList) {
        let key = load.key();
        let list = Arc::new(list);
        let entry = self.commands.entry(key.clone()).or_default();
        if entry.loading == Some(load.id) {
            entry.loading = None;
        }
        entry.list = Some(Arc::clone(&list));
        if let Some(d) = self.dialog.as_mut()
            && d.slash.key() == Some(&key)
        {
            d.slash.set_commands(Commands::Ready(Arc::clone(&list)));
        }
        if let Some(r) = self.reply.as_mut()
            && r.slash.key() == Some(&key)
        {
            r.slash.set_commands(Commands::Ready(list));
        }
        // Keep the cache small: drop idle lists no window shows.
        if self.commands.len() > COMMAND_CACHE_MAX {
            let shown = [self.dialog_command_key(), self.reply_command_key()];
            self.commands
                .retain(|k, c| c.loading.is_some() || shown.iter().any(|s| s.as_ref() == Some(k)));
        }
    }

    /// The orchestrator's folder (doc/0010).
    pub fn orchestrator_dir(&self) -> &std::path::Path {
        &self.orchestrator_dir
    }

    /// Enables subagent tracking (doc/0029) with tower's config dir: while
    /// `[sessions] track_subagents` is on, the sessions tower starts get
    /// `--settings <config dir>/claude-settings.json` and the files under
    /// `<config dir>/subagents` are read after each poll. Without this call
    /// (tests), nothing is passed or read.
    pub fn enable_subagents(&mut self, config_dir: &std::path::Path) {
        self.subagent_paths = Some(SubagentPaths {
            settings: subagents::settings_path(config_dir),
            dir: subagents::dir(config_dir),
        });
    }

    /// The `--settings` file for a session tower starts now: `None` while
    /// tracking is off or not enabled (doc/0029).
    pub fn claude_settings(&self) -> Option<PathBuf> {
        if !self.config.track_subagents {
            return None;
        }
        self.subagent_paths.as_ref().map(|p| p.settings.clone())
    }

    /// The running subagents of `session` (doc/0029), oldest first: only
    /// while tracking is on and the row is live and `working`
    /// ([`subagents::is_current`]); otherwise none.
    pub fn subagents_of(&self, session: &Session) -> &[Subagent] {
        if !self.config.track_subagents || !subagents::is_current(session) {
            return &[];
        }
        session
            .session_id
            .as_deref()
            .and_then(|id| self.subagents.get(id))
            .map_or(&[], Vec::as_slice)
    }

    /// The read to run for [`Effect::ReadSubagents`]: the files of the
    /// current rows, with pruning at most every [`SUBAGENT_PRUNE_EVERY`]
    /// (sessions no full listing shows, doc/0017's conditions). `None`
    /// while a read runs, or when tracking is off or not enabled (then the
    /// subagents are forgotten).
    pub fn start_subagent_read(&mut self, now: Instant) -> Option<subagents::ReadJob> {
        let paths = self.subagent_paths.as_ref()?;
        if !self.config.track_subagents {
            self.subagents.clear();
            return None;
        }
        if self.subagent_io.busy {
            return None;
        }
        let current = self
            .sessions
            .iter()
            .filter(|m| subagents::is_current(&m.session))
            .filter_map(|m| m.session.session_id.clone())
            .collect();
        let due = self
            .subagent_io
            .last_prune
            .is_none_or(|t| now.saturating_duration_since(t) >= SUBAGENT_PRUNE_EVERY);
        let prune = due.then(|| {
            let complete = self
                .polls
                .iter()
                .all(|p| p.rows.is_some() && p.error.is_none() && p.warnings.is_empty());
            let listed = self
                .polls
                .iter()
                .filter(|p| p.error.is_none())
                .flat_map(|p| p.rows.iter().flatten())
                .filter_map(|s| s.session_id.clone())
                .collect();
            (listed, complete)
        });
        if prune.is_some() {
            self.subagent_io.last_prune = Some(now);
        }
        self.subagent_io.busy = true;
        Some(subagents::ReadJob {
            dir: paths.dir.clone(),
            current,
            prune,
        })
    }

    /// Takes the result of a subagent read.
    pub fn subagents_read(&mut self, found: HashMap<String, Vec<Subagent>>) {
        self.subagent_io.busy = false;
        self.subagents = if self.config.track_subagents {
            found
        } else {
            HashMap::new()
        };
    }

    /// Records where the config came from (doc/0002). A missing file means
    /// the built-in defaults, which is easy to miss: tower then shows a
    /// warning in the status line.
    pub fn set_config_source(&mut self, source: ConfigSource) {
        if !source.found {
            self.add_warning(self.missing_config_warning(&source));
        }
        self.config_source = Some(source);
    }

    /// The warning for a missing config file.
    fn missing_config_warning(&self, source: &ConfigSource) -> String {
        format!(
            "no config at {}; using defaults — tower setup writes one",
            source.shown(Some(&self.home))
        )
    }

    /// The config file now exists (`found`) or not: updates the source and
    /// its warning.
    fn set_config_found(&mut self, found: bool) {
        let Some(mut source) = self.config_source.clone() else {
            return;
        };
        if source.found == found {
            return;
        }
        let warning = self.missing_config_warning(&source);
        source.found = found;
        if found {
            self.warnings.retain(|w| *w != warning);
        } else {
            self.add_warning(warning);
        }
        self.config_source = Some(source);
    }

    /// Where the config came from, when the runtime said.
    pub fn config_source(&self) -> Option<&ConfigSource> {
        self.config_source.as_ref()
    }

    /// The project list's text when no project was found (doc/0008): it
    /// names the config file and whether it was loaded.
    pub fn no_projects_text(&self) -> String {
        match &self.config_source {
            Some(source) if source.found => format!(
                "no projects found — set project_roots or extra_projects in {} (loaded)",
                source.shown(Some(&self.home))
            ),
            Some(source) => format!(
                "no projects found — no config at {} (using defaults); tower setup writes it \
                 with your project folders",
                source.shown(Some(&self.home))
            ),
            None => {
                "no projects found — set project_roots or extra_projects in config.toml".to_owned()
            }
        }
    }

    /// The resume window of `R`, when open (doc/0019).
    pub fn resume_window(&self) -> Option<&ResumeWindow> {
        self.resume.as_ref()
    }

    /// The new-session dialog, when open.
    pub fn dialog(&self) -> Option<&Dialog> {
        self.dialog.as_ref()
    }

    /// The logs panel, when open.
    pub fn logs(&self) -> Option<&LogsPanel> {
        self.logs.as_ref()
    }

    /// Whether the open logs panel has the keys (doc/0028).
    pub fn logs_focused(&self) -> bool {
        self.logs.as_ref().is_some_and(|p| p.focused)
    }

    /// Records the text rows inside the logs panel; the renderer calls it
    /// before drawing the panel, so paging uses the panel's height and a
    /// paused panel's first line stays within the history after a resize
    /// (doc/0028).
    pub fn set_logs_height(&mut self, height: usize) {
        let Some(panel) = self.logs.as_mut() else {
            return;
        };
        panel.height = height;
        if let (Some(top), LogsView::Screen(screen)) = (panel.scroll, &panel.view) {
            panel.scroll = Some(top.min(screen.max_top(height.max(1))));
        }
    }

    /// The popup window, when open.
    pub fn popup(&self) -> Option<&Popup> {
        self.popup.as_ref()
    }

    /// The popup, for the renderer to clamp its scroll offset.
    pub fn popup_mut(&mut self) -> Option<&mut Popup> {
        self.popup.as_mut()
    }

    /// The configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Home directory used for `~` shortening.
    pub fn home(&self) -> &std::path::Path {
        &self.home
    }

    /// Merged sessions in display order.
    pub fn sessions(&self) -> &[MergedSession] {
        &self.sessions
    }

    /// The list lines: group headers and rows.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Index into [`App::entries`] of the selected line (a row or a group
    /// header), if any.
    pub fn selected_entry(&self) -> Option<usize> {
        // Nothing is selected on the workspace's Home panel (doc/0045).
        (!self.pane_home() && self.selected < self.entries.len()).then_some(self.selected)
    }

    /// The group header that is selected, if the selection is on one.
    pub fn selected_header(&self) -> Option<&GroupKey> {
        match self.entries.get(self.selected_entry()?)? {
            Entry::Header { group, .. } => Some(group),
            Entry::Row(_) => None,
        }
    }

    /// The current grouping (`p`, doc/0006).
    pub fn grouping(&self) -> Grouping {
        self.grouping
    }

    /// Whether the Interactive group is shown (`i`, doc/0006).
    pub fn shows_interactive(&self) -> bool {
        self.show_interactive
    }

    /// Whether `group` is collapsed; while a filter is active every group
    /// shows its matches (doc/0006).
    pub fn is_collapsed(&self, group: &GroupKey) -> bool {
        !self.filter_active() && !self.folded_open(group)
    }

    /// The group's remembered state: the user's choice this session, else
    /// its default.
    fn folded_open(&self, group: &GroupKey) -> bool {
        self.folded
            .get(group)
            .copied()
            .unwrap_or_else(|| group.default_expanded())
    }

    /// The filter text; empty when no filter is set.
    pub fn filter_text(&self) -> &str {
        &self.filter.text
    }

    /// Whether the filter's input line has the keys.
    pub fn filter_editing(&self) -> bool {
        self.filter.editing
    }

    /// Whether a non-empty filter restricts the list.
    pub fn filter_active(&self) -> bool {
        !self.filter.text.trim().is_empty()
    }

    /// Whether the session matches the filter (doc/0006): name, project
    /// (`cwd` as listed and with `~`) and account. True without a filter.
    pub fn matches_filter(&self, m: &MergedSession) -> bool {
        let s = &m.session;
        let short = paths::shorten_home(&s.cwd, &self.home);
        groups::filter_matches(
            &self.filter.text,
            &[&s.display_name(), &s.cwd, &short, m.owner.label()],
        )
    }

    /// Number of sessions the filter lets through, whatever the groups'
    /// collapse state; interactive rows only while they are shown.
    pub fn filter_match_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|m| self.show_interactive || !m.session.is_interactive())
            .filter(|m| self.matches_filter(m))
            .count()
    }

    /// The line the list shows when it has nothing to draw after the first
    /// poll: no sessions at all, or every row hidden by the filter or the
    /// `i` toggle (doc/0006). Collapsed groups keep their headers, so they
    /// never empty the list on their own.
    pub fn empty_list_text(&self) -> String {
        if self.sessions.is_empty() {
            return "No sessions. Press n to start one.".to_owned();
        }
        let mut reasons = Vec::new();
        if self.filter_active() {
            reasons.push(format!(
                "no match for filter \"{}\" (Esc clears)",
                self.filter.text.trim()
            ));
        }
        if !self.show_interactive {
            let hidden = self
                .sessions
                .iter()
                .filter(|m| m.session.is_interactive())
                .count();
            if hidden > 0 {
                reasons.push(format!("{hidden} interactive hidden (i shows)"));
            }
        }
        if reasons.is_empty() {
            "Nothing to show.".to_owned()
        } else {
            format!("Nothing to show: {}", reasons.join("; "))
        }
    }

    /// Number of highlighted sessions the filter hides: the attention
    /// counter still counts them and says "(filtered)" (doc/0006, doc/0007).
    pub fn attention_filtered(&self) -> usize {
        if !self.filter_active() {
            return 0;
        }
        self.sessions
            .iter()
            .filter(|m| self.is_highlighted(m) && !self.matches_filter(m))
            .count()
    }

    /// Whether the user pinned this row (doc/0047). The orchestrator and
    /// interactive rows keep their own groups, whatever the sidecar says.
    pub fn is_pinned(&self, m: &MergedSession) -> bool {
        !m.session.is_interactive()
            && !orchestrator::is_orchestrator(&m.session)
            && m.session
                .id
                .as_deref()
                .is_some_and(|id| self.sidecar.is_pinned(id))
    }

    /// The group a row is listed in when grouping by state: Pinned for a
    /// pinned row, else what its state gives it (doc/0006, doc/0047).
    pub fn list_group(&self, m: &MergedSession) -> Group {
        if self.is_pinned(m) {
            Group::Pinned
        } else {
            groups::classify(&m.session)
        }
    }

    /// The sessions of a list group that the filter lets through.
    pub fn group_members(&self, key: &GroupKey) -> Vec<&MergedSession> {
        self.sessions
            .iter()
            .filter(|m| match key {
                GroupKey::State(g) => self.list_group(m) == *g,
                GroupKey::Project(p) => {
                    let g = groups::classify(&m.session);
                    g != Group::Orchestrator
                        && g != Group::Interactive
                        && paths::shorten_home(&m.session.cwd, &self.home) == *p
                }
            })
            .filter(|m| self.matches_filter(m))
            .collect()
    }

    /// The terminal title tower wants: `None` when `[ui] tab_title` leaves it
    /// alone. The counter is the status line's (doc/0007, doc/0047).
    pub fn tab_title(&self) -> Option<String> {
        self.config
            .ui_tab_title
            .then(|| crate::tabtitle::text(self.attention_count()))
    }

    /// The selected session, if any.
    pub fn selected_session(&self) -> Option<&MergedSession> {
        match self.entries.get(self.selected_entry()?)? {
            Entry::Row(i) => self.sessions.get(*i),
            Entry::Header { .. } => None,
        }
    }

    /// When the session last changed state, Unix ms (doc/0006): the same
    /// value `tower status --json` reports as `lastChangeAt`.
    pub fn last_change_at(&self, m: &MergedSession, now_ms: i64) -> Option<i64> {
        change_at(&self.quiet, &self.sidecar, &m.session, now_ms)
    }

    /// Whether the row is highlighted for attention (doc/0007). A session
    /// tower wakes to rename it is never highlighted for that wake
    /// (doc/0027).
    pub fn is_highlighted(&self, m: &MergedSession) -> bool {
        if m.session.key().is_some_and(|k| self.quiet.contains_key(k)) {
            return false;
        }
        activity::highlighted(&m.session, &self.sidecar)
    }

    /// Number of highlighted sessions, for the status bar's `N need you`.
    /// Counts every row, whatever the view shows (doc/0007).
    pub fn attention_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|m| self.is_highlighted(m))
            .count()
    }

    /// Number of highlighted rows in `group`, for its header (doc/0007).
    pub fn highlighted_in(&self, group: Group) -> usize {
        self.sessions
            .iter()
            .filter(|m| groups::classify(&m.session) == group && self.is_highlighted(m))
            .count()
    }

    /// Acknowledges the highlight of the session with `key` (doc/0007):
    /// stores its current tuple as `acknowledged`. Only rows that need
    /// attention are acknowledged. Returns true when the sidecar changed.
    fn acknowledge(&mut self, key: &str) -> bool {
        let Some(m) = self.sessions.iter().find(|m| m.session.key() == Some(key)) else {
            return false;
        };
        if !activity::needs_attention(&m.session) {
            return false;
        }
        let tuple = StateTuple::of(&m.session);
        self.sidecar.acknowledge(key, &tuple)
    }

    /// `m`: marks the selected row as seen (doc/0007, doc/0011).
    fn mark_seen(&mut self) -> Vec<Effect> {
        let Some(m) = self.selected_session() else {
            return Vec::new();
        };
        let name = m.session.display_name();
        if !self.is_highlighted(m) {
            self.set_message(format!("{name} is not highlighted"), Severity::Info);
            return Vec::new();
        }
        let Some(key) = m.session.key().map(str::to_owned) else {
            return Vec::new();
        };
        if !self.acknowledge(&key) {
            return Vec::new();
        }
        self.set_message(format!("marked {name} as seen"), Severity::Info);
        vec![Effect::SaveSidecar]
    }

    /// The current overlay.
    pub fn overlay(&self) -> &Overlay {
        &self.overlay
    }

    /// The quit question while a hand-off runs, when open (doc/0004). It is
    /// drawn and handled above every other window.
    pub fn quit_prompt(&self) -> Option<&QuitPrompt> {
        self.quit_prompt.as_ref()
    }

    /// True once at least one account has reported (successfully or not).
    pub fn has_polled(&self) -> bool {
        self.last_refresh.is_some() || self.polls.iter().any(|p| p.error.is_some())
    }

    /// Adds a persistent warning (e.g. the sidecar was corrupt, a save failed).
    pub fn add_warning(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.warnings.contains(&text) {
            self.warnings.push(text);
        }
    }

    /// Switches the dashboard's colour theme; the next frame draws with it
    /// (doc/0021). For a settings window; no key changes it.
    pub fn set_theme(&mut self, theme: UiTheme) {
        self.theme = theme;
    }

    /// The colours the terminal shows (doc/0038): `[ui] color_depth`, with
    /// `auto` standing for [`App::detected_depth`].
    pub fn depth(&self) -> ColorDepth {
        self.color_depth.resolve(self.detected_depth)
    }

    /// The theme the dashboard draws with: [`App::theme`], or `ansi16`
    /// when it needs more colours than [`App::depth`] (doc/0038).
    pub fn drawn_theme(&self) -> UiTheme {
        self.theme.shown_at(self.depth())
    }

    /// Called by the renderer while the dashboard draws `ansi16` in place
    /// of [`App::theme`]: the first time, the status line says so
    /// (doc/0038).
    pub fn note_theme_fallback(&mut self) {
        if self.theme_fallback_noted {
            return;
        }
        self.theme_fallback_noted = true;
        let why = match self.color_depth {
            ColorDepth::Auto => "COLORTERM and TERM announce 16 colours",
            _ => "[ui] color_depth is \"16\"",
        };
        self.set_message(
            format!(
                "theme {} needs more colours; {why}, so the dashboard uses ansi16 \
                 (see [ui] color_depth)",
                self.theme.as_str()
            ),
            Severity::Info,
        );
    }

    /// Called by the renderer when the dashboard falls back to the minimal
    /// layout because the terminal is smaller than `min` (columns, rows):
    /// the first time, the status line says so (doc/0020).
    pub fn note_style_fallback(&mut self, min: (u16, u16)) {
        if self.style_fallback_noted {
            return;
        }
        self.style_fallback_noted = true;
        self.set_message(
            format!(
                "the dashboard needs {}x{}; minimal layout until the terminal is larger",
                min.0, min.1
            ),
            Severity::Info,
        );
    }

    /// Shows a transient status message.
    pub fn set_message(&mut self, text: impl Into<String>, severity: Severity) {
        self.message = Some(Message {
            text: text.into(),
            severity,
            at: Instant::now(),
        });
    }

    /// The status line at time `now`: a running hand-off's progress, the
    /// transient message (if fresh), then the refresh time, per-account
    /// errors and warnings.
    pub fn status_segments(&self, now: Instant) -> Vec<StatusSegment> {
        let mut out = Vec::new();
        // The view's own state: the filter with its match count, hidden
        // interactive rows (doc/0006).
        if self.filter_active() {
            out.push(StatusSegment {
                text: format!(
                    "filter \"{}\": {}",
                    self.filter.text.trim(),
                    match self.filter_match_count() {
                        0 => "no matches".to_owned(),
                        1 => "1 match".to_owned(),
                        n => format!("{n} matches"),
                    }
                ),
                severity: Severity::Info,
                refresh: false,
            });
        }
        let hidden = if self.show_interactive {
            0
        } else {
            self.sessions
                .iter()
                .filter(|m| m.session.is_interactive())
                .count()
        };
        if hidden > 0 {
            out.push(StatusSegment {
                text: format!("{hidden} interactive hidden (i shows)"),
                severity: Severity::Info,
                refresh: false,
            });
        }
        // A running hand-off stays visible until it reports back.
        if let Some(h) = &self.handoff {
            out.push(StatusSegment {
                text: h.text.clone(),
                severity: Severity::Info,
                refresh: false,
            });
        }
        // And a rename of a stopped session (doc/0027).
        if let Some(r) = &self.renaming {
            out.push(StatusSegment {
                text: r.text.clone(),
                severity: Severity::Info,
                refresh: false,
            });
        }
        // And every quick reply on its way (doc/0040).
        for r in &self.replying {
            out.push(StatusSegment {
                text: r.text.clone(),
                severity: Severity::Info,
                refresh: false,
            });
        }
        // And every restart on its way (doc/0047).
        for r in &self.restarting {
            out.push(StatusSegment {
                text: r.text.clone(),
                severity: Severity::Info,
                refresh: false,
            });
        }
        // So is an attach waiting for its refresh (doc/0005).
        if let Some(p) = &self.pending_attach {
            out.push(StatusSegment {
                text: format!("checking {}… (Esc cancels)", p.request.name),
                severity: Severity::Info,
                refresh: false,
            });
        }
        // And windows waiting for the open one to close (doc/0011).
        if !self.waiting.is_empty() {
            let n = self.waiting.len();
            let what = if n == 1 {
                "1 window is waiting".to_owned()
            } else {
                format!("{n} windows are waiting")
            };
            out.push(StatusSegment {
                text: format!("{what}; it opens when this one closes"),
                severity: Severity::Warning,
                refresh: false,
            });
        }
        if let Some(m) = &self.message
            && now.saturating_duration_since(m.at) < MESSAGE_TTL
        {
            out.push(StatusSegment {
                text: m.text.clone(),
                severity: m.severity,
                refresh: false,
            });
        }
        let refreshed = match self.last_refresh {
            Some(at) => format!(
                "refreshed {} ago",
                short_duration(now.saturating_duration_since(at))
            ),
            None if self.has_polled() => "no successful refresh yet".to_owned(),
            None => "loading…".to_owned(),
        };
        out.push(StatusSegment {
            text: refreshed,
            severity: Severity::Info,
            refresh: true,
        });
        for p in &self.polls {
            if let Some(err) = &p.error {
                let kept = if p.rows.is_some() {
                    " (showing last good list)"
                } else {
                    ""
                };
                out.push(StatusSegment {
                    text: format!("{}: {}{kept}", p.name, one_line(err)),
                    severity: Severity::Error,
                    refresh: false,
                });
            }
            for w in &p.warnings {
                out.push(StatusSegment {
                    text: format!("{}: {}", p.name, one_line(w)),
                    severity: Severity::Warning,
                    refresh: false,
                });
            }
        }
        if let Some(err) = &self.check_error {
            out.push(StatusSegment {
                text: err.clone(),
                severity: Severity::Warning,
                refresh: false,
            });
        }
        if let Some(err) = &self.config_io.error {
            out.push(StatusSegment {
                text: err.clone(),
                severity: Severity::Error,
                refresh: false,
            });
        }
        if let Some(note) = self.config_io.restart_note {
            out.push(StatusSegment {
                text: note.to_owned(),
                severity: Severity::Warning,
                refresh: false,
            });
        }
        for w in &self.warnings {
            out.push(StatusSegment {
                text: one_line(w),
                severity: Severity::Warning,
                refresh: false,
            });
        }
        out
    }

    /// Applies one finished poll: moves `started` records keyed by a short
    /// id to their `sessionId`, merges all accounts (each with the cycle and
    /// arrival order of its last good rows, doc/0017; the processes rule 1
    /// accepted carry over between polls), records detections and the
    /// listed rows' state tuples (doc/0006) in the sidecar and rebuilds the
    /// list. Returns [`Effect::SaveSidecar`] when the sidecar changed (for
    /// activity times alone, at most once per poll cycle), and a logs fetch
    /// when the panel is open and
    /// this was the poll of the shown session's account (one refresh per
    /// poll, doc/0009).
    pub fn apply_poll(&mut self, mut update: PollUpdate) -> Vec<Effect> {
        // The usage probe's own transient row is no session (doc/0043).
        if let Ok(listing) = update.result.as_mut() {
            self.usage_folder.hide(listing);
        }
        let Some(poll) = self.polls.iter_mut().find(|p| p.name == update.account) else {
            return Vec::new();
        };
        // The fresh listings an attach waits for (doc/0005): polls that
        // started after `Enter`.
        if let Some(p) = self.pending_attach.as_mut()
            && p.listed_by(&update.account).is_none()
            && p.cycle.is_some_and(|c| update.cycle >= c)
        {
            let listed = match &update.result {
                Ok(listing) => Ok(listing
                    .sessions
                    .iter()
                    .any(|s| s.id.as_deref() == Some(p.request.id.as_str()))),
                Err(err) => Err(err.clone()),
            };
            p.listed.push((update.account.clone(), listed));
        }
        // The listing a rename through an attach waits for (doc/0027): the
        // attaching account's, from a poll started after the attach.
        let rename_check = match &self.rename_attach {
            Some(i)
                if i.account.as_deref() == Some(update.account.as_str())
                    && i.cycle.is_some_and(|c| update.cycle >= c) =>
            {
                Some(match &update.result {
                    Ok(listing) => Ok(listing
                        .sessions
                        .iter()
                        .find(|s| {
                            s.key() == Some(i.key.as_str())
                                || s.id.as_deref() == Some(i.id.as_str())
                        })
                        .map(Session::display_name)),
                    Err(err) => Err(err.clone()),
                })
            }
            _ => None,
        };
        let mut changed = false;
        let listed_ok = update.result.is_ok();
        let fresh = listed_ok.then(|| update.account.clone());
        match update.result {
            Ok(listing) => {
                // Before the merge, so rule 3 finds the record (doc/0008).
                changed |= self.sidecar.adopt_short_id_records(&listing.sessions);
                poll.rows = Some(listing.sessions);
                poll.warnings = listing.warnings;
                poll.error = None;
                poll.cycle = update.cycle;
                self.received += 1;
                poll.received = self.received;
                self.last_refresh = Some(Instant::now());
            }
            Err(err) => poll.error = Some(err),
        }
        let (owners, activity) = self.rebuild(fresh.as_deref());
        changed |= owners;
        self.track_started_orchestrator(&update.account, listed_ok);
        let mut effects = Vec::new();
        // A save that failed (e.g. the lock was busy) is retried. Changed
        // activity times alone are saved at most once per poll cycle; the
        // rest wait for the next cycle (doc/0006).
        let activity = activity || self.activity_pending;
        if changed
            || self.sidecar.retry_due()
            || (activity && self.save_cycle != Some(update.cycle))
        {
            effects.push(Effect::SaveSidecar);
            self.save_cycle = Some(update.cycle);
            self.activity_pending = false;
        } else if activity {
            self.activity_pending = true;
        }
        let refresh = self
            .logs
            .as_ref()
            .and_then(|l| l.target.as_ref())
            .is_some_and(|t| t.account.name == update.account);
        effects.extend(self.logs_follow(refresh));
        effects.extend(self.attach_progress(Instant::now()));
        if let Some(check) = rename_check
            && let Some(intent) = self.rename_attach.take()
        {
            self.report_rename_attach(&intent, check);
        }
        effects
    }

    /// After an attach to rename a running session (doc/0027): says
    /// whether the listing shows the requested name.
    fn report_rename_attach(
        &mut self,
        intent: &RenameIntent,
        listed: Result<Option<String>, String>,
    ) {
        let (old, new) = (&intent.old, &intent.new);
        let account = intent.account.as_deref().unwrap_or("?");
        match listed {
            Ok(Some(name)) if name == *new => {
                self.set_message(format!("renamed {old} → {new}"), Severity::Info);
            }
            Ok(Some(name)) => self.set_message(
                format!(
                    "name unchanged: {name} (to rename it, type {} inside the session)",
                    rename::rename_prompt(new)
                ),
                Severity::Info,
            ),
            Ok(None) => self.set_message(
                format!("cannot check the new name: {account} no longer lists {old}"),
                Severity::Info,
            ),
            Err(err) => self.set_message(
                format!(
                    "cannot check the new name of {old}: {account} could not be listed ({})",
                    one_line(&err)
                ),
                Severity::Warning,
            ),
        }
    }

    /// The runtime started the poll of [`Effect::PollForRename`]: its
    /// listings show whether a rename through an attach worked (doc/0027).
    pub fn rename_poll_started(&mut self, cycle: u64) {
        if let Some(i) = self.rename_attach.as_mut()
            && i.cycle.is_none()
        {
            i.cycle = Some(cycle);
        }
    }

    /// Merges the accounts' last listings with the sidecar and rebuilds the
    /// list (see [`App::apply_poll`]). `fresh` names the account whose
    /// listing just arrived: the tuples of its rows are recorded as activity
    /// (doc/0006). Rows of older listings are not, so a reload never records
    /// a stale tuple over another tower's newer one. Returns whether the
    /// sidecar's owners, seen times or records changed, and whether its
    /// activity times did.
    fn rebuild(&mut self, fresh: Option<&str>) -> (bool, bool) {
        let mut changed = false;
        let listings: Vec<AccountListing> = self
            .polls
            .iter()
            .map(|p| {
                let listing = match (&p.rows, &p.error) {
                    (Some(rows), None) => AccountListing::fresh(&p.name, rows.clone()),
                    (Some(rows), Some(_)) => AccountListing::stale(&p.name, rows.clone()),
                    (None, _) => AccountListing::missing(&p.name),
                };
                listing
                    .with_cycle(p.cycle)
                    .with_received(p.received)
                    .with_partial(!p.warnings.is_empty())
            })
            .collect();
        let mut resolver = Resolver::new(&self.config.accounts, &self.home, self.environ.as_ref())
            .with_known(std::mem::take(&mut self.known))
            .with_canon(std::mem::take(&mut self.canon));
        let merged = resolver.merge(&listings, &self.sidecar);
        (self.known, self.canon) = resolver.into_parts();
        changed |= self.sidecar.record_detections(&merged);
        let now_ms = sidecar::now_ms();
        let mut activity = false;
        if let Some(account) = fresh {
            for m in merged
                .iter()
                .filter(|m| m.seen_in.iter().any(|a| a == account))
            {
                let Some(key) = m.session.key() else {
                    continue;
                };
                let tuple = StateTuple::of(&m.session);
                match self.quiet.get(key) {
                    // A rename's wake is not activity (doc/0027): nothing
                    // is recorded while it runs, and the tuple of the
                    // stopped row after it is taken without a change time.
                    Some(Quiet {
                        done: Some(_),
                        restart: false,
                    }) if !m.session.has_live_process() => {
                        activity |= self.sidecar.rebase_state(key, &tuple);
                        self.quiet.remove(key);
                    }
                    Some(Quiet {
                        done: Some(_),
                        restart: true,
                    }) if m.session.has_live_process() => {
                        self.quiet.remove(key);
                        activity |= self.sidecar.observe_state_at(
                            key,
                            &tuple,
                            m.session.started_at,
                            now_ms,
                        );
                    }
                    Some(_) => {}
                    None => {
                        activity |= self.sidecar.observe_state_at(
                            key,
                            &tuple,
                            m.session.started_at,
                            now_ms,
                        );
                    }
                }
            }
        }
        let now = Instant::now();
        self.quiet.retain(|_, q| {
            q.done
                .is_none_or(|at| now.saturating_duration_since(at) < QUIET_LINGER)
        });
        // Last-seen times and pruning (doc/0017 section 9): rows of every
        // good listing count as seen; pruning only while every account's
        // latest poll succeeded with a full listing.
        let complete = self
            .polls
            .iter()
            .all(|p| p.rows.is_some() && p.error.is_none() && p.warnings.is_empty());
        let seen = self
            .polls
            .iter()
            .filter(|p| p.error.is_none())
            .flat_map(|p| p.rows.iter().flatten())
            .filter_map(Session::key);
        changed |= self.sidecar.observe_listing(seen, complete, now_ms);
        // The pins go by the short id, under the same rules (doc/0047).
        let seen_ids = self
            .polls
            .iter()
            .filter(|p| p.error.is_none())
            .flat_map(|p| p.rows.iter().flatten())
            .filter_map(|s| s.id.as_deref());
        changed |= self.sidecar.observe_pins(seen_ids, complete, now_ms);
        self.set_sessions(merged);
        (changed, activity)
    }

    /// [`Effect::Attach`] for `request`, remembering its session so a
    /// successful attach acknowledges the highlight (doc/0007).
    fn attach_effect(&mut self, request: AttachRequest) -> Vec<Effect> {
        // The workspace opens it in the pane, with the keys (doc/0045).
        if let Some(effects) = self.pane_take_attach(&request) {
            return effects;
        }
        self.attached_id = Some(request.id.clone());
        vec![Effect::Attach(request)]
    }

    /// Reports how an attach ended and asks for an immediate poll. A
    /// successful attach (exit code 0) acknowledges the session's highlight
    /// with the tuple it had (doc/0007). An open logs panel follows the
    /// output again, so the poll refreshes it (doc/0028). The session's
    /// logs are fetched into its followed stream at once (doc/0030).
    pub fn attach_finished(&mut self, outcome: AttachOutcome) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Some(id) = self.attached_id.clone()
            && let Some(account) = self.config.account(&outcome.account)
        {
            effects.push(Effect::FollowLogs(LogsTarget {
                account: account.clone(),
                id,
            }));
        }
        // A rename through this attach (doc/0027): after a clean return the
        // name is compared once a poll started now has listed it.
        let intent = self.rename_attach.take().filter(|i| {
            self.attached_id.as_deref() == Some(i.id.as_str())
                && matches!(outcome.result, Ok(Some(0)))
        });
        if let Some(panel) = self.logs.as_mut() {
            panel.scroll = None;
        }
        if let Some(id) = self.attached_id.take()
            && matches!(outcome.result, Ok(Some(0)))
            && let Some(key) = self
                .sessions
                .iter()
                .find(|m| m.session.id.as_deref() == Some(id.as_str()))
                .and_then(|m| m.session.key())
                .map(str::to_owned)
            && self.acknowledge(&key)
        {
            effects.push(Effect::SaveSidecar);
        }
        let account = outcome.account.clone();
        let report = self.attach_report(outcome);
        match intent {
            Some(intent) => {
                self.rename_attach = Some(RenameIntent {
                    account: Some(account),
                    cycle: None,
                    ..intent
                });
                effects.extend(report.into_iter().map(|e| match e {
                    Effect::PollNow => Effect::PollForRename,
                    other => other,
                }));
            }
            None => effects.extend(report),
        }
        effects
    }

    fn attach_report(&mut self, outcome: AttachOutcome) -> Vec<Effect> {
        let who = format!("{} ({})", outcome.name, outcome.account);
        if let Some(note) = self.attach_note.take() {
            let severity = match outcome.result {
                Ok(Some(0)) => Severity::Warning,
                _ => Severity::Error,
            };
            let how = match &outcome.result {
                Ok(Some(0)) => format!("back from {who}"),
                Ok(Some(code)) => format!("attach to {who} exited with code {code}"),
                Ok(None) => format!("attach to {who} was ended by a signal"),
                Err(err) => format!("cannot attach to {who}: {}", one_line(err)),
            };
            self.set_message(format!("{how} ({note})"), severity);
            return vec![Effect::PollNow];
        }
        match outcome.result {
            Ok(Some(0)) => self.set_message(format!("back from {who}"), Severity::Info),
            Ok(Some(code)) => self.set_message(
                format!("attach to {who} exited with code {code}"),
                Severity::Error,
            ),
            Ok(None) => self.set_message(
                format!("attach to {who} was ended by a signal"),
                Severity::Error,
            ),
            Err(err) => self.set_message(
                format!("cannot attach to {who}: {}", one_line(&err)),
                Severity::Error,
            ),
        }
        vec![Effect::PollNow]
    }

    /// Opens the new-session dialog with the scanned projects (doc/0008).
    pub fn open_dialog(&mut self, projects: ProjectList) {
        self.overlay = Overlay::None;
        self.dialog = Some(Dialog::new(&self.config, projects, self.root));
    }

    /// Reports a finished dispatch (doc/0008). On success: record the
    /// `started` owner and the recent project, close the dialog, report,
    /// poll, and attach for dispatch-and-attach. On failure the dialog keeps
    /// its contents and shows the error; `Workspace not trusted` offers
    /// `Ctrl+T`.
    pub fn dispatch_finished(
        &mut self,
        job: DispatchJob,
        result: Result<Dispatched, DispatchError>,
    ) -> Vec<Effect> {
        match result {
            Ok(started) => {
                let mut effects = Vec::new();
                if dispatch::record_dispatch(
                    &mut self.sidecar,
                    &job.request,
                    &started,
                    &self.home,
                    sidecar::now_ms(),
                ) {
                    effects.push(Effect::SaveSidecar);
                }
                self.dialog = None;
                let name = started
                    .name
                    .clone()
                    .or_else(|| job.request.name_arg().map(str::to_owned))
                    .unwrap_or_else(|| started.id.clone());
                let account = job.request.account.clone();
                self.set_message(
                    format!("started {name} ({}) under {}", started.id, account.name),
                    Severity::Info,
                );
                effects.push(Effect::FollowLogs(LogsTarget {
                    account: account.clone(),
                    id: started.id.clone(),
                }));
                if job.attach {
                    // attach_finished polls once tower is back.
                    effects.extend(self.attach_effect(AttachRequest {
                        account,
                        id: started.id,
                        name,
                    }));
                } else {
                    effects.push(Effect::PollNow);
                }
                effects
            }
            Err(err) => {
                let Some(dialog) = self.dialog.as_mut() else {
                    self.set_message(
                        format!("new session failed: {}", one_line(&err.to_string())),
                        Severity::Error,
                    );
                    return Vec::new();
                };
                match err {
                    DispatchError::Untrusted { dir, message } => {
                        let mut text = message;
                        if job.after_trust {
                            text.push_str("\n(still not trusted after running claude there)");
                        }
                        dialog.error = Some(text);
                        dialog.status = DialogStatus::Untrusted {
                            dir,
                            attach: job.attach,
                        };
                    }
                    DispatchError::Invalid(v) => {
                        dialog.field = Field::of_error(&v);
                        dialog.error = Some(v.to_string());
                        dialog.status = DialogStatus::Editing;
                    }
                    other => {
                        dialog.error = Some(other.to_string());
                        dialog.status = DialogStatus::Editing;
                    }
                }
                Vec::new()
            }
        }
    }

    /// Reports the end of the trust flow (doc/0008): the interactive account
    /// command exited, so the same dispatch is retried once. When it could
    /// not run at all the dialog shows why and nothing is retried.
    pub fn trust_finished(
        &mut self,
        job: DispatchJob,
        result: Result<Option<i32>, String>,
    ) -> Vec<Effect> {
        match result {
            Ok(_) => {
                if let Some(dialog) = self.dialog.as_mut() {
                    dialog.status = DialogStatus::Starting { attach: job.attach };
                    dialog.error = None;
                }
                vec![Effect::Dispatch(DispatchJob {
                    after_trust: true,
                    ..job
                })]
            }
            Err(err) => {
                if let Some(dialog) = self.dialog.as_mut() {
                    dialog.error = Some(err);
                    dialog.status = DialogStatus::Untrusted {
                        dir: job.request.project.clone(),
                        attach: job.attach,
                    };
                } else {
                    self.set_message(one_line(&err), Severity::Error);
                }
                Vec::new()
            }
        }
    }

    /// Takes the task text back from the editor (doc/0008); an error leaves
    /// the task unchanged and is shown in the dialog.
    pub fn editor_finished(&mut self, result: Result<String, String>) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        match result {
            Ok(text) => {
                dialog.set_task(&text);
                dialog.error = None;
            }
            Err(err) => dialog.error = Some(err),
        }
    }

    /// `done` sessions of restart `run` are through (doc/0047).
    pub fn restart_step(&mut self, run: u64, done: usize) {
        if let Some(r) = self.restarting.iter_mut().find(|r| r.run == run)
            && r.ids.len() > 1
        {
            r.text = restart_progress(r.ids.len(), done);
        }
    }

    /// Reports a finished restart and polls (doc/0047). One failure says why
    /// on the status line; several sessions' failures open a window with each
    /// account's answer. The pane's client comes back for what restarted.
    pub fn restart_finished(
        &mut self,
        job: RestartJob,
        results: Vec<Result<(), RespawnError>>,
    ) -> Vec<Effect> {
        self.restarting.retain(|r| r.run != job.run);
        let now = Instant::now();
        for (action, result) in job.items.iter().zip(&results) {
            let key = self
                .sessions
                .iter()
                .find(|m| m.session.id.as_deref() == Some(action.id.as_str()))
                .and_then(|m| m.session.key())
                .map(str::to_owned);
            let Some(key) = key else {
                continue;
            };
            if result.is_ok() {
                if let Some(q) = self.quiet.get_mut(&key) {
                    q.done = Some(now);
                }
            } else {
                self.quiet.remove(&key);
            }
        }
        let total = job.items.len();
        let mut restarted: Vec<&SessionAction> = Vec::new();
        let mut failed: Vec<(&SessionAction, String)> = Vec::new();
        for (action, result) in job.items.iter().zip(&results) {
            match result {
                Ok(()) => restarted.push(action),
                Err(err) => failed.push((action, one_line(&err.to_string()))),
            }
        }
        let ids: Vec<&str> = restarted.iter().map(|a| a.id.as_str()).collect();
        self.pane_restarted(&ids);
        if let ([action], [(_, why)]) = (job.items.as_slice(), failed.as_slice()) {
            self.set_message(
                format!("cannot restart {}: {why}", action.name),
                Severity::Error,
            );
        } else if let ([action], []) = (job.items.as_slice(), failed.as_slice()) {
            self.set_message(
                format!("restarted {} ({})", action.name, action.id),
                Severity::Info,
            );
        } else if failed.is_empty() {
            let mut accounts: Vec<(&str, usize)> = Vec::new();
            for action in &restarted {
                match accounts.iter_mut().find(|(a, _)| *a == action.account.name) {
                    Some((_, n)) => *n += 1,
                    None => accounts.push((&action.account.name, 1)),
                }
            }
            let accounts: Vec<String> = accounts.iter().map(|(a, n)| format!("{a} {n}")).collect();
            self.set_message(
                format!("restarted {total} sessions ({})", accounts.join(", ")),
                Severity::Info,
            );
        } else {
            let text = format!(
                "restarted {} of {total} sessions; {} failed",
                restarted.len(),
                failed.len()
            );
            let mut lines = vec![text.clone(), String::new()];
            lines.extend(failed.iter().map(|(action, why)| {
                format!(
                    "{} ({}, account {}): {why}",
                    action.name, action.id, action.account.name
                )
            }));
            self.open_late(Waiting::Popup(Popup {
                title: "Some sessions were not restarted".to_owned(),
                lines,
                scroll: 0,
            }));
            self.set_message(text, Severity::Warning);
        }
        vec![Effect::PollNow]
    }

    /// Reports a finished stop and polls (doc/0009).
    pub fn stop_finished(
        &mut self,
        action: SessionAction,
        result: Result<(), StopError>,
    ) -> Vec<Effect> {
        match result {
            Ok(()) => self.set_message(
                format!("stopped {} ({})", action.name, action.id),
                Severity::Info,
            ),
            Err(err) => self.set_message(
                format!(
                    "cannot stop {}: {}",
                    action.name,
                    one_line(&err.to_string())
                ),
                Severity::Error,
            ),
        }
        vec![Effect::PollNow]
    }

    /// Reports a finished remove and polls (doc/0009). A refusal opens a
    /// scrollable window with the CLI's full text; tower never passes the
    /// flags it suggests. A remove done with another account's command after
    /// the owner's service refusal is reported as such; when every command
    /// failed, the window names the accounts also tried (doc/0034).
    pub fn remove_finished(&mut self, job: RemoveJob, removal: Removal) -> Vec<Effect> {
        let RemoveJob { action, fallback } = job;
        let service = removal
            .result
            .as_ref()
            .is_err_and(RemoveError::service_not_answering);
        match removal.result {
            Ok(None) => self.set_message(
                format!("removed {} ({})", action.name, action.id),
                Severity::Info,
            ),
            Ok(Some(by)) => self.set_message(
                format!(
                    "removed {} (with {by}'s command; {}'s background service was not answering)",
                    action.name, action.account.name
                ),
                Severity::Info,
            ),
            Err(RemoveError::Refused { code, message }) => {
                let fallback_note = service
                    .then(|| remove_fallback_note(&action, &fallback, &removal.tried))
                    .flatten();
                let code = code.map_or("a signal".to_owned(), |c| format!("code {c}"));
                let mut lines = vec![
                    format!(
                        "`rm {}` did not remove {} (exit {code}). Claude Code says:",
                        action.id, action.name
                    ),
                    String::new(),
                ];
                lines.extend(message.lines().map(str::to_owned));
                if let Some(note) = fallback_note {
                    lines.extend([String::new(), note]);
                }
                lines.extend([
                    String::new(),
                    "Tower never passes --discard-unpushed or --force-remove-worktree: they \
                     destroy work. Attach and commit or push, or run the suggested command \
                     yourself."
                        .to_owned(),
                ]);
                self.open_late(Waiting::Popup(Popup {
                    title: format!("{} was not removed", action.name),
                    lines,
                    scroll: 0,
                }));
                self.set_message(
                    format!("{} was not removed", action.name),
                    Severity::Warning,
                );
            }
            Err(err) => self.set_message(
                format!(
                    "cannot remove {}: {}",
                    action.name,
                    one_line(&err.to_string())
                ),
                Severity::Error,
            ),
        }
        vec![Effect::PollNow]
    }

    /// Takes a finished logs fetch (doc/0009). A result for a row the panel
    /// no longer shows is dropped, and the current row is fetched instead.
    /// While the panel is paused (scrolled up) it keeps its snapshot and the
    /// result is dropped too (doc/0028); the session's stream took the
    /// fetch in all the same (doc/0030).
    pub fn logs_fetched(
        &mut self,
        target: LogsTarget,
        result: Result<LogScreen, LogsError>,
    ) -> Vec<Effect> {
        let Some(panel) = self.logs.as_mut() else {
            return Vec::new();
        };
        if panel.in_flight.as_ref() == Some(&target) {
            panel.in_flight = None;
        }
        let current = panel.target.as_ref() == Some(&target);
        if current && panel.scroll.is_some() {
            panel.pending = false;
            return Vec::new();
        }
        if current {
            panel.view = match result {
                Ok(screen) => LogsView::Screen(Arc::new(screen)),
                Err(LogsError::NotRunning) => LogsView::Note(NOTE_STOPPED.to_owned()),
                Err(LogsError::UnknownSession) => LogsView::Note(format!(
                    "account {} does not host this session (it may run under another \
                     account, or was removed)",
                    target.account.name
                )),
                Err(err) => LogsView::Error(one_line(&err.to_string())),
            };
        }
        if panel.in_flight.is_none() && (panel.pending || !current) {
            panel.pending = false;
            if let Some(next) = panel.target.clone() {
                panel.in_flight = Some(next.clone());
                return vec![Effect::FetchLogs(next)];
            }
        }
        Vec::new()
    }

    /// Handles one key press. Any way of quitting (`q`, `Ctrl+C`, the
    /// dialog's own quit) asks first while a hand-off runs (doc/0004).
    ///
    /// Keys typed under a Cyrillic layout are normalised here (doc/0011):
    /// `Ctrl`/`Alt` combinations everywhere, plain keys only in command
    /// contexts (see [`App::route_key`]), never in text input.
    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        let key = layout::shortcut_key(key);
        if let Some(prompt) = self.quit_prompt.clone() {
            return self.quit_prompt_key(layout::command_key(key), prompt);
        }
        // In the terminal every key is Claude's, `Ctrl+C` too (doc/0045).
        if self.pane_has_keys() {
            return self.pane_key(key);
        }
        let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C'));
        if ctrl_c && self.handoff.is_some() {
            // Straight to the question, also from the new-session dialog,
            // which would otherwise ask its own first.
            return self.guard_quit(vec![Effect::Quit]);
        }
        let effects = self.route_key(key);
        let effects = self.guard_quit(effects);
        self.show_waiting();
        effects
    }

    /// While a hand-off runs, turns [`Effect::Quit`] into the quit
    /// question; other effects pass through.
    fn guard_quit(&mut self, effects: Vec<Effect>) -> Vec<Effect> {
        if !effects.contains(&Effect::Quit) {
            return effects;
        }
        let Some(running) = &self.handoff else {
            return effects;
        };
        self.quit_prompt = Some(QuitPrompt {
            name: running.name.clone(),
        });
        effects.into_iter().filter(|e| *e != Effect::Quit).collect()
    }

    /// `y` quits; anything that cancels (`n`, `Esc`, `Enter`: the default
    /// is no, doc/0011) closes the question; other keys are ignored.
    fn quit_prompt_key(&mut self, key: KeyEvent, prompt: QuitPrompt) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            _ if ctrl || alt => Vec::new(),
            KeyCode::Char('y' | 'Y') => {
                self.quit_prompt = None;
                vec![Effect::Quit]
            }
            KeyCode::Char('n' | 'N') | KeyCode::Esc | KeyCode::Enter => {
                self.quit_prompt = None;
                self.set_message(
                    format!("not quitting; the hand-off of {} continues", prompt.name),
                    Severity::Info,
                );
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Sends a key to the context that owns the keys. The new-session
    /// dialog, the resume window and the filter input take text, so they get
    /// the key as typed; every other context is a command context and gets
    /// Cyrillic letters as their Latin keys (doc/0011).
    fn route_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let text_input = self.popup.is_none()
            && (self.dialog.is_some()
                || self.resume.is_some()
                || self.rename.is_some()
                || self.reply.is_some()
                || self
                    .settings
                    .as_ref()
                    .is_some_and(SettingsWindow::takes_text)
                || (self.overlay == Overlay::None && self.filter.editing));
        let key = if text_input {
            key
        } else {
            layout::command_key(key)
        };
        if self.popup.is_some() {
            return self.popup_key(key);
        }
        if self.dialog.is_some() {
            return self.dialog_key(key);
        }
        if self.resume.is_some() {
            return self.resume_key(key);
        }
        if self.rename.is_some() {
            return self.rename_key(key);
        }
        if self.reply.is_some() {
            return self.reply_key(key);
        }
        if self.settings.is_some() {
            return self.settings_key(key);
        }
        match self.overlay.clone() {
            Overlay::Help => self.help_key(key),
            Overlay::Picker(picker) => self.picker_key(key, picker),
            Overlay::Confirm(confirm) => self.confirm_key(key, confirm),
            Overlay::Target(picker) => self.target_key(key, picker),
            Overlay::Untrusted(untrusted) => self.untrusted_key(key, *untrusted),
            Overlay::OrchestratorUntrusted(u) => self.orchestrator_untrusted_key(key, *u),
            Overlay::RenameUntrusted(u) => self.rename_untrusted_key(key, *u),
            Overlay::ReplyUntrusted(u) => self.reply_untrusted_key(key, *u),
            Overlay::None if self.filter.editing => self.filter_key(key),
            Overlay::None if self.logs_focused() => self.logs_key(key),
            Overlay::None => self.list_key(key),
        }
    }

    /// Keys of the filter's input line (doc/0006, doc/0011): typing filters
    /// live and the selection follows the first match; `Enter` keeps the
    /// filter and gives the keys back to the list; `Esc` clears it.
    /// `↑` / `↓` move the selection meanwhile; `Ctrl+C` quits.
    fn filter_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c' | 'C') if ctrl => return vec![Effect::Quit],
            KeyCode::Char('z' | 'Z') if ctrl => {
                self.set_message(
                    "Ctrl+Z does nothing here; inside a session it returns to tower",
                    Severity::Info,
                );
                return Vec::new();
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                self.filter.text.clear();
                self.rebuild_view(Keep::Same);
            }
            _ if ctrl || alt => return Vec::new(),
            KeyCode::Enter => {
                self.filter.editing = false;
                if !self.filter_active() {
                    self.filter.text.clear();
                }
            }
            KeyCode::Esc => {
                self.filter = Filter::default();
                self.rebuild_view(Keep::Same);
                self.set_message("filter cleared", Severity::Info);
            }
            KeyCode::Backspace => {
                self.filter.text.pop();
                let keep = if self.filter_active() {
                    Keep::FirstRow
                } else {
                    Keep::Same
                };
                self.rebuild_view(keep);
            }
            KeyCode::Up => self.move_by(-1),
            KeyCode::Down => self.move_by(1),
            KeyCode::Char(c) if !c.is_control() => {
                self.filter.text.push(c);
                let keep = if self.filter_active() {
                    Keep::FirstRow
                } else {
                    Keep::Same
                };
                self.rebuild_view(keep);
            }
            _ => return Vec::new(),
        }
        self.logs_follow(false)
    }

    fn popup_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.page_size.max(1);
        let Some(popup) = self.popup.as_mut() else {
            return Vec::new();
        };
        match key.code {
            // Ctrl+C follows the rules of the window beneath (doc/0011):
            // the dialog asks its own question, so the popup steps back
            // until the dialog is answered; over the list it quits (with
            // the hand-off question while one runs, see `handle_key`).
            KeyCode::Char('c' | 'C') if ctrl => {
                if self.dialog.is_some() {
                    if let Some(popup) = self.popup.take() {
                        self.waiting.push_front(Waiting::Popup(popup));
                    }
                    return self.dialog_key(key);
                }
                return vec![Effect::Quit];
            }
            _ if ctrl => {}
            KeyCode::Up | KeyCode::Char('k') => popup.scroll = popup.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => popup.scroll += 1,
            KeyCode::PageUp => popup.scroll = popup.scroll.saturating_sub(page),
            KeyCode::PageDown => popup.scroll += page,
            KeyCode::Home | KeyCode::Char('g') => popup.scroll = 0,
            KeyCode::End | KeyCode::Char('G') => popup.scroll = usize::MAX / 2,
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => self.popup = None,
            _ => {}
        }
        Vec::new()
    }

    fn dialog_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(dialog) = self.dialog.as_mut() else {
            return Vec::new();
        };
        match dialog.handle_key(key) {
            DialogAction::None => Vec::new(),
            DialogAction::OpenTemplates => {
                let (picker, effect) = self.new_template_picker();
                if let Some(dialog) = self.dialog.as_mut() {
                    dialog.templates = Some(picker);
                }
                vec![effect]
            }
            DialogAction::Cancel => {
                self.dialog = None;
                self.set_message("new session cancelled", Severity::Info);
                Vec::new()
            }
            DialogAction::Quit => vec![Effect::Quit],
            DialogAction::EditTask => vec![Effect::EditTask(dialog.task.text())],
            DialogAction::Dispatch { attach } => self.start_dispatch(attach, false),
            DialogAction::Trust => {
                let attach = match dialog.status {
                    DialogStatus::Untrusted { attach, .. } => attach,
                    _ => false,
                };
                self.start_dispatch(attach, true)
            }
        }
    }

    /// Validates the dialog and starts a dispatch, or (`trust`) the trust
    /// flow that is followed by one. Validation errors stay in the dialog.
    fn start_dispatch(&mut self, attach: bool, trust: bool) -> Vec<Effect> {
        let root = self.root;
        let settings = self.claude_settings();
        let Some(dialog) = self.dialog.as_mut() else {
            return Vec::new();
        };
        let mut request = dialog.request(&self.config.accounts);
        request.settings = settings;
        if let Err(err) = request.validate_for(root) {
            dialog.field = Field::of_error(&err);
            dialog.error = Some(err.to_string());
            dialog.status = DialogStatus::Editing;
            return Vec::new();
        }
        dialog.error = None;
        dialog.status = DialogStatus::Starting { attach };
        let job = DispatchJob {
            request,
            attach,
            after_trust: false,
        };
        if trust {
            vec![Effect::Trust(job)]
        } else {
            vec![Effect::Dispatch(job)]
        }
    }

    fn help_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        match list_action(&key) {
            Some(Action::Quit) => vec![Effect::Quit],
            _ => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?')) {
                    self.overlay = Overlay::None;
                }
                Vec::new()
            }
        }
    }

    fn picker_key(&mut self, key: KeyEvent, mut picker: Picker) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let n = self.config.accounts.len();
        match key.code {
            KeyCode::Char('c') if ctrl => return vec![Effect::Quit],
            _ if ctrl => {}
            KeyCode::Esc | KeyCode::Char('q') => {
                self.overlay = Overlay::None;
                self.rename_attach = None;
                self.set_message(
                    format!("{} cancelled", picker.purpose.verb()),
                    Severity::Info,
                );
            }
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = picker.selected.saturating_sub(1);
                self.overlay = Overlay::Picker(picker);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(n.saturating_sub(1));
                self.overlay = Overlay::Picker(picker);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                picker.selected = 0;
                self.overlay = Overlay::Picker(picker);
            }
            KeyCode::End | KeyCode::Char('G') => {
                picker.selected = n.saturating_sub(1);
                self.overlay = Overlay::Picker(picker);
            }
            KeyCode::Enter => return self.pick_account(picker),
            _ => {}
        }
        Vec::new()
    }

    /// Records the picked account (`asked`, doc/0003) and carries on with
    /// the action the picker was opened for. When a poll made the owner
    /// known while the picker was open, the known owner is used instead and
    /// nothing is recorded: the answer was given without that evidence. An
    /// attach records the answer only after its refresh (doc/0005).
    fn pick_account(&mut self, picker: Picker) -> Vec<Effect> {
        self.overlay = Overlay::None;
        let Some(picked) = self.config.accounts.get(picker.selected).cloned() else {
            return Vec::new();
        };
        let learned = self
            .sessions
            .iter()
            .find(|m| m.session.key() == Some(picker.key.as_str()))
            .and_then(|m| m.owner.account())
            .and_then(|a| self.config.account(a))
            .cloned();
        let mut effects = Vec::new();
        if picker.purpose == Purpose::Attach {
            // The answer is recorded only once the refresh still shows no
            // owner (doc/0005): another tower may have recorded one.
            let (account, asked) = match learned {
                Some(known) => {
                    self.set_message(
                        learned_text(&picker.name, &known.name, &picked.name),
                        Severity::Info,
                    );
                    (known, false)
                }
                None => (picked, true),
            };
            let request = AttachRequest {
                account,
                id: picker.id,
                name: picker.name,
            };
            effects.extend(self.begin_attach(picker.key, request, asked));
            effects.extend(self.logs_follow(false));
            return effects;
        }
        let account = match learned {
            Some(known) => {
                self.set_message(
                    learned_text(&picker.name, &known.name, &picked.name),
                    Severity::Info,
                );
                known
            }
            None => {
                if self.sidecar.record_answer(&picker.key, &picked.name) {
                    effects.push(Effect::SaveSidecar);
                }
                for m in &mut self.sessions {
                    if m.session.key() == Some(picker.key.as_str()) {
                        m.owner = Ownership::Known {
                            account: picked.name.clone(),
                            source: AccountSource::Asked,
                        };
                    }
                }
                picked
            }
        };
        let confirm_stop = self
            .sessions
            .iter()
            .find(|m| m.session.key() == Some(picker.key.as_str()))
            .map(|m| stop_needs_confirmation(&m.session));
        let action = SessionAction {
            account,
            id: picker.id,
            name: picker.name,
        };
        match picker.purpose {
            // Handled above, through the refresh.
            Purpose::Attach => {}
            Purpose::Stop => effects.extend(self.stop_or_confirm(action, confirm_stop)),
            Purpose::Remove => self.confirm_remove(action),
            Purpose::Restart => self.confirm_restart(action),
            Purpose::Rename => {
                let new = picker.rename_to.clone().unwrap_or_default();
                effects.extend(self.start_rename(&picker.key, action.account, new));
            }
            Purpose::Reply => self.open_reply(&picker.key, action.account),
        }
        effects.extend(self.logs_follow(false));
        effects
    }

    fn confirm_key(&mut self, key: KeyEvent, confirm: Confirm) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c') if ctrl => vec![Effect::Quit],
            _ if ctrl || alt => Vec::new(),
            // Several sessions take a capital `Y` (doc/0047).
            KeyCode::Char('y') if matches!(confirm, Confirm::RestartMany(_)) => {
                self.set_message("press Y (with Shift) to restart them", Severity::Info);
                Vec::new()
            }
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                self.overlay = Overlay::None;
                match confirm {
                    Confirm::Stop { action, .. } => self.run_stop(action),
                    Confirm::Remove { action } => self.run_remove(action),
                    Confirm::Handoff { job, .. } => self.start_handoff(*job),
                    Confirm::Restart { action, .. } => self.run_restart(vec![action]),
                    Confirm::RestartMany(plan) => self.run_restart(plan.items),
                }
            }
            // The default is cancel (doc/0011), so Enter cancels too.
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Enter => {
                self.overlay = Overlay::None;
                let verb = match confirm {
                    Confirm::Stop { .. } => "stop",
                    Confirm::Remove { .. } => "remove",
                    Confirm::Handoff { .. } => "hand-off",
                    Confirm::Restart { .. } | Confirm::RestartMany(_) => "restart",
                };
                self.set_message(format!("{verb} cancelled"), Severity::Info);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn list_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        // `--solo` has no list: only the row's own keys work (doc/0053).
        if let Some(effects) = self.solo_list_key(&key) {
            return effects;
        }
        let Some(action) = list_action(&key) else {
            return Vec::new();
        };
        let mut effects = Vec::new();
        match action {
            Action::Up => self.move_by(-1),
            Action::Down => self.move_by(1),
            Action::PageUp => self.move_by(-(self.page_size.max(1) as isize)),
            Action::PageDown => self.move_by(self.page_size.max(1) as isize),
            Action::First => {
                self.pane_leave_home();
                self.select(0);
            }
            Action::Last => {
                self.pane_leave_home();
                self.select(self.entries.len().saturating_sub(1));
            }
            Action::PaneHome => self.pane_go_home(),
            Action::PaneZoom => effects = self.pane_zoom_key(),
            Action::Attach if self.selected_header().is_some() => self.toggle_group(),
            Action::Attach if self.pane_active() => effects = self.pane_enter(),
            Action::Attach => effects = self.request_action(Purpose::Attach),
            Action::NewSession => return vec![Effect::OpenDialog],
            Action::Stop => effects = self.request_action(Purpose::Stop),
            Action::Remove => effects = self.request_action(Purpose::Remove),
            Action::Handoff => effects = self.request_handoff(),
            Action::Orchestrator => effects = self.request_orchestrator(),
            Action::ResumePast => return self.open_resume(),
            Action::Settings => return self.request_settings(),
            Action::Rename => effects = self.request_rename(),
            Action::Reply => effects = self.request_reply(),
            Action::Pin => effects = self.request_pin(),
            Action::Restart => effects = self.request_restart(),
            Action::RestartAll => effects = self.request_restart_all(),
            Action::Shell => return self.request_shell(),
            Action::MarkSeen => effects = self.mark_seen(),
            Action::ToggleLogs | Action::FocusLogs if self.pane_active() => {
                self.set_message(
                    "the terminal here takes the logs panel's place (Enter types in it)",
                    Severity::Info,
                );
                return Vec::new();
            }
            Action::ToggleLogs => {
                if self.logs.take().is_none() {
                    self.logs = Some(LogsPanel::new());
                    // Force the first fetch even if the target is unchanged.
                    return self.logs_follow(true);
                }
                return Vec::new();
            }
            Action::FocusLogs => {
                match self.logs.as_mut() {
                    Some(panel) => panel.focused = true,
                    None => {
                        self.set_message("→ scrolls the logs panel; Space opens it", Severity::Info)
                    }
                }
                return Vec::new();
            }
            Action::Close => {
                if let Some(p) = self.pending_attach.take() {
                    self.rename_attach = None;
                    self.set_message(
                        format!("attach to {} cancelled", p.request.name),
                        Severity::Info,
                    );
                    return Vec::new();
                }
                if self.logs.take().is_some() {
                    return Vec::new();
                }
                if self.filter_active() {
                    self.filter = Filter::default();
                    self.rebuild_view(Keep::Same);
                    self.set_message("filter cleared", Severity::Info);
                }
            }
            Action::Refresh => {
                // Usage older than a minute is asked again too (doc/0043).
                if self.config.usage_show {
                    let names: Vec<&str> = self
                        .config
                        .accounts
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect();
                    self.usage.refresh(&names, Instant::now());
                }
                self.set_message("refreshing…", Severity::Info);
                return vec![Effect::PollNow];
            }
            Action::Help => self.overlay = Overlay::Help,
            Action::Quit => return vec![Effect::Quit],
            Action::DetachKeyHint => self.set_message(
                "Ctrl+Z does nothing here; inside a session it returns to tower",
                Severity::Info,
            ),
            Action::Filter => self.filter.editing = true,
            Action::ToggleGrouping => {
                self.grouping = match self.grouping {
                    Grouping::State => Grouping::Project,
                    Grouping::Project => Grouping::State,
                };
                self.rebuild_view(Keep::Same);
                let how = match self.grouping {
                    Grouping::State => "grouped by state",
                    Grouping::Project => "grouped by project",
                };
                self.set_message(format!("{how} (p toggles)"), Severity::Info);
            }
            Action::ToggleInteractive => {
                self.show_interactive = !self.show_interactive;
                self.rebuild_view(Keep::Same);
                // While hidden, the status bar says so on its own.
                if self.show_interactive {
                    self.set_message("interactive sessions shown", Severity::Info);
                } else {
                    self.message = None;
                }
            }
            Action::ToggleGroup => self.toggle_group(),
        }
        effects.extend(self.logs_follow(false));
        effects
    }

    /// Keys while the logs panel has the focus (doc/0028): scrolling, full
    /// screen, back to the list, close; `q`, `Ctrl+C`, `r` and `?` as in
    /// the list. Other list keys only say how to get back to the list.
    fn logs_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(action) = logs_action(&key) else {
            if list_action(&key).is_some_and(|a| a != Action::FocusLogs) {
                self.set_message(
                    "the logs panel has the keys: ← or Esc returns to the list",
                    Severity::Info,
                );
            }
            return Vec::new();
        };
        let Some(page) = self.logs.as_ref().map(|p| p.height.max(1)) else {
            return Vec::new();
        };
        match action {
            LogsAction::LineUp => self.scroll_logs(Scroll::Up(1)),
            LogsAction::LineDown => self.scroll_logs(Scroll::Down(1)),
            LogsAction::PageUp => self.scroll_logs(Scroll::Up(page)),
            LogsAction::PageDown => self.scroll_logs(Scroll::Down(page)),
            LogsAction::Top => self.scroll_logs(Scroll::Top),
            LogsAction::Bottom => self.scroll_logs(Scroll::Bottom),
            LogsAction::FullScreen => {
                if let Some(panel) = self.logs.as_mut() {
                    panel.full = !panel.full;
                }
                Vec::new()
            }
            LogsAction::Back => {
                if let Some(panel) = self.logs.as_mut() {
                    panel.focused = false;
                    panel.full = false;
                }
                Vec::new()
            }
            LogsAction::Close => {
                self.logs = None;
                Vec::new()
            }
            LogsAction::Refresh => {
                self.set_message("refreshing…", Severity::Info);
                vec![Effect::PollNow]
            }
            LogsAction::Help => {
                self.overlay = Overlay::Help;
                Vec::new()
            }
            LogsAction::Quit => vec![Effect::Quit],
            LogsAction::DetachKeyHint => {
                self.set_message(
                    "Ctrl+Z does nothing here; inside a session it returns to tower",
                    Severity::Info,
                );
                Vec::new()
            }
        }
    }

    /// Scrolls the logs panel's screen (doc/0028). Leaving the bottom
    /// pauses the panel on its snapshot; reaching the bottom again, or
    /// `End`, follows the output again and fetches at once. Nothing to
    /// scroll (a note, or output that fits) leaves the panel following.
    fn scroll_logs(&mut self, how: Scroll) -> Vec<Effect> {
        let Some(panel) = self.logs.as_mut() else {
            return Vec::new();
        };
        let LogsView::Screen(screen) = &panel.view else {
            return Vec::new();
        };
        let h = panel.height.max(1);
        let max_top = screen.max_top(h);
        let now = panel.scroll.unwrap_or(max_top).min(max_top);
        let top = match how {
            Scroll::Up(n) => now.saturating_sub(n),
            Scroll::Down(n) => now.saturating_add(n).min(max_top),
            Scroll::Top => 0,
            Scroll::Bottom => max_top,
        };
        if top < max_top {
            panel.scroll = Some(top);
            panel.pending = false;
            return Vec::new();
        }
        let was_paused = panel.scroll.take().is_some();
        if was_paused || how == Scroll::Bottom {
            return self.logs_follow(true);
        }
        Vec::new()
    }

    /// A row action (attach, stop, remove) on the selected row: with the
    /// owning account, or after asking for it when it is unknown (doc/0003,
    /// doc/0005, doc/0009).
    fn request_action(&mut self, purpose: Purpose) -> Vec<Effect> {
        let Some(&Entry::Row(index)) = self.selected_entry().and_then(|e| self.entries.get(e))
        else {
            return Vec::new();
        };
        self.request_action_on(index, purpose)
    }

    /// [`App::request_action`] on the session at `index` in
    /// [`App::sessions`].
    fn request_action_on(&mut self, index: usize, purpose: Purpose) -> Vec<Effect> {
        let Some(m) = self.sessions.get(index) else {
            return Vec::new();
        };
        let name = m.session.display_name();
        let verb = purpose.verb();
        if m.session.is_interactive() {
            self.set_message(interactive_hint(&name), Severity::Info);
            return Vec::new();
        }
        let Some(id) = m.session.id.clone() else {
            self.set_message(
                format!("{name} has no short id; tower cannot {verb} it"),
                Severity::Info,
            );
            return Vec::new();
        };
        if self.handing_off(&m.session) {
            // Attaching now would wake it under the old owner's account;
            // stop and remove would race the hand-off (doc/0004).
            self.set_message(
                format!("{name} is being handed off to another account; wait until it finishes"),
                Severity::Info,
            );
            return Vec::new();
        }
        if self.renaming_row(&m.session) {
            // Tower wakes and stops it for the rename (doc/0027).
            self.set_message(
                format!("{name} is being renamed; wait until it finishes"),
                Severity::Info,
            );
            return Vec::new();
        }
        if self.replying_row(&m.session) {
            // Tower stops and wakes it with the text (doc/0040).
            self.set_message(reply_running_text(&name), Severity::Info);
            return Vec::new();
        }
        if self.restarting_row(&m.session) {
            self.set_message(restart_running_text(&name), Severity::Info);
            return Vec::new();
        }
        let confirm_stop = stop_needs_confirmation(&m.session);
        match &m.owner {
            Ownership::Known { account, .. } => {
                let Some(account) = self.config.account(account).cloned() else {
                    self.set_message(
                        format!("account `{account}` is not configured"),
                        Severity::Error,
                    );
                    return Vec::new();
                };
                let key = m.session.key().unwrap_or(&id).to_owned();
                let action = SessionAction { account, id, name };
                match purpose {
                    Purpose::Attach => self.begin_attach(
                        key,
                        AttachRequest {
                            account: action.account,
                            id: action.id,
                            name: action.name,
                        },
                        false,
                    ),
                    Purpose::Stop => self.stop_or_confirm(action, Some(confirm_stop)),
                    Purpose::Remove => {
                        self.confirm_remove(action);
                        Vec::new()
                    }
                    Purpose::Restart => {
                        self.confirm_restart(action);
                        Vec::new()
                    }
                    // Renames start from the rename window (doc/0027),
                    // replies from `t` (doc/0040).
                    Purpose::Rename | Purpose::Reply => Vec::new(),
                }
            }
            Ownership::Unknown { config_dir } => {
                let key = m.session.key().unwrap_or(&id).to_owned();
                let selected = self
                    .config
                    .accounts
                    .iter()
                    .position(|a| a.name == self.config.default_account)
                    .unwrap_or(0);
                self.overlay = Overlay::Picker(Picker {
                    key,
                    id,
                    name,
                    config_dir: config_dir.clone(),
                    selected,
                    purpose,
                    rename_to: None,
                });
                Vec::new()
            }
        }
    }

    // ---- pinning a session (doc/0047) ---------------------------------------

    /// `P`: pins or unpins the selected row. It is stored by short id, since
    /// the `sessionId` changes after `/clear`.
    fn request_pin(&mut self) -> Vec<Effect> {
        let Some(m) = self.selected_session() else {
            if self.selected_header().is_some() {
                self.set_message("P pins a session: select its row", Severity::Info);
            }
            return Vec::new();
        };
        let name = m.session.display_name();
        if m.session.is_interactive() {
            self.set_message(
                format!("{name} runs in another terminal; only background sessions can be pinned"),
                Severity::Info,
            );
            return Vec::new();
        }
        if orchestrator::is_orchestrator(&m.session) {
            self.set_message(
                "the orchestrator has its own group at the top",
                Severity::Info,
            );
            return Vec::new();
        }
        let Some(id) = m.session.id.clone() else {
            self.set_message(
                format!("{name} has no short id; tower cannot pin it"),
                Severity::Info,
            );
            return Vec::new();
        };
        let pinned = self.sidecar.toggle_pin(&id, sidecar::now_ms());
        self.rebuild_view(Keep::Same);
        let text = if pinned {
            format!("pinned {name} (P unpins)")
        } else {
            format!("unpinned {name}")
        };
        self.set_message(text, Severity::Info);
        vec![Effect::SaveSidecar]
    }

    // ---- restarting after a Claude Code update (doc/0047) --------------------

    /// Whether a restart of this row runs.
    pub(crate) fn restarting_row(&self, s: &Session) -> bool {
        s.id.as_deref().is_some_and(|id| {
            self.restarting
                .iter()
                .any(|r| r.ids.iter().any(|i| i == id))
        })
    }

    /// `U`: on a header its group's running sessions, on a row that session.
    /// A stopped row has nothing to restart: a wake starts the installed
    /// Claude Code anyway, and `respawn` would wake it.
    fn request_restart(&mut self) -> Vec<Effect> {
        if let Some(key) = self.selected_header().cloned() {
            let scope = match &key {
                GroupKey::State(g) => format!("the {} group", g.title()),
                GroupKey::Project(_) => format!("the project {}", key.title()),
            };
            let plan = self.restart_plan(scope, &self.group_members(&key));
            self.ask_restart_many(plan);
            return Vec::new();
        }
        let Some(m) = self.selected_session() else {
            if self.pane_home() {
                self.set_message(
                    "choose a session first: ↓ or a click; Ctrl+U restarts every running session",
                    Severity::Info,
                );
            }
            return Vec::new();
        };
        if !m.session.is_interactive() && !m.session.has_live_process() {
            let name = m.session.display_name();
            self.set_message(
                format!("{name} is stopped: nothing to restart; it runs the installed Claude Code when woken"),
                Severity::Info,
            );
            return Vec::new();
        }
        self.request_action(Purpose::Restart)
    }

    /// `Ctrl+U`: every running session, each by its owner's command. The list's
    /// filter and folding do not count: the window says how many.
    fn request_restart_all(&mut self) -> Vec<Effect> {
        let rows: Vec<&MergedSession> = self.sessions.iter().collect();
        let plan = self.restart_plan("every running session".to_owned(), &rows);
        self.ask_restart_many(plan);
        Vec::new()
    }

    /// What restarting `rows` would do: the running background rows with a
    /// known owner, in config order, and how many others are left out.
    fn restart_plan(&self, scope: String, rows: &[&MergedSession]) -> RestartPlan {
        let mut plan = RestartPlan {
            scope,
            items: Vec::new(),
            by_account: Vec::new(),
            turns: 0,
            prompts: 0,
            tasks: 0,
            stopped: 0,
            unknown: 0,
            busy: 0,
        };
        for account in &self.config.accounts {
            let mut count = 0;
            for m in rows {
                let s = &m.session;
                let Some(id) = s.id.clone().filter(|_| !s.is_interactive()) else {
                    continue;
                };
                if m.owner.account() != Some(account.name.as_str()) || !s.has_live_process() {
                    continue;
                }
                if self.pane_row_busy(m) {
                    plan.busy += 1;
                } else {
                    match RestartCost::of(s) {
                        RestartCost::Nothing => {}
                        RestartCost::RunningTurn => plan.turns += 1,
                        RestartCost::PendingPrompt(_) => plan.prompts += 1,
                        RestartCost::BackgroundTask => plan.tasks += 1,
                    }
                    count += 1;
                    plan.items.push(SessionAction {
                        account: account.clone(),
                        id,
                        name: s.display_name(),
                    });
                }
            }
            if count > 0 {
                plan.by_account.push((account.name.clone(), count));
            }
        }
        for m in rows {
            let s = &m.session;
            if s.is_interactive() || s.id.is_none() {
                continue;
            }
            if !s.has_live_process() {
                plan.stopped += 1;
            } else if m
                .owner
                .account()
                .is_none_or(|a| self.config.account(a).is_none())
            {
                plan.unknown += 1;
            }
        }
        plan
    }

    /// Opens the stronger confirmation, or says why there is nothing to ask.
    fn ask_restart_many(&mut self, plan: RestartPlan) {
        if plan.items.is_empty() {
            let mut left = plan.left_out();
            if left.is_empty() {
                left.push("no running sessions".to_owned());
            }
            self.set_message(
                format!("nothing to restart in {}: {}", plan.scope, left.join(", ")),
                Severity::Info,
            );
            return;
        }
        self.overlay = Overlay::Confirm(Confirm::RestartMany(Box::new(plan)));
    }

    fn confirm_restart(&mut self, action: SessionAction) {
        let cost = self
            .sessions
            .iter()
            .find(|m| m.session.id.as_deref() == Some(action.id.as_str()))
            .map_or(RestartCost::Nothing, |m| RestartCost::of(&m.session));
        self.overlay = Overlay::Confirm(Confirm::Restart { action, cost });
    }

    fn run_restart(&mut self, items: Vec<SessionAction>) -> Vec<Effect> {
        self.restart_runs += 1;
        let run = self.restart_runs;
        let text = match items.as_slice() {
            [one] => format!("restarting {}…", one.name),
            many => restart_progress(many.len(), 0),
        };
        self.restarting.push(RestartRun {
            run,
            ids: items.iter().map(|a| a.id.clone()).collect(),
            text,
        });
        for action in &items {
            let key = self
                .sessions
                .iter()
                .find(|m| m.session.id.as_deref() == Some(action.id.as_str()))
                .and_then(|m| m.session.key())
                .map(str::to_owned);
            if let Some(key) = key {
                self.quiet.insert(
                    key,
                    Quiet {
                        done: None,
                        restart: true,
                    },
                );
            }
        }
        vec![Effect::Restart(RestartJob { run, items })]
    }

    // ---- renaming a session (doc/0027) -------------------------------------

    /// The rename window of `e`, when open.
    pub fn rename_window(&self) -> Option<&RenameWindow> {
        self.rename.as_ref()
    }

    /// The text of a running rename of a stopped session, if any.
    pub fn rename_progress(&self) -> Option<&str> {
        self.renaming.as_ref().map(|r| r.text.as_str())
    }

    /// Whether `s` is the session of the running rename, by `sessionId` or
    /// short id.
    fn renaming_row(&self, s: &Session) -> bool {
        self.renaming.as_ref().is_some_and(|r| {
            s.session_id.as_deref() == Some(r.session_id.as_str())
                || s.id.as_deref() == Some(r.id.as_str())
        })
    }

    /// Why `e` is not offered on `m`, if it is not (doc/0027): an
    /// interactive row, a row without a short id, the orchestrator, a row
    /// with a hand-off, a rename or an attach in flight, any rename while
    /// one runs, and a stopped row without a `sessionId` to wake.
    fn rename_refusal(&self, m: &MergedSession) -> Option<String> {
        let s = &m.session;
        let name = s.display_name();
        if s.is_interactive() {
            return Some(format!(
                "{name} runs in another terminal — rename it there with /rename <name>"
            ));
        }
        if s.id.is_none() {
            return Some(format!("{name} has no short id; tower cannot rename it"));
        }
        if orchestrator::is_orchestrator(s) {
            return Some(format!(
                "tower knows the orchestrator by its name `{}` (its group, o); renamed, it \
                would be an ordinary session and o would start a new orchestrator",
                orchestrator::NAME
            ));
        }
        if self.handing_off(s) {
            return Some(format!(
                "{name} is being handed off to another account; wait until it finishes"
            ));
        }
        if self.replying_row(s) {
            return Some(reply_running_text(&name));
        }
        if self.restarting_row(s) {
            return Some(restart_running_text(&name));
        }
        if let Some(r) = &self.renaming {
            return Some(if self.renaming_row(s) {
                format!("{name} is being renamed; wait until it finishes")
            } else {
                format!(
                    "a rename is already running ({}); wait until it finishes",
                    r.name
                )
            });
        }
        if let Some(p) = &self.pending_attach
            && s.key() == Some(p.key.as_str())
        {
            return Some(format!(
                "tower is about to attach to {name}; wait, or Esc to cancel the attach first"
            ));
        }
        if !s.has_live_process() && s.session_id.is_none() {
            return Some(format!(
                "{name} has no sessionId; tower cannot wake it to rename it"
            ));
        }
        None
    }

    /// `e` on the selected row: opens the rename window with the current
    /// name, or says why the row cannot be renamed (doc/0027).
    fn request_rename(&mut self) -> Vec<Effect> {
        let Some(m) = self.selected_session() else {
            return Vec::new();
        };
        if let Some(refusal) = self.rename_refusal(m) {
            self.set_message(refusal, Severity::Info);
            return Vec::new();
        }
        let (Some(key), Some(id)) = (m.session.key(), m.session.id.clone()) else {
            return Vec::new();
        };
        self.rename = Some(RenameWindow::new(
            key.to_owned(),
            id,
            m.session.display_name(),
            m.session.has_live_process(),
            m.owner.account().map(str::to_owned),
        ));
        Vec::new()
    }

    fn rename_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(window) = self.rename.as_mut() else {
            return Vec::new();
        };
        match window.handle_key(key) {
            RenameAction::None => Vec::new(),
            RenameAction::Quit => vec![Effect::Quit],
            RenameAction::Cancel => {
                self.rename = None;
                self.set_message("rename cancelled", Severity::Info);
                Vec::new()
            }
            RenameAction::Confirm => self.confirm_rename(),
        }
    }

    /// `Enter` in the rename window: checks the name, then renames a
    /// stopped row from tower or attaches to a running one, where the user
    /// types `/rename` (doc/0027). An unchanged name closes the window and
    /// runs nothing.
    fn confirm_rename(&mut self) -> Vec<Effect> {
        let Some(window) = self.rename.as_mut() else {
            return Vec::new();
        };
        let new = match rename::check_name(&window.name.text(), &window.old_name) {
            Err(message) => {
                window.error = Some(message);
                return Vec::new();
            }
            Ok(NameCheck::Unchanged) => {
                let name = window.old_name.clone();
                self.rename = None;
                self.set_message(
                    format!("{name} keeps its name; nothing to do"),
                    Severity::Info,
                );
                return Vec::new();
            }
            Ok(NameCheck::Rename(new)) => new,
        };
        let key = window.key.clone();
        let Some(index) = self
            .sessions
            .iter()
            .position(|m| m.session.key() == Some(key.as_str()))
        else {
            let name = window.old_name.clone();
            self.rename = None;
            self.set_message(format!("session no longer listed: {name}"), Severity::Info);
            return Vec::new();
        };
        let m = &self.sessions[index];
        if let Some(refusal) = self.rename_refusal(m) {
            self.rename = None;
            self.set_message(refusal, Severity::Info);
            return Vec::new();
        }
        let running = m.session.has_live_process();
        let Some(window) = self.rename.as_mut() else {
            return Vec::new();
        };
        if running != window.running {
            // The poll changed the row under the window: say what Enter
            // does now.
            window.running = running;
            window.error = Some(if running {
                "the session is running now: Enter attaches, and you rename it inside".to_owned()
            } else {
                "the session has stopped meanwhile: Enter renames it from tower".to_owned()
            });
            return Vec::new();
        }
        let old = window.old_name.clone();
        let id = window.id.clone();
        self.rename = None;
        if running {
            self.rename_attach = Some(RenameIntent {
                key: key.clone(),
                id,
                old,
                new,
                account: None,
                cycle: None,
            });
            let mut effects = self.request_action_on(index, Purpose::Attach);
            if effects.is_empty() && !matches!(self.overlay, Overlay::Picker(_)) {
                self.rename_attach = None;
            }
            effects.extend(self.logs_follow(false));
            return effects;
        }
        match self.sessions[index].owner.clone() {
            Ownership::Known { account, .. } => {
                let Some(account) = self.config.account(&account).cloned() else {
                    self.set_message(
                        format!("account `{account}` is not configured"),
                        Severity::Error,
                    );
                    return Vec::new();
                };
                self.start_rename(&key, account, new)
            }
            Ownership::Unknown { config_dir } => {
                let selected = self
                    .config
                    .accounts
                    .iter()
                    .position(|a| a.name == self.config.default_account)
                    .unwrap_or(0);
                self.overlay = Overlay::Picker(Picker {
                    key,
                    id,
                    name: old,
                    config_dir,
                    selected,
                    purpose: Purpose::Rename,
                    rename_to: Some(new),
                });
                Vec::new()
            }
        }
    }

    /// Starts the rename of the stopped session `key` to `new` with the
    /// owner `account` (doc/0027): its wake is kept out of activity
    /// tracking and attention.
    fn start_rename(&mut self, key: &str, account: Account, new: String) -> Vec<Effect> {
        let Some(m) = self.sessions.iter().find(|m| m.session.key() == Some(key)) else {
            self.set_message("session no longer listed", Severity::Info);
            return Vec::new();
        };
        let s = &m.session;
        let name = s.display_name();
        if s.has_live_process() {
            self.set_message(
                format!("{name} is running now; press e again to rename it inside the session"),
                Severity::Info,
            );
            return Vec::new();
        }
        let (Some(id), Some(session_id)) = (s.id.clone(), s.session_id.clone()) else {
            self.set_message(
                format!("{name} has no sessionId; tower cannot wake it to rename it"),
                Severity::Info,
            );
            return Vec::new();
        };
        let request = RenameRequest {
            id,
            session_id,
            old_name: name,
            new_name: new,
            cwd: paths::expand_tilde(&s.cwd, &self.home),
            owner: account,
        };
        let job = RenameJob {
            recorded: self.sidecar.base_owner(&request.session_id),
            request,
            after_trust: false,
        };
        self.run_rename(job)
    }

    fn run_rename(&mut self, job: RenameJob) -> Vec<Effect> {
        let r = &job.request;
        let head = format!("renaming {} → {}", r.old_name, r.new_name);
        self.renaming = Some(RenameProgress {
            name: r.old_name.clone(),
            id: r.id.clone(),
            session_id: r.session_id.clone(),
            text: format!("{head}: waking it under {}…", r.owner.name),
            head,
        });
        self.quiet.insert(
            r.session_id.clone(),
            Quiet {
                done: None,
                restart: false,
            },
        );
        vec![Effect::Rename(job)]
    }

    /// A step of the running rename has started (doc/0027).
    pub fn rename_step(&mut self, step: RenameStep) {
        let Some(r) = self.renaming.as_mut() else {
            return;
        };
        let what = match step {
            RenameStep::Waking { account } => format!("waking it under {account}"),
            RenameStep::Confirming => "waiting for the new name in the list".to_owned(),
            RenameStep::Stopping { account } => format!("stopping it again under {account}"),
        };
        r.text = format!("{}: {what}…", r.head);
    }

    /// Reports a finished rename (doc/0027). Success says `renamed <old> →
    /// <new>`; the session is stopped again, and the stopped row's tuple
    /// is taken without a new change time once a listing shows it. A copy
    /// is reported and left alone (its owner recorded as `started`, as for
    /// a dispatch); `Workspace not trusted` offers the trust flow. Every
    /// outcome polls.
    pub fn rename_finished(
        &mut self,
        job: RenameJob,
        result: Result<Renamed, RenameError>,
    ) -> Vec<Effect> {
        self.renaming = None;
        let r = &job.request;
        let (old, new, owner) = (&r.old_name, &r.new_name, &r.owner.name);
        let mut effects = Vec::new();
        match &result {
            Ok(_) => {
                if let Some(q) = self.quiet.get_mut(&r.session_id) {
                    q.done = Some(Instant::now());
                }
            }
            Err(_) => {
                self.quiet.remove(&r.session_id);
            }
        }
        match result {
            Ok(_) => self.set_message(format!("renamed {old} → {new}"), Severity::Info),
            Err(RenameError::Untrusted { message, .. }) => {
                let mut message = message;
                if job.after_trust {
                    message.push_str(&format!(
                        "\n(still not trusted after running {} there)",
                        r.owner.command
                    ));
                }
                self.set_message(
                    format!("{owner} has not trusted {old}'s folder; Ctrl+T to trust it and retry"),
                    Severity::Warning,
                );
                let overlay = Overlay::RenameUntrusted(Box::new(UntrustedRename {
                    job: job.clone(),
                    message,
                }));
                self.open_late(Waiting::Overlay(Box::new(overlay)));
            }
            Err(RenameError::Copied { new_id, notes }) => {
                if self.sidecar.record_started(&new_id, owner) {
                    effects.push(Effect::SaveSidecar);
                }
                let note = notes
                    .first()
                    .map(|n| format!(" ({})", one_line(n)))
                    .unwrap_or_default();
                self.set_message(
                    format!(
                        "--resume started a copy {new_id} of {old} under {owner} instead of \
                        waking {}; the copy got the new name and keeps running, nothing was \
                        stopped or removed{note}",
                        r.id
                    ),
                    Severity::Warning,
                );
            }
            Err(RenameError::NotConfirmed { last_name, .. }) => {
                let shown = last_name.map_or_else(String::new, |n| format!(" (it shows {n})"));
                self.set_message(
                    format!(
                        "rename of {old} to {new} not confirmed: the list did not show the new \
                        name within {}s{shown}; the session was woken and is left running",
                        rename::RenameTiming::default().confirm_timeout.as_secs()
                    ),
                    Severity::Warning,
                );
            }
            Err(RenameError::Stop(err)) => self.set_message(
                format!(
                    "renamed {old} → {new}, but stopping it again failed: {}; it is running",
                    one_line(&err.to_string())
                ),
                Severity::Warning,
            ),
            Err(RenameError::OwnerChanged { account }) => {
                self.set_message(
                    format!(
                        "another tower recorded {old} under {account} meanwhile; nothing was \
                        run — check the row and retry"
                    ),
                    Severity::Warning,
                );
                effects.push(Effect::CheckSidecar);
            }
            Err(err) => self.set_message(
                format!("cannot rename {old}: {}", one_line(&err.to_string())),
                Severity::Error,
            ),
        }
        effects.push(Effect::PollNow);
        effects.extend(self.logs_follow(false));
        effects
    }

    /// Reports the end of a rename's trust flow (doc/0027): the owner's
    /// interactive command exited, so the rename is retried once. When it
    /// could not run at all the trust window shows why.
    pub fn rename_trust_finished(
        &mut self,
        job: RenameJob,
        result: Result<Option<i32>, String>,
    ) -> Vec<Effect> {
        match result {
            Ok(_) => self.run_rename(RenameJob {
                after_trust: true,
                ..job
            }),
            Err(err) => {
                let overlay =
                    Overlay::RenameUntrusted(Box::new(UntrustedRename { job, message: err }));
                self.open_late(Waiting::Overlay(Box::new(overlay)));
                Vec::new()
            }
        }
    }

    fn rename_untrusted_key(&mut self, key: KeyEvent, untrusted: UntrustedRename) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c' | 'C') if ctrl => vec![Effect::Quit],
            KeyCode::Char('t' | 'T') if ctrl => {
                self.overlay = Overlay::None;
                vec![Effect::RenameTrust(untrusted.job)]
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') if !ctrl => {
                self.overlay = Overlay::None;
                self.set_message(
                    format!(
                        "rename cancelled; {} stays stopped as it was",
                        untrusted.job.request.old_name
                    ),
                    Severity::Info,
                );
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    // ---- the quick reply (doc/0040) ----------------------------------------

    /// The quick reply window of `t`, when open.
    pub fn reply_window(&self) -> Option<&ReplyWindow> {
        self.reply.as_ref()
    }

    /// The status texts of the running replies, in the order started.
    pub fn reply_progress(&self) -> Vec<&str> {
        self.replying.iter().map(|r| r.text.as_str()).collect()
    }

    /// Whether a reply to `s` runs, by `sessionId` or short id. Its row
    /// actions are refused until it reports back (doc/0040).
    fn replying_row(&self, s: &Session) -> bool {
        self.replying.iter().any(|r| {
            s.session_id.as_deref() == Some(r.session_id.as_str())
                || s.id.as_deref() == Some(r.id.as_str())
        })
    }

    /// Why `t` is not offered on `m`, if it is not (doc/0040): the row's
    /// own state ([`reply::refusal`]), a hand-off, rename, reply or attach
    /// in flight for it, and an unknown owner while the accounts span
    /// several groups (as for a hand-off, doc/0018).
    fn reply_refusal(&self, m: &MergedSession) -> Option<String> {
        let s = &m.session;
        if let Some(refusal) = reply::refusal(s) {
            return Some(refusal);
        }
        let name = s.display_name();
        if self.handing_off(s) {
            return Some(format!(
                "{name} is being handed off to another account; wait until it finishes"
            ));
        }
        if self.renaming_row(s) {
            return Some(format!("{name} is being renamed; wait until it finishes"));
        }
        if self.replying_row(s) {
            return Some(reply_running_text(&name));
        }
        if self.restarting_row(s) {
            return Some(restart_running_text(&name));
        }
        if let Some(p) = &self.pending_attach
            && s.key() == Some(p.key.as_str())
        {
            return Some(format!(
                "tower is about to attach to {name}; wait, or Esc to cancel the attach first"
            ));
        }
        if matches!(m.owner, Ownership::Unknown { .. })
            && handoff::owner_must_be_known(&self.config)
        {
            return Some(format!(
                "{name}'s account is unknown (?) and the accounts are in different groups; \
                 attach first (Enter) so tower learns its account, then reply"
            ));
        }
        None
    }

    /// `t` on the selected row (doc/0040): opens the reply window under
    /// the owning account, after the account picker when the owner is
    /// unknown, or says why the row is not offered.
    fn request_reply(&mut self) -> Vec<Effect> {
        let Some(m) = self.selected_session() else {
            return Vec::new();
        };
        if let Some(refusal) = self.reply_refusal(m) {
            self.set_message(refusal, Severity::Info);
            return Vec::new();
        }
        let (Some(key), Some(id)) = (m.session.key().map(str::to_owned), m.session.id.clone())
        else {
            return Vec::new();
        };
        match m.owner.clone() {
            Ownership::Known { account, .. } => {
                let Some(account) = self.config.account(&account).cloned() else {
                    self.set_message(
                        format!("account `{account}` is not configured"),
                        Severity::Error,
                    );
                    return Vec::new();
                };
                self.open_reply(&key, account);
            }
            Ownership::Unknown { config_dir } => {
                let selected = self
                    .config
                    .accounts
                    .iter()
                    .position(|a| a.name == self.config.default_account)
                    .unwrap_or(0);
                self.overlay = Overlay::Picker(Picker {
                    key,
                    id,
                    name: m.session.display_name(),
                    config_dir,
                    selected,
                    purpose: Purpose::Reply,
                    rename_to: None,
                });
            }
        }
        Vec::new()
    }

    /// Opens the reply window for the session `key` under `account`,
    /// unless the row is no longer offered.
    fn open_reply(&mut self, key: &str, account: Account) {
        let Some(m) = self.sessions.iter().find(|m| m.session.key() == Some(key)) else {
            self.set_message("session no longer listed", Severity::Info);
            return;
        };
        if let Some(refusal) = self.reply_refusal(m) {
            self.set_message(refusal, Severity::Info);
            return;
        }
        let Some(id) = m.session.id.clone() else {
            return;
        };
        let folder =
            (!m.session.cwd.is_empty()).then(|| paths::expand_tilde(&m.session.cwd, &self.home));
        let mut window = ReplyWindow::new(
            key.to_owned(),
            id,
            m.session.display_name(),
            m.session.has_live_process(),
            account.name,
        );
        window.folder = folder;
        self.reply = Some(window);
    }

    fn reply_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(window) = self.reply.as_mut() else {
            return Vec::new();
        };
        match window.handle_key(key) {
            ReplyAction::None => Vec::new(),
            ReplyAction::OpenTemplates => {
                let (picker, effect) = self.new_template_picker();
                if let Some(window) = self.reply.as_mut() {
                    window.templates = Some(picker);
                }
                vec![effect]
            }
            ReplyAction::Cancel => {
                self.reply = None;
                self.set_message("reply cancelled; nothing was sent", Severity::Info);
                Vec::new()
            }
            ReplyAction::Quit => vec![Effect::Quit],
            ReplyAction::Send => self.send_reply(),
        }
    }

    /// `Ctrl+S` in the reply window (doc/0040): an empty text sends
    /// nothing; a row that is no longer offered keeps the window with the
    /// reason; a row whose process or owner changed under the window says
    /// what `Ctrl+S` does now. Otherwise the window closes and the reply
    /// starts.
    fn send_reply(&mut self) -> Vec<Effect> {
        let Some(window) = self.reply.as_mut() else {
            return Vec::new();
        };
        let Some(text) = reply::text_to_send(&window.text.text()) else {
            window.error =
                Some("nothing to send: type your text, or Ctrl+P for a template".to_owned());
            return Vec::new();
        };
        let key = window.key.clone();
        let Some(index) = self
            .sessions
            .iter()
            .position(|m| m.session.key() == Some(key.as_str()))
        else {
            let name = window.name.clone();
            self.reply = None;
            self.set_message(
                format!("session no longer listed: {name}; nothing was sent"),
                Severity::Info,
            );
            return Vec::new();
        };
        let refusal = self.reply_refusal(&self.sessions[index]);
        let m = &self.sessions[index];
        let live = m.session.has_live_process();
        let owner = m.owner.account().map(str::to_owned);
        let Some(window) = self.reply.as_mut() else {
            return Vec::new();
        };
        if let Some(refusal) = refusal {
            // The window and its text stay: the row may be idle again soon.
            window.error = Some(refusal);
            return Vec::new();
        }
        // An unknown owner keeps the account picked for the window.
        let account = owner.unwrap_or_else(|| window.account.clone());
        if live != window.live || account != window.account {
            window.error = Some(if account != window.account {
                format!(
                    "{}'s account is now {account}: Ctrl+S sends under it",
                    window.name
                )
            } else if live {
                "the session is running now: Ctrl+S stops it and wakes it with your text".to_owned()
            } else {
                "the session has stopped meanwhile: Ctrl+S wakes it with your text".to_owned()
            });
            window.live = live;
            window.account = account;
            return Vec::new();
        }
        let Some(owner) = self.config.account(&account).cloned() else {
            window.error = Some(format!("account `{account}` is not configured"));
            return Vec::new();
        };
        let s = &self.sessions[index].session;
        let (Some(id), Some(session_id)) = (s.id.clone(), s.session_id.clone()) else {
            return Vec::new();
        };
        let request = ReplyRequest {
            id,
            session_id,
            name: s.display_name(),
            cwd: paths::expand_tilde(&s.cwd, &self.home),
            owner,
            live,
            text,
        };
        let job = ReplyJob {
            recorded: self.sidecar.base_owner(&request.session_id),
            request,
            after_trust: false,
        };
        self.reply = None;
        let mut effects = self.run_reply(job);
        effects.extend(self.logs_follow(false));
        effects
    }

    fn run_reply(&mut self, job: ReplyJob) -> Vec<Effect> {
        let r = &job.request;
        let text = if r.live {
            format!("stopping {}…", r.name)
        } else {
            format!("waking {} with your text…", r.name)
        };
        self.replying.retain(|p| p.session_id != r.session_id);
        self.replying.push(ReplyProgress {
            name: r.name.clone(),
            id: r.id.clone(),
            session_id: r.session_id.clone(),
            text,
        });
        vec![Effect::Reply(job)]
    }

    /// A step of the reply to the session `session_id` has started
    /// (doc/0040).
    pub fn reply_step(&mut self, session_id: &str, step: ReplyStep) {
        let Some(r) = self
            .replying
            .iter_mut()
            .find(|r| r.session_id == session_id)
        else {
            return;
        };
        r.text = match step {
            ReplyStep::Stopping { .. } | ReplyStep::WaitingForStop => {
                format!("stopping {}…", r.name)
            }
            ReplyStep::Waking { .. } => format!("waking {} with your text…", r.name),
        };
    }

    /// Reports a finished reply (doc/0040): `sent to <name>` on success. A
    /// copy is reported with its id and left alone (its owner recorded as
    /// `started`, as for a dispatch); `Workspace not trusted` offers the
    /// trust flow; another tower's newer record ends it. Every outcome
    /// polls.
    pub fn reply_finished(
        &mut self,
        job: ReplyJob,
        result: Result<Replied, ReplyError>,
    ) -> Vec<Effect> {
        let r = &job.request;
        self.replying.retain(|p| p.session_id != r.session_id);
        let (name, owner) = (&r.name, &r.owner.name);
        let mut effects = Vec::new();
        match result {
            Ok(_) => self.set_message(format!("sent to {name}"), Severity::Info),
            Err(ReplyError::Untrusted { message, .. }) => {
                let mut message = message;
                if job.after_trust {
                    message.push_str(&format!(
                        "\n(still not trusted after running {} there)",
                        r.owner.command
                    ));
                }
                self.set_message(
                    format!(
                        "{owner} has not trusted {name}'s folder; Ctrl+T to trust it and retry"
                    ),
                    Severity::Warning,
                );
                let overlay = Overlay::ReplyUntrusted(Box::new(UntrustedReply {
                    job: job.clone(),
                    message,
                }));
                self.open_late(Waiting::Overlay(Box::new(overlay)));
            }
            Err(ReplyError::Copied { new_id, notes }) => {
                if self.sidecar.record_started(&new_id, owner) {
                    effects.push(Effect::SaveSidecar);
                }
                let note = notes
                    .first()
                    .map(|n| format!(" ({})", one_line(n)))
                    .unwrap_or_default();
                self.set_message(
                    format!(
                        "--resume started a copy {new_id} of {name} under {owner} instead of \
                         waking {}; the copy got your text and keeps running, nothing else \
                         was stopped or removed{note}",
                        r.id
                    ),
                    Severity::Warning,
                );
            }
            Err(ReplyError::OwnerChanged { account, stopped }) => {
                let what = if stopped {
                    "it was stopped and your text was not sent"
                } else {
                    "nothing was run"
                };
                self.set_message(
                    format!(
                        "another tower recorded {name} under {account} meanwhile; {what} — \
                         check the row and retry"
                    ),
                    Severity::Warning,
                );
                effects.push(Effect::CheckSidecar);
            }
            Err(err) => {
                let tail = if err.after_stop() {
                    "; it is stopped and your text was not sent"
                } else {
                    "; nothing was sent"
                };
                self.set_message(
                    format!(
                        "cannot send to {name}: {}{tail}",
                        one_line(&err.to_string())
                    ),
                    Severity::Error,
                );
            }
        }
        effects.push(Effect::PollNow);
        effects.extend(self.logs_follow(false));
        effects
    }

    /// Reports the end of a reply's trust flow (doc/0040): the owner's
    /// interactive command exited, so the reply is retried once, without a
    /// second stop. When it could not run at all the trust window shows
    /// why.
    pub fn reply_trust_finished(
        &mut self,
        job: ReplyJob,
        result: Result<Option<i32>, String>,
    ) -> Vec<Effect> {
        match result {
            Ok(_) => self.run_reply(ReplyJob {
                request: job.request.after_stop(),
                after_trust: true,
                recorded: job.recorded,
            }),
            Err(err) => {
                let overlay =
                    Overlay::ReplyUntrusted(Box::new(UntrustedReply { job, message: err }));
                self.open_late(Waiting::Overlay(Box::new(overlay)));
                Vec::new()
            }
        }
    }

    fn reply_untrusted_key(&mut self, key: KeyEvent, untrusted: UntrustedReply) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c' | 'C') if ctrl => vec![Effect::Quit],
            KeyCode::Char('t' | 'T') if ctrl => {
                self.overlay = Overlay::None;
                vec![Effect::ReplyTrust(untrusted.job)]
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') if !ctrl => {
                self.overlay = Overlay::None;
                self.set_message(
                    format!(
                        "reply cancelled; {} stays stopped and your text was not sent",
                        untrusted.job.request.name
                    ),
                    Severity::Info,
                );
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    // ---- the orchestrator (doc/0010) --------------------------------------

    /// `o`: attaches to the background row named `orchestrator` exactly as
    /// `Enter` would (owning account, refresh first, account picker for an
    /// unknown owner, refused during its hand-off). With several such rows
    /// a live one wins, then the most recent, and the status line says so.
    /// Without one, the orchestrator is started under `default_account`
    /// and attached once it runs. Nothing happens before every account has
    /// been listed once, so a listing still loading never starts a second
    /// orchestrator.
    fn request_orchestrator(&mut self) -> Vec<Effect> {
        if self.orchestrator.starting {
            self.set_message(
                "the orchestrator is starting; tower attaches when it runs",
                Severity::Info,
            );
            return Vec::new();
        }
        if let Some(p) = self.polls.iter().find(|p| p.rows.is_none()) {
            let text = format!(
                "cannot look for the orchestrator yet: {} has not been listed",
                p.name
            );
            self.set_message(text, Severity::Info);
            return Vec::new();
        }
        if let Some((index, count)) = orchestrator::find(&self.sessions) {
            if count > 1 {
                let s = &self.sessions[index].session;
                let which = if s.has_live_process() {
                    "the most recent live one"
                } else {
                    "the most recent"
                };
                let text = format!(
                    "{count} sessions are named {}; using {which} ({})",
                    orchestrator::NAME,
                    s.id.as_deref().unwrap_or("no id")
                );
                self.set_message(text, Severity::Warning);
            }
            return self.request_action_on(index, Purpose::Attach);
        }
        if let Some(started) = &self.orchestrator.started {
            // Started by this tower and not listed yet: attach without a
            // refresh, as dispatch-and-attach does (doc/0005).
            if let Some(p) = &self.pending_attach {
                let text = format!("still checking {} before attaching", p.request.name);
                self.set_message(text, Severity::Info);
                return Vec::new();
            }
            let request = AttachRequest {
                account: started.account.clone(),
                id: started.id.clone(),
                name: orchestrator::NAME.to_owned(),
            };
            return self.attach_effect(request);
        }
        let mut request = orchestrator::request(&self.config, self.orchestrator_dir.clone());
        request.settings = self.claude_settings();
        self.orchestrator.starting = true;
        self.set_message(
            format!("starting the orchestrator under {}…", request.account.name),
            Severity::Info,
        );
        vec![Effect::StartOrchestrator(OrchestratorJob {
            request,
            after_trust: false,
        })]
    }

    /// Reports a finished orchestrator start (doc/0010). On success the
    /// owner is recorded (`started`, as for any dispatch) and tower
    /// attaches at once, without a refresh: the session is not listed yet.
    /// When a window is open meanwhile it does not attach and says to
    /// press `o`. `Workspace not trusted` opens the trust window.
    pub fn orchestrator_finished(
        &mut self,
        job: OrchestratorJob,
        result: Result<Dispatched, StartError>,
    ) -> Vec<Effect> {
        self.orchestrator.starting = false;
        let account = job.request.account.clone();
        match result {
            Ok(started) => {
                let mut effects = Vec::new();
                if self.sidecar.record_started(&started.id, &account.name) {
                    effects.push(Effect::SaveSidecar);
                }
                self.orchestrator.started = Some(JustStarted {
                    account: account.clone(),
                    id: started.id.clone(),
                    misses: 0,
                });
                effects.push(Effect::FollowLogs(LogsTarget {
                    account: account.clone(),
                    id: started.id.clone(),
                }));
                let what = format!(
                    "started the orchestrator ({}) under {}",
                    started.id, account.name
                );
                if self.window_open() || self.pending_attach.is_some() {
                    self.set_message(format!("{what}; press o to attach"), Severity::Info);
                    effects.push(Effect::PollNow);
                } else {
                    self.set_message(what, Severity::Info);
                    // attach_finished polls once tower is back.
                    effects.extend(self.attach_effect(AttachRequest {
                        account,
                        id: started.id,
                        name: orchestrator::NAME.to_owned(),
                    }));
                }
                effects
            }
            Err(StartError::Dispatch(DispatchError::Untrusted { message, .. })) => {
                let mut message = message;
                if job.after_trust {
                    message.push_str(&format!(
                        "\n(still not trusted after running {} there)",
                        account.command
                    ));
                }
                self.set_message(
                    format!(
                        "{} has not trusted the orchestrator's folder; Ctrl+T to trust it and \
                         retry",
                        account.name
                    ),
                    Severity::Warning,
                );
                self.open_orchestrator_untrusted(job, message);
                Vec::new()
            }
            Err(err) => {
                self.set_message(
                    format!(
                        "cannot start the orchestrator: {}",
                        one_line(&err.to_string())
                    ),
                    Severity::Error,
                );
                Vec::new()
            }
        }
    }

    /// Reports the end of the orchestrator's trust flow: the interactive
    /// account command exited, so the start is retried once. When it could
    /// not run at all the trust window shows why.
    pub fn orchestrator_trust_finished(
        &mut self,
        job: OrchestratorJob,
        result: Result<Option<i32>, String>,
    ) -> Vec<Effect> {
        match result {
            Ok(_) => {
                self.orchestrator.starting = true;
                self.set_message("starting the orchestrator again…", Severity::Info);
                vec![Effect::StartOrchestrator(OrchestratorJob {
                    after_trust: true,
                    ..job
                })]
            }
            Err(err) => {
                self.orchestrator.starting = false;
                self.open_orchestrator_untrusted(job, err);
                Vec::new()
            }
        }
    }

    /// The orchestrator's trust window, opened by a late result (doc/0011).
    fn open_orchestrator_untrusted(&mut self, job: OrchestratorJob, message: String) {
        let overlay =
            Overlay::OrchestratorUntrusted(Box::new(UntrustedOrchestrator { job, message }));
        self.open_late(Waiting::Overlay(Box::new(overlay)));
    }

    fn orchestrator_untrusted_key(
        &mut self,
        key: KeyEvent,
        untrusted: UntrustedOrchestrator,
    ) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c' | 'C') if ctrl => vec![Effect::Quit],
            KeyCode::Char('t' | 'T') if ctrl => {
                self.overlay = Overlay::None;
                self.orchestrator.starting = true;
                vec![Effect::OrchestratorTrust(untrusted.job)]
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') if !ctrl => {
                self.overlay = Overlay::None;
                self.set_message("the orchestrator was not started", Severity::Info);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// After a poll of `account`: forgets the just started orchestrator
    /// once a listing shows it, or after [`JUST_STARTED_POLLS`] good
    /// listings of its account without it.
    fn track_started_orchestrator(&mut self, account: &str, listed_ok: bool) {
        let Some(started) = self.orchestrator.started.as_mut() else {
            return;
        };
        let listed = self
            .sessions
            .iter()
            .any(|m| m.session.id.as_deref() == Some(started.id.as_str()));
        if !listed && listed_ok && started.account.name == account {
            started.misses += 1;
        }
        if listed || started.misses >= JUST_STARTED_POLLS {
            self.orchestrator.started = None;
        }
    }

    // ---- attach after a refresh (doc/0005) -------------------------------

    /// Starts the refresh an attach waits for: a poll of every account and
    /// a look at the sidecar file for another tower's changes. The attach
    /// itself follows from [`App::apply_poll`], [`App::sidecar_saved`] /
    /// [`App::sidecar_checked`] or [`App::tick`]. `asked`: the account is
    /// the picker's answer, recorded only if the owner is still unknown then.
    fn begin_attach(&mut self, key: String, request: AttachRequest, asked: bool) -> Vec<Effect> {
        if let Some(p) = &self.pending_attach {
            let text = format!("still checking {} before attaching", p.request.name);
            self.set_message(text, Severity::Info);
            return Vec::new();
        }
        self.pending_attach = Some(PendingAttach {
            key,
            request,
            asked,
            deadline: Instant::now() + ATTACH_CHECK_TIMEOUT,
            cycle: None,
            listed: Vec::new(),
            sidecar_from: self.sidecar_io.next_seq,
            sidecar_done: false,
        });
        vec![Effect::PollForAttach, Effect::CheckSidecar]
    }

    /// The runtime started the poll of [`Effect::PollForAttach`]: listings
    /// of this cycle or later count as fresh.
    pub fn attach_poll_started(&mut self, cycle: u64) {
        if let Some(p) = self.pending_attach.as_mut()
            && p.cycle.is_none()
        {
            p.cycle = Some(cycle);
        }
    }

    /// Whether an attach waits for its refresh.
    pub fn attach_pending(&self) -> bool {
        self.pending_attach.is_some()
    }

    /// Attaches once the refresh is complete, or anyway after
    /// [`ATTACH_CHECK_TIMEOUT`].
    fn attach_progress(&mut self, now: Instant) -> Vec<Effect> {
        let Some(p) = &self.pending_attach else {
            return Vec::new();
        };
        let ready = p.listed_by(&p.request.account.name).is_some() && p.sidecar_done;
        if !ready && now < p.deadline {
            return Vec::new();
        }
        let Some(p) = self.pending_attach.take() else {
            return Vec::new();
        };
        self.finish_attach(p, !ready)
    }

    /// The refresh is in (or `timed_out`): attach unless the session is no
    /// longer listed, with the owner the refresh shows. An owner another
    /// tower recorded meanwhile wins over the one known at `Enter`, and over
    /// the picker's answer, which is recorded only when the owner is still
    /// unknown. The fresh listing checked is that of the account whose
    /// command attaches.
    fn finish_attach(&mut self, p: PendingAttach, timed_out: bool) -> Vec<Effect> {
        let effects = self.finish_attach_now(p, timed_out);
        // An attach for a rename that does not happen drops the rename
        // (doc/0027); the account picker carries it on.
        if !effects.iter().any(|e| matches!(e, Effect::Attach(_)))
            && !matches!(self.overlay, Overlay::Picker(_))
            && !self.pane_renames()
        {
            self.rename_attach = None;
        }
        effects
    }

    fn finish_attach_now(&mut self, p: PendingAttach, timed_out: bool) -> Vec<Effect> {
        let name = p.request.name.clone();
        let asked_for = p.request.account.name.clone();
        if self.window_open() {
            self.set_message(
                format!("attach to {name} cancelled: another window is open"),
                Severity::Info,
            );
            return Vec::new();
        }
        let Some(m) = self
            .sessions
            .iter()
            .find(|m| m.session.key() == Some(p.key.as_str()))
        else {
            self.set_message(format!("session no longer listed: {name}"), Severity::Info);
            return Vec::new();
        };
        if self.handing_off(&m.session) {
            self.set_message(
                format!("{name} is being handed off to another account; wait until it finishes"),
                Severity::Info,
            );
            return Vec::new();
        }
        if self.renaming_row(&m.session) {
            self.set_message(
                format!("{name} is being renamed; wait until it finishes"),
                Severity::Info,
            );
            return Vec::new();
        }
        if self.restarting_row(&m.session) {
            self.set_message(restart_running_text(&name), Severity::Info);
            return Vec::new();
        }
        let owner = m.owner.clone();
        let mut notes = Vec::new();
        // The account to attach with, and whether it is the picker's answer
        // to record.
        let (chosen, record) = match &owner {
            Ownership::Known { account, .. } if *account != asked_for => {
                match self.config.account(account).cloned() {
                    Some(a) => {
                        notes.push(learned_text(&name, account, &asked_for));
                        (a, false)
                    }
                    None => (p.request.account.clone(), false),
                }
            }
            Ownership::Known { .. } => (p.request.account.clone(), false),
            Ownership::Unknown { .. } => (p.request.account.clone(), p.asked),
        };
        match p.listed_by(&chosen.name) {
            Some(Ok(false)) => {
                self.set_message(
                    format!(
                        "session no longer listed: {} does not list {name} any more",
                        chosen.name
                    ),
                    Severity::Info,
                );
                return Vec::new();
            }
            Some(Err(err)) => notes.push(format!(
                "{} could not be listed ({}), so tower attached without a fresh list",
                chosen.name,
                one_line(err)
            )),
            Some(Ok(true)) if timed_out => notes.push(format!(
                "the state file could not be checked for other towers' changes within {}s",
                ATTACH_CHECK_TIMEOUT.as_secs()
            )),
            Some(Ok(true)) => {}
            None if timed_out => notes.push(format!(
                "the refresh did not finish within {}s, so tower attached without it",
                ATTACH_CHECK_TIMEOUT.as_secs()
            )),
            None => {}
        }
        if let Ownership::Unknown { config_dir } = owner
            && !p.asked
        {
            // The owner became unknown: ask, as for any such row.
            let selected = self
                .config
                .accounts
                .iter()
                .position(|a| a.name == self.config.default_account)
                .unwrap_or(0);
            self.overlay = Overlay::Picker(Picker {
                key: p.key,
                id: p.request.id,
                name,
                config_dir,
                selected,
                purpose: Purpose::Attach,
                rename_to: None,
            });
            return Vec::new();
        }
        let mut effects = Vec::new();
        if record {
            if self.sidecar.record_answer(&p.key, &chosen.name) {
                effects.push(Effect::SaveSidecar);
            }
            for m in &mut self.sessions {
                if m.session.key() == Some(p.key.as_str()) {
                    m.owner = Ownership::Known {
                        account: chosen.name.clone(),
                        source: AccountSource::Asked,
                    };
                }
            }
        }
        self.attach_note = (!notes.is_empty()).then(|| notes.join("; "));
        effects.extend(self.attach_effect(AttachRequest {
            account: chosen,
            id: p.request.id,
            name,
        }));
        effects
    }

    /// Time passes: opens waiting windows once nothing else is open,
    /// attaches when an attach's refresh has timed out, and opens the session
    /// of `tower open` once it is listed (doc/0053). The runtime calls it on
    /// every turn of its loop.
    pub fn tick(&mut self, now: Instant) -> Vec<Effect> {
        self.show_waiting();
        let mut effects = self.attach_progress(now);
        if let Some(job) = self.start_git(now) {
            effects.push(Effect::GitStatus(job));
        }
        if let Some(load) = self.start_command_load() {
            effects.push(Effect::LoadCommands(load));
        }
        effects.extend(self.start_usage(now));
        effects.extend(self.open_tick(now));
        effects
    }

    // ---- plan usage (doc/0043) ---------------------------------------------

    /// The usage probes to start now: only while `[usage] show` is on,
    /// each account every `refresh_secs`, the first at once, one per
    /// account and [`crate::usage::MAX_RUNNING`] in all at a time. Each job
    /// first looks in the shared cache (doc/0054).
    pub fn start_usage(&mut self, now: Instant) -> Vec<Effect> {
        if !self.config.usage_show {
            return Vec::new();
        }
        let names: Vec<&str> = self
            .config
            .accounts
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        let interval = self.config.usage_interval();
        let due = self.usage.due(&names, now, interval);
        due.iter()
            .filter_map(|name| self.config.account(name))
            .map(|account| {
                Effect::ProbeUsage(UsageJob {
                    account: account.clone(),
                    dir: self.usage_folder.path.clone(),
                    cache: self.usage_cache.clone(),
                    interval,
                    forced: self
                        .usage
                        .get(&account.name)
                        .is_some_and(|a| a.forced_run()),
                })
            })
            .collect()
    }

    /// Records a finished usage job: the folder's canonical path, so the
    /// probe's row is recognised, and the probe's result, the shared
    /// cache's value, or a lock held by another process (asked again on a
    /// later tick; doc/0054).
    pub fn usage_finished(
        &mut self,
        job: &UsageJob,
        folder: Option<PathBuf>,
        outcome: UsageOutcome,
    ) {
        if let Some(folder) = folder {
            self.usage_folder.canonical = Some(folder);
        }
        let (now, now_ms) = (Instant::now(), sidecar::now_ms());
        let account = &job.account.name;
        match outcome {
            UsageOutcome::Probed(result) => self.usage_received(account, result, now, now_ms),
            UsageOutcome::Cached(entry) => self.usage.adopt(account, &entry, now, now_ms),
            UsageOutcome::Busy => self.usage.busy(account, now),
        }
    }

    /// Records `account`'s probe result as of `now` and wall-clock
    /// `now_ms` (tests feed results with it).
    pub fn usage_received(
        &mut self,
        account: &str,
        result: Result<Probed, String>,
        now: Instant,
        now_ms: i64,
    ) {
        let interval = self.config.usage_interval();
        self.usage.finished(account, result, now, now_ms, interval);
    }

    /// What to show for `account`'s usage at wall-clock `now_ms`; `None`
    /// while `[usage] show` is off (doc/0043).
    pub fn usage_shown(&self, account: &str, now_ms: i64) -> Option<Shown<'_>> {
        if !self.config.usage_show {
            return None;
        }
        Some(match self.usage.get(account) {
            Some(a) => a.shown(now_ms, self.config.usage_interval()),
            None => Shown::Waiting,
        })
    }

    /// The usage board (tests).
    pub fn usage_board(&self) -> &UsageBoard {
        &self.usage
    }

    /// The usage folder whose rows are hidden.
    pub fn usage_folder(&self) -> &ProbeFolder {
        &self.usage_folder
    }

    // ---- the details panel's git line and the shell (doc/0037) -----------

    /// Set by the renderer on every frame: whether it drew a details panel
    /// with room for the `git` line.
    pub fn set_git_shown(&mut self, shown: bool) {
        self.git_shown = shown;
    }

    /// The `git` summary of the folder `cwd` (as a session lists it), when
    /// known.
    pub fn git_summary(&self, cwd: &str) -> Option<&GitSummary> {
        self.git.summary(cwd)
    }

    /// The git results by folder.
    pub fn git_cache(&self) -> &GitCache {
        &self.git
    }

    /// The `git status` to run now for the selected session's folder:
    /// only while the last frame showed the `git` line, and only when that
    /// folder has no fresh result and no job running ([`GitCache::start`]).
    /// The runtime asks on every turn ([`App::tick`]), so a new selection
    /// and an expired result are both picked up.
    pub fn start_git(&mut self, now: Instant) -> Option<GitJob> {
        if !self.git_shown {
            return None;
        }
        let cwd = self.selected_session()?.session.cwd.clone();
        self.git.start(&cwd, now)
    }

    /// Records the result of a `git status` job.
    pub fn git_finished(&mut self, job: GitJob, state: GitState) {
        self.git.finished(&job, state, Instant::now());
    }

    /// `!`: a shell in the selected row's folder. Any session row with a
    /// folder qualifies, interactive and stopped ones too; whether the
    /// folder still exists is checked right before the hand-over
    /// ([`crate::shell::run`]).
    fn request_shell(&mut self) -> Vec<Effect> {
        let Some(m) = self.selected_session() else {
            self.set_message(
                "select a session to open a shell in its folder",
                Severity::Info,
            );
            return Vec::new();
        };
        let cwd = m.session.cwd.clone();
        let name = m.session.display_name();
        if cwd.is_empty() {
            self.set_message(format!("{name} has no folder"), Severity::Info);
            return Vec::new();
        }
        let folder = paths::shorten_home(&cwd, &self.home);
        // In the workspace it opens in the pane (doc/0045).
        if self.pane_active() {
            return self.pane_shell(PathBuf::from(cwd), folder);
        }
        vec![Effect::Shell(ShellRequest {
            dir: PathBuf::from(cwd),
            folder,
        })]
    }

    /// Reports how the shell ended and polls at once, as after an attach.
    pub fn shell_finished(&mut self, outcome: ShellOutcome) -> Vec<Effect> {
        let folder = outcome.folder;
        let result = match outcome.result {
            ShellResult::FolderGone => {
                self.set_message(
                    format!("{folder} no longer exists; no shell started"),
                    Severity::Warning,
                );
                return Vec::new();
            }
            ShellResult::Ran(result) => result,
        };
        if let Some(panel) = self.logs.as_mut() {
            panel.scroll = None;
        }
        match result {
            Ok(Some(0)) => {
                self.set_message(format!("back from the shell in {folder}"), Severity::Info)
            }
            Ok(Some(code)) => self.set_message(
                format!("the shell in {folder} exited with code {code}"),
                Severity::Info,
            ),
            Ok(None) => self.set_message(
                format!("the shell in {folder} was ended by a signal"),
                Severity::Info,
            ),
            Err(err) => self.set_message(
                format!("cannot run a shell in {folder}: {}", one_line(&err)),
                Severity::Error,
            ),
        }
        vec![Effect::PollNow]
    }

    // ---- windows opened by background results (doc/0011) -----------------

    /// Whether any window is open above the list: a popup, the dialog, an
    /// overlay or the quit question.
    fn window_open(&self) -> bool {
        self.popup.is_some()
            || self.dialog.is_some()
            || self.resume.is_some()
            || self.rename.is_some()
            || self.reply.is_some()
            || self.settings.is_some()
            || self.overlay != Overlay::None
            || self.quit_prompt.is_some()
    }

    /// Number of windows waiting for the open one to close.
    pub fn waiting_windows(&self) -> usize {
        self.waiting.len()
    }

    /// Opens `window` now, or queues it while another window is open, so a
    /// late result never replaces the window the user is answering.
    fn open_late(&mut self, window: Waiting) {
        if self.window_open() || !self.waiting.is_empty() {
            self.waiting.push_back(window);
            self.show_waiting();
        } else {
            self.open_window(window);
        }
    }

    /// The hand-off trust window (doc/0004), opened by a late result.
    fn open_untrusted(&mut self, job: HandoffJob, message: String) {
        let overlay = Overlay::Untrusted(Box::new(UntrustedHandoff { job, message }));
        self.open_late(Waiting::Overlay(Box::new(overlay)));
    }

    fn open_window(&mut self, window: Waiting) {
        match window {
            Waiting::Overlay(overlay) => self.overlay = *overlay,
            Waiting::Popup(popup) => self.popup = Some(popup),
        }
    }

    /// Opens the next waiting window when nothing else is open.
    fn show_waiting(&mut self) {
        if !self.window_open()
            && let Some(window) = self.waiting.pop_front()
        {
            self.open_window(window);
        }
    }

    // ---- sidecar file jobs (doc/0002, doc/0017 section 8) ----------------

    /// The save to run for [`Effect::SaveSidecar`], or `None` when another
    /// sidecar job runs: the save is then queued (at most one) and asked
    /// for again when that job reports back.
    pub fn start_save(&mut self) -> Option<SidecarJob> {
        if self.sidecar_io.busy.is_some() {
            self.sidecar_io.save_queued = true;
            return None;
        }
        self.sidecar_io.save_queued = false;
        let seq = self.sidecar_io.take_seq();
        Some(SidecarJob::Save {
            seq,
            job: self.sidecar.begin_save(),
        })
    }

    /// The check to run for [`Effect::CheckSidecar`], or `None` when
    /// another sidecar job runs (then queued, at most one).
    pub fn start_sidecar_check(&mut self) -> Option<SidecarJob> {
        if self.sidecar_io.busy.is_some() {
            self.sidecar_io.check_queued = true;
            return None;
        }
        self.sidecar_io.check_queued = false;
        let seq = self.sidecar_io.take_seq();
        Some(SidecarJob::Check {
            seq,
            job: self.sidecar.begin_check(),
        })
    }

    /// Whether a sidecar job runs.
    pub fn sidecar_busy(&self) -> bool {
        self.sidecar_io.busy.is_some()
    }

    /// Takes back a finished save (see [`Sidecar::finish_save`]): changes
    /// made meanwhile stay on top, another tower's changes merged by the
    /// save show at once. A failure is reported and retried later.
    pub fn sidecar_saved(
        &mut self,
        seq: u64,
        job: &SaveJob,
        result: std::io::Result<Saved>,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        match self.sidecar.finish_save(job, result) {
            Ok(true) => effects.extend(self.after_reload()),
            Ok(false) => {}
            Err(err) => self.set_message(
                format!("cannot save the state file: {}", one_line(&err.to_string())),
                Severity::Error,
            ),
        }
        effects.extend(self.sidecar_job_done(seq));
        effects
    }

    /// Takes back a finished check: another tower's changes are merged
    /// under this instance's unsaved ones (see [`Sidecar::apply_reload`]).
    pub fn sidecar_checked(&mut self, seq: u64, result: std::io::Result<Reloaded>) -> Vec<Effect> {
        let mut effects = Vec::new();
        match result {
            Ok(reloaded) => {
                self.check_error = None;
                if self.sidecar.apply_reload(reloaded) {
                    effects.extend(self.after_reload());
                }
            }
            Err(err) => {
                self.check_error = Some(format!(
                    "cannot read the state file for other towers' changes: {}",
                    one_line(&err.to_string())
                ));
            }
        }
        effects.extend(self.sidecar_job_done(seq));
        effects
    }

    /// Owners may have changed: merge again with the new sidecar.
    fn after_reload(&mut self) -> Vec<Effect> {
        if self.polls.iter().all(|p| p.rows.is_none()) {
            return Vec::new();
        }
        let mut effects = Vec::new();
        if self.rebuild(None).0 {
            effects.push(Effect::SaveSidecar);
        }
        effects.extend(self.logs_follow(false));
        effects
    }

    /// A sidecar job reported back: the next queued one, and an attach
    /// waiting for it.
    fn sidecar_job_done(&mut self, seq: u64) -> Vec<Effect> {
        if self.sidecar_io.busy == Some(seq) {
            self.sidecar_io.busy = None;
        }
        let mut effects = Vec::new();
        if self.sidecar_io.save_queued {
            effects.push(Effect::SaveSidecar);
        } else if self.sidecar_io.check_queued {
            effects.push(Effect::CheckSidecar);
        }
        if let Some(p) = self.pending_attach.as_mut()
            && seq >= p.sidecar_from
        {
            p.sidecar_done = true;
        }
        effects.extend(self.attach_progress(Instant::now()));
        effects
    }

    // ---- config.toml: reload, save, editor (doc/0022) ----------------------

    /// Applies a new config to the running tower (doc/0022): the style and
    /// theme redraw at once; the dialog defaults, project roots and extras
    /// (rescanned when the dialog next opens), the hand-off prompt and
    /// guard apply from their next use; a changed poll interval gives
    /// [`Effect::SetPollInterval`], a changed logs-follow interval
    /// [`Effect::SetLogsFollow`]. Accounts are not applied live: while
    /// the new config's accounts differ from tower's, tower keeps its own
    /// (and its `default_account` when the new one names none of them) and
    /// the status line shows [`RESTART_NOTE`].
    pub fn apply_config(&mut self, new: Config) -> Vec<Effect> {
        let mut live = new;
        let accounts_changed = live.accounts != self.config.accounts;
        if accounts_changed {
            live.accounts = self.config.accounts.clone();
            if live.account(&live.default_account).is_none() {
                live.default_account = self.config.default_account.clone();
            }
        }
        self.config_io.restart_note = accounts_changed.then_some(RESTART_NOTE);
        let mut effects = Vec::new();
        if live.poll_interval_secs != self.config.poll_interval_secs {
            effects.push(Effect::SetPollInterval(live.poll_interval()));
        }
        if live.logs_follow_secs != self.config.logs_follow_secs {
            effects.push(Effect::SetLogsFollow(live.logs_follow()));
        }
        // Turned off: the values go; turned on again, probes start at once
        // (doc/0043).
        if self.config.usage_show && !live.usage_show {
            self.usage.reset();
        }
        // `--solo` is the workspace's pane whatever the file says (doc/0053).
        self.style = if self.solo() {
            UiStyle::Workspace
        } else {
            live.ui_style
        };
        self.set_theme(live.ui_theme);
        self.color_depth = live.ui_color_depth;
        self.config = live;
        // An open Settings window keeps its preview over the new look
        // (doc/0024).
        if let Some(window) = self.settings.as_mut() {
            window.base = (self.style, self.theme, self.color_depth);
        }
        self.sync_settings_preview();
        effects
    }

    /// The note shown while the config file's accounts differ from the
    /// running ones ([`RESTART_NOTE`]).
    pub fn restart_note(&self) -> Option<&'static str> {
        self.config_io.restart_note
    }

    /// Why the last reload of `config.toml` was refused, until one works.
    pub fn config_error(&self) -> Option<&str> {
        self.config_io.error.as_deref()
    }

    /// The check to run for [`Effect::CheckConfig`]; `None` while one runs
    /// or when the runtime has not said where the config is.
    pub fn start_config_check(&mut self) -> Option<ConfigCheckJob> {
        let path = self.config_source.as_ref()?.path.clone();
        if self.config_io.busy {
            return None;
        }
        self.config_io.busy = true;
        Some(ConfigCheckJob {
            epoch: self.config_io.epoch,
            check: ConfigCheck {
                path,
                home: self.home.clone(),
                known: self.config_io.stamp,
            },
        })
    }

    /// Takes back a finished check: a changed file is applied
    /// ([`App::config_reloaded`]). A check older than the last save or
    /// editor run is dropped.
    pub fn config_checked(&mut self, epoch: u64, found: Option<ConfigSnapshot>) -> Vec<Effect> {
        self.config_io.busy = false;
        match found {
            Some(snapshot) if epoch == self.config_io.epoch => self.config_reloaded(snapshot),
            _ => Vec::new(),
        }
    }

    /// Takes in the config file as read: a valid one is applied
    /// ([`App::apply_config`]) and said in the status line when anything
    /// changed; an invalid one keeps the current config and shows the
    /// error until the file is fixed.
    pub fn config_reloaded(&mut self, snapshot: ConfigSnapshot) -> Vec<Effect> {
        let (effects, changed) = self.take_in_config(snapshot);
        if changed {
            let file = self.config_file_shown();
            match self.config_io.restart_note {
                Some(note) => {
                    self.set_message(format!("reloaded {file}; {note}"), Severity::Warning)
                }
                None => self.set_message(
                    format!("reloaded {file}; the new settings apply now"),
                    Severity::Info,
                ),
            }
        }
        effects
    }

    /// Records the version read and applies it. Returns the effects and
    /// whether the running config or the restart note changed. A refused
    /// reload sets the error and its message.
    fn take_in_config(&mut self, snapshot: ConfigSnapshot) -> (Vec<Effect>, bool) {
        self.config_io.stamp = snapshot.stamp;
        match snapshot.result {
            Ok(config) => {
                self.config_io.error = None;
                self.set_config_found(snapshot.found);
                let before = (self.config.clone(), self.config_io.restart_note);
                let effects = self.apply_config(config);
                let changed = before != (self.config.clone(), self.config_io.restart_note);
                (effects, changed)
            }
            Err(err) => {
                let text = format!(
                    "config not reloaded: {}; keeping the current settings",
                    one_line(&err.to_string())
                );
                self.config_io.error = Some(text.clone());
                self.set_message(text, Severity::Error);
                (Vec::new(), false)
            }
        }
    }

    /// The config file as shown (`~/…`), or `config.toml`.
    fn config_file_shown(&self) -> String {
        self.config_source
            .as_ref()
            .map_or_else(|| "config.toml".to_owned(), |s| s.shown(Some(&self.home)))
    }

    /// Takes back a finished save of the Settings window
    /// ([`Effect::SaveConfig`]): a written file is applied at once like a
    /// reload ([`App::apply_config`]) and becomes the known version, so the
    /// reload check does not read it again; the status line says what was
    /// written. A conflict sets no message (the window asks). The result
    /// is kept for the window: [`App::take_config_save_result`].
    pub fn config_saved(&mut self, result: Result<SaveOutcome, SaveError>) -> Vec<Effect> {
        let mut effects = Vec::new();
        match &result {
            Ok(outcome) if !outcome.written.is_empty() => {
                self.config_io.epoch += 1;
                self.config_io.stamp = outcome.stamp;
                self.config_io.error = None;
                self.set_config_found(true);
                effects = self.apply_config(outcome.config.clone());
                let file = paths::shorten_home(&outcome.path.to_string_lossy(), &self.home);
                let mut text = if outcome.created {
                    format!("created {file}")
                } else {
                    format!("saved {file}; comments and formatting kept")
                };
                if let Some(bak) = &outcome.backup {
                    let bak = paths::shorten_home(&bak.to_string_lossy(), &self.home);
                    text.push_str(&format!("; the previous file is in {bak} (once)"));
                }
                match self.config_io.restart_note {
                    Some(note) => {
                        text.push_str(&format!("; {note}"));
                        self.set_message(text, Severity::Warning);
                    }
                    None => {
                        text.push_str("; applied now");
                        self.set_message(text, Severity::Info);
                    }
                }
            }
            Ok(_) => self.set_message("nothing to save", Severity::Info),
            Err(SaveError::Conflict(_)) => {}
            Err(err) => self.set_message(
                format!("not saved: {}", one_line(&err.to_string())),
                Severity::Error,
            ),
        }
        self.config_io.saved = Some(result);
        // The open Settings window takes the result: its confirmation
        // line, a conflict question, or what follows the save (doc/0024).
        if self.settings.is_some()
            && let Some(result) = self.config_io.saved.take()
            && let Some(window) = self.settings.as_mut()
        {
            let action = window.save_finished(result);
            effects.extend(self.settings_action(action));
            self.sync_settings_preview();
        }
        effects
    }

    /// The last finished config save, once ([`App::config_saved`]); the
    /// Settings window takes it to update its session
    /// ([`config_edit::EditSession::finish_save`]) or to ask about a
    /// conflict.
    pub fn take_config_save_result(&mut self) -> Option<Result<SaveOutcome, SaveError>> {
        self.config_io.saved.take()
    }

    /// [`Effect::EditConfig`] for the config file, or a message when the
    /// runtime has not said where it is.
    pub fn edit_config(&mut self) -> Vec<Effect> {
        match &self.config_source {
            Some(source) => vec![Effect::EditConfig(source.path.clone())],
            None => {
                self.set_message("no config file is known", Severity::Error);
                Vec::new()
            }
        }
    }

    /// The editor of [`Effect::EditConfig`] exited: the file read back is
    /// applied like a reload, or the error (an invalid file keeps the
    /// current config) or the editor's failure is shown.
    pub fn config_editor_finished(
        &mut self,
        result: Result<ConfigSnapshot, String>,
    ) -> Vec<Effect> {
        self.config_io.epoch += 1;
        let reopen = std::mem::take(&mut self.reopen_settings);
        match result {
            Ok(snapshot) => {
                let ok = snapshot.result.is_ok();
                let (effects, changed) = self.take_in_config(snapshot);
                if ok {
                    let file = self.config_file_shown();
                    let text = match (changed, self.config_io.restart_note) {
                        (_, Some(note)) => format!("reloaded {file}; {note}"),
                        (true, None) => format!("reloaded {file}; the new settings apply now"),
                        (false, None) => format!("{file}: no setting changed"),
                    };
                    let severity = if self.config_io.restart_note.is_some() {
                        Severity::Warning
                    } else {
                        Severity::Info
                    };
                    self.set_message(text, severity);
                }
                let mut effects = effects;
                // Back to the Settings window the editor was opened from,
                // when the file is valid.
                if ok
                    && reopen
                    && let Some(source) = &self.config_source
                {
                    effects.push(Effect::OpenSettings(source.path.clone()));
                }
                effects
            }
            Err(err) => {
                self.set_message(err, Severity::Error);
                Vec::new()
            }
        }
    }

    // ---- the Settings window (doc/0024) -----------------------------------

    /// `c`: [`Effect::OpenSettings`] for the config file, or a message
    /// when the runtime has not said where it is.
    fn request_settings(&mut self) -> Vec<Effect> {
        match &self.config_source {
            Some(source) => vec![Effect::OpenSettings(source.path.clone())],
            None => {
                self.set_message("no config file is known", Severity::Error);
                Vec::new()
            }
        }
    }

    /// Opens the Settings window over the file as read
    /// ([`Effect::OpenSettings`]). A file that does not parse is not
    /// opened: the status line says why. Nothing opens over another
    /// window.
    pub fn settings_opened(&mut self, result: Result<EditSession, ConfigError>) -> Vec<Effect> {
        if self.window_open() {
            return Vec::new();
        }
        match result {
            Ok(session) => {
                let shown = paths::shorten_home(&session.path().to_string_lossy(), &self.home);
                self.settings = Some(SettingsWindow::new(
                    session,
                    shown,
                    (self.style, self.theme, self.color_depth),
                    &self.home,
                ));
            }
            Err(err) => self.set_message(
                format!(
                    "settings not opened: {}; fix the file in an editor",
                    one_line(&err.to_string())
                ),
                Severity::Error,
            ),
        }
        Vec::new()
    }

    /// The Settings window, when open.
    pub fn settings(&self) -> Option<&SettingsWindow> {
        self.settings.as_ref()
    }

    /// A key for the Settings window.
    fn settings_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(window) = self.settings.as_mut() else {
            return Vec::new();
        };
        let action = window.handle_key(key);
        let mut effects = self.settings_action(action);
        self.sync_settings_preview();
        effects.extend(self.folder_job());
        effects
    }

    /// Carries out what the Settings window asked for.
    fn settings_action(&mut self, action: SettingsAction) -> Vec<Effect> {
        match action {
            SettingsAction::None => Vec::new(),
            SettingsAction::Close => {
                self.close_settings();
                Vec::new()
            }
            SettingsAction::Save { force } => match &self.settings {
                Some(window) => vec![Effect::SaveConfig(window.session.save_job(force))],
                None => Vec::new(),
            },
            SettingsAction::Edit => {
                self.close_settings();
                let effects = self.edit_config();
                self.reopen_settings = !effects.is_empty();
                effects
            }
            SettingsAction::Quit => vec![Effect::Quit],
        }
    }

    /// Closes the Settings window; a preview reverts to the running style,
    /// theme and colour depth.
    fn close_settings(&mut self) {
        if let Some(window) = self.settings.take() {
            if let Some(note) = window.welcome_closing_note() {
                self.set_message(note, Severity::Warning);
            }
            self.style = window.base.0;
            self.set_theme(window.base.1);
            self.color_depth = window.base.2;
        }
    }

    /// Draws with the Settings window's preview of the style, theme and
    /// colour depth, over the running ones (doc/0024, doc/0038).
    fn sync_settings_preview(&mut self) {
        let Some(window) = &self.settings else {
            return;
        };
        let (style, theme, depth) = window.preview();
        let base = window.base;
        self.style = style.unwrap_or(base.0);
        self.set_theme(theme.unwrap_or(base.1));
        self.color_depth = depth.unwrap_or(base.2);
    }

    /// The list editor's next folder job, if any ([`Effect::CheckFolders`]).
    fn folder_job(&mut self) -> Vec<Effect> {
        let home = self.home.clone();
        self.settings
            .as_mut()
            .and_then(|w| w.take_folder_job(&home))
            .map(Effect::CheckFolders)
            .into_iter()
            .collect()
    }

    /// Takes back a finished [`Effect::CheckFolders`]; the next one starts
    /// when more is wanted.
    pub fn folders_checked(&mut self, result: FolderResult) -> Vec<Effect> {
        match self.settings.as_mut() {
            Some(window) => {
                window.folders_checked(result);
                self.folder_job()
            }
            None => Vec::new(),
        }
    }

    // ---- the welcome window (doc/0048) ------------------------------------

    /// Opens the welcome window at the start: the Settings window with its
    /// steps on top, over the config file. A terminal of `size` below
    /// [`welcome::MIN_SIZE`] gets a plain notice instead and nothing is
    /// written. The effects ask for Claude Code's version and look at the
    /// suggested folders on worker threads.
    pub fn open_welcome(&mut self, origin: Origin, size: (u16, u16)) -> Vec<Effect> {
        let Some(source) = self.config_source.clone() else {
            return Vec::new();
        };
        if size.0 < welcome::MIN_SIZE.0 || size.1 < welcome::MIN_SIZE.1 {
            self.set_message(welcome::too_small_note(source.found), Severity::Warning);
            return Vec::new();
        }
        let session = match EditSession::open(&source.path, &self.home) {
            Ok(session) => session,
            Err(err) => {
                self.set_message(
                    format!("settings not opened: {}", one_line(&err.to_string())),
                    Severity::Error,
                );
                return Vec::new();
            }
        };
        let shown = paths::shorten_home(&session.path().to_string_lossy(), &self.home);
        self.settings = Some(SettingsWindow::welcome(
            session,
            shown,
            (self.style, self.theme, self.color_depth),
            &self.home,
            origin,
        ));
        self.sync_settings_preview();
        let account = self
            .config
            .account(&self.config.default_account)
            .or(self.config.accounts.first())
            .cloned();
        let mut effects: Vec<Effect> = account.map(Effect::ProbeClaude).into_iter().collect();
        effects.extend(self.folder_job());
        effects
    }

    /// Takes back what `--version` said ([`Effect::ProbeClaude`]).
    pub fn claude_version_found(&mut self, result: Result<String, String>) {
        if let Some(welcome) = self.settings.as_mut().and_then(|w| w.welcome.as_mut()) {
            welcome.claude = match result {
                Ok(version) => ClaudeProbe::Found(version),
                Err(why) => ClaudeProbe::Failed(why),
            };
        }
    }

    /// The renderer's size of the window (doc/0048): below
    /// [`welcome::MIN_SIZE`] it shows a plain notice until the terminal grows.
    pub fn welcome_sized(&mut self, width: u16, height: u16) {
        if let Some(welcome) = self.settings.as_mut().and_then(|w| w.welcome.as_mut()) {
            welcome.too_small = width < welcome::MIN_SIZE.0 || height < welcome::MIN_SIZE.1;
        }
    }

    // ---- the project scan (doc/0008) --------------------------------------

    /// Opens the new-session dialog with an empty project list ("scanning
    /// projects…") and returns the scan to run on a worker thread.
    pub fn begin_project_scan(&mut self) -> ProjectScan {
        self.open_dialog(ProjectList::default());
        if let Some(d) = self.dialog.as_mut() {
            d.scanning = true;
        }
        self.next_scan()
    }

    /// A new project scan; only the latest one's result is used.
    fn next_scan(&mut self) -> ProjectScan {
        self.scan += 1;
        ProjectScan {
            id: self.scan,
            roots: self.config.project_roots.clone(),
            extras: self.config.extra_projects.clone(),
            recent: self.sidecar.recent_projects.clone(),
            home: self.home.clone(),
        }
    }

    /// Fills the list of the dialog or the resume window with the result
    /// of scan `id`; a result for a window that was closed meanwhile is
    /// dropped.
    pub fn projects_found(&mut self, id: u64, list: ProjectList) {
        if id != self.scan {
            return;
        }
        if let Some(d) = self.dialog.as_mut()
            && d.scanning
        {
            d.set_projects(list);
        } else if let Some(r) = self.resume.as_mut()
            && r.scanning
        {
            r.set_projects(list);
        }
    }

    // ---- resuming a past conversation (doc/0019) --------------------------

    /// `R`: opens the resume window. The account is the selected row's
    /// owner when it is known, else `default_account`; the folder is the
    /// selected row's `cwd` (or the project containing it) once the project
    /// scan arrives, else the most recently used project.
    fn open_resume(&mut self) -> Vec<Effect> {
        let (account, preferred) = match self.selected_session() {
            Some(m) => (
                m.owner
                    .account()
                    .map_or_else(|| self.config.default_account.clone(), str::to_owned),
                (!m.session.cwd.is_empty())
                    .then(|| paths::expand_tilde(&m.session.cwd, &self.home)),
            ),
            None => (self.config.default_account.clone(), None),
        };
        self.resume = Some(ResumeWindow::new(&self.config, &account, preferred));
        vec![Effect::ScanProjects(self.next_scan())]
    }

    fn resume_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(window) = self.resume.as_mut() else {
            return Vec::new();
        };
        match window.handle_key(key) {
            ResumeAction::None => Vec::new(),
            ResumeAction::Quit => vec![Effect::Quit],
            ResumeAction::Cancel => {
                self.resume = None;
                Vec::new()
            }
            ResumeAction::Confirm => {
                let account = window.selected_account(&self.config.accounts).cloned();
                let folder = window.selected_project().map(|p| p.path.clone());
                let (Some(account), Some(folder)) = (account, folder) else {
                    return Vec::new();
                };
                self.resume = None;
                let settings = self.claude_settings();
                vec![Effect::ResumePast(ResumeRequest {
                    account,
                    folder,
                    settings,
                })]
            }
        }
    }

    /// Reports how the picker of past conversations ended and polls at
    /// once: a conversation the user moved to the background shows up as a
    /// normal background row, its owner detected through `/proc` as usual
    /// (doc/0019).
    pub fn resume_finished(&mut self, outcome: ResumeOutcome) -> Vec<Effect> {
        if let Some(err) = &outcome.settings_error {
            self.add_warning(subagents::no_hooks_warning(err));
        }
        let who = format!(
            "claude --resume in {} ({})",
            outcome.folder, outcome.account
        );
        match outcome.result {
            Ok(Some(0)) => self.set_message(
                format!(
                    "back from {who}; a conversation moved to the background appears in the list"
                ),
                Severity::Info,
            ),
            Ok(Some(code)) => {
                self.set_message(format!("{who} exited with code {code}"), Severity::Error)
            }
            Ok(None) => self.set_message(format!("{who} was ended by a signal"), Severity::Error),
            Err(err) => self.set_message(
                format!("cannot run {who}: {}", one_line(&err)),
                Severity::Error,
            ),
        }
        vec![Effect::PollNow]
    }

    /// Working and blocked sessions ask first; others stop directly
    /// (doc/0009). `confirm` is `None` when the row is no longer listed.
    fn stop_or_confirm(&mut self, action: SessionAction, confirm: Option<bool>) -> Vec<Effect> {
        if confirm.unwrap_or(true) {
            let detail = self
                .sessions
                .iter()
                .find(|m| m.session.id.as_deref() == Some(action.id.as_str()))
                .map(|m| groups::detail(&m.session))
                .unwrap_or_else(|| "active".to_owned());
            self.overlay = Overlay::Confirm(Confirm::Stop { action, detail });
            return Vec::new();
        }
        self.run_stop(action)
    }

    fn confirm_remove(&mut self, action: SessionAction) {
        self.overlay = Overlay::Confirm(Confirm::Remove { action });
    }

    fn run_stop(&mut self, action: SessionAction) -> Vec<Effect> {
        self.set_message(format!("stopping {}…", action.name), Severity::Info);
        vec![Effect::Stop(action)]
    }

    fn run_remove(&mut self, action: SessionAction) -> Vec<Effect> {
        self.set_message(format!("removing {}…", action.name), Severity::Info);
        let fallback = self.remove_fallback(&action);
        vec![Effect::Remove(RemoveJob { action, fallback })]
    }

    /// Which other accounts' commands may retry the remove of `action` if
    /// the owner's background service does not answer (doc/0034): none for
    /// a row with a live process or no longer listed; otherwise the
    /// accounts the hand-off guard allows for this owner (doc/0018).
    fn remove_fallback(&self, action: &SessionAction) -> Fallback {
        let live = self
            .sessions
            .iter()
            .find(|m| m.session.id.as_deref() == Some(action.id.as_str()))
            .map(|m| m.session.has_live_process());
        if live != Some(false) {
            return Fallback::Final;
        }
        match handoff::targets(&self.config, Some(&action.account), &action.name) {
            Err(_) => Fallback::Guarded,
            Ok(names) => {
                let others: Vec<Account> = names
                    .iter()
                    .filter_map(|n| self.config.account(n).cloned())
                    .collect();
                if others.is_empty() {
                    Fallback::NoOthers
                } else {
                    Fallback::Others(others)
                }
            }
        }
    }

    /// The text of a running hand-off, if any (doc/0004).
    pub fn handoff_progress(&self) -> Option<&str> {
        self.handoff.as_ref().map(|h| h.text.as_str())
    }

    /// Whether `s` is the session of the running hand-off, by `sessionId`
    /// or short id. Its row actions are refused until the hand-off reports
    /// back (doc/0004).
    fn handing_off(&self, s: &Session) -> bool {
        self.handoff.as_ref().is_some_and(|h| {
            s.session_id.as_deref() == Some(h.session_id.as_str())
                || s.id.as_deref() == Some(h.id.as_str())
        })
    }

    /// `a` on the selected row (doc/0004): background rows with a short id
    /// and a `sessionId` only. With one candidate account the hand-off is
    /// planned right away, with more the target picker opens.
    fn request_handoff(&mut self) -> Vec<Effect> {
        if let Some(running) = &self.handoff {
            let text = format!(
                "a hand-off is already running ({}); wait until it finishes",
                running.name
            );
            self.set_message(text, Severity::Info);
            return Vec::new();
        }
        let Some(m) = self.selected_session() else {
            return Vec::new();
        };
        let name = m.session.display_name();
        if m.session.is_interactive() {
            self.set_message(interactive_hint(&name), Severity::Info);
            return Vec::new();
        }
        if self.renaming_row(&m.session) {
            self.set_message(
                format!("{name} is being renamed; wait until it finishes"),
                Severity::Info,
            );
            return Vec::new();
        }
        if self.replying_row(&m.session) {
            self.set_message(reply_running_text(&name), Severity::Info);
            return Vec::new();
        }
        if self.restarting_row(&m.session) {
            self.set_message(restart_running_text(&name), Severity::Info);
            return Vec::new();
        }
        if m.session.id.is_none() {
            self.set_message(
                format!("{name} has no short id; tower cannot hand it off"),
                Severity::Info,
            );
            return Vec::new();
        }
        let Some(key) = m.session.session_id.clone() else {
            self.set_message(
                format!("{name} has no sessionId; it cannot be resumed under another account"),
                Severity::Info,
            );
            return Vec::new();
        };
        if self.config.accounts.len() < 2 {
            self.set_message(
                "only one account is configured; a hand-off needs a second account in config.toml",
                Severity::Info,
            );
            return Vec::new();
        }
        let owner = m.owner.account().map(str::to_owned);
        let owner_account = owner.as_deref().and_then(|a| self.config.account(a));
        let targets = match handoff::targets(&self.config, owner_account, &name) {
            Ok(targets) => targets,
            Err(refusal) => {
                self.set_message(refusal, Severity::Warning);
                return Vec::new();
            }
        };
        match targets.as_slice() {
            [] => Vec::new(),
            [only] => {
                let only = only.clone();
                self.plan_handoff(&key, &only)
            }
            _ => {
                self.overlay = Overlay::Target(TargetPicker {
                    key,
                    name,
                    owner,
                    targets,
                    selected: 0,
                });
                Vec::new()
            }
        }
    }

    /// The hand-off of the session with `sessionId` `key` to `target`, from
    /// the current row: checked against the account groups again, then
    /// always confirmed first (doc/0004).
    fn plan_handoff(&mut self, key: &str, target: &str) -> Vec<Effect> {
        let Some(m) = self
            .sessions
            .iter()
            .find(|m| m.session.session_id.as_deref() == Some(key))
        else {
            self.set_message("session no longer listed", Severity::Info);
            return Vec::new();
        };
        let Some(target) = self.config.account(target).cloned() else {
            self.set_message(
                format!("account `{target}` is not configured"),
                Severity::Error,
            );
            return Vec::new();
        };
        let s = &m.session;
        let owner = m
            .owner
            .account()
            .and_then(|a| self.config.account(a))
            .cloned();
        if let Err(refusal) =
            handoff::check_target(&self.config, owner.as_ref(), &target, &s.display_name())
        {
            self.set_message(refusal, Severity::Warning);
            return Vec::new();
        }
        let request = HandoffRequest {
            id: s.id.clone().unwrap_or_default(),
            session_id: key.to_owned(),
            name: s.display_name(),
            cwd: paths::expand_tilde(&s.cwd, &self.home),
            owner,
            target,
            live: s.has_live_process(),
            prompt: self.config.handoff_prompt.clone(),
        };
        let interrupts = request.live && stop_needs_confirmation(s);
        let detail = groups::detail(s);
        let job = HandoffJob {
            request,
            after_trust: false,
            recorded: self.sidecar.base_owner(key),
        };
        self.overlay = Overlay::Confirm(Confirm::Handoff {
            job: Box::new(job),
            detail,
            interrupts,
        });
        Vec::new()
    }

    fn start_handoff(&mut self, job: HandoffJob) -> Vec<Effect> {
        let r = &job.request;
        self.handoff = Some(HandoffProgress {
            name: r.name.clone(),
            id: r.id.clone(),
            session_id: r.session_id.clone(),
            text: format!("hand-off: {} — {}…", r.name, r.plan()),
        });
        vec![Effect::Handoff(job)]
    }

    fn target_key(&mut self, key: KeyEvent, mut picker: TargetPicker) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let n = picker.targets.len();
        match key.code {
            KeyCode::Char('c') if ctrl => return vec![Effect::Quit],
            _ if ctrl => {}
            KeyCode::Esc | KeyCode::Char('q') => {
                self.overlay = Overlay::None;
                self.set_message("hand-off cancelled", Severity::Info);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = picker.selected.saturating_sub(1);
                self.overlay = Overlay::Target(picker);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(n.saturating_sub(1));
                self.overlay = Overlay::Target(picker);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                picker.selected = 0;
                self.overlay = Overlay::Target(picker);
            }
            KeyCode::End | KeyCode::Char('G') => {
                picker.selected = n.saturating_sub(1);
                self.overlay = Overlay::Target(picker);
            }
            KeyCode::Enter => {
                self.overlay = Overlay::None;
                let Some(target) = picker.targets.get(picker.selected).cloned() else {
                    return Vec::new();
                };
                return self.plan_handoff(&picker.key, &target);
            }
            _ => {}
        }
        Vec::new()
    }

    fn untrusted_key(&mut self, key: KeyEvent, untrusted: UntrustedHandoff) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c' | 'C') if ctrl => vec![Effect::Quit],
            KeyCode::Char('t' | 'T') if ctrl => {
                self.overlay = Overlay::None;
                vec![Effect::HandoffTrust(untrusted.job)]
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') if !ctrl => {
                self.overlay = Overlay::None;
                self.set_message(
                    format!(
                        "hand-off cancelled; {} stays stopped",
                        untrusted.job.request.name
                    ),
                    Severity::Info,
                );
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// A step of the running hand-off has started (doc/0004).
    pub fn handoff_step(&mut self, step: Step) {
        let Some(h) = self.handoff.as_mut() else {
            return;
        };
        h.text = match step {
            Step::Stopping { account } => {
                format!("hand-off: stopping {} under {account}…", h.name)
            }
            Step::WaitingForStop => format!("hand-off: waiting for {} to stop…", h.name),
            Step::Resuming { account } => {
                format!("hand-off: continuing {} under {account}…", h.name)
            }
        };
    }

    /// Reports a finished hand-off (doc/0004). On success the target is
    /// recorded in the sidecar (`account_source: handoff`): for the session
    /// itself when it continued, for the copy (by its short id until the
    /// next poll shows its `sessionId`) when Claude Code started one; the
    /// original's entry is then left as it was. `Workspace not trusted`
    /// offers the trust flow; every outcome polls.
    pub fn handoff_finished(
        &mut self,
        job: HandoffJob,
        result: Result<Resumed, HandoffError>,
    ) -> Vec<Effect> {
        self.handoff = None;
        // Nothing runs any more, so the quit question no longer applies.
        self.quit_prompt = None;
        let r = &job.request;
        let target = r.target.name.clone();
        let mut effects = Vec::new();
        match result {
            Ok(resumed) => {
                if handoff::record(&mut self.sidecar, r, &resumed) {
                    effects.push(Effect::SaveSidecar);
                }
                match &resumed.outcome {
                    Outcome::Continued => {
                        for m in &mut self.sessions {
                            if m.session.session_id.as_deref() == Some(r.session_id.as_str()) {
                                m.owner = Ownership::Known {
                                    account: target.clone(),
                                    source: AccountSource::Handoff,
                                };
                            }
                        }
                        if r.prompt_arg().is_none() {
                            // No prompt by choice (doc/0033): the session
                            // waits under the target and starts no turn.
                            self.set_message(
                                format!(
                                    "continued {} under {target} · waiting for your prompt",
                                    r.name
                                ),
                                Severity::Info,
                            );
                        } else if resumed.idle {
                            self.set_message(
                                format!(
                                    "continued {} under {target}, but it woke idle; attach and \
                                     send a prompt",
                                    r.name
                                ),
                                Severity::Warning,
                            );
                        } else {
                            self.set_message(
                                format!("continued {} under {target}", r.name),
                                Severity::Info,
                            );
                        }
                    }
                    Outcome::Copied { new_id } => {
                        let note = resumed
                            .notes
                            .first()
                            .map(|n| format!(" ({})", one_line(n)))
                            .unwrap_or_default();
                        self.set_message(
                            format!(
                                "--resume started a copy {new_id} of {} under {target} instead \
                                 of continuing {}; the original was left as it was{note}",
                                r.name, r.id
                            ),
                            Severity::Warning,
                        );
                    }
                }
            }
            Err(HandoffError::Untrusted { message, .. }) => {
                let mut message = message;
                if job.after_trust {
                    message.push_str(&format!(
                        "\n(still not trusted after running {} there)",
                        r.target.command
                    ));
                }
                self.set_message(
                    format!(
                        "{target} has not trusted {}'s folder; Ctrl+T to trust it and retry",
                        r.name
                    ),
                    Severity::Warning,
                );
                self.open_untrusted(job.clone(), message);
            }
            Err(HandoffError::OwnerChanged { account, stopped }) => {
                let what = if stopped {
                    "it was stopped and not continued"
                } else {
                    "nothing was run"
                };
                self.set_message(
                    format!(
                        "another tower recorded {} under {account} meanwhile; {what} — check \
                         the row and retry",
                        r.name
                    ),
                    Severity::Warning,
                );
                // Take in the other tower's record now.
                effects.push(Effect::CheckSidecar);
            }
            Err(err) => {
                let text = match &err {
                    HandoffError::ResumeCli(_)
                    | HandoffError::Failed { .. }
                    | HandoffError::Unparsed { .. } => format!(
                        "cannot continue {} under {target}: {}; it was not continued",
                        r.name,
                        one_line(&err.to_string())
                    ),
                    _ => format!(
                        "hand-off of {} to {target} failed: {}",
                        r.name,
                        one_line(&err.to_string())
                    ),
                };
                self.set_message(text, Severity::Error);
            }
        }
        effects.push(Effect::PollNow);
        effects.extend(self.logs_follow(false));
        effects
    }

    /// Reports the end of the trust flow of a hand-off (doc/0004,
    /// doc/0008): the interactive target command exited, so the hand-off is
    /// retried once, without stopping again. When it could not run at all
    /// the trust window shows why and nothing is retried.
    pub fn handoff_trust_finished(
        &mut self,
        job: HandoffJob,
        result: Result<Option<i32>, String>,
    ) -> Vec<Effect> {
        match result {
            Ok(_) => self.start_handoff(HandoffJob {
                request: job.request.after_stop(),
                after_trust: true,
                recorded: job.recorded,
            }),
            Err(err) => {
                self.open_untrusted(job, err);
                Vec::new()
            }
        }
    }

    /// What the logs panel should show for the selected row: a fetchable
    /// target, or a note (doc/0009).
    fn logs_wanted(&self) -> (String, Result<LogsTarget, String>) {
        let Some(m) = self.selected_session() else {
            return (String::new(), Err("no session selected".to_owned()));
        };
        let title = format!("{} ({})", m.session.display_name(), m.owner.label());
        let s = &m.session;
        if s.is_interactive() {
            return (title, Err(NOTE_INTERACTIVE.to_owned()));
        }
        let Some(id) = s.id.clone() else {
            return (title, Err("this row has no short id — no logs".to_owned()));
        };
        if !s.has_live_process() {
            return (title, Err(NOTE_STOPPED.to_owned()));
        }
        match &m.owner {
            Ownership::Unknown { .. } => (title, Err(NOTE_UNKNOWN_OWNER.to_owned())),
            Ownership::Known { account, .. } => match self.config.account(account) {
                Some(account) => (
                    title,
                    Ok(LogsTarget {
                        account: account.clone(),
                        id,
                    }),
                ),
                None => (title, Err(format!("account `{account}` is not configured"))),
            },
        }
    }

    /// What the logs job needs to read the real terminal size of
    /// `target`'s session (doc/0025): the row's live `pid` and the start
    /// ticks the pid-reuse guard remembered when it accepted that process
    /// (doc/0017). `None` when the row is gone, has no `pid`, is not owned
    /// by the target's account, or the guard has not accepted its process;
    /// the replay then infers the size. The job re-reads the ticks, so a
    /// pid reused meanwhile gives no size either.
    pub fn logs_probe(&self, target: &LogsTarget) -> Option<TtyProbe> {
        let m = self.row_of(target)?;
        let pid = m.session.pid?;
        let start_ticks = self.known.get(m.session.key()?, pid)?;
        Some(TtyProbe { pid, start_ticks })
    }

    /// The sessions the log follower keeps a stream for (doc/0030): every
    /// live background row with a short id whose owning account is known
    /// and configured, the logs panel's row first, then the working ones
    /// ([`is_working`]), then the rest in list order; at most
    /// [`MAX_STREAMS`].
    pub fn follow_plan(&self) -> Vec<FollowSpec> {
        let panel = self.logs.as_ref().and_then(|p| p.target.as_ref());
        let mut specs: Vec<(u8, FollowSpec)> = self
            .sessions
            .iter()
            .filter_map(|m| {
                let target = self.follow_target(m)?;
                let rank = if panel == Some(&target) {
                    0
                } else if is_working(&m.session) {
                    1
                } else {
                    2
                };
                Some((rank, self.spec_for(m, target)))
            })
            .collect();
        specs.sort_by_key(|(rank, _)| *rank);
        specs
            .into_iter()
            .map(|(_, spec)| spec)
            .take(MAX_STREAMS)
            .collect()
    }

    /// What the log follower needs to fetch `target`'s session: its pid,
    /// the size probe ([`App::logs_probe`]) and whether it works. A target
    /// without a listed row gets neither pid nor probe.
    pub fn follow_spec(&self, target: &LogsTarget) -> FollowSpec {
        match self.row_of(target) {
            Some(m) => self.spec_for(m, target.clone()),
            None => FollowSpec {
                target: target.clone(),
                pid: None,
                probe: None,
                working: false,
            },
        }
    }

    fn spec_for(&self, m: &MergedSession, target: LogsTarget) -> FollowSpec {
        FollowSpec {
            pid: m.session.pid,
            probe: self.logs_probe(&target),
            working: is_working(&m.session),
            target,
        }
    }

    /// The row `target` names: its short id, owned by its account.
    fn row_of(&self, target: &LogsTarget) -> Option<&MergedSession> {
        self.sessions.iter().find(|m| {
            m.session.id.as_deref() == Some(target.id.as_str())
                && m.owner.account() == Some(target.account.name.as_str())
        })
    }

    /// The logs target of a live background row whose owner is known and
    /// configured (doc/0003, doc/0009).
    fn follow_target(&self, m: &MergedSession) -> Option<LogsTarget> {
        let s = &m.session;
        if s.is_interactive() || !s.has_live_process() {
            return None;
        }
        let id = s.id.clone()?;
        let account = self.config.account(m.owner.account()?)?;
        Some(LogsTarget {
            account: account.clone(),
            id,
        })
    }

    /// Points the open logs panel at the selected row: a note for rows
    /// without fetchable logs, otherwise a fetch when the row changed or
    /// `refresh` is set. At most one fetch runs at a time; a request while
    /// one runs is remembered and issued when it reports back. Another row
    /// (or a note) follows the output from the bottom; a paused panel on
    /// the same row keeps its snapshot and fetches nothing (doc/0028).
    fn logs_follow(&mut self, refresh: bool) -> Vec<Effect> {
        if self.logs.is_none() {
            return Vec::new();
        }
        let (title, wanted) = self.logs_wanted();
        let Some(panel) = self.logs.as_mut() else {
            return Vec::new();
        };
        panel.title = title;
        match wanted {
            Err(note) => {
                panel.target = None;
                panel.pending = false;
                panel.scroll = None;
                panel.view = LogsView::Note(note);
                Vec::new()
            }
            Ok(target) => {
                let changed = panel.target.as_ref() != Some(&target);
                if changed {
                    panel.target = Some(target.clone());
                    panel.view = LogsView::Loading;
                    panel.scroll = None;
                } else if !refresh || panel.scroll.is_some() {
                    return Vec::new();
                }
                if panel.in_flight.is_some() {
                    panel.pending = true;
                    return Vec::new();
                }
                panel.pending = false;
                panel.in_flight = Some(target.clone());
                vec![Effect::FetchLogs(target)]
            }
        }
    }

    fn move_by(&mut self, delta: isize) {
        if self.entries.is_empty() || self.pane_leave_home() {
            return;
        }
        let last = self.entries.len() - 1;
        let target = (self.selected as isize + delta).clamp(0, last as isize) as usize;
        self.select(target);
    }

    /// Selects line `index` (clamped). An empty list keeps the key, so
    /// the selection comes back to the same session when a filter that
    /// matched nothing is cleared.
    fn select(&mut self, index: usize) {
        if self.entries.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = index.min(self.entries.len() - 1);
        self.selected_key = match &self.entries[self.selected] {
            Entry::Header { group, .. } => Some(Selected::Header(group.clone())),
            Entry::Row(i) => Some(Selected::Row(row_key(&self.sessions[*i]))),
        };
    }

    /// `Tab`, or `Enter` on a header: collapses or expands the group of the
    /// selected line and remembers it for the session (doc/0006). The
    /// selection moves to the header of a group it collapses. While a
    /// filter is active every group shows its matches, so nothing folds.
    fn toggle_group(&mut self) {
        let Some(group) = self.selected_group() else {
            return;
        };
        if self.filter_active() {
            self.set_message(
                "groups stay open while a filter is active (Esc clears it)",
                Severity::Info,
            );
            return;
        }
        let open = !self.folded_open(&group);
        if open == group.default_expanded() {
            self.folded.remove(&group);
        } else {
            self.folded.insert(group.clone(), open);
        }
        if !open {
            self.selected_key = Some(Selected::Header(group));
        }
        self.rebuild_view(Keep::Same);
    }

    /// The group of the selected line: the header itself, or the header
    /// above the selected row.
    fn selected_group(&self) -> Option<GroupKey> {
        let at = self.selected_entry()?;
        self.entries[..=at].iter().rev().find_map(|e| match e {
            Entry::Header { group, .. } => Some(group.clone()),
            Entry::Row(_) => None,
        })
    }

    /// Replaces the merged sessions and rebuilds the list, keeping the
    /// selection on the same session when it is still listed.
    fn set_sessions(&mut self, merged: Vec<MergedSession>) {
        self.sessions = merged;
        self.rebuild_view(Keep::Same);
        // The pickers refer to a session by key; drop them if it vanished.
        let picked = match &self.overlay {
            Overlay::Picker(p) => Some(p.key.clone()),
            Overlay::Target(p) => Some(p.key.clone()),
            _ => None,
        };
        if let Some(key) = picked
            && !self
                .sessions
                .iter()
                .any(|m| m.session.key() == Some(key.as_str()))
        {
            self.overlay = Overlay::None;
            self.set_message("session no longer listed", Severity::Info);
        }
    }

    /// Orders the sessions for the current grouping and builds the visible
    /// lines (doc/0006): groups without a row (or, with a filter, without
    /// a match) are hidden, a collapsed group shows only its header, the
    /// Interactive group only while `i` shows it. Then puts the selection
    /// back as `keep` says.
    fn rebuild_view(&mut self, keep: Keep) {
        let now_ms = sidecar::now_ms();
        let all = std::mem::take(&mut self.sessions);
        let grouped = groups::group_pinned(
            self.grouping,
            &all,
            &self.home,
            |m| change_at(&self.quiet, &self.sidecar, &m.session, now_ms),
            |m| {
                m.session
                    .id
                    .as_deref()
                    .is_some_and(|id| self.sidecar.is_pinned(id))
            },
        );
        let order: Vec<(GroupKey, Vec<MergedSession>)> = grouped
            .into_iter()
            .map(|g| (g.key, g.rows.into_iter().cloned().collect()))
            .collect();
        drop(all);
        let mut sessions = Vec::with_capacity(order.iter().map(|g| g.1.len()).sum());
        let mut entries = Vec::new();
        // Rows of collapsed groups, with the index of their header.
        let mut folded_rows: Vec<(String, usize)> = Vec::new();
        for (group, rows) in order {
            let first = sessions.len();
            sessions.extend(rows);
            if group.is_interactive() && !self.show_interactive {
                continue;
            }
            let shown: Vec<usize> = (first..sessions.len())
                .filter(|&i| self.matches_filter(&sessions[i]))
                .collect();
            if shown.is_empty() {
                continue;
            }
            let collapsed = self.is_collapsed(&group);
            let highlighted = shown
                .iter()
                .filter(|&&i| self.is_highlighted(&sessions[i]))
                .count();
            let header = entries.len();
            entries.push(Entry::Header {
                group,
                count: shown.len(),
                highlighted,
                collapsed,
            });
            if collapsed {
                folded_rows.extend(shown.iter().map(|&i| (row_key(&sessions[i]), header)));
            } else {
                entries.extend(shown.into_iter().map(Entry::Row));
            }
        }
        self.sessions = sessions;
        self.entries = entries;
        let first_row = || {
            self.entries
                .iter()
                .position(|e| matches!(e, Entry::Row(_)))
                .unwrap_or(0)
        };
        let index = match (keep, &self.selected_key) {
            (Keep::FirstRow, _) | (Keep::Same, None) => first_row(),
            (Keep::Same, Some(Selected::Header(key))) => self
                .entries
                .iter()
                .position(|e| matches!(e, Entry::Header { group, .. } if group == key))
                .unwrap_or(self.selected),
            (Keep::Same, Some(Selected::Row(key))) => self
                .entries
                .iter()
                .position(|e| match e {
                    Entry::Row(i) => row_key(&self.sessions[*i]) == *key,
                    Entry::Header { .. } => false,
                })
                .or_else(|| {
                    folded_rows
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, header)| *header)
                })
                .unwrap_or(self.selected),
        };
        // A row being restarted lists as stopped for a moment, in a group that
        // may be folded (doc/0047): the selection comes back to it.
        let restarting = match &self.selected_key {
            Some(Selected::Row(key)) if self.quiet.get(key).is_some_and(|q| q.restart) => {
                self.selected_key.clone()
            }
            _ => None,
        };
        self.select(index);
        if restarting.is_some() {
            self.selected_key = restarting;
        }
    }
}

/// When the session last changed state (see [`activity::last_change_at`]);
/// while tower wakes it for a rename, the time recorded before the wake
/// (doc/0027).
fn change_at(
    quiet: &HashMap<String, Quiet>,
    sidecar: &Sidecar,
    s: &Session,
    now_ms: i64,
) -> Option<i64> {
    if let Some(key) = s.key()
        && quiet.contains_key(key)
        && let Some(ms) = sidecar.sessions.get(key).and_then(|r| r.last_change_ms)
    {
        return Some(ms);
    }
    activity::last_change_at(s, sidecar, now_ms)
}

/// The message when a poll learned the owner of a session the picker was
/// asked about.
fn learned_text(name: &str, known: &str, picked: &str) -> String {
    if known == picked {
        format!("{name} turned out to run under {known}")
    } else {
        format!("{name} turned out to run under {known}; using {known} instead of {picked}")
    }
}

/// The refusal for a row whose restart runs (doc/0047).
fn restart_running_text(name: &str) -> String {
    format!("tower is restarting {name}; wait until it finishes")
}

/// The status line while several sessions restart (doc/0047).
fn restart_progress(total: usize, done: usize) -> String {
    format!("restarting {total} sessions ({done} done)…")
}

/// The refusal for a row whose quick reply runs (doc/0040).
fn reply_running_text(name: &str) -> String {
    format!("tower is sending your reply to {name}; wait until it finishes")
}

/// The message for a row action (`Enter`, `a`, `s`, `d`) on an interactive
/// row (doc/0005): it runs in another terminal, and moving it to the
/// background there makes it a row tower can manage.
pub fn interactive_hint(name: &str) -> String {
    format!(
        "{name} runs in another terminal — press ← on an empty prompt there (or /bg) to move \
         it into the background; then it can be managed here"
    )
}

/// Whether `stop` asks first: rows that are working or blocked, i.e. whose
/// state puts them in the Needs me or Working group (doc/0009), the
/// orchestrator included. Rows without a live process are shown as stopped
/// and stop directly.
pub fn stop_needs_confirmation(s: &Session) -> bool {
    matches!(groups::state_group(s), Group::NeedsMe | Group::Working)
}

/// Identity of a row for keeping the selection across polls.
fn row_key(m: &MergedSession) -> String {
    match (m.session.key(), m.session.pid) {
        (Some(k), _) => k.to_owned(),
        (None, Some(pid)) => format!("pid:{pid}"),
        (None, None) => format!("name:{}", m.session.display_name()),
    }
}

/// The refusal window's line about other accounts' commands after the
/// owner's `rm` said its background service may be restarting (doc/0034):
/// which accounts were also tried, or why none was. `None` when the owner's
/// answer was final (a row with a live process).
fn remove_fallback_note(
    action: &SessionAction,
    fallback: &Fallback,
    tried: &[String],
) -> Option<String> {
    let owner = &action.account.name;
    let retry = format!(
        "Retry the remove later, or run `rm {}` with another account's command yourself.",
        action.id
    );
    match fallback {
        Fallback::Final => None,
        Fallback::Others(_) if !tried.is_empty() => {
            let (with, failed) = match tried {
                [one] => (format!("{one}'s command"), "it did not remove"),
                many => (
                    format!("the commands of {}", many.join(", ")),
                    "none of them removed",
                ),
            };
            Some(format!(
                "{owner}'s background service was not answering, so tower also tried {with}; \
                 {failed} {} either.",
                action.name
            ))
        }
        Fallback::Others(_) => Some(format!(
            "{owner}'s background service was not answering. {retry}"
        )),
        Fallback::Guarded => Some(format!(
            "{owner}'s background service was not answering. Tower tried no other account: \
             the account groups allow none for this session \
             (allow_cross_group_handoff = false). {retry}"
        )),
        Fallback::NoOthers => Some(format!(
            "{owner}'s background service was not answering and no other account is \
             configured. Retry the remove later."
        )),
    }
}

/// Collapses whitespace (including newlines from stderr) to single spaces.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "3s", "5m", "2h", "4d".
pub fn short_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(short_duration(Duration::from_secs(3)), "3s");
        assert_eq!(short_duration(Duration::from_secs(300)), "5m");
        assert_eq!(short_duration(Duration::from_secs(7200)), "2h");
        assert_eq!(short_duration(Duration::from_secs(4 * 86400)), "4d");
    }

    #[test]
    fn one_line_collapses() {
        assert_eq!(one_line(" a\n b\tc "), "a b c");
    }
}
