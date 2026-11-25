//! NoesisdEntry: process main and the single composition root.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;

use anyhow::{bail, Context, Result};
use noesis_contracts::{paths, NewFeedback};
use noesisd::config::Config;
use noesisd::episodes::EpisodeService;
use noesisd::feedback::dispatch;
use noesisd::intentions::{spawn_judge_scheduler, IntentionService};
use noesisd::log;
use noesisd::memory::MemoryService;
use noesisd::review::ReviewService;
use noesisd::server::{create_feedback, handle_conn, Ctx};
use noesisd::sleep::{spawn_scheduler, SleepService};
use noesisd::store::episodes::EpisodeStore;
use noesisd::store::feedback::FeedbackStore;
use noesisd::store::intentions::IntentionStore;
use noesisd::store::memory::MemoryStore;
use noesisd::store::reviews::ReviewStore;
use noesisd::util::private_dir;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("noesisd: fatal: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let home = paths::noesis_home()?;
    private_dir(&home).with_context(|| format!("create {}", home.display()))?;
    let cfg = Config::load(&home)?;
    cfg.validate()?;

    let store = Arc::new(FeedbackStore::open(&home)?);
    let recovered = dispatch::recover_interrupted(&store)?;
    if recovered > 0 {
        log!("marked {recovered} interrupted note(s) needs-human");
    }
    let (wake, _dispatcher) = dispatch::spawn(store.clone(), cfg.clone());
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
        cfg.repo.clone(),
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
    };

    let ingested = ingest_outbox(&home, &ctx)?;
    if ingested > 0 {
        log!("ingested {ingested} note(s) from outbox");
    }
    if !store
        .with_status(noesis_contracts::FeedbackStatus::New)?
        .is_empty()
    {
        wake.send(()).ok();
    }

    let sock = paths::socket_path(&home);
    if sock.exists() {
        if UnixStream::connect(&sock).is_ok() {
            bail!("another noesisd is already listening on {}", sock.display());
        }
        fs::remove_file(&sock).with_context(|| format!("remove stale {}", sock.display()))?;
    }
    let listener = UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
    log!(
        "listening on {} (repo {}, fixer {:?}, prediction {:?}, memory {:?}, review {:?}, intentions {:?})",
        sock.display(),
        cfg.repo.display(),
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

/// Delivers notes clients saved while noesisd was down. A file that fails to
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
