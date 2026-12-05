//! A project's folder on a cluster, and the lease a runner holds on a
//! benchmark there.
//!
//! - **Folder.** `<base>-<id>` under the remote's folder, `<base>` the
//!   project's folder name and `<id>` its id ([`crate::project_id`]), so
//!   the project opened at another path finds its runs. A project without
//!   an id keeps the name of old, `<base>-<key of its path here>`. The
//!   first run under the id links `<base>-<id>` to that old folder when it
//!   is there, so its runs carry on; `legume benchmark adopt` links
//!   another. A run reads every path through the link, and names its
//!   Slurm jobs for the folder the link leads to, so the jobs and task
//!   keys of a run made under the old name are its own.
//! - **Lease.** `runner.lease` in the benchmark's folder there: one line,
//!   the runner's token, host, machine id ([`machine`]), pid, and the
//!   cluster's time at its last heartbeat. A runner takes it before
//!   planning, renews it while the plan waits and at each poll, and
//!   removes it at its end, each under the same lock. A start is refused
//!   while another holds a fresh one ([`STALE_SECS`]); one gone stale is
//!   taken over only when asked (`--take-over`), or when its runner was on
//!   this machine and is gone. A runner whose lease another took leaves
//!   ([`LeaseLost`]).
//!
//! Each step is one short shell call of bash and coreutils, as the login
//! node has them; what the cluster prints back is read as data only.

use super::remote::Shell;
use crate::command::refuse;
use crate::project::quote;
use anyhow::{bail, Result};
use std::path::Path;

/// The lease's file, in the benchmark's folder on the cluster.
pub(crate) const LEASE_FILE: &str = "runner.lease";

/// A lease whose last heartbeat is older than this, in seconds, is stale:
/// a runner renews it each poll, at most minutes apart.
pub(crate) const STALE_SECS: u64 = 15 * 60;

/// What a poll prints when the lease is no longer this runner's.
pub(crate) const LOST_MARK: &str = "@@lease-lost";

/// The names of a project's folder on a cluster: its own, and the old one
/// (named for its path here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Names {
    /// The project's id, none for one without.
    pub(crate) id: Option<String>,
    pub(crate) name: String,
    pub(crate) old: String,
}

/// The names of the folder on a cluster of the project at `root`, of id
/// `id` (none: the old name).
pub(crate) fn names(root: &Path, id: Option<&str>) -> Names {
    let base = root
        .file_name()
        .map_or("project".into(), |n| n.to_string_lossy().into_owned());
    let old = format!(
        "{base}-{}",
        &super::key::key(root.display().to_string().as_bytes())[..8]
    );
    let name = id.map_or_else(|| old.clone(), |id| format!("{base}-{id}"));
    Names {
        id: id.map(str::to_string),
        name,
        old,
    }
}

/// `name` is one folder's name: not empty, no `/`, not `.` or `..`, and
/// nothing a shell or a terminal reads otherwise.
pub(crate) fn check_folder_name(name: &str) -> Result<()> {
    let bad = name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with('-')
        || name.chars().any(|c| c == '/' || c.is_control());
    if bad {
        return Err(crate::command::usage(format!(
            "{name:?} is not a folder's name: give the name of a folder in the remote's \
             folder, as ls shows it"
        )));
    }
    Ok(())
}

/// The project's folder on a cluster, as a run found it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Found {
    /// The run linked its folder to the old one just now.
    pub(crate) linked: bool,
    /// The old folder is there apart from the project's own.
    pub(crate) other: bool,
    /// The name of the folder its path leads to, through links.
    pub(crate) real: String,
    /// The cluster's time, in seconds since 1970.
    pub(crate) now: u64,
    /// The benchmark's lease as it was, empty for none.
    pub(crate) lease: String,
}

/// The script that finds the project's folder named `n` in the remote's
/// `folder`, and the lease of benchmark `rel` there. When `make`, the
/// folder is made, linked to the old one when only that is there; else
/// nothing is written, and the old name is read when the new is not
/// there.
pub(crate) fn find_script(folder: &str, n: &Names, rel: &str, make: bool) -> String {
    let (f, name, old) = (quote(folder), quote(&n.name), quote(&n.old));
    let enter = if make {
        format!(
            "set -e\nmkdir -p -- {f}\ncd -- {f}\n\
             if [ ! -e {name} ] && [ ! -L {name} ] && [ -d {old} ]; then \
             ln -s -- {old} {name}; echo @@linked; fi\n\
             if [ {name} != {old} ] && [ -d {old} ] && ! [ {name} -ef {old} ]; then \
             echo @@other; fi\n\
             mkdir -p -- {name}\ncd -- {name}\n"
        )
    } else {
        format!(
            "cd -- {f} 2> /dev/null && {{ cd -- {name} 2> /dev/null || cd -- {old} 2> /dev/null; }} \
             || {{ echo @@none; exit 0; }}\n"
        )
    };
    format!(
        "{enter}echo \"@@real $(basename -- \"$(pwd -P)\")\"\necho \"@@now $(date +%s)\"\n\
         echo @@lease\ncat -- {}/{LEASE_FILE} 2> /dev/null || true\n",
        quote(rel)
    )
}

/// What [`find_script`] printed: none when the folder is not there.
pub(crate) fn parse_found(out: &str) -> Result<Option<Found>> {
    let (head, lease) = out.split_once("@@lease\n").unwrap_or((out, ""));
    let mut found = Found {
        lease: lease.trim_end_matches('\n').to_string(),
        ..Found::default()
    };
    let mut now = None;
    for line in head.lines() {
        match line {
            "@@none" => return Ok(None),
            "@@linked" => found.linked = true,
            "@@other" => found.other = true,
            _ => {
                if let Some(r) = line.strip_prefix("@@real ") {
                    found.real = r.to_string();
                } else if let Some(t) = line.strip_prefix("@@now ") {
                    now = t.trim().parse().ok();
                }
            }
        }
    }
    match now {
        Some(now) if !found.real.is_empty() => Ok(Some(Found { now, ..found })),
        _ => bail!("finding the project's folder on the cluster: it said {out:?}"),
    }
}

/// A runner's lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lease {
    pub(crate) token: String,
    pub(crate) host: String,
    /// The runner's machine id, [`NO_MACHINE`] when it had none.
    pub(crate) machine: String,
    pub(crate) pid: u32,
    /// Its last heartbeat, the cluster's time in seconds since 1970.
    pub(crate) at: u64,
}

impl Lease {
    /// The lease a file's `text` holds.
    pub(crate) fn parse(text: &str) -> Option<Lease> {
        let mut w = text.trim().split('\t');
        let lease = Lease {
            token: w.next()?.to_string(),
            host: w.next()?.to_string(),
            machine: w.next()?.to_string(),
            pid: w.next()?.parse().ok()?,
            at: w.next()?.parse().ok()?,
        };
        (w.next().is_none() && !lease.token.is_empty()).then_some(lease)
    }

    /// How it is said: who holds it, and its heartbeat's age at `now`.
    pub(crate) fn said(&self, now: u64) -> String {
        format!(
            "pid {} on {}, its heartbeat {} ago",
            self.pid,
            self.host,
            ago(now.saturating_sub(self.at))
        )
    }
}

/// `secs` as a person says it.
pub(crate) fn ago(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s}s"),
        s if s < 7200 => format!("{}m", s / 60),
        s if s < 172_800 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// What a lease says for a runner on a machine with no id.
pub(crate) const NO_MACHINE: &str = "-";

/// Whether a start may take benchmark `name`'s lease on `on`, held as
/// `held` (empty for none) at the cluster's time `now`, from this machine
/// `here`, its host and id (none: its id not known), where `alive` says
/// whether a pid runs, and `take_over` asked: what it says as it takes
/// it, or the refusal.
pub(crate) fn may_take(
    held: &str,
    now: u64,
    here: Option<(&str, &str)>,
    alive: &dyn Fn(u32) -> bool,
    take_over: bool,
    name: &str,
    on: &str,
) -> Result<Option<String>> {
    if held.trim().is_empty() {
        return Ok(None);
    }
    let Some(l) = Lease::parse(held) else {
        return if take_over {
            Ok(Some(format!(
                "taking over an unreadable {LEASE_FILE} of {name} on {on}"
            )))
        } else {
            Err(refuse(format!(
                "{name} on {on} has a {LEASE_FILE} that cannot be read; if no runner runs it, \
                 run with --take-over (benchmark_start's take_over) to take it over"
            )))
        };
    };
    // The runner was here only when both match: hosts' names repeat
    // (laptops of one make, containers), and machines that share a home
    // folder over the network share the id kept in it.
    if here.is_some_and(|(host, id)| host == l.host && id == l.machine) && !alive(l.pid) {
        return Ok(Some(format!(
            "taking over {name} on {on} from pid {}, gone from this machine",
            l.pid
        )));
    }
    let age = now.saturating_sub(l.at);
    if age < STALE_SECS {
        return Err(refuse(format!(
            "{name} on {on} is run by {}: two runners would submit its tasks twice. \
             Stop it there (legume benchmark stop {name}) or wait for it to end",
            l.said(now)
        )));
    }
    if take_over {
        return Ok(Some(format!(
            "taking over {name} on {on} from {}",
            l.said(now)
        )));
    }
    Err(refuse(format!(
        "{name} on {on} was run by {}, no heartbeat for {} minutes. If that runner is \
         gone, run with --take-over (benchmark_start's take_over) to take it over",
        l.said(now),
        STALE_SECS / 60
    )))
}

/// The lines that take the lock on the lease file `$f`, a folder only one
/// holder makes at a time, trying for a few seconds: `$locked` says
/// whether they did. One left by a holder that died is cleared after a
/// minute.
const LOCK: &str = "locked=0\nfor i in 1 2 3 4 5; do \
     if mkdir -- \"$f.d\" 2> /dev/null; then locked=1; break; fi; \
     find \"$f.d\" -maxdepth 0 -mmin +1 -exec rmdir {} \\; 2> /dev/null || true; sleep 1; done\n";

/// The line that gives the lock back.
const UNLOCK: &str = "rmdir -- \"$f.d\" 2> /dev/null || true\n";

/// This runner's lease on a benchmark's folder there.
pub(crate) struct Held {
    /// The lease's file there.
    file: String,
    token: String,
    host: String,
    machine: String,
}

impl Held {
    /// A new lease on the benchmark at `bench` there, for this runner on
    /// `host`, of id `machine`.
    pub(crate) fn new(bench: &str, host: &str, machine: Option<&str>) -> Held {
        Held {
            file: format!("{bench}/{LEASE_FILE}"),
            token: crate::project_id::fresh(),
            host: host.to_string(),
            machine: machine.unwrap_or(NO_MACHINE).to_string(),
        }
    }

    /// The lines that write this lease, its heartbeat now, to the file
    /// `$f`.
    fn write(&self) -> String {
        format!(
            "printf '%s\\t%s\\t%s\\t%s\\t%s\\n' {} {} {} {} \"$(date +%s)\" > \"$f.$$\" && mv -f -- \"$f.$$\" \"$f\"",
            quote(&self.token),
            quote(&self.host),
            quote(&self.machine),
            std::process::id()
        )
    }

    /// The test, under the lock, that the lease is still this runner's.
    fn ours(&self) -> String {
        format!(
            "[ \"$(cut -f1 -- \"$f\" 2> /dev/null)\" = {} ]",
            quote(&self.token)
        )
    }

    /// The lease taken through `shell` in place of `held` (the file's
    /// text as it was read, empty for none), in one call; refused when
    /// another start changed it since.
    pub(crate) fn take(&self, shell: &Shell, held: &str, name: &str) -> Result<()> {
        // The lock guards the compare and the write, as it guards each
        // heartbeat's.
        let script = format!(
            "f={}\nmkdir -p -- \"$(dirname -- \"$f\")\"\n{LOCK}\
             if [ $locked = 0 ]; then echo @@busy; exit 0; fi\n\
             if [ \"$(cat -- \"$f\" 2> /dev/null)\" = {} ]; then {} && echo @@held; \
             else echo @@moved; fi\n{UNLOCK}",
            quote(&self.file),
            quote(held.trim_end_matches('\n')),
            self.write()
        );
        let said = shell.check(&script, "taking the benchmark's lease on the cluster")?;
        match said.trim() {
            "@@held" => Ok(()),
            _ => Err(refuse(format!(
                "another start of {name} took its lease on the cluster at this moment; \
                 run again to see who holds it"
            ))),
        }
    }

    /// The lines a poll runs first: the heartbeat, when the lease is still
    /// this runner's, else [`LOST_MARK`]; under the lock, so it never
    /// writes over a take-over. While another holds the lock it tries
    /// once only, and leaves it to the next beat.
    pub(crate) fn heartbeat(&self) -> String {
        format!(
            "f={}\nif mkdir -- \"$f.d\" 2> /dev/null; then \
             if {}; then {}; else echo {LOST_MARK}; fi\n{UNLOCK}\
             else find \"$f.d\" -maxdepth 0 -mmin +1 -exec rmdir {{}} \\; 2> /dev/null || true; fi\n",
            quote(&self.file),
            self.ours(),
            self.write()
        )
    }

    /// `command` run with the heartbeat beside it every `every` seconds,
    /// so the lease stays fresh while it waits (a plan's job in the
    /// queue, however long), and once more after it, which says
    /// [`LOST_MARK`] if it was taken meanwhile. The beat stops with the
    /// command, or once the shell that started it is gone (the connection
    /// dropped).
    ///
    /// Stopped, the beat ends between beats, never in one, so it never
    /// leaves its lock behind. The script it goes in may run under
    /// `set -e`, so nothing here may fail: the beat is reaped (`wait`,
    /// which also keeps bash from saying it was terminated) and the trap
    /// that stops it, should the command fail, is cleared once it has
    /// ended, so it never signals a pid used again since.
    pub(crate) fn beside(&self, command: &str, every: u32) -> String {
        let beat = self.heartbeat();
        format!(
            "( stop=\ntrap 'stop=1' TERM\n\
             while [ -z \"$stop\" ] && kill -0 $$ 2> /dev/null; do\n\
             sleep {every} & s=$!\nwait $s || true\n\
             if [ -n \"$stop\" ]; then kill $s 2> /dev/null || true; break; fi\n\
             {beat}done ) < /dev/null > /dev/null 2>&1 &\n\
             beat=$!\ntrap 'kill $beat 2> /dev/null || true' EXIT\n{command}\n\
             kill $beat 2> /dev/null || true\nwait $beat 2> /dev/null || true\ntrap - EXIT\n{beat}"
        )
    }

    /// The lease given up, when it is still this runner's.
    pub(crate) fn release(&self, shell: &Shell) -> Result<()> {
        shell.check(
            &format!(
                "f={}\n{LOCK}if {}; then rm -f -- \"$f\"; fi\n{UNLOCK}",
                quote(&self.file),
                self.ours()
            ),
            "giving up the benchmark's lease on the cluster",
        )?;
        Ok(())
    }
}

/// A runner whose lease on the cluster another runner took.
#[derive(Debug)]
pub(crate) struct LeaseLost;

impl std::fmt::Display for LeaseLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "another runner took over this benchmark's lease on the cluster: this one \
             leaves, and the tasks it launched are that runner's",
        )
    }
}

impl std::error::Error for LeaseLost {}

/// This machine's name, as a lease says it: letters, digits, `.`, `_`
/// and `-` only.
pub(crate) fn host() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is as long as said.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name: String = String::from_utf8_lossy(&buf[..end])
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(64)
        .collect();
    if ok && !name.is_empty() {
        name
    } else {
        "unknown".into()
    }
}

/// This machine's id, a random one kept beside `remotes.toml` (made at
/// its first run on a cluster): none when there is no config folder.
pub(crate) fn machine() -> Option<String> {
    let file = super::remote::config_file()?.parent()?.join("machine");
    let read = || {
        std::fs::read_to_string(&file)
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| crate::project_id::is_id(t))
    };
    if let Some(id) = read() {
        return Some(id);
    }
    std::fs::create_dir_all(file.parent()?).ok()?;
    if file.exists() {
        // Not an id: made anew.
        std::fs::remove_file(&file).ok()?;
    }
    // Made by one start only: a second at this moment reads the first's.
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
    {
        use std::io::Write;
        f.write_all(format!("{}\n", crate::project_id::fresh()).as_bytes())
            .ok()?;
    }
    read()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;

    fn take(held: &str, alive: bool, take_over: bool) -> Result<Option<String>> {
        may_take(
            held,
            NOW,
            Some(("HOST1", "M1")),
            &|_| alive,
            take_over,
            "N1",
            "REMOTE1",
        )
    }

    fn line(machine: &str, at: u64) -> String {
        line_on("HOST2", machine, at)
    }

    fn line_on(host: &str, machine: &str, at: u64) -> String {
        format!("T1\t{host}\t{machine}\t42\t{at}")
    }

    #[test]
    fn two_roots_that_share_an_id_name_one_folder_and_one_without_keeps_the_old_name() {
        let a = names(Path::new("/A1/P1"), Some("0123456789abcdef"));
        let b = names(Path::new("/B1/P1"), Some("0123456789abcdef"));
        assert_eq!(a.name, b.name);
        assert_eq!(a.name, "P1-0123456789abcdef");
        assert_ne!(a.old, b.old, "the old names differ by the path");
        let none = names(Path::new("/A1/P1"), None);
        assert_eq!(none.name, none.old);
        assert_eq!(none.old, a.old);
        assert!(
            none.old.starts_with("P1-") && none.old.len() == 11,
            "{none:?}"
        );
    }

    #[test]
    fn a_fresh_lease_of_another_runner_is_refused_and_a_stale_one_taken_over_only_when_asked() {
        assert_eq!(take("", true, false).unwrap(), None, "none held");
        let fresh = line("M2", NOW - 60);
        for over in [false, true] {
            let e = take(&fresh, true, over).unwrap_err();
            assert!(format!("{e}").contains("pid 42 on HOST2"), "{e}");
        }
        let stale = line("M2", NOW - STALE_SECS - 1);
        let e = take(&stale, true, false).unwrap_err();
        assert!(format!("{e}").contains("--take-over"), "{e}");
        assert!(take(&stale, true, true).unwrap().is_some());
        // This machine's, its pid gone: taken back, fresh or not.
        let here = line_on("HOST1", "M1", NOW);
        assert!(take(&here, false, false).unwrap().is_some());
        assert!(take(&here, true, false).is_err());
        // Another machine's of the same host name, or of none: not.
        assert!(take(&line_on("HOST1", "M2", NOW), false, false).is_err());
        assert!(take(&line_on("HOST1", NO_MACHINE, NOW), false, false).is_err());
        // Of the same machine id on another host (a home folder shared
        // over the network): its runner may be alive there.
        assert!(take(&line("M1", NOW), false, false).is_err());
        let unknown = may_take(&here, NOW, None, &|_| false, false, "N1", "R1");
        assert!(unknown.is_err(), "this machine's id not known");
        // One that cannot be read: only when asked.
        assert!(take("garbage", true, false).is_err());
        assert!(take("garbage", true, true).unwrap().is_some());
    }

    #[test]
    fn a_lease_reads_back_as_written_and_nothing_else_reads() {
        let l = Lease::parse(&format!("{}\n", line("M1", 7))).unwrap();
        assert_eq!(
            (
                l.token.as_str(),
                l.host.as_str(),
                l.machine.as_str(),
                l.pid,
                l.at
            ),
            ("T1", "HOST2", "M1", 42, 7)
        );
        for bad in [
            "T1\tHOST1\tM1\t42",
            "T1\tHOST1\tM1\tx\t7",
            "T1\tHOST1\tM1\t42\t7\tmore",
            "\tH\tM\t1\t2",
        ] {
            assert_eq!(Lease::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_folder_name_is_one_name() {
        assert!(check_folder_name("P1-3ac536dc").is_ok());
        for bad in ["", ".", "..", "a/b", "../P1", "-rf", "a\nb"] {
            assert!(check_folder_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn what_the_cluster_says_of_the_folder_is_read() {
        let f = parse_found("@@linked\n@@real P1-old\n@@now 12\n@@lease\nT1\tH\tM\t1\t2\n")
            .unwrap()
            .unwrap();
        assert!(f.linked && !f.other);
        assert_eq!(
            (f.real.as_str(), f.now, f.lease.as_str()),
            ("P1-old", 12, "T1\tH\tM\t1\t2")
        );
        assert_eq!(parse_found("@@none\n").unwrap(), None);
        assert!(parse_found("bash: oops\n").is_err());
    }

    /// The scripts against a folder here: the project's folder made and
    /// linked to the old one, then taken, renewed, lost and given up.
    #[test]
    fn the_folder_is_linked_to_the_old_one_and_the_lease_taken_renewed_and_given_up() {
        let d = tempfile::tempdir().unwrap();
        let folder = d.path().display().to_string();
        let shell = Shell::local();
        let n = Names {
            id: Some("ID1".into()),
            name: "P1-ID1".into(),
            old: "P1-OLD1".into(),
        };
        std::fs::create_dir_all(d.path().join("P1-OLD1/results/benchmarks/N1")).unwrap();
        let rel = "results/benchmarks/N1";
        // Read only: the old one, while the new is not there.
        let ro = parse_found(
            &shell
                .check(&find_script(&folder, &n, rel, false), "find")
                .unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ro.real, "P1-OLD1");
        assert!(!d.path().join("P1-ID1").exists());
        let found = parse_found(
            &shell
                .check(&find_script(&folder, &n, rel, true), "find")
                .unwrap(),
        )
        .unwrap()
        .unwrap();
        assert!(found.linked && !found.other, "{found:?}");
        assert_eq!(found.real, "P1-OLD1");
        assert_eq!(found.lease, "");
        let bench = format!("{folder}/P1-ID1/{rel}");
        let held = Held::new(&bench, "HOST1", Some("M1"));
        held.take(&shell, &found.lease, "N1").unwrap();
        let file = d.path().join("P1-OLD1").join(rel).join(LEASE_FILE);
        let text = std::fs::read_to_string(&file).unwrap();
        let lease = Lease::parse(&text).unwrap();
        assert_eq!(
            (lease.host.as_str(), lease.machine.as_str(), lease.pid),
            ("HOST1", "M1", std::process::id())
        );
        // A second start that read the lease as empty is refused.
        let other = Held::new(&bench, "HOST2", None);
        assert!(other.take(&shell, "", "N1").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        // The heartbeat renews it, and says when it is lost.
        assert!(!shell
            .check(&held.heartbeat(), "beat")
            .unwrap()
            .contains(LOST_MARK));
        // Taken over, as the lease reads now: the heartbeat rewrote it.
        let now = std::fs::read_to_string(&file).unwrap();
        other.take(&shell, &now, "N1").unwrap();
        assert!(shell
            .check(&held.heartbeat(), "beat")
            .unwrap()
            .contains(LOST_MARK));
        // Given up only by its holder.
        held.release(&shell).unwrap();
        assert!(file.exists());
        other.release(&shell).unwrap();
        assert!(!file.exists());
        // Again: linked already, nothing more.
        let again = parse_found(
            &shell
                .check(&find_script(&folder, &n, rel, true), "find")
                .unwrap(),
        )
        .unwrap()
        .unwrap();
        assert!(!again.linked && !again.other);
        // An old folder apart from the project's own is said.
        let m = Names {
            id: Some("ID2".into()),
            name: "P1-ID2".into(),
            old: "P1-OLD1".into(),
        };
        std::fs::create_dir(d.path().join("P1-ID2")).unwrap();
        let apart = parse_found(
            &shell
                .check(&find_script(&folder, &m, rel, true), "find")
                .unwrap(),
        )
        .unwrap()
        .unwrap();
        assert!(apart.other && !apart.linked);
        assert_eq!(apart.real, "P1-ID2");
    }

    /// A lease in a folder here, and its file.
    fn held_here(d: &Path) -> (Held, std::path::PathBuf, Shell) {
        let bench = d.join("B1");
        std::fs::create_dir_all(&bench).unwrap();
        let held = Held::new(&bench.display().to_string(), "HOST1", Some("M1"));
        let shell = Shell::local();
        held.take(&shell, "", "N1").unwrap();
        (held, bench.join(LEASE_FILE), shell)
    }

    #[test]
    fn a_heartbeat_never_writes_over_a_take_over_under_the_lock() {
        let d = tempfile::tempdir().unwrap();
        let (held, file, shell) = held_here(d.path());
        let before = std::fs::read_to_string(&file).unwrap();
        // Another holds the lock (a take-over between its compare and its
        // write): the heartbeat writes nothing, and says nothing lost.
        let lock = d.path().join("B1").join(format!("{LEASE_FILE}.d"));
        std::fs::create_dir(&lock).unwrap();
        std::fs::write(&file, "T2\tHOST2\tM2\t7\t1\n").unwrap();
        let said = shell.check(&held.heartbeat(), "beat").unwrap();
        assert!(!said.contains(LOST_MARK), "{said}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "T2\tHOST2\tM2\t7\t1\n"
        );
        assert!(lock.is_dir(), "another's lock is left");
        // Once it is given back, the heartbeat finds the lease lost.
        std::fs::remove_dir(&lock).unwrap();
        let said = shell.check(&held.heartbeat(), "beat").unwrap();
        assert!(said.contains(LOST_MARK), "{said}");
        assert_ne!(std::fs::read_to_string(&file).unwrap(), before);
        // Release, too, leaves another's lease.
        held.release(&shell).unwrap();
        assert!(file.exists());
    }

    #[test]
    fn a_lease_stays_fresh_while_a_command_waits_and_is_read_again_after() {
        let d = tempfile::tempdir().unwrap();
        let (held, file, shell) = held_here(d.path());
        let f = quote(&file.display().to_string());
        // Its heartbeat set back an hour; the command waits, then reads it.
        let old = std::fs::read_to_string(&file).unwrap();
        let mut w: Vec<&str> = old.trim().split('\t').collect();
        w[4] = "1";
        std::fs::write(&file, format!("{}\n", w.join("\t"))).unwrap();
        let said = shell
            .check(
                &held.beside(&format!("sleep 3; echo \"@@at $(cut -f5 -- {f})\""), 1),
                "plan",
            )
            .unwrap();
        let at: u64 = said
            .lines()
            .find_map(|l| l.strip_prefix("@@at "))
            .unwrap()
            .parse()
            .unwrap();
        assert!(at > 1, "renewed while it waited: {said}");
        assert!(!said.contains(LOST_MARK), "{said}");
        // As the plan runs it, under set -e, with more after it (by which
        // time the shell has reaped the beat): it exits 0, and says
        // nothing of the beat it ended.
        let ran = shell
            .run(&format!(
                "set -e\n{}sleep 1\necho @@after\n",
                held.beside("true", 1)
            ))
            .unwrap();
        assert!(ran.ok(), "{ran:?}");
        assert!(ran.stdout.contains("@@after"), "{ran:?}");
        assert!(!ran.stderr.contains("Terminated"), "{ran:?}");
        // Stopped while it beats, as often as it can: its lock is never
        // left behind, so the next beat, and a take-over, find it free.
        let lock = file.with_file_name(format!("{LEASE_FILE}.d"));
        for _ in 0..5 {
            let ran = shell
                .run(&format!("set -e\n{}", held.beside("sleep 0.3", 0)))
                .unwrap();
            assert!(ran.ok(), "{ran:?}");
            assert!(!lock.exists(), "the lock left behind: {ran:?}");
        }
        // The shell that started it killed (its connection dropped): the
        // beat ends too, so it never keeps a gone runner's lease fresh.
        let pid_file = d.path().join("beat.pid");
        let p = quote(&pid_file.display().to_string());
        let _ = shell.run(&held.beside(&format!("echo $beat > {p}\nkill -9 $$"), 1));
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            !crate::watch::alive(pid)
        });
        assert!(gone, "the beat outlived its shell");
        // Taken over while it waits: said after it.
        let said = shell
            .check(
                &held.beside(&format!("printf 'T2\\tH\\tM\\t1\\t1\\n' > {f}"), 1),
                "plan",
            )
            .unwrap();
        assert!(said.lines().any(|l| l == LOST_MARK), "{said}");
    }
}
