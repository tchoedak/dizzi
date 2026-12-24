//! Live sessions and what they started (`/ps`, `dizzi ps`). Each `dizzi run`
//! keeps one record, `~/.dizzi/live/<pid>.json`: who it is, the command its
//! bash tool is running, and the process groups commands left running. A
//! reader checks every record against one `ps` snapshot and lists only what
//! is still alive; records of sessions that are gone are deleted.
//!
//! A pid counts as the recorded process only when its start time matches the
//! recorded one, so a recycled pid is never shown or killed. A group is
//! killed only while a verified member is alive in it: the kernel does not
//! reuse a group's id while the group has members.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::tools::BackgroundProcess;

/// One process in a `ps` snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub pgid: u32,
    /// Time since it started, as `ps` prints it (`[[dd-]hh:]mm:ss`).
    pub elapsed: String,
    /// Start time, as `ps` prints it: identifies the process across a
    /// recycled pid.
    pub started: String,
    pub command: String,
}

/// A process a record vouches for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub pid: u32,
    pub started: String,
}

/// A process group a bash call started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub pgid: u32,
    /// The bash call's command.
    pub command: String,
    pub members: Vec<Member>,
    /// The call is still running (otherwise it left these behind).
    pub running: bool,
}

/// What one `dizzi run` writes about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub pid: u32,
    pub started: String,
    pub session_id: String,
    pub cwd: String,
    pub model: String,
    pub goal: Option<String>,
    /// Unix seconds.
    pub began: u64,
    pub jobs: Vec<Job>,
}

/// A live job: the processes now in its group, and verified members that
/// left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveJob {
    pub pgid: u32,
    pub command: String,
    pub running: bool,
    /// The group is still owned by this job: kill it as a group.
    pub group: bool,
    pub procs: Vec<Proc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSession {
    pub record: Record,
    pub path: PathBuf,
    pub elapsed: String,
    /// The session reading the snapshot.
    pub this: bool,
    pub jobs: Vec<LiveJob>,
}

#[derive(Debug, Default)]
pub struct Snapshot {
    pub sessions: Vec<LiveSession>,
    /// Records of sessions that are gone.
    pub stale: Vec<PathBuf>,
    /// Records that could not be read, with why.
    pub broken: Vec<(PathBuf, String)>,
}

/// What `k` kills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Group(u32),
    Pid(u32),
}

/// Parses `ps -A -o pid=,pgid=,etime=,lstart=,command=` run with `LC_ALL=C`
/// (`lstart` is five words: `Mon Jun  2 10:11:12 2025`).
pub fn parse_ps(text: &str) -> Vec<Proc> {
    text.lines()
        .filter_map(|line| {
            let mut w = line.split_whitespace();
            let pid = w.next()?.parse().ok()?;
            let pgid = w.next()?.parse().ok()?;
            let elapsed = w.next()?.to_string();
            let started: Vec<&str> = w.by_ref().take(5).collect();
            if started.len() < 5 {
                return None;
            }
            Some(Proc {
                pid,
                pgid,
                elapsed,
                started: started.join(" "),
                command: w.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

fn verified<'a>(procs: &'a [Proc], m: &Member) -> Option<&'a Proc> {
    procs
        .iter()
        .find(|p| p.pid == m.pid && p.started == m.started)
}

/// Checks the records against a snapshot. `me` is the reader's pid.
pub fn resolve(
    records: Vec<(PathBuf, Result<Record, String>)>,
    procs: &[Proc],
    me: u32,
) -> Snapshot {
    let mut s = Snapshot::default();
    for (path, r) in records {
        let record = match r {
            Ok(r) => r,
            Err(e) => {
                s.broken.push((path, e));
                continue;
            }
        };
        let own = Member {
            pid: record.pid,
            started: record.started.clone(),
        };
        let Some(proc) = verified(procs, &own) else {
            s.stale.push(path);
            continue;
        };
        let jobs = record
            .jobs
            .iter()
            .filter_map(|j| live_job(j, procs))
            .collect();
        s.sessions.push(LiveSession {
            elapsed: proc.elapsed.clone(),
            this: record.pid == me,
            record,
            path,
            jobs,
        });
    }
    s.sessions.sort_by_key(|x| (!x.this, x.record.began));
    s
}

fn live_job(j: &Job, procs: &[Proc]) -> Option<LiveJob> {
    let alive: Vec<&Proc> = j
        .members
        .iter()
        .filter_map(|m| verified(procs, m))
        .collect();
    let group = alive.iter().any(|p| p.pgid == j.pgid);
    let mut out: Vec<Proc> = if group {
        procs.iter().filter(|p| p.pgid == j.pgid).cloned().collect()
    } else {
        Vec::new()
    };
    for p in alive {
        if !out.iter().any(|o| o.pid == p.pid) {
            out.push(p.clone());
        }
    }
    if out.is_empty() {
        return None;
    }
    out.sort_by_key(|p| p.pid);
    Some(LiveJob {
        pgid: j.pgid,
        command: j.command.clone(),
        running: j.running,
        group,
        procs: out,
    })
}

/// Everything that kills one job: its group, and members that left it.
pub fn job_targets(j: &LiveJob) -> Vec<Target> {
    let mut t = Vec::new();
    if j.group {
        t.push(Target::Group(j.pgid));
    }
    t.extend(
        j.procs
            .iter()
            .filter(|p| !j.group || p.pgid != j.pgid)
            .map(|p| Target::Pid(p.pid)),
    );
    t
}

/// A session's jobs first, then the session itself.
pub fn session_targets(s: &LiveSession) -> Vec<Target> {
    let mut t: Vec<Target> = s.jobs.iter().flat_map(job_targets).collect();
    t.push(Target::Pid(s.record.pid));
    t
}

/// Parses `lsof -nP -iTCP -sTCP:LISTEN -Fpn`: `p<pid>` then `n<addr>:<port>`.
pub fn parse_lsof(text: &str) -> HashMap<u32, Vec<u16>> {
    let mut out: HashMap<u32, Vec<u16>> = HashMap::new();
    let mut pid = None;
    for line in text.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().ok();
        } else if let (Some(n), Some(pid)) = (line.strip_prefix('n'), pid) {
            if let Some(port) = n.rsplit(':').next().and_then(|p| p.parse().ok()) {
                let ports = out.entry(pid).or_default();
                if !ports.contains(&port) {
                    ports.push(port);
                }
            }
        }
    }
    for ports in out.values_mut() {
        ports.sort_unstable();
    }
    out
}

/// Where the records live.
pub fn dir(home: &Path) -> PathBuf {
    home.join("live")
}

fn ps(args: &[&str]) -> Result<String> {
    let out = Command::new("/bin/ps")
        .args(args)
        .env("LC_ALL", "C")
        .stderr(Stdio::piped())
        .output()
        .context("could not run /bin/ps")?;
    // `ps -p` exits 1 when none of the pids exist: that is an answer.
    if !out.status.success() && !out.stderr.is_empty() {
        bail!(
            "/bin/ps failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Every process, one snapshot.
pub fn processes() -> Result<Vec<Proc>> {
    Ok(parse_ps(&ps(&[
        "-A",
        "-o",
        "pid=,pgid=,etime=,lstart=,command=",
    ])?))
}

/// The start times of these pids, for those still alive.
fn start_times(pids: &[u32]) -> Result<Vec<Member>> {
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    Ok(parse_ps(&ps(&[
        "-o",
        "pid=,pgid=,etime=,lstart=,command=",
        "-p",
        &list,
    ])?)
    .into_iter()
    .map(|p| Member {
        pid: p.pid,
        started: p.started,
    })
    .collect())
}

/// Reads every record and checks it against the processes now running.
/// Records of sessions that are gone are deleted.
pub fn snapshot(home: &Path) -> Result<Snapshot> {
    let d = dir(home);
    let mut records = Vec::new();
    match fs::read_dir(&d) {
        Ok(entries) => {
            for e in entries {
                let path = e.with_context(|| format!("read {}", d.display()))?.path();
                if path.extension().is_some_and(|x| x == "json") {
                    let r = fs::read_to_string(&path)
                        .map_err(|e| e.to_string())
                        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()));
                    records.push((path, r));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("read {}", d.display())),
    }
    let s = resolve(records, &processes()?, std::process::id());
    for path in &s.stale {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {}", path.display())),
        }
    }
    Ok(s)
}

/// Listening TCP ports by pid.
pub fn ports(pids: &[u32]) -> Result<HashMap<u32, Vec<u16>>> {
    if pids.is_empty() {
        return Ok(HashMap::new());
    }
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let out = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-iTCP", "-sTCP:LISTEN", "-Fpn", "-p", &list])
        .stderr(Stdio::piped())
        .output()
        .context("could not run lsof")?;
    // lsof exits 1, saying nothing, when no listed process listens.
    if !out.status.success() && !out.stdout.is_empty() {
        bail!(
            "lsof failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_lsof(&String::from_utf8_lossy(&out.stdout)))
}

fn signal(sig: &str, t: &Target) -> bool {
    let arg = match t {
        Target::Group(g) => format!("-{g}"),
        Target::Pid(p) => p.to_string(),
    };
    Command::new("/bin/kill")
        .args([sig, "--", &arg])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A process's pid, group and `ps` state (`Z` for a zombie).
pub type State = (u32, u32, String);

/// Parses `ps -A -o pid=,pgid=,stat=`.
pub fn parse_states(text: &str) -> Vec<State> {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((
                w.next()?.parse().ok()?,
                w.next()?.parse().ok()?,
                w.next()?.to_string(),
            ))
        })
        .collect()
}

/// Whether anything the target names is still running. A zombie has
/// exited and only waits for its parent to reap it; `kill -0` on Linux
/// still finds it, so liveness is read from `ps` instead.
pub fn alive(t: &Target, states: &[State]) -> bool {
    states.iter().any(|(pid, pgid, stat)| {
        !stat.starts_with('Z')
            && match t {
                Target::Group(g) => pgid == g,
                Target::Pid(p) => pid == p,
            }
    })
}

fn states() -> Result<Vec<State>> {
    Ok(parse_states(&ps(&["-A", "-o", "pid=,pgid=,stat="])?))
}

/// Asks the targets to stop (TERM), and forces (KILL) whatever is still
/// alive after `grace`. Errors name what survived both.
pub fn kill(targets: &[Target], grace: Duration) -> Result<()> {
    let mut left: Vec<&Target> = targets.iter().filter(|t| signal("-TERM", t)).collect();
    let until = Instant::now() + grace;
    while !left.is_empty() && Instant::now() < until {
        thread::sleep(Duration::from_millis(50));
        let now = states()?;
        left.retain(|t| alive(t, &now));
    }
    for t in &left {
        signal("-KILL", t);
    }
    thread::sleep(Duration::from_millis(100));
    let now = states()?;
    left.retain(|t| alive(t, &now));
    if left.is_empty() {
        Ok(())
    } else {
        Err(anyhow!("still alive after SIGKILL: {left:?}"))
    }
}

/// This session's record, kept on disk while it runs. Errors writing it
/// surface through the callers; the file is removed on drop.
#[derive(Debug)]
pub struct Handle {
    path: PathBuf,
    record: Mutex<Record>,
}

impl Handle {
    pub fn register(home: &Path, session_id: &str, cwd: &Path, model: &str) -> Result<Self> {
        let pid = std::process::id();
        let started = start_times(&[pid])?
            .pop()
            .ok_or_else(|| anyhow!("ps does not list this process ({pid})"))?
            .started;
        let d = dir(home);
        fs::create_dir_all(&d).with_context(|| format!("create {}", d.display()))?;
        let h = Self {
            path: d.join(format!("{pid}.json")),
            record: Mutex::new(Record {
                pid,
                started,
                session_id: session_id.into(),
                cwd: cwd.display().to_string(),
                model: model.into(),
                goal: None,
                began: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
                jobs: Vec::new(),
            }),
        };
        h.update(|_| Ok(()))?;
        Ok(h)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn update(&self, f: impl FnOnce(&mut Record) -> Result<()>) -> Result<()> {
        let mut r = self
            .record
            .lock()
            .map_err(|_| anyhow!("the live record's lock is poisoned"))?;
        f(&mut r)?;
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec(&*r)?)
            .with_context(|| format!("write {}", tmp.display()))?;
        fs::rename(&tmp, &self.path).with_context(|| format!("write {}", self.path.display()))
    }

    pub fn describe(&self, session_id: &str, model: &str, goal: Option<&str>) -> Result<()> {
        self.update(|r| {
            r.session_id = session_id.into();
            r.model = model.into();
            r.goal = goal.map(Into::into);
            Ok(())
        })
    }

    /// A bash call started `pgid`, whose leader is the call's shell.
    pub fn started(&self, pgid: u32, command: &str) -> Result<()> {
        let members = start_times(&[pgid])?;
        self.update(|r| {
            r.jobs.push(Job {
                pgid,
                command: command.into(),
                members,
                running: true,
            });
            Ok(())
        })
    }

    /// The call in `pgid` returned, leaving `background` running (or not).
    /// Jobs whose processes have all exited are dropped.
    pub fn finished(&self, pgid: u32, background: &[BackgroundProcess]) -> Result<()> {
        let members = start_times(&background.iter().map(|b| b.pid).collect::<Vec<_>>())?;
        let procs = processes()?;
        self.update(|r| {
            // The call's own command says what was started; a leftover
            // process's command line can be a shim or an interpreter.
            let command = r
                .jobs
                .iter()
                .find(|j| j.pgid == pgid)
                .map(|j| j.command.clone())
                .unwrap_or_else(|| background_command(background));
            r.jobs.retain(|j| j.pgid != pgid);
            if !members.is_empty() {
                r.jobs.push(Job {
                    pgid,
                    command,
                    members,
                    running: false,
                });
            }
            r.jobs.retain(|j| live_job(j, &procs).is_some());
            Ok(())
        })
    }
}

fn background_command(b: &[BackgroundProcess]) -> String {
    b.first().map(|p| p.command.clone()).unwrap_or_default()
}

impl Drop for Handle {
    fn drop(&mut self) {
        // Nothing to report to at drop; a record left behind is pruned by the
        // next reader, whose start-time check finds this process gone.
        let _ = fs::remove_file(&self.path);
    }
}

/// Rows of the `/ps` view, in order: each session, then its processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// 0 for a session, 1 for a process.
    pub depth: u8,
    pub text: String,
    pub detail: Option<String>,
    /// Index into the snapshot's sessions, and the job within it.
    pub session: usize,
    pub job: Option<usize>,
}

/// `p` with the home directory shown as `~`.
pub fn tilde(p: &str, home_dir: Option<&str>) -> String {
    match home_dir {
        Some(h) if !h.is_empty() && p.starts_with(h) => format!("~{}", &p[h.len()..]),
        _ => p.to_string(),
    }
}

pub fn rows(s: &Snapshot, ports: &HashMap<u32, Vec<u16>>, home_dir: Option<&str>) -> Vec<Row> {
    let mut out = Vec::new();
    for (si, sess) in s.sessions.iter().enumerate() {
        let r = &sess.record;
        let n: usize = sess.jobs.iter().map(|j| j.procs.len()).sum();
        let mut text = format!(
            "session {} · {} · {} · up {}",
            r.pid,
            tilde(&r.cwd, home_dir),
            r.model,
            sess.elapsed
        );
        text.push_str(&match n {
            0 => " · no processes".to_string(),
            1 => " · 1 process".to_string(),
            n => format!(" · {n} processes"),
        });
        if sess.this {
            text.push_str(" · this session");
        }
        out.push(Row {
            depth: 0,
            text,
            detail: r.goal.clone(),
            session: si,
            job: None,
        });
        for (ji, j) in sess.jobs.iter().enumerate() {
            let mut by_cmd: BTreeMap<u32, &Proc> = BTreeMap::new();
            for p in &j.procs {
                by_cmd.insert(p.pid, p);
            }
            let leader = j
                .procs
                .iter()
                .find(|p| p.pid == j.pgid)
                .unwrap_or(&j.procs[0]);
            let job_ports: Vec<String> = j
                .procs
                .iter()
                .flat_map(|p| ports.get(&p.pid).into_iter().flatten())
                .map(|p| format!(":{p}"))
                .collect();
            let mut text = format!(
                "{} · pid {} · up {}",
                if j.running {
                    "running now"
                } else {
                    "background"
                },
                leader.pid,
                leader.elapsed
            );
            if j.procs.len() > 1 {
                text.push_str(&format!(" · {} processes", j.procs.len()));
            }
            if !job_ports.is_empty() {
                text.push_str(&format!(" · {}", job_ports.join(" ")));
            }
            text.push_str(&format!(
                " · {}",
                j.command.split_whitespace().collect::<Vec<_>>().join(" ")
            ));
            out.push(Row {
                depth: 1,
                text,
                detail: Some(
                    by_cmd
                        .values()
                        .map(|p| format!("{} {}", p.pid, p.command))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                session: si,
                job: Some(ji),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "Mon Jun  2 10:11:12 2025";

    fn proc(pid: u32, pgid: u32, cmd: &str) -> Proc {
        Proc {
            pid,
            pgid,
            elapsed: "01:00".into(),
            started: "Mon Jun 2 10:11:12 2025".into(),
            command: cmd.into(),
        }
    }

    fn member(pid: u32) -> Member {
        Member {
            pid,
            started: "Mon Jun 2 10:11:12 2025".into(),
        }
    }

    fn record(pid: u32, jobs: Vec<Job>) -> Record {
        Record {
            pid,
            started: "Mon Jun 2 10:11:12 2025".into(),
            session_id: "s".into(),
            cwd: "/Users/me/repo".into(),
            model: "m".into(),
            goal: Some("ship it".into()),
            began: 1,
            jobs,
        }
    }

    #[test]
    fn parses_ps_with_its_five_word_start_time() {
        let text = format!("  412   412     01:02 {START} /bin/sh -c npm run dev\nbad line\n");
        assert_eq!(
            parse_ps(&text),
            vec![Proc {
                pid: 412,
                pgid: 412,
                elapsed: "01:02".into(),
                started: "Mon Jun 2 10:11:12 2025".into(),
                command: "/bin/sh -c npm run dev".into(),
            }]
        );
    }

    #[test]
    fn a_recycled_pid_is_not_the_recorded_process() {
        let mut p = proc(100, 100, "dizzi run");
        p.started = "Tue Jun 3 09:00:00 2025".into();
        let s = resolve(vec![("a".into(), Ok(record(100, vec![])))], &[p], 1);
        assert!(s.sessions.is_empty());
        assert_eq!(s.stale, vec![PathBuf::from("a")]);
    }

    #[test]
    fn a_job_lists_its_whole_group_and_kills_it_as_one() {
        let job = Job {
            pgid: 200,
            command: "npm run dev &".into(),
            members: vec![member(201)],
            running: false,
        };
        let procs = [
            proc(100, 100, "dizzi run"),
            proc(201, 200, "node server"),
            proc(202, 200, "node worker"),
            proc(300, 300, "other"),
        ];
        let s = resolve(vec![("a".into(), Ok(record(100, vec![job])))], &procs, 100);
        let j = &s.sessions[0].jobs[0];
        assert!(s.sessions[0].this);
        assert_eq!(
            j.procs.iter().map(|p| p.pid).collect::<Vec<_>>(),
            [201, 202]
        );
        assert_eq!(job_targets(j), [Target::Group(200)]);
        assert_eq!(
            session_targets(&s.sessions[0]),
            [Target::Group(200), Target::Pid(100)]
        );
    }

    #[test]
    fn a_group_with_no_verified_member_is_never_killed() {
        // pid 201 was recycled into a stranger's group 200.
        let job = Job {
            pgid: 200,
            command: "x".into(),
            members: vec![member(201)],
            running: false,
        };
        let mut stranger = proc(201, 200, "someone else");
        stranger.started = "Wed Jun 4 00:00:00 2025".into();
        let procs = [
            proc(100, 100, "dizzi run"),
            stranger,
            proc(202, 200, "also theirs"),
        ];
        let s = resolve(vec![("a".into(), Ok(record(100, vec![job])))], &procs, 1);
        assert!(s.sessions[0].jobs.is_empty());
        assert_eq!(session_targets(&s.sessions[0]), [Target::Pid(100)]);
    }

    #[test]
    fn a_member_that_left_its_group_is_killed_by_pid() {
        let job = Job {
            pgid: 200,
            command: "setsid server".into(),
            members: vec![member(201)],
            running: false,
        };
        let procs = [proc(100, 100, "dizzi run"), proc(201, 201, "server")];
        let s = resolve(vec![("a".into(), Ok(record(100, vec![job])))], &procs, 1);
        assert_eq!(job_targets(&s.sessions[0].jobs[0]), [Target::Pid(201)]);
    }

    #[test]
    fn unreadable_records_are_reported_not_skipped() {
        let s = resolve(vec![("bad".into(), Err("eof".into()))], &[], 1);
        assert_eq!(s.broken, vec![(PathBuf::from("bad"), "eof".to_string())]);
    }

    #[test]
    fn rows_show_sessions_then_their_processes_with_ports() {
        let job = Job {
            pgid: 200,
            command: "npm   run dev".into(),
            members: vec![member(200)],
            running: false,
        };
        let procs = [
            proc(100, 100, "dizzi run"),
            proc(200, 200, "node"),
            proc(201, 200, "node w"),
        ];
        let s = resolve(vec![("a".into(), Ok(record(100, vec![job])))], &procs, 100);
        let ports = HashMap::from([(201, vec![3000, 3001])]);
        let r = rows(&s, &ports, Some("/Users/me"));
        assert_eq!(
            r[0].text,
            "session 100 · ~/repo · m · up 01:00 · 2 processes · this session"
        );
        assert_eq!(r[0].detail.as_deref(), Some("ship it"));
        assert_eq!(
            r[1].text,
            "background · pid 200 · up 01:00 · 2 processes · :3000 :3001 · npm run dev"
        );
        assert_eq!((r[1].session, r[1].job), (0, Some(0)));
    }

    #[test]
    fn a_zombie_is_not_alive() {
        let st = parse_states("  10    10 Z\n  11    10 Z+\n  20    20 S+\n");
        assert!(
            !alive(&Target::Group(10), &st),
            "a group of zombies has exited"
        );
        assert!(!alive(&Target::Pid(11), &st));
        assert!(alive(&Target::Group(20), &st));
        assert!(alive(&Target::Pid(20), &st));
        assert!(!alive(&Target::Pid(99), &st));
    }

    #[test]
    fn parses_lsof_listeners() {
        let text = "p200\nn*:3000\nn127.0.0.1:3000\np201\nn[::1]:8080\n";
        let p = parse_lsof(text);
        assert_eq!(p[&200], [3000]);
        assert_eq!(p[&201], [8080]);
    }

    /// Real processes: a registered session lists a group a command left
    /// running, `kill` ends the whole group, and dropping the handle
    /// removes the record.
    #[test]
    fn lists_and_kills_a_real_background_group() {
        use std::os::unix::process::CommandExt;
        let home = tempfile::tempdir().unwrap();
        let h = Handle::register(home.path(), "s1", Path::new("/w"), "m").unwrap();
        let mut sh = Command::new("/bin/sh");
        sh.args(["-c", "sleep 300 & sleep 300 & wait"])
            .process_group(0);
        let mut child = sh.spawn().unwrap();
        let pgid = child.id();
        h.started(pgid, "two sleeps").unwrap();
        thread::sleep(Duration::from_millis(200));
        let kids: Vec<BackgroundProcess> = processes()
            .unwrap()
            .into_iter()
            .filter(|p| p.pgid == pgid && p.pid != pgid)
            .map(|p| BackgroundProcess {
                pid: p.pid,
                command: p.command,
            })
            .collect();
        assert_eq!(kids.len(), 2, "{kids:?}");
        h.finished(pgid, &kids).unwrap();

        let s = snapshot(home.path()).unwrap();
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(
            s.sessions[0].jobs[0].command, "two sleeps",
            "the call's command, not a leftover's"
        );
        assert!(s.sessions[0].this);
        let job = &s.sessions[0].jobs[0];
        assert_eq!(job.procs.len(), 3, "the shell and both sleeps: {job:?}");
        kill(&job_targets(job), Duration::from_secs(3)).unwrap();
        let _ = child.wait();
        assert!(snapshot(home.path()).unwrap().sessions[0].jobs.is_empty());

        let path = h.path().to_owned();
        drop(h);
        assert!(!path.exists());
    }
}
