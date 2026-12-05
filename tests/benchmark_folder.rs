#![cfg(unix)]
//! The project's folder on a cluster, against stand-in ssh and squeue with
//! a "cluster" folder beside the project: a run refused while another
//! runner holds the benchmark's lease, a copied project refused, an earlier
//! folder adopted, and a status read there that changes nothing. None of
//! it runs a task, so it runs where the wrapper does not.

#[path = "common/fake_slurm.rs"]
mod fake_slurm;

use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const ID: &str = "0123456789abcdef";
const SPEC: &str = r#"{"name": "N1", "seeds": {"n": 1, "base": 1},
  "stages": [{"name": "sim", "run": ["TOOL1", "-o", "{out}/sim"], "makes": ["sim.tsv"]}]}"#;

struct World {
    dir: tempfile::TempDir,
}

impl World {
    /// A project P1 with id [`ID`], a cluster folder, and remote REMOTE1.
    fn new() -> Self {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
        };
        fake_slurm::install(&w.root().join("bin"), &w.state());
        std::fs::create_dir_all(w.cluster()).unwrap();
        w.mark(&w.project());
        std::fs::write(w.project().join("spec.json"), SPEC).unwrap();
        w.remote(None);
        w
    }

    /// Remote REMOTE1 in `remotes.toml`: the cluster folder, and `bin`,
    /// where its tools are, when given.
    fn remote(&self, bin: Option<&Path>) {
        let remotes = self.root().join("config/remotes.toml");
        std::fs::create_dir_all(remotes.parent().unwrap()).unwrap();
        let bin = bin.map_or(String::new(), |b| format!("bin = \"{}\"\n", b.display()));
        std::fs::write(
            remotes,
            format!(
                "[REMOTE1]\nssh = \"HOST1\"\nfolder = \"{}\"\n{bin}partition = \"PART1\"\n",
                self.cluster().display()
            ),
        )
        .unwrap();
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn state(&self) -> PathBuf {
        self.root().join("state")
    }

    fn project(&self) -> PathBuf {
        self.root().join("P1")
    }

    fn cluster(&self) -> PathBuf {
        self.root().join("cluster")
    }

    /// The benchmark's folder on the cluster, under the project's id.
    fn bench(&self) -> PathBuf {
        self.cluster()
            .join(format!("P1-{ID}"))
            .join("results/benchmarks/N1")
    }

    /// `p` marked as a project of id [`ID`], seen there.
    fn mark(&self, p: &Path) {
        std::fs::create_dir_all(p.join(".legume")).unwrap();
        std::fs::write(p.join(".legume/id"), format!("{ID}\n")).unwrap();
        std::fs::write(p.join(".legume/roots"), format!("{}\n", p.display())).unwrap();
    }

    /// legume with `args`, in project `p`, against the stand-ins.
    fn legume_in(&self, p: &Path, args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.root().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(env!("CARGO_BIN_EXE_legume"))
            .args(args)
            .current_dir(p)
            .env("PATH", path)
            .env("FAKE_SLURM", self.state())
            .env("LEGUME_REMOTES", self.root().join("config/remotes.toml"))
            .env("LEGUME_MCP_PROJECT", p)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn legume(&self, args: &[&str]) -> Output {
        self.legume_in(&self.project(), args)
    }

    fn run(&self) -> Output {
        self.legume(&["benchmark", "run", "spec.json", "--on", "REMOTE1"])
    }

    fn log(&self, name: &str) -> String {
        std::fs::read_to_string(self.state().join(name)).unwrap_or_default()
    }

    /// A lease on the benchmark there, of a runner on `host` whose last
    /// heartbeat was `ago` seconds back.
    fn lease(&self, machine: &str, ago: u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::create_dir_all(self.bench()).unwrap();
        std::fs::write(
            self.bench().join("runner.lease"),
            format!("T9\t{machine}\t42\t{}\n", now - ago),
        )
        .unwrap();
    }
}

fn said(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn a_run_is_refused_while_another_runner_holds_a_fresh_lease() {
    let w = World::new();
    w.lease("HOST2", 30);
    for args in [&[][..], &["--take-over"][..]] {
        let mut all = vec!["benchmark", "run", "spec.json", "--on", "REMOTE1"];
        all.extend_from_slice(args);
        let o = w.legume(&all);
        assert_eq!(o.status.code(), Some(3), "{}", said(&o));
        assert!(said(&o).contains("pid 42 on HOST2"), "{}", said(&o));
    }
    // Refused before anything was planned or submitted, the lease kept.
    assert_eq!(w.log("srun.log"), "");
    assert_eq!(w.log("sbatch.log"), "");
    let lease = std::fs::read_to_string(w.bench().join("runner.lease")).unwrap();
    assert!(lease.starts_with("T9\tHOST2\t42\t"), "{lease}");
}

/// The plan, run as a run runs it on the cluster (under `set -e`, its
/// lease's heartbeat beside the planning job), ends as the plan does: here
/// refused after planning, for a stage that wants GPUs, before anything is
/// submitted; the lease given up. Nothing runs a task, so it runs here.
#[test]
fn a_plan_on_the_cluster_ends_as_planned_with_its_lease_beside_it() {
    let w = World::new();
    let tools = w.root().join("pfx/bin");
    std::fs::create_dir_all(&tools).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_legume"), tools.join("legume")).unwrap();
    let tool = tools.join("TOOL1");
    std::fs::write(&tool, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    w.remote(Some(&tools));
    std::fs::write(
        w.project().join("spec.json"),
        SPEC.replace(r#""name": "sim","#, r#""name": "sim", "gpus": 1,"#)
            .replace(r#""name": "N1","#, r#""name": "N1", "gpus": [0],"#),
    )
    .unwrap();
    let o = w.run();
    let s = said(&o);
    assert!(s.contains("wants GPUs"), "{s}");
    assert_eq!(o.status.code(), Some(3), "{s}");
    assert!(!s.contains("Terminated"), "{s}");
    assert_eq!(w.log("srun.log").lines().count(), 1, "planned once");
    assert_eq!(w.log("sbatch.log"), "", "nothing submitted");
    assert!(w.bench().join("plan.json").is_file());
    assert!(
        !w.bench().join("runner.lease").exists(),
        "the lease given up"
    );
}

#[test]
fn a_stale_lease_is_taken_over_only_when_asked() {
    let w = World::new();
    w.lease("HOST2", 3600);
    let o = w.run();
    assert_eq!(o.status.code(), Some(3), "{}", said(&o));
    assert!(said(&o).contains("--take-over"), "{}", said(&o));
    assert_eq!(w.log("srun.log"), "");
}

#[test]
fn a_copy_of_the_project_is_refused_before_the_cluster_is_reached() {
    let w = World::new();
    let copy = w.root().join("P1-copy");
    w.mark(&copy);
    std::fs::write(
        copy.join(".legume/roots"),
        format!("{}\n", w.project().display()),
    )
    .unwrap();
    std::fs::write(copy.join("spec.json"), SPEC).unwrap();
    let o = w.legume_in(&copy, &["benchmark", "run", "spec.json", "--on", "REMOTE1"]);
    assert_eq!(o.status.code(), Some(3), "{}", said(&o));
    assert!(said(&o).contains("--new-id"), "{}", said(&o));
    assert_eq!(w.log("ssh.log"), "", "the cluster was not reached");
    // Moved, not copied: the old place is gone, so this is a new one.
    std::fs::remove_dir_all(w.project()).unwrap();
    let o = w.legume_in(&copy, &["benchmark", "status", "N1", "--on", "REMOTE1"]);
    assert!(o.status.success(), "{}", said(&o));
}

#[test]
fn an_earlier_folder_is_adopted_by_a_link_once() {
    let w = World::new();
    let old = w.cluster().join("P1-3ac536dc");
    std::fs::create_dir_all(old.join("results")).unwrap();
    let adopt = |from: &str| w.legume(&["benchmark", "adopt", "--on", "REMOTE1", "--from", from]);
    let o = adopt("P1-3ac536dc");
    assert!(o.status.success(), "{}", said(&o));
    assert!(
        said(&o).contains("now leads to P1-3ac536dc"),
        "{}",
        said(&o)
    );
    let link = w.cluster().join(format!("P1-{ID}"));
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        PathBuf::from("P1-3ac536dc")
    );
    let o = adopt("P1-3ac536dc");
    assert!(o.status.success(), "{}", said(&o));
    assert!(said(&o).contains("already"), "{}", said(&o));
    // Another folder, while the project's own is there: nothing changes.
    std::fs::create_dir_all(w.cluster().join("P1-489fbf49")).unwrap();
    let o = adopt("P1-489fbf49");
    assert_eq!(o.status.code(), Some(3), "{}", said(&o));
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        PathBuf::from("P1-3ac536dc")
    );
    let o = adopt("P1-nothere");
    assert_eq!(o.status.code(), Some(3), "{}", said(&o));
    for bad in ["../P1-3ac536dc", "a/b", ".."] {
        let o = adopt(bad);
        assert_eq!(o.status.code(), Some(2), "{bad}: {}", said(&o));
    }
    // The remote's folder gone: refused, and nothing linked where the
    // shell starts.
    std::fs::remove_dir_all(w.cluster()).unwrap();
    std::fs::create_dir_all(w.project().join("P1-3ac536dc")).unwrap();
    let o = adopt("P1-3ac536dc");
    assert_eq!(o.status.code(), Some(3), "{}", said(&o));
    assert!(said(&o).contains("no folder"), "{}", said(&o));
    assert!(!w.project().join(format!("P1-{ID}")).exists());
}

#[test]
fn a_status_on_the_cluster_counts_each_stage_and_changes_nothing() {
    let w = World::new();
    let bench = w.bench();
    let task_dir = |id: &str| bench.join("tasks").join(id);
    let mut tasks = Vec::new();
    for id in ["T1", "T2", "T3", "T4", "T5", "T6"] {
        std::fs::create_dir_all(task_dir(id)).unwrap();
        let stage = if id >= "T5" { "s2" } else { "s" };
        tasks.push(json!({
            "id": id, "argv": ["true"], "env": {}, "dir": task_dir(id), "timeout_secs": 60,
            "makes": [], "key": format!("key-{id}"), "mem_gb": 1.0, "threads": 1, "gpus": 0,
            "point": {}, "rep": 0, "rep_seed": 1, "seed": 1, "stage": stage, "upstream": [],
        }));
    }
    std::fs::write(
        bench.join("plan.json"),
        json!({"grace_secs": 1, "tasks": tasks}).to_string(),
    )
    .unwrap();
    // T1 done, T2 pending in the run's queue, T3 ended not done, T4 placed
    // and gone from the queue without an exit.json (its node failed), T5
    // never started, T6 placed under another key (the spec changed since)
    // and gone from the queue.
    std::fs::write(task_dir("T1").join("done.json"), r#"{"key": "key-T1"}"#).unwrap();
    std::fs::write(
        task_dir("T2").join("slurm.json"),
        r#"{"array_job_id": "101", "index": 0, "key": "key-T2"}"#,
    )
    .unwrap();
    std::fs::write(task_dir("T3").join("exit.json"), "{}").unwrap();
    std::fs::write(
        task_dir("T4").join("slurm.json"),
        r#"{"array_job_id": "102", "index": 0, "key": "key-T4"}"#,
    )
    .unwrap();
    std::fs::write(
        task_dir("T6").join("slurm.json"),
        r#"{"array_job_id": "102", "index": 1, "key": "key-old"}"#,
    )
    .unwrap();
    let real = w.cluster().join(format!("P1-{ID}"));
    let key = legume_mcp::benchmark::key::key(format!("{}\nN1", real.display()).as_bytes());
    let q = w.state().join("q/101_0");
    std::fs::create_dir_all(&q).unwrap();
    std::fs::write(q.join("name"), format!("legume-{}\n", &key[..12])).unwrap();
    std::fs::write(q.join("state"), "PD\n").unwrap();
    w.lease("HOST2", 30);
    let before = listing(&w.cluster());

    let o = w.legume(&["benchmark", "status", "N1", "--on", "REMOTE1"]);
    assert!(o.status.success(), "{}", said(&o));
    let s = said(&o);
    assert!(s.contains("runner: pid 42 on HOST2, its heartbeat"), "{s}");
    assert!(s.contains("(this machine is "), "{s}");
    let rows: Vec<Vec<&str>> = s
        .lines()
        .skip_while(|l| !l.starts_with("stage"))
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(
        rows,
        [
            vec![
                "stage",
                "tasks",
                "done",
                "running",
                "queued",
                "failed",
                "changed",
                "not-started"
            ],
            vec!["s", "4", "1", "0", "1", "2", "0", "0"],
            vec!["s2", "2", "0", "0", "0", "0", "1", "1"],
            vec!["total", "6", "1", "0", "1", "2", "1", "1"],
        ],
        "{s}"
    );
    assert_eq!(listing(&w.cluster()), before, "nothing written there");
    // A stale lease is said so; none, as none.
    w.lease("HOST2", 3600);
    let s = said(&w.legume(&["benchmark", "status", "N1", "--on", "REMOTE1"]));
    assert!(s.contains("stale"), "{s}");
    std::fs::remove_file(bench.join("runner.lease")).unwrap();
    let s = said(&w.legume(&["benchmark", "status", "N1", "--on", "REMOTE1"]));
    assert!(s.contains("none holds its lease"), "{s}");
}

#[test]
fn a_status_of_a_project_not_on_the_cluster_says_so() {
    let w = World::new();
    let o = w.legume(&["benchmark", "status", "N1", "--on", "REMOTE1"]);
    assert!(o.status.success(), "{}", said(&o));
    assert!(
        said(&o).contains("no folder of this project"),
        "{}",
        said(&o)
    );
    assert_eq!(listing(&w.cluster()), Vec::<String>::new());
}

/// Every path under `dir`, sorted.
fn listing(dir: &Path) -> Vec<String> {
    let mut all = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            all.push(p.display().to_string());
            if p.is_dir() && !p.is_symlink() {
                stack.push(p);
            }
        }
    }
    all.sort();
    all
}
