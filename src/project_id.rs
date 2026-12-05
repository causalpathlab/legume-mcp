//! A project's id: made once, by `legume init` (or the first run on a
//! cluster of a project marked before ids), and kept in `.legume/id`. It
//! names the project's folder on a cluster, so the project opened at
//! another path (a synced folder on another machine) finds its runs there.
//!
//! A copy of the project carries the id too, and would share that folder.
//! `.legume/roots` (kept off git) lists the folders the project was seen at; a folder not
//! listed is a new place, unless a listed one is on this machine with the
//! same id, and is not this one: then this is a copy ([`Seen::Copy`]), and
//! `legume init --new-id` gives it its own.

use crate::project::MARK;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// The file in the project's mark that holds its id.
const ID_FILE: &str = "id";

/// The file in the project's mark that lists the folders it was seen at.
const ROOTS_FILE: &str = "roots";

/// How many hex digits an id has.
const ID_LEN: usize = 16;

/// `s` is an id: [`ID_LEN`] lowercase hex digits.
pub fn is_id(s: &str) -> bool {
    s.len() == ID_LEN && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn id_file(root: &Path) -> PathBuf {
    root.join(MARK).join(ID_FILE)
}

fn marked(root: &Path) -> bool {
    std::fs::symlink_metadata(root.join(MARK)).is_ok_and(|m| m.is_dir())
}

/// The id of the project at `root`, if it has one. A file there that does
/// not hold an id is refused.
pub fn id(root: &Path) -> Result<Option<String>> {
    let path = id_file(root);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let id = text.trim();
    if !is_id(id) {
        anyhow::bail!(
            "{} does not hold a project id ({ID_LEN} hex digits); `legume init --new-id` \
             writes a new one",
            path.display()
        );
    }
    Ok(Some(id.to_string()))
}

/// The id of the project at `root`, made now when it has none: none for a
/// folder `legume init` did not mark.
pub fn ensure(root: &Path) -> Result<Option<String>> {
    if !marked(root) {
        return Ok(None);
    }
    if let Some(id) = id(root)? {
        return Ok(Some(id));
    }
    let made = fresh();
    let path = id_file(root);
    // Written whole to a file of its own, then linked in place: made by
    // one start only (a second, at the same moment, reads it), and never
    // seen half written. A file system without hard links has it renamed
    // in place instead.
    let part = root.join(MARK).join(format!("{ID_FILE}.{made}"));
    crate::project::write_fresh(&part, format!("{made}\n").as_bytes())?;
    let placed = match std::fs::hard_link(&part, &path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists && !path.exists() => {
            std::fs::rename(&part, &path)
        }
        linked => linked,
    };
    let _ = std::fs::remove_file(&part);
    match placed {
        // What the file holds: a rename may have been overtaken by a
        // second start's.
        Ok(()) => {
            write_roots(root, &[root.to_path_buf()])?;
            id(root)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => id(root),
        Err(e) => Err(e).with_context(|| format!("writing {}", path.display())),
    }
}

/// A new id for the project at `root`, in place of the one it had,
/// readable or not, in one step (written whole, then renamed over it):
/// with it, a new folder on a cluster. It is seen at `root` only.
pub fn renew(root: &Path) -> Result<String> {
    let made = fresh();
    let path = id_file(root);
    let part = root.join(MARK).join(format!("{ID_FILE}.{made}"));
    crate::project::write_fresh(&part, format!("{made}\n").as_bytes())?;
    if let Err(e) = std::fs::rename(&part, &path) {
        let _ = std::fs::remove_file(&part);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    write_roots(root, &[root.to_path_buf()])?;
    Ok(made)
}

/// Where the project at `root`, of id `id`, stands among the folders it
/// was seen at.
#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    /// Seen here before.
    Known,
    /// A new place, now listed.
    New,
    /// The project at this other folder, on this machine, has the same id.
    Copy(PathBuf),
}

/// Where the project at `root`, of id `ours`, was seen; a new place is
/// listed.
pub fn seen(root: &Path, ours: &str) -> Result<Seen> {
    let listed = roots(root);
    let file = id_file(root);
    if listed
        .iter()
        .any(|p| p == root || crate::same_file(&id_file(p), &file))
    {
        return Ok(Seen::Known);
    }
    for p in &listed {
        if id(p).ok().flatten().as_deref() == Some(ours) {
            return Ok(Seen::Copy(p.clone()));
        }
    }
    let mut all = listed;
    all.push(root.to_path_buf());
    write_roots(root, &all)?;
    Ok(Seen::New)
}

/// The refusal of a project at `root` that is a copy of the one at
/// `other`: they share an id, so they would share a folder on a cluster.
pub fn copy_refusal(root: &Path, other: &Path) -> anyhow::Error {
    crate::command::refuse(format!(
        "{} has the id of the project at {} (a copy keeps it), so the two would share \
         one folder on the cluster. If this one is a copy, `legume init --new-id` here \
         gives it its own; if the other is, run that there",
        root.display(),
        other.display()
    ))
}

/// The folders the project at `root` was seen at.
fn roots(root: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(root.join(MARK).join(ROOTS_FILE))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// The folders, this machine's paths, written, and named in the mark's
/// `.gitignore` (beside what else is there), so they stay off git while
/// the id goes with the project.
fn write_roots(root: &Path, all: &[PathBuf]) -> Result<()> {
    let text: String = all.iter().map(|p| format!("{}\n", p.display())).collect();
    crate::project::write_fresh(&root.join(MARK).join(ROOTS_FILE), text.as_bytes())?;
    crate::init::ignore_in(&root.join(MARK), ROOTS_FILE)
}

/// A new id (or token): random, from the system's hasher seeds, the time and this
/// process.
pub(crate) fn fresh() -> String {
    use std::hash::{BuildHasher, Hasher};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(now);
    h.write_u32(std::process::id());
    format!("{:016x}", h.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(MARK)).unwrap();
        d
    }

    #[test]
    fn an_id_is_made_once_and_kept() {
        let d = project();
        let made = ensure(d.path()).unwrap().unwrap();
        assert!(is_id(&made), "{made}");
        assert_eq!(ensure(d.path()).unwrap().as_deref(), Some(made.as_str()));
        assert_eq!(seen(d.path(), &made).unwrap(), Seen::Known);
        let again = renew(d.path()).unwrap();
        assert_ne!(again, made);
        assert_eq!(id(d.path()).unwrap().as_ref(), Some(&again));
        let names: Vec<_> = std::fs::read_dir(d.path().join(MARK))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| n == ID_FILE || n == ROOTS_FILE || n == ".gitignore"),
            "no part left: {names:?}"
        );
        // The folders, this machine's paths, are kept out of git; the id,
        // which goes with the project, is not; what else is kept there
        // stays.
        let ignore = d.path().join(MARK).join(".gitignore");
        assert_eq!(std::fs::read_to_string(&ignore).unwrap(), "roots\n");
        std::fs::write(&ignore, "OTHER1").unwrap();
        seen(d.path(), &again).unwrap();
        renew(d.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&ignore).unwrap(), "OTHER1\nroots\n");
    }

    #[test]
    fn a_folder_not_marked_has_no_id() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(ensure(d.path()).unwrap(), None);
        assert!(!d.path().join(MARK).exists());
    }

    #[test]
    fn a_file_that_is_not_an_id_is_refused() {
        let d = project();
        std::fs::write(id_file(d.path()), "ID1\n").unwrap();
        let e = ensure(d.path()).unwrap_err();
        assert!(format!("{e:#}").contains("--new-id"), "{e:#}");
        // What --new-id does: a new one in its place.
        let made = renew(d.path()).unwrap();
        assert_eq!(ensure(d.path()).unwrap(), Some(made));
    }

    #[cfg(unix)]
    #[test]
    fn a_new_place_is_listed_and_a_copy_on_this_machine_is_found() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("A1");
        std::fs::create_dir_all(a.join(MARK)).unwrap();
        let made = ensure(&a).unwrap().unwrap();
        // Seen elsewhere (another machine's path, not here): a new place.
        std::fs::write(
            a.join(MARK).join(ROOTS_FILE),
            format!("/nowhere/A1\n{}\n", a.display()),
        )
        .unwrap();
        let b = d.path().join("B1");
        std::fs::create_dir_all(b.join(MARK)).unwrap();
        for f in [ID_FILE, ROOTS_FILE] {
            std::fs::copy(a.join(MARK).join(f), b.join(MARK).join(f)).unwrap();
        }
        // B1 is a copy: A1, listed, is here with the same id.
        assert_eq!(seen(&b, &made).unwrap(), Seen::Copy(a.clone()));
        // A1 under a path it was not seen at, through a link: the same one.
        let link = d.path().join("L1");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        assert_eq!(seen(&link, &made).unwrap(), Seen::Known);
        // Given its own id, the copy is its own project.
        let own = renew(&b).unwrap();
        assert_eq!(seen(&b, &own).unwrap(), Seen::Known);
        // A synced copy at a new place, the old one not on this machine.
        std::fs::write(a.join(MARK).join(ROOTS_FILE), "/nowhere/A1\n").unwrap();
        assert_eq!(seen(&a, &made).unwrap(), Seen::New);
        assert_eq!(roots(&a), [PathBuf::from("/nowhere/A1"), a.clone()]);
    }
}
