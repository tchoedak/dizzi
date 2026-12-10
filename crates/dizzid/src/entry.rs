//! DizzidEntry: process main and the single composition root.

use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::ExitCode;
use std::sync::{mpsc, Arc};
use std::thread;

use crate::config::Config;
use crate::episodes::EpisodeService;
use crate::feedback::dispatch;
use crate::intentions::{spawn_judge_scheduler, IntentionService};
use crate::log;
use crate::memory::MemoryService;
use crate::notices;
use crate::review::ReviewService;
use crate::server::{create_feedback, handle_conn, Ctx};
use crate::sleep::{spawn_scheduler, SleepService};
use crate::store::episodes::EpisodeStore;
use crate::store::feedback::FeedbackStore;
use crate::store::intentions::IntentionStore;
use crate::store::memory::MemoryStore;
use crate::store::reviews::ReviewStore;
use crate::util::{on_path, private_dir};
use anyhow::{bail, Context, Result};
use dizzi_contracts::{paths, NewFeedback};
use rustix::fs::{flock, FlockOperation};
use rustix::io::Errno;

/// dizzid's entry. `dizzi_ready` answers whether dizzi's own agent could
/// start (notices::DizziReady); the CLI supplies it.
pub fn main(dizzi_ready: notices::DizziReady<'_>) -> ExitCode {
    match run(dizzi_ready) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("dizzid: fatal: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(dizzi_ready: notices::DizziReady<'_>) -> Result<()> {
    let home = paths::dizzi_home()?;
    private_dir(&home).with_context(|| format!("create {}", home.display()))?;
    // Held until exit, before any store or the socket is touched: two
    // dizzids started at once (two hooks auto-starting it) cannot both run.
    let _lock = hold_lock(&home)?;
    let mut cfg = Config::load(&home)?;
    cfg.validate()?;
    let notices = notices::startup(&cfg, on_path, dizzi_ready);
    for n in &notices {
        log!("{n}");
    }
    // After the notices, which say what `auto` picked.
    cfg.resolve_agents(on_path);

    let store = Arc::new(FeedbackStore::open(&home)?);
    let recovered = dispatch::recover_interrupted(&store)?;
    if recovered > 0 {
        log!("marked {recovered} interrupted note(s) needs-human");
    }
    // Without a repo there is no dispatcher: a wake fails, and the note's
    // reply says the fixer is off.
    let (wake, _dispatcher) = match &cfg.repo {
        Some(repo) => {
            let (wake, handle) = dispatch::spawn(store.clone(), cfg.clone(), repo.clone());
            (wake, Some(handle))
        }
        None => (mpsc::channel().0, None),
    };
    let db = home.join("state.db");
    let episode_store = Arc::new(EpisodeStore::open(&db)?);
    let episodes = Arc::new(EpisodeService::new(
        episode_store.clone(),
        cfg.prediction.clone(),
    ));
    let memory_store = Arc::new(MemoryStore::open(&db)?);
    let memory = Arc::new(MemoryService::new(
        memory_store.clone(),
        episode_store.clone(),
        cfg.memory.clone(),
    ));
    let intentions = Arc::new(IntentionService::new(
        Arc::new(IntentionStore::open(&db)?),
        episode_store.clone(),
        cfg.intentions.clone(),
        home.clone(),
        paths::user_home()?,
    ));
    let _judge = spawn_judge_scheduler(intentions.clone());
    let review_store = Arc::new(ReviewStore::open(&db)?);
    let interrupted = review_store.mark_interrupted()?;
    if interrupted > 0 {
        log!("marked {interrupted} interrupted review(s)");
    }
    let review = Arc::new(ReviewService::new(
        review_store,
        episode_store.clone(),
        cfg.review.clone(),
        cfg.prediction.clone(),
        home.clone(),
        paths::user_home()?,
    ));
    let sleep = Arc::new(SleepService::new(
        memory_store,
        episode_store,
        store.clone(),
        cfg.memory.clone(),
        home.clone(),
        cfg.repo.clone().unwrap_or_else(|| home.clone()),
        paths::user_home()?,
    ));
    let _scheduler = spawn_scheduler(sleep.clone());
    let ctx = Ctx {
        store: store.clone(),
        wake: wake.clone(),
        episodes,
        memory,
        sleep,
        review,
        intentions,
        notices: Arc::new(notices),
    };

    let ingested = ingest_outbox(&home, &ctx)?;
    if ingested > 0 {
        log!("ingested {ingested} note(s) from outbox");
    }
    if !store
        .with_status(dizzi_contracts::FeedbackStatus::New)?
        .is_empty()
    {
        wake.send(()).ok();
    }

    let sock = paths::socket_path(&home);
    if sock.exists() {
        if UnixStream::connect(&sock).is_ok() {
            bail!("another dizzid is already listening on {}", sock.display());
        }
        fs::remove_file(&sock).with_context(|| format!("remove stale {}", sock.display()))?;
    }
    let listener = UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
    log!(
        "listening on {} (repo {}, fixer {:?}, prediction {:?}, memory {:?}, review {:?}, intentions {:?})",
        sock.display(),
        cfg.repo
            .as_deref()
            .map_or_else(|| "none, fixer off".into(), |r| r.display().to_string()),
        cfg.fixer,
        cfg.prediction,
        cfg.memory,
        cfg.review,
        cfg.intentions
    );

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let ctx = ctx.clone();
                thread::spawn(move || handle_conn(stream, &ctx));
            }
            Err(e) => log!("accept error: {e}"),
        }
    }
    Ok(())
}

/// An exclusive lock on `<home>/dizzid.lock`, released when the process
/// exits however it exits.
fn hold_lock(home: &Path) -> Result<fs::File> {
    let path = home.join("dizzid.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(file),
        Err(Errno::WOULDBLOCK) => bail!("another dizzid is already running for {}", home.display()),
        Err(e) => Err(e).with_context(|| format!("lock {}", path.display())),
    }
}

/// Delivers notes clients saved while dizzid was down. A file that fails to
/// parse is renamed `.bad` and reported, not deleted.
fn ingest_outbox(home: &Path, ctx: &Ctx) -> Result<usize> {
    let dir = paths::outbox_dir(home);
    if !dir.exists() {
        return Ok(0);
    }
    let mut n = 0;
    let mut entries: Vec<_> = fs::read_dir(&dir)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let parsed = fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|t| serde_json::from_str::<NewFeedback>(&t).map_err(Into::into));
        match parsed.and_then(|new| create_feedback(ctx, new)) {
            Ok(res) => {
                fs::remove_file(&path)?;
                log!("outbox {} -> {}", path.display(), res.note.id);
                n += 1;
            }
            Err(e) => {
                let bad = path.with_extension("json.bad");
                fs::rename(&path, &bad)?;
                log!(
                    "outbox {} unreadable ({e:#}); kept as {}",
                    path.display(),
                    bad.display()
                );
            }
        }
    }
    Ok(n)
}
