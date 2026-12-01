//! The .annotate folder is shared state. Every Claude Code session runs its own
//! server process on it, so several agents can work through one set of pins.
//! Plain files make the hand-offs safe on every OS:
//!
//! - `<id>.claim` says which agent has an annotation. It appears atomically
//!   (hard link of a finished temp file), so of two agents racing for a pin
//!   exactly one gets it, and nobody ever reads half a claim.
//! - `<id>.lock` guards a read-modify-write of `<id>.json`, so a user reply
//!   and an agent's resolve landing together don't lose either change.
//! - `agents/<pid>` is touched by each live server. A claim whose server has
//!   stopped touching it is stale and can be taken over.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::model::Annotation;

/// How often a server touches its heartbeat file.
/// Short, because a reconnect (/mcp) kills the old server without a clean exit:
/// its pins wait this long before the new session can take them over.
pub const BEAT_EVERY: Duration = Duration::from_secs(5);
/// A server that hasn't touched its heartbeat for this long is gone.
const STALE_AFTER: Duration = Duration::from_secs(20);
/// A lock older than this was left by a crashed process; a change takes milliseconds.
const LOCK_EXPIRES: Duration = Duration::from_secs(10);

/// Who has an annotation: the agent's name and its server process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Claim {
    pub agent: String,
    pub process: u32,
    pub at: u64,
}

/// An annotation's claim as seen by one server process.
#[derive(Debug, PartialEq)]
pub enum Owner {
    Free,
    /// Claimed by this process (any agent in this session).
    Mine,
    /// Claimed by another session that is still running.
    Other(Claim),
    /// Claimed by a session that stopped: may be taken over.
    Stale(Claim),
}

/// Annotation ids are `a-` and digits. Ids arrive from MCP tool arguments and
/// from the page, so every path built from one goes through here: "../x" or
/// an absolute path must never reach the file system.
pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("a-")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// `<dir>/<id><suffix>`, for a valid id only.
fn file(dir: &Path, id: &str, suffix: &str) -> io::Result<PathBuf> {
    if !valid_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{id:?} is not an annotation id"),
        ));
    }
    Ok(dir.join(format!("{id}{suffix}")))
}

fn beat_path(dir: &Path, process: u32) -> PathBuf {
    dir.join("agents").join(process.to_string())
}

fn age(path: &Path) -> Option<Duration> {
    fs::metadata(path).ok()?.modified().ok()?.elapsed().ok()
}

/// File operations that Windows refuses for a moment while another process has
/// the file open (a reader, an antivirus scan): retried briefly.
fn retry<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut tries = 0;
    loop {
        match op() {
            Err(e) if tries < 25 && e.kind() == io::ErrorKind::PermissionDenied => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

pub fn load(dir: &Path, id: &str) -> io::Result<Annotation> {
    let path = file(dir, id, ".json")?;
    let raw = retry(|| fs::read_to_string(&path))?;
    serde_json::from_str(&raw).map_err(io::Error::other)
}

/// Writes through a temp file and a rename, so a reader never sees half a file.
pub fn save(dir: &Path, a: &Annotation) -> io::Result<()> {
    let path = file(dir, &a.id, ".json")?;
    let tmp = file(dir, &a.id, &format!(".json.tmp-{}", std::process::id()))?;
    fs::write(
        &tmp,
        serde_json::to_vec_pretty(a).map_err(io::Error::other)?,
    )?;
    retry(|| fs::rename(&tmp, &path))
}

/// Holds `<id>.lock` until dropped.
struct Lock(PathBuf);

impl Lock {
    fn acquire(dir: &Path, id: &str) -> io::Result<Self> {
        let path = file(dir, id, ".lock")?;
        for _ in 0..250 {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self(path)),
                // PermissionDenied: Windows, while the previous holder deletes it.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    if age(&path).is_some_and(|age| age > LOCK_EXPIRES) {
                        let _ = fs::remove_file(&path);
                    } else {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{} stays locked", path.display()),
        ))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Loads, changes and saves one annotation while holding its lock.
pub fn update(
    dir: &Path,
    id: &str,
    change: impl FnOnce(&mut Annotation),
) -> io::Result<Annotation> {
    let _lock = Lock::acquire(dir, id)?;
    let mut a = load(dir, id)?;
    change(&mut a);
    save(dir, &a)?;
    Ok(a)
}

/// Like `update`, but saves only when `change` returns true; None otherwise.
/// For a check-and-set that must not race, e.g. moving a pin from open to doing.
pub fn update_if(
    dir: &Path,
    id: &str,
    change: impl FnOnce(&mut Annotation) -> bool,
) -> io::Result<Option<Annotation>> {
    let _lock = Lock::acquire(dir, id)?;
    let mut a = load(dir, id)?;
    if !change(&mut a) {
        return Ok(None);
    }
    save(dir, &a)?;
    Ok(Some(a))
}

pub fn claim_of(dir: &Path, id: &str) -> Option<Claim> {
    let path = file(dir, id, ".claim").ok()?;
    serde_json::from_str(&retry(|| fs::read_to_string(&path)).ok()?).ok()
}

/// Claims a free annotation for `me`. True when `me` got it.
pub fn try_claim(dir: &Path, id: &str, me: &Claim) -> io::Result<bool> {
    let path = file(dir, id, ".claim")?;
    // Unique per call: agents in one session claim from the same process.
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    let tmp = file(dir, id, &format!(".claim.tmp-{}-{call}", me.process))?;
    let body = serde_json::to_vec(me).map_err(io::Error::other)?;
    fs::write(&tmp, &body)?;
    // A hard link fails when the target exists: atomic, and the content is complete.
    let linked = fs::hard_link(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        // No hard links on this file system (FAT, exFAT, some network shares):
        // create_new is atomic too; a reader may see the file empty for a moment.
        Err(_) => match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                io::Write::write_all(&mut f, &body)?;
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        },
    }
}

/// Takes over a claim whose session stopped. True when `me` got it.
pub fn take_over(dir: &Path, id: &str, stale: &Claim, me: &Claim) -> io::Result<bool> {
    let path = file(dir, id, ".claim")?;
    // Under the lock, so two agents taking over at once can't remove each other's new claim.
    let _lock = Lock::acquire(dir, id)?;
    if claim_of(dir, id).as_ref() == Some(stale) {
        retry(|| fs::remove_file(&path))?;
    }
    try_claim(dir, id, me)
}

/// Drops the claim, e.g. when the user approved the change or the pin is deleted.
pub fn release(dir: &Path, id: &str) {
    if let Ok(path) = file(dir, id, ".claim") {
        let _ = retry(|| fs::remove_file(&path));
    }
}

pub fn owner(dir: &Path, id: &str, process: u32) -> Owner {
    match claim_of(dir, id) {
        None => Owner::Free,
        Some(c) if c.process == process => Owner::Mine,
        Some(c) if alive(dir, c.process) => Owner::Other(c),
        Some(c) => Owner::Stale(c),
    }
}

/// Marks this server as alive; call every BEAT_EVERY.
pub fn beat(dir: &Path) -> io::Result<()> {
    let path = beat_path(dir, std::process::id());
    fs::create_dir_all(path.parent().unwrap_or(dir))?;
    fs::write(path, now_millis().to_string())
}

/// On a clean exit: this server's claims become stale right away.
pub fn stop_beating(dir: &Path) {
    let _ = fs::remove_file(beat_path(dir, std::process::id()));
}

/// Removes heartbeats of servers that were killed (a reconnect leaves one behind).
pub fn prune_heartbeats(dir: &Path) {
    for entry in fs::read_dir(dir.join("agents"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if age(&entry.path()).is_some_and(|age| age > STALE_AFTER) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn alive(dir: &Path, process: u32) -> bool {
    age(&beat_path(dir, process)).is_some_and(|age| age < STALE_AFTER)
}

/// Changes whenever an annotation or a claim changes, in any process.
pub fn fingerprint(dir: &Path) -> Vec<(String, SystemTime)> {
    let mut list: Vec<(String, SystemTime)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.ends_with(".json") || name.ends_with(".claim"))
                .then(|| Some((name, e.metadata().ok()?.modified().ok()?)))
                .flatten()
        })
        .collect();
    list.sort();
    list
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn temp_store(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("annotate-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn claim(agent: &str, process: u32) -> Claim {
        Claim {
            agent: agent.into(),
            process,
            at: 1,
        }
    }

    #[test]
    fn exactly_one_of_many_racing_agents_gets_the_claim() {
        let dir = temp_store("race");
        let start = Arc::new(Barrier::new(16));
        let winners: usize = (0..16u32)
            .map(|n| {
                let (dir, start) = (dir.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    try_claim(&dir, "a-1", &claim("racer", 1000 + n)).unwrap()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(|&won| won)
            .count();
        assert_eq!(winners, 1);
        assert!(claim_of(&dir, "a-1").is_some_and(|c| c.agent == "racer"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_claim_without_a_heartbeat_can_be_taken_over() {
        let dir = temp_store("stale");
        let gone = claim("old", 999_999);
        assert!(try_claim(&dir, "a-1", &gone).unwrap());
        // No heartbeat file for process 999999: its session is gone.
        assert_eq!(owner(&dir, "a-1", 1), Owner::Stale(gone.clone()));
        assert!(take_over(&dir, "a-1", &gone, &claim("new", 1)).unwrap());
        assert_eq!(owner(&dir, "a-1", 1), Owner::Mine);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_session_keeps_its_claim() {
        let dir = temp_store("live");
        beat(&dir).unwrap();
        let me = claim("busy", std::process::id());
        assert!(try_claim(&dir, "a-1", &me).unwrap());
        // Seen from another process, the claim belongs to a running session.
        assert_eq!(owner(&dir, "a-1", 1), Owner::Other(me));
        assert!(!try_claim(&dir, "a-1", &claim("late", 1)).unwrap());
        stop_beating(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ids_that_are_not_annotation_ids_never_reach_the_file_system() {
        let dir = temp_store("ids");
        assert!(valid_id("a-1796148199695"));
        for bad in [
            "../escape",
            "a-1/../../x",
            "a-",
            "a-12x",
            "C:\\x",
            "/etc/x",
            "b-1",
            "",
        ] {
            assert!(!valid_id(bad), "{bad:?}");
            let err = try_claim(&dir, bad, &claim("x", 1)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
            assert!(load(&dir, bad).is_err() && claim_of(&dir, bad).is_none());
            assert!(update(&dir, bad, |_| {}).is_err());
            release(&dir, bad);
        }
        // Nothing was created next to the store or inside it.
        let parent = dir.parent().unwrap();
        assert!(!parent.join("escape.claim").exists() && !parent.join("escape.lock").exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
