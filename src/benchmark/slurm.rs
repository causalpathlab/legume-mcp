//! The Slurm executor: a benchmark's tasks run as Slurm array tasks on a
//! cluster, each under the wrapper (`legume benchmark task`), driven
//! through a [`Shell`] from wherever the runner is.
//!
//! - **Ahead.** The pool launches a task once its upstream is launched
//!   ([`Executor::queues_ahead`]), so a whole plan goes in at once. Tasks
//!   of one stage, method and shape (threads, memory, timeout) go in as
//!   one array job, of at most the cluster's MaxArraySize tasks (else
//!   `max_array`), its method's `max_running` the array's `%K` throttle,
//!   held by `--dependency=afterany` until the array jobs of the tasks it
//!   reads have ended. A task queued behind one that did not end done is
//!   cancelled while pending ([`Executor::cancel_queued`]) and ends at
//!   once; the wrapper refuses one whose upstream is not done.
//! - **Launch.** A list of their ids
//!   is written beside the benchmark, named by the run and its content
//!   (`slurm/<run>-<key>.tasks`, so a list an earlier array job still
//!   reads is never rewritten with other lines), and array task `i` runs
//!   the task on line `i`. An earlier attempt in a task's folder is moved
//!   aside whole, to `.attempts/<id>.<n>` beside it, never written over
//!   (they are kept, outputs and all, until removed by hand); each array
//!   task's Slurm log is named by its job id and index. Every array job
//!   is named for the run, so the runner finds its own and no one else's. Once every array job is in,
//!   each task's folder gets `slurm.json`: its array job and index. One
//!   shell call submits a whole launch.
//! - **Poll.** One shell call per round: `squeue` for the run's array
//!   jobs (a pending range is one line, however many tasks it holds,
//!   printed whole by `SLURM_BITSTR_LEN=0`),
//!   and the `exit.json` of each task the runner has that is not
//!   pending. A task ends when its `exit.json` is there, whatever the
//!   queue says: its `outcome` is the wrapper's. One gone from the queue
//!   without it is lost after [`Slurm::lost_after`].
//! - **Cancel.** `scancel` of the array tasks themselves, never by name.
//!   Slurm sends TERM; the wrapper passes it on and says it stopped.
//!
//! Slurm 17.02 and later: no `--gpus`, and nothing run on the login node
//! but bash, coreutils and Slurm's own commands.

use super::executor::{Ended, Executor, Resumed, TaskExit};
use super::plan::{Placed, Task, ATTEMPTS, PLACED};
use super::pool::{Launch, Live, Outcome};
use super::remote::Shell;
use crate::project::quote;
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// Where and how the run's array jobs go in.
#[derive(Clone, Debug)]
pub struct Site {
    /// `legume` on the cluster's nodes.
    pub legume: String,
    /// The plan's `plan.json` on the cluster.
    pub plan: String,
    /// The folder the run's lists and Slurm logs go in.
    pub slurm_dir: String,
    /// The run's id, every array job's name.
    pub run: String,
    pub partition: Option<String>,
    pub account: Option<String>,
    /// Tasks in one array job at most, besides the cluster's MaxArraySize.
    pub max_array: usize,
    /// Shell lines each poll runs first (the runner's heartbeat, which
    /// prints the lease's lost mark once another runner took it), or
    /// none.
    pub heartbeat: String,
}

impl Site {
    /// The site of run `run`, only to read where its tasks stand
    /// ([`Slurm::census`]): nothing is submitted through it.
    pub(crate) fn reading(run: String) -> Site {
        Site {
            legume: String::new(),
            plan: String::new(),
            slurm_dir: String::new(),
            run,
            partition: None,
            account: None,
            max_array: usize::MAX,
            heartbeat: String::new(),
        }
    }
}

/// The run's name in Slurm, for benchmark `name` in the project's folder
/// `real` there (through any link): the same for every run of it, so a run
/// again, or a status, finds the last one's array jobs. It says nothing of
/// the person or the place.
pub(crate) fn run_name(real: &str, name: &str) -> String {
    let key = super::key::key(format!("{real}\n{name}").as_bytes());
    format!("legume-{}", &key[..12])
}

/// An array task: its array job and index.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Job {
    array_job: String,
    index: usize,
}

impl Job {
    fn id(&self) -> String {
        format!("{}_{}", self.array_job, self.index)
    }
}

/// A task the runner has running.
struct Running {
    job: Job,
    /// When it was first seen gone from the queue without an `exit.json`.
    gone_since: Option<Instant>,
}

/// The Slurm executor over `shell`.
pub struct Slurm {
    shell: Shell,
    site: Site,
    /// The plan's tasks, by index.
    tasks: Vec<Task>,
    /// The plan's grace, between TERM and KILL.
    grace_secs: u64,
    running: BTreeMap<usize, Running>,
    /// The array tasks the last poll saw pending, whose files are not
    /// looked at.
    pending: HashSet<Job>,
    /// Each array job whose pending range the last poll saw cut short, and
    /// the last index it showed: a task past it may be pending, and its
    /// files are looked at.
    cut: HashMap<String, usize>,
    /// The array jobs the last poll that read the queue saw in it, once
    /// one has.
    queued_arrays: Option<HashSet<String>>,
    /// The array tasks launched since the last poll that read the queue:
    /// pending, as far as anyone knows, so their files are not looked at.
    fresh: HashSet<Job>,
    /// The last array job of each capped method (stage, method): the next
    /// one waits for it, so the method's tasks never run more than its
    /// `max_running` at once.
    capped_last: HashMap<(String, Option<String>), String>,
    /// Each task's index in the plan, by id.
    index: HashMap<String, usize>,
    /// The most tasks one array job takes: the cluster's MaxArraySize,
    /// once read, else `site.max_array`.
    max_array: Option<usize>,
    /// Tasks a person stopped: one lost is stopped, not lost.
    stopping: HashSet<usize>,
    /// Of `stopping`, those cancelled before the last poll saw them start,
    /// or that cannot run: one gone from the queue ends at once, its
    /// `exit.json` (if any) not waited for.
    ends_when_gone: HashSet<usize>,
    /// Array tasks resume found queued for a task under another key.
    stale: Vec<Job>,
    /// How long a task gone from the queue without an `exit.json` is
    /// waited for (a shared filesystem may show a new file late).
    pub lost_after: Duration,
}

impl Slurm {
    /// The executor of the plan's `tasks`, with its `grace_secs`, at
    /// `site`, through `shell`.
    pub fn new(shell: Shell, site: Site, tasks: Vec<Task>, grace_secs: u64) -> Self {
        Slurm {
            shell,
            site,
            grace_secs,
            index: tasks
                .iter()
                .enumerate()
                .map(|(i, t)| (t.id.clone(), i))
                .collect(),
            tasks,
            running: BTreeMap::new(),
            pending: HashSet::new(),
            cut: HashMap::new(),
            queued_arrays: None,
            fresh: HashSet::new(),
            capped_last: HashMap::new(),
            max_array: None,
            stopping: HashSet::new(),
            ends_when_gone: HashSet::new(),
            stale: Vec::new(),
            lost_after: LOST_AFTER,
        }
    }

    /// On resume, one shell call: the tasks done in an earlier run (their
    /// `done.json` has the task's key), and the tasks of an earlier run
    /// still in the queue (`slurm.json` names an array task the queue
    /// has, and no `exit.json` says it ended), which are adopted. A task
    /// done, or still queued, for another key is rekeyed; one still
    /// queued is kept for [`Executor::cancel_rekeyed`].
    fn resumed(&mut self) -> Result<Resumed> {
        let (poll, files) = self.read_tasks()?;
        let mut resumed = Resumed::default();
        let mut watched = Vec::new();
        for (i, t) in self.tasks.iter().enumerate() {
            let f = files.get(&i);
            let done = f
                .and_then(|f| f.done.as_deref())
                .and_then(|j| super::plan::done_key(j.as_bytes()));
            if done.as_deref() == Some(t.key.as_str()) {
                resumed.done.push(i);
                continue;
            }
            let placed = placed(placement(f).as_ref(), &poll, t);
            if done.is_some() || matches!(placed, Some((_, false))) {
                resumed.rekeyed.push(i);
            }
            match placed {
                Some((job, true)) => watched.push((i, job)),
                Some((job, false)) => self.stale.push(job),
                None => {}
            }
        }
        for (i, job) in watched {
            self.watch(i, job);
            resumed.adopted.push(i);
        }
        self.pending = poll.pending;
        self.cut = poll.cut;
        Ok(resumed)
    }

    /// `script`, which starts with the lease's heartbeat, run: what it
    /// printed, or [`super::lease::LeaseLost`] when the lease is gone.
    fn beat(&self, script: &str) -> Result<String> {
        let ran = self.shell.run(script)?;
        if !ran.ok() {
            bail!("polling Slurm: {}", ran.stderr.trim());
        }
        if ran.stdout.lines().any(|l| l == super::lease::LOST_MARK) {
            return Err(super::lease::LeaseLost.into());
        }
        Ok(ran.stdout)
    }

    /// The plan's tasks.
    pub(crate) fn tasks(&self) -> &[Task] {
        &self.tasks
    }

    /// Where each task stands on the cluster, read as resume reads it, in
    /// one shell call that changes nothing ([`Census`]).
    pub(crate) fn census(&self) -> Result<Vec<Census>> {
        let (poll, files) = self.read_tasks()?;
        Ok(self
            .tasks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let f = files.get(&i);
                let done = f
                    .and_then(|f| f.done.as_deref())
                    .and_then(|j| super::plan::done_key(j.as_bytes()));
                let p = placement(f);
                match (done, placed(p.as_ref(), &poll, t)) {
                    (Some(k), _) if k == t.key => Census::Done,
                    (_, Some((job, true))) if poll.queued.contains(&job) => Census::Running,
                    (_, Some((_, true))) => Census::Queued,
                    (Some(_), _) | (_, Some((_, false))) => Census::Changed,
                    // Placed under another key and gone from the queue:
                    // of the spec as it was.
                    _ if p.as_ref().is_some_and(|p| p.key != t.key) => Census::Changed,
                    // Ended, or placed and gone from the queue without an
                    // exit.json (its node failed, or it was cancelled).
                    _ if f.is_some_and(|f| f.exit || f.slurm.is_some()) => Census::Ended,
                    _ => Census::NotStarted,
                }
            })
            .collect())
    }

    /// The queue, and the files of every task, read in one call: the
    /// same size for any number of tasks, one `find` at the tasks' depth
    /// under their common folder, and one `awk` that prints each file
    /// found.
    fn read_tasks(&self) -> Result<(Poll, HashMap<usize, TaskFiles>)> {
        let root = common_folder(self.tasks.iter().map(|t| t.dir.as_path()))
            .context("a plan with no tasks")?;
        let depths = self.tasks.iter().map(|t| {
            t.dir
                .strip_prefix(&root)
                .map_or(0, |d| d.components().count())
        });
        let (min, max) = depths.fold((usize::MAX, 0), |(a, b), d| (a.min(d), b.max(d)));
        let script = format!(
            "{}find {} -mindepth {} -maxdepth {} -path '*/{ATTEMPTS}/*' -prune -o \
             \\( -name done.json -o -name slurm.json -o -name exit.json \\) -type f -print0 2>/dev/null | xargs -0 -r awk 'FNR == 1 \
             {{ if (NR > 1) print \"\"; printf \"f\\t%s\\t\", FILENAME }} {{ printf \"%s\", $0 }} \
             END {{ if (NR > 0) print \"\" }}'\nexit 0\n",
            squeue_line(&self.site.run),
            quote(&root.display().to_string()),
            min + 1,
            max + 1
        );
        let ran = self.shell.run(&script)?;
        let poll = parse_poll(&ran.stdout);
        if !ran.ok() || !poll.queue_ok {
            bail!(
                "reading the benchmark's tasks on the cluster: {}",
                ran.stderr.trim()
            );
        }
        let files = task_files(&ran.stdout, &self.tasks);
        Ok((poll, files))
    }

    /// The most tasks one array job takes: the cluster's MaxArraySize, read
    /// once ([`DEFAULT_MAX_ARRAY`] when the cluster does not say), and at
    /// most `site.max_array`.
    fn max_array(&mut self) -> Result<usize> {
        if let Some(n) = self.max_array {
            return Ok(n);
        }
        let ran = self
            .shell
            .run("scontrol show config 2> /dev/null | sed -n 's/^MaxArraySize *= *//p'")?;
        let n = ran
            .stdout
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|&n| ran.ok() && n > 0)
            .unwrap_or(DEFAULT_MAX_ARRAY)
            .min(self.site.max_array);
        self.max_array = Some(n);
        Ok(n)
    }

    /// Those of `tasks` watched here whose array task the last poll saw
    /// pending.
    fn unstarted_of(&self, tasks: &[usize]) -> Vec<usize> {
        tasks
            .iter()
            .copied()
            .filter(|i| {
                self.running
                    .get(i)
                    .is_some_and(|r| self.pending.contains(&r.job) || past_cut(&self.cut, &r.job))
            })
            .collect()
    }

    /// Task `i` watched as array task `job`.
    fn watch(&mut self, i: usize, job: Job) {
        self.running.insert(
            i,
            Running {
                job,
                gone_since: None,
            },
        );
    }

    fn task(&self, i: usize) -> Result<&Task> {
        self.tasks
            .get(i)
            .with_context(|| format!("no task {i} in the plan"))
    }

    /// `sbatch` of an array job of `n` tasks of `t`'s shape and method
    /// whose list is `list`, its logs `name`, held until the array jobs
    /// `after` (ids, or the shell variables that hold them) end.
    fn sbatch(&self, t: &Task, n: usize, list: &str, name: &str, after: &[String]) -> String {
        let s = &self.site;
        // The wrapper's timeout and grace go first; Slurm's --time is
        // only a backstop, a few minutes after.
        let minutes = (t.timeout_secs + self.grace_secs).div_ceil(60) + 5;
        let wrap = format!(
            "exec {} benchmark task --plan {} --list {}",
            quote(&s.legume),
            quote(&s.plan),
            quote(list)
        );
        // At most max_running of the array at once, by Slurm's throttle;
        // after its upstream arrays have ended, whatever their end.
        let throttle = t.max_running.map(|k| format!("%{k}")).unwrap_or_default();
        let after = if after.is_empty() {
            String::new()
        } else {
            format!(" --dependency=afterany:{}", after.join(":"))
        };
        let mut args = format!(
            "sbatch --parsable --job-name={} --array=0-{}{throttle}{after} --cpus-per-task={}{} \
             --time={minutes} --open-mode=append --output={} --wrap={}",
            quote(&s.run),
            n - 1,
            t.threads,
            mem_flag(t.mem_gb),
            quote(&format!("{}/{name}_%A_%a.log", s.slurm_dir)),
            quote(&wrap)
        );
        args.push_str(&place_flags(s.partition.as_deref(), s.account.as_deref()));
        args
    }
}

/// The `--mem` flag for a task of `mem_gb`, with a space before it; none
/// for 0, a task whose memory is not counted, which then gets the
/// partition's default.
fn mem_flag(mem_gb: f64) -> String {
    if mem_gb > 0.0 {
        format!(" --mem={}M", (mem_gb * 1024.0).ceil() as u64)
    } else {
        String::new()
    }
}

/// The `--partition` and `--account` flags of `srun` or `sbatch`, each
/// with a space before it; nothing for one not given.
fn place_flags(partition: Option<&str>, account: Option<&str>) -> String {
    let mut f = String::new();
    for (flag, v) in [("--partition", partition), ("--account", account)] {
        if let Some(v) = v {
            let _ = write!(f, " {flag}={}", quote(v));
        }
    }
    f
}

/// `<array job>_<index>`.
fn parse_job(s: &str) -> Result<Job> {
    let (array_job, index) = s
        .split_once('_')
        .with_context(|| format!("{s:?} is not <array job>_<index>"))?;
    let index = index
        .parse()
        .with_context(|| format!("{s:?}: the index is a number"))?;
    if array_job.is_empty() || !array_job.bytes().all(|b| b.is_ascii_digit()) {
        bail!("{s:?}: the array job id is a number");
    }
    Ok(Job {
        array_job: array_job.to_string(),
        index,
    })
}

/// A pending range as `squeue` prints it, `<array job>_[1-3,5,8-12:2%2]`.
struct Range {
    array_job: String,
    jobs: Vec<Job>,
    /// A range cut short (no closing `]`, or `...`): the last index it
    /// shows; any later one may be pending too.
    cut_after: Option<usize>,
}

/// The array tasks of a pending range; `None` when the line is not one.
fn parse_range(s: &str) -> Option<Range> {
    let (array_job, rest) = s.split_once("_[")?;
    let closed = rest.strip_suffix(']');
    let cut = closed.is_none() || rest.contains("...");
    // `%N` is the array job's throttle, not an index.
    let spec = closed.unwrap_or(rest).split('%').next()?;
    let mut parts: Vec<&str> = spec
        .split(',')
        .filter(|p| !p.is_empty() && *p != "...")
        .collect();
    if closed.is_none() && !spec.ends_with(',') {
        // The last part may itself be cut (`26-3` of `26-34`).
        parts.pop();
    }
    let mut jobs = Vec::new();
    for part in parts {
        let (bounds, step) = part.split_once(':').unwrap_or((part, "1"));
        let (a, b) = bounds.split_once('-').unwrap_or((bounds, bounds));
        let step = step.parse::<usize>().ok().filter(|&k| k > 0)?;
        for index in (a.parse::<usize>().ok()?..=b.parse::<usize>().ok()?).step_by(step) {
            jobs.push(Job {
                array_job: array_job.to_string(),
                index,
            });
        }
    }
    let cut_after = cut.then(|| jobs.iter().map(|j| j.index).max().unwrap_or(0));
    Some(Range {
        array_job: array_job.to_string(),
        jobs,
        cut_after,
    })
}

/// The files of one task's folder that resume reads.
#[derive(Default)]
struct TaskFiles {
    done: Option<String>,
    slurm: Option<String>,
    exit: bool,
}

/// The folder every path in `dirs` is under.
fn common_folder<'a>(
    mut dirs: impl Iterator<Item = &'a std::path::Path>,
) -> Option<std::path::PathBuf> {
    let mut common = dirs.next()?.to_path_buf();
    for d in dirs {
        while !d.starts_with(&common) {
            if !common.pop() {
                break;
            }
        }
    }
    Some(common)
}

/// What a task's `slurm.json` (in its files `f`) says, when no
/// `exit.json` says the task ended.
fn placement(f: Option<&TaskFiles>) -> Option<Placed> {
    f.filter(|f| !f.exit)
        .and_then(|f| f.slurm.as_deref())
        .and_then(|j| serde_json::from_str::<Placed>(j).ok())
}

/// The array task task `t`'s placement `p` ([`placement`]) names, when
/// the queue has it, or may: with whether it was placed under the task's
/// key.
fn placed(p: Option<&Placed>, poll: &Poll, t: &Task) -> Option<(Job, bool)> {
    p.map(|p| {
        let job = Job {
            array_job: p.array_job_id.clone(),
            index: p.index,
        };
        (job, p.key == t.key)
    })
    .filter(|(j, _)| poll.may_be_queued(j))
}

/// Where a task stands on the cluster, as a status reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Census {
    /// Its `done.json` has its key.
    Done,
    /// Its array task runs.
    Running,
    /// Its array task is pending.
    Queued,
    /// It ended (its `exit.json`), not done: failed, stopped or skipped;
    /// or its array task left the queue without one.
    Ended,
    /// Done, or queued, under another key: the spec changed it since.
    Changed,
    /// No attempt of it is there or in the queue.
    NotStarted,
}

impl Census {
    /// Every state, in the order a status lists them: the order they are
    /// declared in, so `state as usize` indexes it.
    pub(crate) const ALL: [Census; 6] = [
        Census::Done,
        Census::Running,
        Census::Queued,
        Census::Ended,
        Census::Changed,
        Census::NotStarted,
    ];

    /// How a status heads it.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Census::Done => "done",
            Census::Running => "running",
            Census::Queued => "queued",
            Census::Ended => "failed",
            Census::Changed => "changed",
            Census::NotStarted => "not-started",
        }
    }
}

/// The `f <path> <text>` lines of a resume, by task: each task's
/// `done.json` and `slurm.json` text and whether its `exit.json` is
/// there. A file in no task's own folder is not the task's.
fn task_files(out: &str, tasks: &[Task]) -> HashMap<usize, TaskFiles> {
    let by_dir: HashMap<&std::path::Path, usize> = tasks
        .iter()
        .enumerate()
        .map(|(i, t)| (t.dir.as_path(), i))
        .collect();
    let mut files: HashMap<usize, TaskFiles> = HashMap::new();
    for line in out.lines() {
        let Some((path, text)) = line.strip_prefix("f\t").and_then(|r| r.split_once('\t')) else {
            continue;
        };
        let path = std::path::Path::new(path);
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            continue;
        };
        let Some(&i) = by_dir.get(dir) else {
            continue;
        };
        let f = files.entry(i).or_default();
        match name.to_str() {
            Some("done.json") => f.done = Some(text.to_string()),
            Some("slurm.json") => f.slurm = Some(text.to_string()),
            Some("exit.json") => f.exit = true,
            _ => {}
        }
    }
    files
}

/// `srun` of `command` on a compute node, as the run's job `run`, with
/// one core and `mem_gb` of memory for at most `minutes`. Its stdin is
/// none: srun passes its own on to the command, and a script fed to bash
/// on stdin would lose its lines after it.
pub fn srun(
    run: &str,
    partition: Option<&str>,
    account: Option<&str>,
    (mem_gb, minutes): (u32, u32),
    command: &str,
) -> String {
    format!(
        "srun --job-name={} --cpus-per-task=1 --mem={mem_gb}G --time={minutes}{} {command} \
         < /dev/null",
        quote(run),
        place_flags(partition, account)
    )
}

/// `squeue` of the run's array jobs, each row a `q` line, or `qfail`.
///
/// `SLURM_BITSTR_LEN=0` prints a pending array's indices whole: by
/// default Slurm cuts the list (`11_[0-4,6-14,16-24,26-34,`) once tasks
/// cancelled from its middle make it long, and the tasks past the cut
/// would read as gone.
fn squeue_line(run: &str) -> String {
    format!(
        "if q=$(SLURM_BITSTR_LEN=0 squeue -h --name={} -o '%i %t'); then \
         printf '%s\\n' \"$q\" | sed 's/^/q /'; else echo qfail; fi\n",
        quote(run)
    )
}

/// How long a task gone from the queue without an `exit.json` is waited
/// for, by default; the wrapper waits as long for an upstream's done.json.
pub const LOST_AFTER: Duration = Duration::from_secs(60);

/// Slurm's own default MaxArraySize, less one: the most tasks an array job
/// takes when the cluster does not say.
const DEFAULT_MAX_ARRAY: usize = 1000;

/// Tasks of one stage, method and shape go in as one array job: a
/// method's tasks share its throttle, and a stage's wait for the same
/// upstream.
type GroupKey = (String, Option<String>, (u32, u64, u64));

/// A task's shape: threads, memory and timeout.
fn shape(t: &Task) -> (u32, u64, u64) {
    (t.threads, t.mem_gb.to_bits(), t.timeout_secs)
}

/// The launch script's start: `set -e`, and `aside`, which reads `<task
/// folder>\t<key>` lines and moves each folder that holds an earlier
/// attempt (anything there but its placement, which the launch writes
/// over) aside whole, as the wrapper's `set_aside` does: shell builtins
/// for each task, programs only for each one moved.
fn aside_fn() -> String {
    format!(
        "set -e\nshopt -s nullglob dotglob extglob\n\
         aside() {{\n  \
         while IFS=$'\\t' read -r d k; do\n    \
         f=(\"$d\"/!({PLACED}))\n    \
         if [ ${{#f[@]}} -gt 0 ]; then\n      \
         a=\"${{d%/*}}/{ATTEMPTS}\"; b=\"${{d##*/}}\"; n=1\n      \
         while [ -e \"$a/$b.$n\" ]; do n=$((n + 1)); done\n      \
         [ -d \"$a\" ] || mkdir -p \"$a\"\n      \
         mv \"$d\" \"$a/$b.$n\"\n    \
         fi\n  \
         done\n\
         }}\n"
    )
}

/// What a launch says of each array job it submitted: `@@group <g> <id>`.
const GROUP: &str = "@@group ";

impl Executor for Slurm {
    fn resume(&mut self) -> Result<Resumed> {
        self.resumed()
    }

    fn cancel_rekeyed(&mut self) -> Result<()> {
        let stale: Vec<String> = self.stale.drain(..).map(|j| quote(&j.id())).collect();
        if stale.is_empty() {
            return Ok(());
        }
        self.shell.check(
            &format!("scancel {} || true", stale.join(" ")),
            "cancelling attempts of tasks rekeyed since",
        )?;
        Ok(())
    }

    fn live(&mut self) -> Result<Live> {
        // The scheduler places memory; the cluster's disk is not watched.
        Ok(Live::default())
    }

    fn queues_ahead(&self) -> bool {
        true
    }

    fn cancel_unrunnable(&mut self, tasks: &[usize]) -> Result<()> {
        self.cancel(tasks)?;
        let watched = tasks.iter().filter(|i| self.running.contains_key(i));
        self.ends_when_gone.extend(watched);
        Ok(())
    }

    fn cancel_queued(&mut self, tasks: &[usize]) -> Result<()> {
        let mut queued = self.unstarted_of(tasks);
        queued.retain(|i| !self.stopping.contains(i));
        self.cancel(&queued)
    }

    fn launch(&mut self, tasks: &[Launch]) -> Result<()> {
        let max_array = self.max_array()?;
        // Groups of one stage, method and shape, in plan order, each cut
        // at max_array.
        let mut sorted: Vec<usize> = tasks.iter().map(|l| l.task).collect();
        sorted.sort_unstable();
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut open: HashMap<GroupKey, usize> = HashMap::new();
        let mut group_of: HashMap<usize, usize> = HashMap::new();
        for i in sorted {
            let t = self.task(i)?;
            let key = (t.stage.clone(), t.method.clone(), shape(t));
            let g = match open.get(&key) {
                Some(&g) if groups[g].len() < max_array => g,
                _ => {
                    open.insert(key, groups.len());
                    groups.push(Vec::new());
                    groups.len() - 1
                }
            };
            groups[g].push(i);
            group_of.insert(i, g);
        }
        // What each group waits for: the array jobs of upstream tasks
        // already in, and the groups of those in this launch; for a capped
        // method, its array job before. An array job the queue no longer
        // has has ended, so is not waited for (Slurm may have forgotten
        // it, and refuse the dependency).
        let mut jobs_after: Vec<BTreeSet<String>> = vec![BTreeSet::new(); groups.len()];
        let mut groups_after: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); groups.len()];
        let mut capped: HashMap<(String, Option<String>), usize> = HashMap::new();
        for (g, members) in groups.iter().enumerate() {
            for &i in members {
                for id in &self.tasks[i].upstream {
                    let Some(&u) = self.index.get(id) else {
                        continue;
                    };
                    if let Some(&h) = group_of.get(&u) {
                        groups_after[g].insert(h);
                    } else if let Some(r) = self.running.get(&u) {
                        jobs_after[g].insert(r.job.array_job.clone());
                    }
                }
            }
            let t = &self.tasks[members[0]];
            if t.max_running.is_some() {
                let method = (t.stage.clone(), t.method.clone());
                match capped.insert(method.clone(), g) {
                    Some(h) => {
                        groups_after[g].insert(h);
                    }
                    None => {
                        if let Some(j) = self.capped_last.get(&method) {
                            jobs_after[g].insert(j.clone());
                        }
                    }
                }
            }
            if let Some(queued) = &self.queued_arrays {
                jobs_after[g].retain(|j| queued.contains(j));
            }
        }
        // Each group after those it waits for: upstream tasks are before
        // their downstream in the plan, so this ends.
        let mut order: Vec<usize> = Vec::with_capacity(groups.len());
        let mut placed = vec![false; groups.len()];
        while order.len() < groups.len() {
            let before = order.len();
            for (g, after) in groups_after.iter().enumerate() {
                if !placed[g] && after.iter().all(|&h| placed[h]) {
                    placed[g] = true;
                    order.push(g);
                }
            }
            if order.len() == before {
                bail!("the launch's array jobs wait for each other");
            }
        }
        let s = &self.site;
        let mut script = format!("{}mkdir -p {}\n", aside_fn(), quote(&s.slurm_dir));
        let mut placed = String::new();
        for &g in &order {
            let members = &groups[g];
            let group: Vec<&Task> = members.iter().map(|&i| &self.tasks[i]).collect();
            let after: Vec<String> = jobs_after[g]
                .iter()
                .cloned()
                .chain(groups_after[g].iter().map(|h| format!("${{jid_{h}}}")))
                .collect();
            let ids: String = group.iter().map(|t| format!("{}\n", t.id)).collect();
            // Each task's folder and key, a line each.
            let entries: Vec<String> = group
                .iter()
                .map(|t| format!("{}\t{}", t.dir.display(), t.key))
                .collect();
            let entries = entries.join("\n");
            let key = super::key::key(format!("{ids}{entries}").as_bytes());
            let name = format!("{}-{}", s.run, &key[..12]);
            let list = format!("{}/{name}.tasks", s.slurm_dir);
            // Earlier attempts moved aside, then the folders made.
            let _ = writeln!(
                script,
                "e_{g}={}\n\
                 aside <<< \"$e_{g}\"\n\
                 printf '%s\\n' \"$e_{g}\" | cut -f1 | xargs -d '\\n' mkdir -p\n\
                 printf '%s' {} > {}\n\
                 jid_{g}=$({})\njid_{g}=${{jid_{g}%%;*}}\necho \"{GROUP}{g} $jid_{g}\"",
                quote(&entries),
                quote(&ids),
                quote(&list),
                self.sbatch(group[0], group.len(), &list, &name, &after)
            );
            // Written once every array job is in, so a launch that fails
            // leaves none naming a job it cancels.
            let _ = writeln!(
                placed,
                "i=0\nwhile IFS=$'\\t' read -r d k; do\n  \
                 printf '{{\"array_job_id\": \"%s\", \"index\": %d, \"key\": \"%s\"}}\\n' \
                 \"$jid_{g}\" \"$i\" \"$k\" > \"$d/{PLACED}\"\n  i=$((i + 1))\ndone <<< \"$e_{g}\""
            );
        }
        script.push_str(&placed);
        let ran = self.shell.run(&script)?;
        let mut jids: Vec<Option<String>> = vec![None; groups.len()];
        for line in ran.stdout.lines() {
            let Some((g, jid)) = line.strip_prefix(GROUP).and_then(|r| r.split_once(' ')) else {
                continue;
            };
            if let Some(slot) = g.parse::<usize>().ok().and_then(|g| jids.get_mut(g)) {
                *slot = Some(jid.to_string()).filter(|j| !j.is_empty());
            }
        }
        let Some(jids) = jids
            .iter()
            .cloned()
            .collect::<Option<Vec<String>>>()
            .filter(|_| ran.ok())
        else {
            // All or none: what went in is cancelled.
            let given: Vec<String> = jids.iter().flatten().map(|j| quote(j)).collect();
            if !given.is_empty() {
                let _ = self.shell.run(&format!("scancel {}", given.join(" ")));
            }
            bail!(
                "submitting {} array job(s): {}",
                groups.len(),
                ran.stderr.trim()
            );
        };
        for (method, g) in capped {
            self.capped_last.insert(method, jids[g].clone());
        }
        for (members, array_job) in groups.iter().zip(jids) {
            for (index, &i) in members.iter().enumerate() {
                let job = Job {
                    array_job: array_job.clone(),
                    index,
                };
                self.fresh.insert(job.clone());
                self.watch(i, job);
            }
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<Vec<Ended>> {
        if self.running.is_empty() {
            // Nothing to ask the queue: the heartbeat alone, if any.
            if !self.site.heartbeat.is_empty() {
                self.beat(&self.site.heartbeat)?;
            }
            return Ok(Vec::new());
        }
        // The heartbeat, what is queued, then the exit.json of each task
        // that may have one: every line one record.
        let mut script = self.site.heartbeat.clone();
        script.push_str(&squeue_line(&self.site.run));
        for (i, r) in &self.running {
            if self.pending.contains(&r.job) || self.fresh.contains(&r.job) {
                continue;
            }
            let _ = writeln!(
                script,
                "f={}/exit.json; [ -f \"$f\" ] && printf 'x {i} %s\\n' \"$(tr -d '\\n' < \"$f\")\"",
                quote(&self.task(*i)?.dir.display().to_string())
            );
        }
        script.push_str("exit 0\n");
        let poll = parse_poll(&self.beat(&script)?);
        if poll.queue_ok {
            self.queued_arrays = Some(poll.arrays);
            self.pending = poll.pending;
            self.cut = poll.cut;
            self.fresh.clear();
        }
        let now = Instant::now();
        let mut ended = Vec::new();
        for (&i, r) in self.running.iter_mut() {
            // An exit.json still being written on a lagging filesystem is
            // read again next round; one that never reads is waited for
            // as if not there, so the task is lost rather than watched
            // forever.
            // One of another key is an earlier plan's attempt (a task
            // rekeyed since), not this task's end.
            if let Some(exit) = poll
                .exits
                .get(&i)
                .and_then(|text| serde_json::from_str::<TaskExit>(text).ok())
                .filter(|e| self.tasks.get(i).is_some_and(|t| t.key == e.key))
            {
                ended.push(Ended {
                    task: i,
                    outcome: exit.outcome,
                    exit: Some(exit),
                });
                continue;
            }
            // A task past where its range was cut may be pending; not in
            // self.pending, its exit.json is read each round.
            if !poll.queue_ok
                || poll.queued.contains(&r.job)
                || self.pending.contains(&r.job)
                || past_cut(&self.cut, &r.job)
                || self.fresh.contains(&r.job)
            {
                r.gone_since = None;
                continue;
            }
            let since = *r.gone_since.get_or_insert(now);
            if self.ends_when_gone.contains(&i) || now.duration_since(since) >= self.lost_after {
                let outcome = if self.stopping.contains(&i) {
                    Outcome::Stopped
                } else {
                    Outcome::Lost
                };
                ended.push(Ended::bare(i, outcome));
            }
        }
        for e in &ended {
            self.running.remove(&e.task);
            self.stopping.remove(&e.task);
            self.ends_when_gone.remove(&e.task);
        }
        Ok(ended)
    }

    fn cancel(&mut self, tasks: &[usize]) -> Result<()> {
        // Only tasks running here are stopping: one marked otherwise would
        // end as stopped, not lost, on a later launch.
        let (ids, jobs): (Vec<usize>, Vec<&Job>) = tasks
            .iter()
            .filter_map(|&i| self.running.get(&i).map(|r| (i, &r.job)))
            .unzip();
        if jobs.is_empty() {
            return Ok(());
        }
        // A job already gone from the queue is no error: it ends by its
        // exit.json.
        let words = ranges(&jobs);
        self.shell
            .check(&format!("scancel {} || true", words.join(" ")), "scancel")?;
        self.ends_when_gone.extend(self.unstarted_of(&ids));
        self.stopping.extend(ids);
        Ok(())
    }
}

/// `jobs` as scancel's words: an array job's tasks as `<id>_[1-3,5]`,
/// one alone as `<id>_<index>`, so a whole plan's tasks take a few words.
fn ranges(jobs: &[&Job]) -> Vec<String> {
    let mut by: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for j in jobs {
        by.entry(&j.array_job).or_default().push(j.index);
    }
    by.into_iter()
        .map(|(array, mut idx)| {
            idx.sort_unstable();
            idx.dedup();
            if let [one] = idx[..] {
                return format!("{array}_{one}");
            }
            let mut runs: Vec<String> = Vec::new();
            let mut k = 0;
            while k < idx.len() {
                let start = idx[k];
                while k + 1 < idx.len() && idx[k + 1] == idx[k] + 1 {
                    k += 1;
                }
                runs.push(if idx[k] == start {
                    start.to_string()
                } else {
                    format!("{start}-{}", idx[k])
                });
                k += 1;
            }
            format!("{array}_[{}]", runs.join(","))
        })
        .collect()
}

/// A poll's output.
#[derive(Default)]
struct Poll {
    /// The array tasks in the queue that are not pending.
    queued: HashSet<Job>,
    /// The pending ones.
    pending: HashSet<Job>,
    /// The array jobs of either.
    arrays: HashSet<String>,
    /// Each task's `exit.json` text, by task index.
    exits: HashMap<usize, String>,
    /// `squeue` answered.
    queue_ok: bool,
    /// Each array job whose pending range came back cut short (see
    /// [`squeue_line`]), and the last index it shows.
    cut: HashMap<String, usize>,
}

impl Poll {
    /// `job` is in the queue, or may be: past where its array's range was cut.
    fn may_be_queued(&self, job: &Job) -> bool {
        self.queued.contains(job) || self.pending.contains(job) || past_cut(&self.cut, job)
    }
}

/// `job` lies past where its array's pending range was cut.
fn past_cut(cut: &HashMap<String, usize>, job: &Job) -> bool {
    cut.get(&job.array_job)
        .is_some_and(|&last| job.index > last)
}

/// `q <job> <state>` lines from `squeue`, or `qfail`; `x <task> <json>`
/// lines, each a task's `exit.json`; other lines are not the poll's.
fn parse_poll(out: &str) -> Poll {
    let mut p = Poll {
        queue_ok: true,
        ..Poll::default()
    };
    for line in out.lines() {
        if line == "qfail" {
            p.queue_ok = false;
        } else if let Some(row) = line.strip_prefix("q ") {
            let mut words = row.split_whitespace();
            let Some(job) = words.next() else {
                continue;
            };
            if let Some((array, _)) = job.split_once('_') {
                if !p.arrays.contains(array) {
                    p.arrays.insert(array.to_string());
                }
            }
            if let Some(range) = parse_range(job) {
                if let Some(last) = range.cut_after {
                    p.cut.insert(range.array_job, last);
                }
                p.pending.extend(range.jobs);
            } else if let Ok(job) = parse_job(job) {
                if words.next() == Some("PD") {
                    p.pending.insert(job);
                } else {
                    p.queued.insert(job);
                }
            }
        } else if let Some((i, json)) = line.strip_prefix("x ").and_then(|r| r.split_once(' ')) {
            if let Ok(i) = i.parse() {
                p.exits.insert(i, json.to_string());
            }
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_whose_memory_is_not_counted_asks_for_none() {
        // Not the 1 MB that Slurm would kill it at.
        assert_eq!(mem_flag(0.0), "");
        assert_eq!(mem_flag(1.0), " --mem=1024M");
        assert_eq!(mem_flag(2.5), " --mem=2560M");
    }

    fn job(array_job: &str, index: usize) -> Job {
        Job {
            array_job: array_job.into(),
            index,
        }
    }

    #[test]
    fn a_poll_reads_the_queue_and_each_exit() {
        let out = "q 10_0 R\nq 10_1 PD\nq 10_[2-3,5%2] PD\nq 11 R\nx 3 {\"exit\": 0}\nx 4\n";
        let p = parse_poll(out);
        assert!(p.queue_ok);
        assert_eq!(p.queued, HashSet::from([job("10", 0)]));
        assert_eq!(
            p.pending,
            HashSet::from([job("10", 1), job("10", 2), job("10", 3), job("10", 5)])
        );
        assert_eq!(p.exits[&3], "{\"exit\": 0}");
        assert!(!p.exits.contains_key(&4));
        assert!(!parse_poll("qfail\n").queue_ok);
    }

    #[test]
    fn a_range_cut_short_is_read_up_to_the_cut() {
        // As Slurm 17.02 prints it: what it shows is pending, and only an
        // index past the last one shown may be.
        let p = parse_poll("q 10_7 R\nq 11_[0-4,6-14,16-24,26-34, PD\nx 3 {\"exit\": 0}\n");
        assert!(p.queue_ok);
        assert!(p.may_be_queued(&job("10", 7)));
        assert!(p.pending.contains(&job("11", 26)));
        assert!(!p.may_be_queued(&job("11", 5)));
        assert!(p.may_be_queued(&job("11", 40)));
        assert!(!p.may_be_queued(&job("12", 0)));
        assert_eq!(p.exits[&3], "{\"exit\": 0}");
        // A part cut in the middle (`26-3` of `26-34`) is not read.
        let p = parse_poll("q 11_[0-4,26-3 PD\n");
        assert_eq!(p.cut["11"], 4);
        assert!(!p.pending.contains(&job("11", 26)));
        assert!(p.may_be_queued(&job("11", 30)));
    }

    #[test]
    fn ranges_cut_with_an_ellipsis_throttled_or_stepped_are_read() {
        let p = parse_poll("q 11_[0-4,...] PD\nq 12_[0-1,...%2] PD\nq 13_[0-8:2,20] PD\n");
        assert_eq!((p.cut["11"], p.cut["12"]), (4, 1));
        assert!(p.may_be_queued(&job("11", 9)) && p.may_be_queued(&job("12", 9)));
        assert!(!p.cut.contains_key("13"));
        let thirteen: HashSet<Job> = [0, 2, 4, 6, 8, 20].map(|i| job("13", i)).into();
        assert!(thirteen.is_subset(&p.pending));
        assert!(!p.pending.contains(&job("13", 3)));
    }

    #[test]
    fn squeue_prints_whole_ranges() {
        assert!(squeue_line("r").contains("SLURM_BITSTR_LEN=0 squeue"));
    }

    #[test]
    fn scancel_takes_each_array_jobs_tasks_as_ranges() {
        let jobs = [
            job("10", 3),
            job("10", 0),
            job("10", 1),
            job("10", 5),
            job("11", 2),
        ];
        let refs: Vec<&Job> = jobs.iter().collect();
        assert_eq!(ranges(&refs), ["10_[0-1,3,5]", "11_2"]);
    }

    #[test]
    fn job_ids_are_an_array_job_and_index() {
        assert_eq!(parse_job("39_7").unwrap(), job("39", 7));
        for bad in ["39", "39_[1-3]", "a_1", "_1"] {
            assert!(parse_job(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_range("39_[4]").unwrap().jobs, vec![job("39", 4)]);
        assert!(parse_range("39_4").is_none() && parse_range("39_[a-2]").is_none());
    }
}
