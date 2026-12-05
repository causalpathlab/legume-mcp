//! The project's folder on a cluster, from any machine: `legume benchmark
//! adopt` links an earlier folder of the project under its name there, and
//! `legume benchmark status --on` reads where a benchmark stands there.
//! Both are a few short shell calls of bash, coreutils and `squeue` on the
//! login node (whose legume may not run there), over one connection
//! closed at the end. A status writes nothing there.

use super::lease::{self, Names};
use super::remote::{Remote, Shell};
use super::slurm::{Census, Site, Slurm};
use crate::command::{flags, refuse, required, usage, Flag};
use crate::project::quote;
use anyhow::{Context, Result};
use std::io::Write;
use std::path::Path;

/// What the status's call prints before the plan.
const PLAN_MARK: &str = "@@plan";

/// `legume benchmark adopt`'s usage.
pub const ADOPT_USAGE: &str = "\
legume benchmark adopt --on REMOTE --from FOLDER

Links FOLDER, a folder of this project's earlier runs in the remote's
folder on the cluster REMOTE, under the project's own name there
(<project>-<id>, legume benchmark run --help), so a run from here, or
from the project at any other path, resumes the runs in FOLDER. The
earlier folder is linked, never moved: its tasks' paths, and with them
their keys and Slurm jobs, stay as they were. Refused when the project's
own folder is there already, apart from FOLDER.";

/// `legume benchmark status`'s usage.
pub const STATUS_USAGE: &str = "\
legume benchmark status NAME [--on REMOTE]

Where benchmark NAME stands. Without --on, from its folder here, as
benchmark_status says it. With --on, on the cluster REMOTE, read there
and changing nothing: who holds its lease (the runner's machine, by a
pseudonym that says nothing of it, its pid, and how long ago its
heartbeat was), and each stage's tasks by state: done, running, queued,
failed (ended, not done), changed (done or queued under another key)
and not started. It runs only bash, coreutils and squeue on the login
node.";

/// `legume benchmark adopt` with `args` (those after `adopt`).
pub fn adopt_main(args: &[String], out: &mut dyn Write) -> Result<()> {
    let flagged = [Flag::once(&["--on"]), Flag::once(&["--from"])];
    let Some(given) = flags(&flagged, args)? else {
        return Ok(writeln!(out, "{ADOPT_USAGE}")?);
    };
    let (mut on, mut from) = (None, None);
    for (flag, v) in given {
        match flag {
            "--on" => on = Some(v.to_string()),
            _ => from = Some(v.to_string()),
        }
    }
    let (on, from) = (required(on, "--on")?, required(from, "--from")?);
    lease::check_folder_name(&from)?;
    let root = crate::project::root().context("finding the project's folder")?;
    let names = super::run::cluster_names(&root)?;
    if names.id.is_none() {
        return Err(refuse(
            "this project has no id, so its folder on a cluster is named for its path \
             here: legume init marks it and gives it one",
        ));
    }
    if from == names.name {
        return Err(refuse(format!("{from} is the project's own folder")));
    }
    let remote = super::remote::named(&on, out)?;
    let shell = Shell::ssh(&remote.ssh);
    let said = adopt(&shell, &remote, &names, &from);
    shell.close();
    writeln!(out, "{}", said?)?;
    Ok(())
}

/// `from` linked as the project's folder `names.name` on `remote`: what
/// to say of it.
fn adopt(shell: &Shell, remote: &Remote, names: &Names, from: &str) -> Result<String> {
    let folder = remote.folder.trim_end_matches('/');
    let (f, name, src) = (quote(folder), quote(&names.name), quote(from));
    let said = shell.check(
        &format!(
            "cd -- {f} 2> /dev/null || {{ echo @@nofrom; exit 0; }}\n\
             if [ ! -d {src} ]; then echo @@nofrom\n\
             elif [ -e {name} ] || [ -L {name} ]; then \
             if [ {name} -ef {src} ]; then echo @@same; else echo @@taken; fi\n\
             else ln -s -- {src} {name} && echo @@linked; fi\n"
        ),
        "linking the earlier folder on the cluster",
    )?;
    let (on, name) = (&remote.name, &names.name);
    match said.trim() {
        "@@linked" => Ok(format!(
            "{name} on {on} now leads to {from}: a run of this project, from any place, \
             resumes its runs there"
        )),
        "@@same" => Ok(format!("{name} on {on} leads to {from} already")),
        "@@taken" => Err(refuse(format!(
            "{name} on {on} is there already, apart from {from}, and may hold runs of its \
             own; nothing was changed. Move it aside by hand first if its runs are not wanted"
        ))),
        "@@nofrom" => Err(refuse(format!("no folder {from} in {folder} on {on}"))),
        other => anyhow::bail!("linking on the cluster: it said {other:?}"),
    }
}

/// `legume benchmark status` with `args` (those after `status`).
pub fn status_main(args: &[String], out: &mut dyn Write) -> Result<()> {
    let (name, rest) = match args.first().map(String::as_str) {
        None | Some("-h" | "--help") => return Ok(writeln!(out, "{STATUS_USAGE}")?),
        Some(s) if s.starts_with('-') => return Err(usage("status needs NAME first")),
        Some(s) => (s, &args[1..]),
    };
    let Some(given) = flags(&[Flag::once(&["--on"])], rest)? else {
        return Ok(writeln!(out, "{STATUS_USAGE}")?);
    };
    let root = crate::project::root().context("finding the project's folder")?;
    let text = match given.first() {
        Some((_, on)) => {
            let remote = super::remote::named(on, out)?;
            remote_status(&root, &remote, name)?
        }
        None => super::mcp::local_status(&root, name)?,
    };
    write!(out, "{text}")?;
    Ok(())
}

/// Where benchmark `name` of the project at `root` stands on `remote`,
/// read there in two short calls that write nothing.
pub(crate) fn remote_status(root: &Path, remote: &Remote, name: &str) -> Result<String> {
    super::spec::benchmark_name(name)?;
    let id = crate::project_id::id(root)?;
    let names = lease::names(root, id.as_deref());
    let shell = Shell::ssh(&remote.ssh);
    let said = read_status(&shell, remote, &names, name);
    shell.close();
    said
}

fn read_status(shell: &Shell, remote: &Remote, names: &Names, name: &str) -> Result<String> {
    let folder = remote.folder.trim_end_matches('/');
    let rel = super::bench_rel(name).display().to_string();
    // The folder, its lease and the plan, in one call; the lease's line
    // ended, whatever it holds.
    let said = shell.check(
        &format!(
            "{}echo\necho {PLAN_MARK}\ncat -- {}/plan.json 2> /dev/null || true\n",
            lease::find_script(folder, names, &rel, false),
            quote(&rel)
        ),
        "finding the project's folder on the cluster",
    )?;
    let (head, plan_text) = said
        .split_once(&format!("\n{PLAN_MARK}\n"))
        .unwrap_or((&said, ""));
    let found = lease::parse_found(head)?;
    let on = &remote.name;
    let Some(found) = found else {
        return Ok(format!(
            "no folder of this project on {on}: neither {} nor {} in {folder}\n",
            names.name, names.old
        ));
    };
    let real = format!("{folder}/{}", found.real);
    let mut said = format!("benchmark {name} on {on}, in {real}\n");
    let held = lease::Lease::parse(&found.lease);
    let runner = match &held {
        None if found.lease.trim().is_empty() => {
            "runner: none holds its lease (none runs it now)".to_string()
        }
        None => format!("runner: its {} cannot be read", lease::LEASE_FILE),
        Some(l) if found.now.saturating_sub(l.at) < lease::STALE_SECS => {
            format!("runner: {}", l.said(found.now))
        }
        Some(l) => format!(
            "runner: {}, stale: that runner is likely gone, and a run with --take-over \
             takes over",
            l.said(found.now)
        ),
    };
    let whose = held
        .map(|l| format!(" ({})", l.whose(lease::here().as_deref())))
        .unwrap_or_default();
    said.push_str(&format!("{runner}{whose}\n"));
    let plan_file = format!("{real}/{rel}/plan.json");
    if plan_text.trim().is_empty() {
        said.push_str("no plan.json there: it was not planned yet\n");
        return Ok(said);
    }
    let plan: super::plan::PlanDoc =
        serde_json::from_str(plan_text).with_context(|| format!("reading {plan_file}"))?;
    if plan.tasks.is_empty() {
        said.push_str("its plan has no tasks\n");
        return Ok(said);
    }
    let site = Site::reading(super::slurm::run_name(&real, name));
    let slurm = Slurm::new(shell.clone(), site, plan.tasks, 0);
    said.push_str(&table(slurm.tasks(), &slurm.census()?));
    Ok(said)
}

/// Each stage's tasks by state, in the plan's order, and their total.
fn table(tasks: &[super::plan::Task], census: &[Census]) -> String {
    let mut stages: Vec<(&str, [usize; Census::ALL.len()])> = Vec::new();
    for (t, c) in tasks.iter().zip(census) {
        let at = match stages.iter().position(|(s, _)| *s == t.stage) {
            Some(at) => at,
            None => {
                stages.push((&t.stage, [0; Census::ALL.len()]));
                stages.len() - 1
            }
        };
        stages[at].1[*c as usize] += 1;
    }
    if stages.len() > 1 {
        let mut total = [0; Census::ALL.len()];
        for (_, n) in &stages {
            total.iter_mut().zip(n).for_each(|(t, n)| *t += n);
        }
        stages.push(("total", total));
    }
    let row = |label: &str, n: &[usize]| -> Vec<String> {
        let all = n.iter().sum::<usize>().to_string();
        [label.to_string(), all]
            .into_iter()
            .chain(n.iter().map(usize::to_string))
            .collect()
    };
    let mut rows = vec![["stage", "tasks"]
        .into_iter()
        .chain(Census::ALL.iter().map(|c| c.word()))
        .map(str::to_string)
        .collect::<Vec<_>>()];
    rows.extend(stages.iter().map(|(s, n)| row(s, n)));
    let widths: Vec<usize> = (0..rows[0].len())
        .map(|i| rows.iter().map(|r| r[i].len()).max().unwrap_or(0))
        .collect();
    rows.iter()
        .map(|r| {
            let cells: Vec<String> = r
                .iter()
                .zip(&widths)
                .enumerate()
                .map(|(i, (c, w))| match i {
                    0 => format!("{c:<w$}"),
                    _ => format!("{c:>w$}"),
                })
                .collect();
            format!("{}\n", cells.join("  ").trim_end())
        })
        .collect()
}
