//! A small Model Context Protocol server over stdio for the legume tools.
//!
//! A tool binary implements [`Handler`] (its tool list and how each is
//! called) and hands it to [`serve`]. The server speaks JSON-RPC 2.0, one
//! message per line, and answers `initialize`, `ping`, `tools/list` and
//! `tools/call`; it offers tools only (no resources, prompts or sampling).
//!
//! - stdout carries the protocol, so a tool must never print there: logs go
//!   to stderr, and work that prints runs as a child through [`Call::run`].
//! - A tool's failure is a result with `isError` and the error's chain as
//!   text, for the agent to read; JSON-RPC errors are kept for protocol
//!   faults (unknown method or tool, unreadable message).
//! - Calls run one at a time, in order. `ping` is answered and
//!   `notifications/cancelled` is taken while a call runs: the call sees it
//!   through [`Call::is_cancelled`], [`Call::run`] stops its child and what
//!   the child started, and a
//!   cancelled call gets no response, as the protocol asks.
//! - [`Call::progress`] sends `notifications/progress` when the client
//!   asked for them (a `progressToken`), and does nothing otherwise.
//! - [`serve`] keeps the project's records (see [`project`], after Noble's
//!   guide to organizing computational biology projects): a dated results
//!   folder with a driver script that repeats every step that wrote
//!   something, a lab notebook the agent writes through the built-in
//!   `notebook` tool, an index of outputs, and the inputs' provenance (and
//!   why a step ran as it did, [`Step::why`]). Tools
//!   that write run a child through [`Call::run`] or [`Call::run_making`],
//!   make their inputs through [`Call::write_file`], and put default
//!   outputs under [`Call::results_dir`], so a user can find and redo an
//!   agent's work without the agent.
//! - [`serve`] also writes a feed a person can follow live, and takes their
//!   stop and note commands (see [`watch`]); tools publish their view with
//!   [`Call::state`].

use anyhow::{Context, Result};
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(feature = "benchmark")]
pub mod benchmark;
pub mod brain;
#[cfg(feature = "clap")]
pub mod cli;
pub mod command;
mod evidence;
mod hints;
pub mod init;
pub use hints::{Annotations, Next, Prompt, PromptArg};
mod graph;
pub mod job;
mod jobs;
#[cfg(all(unix, any(feature = "sessions", feature = "benchmark")))]
mod lock;
pub mod metric;
mod notebook;
mod procgroup;
mod records;
mod report;
pub use report::{FigureBox, FIGURE_BOX};
#[cfg(all(feature = "sessions", unix))]
mod session;
#[cfg(not(all(feature = "sessions", unix)))]
#[path = "session_off.rs"]
mod session;
#[cfg(all(feature = "sessions", unix))]
pub use session::{SessionJob, Started};
pub mod project;
pub mod project_id;
#[cfg(feature = "benchmark")]
pub mod score;
mod step;
pub use step::{inputs_of, By, Fact, Step, Why};
#[cfg(feature = "benchmark")]
mod table;
#[cfg(feature = "benchmark")]
pub mod universe;
pub mod watch;
use jobs::{Jobs, State as JobState};
use project::Project;
use watch::{Body, Feed, Steer};

/// Protocol revisions this server speaks, newest first. A client asking for
/// one of them gets it; any other gets the newest.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Names [`free_prefix`] tries before it gives up.
const FREE_NAMES: usize = 1000;

/// Lines of a failed child's stderr quoted in its error.
const STDERR_TAIL: usize = 20;
/// Lines of a child's stderr kept to find its error in.
const STDERR_KEPT: usize = 400;
/// How often a waiting child run looks for a cancellation.
const POLL: Duration = Duration::from_millis(100);
/// How long a child's group has between TERM and KILL, when the child
/// ends or is cancelled.
const GRACE: Duration = Duration::from_secs(3);
/// How long a child's pipes are read once its group is stopped, for what
/// is still in them: a process that left the group, out of its reach, may
/// hold one for as long as it lives.
const LAST_READ: Duration = Duration::from_millis(500);

/// What `initialize` reports: the server's name and version, and the
/// instructions an agent reads before its first call (what the tools are
/// for, and in which order to call them).
#[derive(Clone, Debug, Default)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub instructions: Option<String>,
}

/// One tool as `tools/list` shows it; `input_schema` is a JSON Schema
/// object for its arguments.
#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// How it behaves, for the client: set with [`Self::read_only`],
    /// [`Self::writes`] and the like.
    pub annotations: Annotations,
}

impl ToolSpec {
    pub fn new(name: &str, description: &str, input_schema: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            annotations: Annotations::default(),
        }
    }

    /// It changes nothing: it reads, draws or reports.
    pub fn read_only(mut self) -> Self {
        self.annotations.read_only = Some(true);
        self
    }

    /// It writes new files and replaces none, as every legume step does.
    pub fn writes(mut self) -> Self {
        self.annotations.read_only = Some(false);
        self.annotations.destructive = Some(false);
        self
    }

    /// It may remove or stop something (cancel a job, delete a file).
    pub fn destructive(mut self) -> Self {
        self.annotations.read_only = Some(false);
        self.annotations.destructive = Some(true);
        self
    }

    /// Calling it again with the same arguments does nothing more (a step
    /// whose outputs exist is not run again).
    pub fn idempotent(mut self) -> Self {
        self.annotations.idempotent = Some(true);
        self
    }

    /// It reaches outside the project: a web service, a download.
    pub fn open_world(mut self) -> Self {
        self.annotations.open_world = Some(true);
        self
    }

    /// A title for people, where the name is for agents.
    pub fn titled(mut self, title: &str) -> Self {
        self.annotations.title = Some(title.into());
        self
    }
}

/// A piece of a tool's result.
#[derive(Clone, Debug)]
pub enum Content {
    Text(String),
    /// Sent as pretty-printed text and, for the first object among the
    /// result's pieces, as `structuredContent` too.
    Json(Value),
    /// A PNG image, sent base64-encoded.
    Png(Vec<u8>),
    /// The calls that could come next, as text for the agent and, for a
    /// client that reads them, under the result's `_meta` as `legume/next`.
    Next(Vec<Next>),
}

/// A tool binary's side of the server: its tools, and a call to one of them
/// by name with the arguments the client sent (`{}` when it sent none).
/// State kept between calls lives in the handler.
pub trait Handler {
    fn tools(&self) -> Vec<ToolSpec>;
    fn call(&mut self, name: &str, args: Value, cx: &Call) -> Result<Vec<Content>>;
    /// Recipes for whole pieces of work with this tool, as MCP prompts:
    /// none unless the tool has some.
    fn prompts(&self) -> Vec<Prompt> {
        Vec::new()
    }
}

type Out = Arc<Mutex<Box<dyn Write + Send>>>;
/// Ids (as JSON text) of requests the client has cancelled.
type Cancelled = Arc<Mutex<HashSet<String>>>;
type Records = Option<Arc<Project>>;

/// A `notifications/progress` for the call that sent `token`: its `n`th.
fn notify_progress(out: &Out, token: &Value, n: u64, message: &str) {
    send(
        out,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": { "progressToken": token, "progress": n, "message": message },
        }),
    );
}

fn send(out: &Out, msg: &Value) {
    let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
    // A closed stdout ends the session; the reader sees it too.
    let _ = writeln!(w, "{msg}").and_then(|()| w.flush());
}

fn respond(out: &Out, id: &Value, result: Value) {
    send(
        out,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    );
}

fn fail(out: &Out, id: &Value, code: i64, message: &str) {
    send(
        out,
        &json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
    );
}

/// The call in progress, as a tool sees it.
pub struct Call {
    id: String,
    token: Option<Value>,
    step: AtomicU64,
    out: Out,
    cancelled: Cancelled,
    tool: String,
    records: Records,
    /// The request id as the feed and the control socket name it.
    key: String,
    feed: Option<Arc<Feed>>,
    steer: Arc<Mutex<Steer>>,
    jobs: Arc<Jobs>,
    /// The server, as its session jobs know it.
    #[cfg(all(feature = "sessions", unix))]
    server: Arc<session::Server>,
}

/// `m`'s guard, also when a thread panicked holding it.
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Call {
    /// Publish the tool's view (what a person following the server should
    /// see now: a map's settings, the round in hand): `state.json` in the
    /// server's watch folder, and an event in its feed.
    pub fn state(&self, state: &Value) {
        if let Some(f) = &self.feed {
            f.state(&self.key, state);
        }
    }

    /// Write `contents` to `path`: an input the tool makes for a child (a
    /// decisions file, say), kept in the driver script as a heredoc.
    pub fn write_file(&self, path: &Path, contents: &str) -> Result<()> {
        std::fs::write(path, contents).with_context(|| format!("writing {}", path.display()))?;
        if let Some(p) = &self.records {
            p.file(path, contents);
        }
        Ok(())
    }

    /// Today's results folder (`results/YYYY-MM-DD` under the project),
    /// where a tool puts the outputs the agent did not name; `None` when the
    /// server keeps no records.
    pub fn results_dir(&self) -> Option<PathBuf> {
        let p = self.records.as_ref()?;
        p.day_dir()
            .inspect_err(|e| log::warn!("results folder under {}: {e}", p.root().display()))
            .ok()
    }

    /// Note in `data/README.md` where input `path` came from (a URL, a
    /// repository and version, a file it was converted from).
    pub fn provenance(&self, path: &Path, source: &str) {
        if let Some(p) = &self.records {
            p.provenance(&self.tool, path, source);
        }
    }

    /// Whether the client cancelled this call, or the person following the
    /// server stopped it.
    pub fn is_cancelled(&self) -> bool {
        let set = self.cancelled.lock().unwrap_or_else(|e| e.into_inner());
        set.contains(&self.id) || self.is_stopped()
    }

    fn is_stopped(&self) -> bool {
        let steer = self.steer.lock().unwrap_or_else(|e| e.into_inner());
        steer.stopped.contains(&self.key)
    }

    /// Tell the client what the call is doing, when it asked to hear, and
    /// whoever follows the server.
    pub fn progress(&self, message: &str) {
        if let Some(f) = &self.feed {
            f.emit(Body::Progress {
                id: self.key.clone(),
                message: message.into(),
            });
        }
        let Some(token) = &self.token else { return };
        let n = self.step.fetch_add(1, Ordering::Relaxed) + 1;
        notify_progress(&self.out, token, n, message);
    }

    /// Run `cmd` to its end and return its stdout. Each stderr line is
    /// passed on as progress; a cancellation stops the child and what it
    /// started (TERM to its process group, then KILL), as its end stops
    /// what it left running; a failure quotes the last lines of its
    /// stderr. The driver script gets its command line, or a comment when
    /// it did not succeed.
    pub fn run(&self, cmd: Command) -> Result<String> {
        self.run_making(cmd, &[], "")
    }

    /// [`Self::run`] for a child that writes nothing (a preview, a report
    /// on stdout): kept out of the driver script, whose call comment is
    /// record enough, so a replay never runs it or misses its inputs.
    pub fn run_reading(&self, cmd: Command) -> Result<String> {
        self.run_child(cmd)
    }

    /// [`Self::run`] for a step that writes `outputs`: the driver script
    /// skips it when they all exist, and `results/INDEX.tsv` lists each
    /// with `summary` (one line: what was made, from what). [`Self::run_step`]
    /// with the step's inputs read from `cmd`.
    pub fn run_making(&self, cmd: Command, outputs: &[PathBuf], summary: &str) -> Result<String> {
        self.run_step(cmd, Step::new(outputs, summary))
    }

    /// [`Self::run`] for `step`: the driver script skips it when its outputs
    /// all exist, and `results/INDEX.tsv` lists each with the step's
    /// summary, inputs and facts (those found once it is done too).
    pub fn run_step(&self, cmd: Command, mut step: Step) -> Result<String> {
        self.ensure_free(&step.outputs)?;
        step.resolve_inputs(&cmd);
        let bare = self.records.as_ref().map(|p| p.command(&cmd));
        let result = self
            .run_child(cmd)
            .and_then(|out| made(&step.outputs).map(|()| out));
        if let Ok(out) = &result {
            step.conclude(out);
        }
        record_step(&self.records, &self.tool, bare, &step, &result);
        result
    }

    /// Refuse `outputs` a running job is writing (the same file, or one
    /// inside the other, however spelled), naming the job. [`Self::run_making`]
    /// and [`Self::spawn_job`] check this themselves; a tool calls it first
    /// when it writes beside the outputs before the step (a step's input
    /// file), or to skip a held name when it chooses one.
    pub fn ensure_free(&self, outputs: &[PathBuf]) -> Result<()> {
        match self.jobs.holder(outputs) {
            None => Ok(()),
            Some((job, path)) => {
                let shown = path.display().to_string();
                let shown = self
                    .records
                    .as_ref()
                    .map_or(shown.clone(), |p| p.rel(&shown));
                anyhow::bail!(
                    "{shown} is being written by {job}: job_wait for it, or choose another out"
                )
            }
        }
    }

    /// [`free_prefix`] in today's results folder ([`Self::results_dir`]),
    /// as an absolute prefix: a name is also skipped when a running job
    /// holds one of its outputs ([`Self::ensure_free`]). It fails when the
    /// server keeps no records (there is no folder to pick in) or a
    /// thousand names are taken, and the tool then asks the agent to name
    /// the output; also when today's folder cannot be made, or `plan`
    /// fails.
    pub fn free_prefix(
        &self,
        base: &str,
        plan: impl Fn(&str) -> Result<Vec<PathBuf>>,
        taken: impl Fn(&str) -> bool,
    ) -> Result<(String, Vec<PathBuf>)> {
        let project = self
            .records
            .as_ref()
            .context("the server keeps no records here")?;
        let dir = project.day_dir().with_context(|| {
            format!(
                "making today's results folder under {}",
                project.root().display()
            )
        })?;
        pick_free(&dir, base, plan, taken, |outputs| {
            self.jobs.holder(outputs).is_some()
        })
    }

    /// [`Self::run_making`] in the background, for a step longer than a
    /// client waits on one call: it returns the job's id (`job-N`) at once,
    /// for the tool to give the agent, who follows it with `job_status`,
    /// `job_wait` and `job_cancel`. The job's log goes to the feed under its
    /// id (a person can stop it there too); it is recorded when it ends, as
    /// a step that ran.
    pub fn spawn_job(&self, cmd: Command, outputs: &[PathBuf], summary: &str) -> Result<String> {
        self.spawn_step(cmd, Step::new(outputs, summary))
    }

    /// [`Self::run_step`] in the background, as [`Self::spawn_job`] runs a
    /// step: the facts it finds once done are found in the job's thread.
    pub fn spawn_step(&self, cmd: Command, mut step: Step) -> Result<String> {
        self.ensure_free(&step.outputs)?;
        step.resolve_inputs(&cmd);
        let (outputs, summary) = (&step.outputs, step.summary.as_str());
        let job = self.jobs.add(&self.tool, summary, outputs, None, None);
        let id = job.id.clone();
        if let Some(f) = &self.feed {
            f.emit(Body::Call {
                id: id.clone(),
                tool: format!("{} (job)", self.tool),
                args: json!({ "summary": summary, "from": self.key }),
            });
        }
        let bare = self.records.as_ref().map(|p| p.command(&cmd));
        let (records, feed, steer) = (self.records.clone(), self.feed.clone(), self.steer.clone());
        let tool = self.tool.clone();
        std::thread::Builder::new()
            .name(id.clone())
            .spawn(move || {
                let stopped = || {
                    let s = steer.lock().unwrap_or_else(|e| e.into_inner());
                    s.stopped.contains(&job.id)
                };
                let progress = |line: &str| {
                    job.line(line);
                    if let Some(f) = &feed {
                        f.emit(Body::Progress {
                            id: job.id.clone(),
                            message: line.into(),
                        });
                    }
                };
                let stages = |stages: Vec<job::Stage>| job.set_stages(stages);
                let result =
                    run_child_staged(cmd, &|| job.cancelled() || stopped(), &progress, &stages)
                        .and_then(|out| made(&step.outputs).map(|()| out));
                if let Ok(out) = &result {
                    step.conclude(out);
                }
                record_step(&records, &tool, bare, &step, &result);
                let (state, text) = match &result {
                    Ok(out) => (JobState::Done, out.clone()),
                    Err(_) if job.cancelled() || stopped() => {
                        (JobState::Cancelled, "cancelled".to_string())
                    }
                    Err(e) => (JobState::Failed, format!("{e:#}")),
                };
                job.conclude(feed.as_deref(), state, text, stopped());
            })
            .context("starting a job")?;
        Ok(id)
    }

    fn run_child(&self, cmd: Command) -> Result<String> {
        run_child(cmd, &|| self.is_cancelled(), &|line| self.progress(line))
    }
}

/// Record `step`, which ran `bare` (when records are kept): its guarded
/// line in the driver script and its outputs in the index when it
/// succeeded, a commented line saying why when it did not; the step's
/// [`Why`], when it has one, above either and in the notebook.
fn record_step(
    records: &Records,
    tool: &str,
    bare: Option<String>,
    step: &Step,
    result: &Result<String>,
) {
    let (Some(p), Some(bare)) = (records, bare) else {
        return;
    };
    let line = p.guarded(&bare, &step.outputs);
    let failed = result.as_ref().err().map(|e| {
        let why = p.rel(&format!("{e:#}"));
        why.lines().next().unwrap_or_default().to_string()
    });
    let chosen = step::chosen(p, step, failed.as_deref());
    match failed {
        None => {
            p.script_step(&format!("{chosen}{line}\n"), Some(&bare));
            p.index(tool, step);
        }
        Some(why) => {
            let commented: String = line.lines().map(|l| format!("#   {l}\n")).collect();
            p.script(&format!("{chosen}# did not succeed ({why}):\n{commented}"));
        }
    }
}

/// Fail a step that exited well but left one of its `outputs` unwritten.
fn made(outputs: &[PathBuf]) -> Result<()> {
    let missing: Vec<String> = outputs
        .iter()
        .filter(|o| !o.exists())
        .map(|o| o.display().to_string())
        .collect();
    anyhow::ensure!(
        missing.is_empty(),
        "finished without writing {}",
        missing.join(", ")
    );
    Ok(())
}

/// What a failed child's stderr is quoted as, [`STDERR_TAIL`] lines at
/// most: its last lines; or, when its last `Error:` (or panic) line is
/// followed closely by a backtrace (a Rust program failing with backtraces
/// on), from that line to where the backtrace starts. An error line with
/// other output after it (a retry that went on to fail otherwise) is not the
/// end, so the tail is.
fn quote(lines: &VecDeque<String>) -> String {
    // A panic ends a Rust program the way an error does.
    let is_error = |l: &str| {
        let l = l.trim_start();
        l.starts_with("Error:") || l.starts_with("error:") || l.contains("' panicked at ")
    };
    let is_backtrace = |l: &str| {
        let l = l.trim_start().to_ascii_lowercase();
        l.starts_with("stack backtrace:")
    };
    let tail = lines.len().saturating_sub(STDERR_TAIL);
    let (from, to) = match lines.iter().rposition(|l| is_error(l)) {
        Some(e) => match lines.iter().skip(e).position(|l| is_backtrace(l)) {
            // The error, up to its backtrace.
            Some(b) if b <= STDERR_TAIL => (e, e + b),
            // The error near the end: it is how the child ended.
            _ if e >= tail => (e, lines.len()),
            _ => (tail, lines.len()),
        },
        None => (tail, lines.len()),
    };
    let picked: Vec<&str> = lines
        .iter()
        .skip(from)
        .take(to.saturating_sub(from).min(STDERR_TAIL))
        .map(String::as_str)
        .collect();
    picked.join("\n")
}

/// What a child's pipes carry to [`run_child`].
enum Piped {
    /// A line of its stderr.
    Line(String),
    /// Bytes of its stdout.
    Out(Vec<u8>),
    /// Its stdout could not be read.
    Failed(std::io::Error),
}

/// `from` read to its end, each chunk sent on `to` as it was read, no
/// larger than what was read: chunks wait there while a group is stopped;
/// a failure to read is sent last.
fn send_chunks(mut from: impl Read, to: &Sender<Piped>) {
    let mut buf = vec![0; 64 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if to.send(Piped::Out(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                let _ = to.send(Piped::Failed(e));
                break;
            }
        }
    }
}

/// [`run_child_staged`], the child's stages not kept.
fn run_child(
    cmd: Command,
    cancelled: &dyn Fn() -> bool,
    progress: &dyn Fn(&str),
) -> Result<String> {
    run_child_staged(cmd, cancelled, progress, &|_| {})
}

/// Run `cmd` to its end and return its stdout; each stderr line goes to
/// `progress`, a progress line ([`job::PREFIX`]) as its stage says it
/// ([`job::Stage::say`]), and the stages running then to `stages`; `cancelled` is asked as it runs; a failure quotes its error
/// ([`quote`]). The child leads its own process group, which is stopped
/// the same way when the child exits as when `cancelled` says so: TERM to
/// the group, up to [`GRACE`] for it to go, then KILL. Its pipes are then
/// read until they close, or for at most [`LAST_READ`]. A Rust child
/// prints no backtrace unless the tool asks for one: the agent reads the
/// error.
fn run_child_staged(
    mut cmd: Command,
    cancelled: &dyn Fn() -> bool,
    progress: &dyn Fn(&str),
    stages: &dyn Fn(Vec<job::Stage>),
) -> Result<String> {
    // Left as the tool has it when it set the variable, or removed it
    // (get_envs lists a removal too).
    for var in ["RUST_BACKTRACE", "RUST_LIB_BACKTRACE"] {
        if !cmd.get_envs().any(|(k, _)| k == var) {
            cmd.env(var, "0");
        }
    }
    let shown = format!("{cmd:?}");
    let mut group = procgroup::Group::spawn(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .with_context(|| format!("starting {shown}"))?;
    let stdout = group.take_stdout().context("child stdout")?;
    let stderr = group.take_stderr().context("child stderr")?;
    // Both pipes through one channel, closed once both are; no thread of
    // this call is waited on, so a pipe held past the child's end is not.
    let (tx, rx) = channel();
    let out_tx = tx.clone();
    std::thread::spawn(move || send_chunks(stdout, &out_tx));
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(Piped::Line(line)).is_err() {
                break;
            }
        }
    });
    let (mut out, mut unread) = (Vec::new(), None);
    let mut tail = VecDeque::with_capacity(STDERR_KEPT);
    let mut staged = job::Stages::default();
    let mut take = |piped| match piped {
        Piped::Line(line) => {
            let line = match staged.read(&line) {
                Some(stage) => {
                    stages(staged.running());
                    stage.say()
                }
                None => line,
            };
            progress(&line);
            if tail.len() == STDERR_KEPT {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        Piped::Out(bytes) if out.is_empty() => out = bytes,
        Piped::Out(mut bytes) => out.append(&mut bytes),
        Piped::Failed(e) => unread = Some(e),
    };
    let status = loop {
        if cancelled() {
            let _ = group.stop(GRACE);
            anyhow::bail!("cancelled");
        }
        let closed = match rx.recv_timeout(POLL) {
            Ok(piped) => {
                take(piped);
                false
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => true,
        };
        // What the child left running goes with it, as on a cancel. Its
        // leader is not reaped yet, so the group's id is still its own.
        if group.exited()? {
            break group.stop(GRACE)?;
        }
        // The pipes are closed: the child is ending.
        if closed {
            std::thread::sleep(procgroup::LOOK);
        }
    };
    // A process that left the group may hold a pipe, and write for as
    // long as it lives: it is not waited for.
    let until = std::time::Instant::now() + LAST_READ;
    while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(piped) => take(piped),
            Err(_) => break,
        }
    }
    if let Some(e) = unread {
        return Err(e.into());
    }
    let out = String::from_utf8(out).context("the child's stdout is not UTF-8")?;
    if !status.success() {
        anyhow::bail!("{shown} failed ({status}):\n{}", quote(&tail));
    }
    Ok(out)
}

/// This server's own binary: where it was started from, or, once that file
/// is replaced (a reinstall while serving), the running image itself.
pub(crate) fn own_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let running = Path::new("/proc/self/exe");
    Some(if !exe.exists() && running.exists() {
        running.to_path_buf()
    } else {
        exe
    })
}

/// A command that runs this server's own binary with `args`: the way a tool
/// runs its CLI as a child. The session's records name it by the server's
/// name.
pub fn own_command<I, S>(args: I) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let exe = own_exe().context("finding this server's binary")?;
    let mut cmd = Command::new(exe);
    cmd.args(args);
    Ok(cmd)
}

/// The first of `base`, `base-2`, `base-3`, ... in `dir` that a run may
/// write to, as a prefix under `dir` (absolute when `dir` is), with the
/// outputs `plan` says a run there writes. A name is skipped when `taken`
/// says so (files a tool finds by itself; asked before `plan`) or one of
/// its outputs exists. It fails when `dir` is not UTF-8, `plan` fails, or a
/// thousand names are taken. [`Call::free_prefix`] picks the same way in
/// today's results folder; a tool with no server (its own screen) calls
/// this, so the names it picks number as an agent's do.
pub fn free_prefix(
    dir: &Path,
    base: &str,
    plan: impl Fn(&str) -> Result<Vec<PathBuf>>,
    taken: impl Fn(&str) -> bool,
) -> Result<(String, Vec<PathBuf>)> {
    pick_free(dir, base, plan, taken, |_| false)
}

/// [`free_prefix`], a name also skipped when `held` says another run is
/// writing its outputs.
fn pick_free(
    dir: &Path,
    base: &str,
    plan: impl Fn(&str) -> Result<Vec<PathBuf>>,
    taken: impl Fn(&str) -> bool,
    held: impl Fn(&[PathBuf]) -> bool,
) -> Result<(String, Vec<PathBuf>)> {
    dir.to_str()
        .with_context(|| format!("{} is not UTF-8: name the output", dir.display()))?;
    for k in 1..=FREE_NAMES {
        let name = match k {
            1 => base.to_string(),
            k => format!("{base}-{k}"),
        };
        let out = dir.join(name).to_string_lossy().into_owned();
        if taken(&out) {
            continue;
        }
        let outputs = plan(&out)?;
        if !outputs.iter().any(|p| p.exists()) && !held(&outputs) {
            return Ok((out, outputs));
        }
    }
    anyhow::bail!("{base} to {base}-{FREE_NAMES} are all taken")
}

/// A call's arguments as the tool's type `T`, or what is wrong with them.
pub fn parse_args<T: serde::de::DeserializeOwned>(args: Value) -> Result<T> {
    serde_json::from_value(args).map_err(|e| anyhow::anyhow!("arguments: {e}"))
}

/// `path` from `root`, or the whole path when it is not under `root`.
pub(crate) fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// `p` as a tool's results show paths: from the root.
pub fn shown_path(p: &Path) -> String {
    absolute(p).to_string_lossy().into_owned()
}

/// `name` in a folder of the PATH; a relative folder (`.`) is passed over,
/// so a project's own files are never taken for a program.
pub(crate) fn on_path(name: &str) -> Option<PathBuf> {
    on_path_in(name, &std::env::var_os("PATH")?, Path::is_file)
}

/// `name` in the first folder of `path` where `accept` takes it; a
/// relative folder is passed over, as [`on_path`] does.
pub(crate) fn on_path_in(
    name: &str,
    path: &std::ffi::OsStr,
    accept: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(name))
        .find(|p| accept(p))
}

/// `v` as pretty JSON, ending in a newline, as a file holds it.
pub(crate) fn pretty<T: serde::Serialize + ?Sized>(v: &T) -> Result<String> {
    Ok(serde_json::to_string_pretty(v)? + "\n")
}

/// `v` as words: a string bare, anything else as JSON. For a command
/// line's values and the spec editor's rows.
#[cfg(any(feature = "clap", feature = "benchmark"))]
pub(crate) fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `p` absolute, against the working directory, without touching the disk.
pub(crate) fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Two paths that name one file: both there, and one once resolved.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// `argv` as one line to paste into a shell, each word quoted as the driver
/// script quotes it.
pub fn command_line<S: AsRef<str>>(argv: &[S]) -> String {
    argv.iter()
        .map(|w| project::quote(w.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`serve`] from inside the project: the server changes into it first
/// ([`project::enter`]), so the relative paths an agent gives are read from
/// the project, as its records are.
pub fn serve_in_project(info: ServerInfo, handler: impl Handler) -> Result<()> {
    // The feed's folder first: a relative one is where the server started.
    let watch = watch::base();
    let options = Options {
        project: project::enter()?,
        watch,
    };
    serve_stdio(info, options, Role::Tool, handler)
}

/// Which notebook a server keeps: a tool's (plan, observations, notes), or
/// the `legume` server's, which keeps the reasoning across tools too
/// ([`brain`]).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Role {
    Tool,
    Brain,
}

/// Serve `handler` on stdin and stdout until stdin closes, keeping the
/// records of the project [`project::ROOT_ENV`] and [`project::OFF_ENV`] say,
/// and a feed to follow where [`watch::ENV`] says.
pub fn serve(info: ServerInfo, handler: impl Handler) -> Result<()> {
    let options = Options {
        project: project::root_from_env(),
        watch: watch::base(),
    };
    serve_stdio(info, options, Role::Tool, handler)
}

/// [`serve_with`] on stdin and stdout, as `role`.
pub(crate) fn serve_stdio(
    info: ServerInfo,
    options: Options,
    role: Role,
    handler: impl Handler,
) -> Result<()> {
    serve_as(
        BufReader::new(std::io::stdin()),
        std::io::stdout(),
        info,
        options,
        role,
        handler,
    )
}

/// Where a server keeps what it keeps: the project for its records, and
/// the folder its feed's folder goes in ([`watch`]).
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub project: Option<PathBuf>,
    pub watch: Option<PathBuf>,
}

/// [`serve`] on any input and output (tests, sockets), keeping no records.
pub fn serve_on<R, W>(input: R, output: W, info: ServerInfo, handler: impl Handler) -> Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    serve_with(input, output, info, Options::default(), handler)
}

/// What the agent is told about the records, after the server's own
/// instructions.
/// The built-in tools that follow jobs ([`Call::spawn_job`]).
const JOB_TOOLS: [&str; 3] = ["job_status", "job_wait", "job_cancel"];

fn job_specs() -> Vec<ToolSpec> {
    let id = json!({ "type": "string", "description": "The job's id (job-N), as the tool that started it gave it" });
    vec![
        ToolSpec::new(
            "job_status",
            "A background job's state (running, done, failed, cancelled), its last log lines and, once done, its output; without `id`, every job of this server.",
            json!({ "type": "object", "properties": { "id": id } }),
        )
        .read_only(),
        ToolSpec::new(
            "job_wait",
            "Wait for a background job to end, up to `seconds` (30; at most 120), then its status as job_status gives it. Call again while it is still running.",
            json!({
                "type": "object",
                "properties": {
                    "id": id,
                    "seconds": { "type": "integer", "minimum": 1, "maximum": jobs::WAIT_MAX },
                },
                "required": ["id"],
            }),
        )
        .read_only(),
        ToolSpec::new(
            "job_cancel",
            "Stop a background job: its child is killed, and nothing it would have written is recorded.",
            json!({ "type": "object", "properties": { "id": id }, "required": ["id"] }),
        )
        .destructive()
        .idempotent(),
    ]
}

/// What could follow a job's status: wait while it runs, say what it made
/// once done.
fn job_next(status: &Value) -> Vec<Next> {
    let id = status["id"].as_str().unwrap_or_default();
    match status["state"].as_str() {
        Some("running") => vec![Next::new(
            "job_wait",
            json!({ "id": id }),
            "it is still running; its outputs do not exist yet",
        )],
        Some("done") => vec![Next::new(
            "legume notebook",
            json!({ "kind": "observation" }),
            "say what it made and what you see in it, with the numbers",
        )],
        Some("failed") => vec![Next::new(
            "legume notebook",
            json!({ "kind": "observation" }),
            "say why it failed (its last lines), and change the call before running it again",
        )],
        _ => Vec::new(),
    }
}

/// What the agent is told about jobs, after the server's instructions.
const JOBS_NOTE: &str = "\
A tool may run a long step as a background job and return its id (job-N) at \
once: follow it with job_status or job_wait (wait again while it runs), and \
stop it with job_cancel. Its outputs exist once it is done; do not use them \
before. Tell the person in plain words what is running and about how long it \
takes, not the job's id.";
/// How jobs end, after [`JOBS_NOTE`].
#[cfg(all(feature = "sessions", unix))]
const JOBS_END: &str = " A job whose status names a session runs in that \
session of the tool's own screen: tell the user the `attach` command in its \
status, which shows it; it goes on when this server ends, and the next one \
lists it. Other jobs end when this server does.";
#[cfg(not(all(feature = "sessions", unix)))]
const JOBS_END: &str = " Jobs end when this server does.";

/// [`serve_on`], keeping the records of the project at `project` when
/// given; the instructions tell the agent about them.
pub fn serve_in<R, W>(
    input: R,
    output: W,
    info: ServerInfo,
    project: Option<PathBuf>,
    handler: impl Handler,
) -> Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    let options = Options {
        project,
        watch: None,
    };
    serve_with(input, output, info, options, handler)
}

/// [`serve_on`] with the records and the feed `options` ask for.
pub fn serve_with<R, W>(
    input: R,
    output: W,
    info: ServerInfo,
    options: Options,
    handler: impl Handler,
) -> Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    serve_as(input, output, info, options, Role::Tool, handler)
}

/// [`serve_with`], keeping the notebook of `role`.
pub(crate) fn serve_as<R, W>(
    input: R,
    output: W,
    mut info: ServerInfo,
    options: Options,
    role: Role,
    mut handler: impl Handler,
) -> Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    let full = role == Role::Brain;
    let options_watch = options.watch.clone();
    let feed: Option<Arc<Feed>> = options.watch.as_deref().and_then(|base| {
        let meta = watch::Meta {
            server: info.name.clone(),
            version: info.version.clone(),
            pid: std::process::id(),
            project: options.project.clone(),
            started: project::rfc3339(),
        };
        Feed::start(base, meta)
            .inspect_err(|e| log::warn!("mcp feed under {}: {e}", base.display()))
            .ok()
            .map(Arc::new)
    });
    let records: Records = options.project.map(|root| {
        let p = Project::new(root, &info.name, &info.version).watched(feed.clone());
        let rest = if full {
            notebook::REASONING_NOTE
        } else {
            notebook::TOOL_NOTE
        };
        let note = notebook::RECORDS_NOTE.replace("{root}", &p.root().display().to_string())
            + &notebook::figures_note()
            + rest;
        info.instructions = Some(match info.instructions.take() {
            Some(text) => format!("{text}\n\n{note}"),
            None => note,
        });
        Arc::new(p)
    });
    let steer: Arc<Mutex<Steer>> = Arc::default();
    #[cfg(unix)]
    if let Some(f) = &feed {
        let records = records.clone();
        let listening = f.listen(steer.clone(), move |text| {
            if let Some(p) = &records {
                p.notebook("note (user)", &notebook::quote(text));
            }
        });
        if let Err(e) = listening {
            log::warn!("mcp control socket in {}: {e}", f.dir().display());
        }
    }
    let out: Out = Arc::new(Mutex::new(Box::new(output)));
    let cancelled: Cancelled = Arc::default();
    let (tx, rx) = channel::<Value>();
    // The reader answers what must not wait for a running call: pings,
    // cancellations and unreadable lines. The rest queues for the loop.
    let reader = {
        let (out, cancelled) = (out.clone(), cancelled.clone());
        std::thread::spawn(move || {
            let mut input = input;
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match input.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("mcp: reading stdin: {e}");
                        break;
                    }
                }
                // A line that is not UTF-8 or not JSON is answered, and the
                // session goes on.
                let Some(msg) = std::str::from_utf8(&buf)
                    .ok()
                    .and_then(|l| serde_json::from_str::<Value>(l).ok())
                else {
                    if !buf.iter().all(u8::is_ascii_whitespace) {
                        fail(&out, &Value::Null, -32700, "parse error");
                    }
                    continue;
                };
                if !msg.is_object() || msg.get("method").is_some_and(|m| !m.is_string()) {
                    fail(
                        &out,
                        &msg["id"],
                        -32600,
                        "invalid request (batches are not taken)",
                    );
                    continue;
                }
                match msg.get("method").and_then(Value::as_str) {
                    Some("ping") => respond(&out, &msg["id"], json!({})),
                    Some("notifications/cancelled") => {
                        let id = msg["params"]["requestId"].to_string();
                        cancelled
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(id);
                    }
                    _ => {
                        if tx.send(msg).is_err() {
                            break;
                        }
                    }
                }
            }
        })
    };
    let mut specs = handler.tools();
    let prompts = handler.prompts();
    // The one notebook is the `legume` server's.
    let builtin_notebook = full && records.is_some() && !specs.iter().any(|t| t.name == "notebook");
    if builtin_notebook {
        specs.push(notebook::notebook_spec());
    }
    let jobs: Arc<Jobs> = Arc::default();
    let builtin_jobs = !full && !specs.iter().any(|t| JOB_TOOLS.contains(&t.name.as_str()));
    if builtin_jobs {
        specs.extend(job_specs());
        info.instructions = Some(match info.instructions.take() {
            Some(text) => format!("{text}\n\n{JOBS_NOTE}{JOBS_END}"),
            None => format!("{JOBS_NOTE}{JOBS_END}"),
        });
    }
    let server = Arc::new(session::Server::new(
        &info,
        options_watch.as_deref(),
        feed.clone(),
        steer.clone(),
    ));
    // The session jobs no server follows (a server before this one left
    // them running, or ended unseen) are this one's: looked for as it
    // starts, and again when the agent asks after all jobs, or one this
    // server does not know.
    let project = records.as_ref().map(|p| p.root().to_path_buf());
    server.adopt(&jobs, project.as_deref(), true);
    for msg in rx {
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue; // a response to a request we never send
        };
        let Some(id) = msg.get("id") else {
            continue; // notifications/initialized and the like
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" => respond(&out, id, initialize(&info, &params, !prompts.is_empty())),
            "tools/list" => {
                let tools: Vec<Value> = specs
                    .iter()
                    .map(|t| {
                        let mut v = json!({
                            "name": t.name,
                            "description": t.description,
                            "inputSchema": t.input_schema,
                        });
                        if let Some(a) = t.annotations.to_json() {
                            v["annotations"] = a;
                        }
                        v
                    })
                    .collect();
                respond(&out, id, json!({ "tools": tools }));
            }
            "prompts/list" if !prompts.is_empty() => {
                let listed: Vec<Value> = prompts.iter().map(Prompt::listed).collect();
                respond(&out, id, json!({ "prompts": listed }));
            }
            "prompts/get" if !prompts.is_empty() => {
                let name = params["name"].as_str().unwrap_or_default();
                match prompts.iter().find(|p| p.name == name) {
                    None => fail(&out, id, -32602, &format!("unknown prompt: {name}")),
                    Some(p) => match p.get(&params["arguments"]) {
                        Ok(v) => respond(&out, id, v),
                        Err(e) => fail(&out, id, -32602, &format!("{e:#}")),
                    },
                }
            }
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                if !specs.iter().any(|t| t.name == name) {
                    fail(&out, id, -32602, &format!("unknown tool: {name}"));
                    continue;
                }
                let args = match params.get("arguments") {
                    Some(a) if !a.is_null() => a.clone(),
                    _ => json!({}),
                };
                let key = id.as_str().map_or_else(|| id.to_string(), str::to_string);
                if let Some(p) = &records {
                    p.call(name, &args);
                }
                if let Some(f) = &feed {
                    f.emit(Body::Call {
                        id: key.clone(),
                        tool: name.into(),
                        args: args.clone(),
                    });
                }
                let started = std::time::Instant::now();
                let done = Done {
                    out: &out,
                    feed: feed.as_deref(),
                    steer: &steer,
                    id,
                    key: &key,
                    started,
                };
                if builtin_jobs && JOB_TOOLS.contains(&name) {
                    let id = args["id"].as_str();
                    if id.is_none_or(|id| !jobs.has(id)) {
                        server.adopt(&jobs, project.as_deref(), false);
                    }
                    let result = match (name, id) {
                        ("job_status", id) => jobs.status(id),
                        ("job_wait", Some(id)) => {
                            let seconds = args["seconds"].as_u64().unwrap_or(30);
                            // Where the job stands, as `notifications/progress`
                            // while it waits, when the client asked to hear.
                            let token = params["_meta"].get("progressToken").cloned();
                            let mut n = 0u64;
                            jobs.wait(id, seconds, |said| {
                                if let Some(token) = &token {
                                    n += 1;
                                    notify_progress(&out, token, n, said);
                                }
                            })
                        }
                        ("job_cancel", Some(id)) => jobs.cancel(id),
                        _ => Err(anyhow::anyhow!("`id` is required")),
                    };
                    let result = result.map(|v| {
                        let next = job_next(&v);
                        let mut pieces = vec![Content::Json(v)];
                        if !next.is_empty() {
                            pieces.push(Content::Next(next));
                        }
                        pieces
                    });
                    done.respond(call_result(result));
                    continue;
                }
                if builtin_notebook && name == "notebook" {
                    let p = records.as_ref().expect("a built-in notebook has records");
                    let result = notebook::notebook_entry(&args, p).map(|(label, text, told)| {
                        p.notebook(&label, &text);
                        told.map(Content::Text).into_iter().collect()
                    });
                    done.respond(call_result(result));
                    continue;
                }
                let cx = Call {
                    tool: name.to_string(),
                    records: records.clone(),
                    id: id.to_string(),
                    key: key.clone(),
                    feed: feed.clone(),
                    steer: steer.clone(),
                    jobs: jobs.clone(),
                    #[cfg(all(feature = "sessions", unix))]
                    server: server.clone(),
                    token: params["_meta"].get("progressToken").cloned(),
                    step: AtomicU64::new(0),
                    out: out.clone(),
                    cancelled: cancelled.clone(),
                };
                let result = catch_unwind(AssertUnwindSafe(|| handler.call(name, args, &cx)))
                    .unwrap_or_else(|p| {
                        let what = p
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| p.downcast_ref::<&str>().copied())
                            .unwrap_or("panic");
                        Err(anyhow::anyhow!("{name} panicked: {what}"))
                    });
                let stopped = steer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .stopped
                    .remove(&key);
                let by_client = cancelled
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&cx.id);
                if stopped {
                    // The person stopped it: unlike a client's cancel, the
                    // client is still owed an answer.
                    done.cancelled("user");
                    done.respond(call_result(Err(anyhow::anyhow!("stopped by the user"))));
                } else if by_client {
                    done.cancelled("client");
                } else {
                    done.respond(call_result(result));
                }
            }
            _ => fail(&out, id, -32601, &format!("method not found: {method}")),
        }
    }
    let result = reader
        .join()
        .map_err(|_| anyhow::anyhow!("the stdin reader panicked"));
    // Plain jobs end with their server; session jobs run on, for the next
    // server to follow.
    jobs.stop_all();
    server.end();
    if let Some(f) = &feed {
        f.emit(Body::Ended { ok: result.is_ok() });
    }
    result
}

/// How a tool call ends: its answer, with the person's notes, to the client
/// and the feed.
struct Done<'a> {
    out: &'a Out,
    feed: Option<&'a Feed>,
    steer: &'a Mutex<Steer>,
    id: &'a Value,
    key: &'a str,
    started: std::time::Instant,
}

impl Done<'_> {
    /// Answer with `result`, the notes left since the last answer added.
    fn respond(&self, mut result: Value) {
        let notes = std::mem::take(&mut self.steer.lock().unwrap_or_else(|e| e.into_inner()).notes);
        if let Some(content) = result["content"].as_array_mut() {
            for n in notes {
                let text = format!("Note from the user: {n}");
                content.push(json!({ "type": "text", "text": text }));
            }
        }
        if let Some(f) = self.feed {
            f.result(self.key, &result, self.started.elapsed().as_millis() as u64);
        }
        respond(self.out, self.id, result);
    }

    fn cancelled(&self, by: &str) {
        if let Some(f) = self.feed {
            f.emit(Body::Cancelled {
                id: self.key.into(),
                by: by.into(),
            });
        }
    }
}

fn initialize(info: &ServerInfo, params: &Value, prompts: bool) -> Value {
    let asked = params["protocolVersion"].as_str().unwrap_or_default();
    let version = PROTOCOL_VERSIONS
        .iter()
        .find(|v| **v == asked)
        .unwrap_or(&PROTOCOL_VERSIONS[0]);
    let mut v = json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": info.name, "version": info.version },
    });
    if prompts {
        v["capabilities"]["prompts"] = json!({ "listChanged": false });
    }
    if let Some(text) = &info.instructions {
        v["instructions"] = json!(text);
    }
    v
}

fn call_result(result: Result<Vec<Content>>) -> Value {
    let pieces = match result {
        Ok(p) => p,
        Err(e) => {
            return json!({
                "content": [{ "type": "text", "text": format!("{e:#}") }],
                "isError": true,
            })
        }
    };
    let mut structured: Option<Map<String, Value>> = None;
    let mut next: Vec<Next> = Vec::new();
    let content: Vec<Value> = pieces
        .into_iter()
        .map(|c| match c {
            Content::Text(text) => json!({ "type": "text", "text": text }),
            Content::Json(v) => {
                let text = serde_json::to_string_pretty(&v).unwrap_or_default();
                if structured.is_none() {
                    if let Value::Object(m) = v {
                        structured = Some(m);
                    }
                }
                json!({ "type": "text", "text": text })
            }
            Content::Png(bytes) => json!({
                "type": "image",
                "mimeType": "image/png",
                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
            }),
            Content::Next(n) => {
                let text = hints::next_text(&n);
                next.extend(n);
                json!({ "type": "text", "text": text })
            }
        })
        .collect();
    let mut v = json!({ "content": content, "isError": false });
    if !next.is_empty() {
        v["_meta"] = json!({ "legume/next": next });
    }
    if let Some(m) = structured {
        v["structuredContent"] = Value::Object(m);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_spellings_of_one_file_are_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.tsv"), dir.path().join("b.tsv"));
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        assert!(same_file(&a, &dir.path().join(".").join("a.tsv")));
        assert!(!same_file(&a, &b));
        assert!(!same_file(&a, &dir.path().join("c.tsv")));
    }

    fn lines(text: &[&str]) -> VecDeque<String> {
        text.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_rust_error_is_quoted_up_to_its_backtrace() {
        let mut l = vec![
            "loading",
            "Error: no section matches qc",
            "",
            "Stack backtrace:",
        ];
        let frames: Vec<String> = (0..40).map(|i| format!("  {i}: frame")).collect();
        l.extend(frames.iter().map(String::as_str));
        assert_eq!(quote(&lines(&l)), "Error: no section matches qc\n");
    }

    #[test]
    fn an_error_the_child_went_on_from_is_not_its_end() {
        // A retry logged as an error, then much more, then the real end.
        let mut l = vec!["error: fetch failed, retrying"];
        let more: Vec<String> = (0..30).map(|i| format!("step {i}")).collect();
        l.extend(more.iter().map(String::as_str));
        l.push("fatal: out of disk");
        let q = quote(&lines(&l));
        assert!(q.ends_with("fatal: out of disk"), "{q}");
        assert!(!q.contains("retrying"), "{q}");
    }

    #[test]
    fn an_error_near_the_end_is_quoted_from() {
        let l = ["a", "b", "Error: bad input", "caused by: x"];
        assert_eq!(quote(&lines(&l)), "Error: bad input\ncaused by: x");
    }

    #[test]
    fn a_panic_after_an_early_error_is_the_end_quoted() {
        // A retry logged as an error, much more, then a panic with backtrace.
        let mut l = vec!["error: fetch failed, retrying"];
        let more: Vec<String> = (0..30).map(|i| format!("step {i}")).collect();
        l.extend(more.iter().map(String::as_str));
        l.extend([
            "thread 'main' panicked at src/fit.rs:7:5:",
            "index out of bounds",
            "stack backtrace:",
            "  0: frame",
        ]);
        let q = quote(&lines(&l));
        assert_eq!(
            q,
            "thread 'main' panicked at src/fit.rs:7:5:\nindex out of bounds"
        );
    }

    #[test]
    fn an_error_far_from_a_backtrace_is_not_paired_with_it() {
        // An error, then far more than a quote, then a backtrace with no
        // error line of its own: the tail is quoted, not the old error.
        let mut l = vec!["error: fetch failed, retrying"];
        let more: Vec<String> = (0..30).map(|i| format!("step {i}")).collect();
        l.extend(more.iter().map(String::as_str));
        l.extend(["stack backtrace:", "  0: frame"]);
        let q = quote(&lines(&l));
        assert!(!q.contains("retrying"), "{q}");
        assert!(q.ends_with("  0: frame"), "{q}");
    }

    /// A child run by `sh -c script`.
    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    /// `run` on its own thread, failed when it takes longer than `limit`:
    /// a regression that hangs fails instead.
    #[cfg(unix)]
    fn within<T: Send + 'static>(limit: Duration, run: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(run());
        });
        match rx.recv_timeout(limit) {
            Ok(v) => v,
            Err(RecvTimeoutError::Timeout) => panic!("did not end within {limit:?}"),
            Err(RecvTimeoutError::Disconnected) => panic!("panicked"),
        }
    }

    /// `cmd` run as a child, cancelled once it says `ready` on stderr.
    #[cfg(unix)]
    fn cancelled_once_ready(cmd: Command) -> Result<String> {
        let ready = std::sync::atomic::AtomicBool::new(false);
        run_child(cmd, &|| ready.load(Ordering::SeqCst), &|line| {
            if line == "ready" {
                ready.store(true, Ordering::SeqCst);
            }
        })
    }

    /// `script` run as a child within `limit`, to its end or, when
    /// `cancel`, cancelled once it says `ready`; with the pid it wrote to
    /// the file `$PIDFILE` names.
    #[cfg(unix)]
    fn run_writing_a_pid(
        script: &'static str,
        cancel: bool,
        limit: Duration,
    ) -> (Result<String>, libc::pid_t) {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("pid");
        let mut cmd = sh(script);
        cmd.env("PIDFILE", &file);
        let out = within(limit, move || {
            if cancel {
                cancelled_once_ready(cmd)
            } else {
                run_child(cmd, &|| false, &|_| {})
            }
        });
        let pid = std::fs::read_to_string(&file).unwrap();
        (out, pid.trim().parse().unwrap())
    }

    /// Whether process `pid` is gone (a zombie no one has reaped yet is),
    /// waiting up to `limit` for it to go. One that is not is killed, so it
    /// is not left running past a failed test.
    #[cfg(unix)]
    fn gone_within(pid: libc::pid_t, limit: Duration) -> bool {
        let zombie = || {
            let ps = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output();
            ps.is_ok_and(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim_start()
                    .starts_with('Z')
            })
        };
        let start = std::time::Instant::now();
        loop {
            if !watch::alive(pid as u32) || zombie() {
                return true;
            }
            if start.elapsed() >= limit {
                // SAFETY: a plain kill of the process the test started.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_job_ends_when_its_child_does_though_a_grandchild_holds_stderr() {
        let (out, pid) = run_writing_a_pid(
            r#"sleep 30 >/dev/null & echo $! > "$PIDFILE"; printf made"#,
            false,
            Duration::from_secs(1),
        );
        assert_eq!(out.unwrap(), "made");
        assert!(gone_within(pid, Duration::from_secs(1)));
    }

    #[test]
    #[cfg(unix)]
    fn what_a_child_left_running_goes_when_it_ends() {
        // The grandchild holds no pipe, so the call ends as soon as the
        // child does; it must not live on past it.
        let (out, pid) = run_writing_a_pid(
            r#"sleep 30 >/dev/null 2>&1 & echo $! > "$PIDFILE"; printf made"#,
            false,
            Duration::from_secs(1),
        );
        assert_eq!(out.unwrap(), "made");
        assert!(gone_within(pid, Duration::from_secs(1)));
    }

    #[test]
    #[cfg(unix)]
    fn a_job_ends_when_its_child_does_though_a_grandchild_holds_stdout() {
        let (out, pid) = run_writing_a_pid(
            r#"printf made; sleep 30 2>/dev/null & echo $! > "$PIDFILE""#,
            false,
            Duration::from_secs(1),
        );
        assert_eq!(out.unwrap(), "made");
        assert!(gone_within(pid, Duration::from_secs(1)));
    }

    #[test]
    #[cfg(unix)]
    fn a_child_left_running_is_asked_with_term_when_the_child_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("termed");
        // The child ends once the grandchild has set its trap.
        let mut cmd = sh(
            r#"( trap 'echo termed > "$MARKER"; exit 0' TERM; : > "$READY"
                 while :; do sleep 0.1; done ) >/dev/null 2>&1 &
               while [ ! -e "$READY" ]; do sleep 0.01; done; printf made"#,
        );
        cmd.env("MARKER", &marker)
            .env("READY", tmp.path().join("ready"));
        let out = within(Duration::from_secs(1), move || {
            run_child(cmd, &|| false, &|_| {})
        });
        assert_eq!(out.unwrap(), "made");
        let said = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(said, "termed\n");
    }

    #[test]
    #[cfg(unix)]
    fn a_dropped_group_takes_its_processes_with_it() {
        let mut group = procgroup::Group::spawn(
            sh("sleep 30 >/dev/null & echo $!; wait").stdout(Stdio::piped()),
        )
        .unwrap();
        let mut pid = String::new();
        BufReader::new(group.take_stdout().unwrap())
            .read_line(&mut pid)
            .unwrap();
        drop(group);
        assert!(gone_within(
            pid.trim().parse().unwrap(),
            Duration::from_secs(1)
        ));
    }

    #[test]
    #[cfg(unix)]
    fn a_cancelled_job_leaves_no_grandchild() {
        let (out, pid) = run_writing_a_pid(
            r#"sleep 30 >/dev/null 2>&1 & echo $! > "$PIDFILE"; echo ready >&2; wait"#,
            true,
            GRACE + Duration::from_secs(3),
        );
        assert_eq!(out.unwrap_err().to_string(), "cancelled");
        assert!(gone_within(pid, GRACE + Duration::from_secs(1)));
    }

    #[test]
    #[cfg(unix)]
    fn a_cancel_asks_with_term_before_it_kills() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("termed");
        let mut cmd =
            sh(r#"trap 'echo termed > "$MARKER"; exit 0' TERM; sleep 30 & echo ready >&2; wait"#);
        cmd.env("MARKER", &marker);
        let out = within(GRACE + Duration::from_secs(3), move || {
            cancelled_once_ready(cmd)
        });
        assert_eq!(out.unwrap_err().to_string(), "cancelled");
        let said = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(said, "termed\n");
    }

    #[test]
    #[cfg(unix)]
    fn a_cancel_gives_the_group_its_grace_after_the_child_has_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("cleaned");
        let inner = tmp.path().join("inner.sh");
        std::fs::write(
            &inner,
            "trap 'sleep 0.5; echo cleaned > \"$MARKER\"; exit 0' TERM\n\
             echo ready >&2\nwhile :; do sleep 0.1; done\n",
        )
        .unwrap();
        // The child, a wrapper, dies on TERM at once; what it started
        // cleans up first.
        let mut cmd = sh(r#"sh "$INNER"; true"#);
        cmd.env("MARKER", &marker).env("INNER", &inner);
        let start = std::time::Instant::now();
        let out = within(GRACE + Duration::from_secs(3), move || {
            cancelled_once_ready(cmd)
        });
        assert_eq!(out.unwrap_err().to_string(), "cancelled");
        let said = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(said, "cleaned\n");
        // Ended when the group did, not when the grace was over.
        assert!(start.elapsed() < GRACE, "{:?}", start.elapsed());
    }

    #[test]
    #[cfg(unix)]
    fn a_cancel_kills_what_ignores_term_once_the_grace_is_over() {
        // Ready once TERM is ignored, so the TERM does not come first, and
        // once its pid is written, so the TERM does not stop that.
        let (out, pid) = run_writing_a_pid(
            r#"( trap '' TERM; while [ ! -s "$PIDFILE" ]; do sleep 0.01; done
                 echo ready >&2; exec sleep 30 ) >/dev/null &
               echo $! > "$PIDFILE"; wait"#,
            true,
            GRACE + Duration::from_secs(3),
        );
        assert_eq!(out.unwrap_err().to_string(), "cancelled");
        assert!(gone_within(pid, Duration::from_secs(1)));
    }

    #[test]
    #[cfg(unix)]
    fn a_cancel_ends_though_the_child_has_left_its_group() {
        // The child joins this process's group, out of reach of its own
        // group's signals, and runs on.
        let (out, pid) = run_writing_a_pid(
            r#"echo $$ > "$PIDFILE"
               exec perl -e 'setpgrp(0, getpgrp(getppid())); print STDERR "ready\n"; sleep 30'"#,
            true,
            GRACE + Duration::from_secs(3),
        );
        assert_eq!(out.unwrap_err().to_string(), "cancelled");
        assert!(gone_within(pid, Duration::from_secs(1)));
    }

    #[test]
    #[cfg(unix)]
    fn a_job_ends_though_a_process_outside_its_group_keeps_writing_to_its_pipes() {
        // `setpgrp` takes the holder out of the child's group, out of reach
        // of the group's signals.
        let (out, pid) = run_writing_a_pid(
            r#"perl -e 'setpgrp; exec @ARGV' sh -c 'while :; do echo x >&2; sleep 0.05; done' &
               echo $! > "$PIDFILE"; printf made"#,
            false,
            LAST_READ + Duration::from_secs(1),
        );
        // SAFETY: a plain kill of the process the test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert_eq!(out.unwrap(), "made");
    }

    #[test]
    #[cfg(unix)]
    fn a_childs_stdout_comes_back_whole_however_it_is_read() {
        // More than one read's worth, written in pieces.
        let out = run_child(
            sh("i=0; while [ $i -lt 40 ]; do head -c 5000 /dev/zero | tr '\\0' a; i=$((i+1)); done"),
            &|| false,
            &|_| {},
        );
        assert_eq!(out.unwrap(), "a".repeat(200_000));
    }

    #[test]
    fn a_chunk_of_stdout_holds_no_more_than_was_read() {
        // A byte a time, as from a child writing in small pieces while its
        // group is stopped and nothing takes the chunks yet.
        struct Bytes(usize);
        impl Read for Bytes {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0 == 0 {
                    return Ok(0);
                }
                self.0 -= 1;
                buf[0] = b'x';
                Ok(1)
            }
        }
        let (tx, rx) = channel();
        send_chunks(Bytes(100), &tx);
        drop(tx);
        let held: usize = rx
            .iter()
            .map(|piped| match piped {
                Piped::Out(bytes) => bytes.capacity(),
                _ => panic!("not a chunk of stdout"),
            })
            .sum();
        assert_eq!(held, 100);
    }

    /// A child's progress lines become its stages, said as a person reads
    /// them; a bar's last line takes it out; other lines pass as they are.
    #[test]
    #[cfg(unix)]
    fn a_childs_progress_lines_become_its_stages() {
        let said = Mutex::new(Vec::new());
        let staged = Mutex::new(Vec::new());
        let p = job::PREFIX;
        let script = format!(
            "echo '{p}{{\"id\":1,\"label\":\"blocks\",\"pos\":12,\"len\":40,\"elapsed_s\":31,\"eta_s\":72,\"done\":false}}' >&2; \
             echo 'a plain line' >&2; \
             echo '{p}{{\"id\":1,\"label\":\"blocks\",\"pos\":40,\"len\":40,\"elapsed_s\":90,\"eta_s\":0,\"done\":true}}' >&2"
        );
        run_child_staged(
            sh(&script),
            &|| false,
            &|l| said.lock().unwrap().push(l.to_string()),
            &|s| staged.lock().unwrap().push(s),
        )
        .unwrap();
        assert_eq!(
            *said.lock().unwrap(),
            [
                "blocks 12/40 (eta 1m12s)",
                "a plain line",
                "blocks 40/40 (eta 0m00s)"
            ]
        );
        let staged = staged.lock().unwrap();
        assert_eq!(staged.len(), 2);
        assert_eq!((staged[0][0].pos, staged[0][0].len), (12, Some(40)));
        assert!(staged[1].is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn a_child_whose_stdout_is_not_utf8_fails_saying_so() {
        let out = run_child(sh(r"printf '\377'"), &|| false, &|_| {});
        assert_eq!(
            out.unwrap_err().to_string(),
            "the child's stdout is not UTF-8"
        );
    }
}
