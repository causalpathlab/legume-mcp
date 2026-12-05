//! Stand-in Slurm and ssh commands for the executor and runner tests,
//! keeping their queue in `$FAKE_SLURM`: `sbatch` runs each array task in
//! the background once the array jobs of its `--dependency=afterany:` have
//! left the queue, at most its `%K` throttle at once (or holds it with `$FAKE_SLURM_HOLD`, or fails
//! from submit `$FAKE_SLURM_FAIL_AT` on), `squeue` and `scancel` read and
//! change the queue, `srun` and `ssh` run their command here (ssh drops
//! the first call whose script has `$FAKE_SSH_FAIL_ON` in it).

use std::path::Path;

/// The stand-ins written into `bin`, the folder of the queue made in
/// `state`.
pub fn install(bin: &Path, state: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin).unwrap();
    std::fs::create_dir_all(state.join("q")).unwrap();
    for (name, body) in [
        ("sbatch", SBATCH),
        ("squeue", SQUEUE),
        ("scancel", SCANCEL),
        ("ssh", SSH),
        ("srun", SRUN),
    ] {
        let p = bin.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

const SBATCH: &str = r#"#!/bin/bash
# Stand-in sbatch: each array task runs at once, in the background. Each
# queued array task is a folder q/<jid>_<i> holding its name, state and pid.
S=$FAKE_SLURM
echo "$*" >> "$S/sbatch.log"
n=$(( $(cat "$S/submits" 2>/dev/null || echo 0) + 1 )); echo $n > "$S/submits"
if [ -n "$FAKE_SLURM_FAIL_AT" ] && [ "$n" -ge "$FAKE_SLURM_FAIL_AT" ]; then
  echo "sbatch: error: Batch job submission failed" >&2; exit 1
fi
deps=""
for a in "$@"; do
  case $a in
    --job-name=*) name=${a#*=} ;;
    --array=0-*) last=${a#--array=0-} ;;
    --dependency=afterany:*) deps=${a#--dependency=afterany:} ;;
    --output=*) out=${a#*=} ;;
    --wrap=*) wrap=${a#*=} ;;
  esac
done
# --array=0-N%K: at most K of the array's tasks run at once.
throttle=""
case $last in *%*) throttle=${last#*%}; last=${last%%%*} ;; esac
jid=$(( 100 + n ))
# A batch job, not an array: kept in the queue, pending.
if [ -z "$last" ]; then
  mkdir -p "$S/q/$jid"; echo "$name" > "$S/q/$jid/name"; echo PD > "$S/q/$jid/state"
  echo "$jid"; exit 0
fi
for i in $(seq 0 "$last"); do
  q="$S/q/${jid}_$i"
  mkdir -p "$q"; echo "$name" > "$q/name"; echo PD > "$q/state"
done
[ -n "$FAKE_SLURM_HOLD" ] && { echo "$jid"; exit 0; }
# Each task in turn: once every array job it is after has left the queue,
# and fewer than the throttle of its own run. One cancelled while pending
# is gone, and passed.
(
  for d in ${deps//:/ }; do
    while compgen -G "$S/q/${d}_*" > /dev/null; do sleep 0.05; done
  done
  for i in $(seq 0 "$last"); do
    q="$S/q/${jid}_$i"
    if [ -n "$throttle" ]; then
      while [ "$(grep -lx R "$S"/q/${jid}_*/state 2>/dev/null | wc -l)" -ge "$throttle" ]; do
        sleep 0.05
      done
    fi
    [ -d "$q" ] || continue
    echo R > "$q/state"
    (
      o=${out//%A/$jid}; o=${o//%a/$i}
      SLURM_ARRAY_TASK_ID=$i bash -c "$wrap" > "$o" 2>&1 &
      p=$!; echo $p > "$q/pid"; wait $p; rm -rf "$q"
    ) &
  done
  wait
) > /dev/null 2>&1 &
echo "$jid"
"#;

const SQUEUE: &str = r#"#!/bin/bash
# Stand-in squeue -h --name=NAME -o '%i %t', or -h --jobs=JID -o %i.
S=$FAKE_SLURM
echo "$*" >> "$S/squeue.log"
for a in "$@"; do case $a in --name=*) name=${a#*=} ;; --jobs=*) jobs=${a#*=} ;; esac; done
for q in "$S"/q/*; do
  [ -d "$q" ] || continue
  if [ -n "$jobs" ]; then
    [ "${q##*/}" = "$jobs" ] && echo "$jobs"
  elif [ "$(cat "$q/name" 2>/dev/null)" = "$name" ]; then
    echo "${q##*/} $(cat "$q/state")"
  fi
done
exit 0
"#;

const SCANCEL: &str = r#"#!/bin/bash
# An array job's id cancels each of its tasks; one not in the queue is
# an error, after the rest are cancelled, as Slurm's is.
S=$FAKE_SLURM
echo "$*" >> "$S/scancel.log"
code=0
# <jid>_[1-3,5] names those tasks of the array job.
for j in "$@"; do
  case $j in
    *_\[*\])
      a=${j%%_*}; list=${j#*_[}; list=${list%]}; pats=()
      for r in ${list//,/ }; do
        case $r in *-*) for i in $(seq "${r%-*}" "${r#*-}"); do pats+=("${a}_$i"); done ;;
          *) pats+=("${a}_$r") ;; esac
      done ;;
    *_*) pats=("$j") ;;
    *) pats=("${j}_*") ;;
  esac
  found=0
  for pat in "${pats[@]}"; do
    for q in "$S"/q/$pat; do
      [ -d "$q" ] || continue
      found=1
      if [ -f "$q/pid" ]; then kill -TERM "$(cat "$q/pid")"; else rm -rf "$q"; fi
    done
  done
  [ $found = 1 ] || { echo "scancel: error: Invalid job id $j" >&2; code=1; }
done
exit $code
"#;

const SSH: &str = r#"#!/bin/bash
# Stand-in ssh: options and the target are noted and dropped, and the
# command runs here.
echo "$*" >> "$FAKE_SLURM/ssh.log"
# The connection drops on the first call whose script has
# $FAKE_SSH_FAIL_ON in it: a call chosen by what it does, not by its
# place, which a call added before it would move.
script=$(cat)
if [ -n "${FAKE_SSH_FAIL_ON:-}" ] && [ ! -e "$FAKE_SLURM/ssh.failed" ] \
  && printf '%s\n' "$script" | grep -qF -- "$FAKE_SSH_FAIL_ON"; then
  touch "$FAKE_SLURM/ssh.failed"; echo "Connection closed" >&2; exit 255
fi
while [ $# -gt 0 ]; do
  case $1 in
    -o|-O) shift 2 ;;
    --) shift; shift; break ;;
    *) shift; break ;;
  esac
done
printf '%s\n' "$script" | "$@"
"#;

const SRUN: &str = r#"#!/bin/bash
# Stand-in srun: its options noted and dropped, the command run here. It
# reads its stdin, as srun does to pass it on.
echo "$*" >> "$FAKE_SLURM/srun.log"
cat > /dev/null
while [ $# -gt 0 ]; do case $1 in --*=*) shift ;; *) break ;; esac; done
exec "$@"
"#;
