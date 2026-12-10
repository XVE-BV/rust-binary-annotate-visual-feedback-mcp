//! The .annotate folder is shared state. Every Claude Code session runs its own
//! server process on it, so several agents can work through one set of pins.
//! Plain files make the hand-offs safe on every OS:
//!
//! - `<id>.claim` says which agent has an annotation. It appears atomically
//!   (hard link of a finished temp file), so of two agents racing for a pin
//!   exactly one gets it, and nobody ever reads half a claim.
//! - `<id>.lock` carries an operating-system lock around a read-modify-write
//!   of `<id>.json`, so a user reply and an agent's resolve landing together
//!   don't lose either change. The kernel releases it when the holder exits,
//!   even when it crashes, so there are no stale locks to clean up.
//! - `agents/<pid>` is touched by each live server. A claim whose server has
//!   stopped touching it is stale and can be taken over.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::model::Annotation;

/// How often a server touches its heartbeat file.
/// Short, because a reconnect (/mcp) kills the old server without a clean exit:
/// its pins wait about STALE_AFTER before the new session can take them over.
pub const BEAT_EVERY: Duration = Duration::from_secs(5);
/// A heartbeat that hasn't changed for this long (see `alive`) is a stopped server.
const STALE_AFTER: Duration = Duration::from_secs(20);
/// The same in this server's own beats, so time the machine spent asleep never counts.
const STALE_BEATS: u64 = 4;
/// How long to wait for a lock: holders keep it for milliseconds.
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// Leftovers of killed servers (heartbeat, snapshot index) older than this are removed.
const LEFTOVER_AFTER: Duration = Duration::from_secs(3600);

/// This process's beats so far.
static BEATS: AtomicU64 = AtomicU64::new(0);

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
    let a: Annotation = serde_json::from_str(&raw).map_err(io::Error::other)?;
    a.checked(id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} describes another annotation", path.display()),
        )
    })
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

/// Holds an operating-system lock on `<id>.lock` until dropped (flock on
/// Unix, LockFileEx on Windows; also between two handles in one process).
///
/// The file itself is never deleted while its annotation exists: removing it
/// while another process waits on it would let a third one create a fresh
/// file, and the two would each hold a lock on a different file. It goes
/// once the annotation is gone, when there is nothing left to protect.
struct Lock(fs::File);

impl Lock {
    fn acquire(dir: &Path, id: &str) -> io::Result<Self> {
        let path = file(dir, id, ".lock")?;
        let handle = retry(|| {
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
        })?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match handle.try_lock() {
                Ok(()) => return Ok(Self(handle)),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{} stays locked", path.display()),
                    ));
                }
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the handle releases it too; unlocking first doesn't wait for that.
        let _ = self.0.unlock();
    }
}

/// Removes the lock file of an annotation that is gone.
fn forget_lock(dir: &Path, id: &str) {
    if let Ok(path) = file(dir, id, ".lock") {
        let _ = fs::remove_file(path);
    }
}

/// An annotation and the lock on it. For an id that has no annotation (a
/// mistyped one, a pin deleted a moment ago) the lock file made on the way
/// is removed again, so nothing is left behind.
fn locked(dir: &Path, id: &str) -> io::Result<(Lock, Annotation)> {
    let lock = Lock::acquire(dir, id)?;
    match load(dir, id) {
        Ok(a) => Ok((lock, a)),
        Err(e) => {
            if e.kind() == io::ErrorKind::NotFound {
                drop(lock);
                forget_lock(dir, id);
            }
            Err(e)
        }
    }
}

/// Loads, changes and saves one annotation while holding its lock.
pub fn update(
    dir: &Path,
    id: &str,
    change: impl FnOnce(&mut Annotation),
) -> io::Result<Annotation> {
    let (_lock, mut a) = locked(dir, id)?;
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
    let (_lock, mut a) = locked(dir, id)?;
    if !change(&mut a) {
        return Ok(None);
    }
    save(dir, &a)?;
    Ok(Some(a))
}

/// Deletes an annotation: its JSON, image and claim, then its lock file.
/// Under the lock, so a reply or resolve that another session is in the
/// middle of saving can't write the pin back.
pub fn remove(dir: &Path, id: &str) -> io::Result<()> {
    let json = file(dir, id, ".json")?;
    let lock = Lock::acquire(dir, id)?;
    let removed = retry(|| fs::remove_file(&json));
    let _ = fs::remove_file(file(dir, id, ".webp")?);
    release(dir, id);
    drop(lock);
    forget_lock(dir, id);
    removed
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
    fs::write(path, now_millis().to_string())?;
    BEATS.fetch_add(1, Ordering::Relaxed);
    // Look at the other servers' heartbeats on each beat: one that stopped is
    // then known to have stopped STALE_BEATS beats later, however long it
    // takes until a tool call asks about it.
    let others = fs::read_dir(dir.join("agents"))
        .into_iter()
        .flatten()
        .flatten();
    for process in others.filter_map(|e| e.file_name().to_str()?.parse().ok()) {
        if process != std::process::id() {
            alive(dir, process);
        }
    }
    Ok(())
}

/// On a clean exit: this server's claims become stale right away.
pub fn stop_beating(dir: &Path) {
    let _ = fs::remove_file(beat_path(dir, std::process::id()));
    let _ = fs::remove_file(index_path(dir));
}

/// This server's private git index for snapshots (see snapshot.rs).
pub fn index_path(dir: &Path) -> PathBuf {
    dir.join(format!("index-{}", std::process::id()))
}

/// Removes what killed servers left behind (a reconnect leaves a heartbeat and
/// an index). Only old files: a clock that is off must not remove a live one.
pub fn prune_leftovers(dir: &Path) {
    let old = |path: &Path| age(path).is_some_and(|age| age > LEFTOVER_AFTER);
    let beats = fs::read_dir(dir.join("agents"))
        .into_iter()
        .flatten()
        .flatten();
    let indexes = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("index-"));
    for entry in beats.chain(indexes) {
        if old(&entry.path()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Whether the server `process` is alive. Judged by watching its heartbeat
/// change, not by the file's age on the wall clock: after the machine sleeps
/// or the clock jumps every heartbeat looks old, yet a live server touches its
/// file again within BEAT_EVERY. Stopped means no file (a clean exit), or a
/// file that stayed the same while this server beat STALE_BEATS times (time
/// asleep never counts). A process that doesn't beat (`annotate wait`) uses
/// its own monotonic clock instead.
pub fn alive(dir: &Path, process: u32) -> bool {
    /// Per heartbeat file: its mtime when first seen unchanged, our beat count
    /// then, and our monotonic time then.
    type Seen = HashMap<PathBuf, (SystemTime, u64, Instant)>;
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
    let path = beat_path(dir, process);
    let Some(mtime) = fs::metadata(&path).ok().and_then(|m| m.modified().ok()) else {
        return false;
    };
    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    let seen = seen.get_or_insert_with(HashMap::new);
    let beats = BEATS.load(Ordering::Relaxed);
    match seen.get(&path) {
        Some(&(last, beats_then, since)) if last == mtime => {
            if beats > 0 {
                beats - beats_then < STALE_BEATS
            } else {
                since.elapsed() < STALE_AFTER
            }
        }
        _ => {
            seen.insert(path, (mtime, beats, Instant::now()));
            true
        }
    }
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

    fn annotation(id: &str, prompt: &str) -> Annotation {
        serde_json::from_value(serde_json::json!({
            "id": id, "created": 1, "status": "open", "url": "u", "title": "t", "prompt": prompt,
            "mode": "area", "rect": { "x": 0, "y": 0, "width": 1, "height": 1 }, "scroll_x": 0,
            "scroll_y": 0, "viewport_width": 1, "viewport_height": 1, "device_pixel_ratio": 1,
            "selector": "a", "html": "", "text": "", "image": null, "resolution": null
        }))
        .unwrap()
    }

    #[test]
    fn locked_updates_never_lose_a_change() {
        // 16 threads, each with its own handle on the lock file, add one to a
        // counter: any overlap of two holders loses an increment.
        let dir = temp_store("counter");
        save(&dir, &annotation("a-1", "0")).unwrap();
        let start = Arc::new(Barrier::new(16));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let (dir, start) = (dir.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    for _ in 0..10 {
                        update(&dir, "a-1", |a| {
                            let n: u32 = a.prompt.parse().unwrap();
                            std::thread::yield_now();
                            a.prompt = (n + 1).to_string();
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(load(&dir, "a-1").unwrap().prompt, "160");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_killed_holder_releases_the_lock() {
        // Run as the child below: take the lock and keep it until killed.
        if let Some(dir) = std::env::var_os("ANNOTATE_TEST_HOLD_LOCK") {
            let _lock = Lock::acquire(Path::new(&dir), "a-1").unwrap();
            fs::write(Path::new(&dir).join("holding"), "1").unwrap();
            std::thread::sleep(Duration::from_secs(60));
            return;
        }
        let dir = temp_store("killed");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::a_killed_holder_releases_the_lock",
                "--test-threads=1",
            ])
            .env("ANNOTATE_TEST_HOLD_LOCK", &dir)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !dir.join("holding").exists() {
            assert!(Instant::now() < deadline, "the child never took the lock");
            std::thread::sleep(Duration::from_millis(20));
        }
        let held = fs::File::open(dir.join("a-1.lock")).unwrap();
        assert!(matches!(held.try_lock(), Err(fs::TryLockError::WouldBlock)));
        drop(held);
        // Killed, no clean exit: the operating system lets go of the lock.
        child.kill().unwrap();
        child.wait().unwrap();
        let took = Instant::now();
        drop(Lock::acquire(&dir, "a-1").unwrap());
        assert!(
            took.elapsed() < Duration::from_secs(2),
            "{:?}",
            took.elapsed()
        );
        let _ = fs::remove_dir_all(&dir);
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
    fn an_old_heartbeat_is_alive_until_it_stops_changing_while_we_beat() {
        let dir = temp_store("beats");
        let other = dir.join("agents").join("424242");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, "1").unwrap();
        // Looks a day old (sleep, a clock jump, a share whose clock runs behind):
        // first sight still counts as alive.
        let day_ago = SystemTime::now() - Duration::from_secs(86_400);
        fs::File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(day_ago)
            .unwrap();
        assert!(alive(&dir, 424_242), "first sight");
        // It keeps changing: alive however many times we beat.
        for n in 0..STALE_BEATS + 1 {
            beat(&dir).unwrap();
            fs::File::options()
                .write(true)
                .open(&other)
                .unwrap()
                .set_modified(day_ago + Duration::from_secs(n + 1))
                .unwrap();
            assert!(alive(&dir, 424_242), "changed after beat {n}");
        }
        // It stops changing: stopped after STALE_BEATS of our beats.
        for _ in 0..STALE_BEATS {
            beat(&dir).unwrap();
        }
        assert!(!alive(&dir, 424_242), "unchanged while we beat");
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

    #[test]
    fn a_file_speaks_only_for_its_own_pin() {
        let dir = temp_store("planted");
        // What a cloned project could ship: a pin that points out of the store
        // and hands git an option.
        let mut planted = serde_json::to_value(annotation("a-1", "p")).unwrap();
        planted["image"] = "../victim.txt".into();
        planted["picked_up"] = "--output=pwned.txt".into();
        planted["work"] = serde_json::json!([{ "before": "HEAD; rm -rf ~ #", "after": "x" }]);
        fs::write(dir.join("a-1.json"), planted.to_string()).unwrap();
        let a = load(&dir, "a-1").unwrap();
        assert_eq!((a.image, a.picked_up, a.work.len()), (None, None, 0));
        // A file that names another pin is nobody's: through it, a-2 would be
        // saved over.
        let other = serde_json::to_string(&annotation("a-2", "p")).unwrap();
        fs::write(dir.join("a-3.json"), other).unwrap();
        assert!(load(&dir, "a-3").is_err());
        let all = crate::model::load_all(&dir);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].image, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_id_without_a_pin_leaves_nothing_behind() {
        let dir = temp_store("unknown");
        let missing = update(&dir, "a-999", |_| {}).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert!(update_if(&dir, "a-999", |_| true).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_removes_the_files_of_that_pin_and_no_other() {
        let dir = temp_store("remove");
        save(&dir, &annotation("a-1", "p")).unwrap();
        fs::write(dir.join("a-1.webp"), b"webp").unwrap();
        fs::write(dir.join("keep.txt"), b"keep").unwrap();
        assert!(try_claim(&dir, "a-1", &claim("x", 1)).unwrap());
        update(&dir, "a-1", |_| {}).unwrap();
        assert!(dir.join("a-1.lock").exists());
        remove(&dir, "a-1").unwrap();
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, ["keep.txt"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deleted_pin_stays_deleted_while_another_session_updates_it() {
        let dir = temp_store("delete-race");
        for round in 0..20 {
            save(&dir, &annotation("a-1", "p")).unwrap();
            let start = Arc::new(Barrier::new(2));
            let (theirs, go) = (dir.clone(), start.clone());
            let writer = std::thread::spawn(move || {
                go.wait();
                for _ in 0..50 {
                    let _ = update(&theirs, "a-1", |a| a.prompt.push('x'));
                }
            });
            start.wait();
            remove(&dir, "a-1").unwrap();
            writer.join().unwrap();
            assert!(!dir.join("a-1.json").exists(), "round {round}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
