//! Refs read and moved in this process: the common case of [`crate::refs`]
//! without starting a git program.
//!
//! Refs are git's own files (`refs/...`, `packed-refs`, `logs/...`), and other
//! git processes (receive-pack, the pruner, a person) read and move them at the
//! same time. So this keeps to what git's files backend does with them:
//!
//! - A move holds `<ref>.lock`, created with `O_EXCL`, from before it reads the
//!   old value until the rename that replaces it. That is what makes the
//!   compare-and-swap one step against any other writer, git included.
//! - The new value is fsynced in the lock file before the rename
//!   (`core.fsync=reference`), so a crash leaves the old value or the new one,
//!   never an empty file. The rename itself is not flushed, as with git.
//! - Every move is written to the reflog (`core.logAllRefUpdates=always`).
//! - Several refs are all locked and compared before the first one moves.
//!
//! ONLY THE COMMON CASE IS HERE: loose refs that are created or moved to an
//! object. For anything else (a delete, a symbolic ref, a name that conflicts
//! with another as a directory, a lock that stays held) [`move_refs`] changes
//! nothing and answers [`Outcome::UseGit`], and git does it or words the error.
//!
//! gix has ref transactions, but gix-ref 0.64 reads the old value BEFORE it
//! takes the lock and compares that, so two writers can both succeed from one
//! old value. Do not use it for a compare-and-swap.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use gix::bstr::ByteSlice;

use crate::refs::{Expected, Update, Value};

/// How long to wait for another writer's lock before leaving it to git: git's
/// own `core.filesRefLockTimeout` default.
const LOCK_WAIT: Duration = Duration::from_millis(100);
const LOCK_RETRY: Duration = Duration::from_millis(1);

/// How old a lock must be to be a crash's leftover, which nobody else would
/// ever remove: the ref could not move again. A move holds its lock for
/// milliseconds, and a git push of thousands of refs for some seconds.
const LOCK_STALE: Duration = Duration::from_secs(300);

/// When the only server on its store started, see [`only_server`].
static ALONE_SINCE: OnceLock<SystemTime> = OnceLock::new();

/// Say, before the first ref moves, that no other server uses this store. Then
/// every lock that is older than this process is a crash's leftover, and a ref
/// can move again at once instead of after [`LOCK_STALE`].
pub(crate) fn only_server() {
    // The clock of file times runs up to a tick behind.
    let _ = ALONE_SINCE.set(SystemTime::now() - Duration::from_millis(20));
}

/// Whether nobody holds a lock from `modified` any more.
fn is_left_over(modified: SystemTime, alone_since: Option<SystemTime>) -> bool {
    alone_since.is_some_and(|since| modified < since)
        || modified.elapsed().is_ok_and(|age| age >= LOCK_STALE)
}

/// How long a stopping server waits for moves that hold locks.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// How many symbolic refs a read follows, as git does.
const MAX_SYMREF_DEPTH: usize = 5;

/// Who the reflog says moved a ref.
const REFLOG_IDENTITY: &str = "caos-server <caos-server@localhost>";

/// Whether git accepts `name` as a full ref name (`git check-ref-format`).
/// Also what keeps a name from leaving the repository when it is used as a
/// path: no component may be empty or start with a dot.
pub(crate) fn is_valid_name(name: &str) -> bool {
    name.contains('/')
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name
            .bytes()
            .any(|b| b <= b' ' || b == 0x7f || b"~^:?*[\\".contains(&b))
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

/// What a loose ref file holds.
#[derive(Debug, PartialEq, Eq)]
enum Loose {
    /// No such file; `packed-refs` may still have the ref.
    Missing,
    Oid(String),
    Symbolic(String),
}

/// The caller says which ref it asked for. Not named here, because it may be
/// one that a symbolic ref led to, and a name can be a secret.
fn broken(why: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, format!("the ref is broken: {why}"))
}

fn read_loose(git_dir: &Path, name: &str) -> io::Result<Loose> {
    let bytes = match fs::read(git_dir.join(name)) {
        Ok(bytes) => bytes,
        // A directory here, or a file where a parent should be: no such ref.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::IsADirectory | ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Loose::Missing)
        }
        Err(error) => return Err(error),
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| broken("not text"))?;
    if let Some(target) = text.strip_prefix("ref:") {
        return Ok(Loose::Symbolic(target.trim().to_string()));
    }
    match Value::parse(text) {
        Ok(Value::Oid(oid)) => Ok(Loose::Oid(oid)),
        _ => Err(broken("it does not hold an object id")),
    }
}

/// `packed-refs`, empty when there is none. Read whole: the server never packs
/// refs, so what is there came with a seeded store. Read it AFTER finding the
/// loose ref missing, never before: `git pack-refs` writes this file first and
/// then removes the loose one.
fn read_packed(git_dir: &Path) -> io::Result<Vec<u8>> {
    match fs::read(git_dir.join("packed-refs")) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        read => read,
    }
}

/// The object id `packed` has for `name`. Its lines are `<oid> <name>`.
fn find_packed(packed: &[u8], name: &str) -> io::Result<Option<String>> {
    let Some(at) = packed.find(format!(" {name}\n")) else {
        return Ok(None);
    };
    at.checked_sub(40)
        .and_then(|start| std::str::from_utf8(&packed[start..at]).ok())
        .and_then(|oid| match Value::parse(oid) {
            Ok(Value::Oid(oid)) => Some(Some(oid)),
            _ => None,
        })
        .ok_or_else(|| broken("its line in packed-refs has no object id"))
}

/// Whether `packed` has a ref that cannot exist beside `name`: one below it, or
/// one that is a leading part of it.
fn conflicts_packed(packed: &[u8], name: &str) -> bool {
    !packed.is_empty()
        && (packed.find(format!(" {name}/")).is_some()
            || name
                .match_indices('/')
                .any(|(at, _)| packed.find(format!(" {}\n", &name[..at])).is_some()))
}

/// The object id `name` holds, following symbolic refs; `None` for a ref that
/// does not exist. A ref file that holds neither an id nor a ref is an error,
/// so that broken is never taken for absent.
pub(crate) fn read(git_dir: &Path, name: &str) -> io::Result<Option<String>> {
    let mut name = name.to_string();
    for _ in 0..MAX_SYMREF_DEPTH {
        match read_loose(git_dir, &name)? {
            Loose::Oid(oid) => return Ok(Some(oid)),
            Loose::Missing => return find_packed(&read_packed(git_dir)?, &name),
            Loose::Symbolic(target) if is_valid_name(&target) => name = target,
            Loose::Symbolic(_) => return Err(broken("it names no valid ref")),
        }
    }
    Err(broken("too many symbolic refs"))
}

/// What [`move_refs`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Every ref holds its new value.
    Moved,
    /// `updates[index]` did not hold what was expected, but `current`; nothing
    /// moved.
    Stale { index: usize, current: Value },
    /// Not a case for this module; nothing moved.
    UseGit,
}

/// A held `<ref>.lock`, removed when dropped unless it became the ref.
struct Lock {
    path: PathBuf,
    held: bool,
}

impl Drop for Lock {
    fn drop(&mut self) {
        if self.held {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Moves between taking their first lock and giving back the last one, and
/// whether this process is about to exit (see [`finish_before_exit`]).
static MOVING: AtomicUsize = AtomicUsize::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);

struct Moving;

impl Moving {
    fn start() -> Moving {
        MOVING.fetch_add(1, Ordering::SeqCst);
        if STOPPING.load(Ordering::SeqCst) {
            // Take no lock any more: the process is gone in a moment.
            MOVING.fetch_sub(1, Ordering::SeqCst);
            loop {
                std::thread::park();
            }
        }
        Moving
    }
}

impl Drop for Moving {
    fn drop(&mut self) {
        MOVING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Let moves under way finish and start no new ones, so that an ordinary stop
/// leaves no lock behind. For the termination handler, which exits right after:
/// async-signal-safe (atomics and a sleep). The handler runs on the main
/// thread, which moves no refs; were it another one, this ends after
/// [`STOP_WAIT`] all the same.
pub(crate) fn finish_before_exit() {
    STOPPING.store(true, Ordering::SeqCst);
    let step = Duration::from_millis(1);
    for _ in 0..STOP_WAIT.as_millis() {
        if MOVING.load(Ordering::SeqCst) == 0 {
            return;
        }
        std::thread::sleep(step);
    }
}

/// Remove the lock at `path` if a crash left it behind (see [`is_left_over`]).
fn remove_stale_lock(path: &Path) {
    // One at a time, or a second thread that saw the old lock could remove the
    // one that a first has taken since.
    static REMOVING: Mutex<()> = Mutex::new(());
    let _one = REMOVING.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(modified) = fs::symlink_metadata(path).and_then(|meta| meta.modified()) else {
        return;
    };
    if is_left_over(modified, ALONE_SINCE.get().copied()) && fs::remove_file(path).is_ok() {
        let age = modified.elapsed().unwrap_or_default();
        // Not which one: a ref's name can be a secret.
        eprintln!("repair: removed a ref's lock that a crash left behind {age:?} ago");
    }
}

/// Lock the ref at `target`; `None` when git has to look at it.
fn lock(target: &Path) -> Option<(Lock, File)> {
    let mut path = target.as_os_str().to_owned();
    path.push(".lock");
    let path = PathBuf::from(path);
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Some((Lock { path, held: true }, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                remove_stale_lock(&path);
                std::thread::sleep(LOCK_RETRY)
            }
            // The directory is missing, or was just removed by a git that
            // deleted the last ref in it.
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(target.parent()?).ok()?
            }
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
    }
}

/// Append one line to the reflog of `name`, as git writes it.
fn append_reflog(git_dir: &Path, name: &str, old: Option<&str>, new: &str) -> io::Result<()> {
    let path = git_dir.join("logs").join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let old = old.unwrap_or(crate::refs::ZEROS);
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?
        .write_all(format!("{old} {new} {REFLOG_IDENTITY} {seconds} +0000\n").as_bytes())
}

/// Move every ref in `updates`, or none. The caller has checked the names and
/// that the new values are stored. An error means nothing moved, except for one
/// from a rename after the first, which says so.
///
/// `flush` makes the new values' objects durable; it is called once the refs
/// are locked and their new values flushed, before the first one moves.
pub(crate) fn move_refs(
    git_dir: &Path,
    updates: &[Update],
    flush: &dyn Fn() -> io::Result<()>,
) -> io::Result<Outcome> {
    // git also writes HEAD's reflog when the branch HEAD names moves.
    let head = match read_loose(git_dir, "HEAD") {
        Ok(Loose::Symbolic(target)) => target,
        _ => return Ok(Outcome::UseGit),
    };
    let _moving = Moving::start();
    let mut order: Vec<usize> = (0..updates.len()).collect();
    // One order for everyone, so that two moves of the same refs do not each
    // hold a lock the other one waits for.
    order.sort_by(|&a, &b| updates[a].name.cmp(&updates[b].name));

    let mut locked = Vec::with_capacity(updates.len());
    for index in order {
        let name = &updates[index].name;
        let Value::Oid(new) = &updates[index].new else {
            return Ok(Outcome::UseGit);
        };
        let target = git_dir.join(name);
        if *name == head || target.is_symlink() {
            return Ok(Outcome::UseGit);
        }
        let Some((lock, file)) = lock(&target) else {
            return Ok(Outcome::UseGit);
        };
        locked.push((index, new, target, lock, file));
    }

    struct Move<'a> {
        name: &'a str,
        old: Option<String>,
        new: &'a str,
        target: PathBuf,
        lock: Lock,
    }
    let mut moves: Vec<Move> = Vec::with_capacity(updates.len());
    let mut files = Vec::with_capacity(updates.len());
    // Locks of refs that already hold their new value: held to the end, since
    // the other moves depend on it.
    let mut unchanged = Vec::new();
    let mut packed: Option<Vec<u8>> = None;
    for (index, new, target, lock, mut file) in locked {
        let name = updates[index].name.as_str();
        let old = match read_loose(git_dir, name) {
            Ok(Loose::Oid(oid)) => Some(oid),
            Ok(Loose::Missing) => {
                // A directory: another ref may be below this name, perhaps one
                // of `updates`.
                if target.is_dir() {
                    return Ok(Outcome::UseGit);
                }
                let packed = match &mut packed {
                    Some(packed) => packed,
                    none => none.insert(read_packed(git_dir)?),
                };
                if conflicts_packed(packed, name) {
                    return Ok(Outcome::UseGit);
                }
                find_packed(packed, name)?
            }
            Ok(Loose::Symbolic(_)) | Err(_) => return Ok(Outcome::UseGit),
        };
        let current = old.clone().map_or(Value::Absent, Value::Oid);
        if let Expected::Is(expected) = &updates[index].expected {
            if *expected != current {
                return Ok(Outcome::Stale { index, current });
            }
        }
        if old.as_ref() == Some(new) {
            unchanged.push(lock);
            continue;
        }
        file.write_all(format!("{new}\n").as_bytes())?;
        files.push(file);
        moves.push(Move {
            name,
            old,
            new,
            target,
            lock,
        });
    }

    crate::loose::sync_files(&files)?;
    flush()?;
    for change in &moves {
        append_reflog(git_dir, change.name, change.old.as_deref(), change.new)?;
    }
    for (done, change) in moves.iter_mut().enumerate() {
        fs::rename(&change.lock.path, &change.target).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "moving {} after {done} other refs moved: {error}",
                    change.name
                ),
            )
        })?;
        change.lock.held = false;
    }
    Ok(Outcome::Moved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const REF: &str = "refs/heads/tests/x";
    const IDENTITY: [(&str, &str); 4] = [
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@caos"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@caos"),
    ];

    /// A bare repository, removed when dropped.
    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Repo {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "caos-ref-files-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            gix::init_bare(&dir).unwrap();
            Repo(dir)
        }

        fn try_git(&self, args: &[&str]) -> (bool, String) {
            let output = Command::new("git")
                .arg("--git-dir")
                .arg(&self.0)
                .args(args)
                .envs(IDENTITY)
                .output()
                .unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            (output.status.success(), text.trim().to_string())
        }

        fn git(&self, args: &[&str]) -> String {
            let (ok, text) = self.try_git(args);
            assert!(ok, "git {args:?}");
            text
        }

        fn commit(&self, message: &str) -> String {
            let objects = self.0.join("objects");
            let tree = crate::loose::write_durable(&objects, gix::object::Kind::Tree, b"").unwrap();
            self.git(&["commit-tree", "-m", message, &tree.to_string()])
        }

        fn set(&self, name: &str, new: &str, expected: Expected) -> Outcome {
            move_refs(&self.0, &[update(name, new, expected)], &|| Ok(())).unwrap()
        }

        fn locks(&self) -> Vec<PathBuf> {
            fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        walk(&path, found);
                    } else if path.extension().is_some_and(|ext| ext == "lock") {
                        found.push(path);
                    }
                }
            }
            let mut found = Vec::new();
            walk(&self.0.join("refs"), &mut found);
            found
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn update(name: &str, new: &str, expected: Expected) -> Update {
        Update {
            name: name.to_string(),
            new: Value::parse(new).unwrap(),
            expected,
        }
    }

    fn is(value: &str) -> Expected {
        Expected::Is(Value::parse(value).unwrap())
    }

    #[test]
    fn names_are_valid_when_git_says_so() {
        let mut names: Vec<String> = [
            "refs/heads/a",
            "refs/heads/",
            "refs/heads//a",
            "/refs/a",
            "refs",
            "refs/a.lock",
            "refs/a.lock/b",
            "refs/a.lockb",
            "refs/.a",
            "refs/a.",
            "refs/a./b",
            "refs/a..b",
            "refs/../b",
            "refs/./b",
            "refs/@",
            "refs/@{",
            "refs/a@b",
            "refs/a{b",
            "refs/-a",
            "refs/ä",
            "refs/a\u{7f}",
            "refs/a\tb",
            "",
            "@",
            "refs/.lock",
            "refs/a/.lock",
        ]
        .map(String::from)
        .to_vec();
        // Each ASCII character within a name, at its start and at its end.
        for byte in 1..128u8 {
            let c = byte as char;
            names.extend([
                format!("refs/a{c}b"),
                format!("refs/{c}b"),
                format!("refs/a{c}"),
            ]);
        }
        std::thread::scope(|scope| {
            for part in names.chunks(names.len() / 4 + 1) {
                scope.spawn(move || {
                    for name in part {
                        let git = Command::new("git")
                            .args(["check-ref-format", name])
                            .status()
                            .unwrap();
                        assert_eq!(is_valid_name(name), git.success(), "{name:?}");
                    }
                });
            }
        });
    }

    #[test]
    fn git_reads_what_is_moved_here_and_the_reflog_too() {
        let repo = Repo::new();
        let (a, b) = (repo.commit("a"), repo.commit("b"));
        assert_eq!(repo.set(REF, &a, is("absent")), Outcome::Moved);
        assert_eq!(repo.git(&["rev-parse", REF]), a);
        assert_eq!(repo.set(REF, &b, is(&a)), Outcome::Moved);
        assert_eq!(repo.git(&["rev-parse", REF]), b);
        assert_eq!(
            repo.git(&["reflog", "show", "--format=%H", REF]),
            format!("{b}\n{a}")
        );
        assert_eq!(repo.git(&["rev-parse", &format!("{REF}@{{1}}")]), a);

        // Byte for byte git's own line, but for who and when.
        repo.git(&[
            "-c",
            "core.logAllRefUpdates=always",
            "update-ref",
            "refs/x/git",
            &a,
        ]);
        repo.set("refs/x/ours", &a, is("absent"));
        let shape = |name: &str| {
            let line = fs::read_to_string(repo.0.join("logs/refs/x").join(name)).unwrap();
            let (ids, rest) = line.split_at(82);
            (ids.to_string(), rest.split_once('>').unwrap().1.len())
        };
        assert_eq!(shape("git"), shape("ours"));

        // Moving a ref to where it is writes nothing.
        let logged = fs::read(repo.0.join("logs").join(REF)).unwrap();
        assert_eq!(repo.set(REF, &b, Expected::Any), Outcome::Moved);
        assert_eq!(fs::read(repo.0.join("logs").join(REF)).unwrap(), logged);
        assert_eq!(repo.locks(), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_stale_expectation_moves_none_of_several() {
        let repo = Repo::new();
        let (a, b) = (repo.commit("a"), repo.commit("b"));
        repo.set("refs/x/1", &a, Expected::Any);
        repo.set("refs/x/2", &a, Expected::Any);
        let updates = [
            update("refs/x/2", &b, is(&b)),
            update("refs/x/1", &b, is(&a)),
            update("refs/x/0", &b, is("absent")),
        ];
        assert_eq!(
            move_refs(&repo.0, &updates, &|| Ok(())).unwrap(),
            Outcome::Stale {
                index: 0,
                current: Value::Oid(a.clone())
            }
        );
        // Create-only is refused even for the value the ref already holds.
        assert!(matches!(
            repo.set("refs/x/1", &a, is("absent")),
            Outcome::Stale { .. }
        ));
        assert_eq!(read(&repo.0, "refs/x/0").unwrap(), None);
        assert_eq!(read(&repo.0, "refs/x/1").unwrap(), Some(a));
        assert_eq!(repo.locks(), Vec::<PathBuf>::new());
    }

    #[test]
    fn no_ref_moves_before_what_it_names_is_flushed() {
        let repo = Repo::new();
        let a = repo.commit("a");
        let moved = move_refs(&repo.0, &[update(REF, &a, Expected::Any)], &|| {
            assert_eq!(read(&repo.0, REF).unwrap(), None);
            Err(io::Error::other("the disk is full"))
        });
        assert!(moved.is_err());
        assert_eq!(read(&repo.0, REF).unwrap(), None);
        assert_eq!(repo.locks(), Vec::<PathBuf>::new());
    }

    #[test]
    fn packed_refs_are_read_and_compared() {
        let repo = Repo::new();
        let (a, b) = (repo.commit("a"), repo.commit("b"));
        repo.git(&["update-ref", REF, &a]);
        repo.git(&["tag", "-a", "-m", "t", "v1", &a]);
        repo.git(&["pack-refs", "--all"]);
        assert!(!repo.0.join(REF).exists());
        assert_eq!(read(&repo.0, REF).unwrap(), Some(a.clone()));
        assert_eq!(
            read(&repo.0, "refs/tags/v1").unwrap(),
            Some(repo.git(&["rev-parse", "v1"]))
        );
        assert_eq!(read(&repo.0, "refs/heads/tests").unwrap(), None);
        assert_eq!(read(&repo.0, "heads/tests/x").unwrap(), None);

        assert!(matches!(repo.set(REF, &b, is(&b)), Outcome::Stale { .. }));
        assert!(matches!(
            repo.set(REF, &b, is("absent")),
            Outcome::Stale { .. }
        ));
        assert_eq!(repo.set(REF, &b, is(&a)), Outcome::Moved);
        assert_eq!(repo.git(&["rev-parse", REF]), b);
        // Names that cannot exist beside a packed one.
        for name in ["refs/tags", "refs/tags/v1/y"] {
            assert_eq!(repo.set(name, &b, Expected::Any), Outcome::UseGit);
        }
    }

    #[test]
    fn what_is_not_the_common_case_is_left_to_git() {
        let repo = Repo::new();
        let a = repo.commit("a");
        repo.set(REF, &a, Expected::Any);
        repo.git(&["symbolic-ref", "refs/x/link", REF]);
        assert_eq!(read(&repo.0, "refs/x/link").unwrap(), Some(a.clone()));
        let head = repo.git(&["symbolic-ref", "HEAD"]);
        for (name, new) in [
            ("refs/x/link", a.as_str()),
            // Below a ref, and above one.
            ("refs/heads/tests/x/y", &a),
            ("refs/heads/tests", &a),
            (&head, &a),
            (REF, "absent"),
        ] {
            assert_eq!(
                repo.set(name, new, Expected::Any),
                Outcome::UseGit,
                "{name}"
            );
        }
        // Two that cannot both exist.
        let both = ["refs/y/a", "refs/y/a/b"].map(|name| update(name, &a, Expected::Any));
        assert_eq!(
            move_refs(&repo.0, &both, &|| Ok(())).unwrap(),
            Outcome::UseGit
        );
        assert_eq!(read(&repo.0, "refs/y/a").unwrap(), None);
        // A lock that stays held.
        fs::write(repo.0.join(format!("{REF}.lock")), "").unwrap();
        assert_eq!(repo.set(REF, &a, Expected::Any), Outcome::UseGit);
        assert_eq!(repo.locks().len(), 1, "another writer's lock stays");
        // One that a crash left behind does not.
        let old = std::time::SystemTime::now() - LOCK_STALE;
        let file = File::options().write(true).open(&repo.locks()[0]).unwrap();
        file.set_modified(old).unwrap();
        let b = repo.commit("b");
        assert_eq!(repo.set(REF, &b, is(&a)), Outcome::Moved);
    }

    #[test]
    fn only_a_server_that_is_alone_takes_a_young_lock_for_left_over() {
        let now = SystemTime::now();
        let second = Duration::from_secs(1);
        // Another server may hold it.
        assert!(!is_left_over(now - second, None));
        assert!(is_left_over(now - LOCK_STALE - second, None));
        // Taken before this one started, and after.
        assert!(is_left_over(now - 2 * second, Some(now - second)));
        assert!(!is_left_over(now - second, Some(now - 2 * second)));
        assert!(is_left_over(
            now - LOCK_STALE - second,
            Some(now - 2 * LOCK_STALE)
        ));
    }

    #[test]
    fn a_damaged_ref_is_an_error_and_not_absent() {
        let repo = Repo::new();
        let a = repo.commit("a");
        repo.set(REF, &a, Expected::Any);
        for content in [
            "",
            "not an id\n",
            "ref: ../../etc/passwd\n",
            "ref: refs/heads/tests/x\n",
        ] {
            fs::write(repo.0.join(REF), content).unwrap();
            assert!(read(&repo.0, REF).is_err(), "{content:?}");
        }
    }

    /// Threads here and git processes count up one ref's history with
    /// compare-and-swaps. Each success must be the only one from its old value:
    /// the reflog is then one chain, as long as the number of successes.
    #[test]
    fn a_compare_and_swap_has_one_winner_also_against_git() {
        let repo = Repo::new();
        let commits: Vec<String> = (0..8).map(|n| repo.commit(&n.to_string())).collect();
        repo.set(REF, &commits[0], is("absent"));
        let won = AtomicUsize::new(1);
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let (repo, commits, won) = (&repo, &commits, &won);
                scope.spawn(move || {
                    let rounds = if thread < 6 { 300 } else { 60 };
                    for round in 0..rounds {
                        let old = read(&repo.0, REF).unwrap().unwrap();
                        let new = &commits[(round * 7 + thread) % 8];
                        if *new == old {
                            continue;
                        }
                        let moved = if thread < 6 {
                            repo.set(REF, new, is(&old)) == Outcome::Moved
                        } else {
                            let log = "core.logAllRefUpdates=always";
                            repo.try_git(&["-c", log, "update-ref", REF, new, &old]).0
                        };
                        won.fetch_add(moved as usize, Ordering::Relaxed);
                    }
                });
            }
        });
        let log = fs::read_to_string(repo.0.join("logs").join(REF)).unwrap();
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), won.into_inner());
        assert!(lines.len() > 100, "only {} moves", lines.len());
        for pair in lines.windows(2) {
            assert_eq!(pair[0][41..81], pair[1][..40], "two moves from one value");
        }
        assert_eq!(
            read(&repo.0, REF).unwrap().unwrap(),
            lines[lines.len() - 1][41..81]
        );
        assert_eq!(repo.locks(), Vec::<PathBuf>::new());
    }
}
