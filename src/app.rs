//! Shared state and the loop that keeps it current.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use color_eyre::{Result, eyre::eyre};
use tokio::sync::{Notify, broadcast, watch};
use tracing::{info, warn};

use crate::{
    board::{self, Board},
    config::Config,
    github::GitHub,
    model::Pr,
    store::Store,
};

pub struct App {
    pub config: Config,
    pub github: GitHub,
    pub store: Mutex<Store>,
    pub latest: RwLock<Latest>,
    /// Told whenever what the page shows may have changed, or a poll starts
    /// or ends.
    pub updates: broadcast::Sender<Notice>,
    /// Whether GitHub is being polled right now.
    polling: AtomicBool,
    /// Wakes the poller.
    refresh: Notify,
    /// When the poller was last woken, for rate limiting.
    last_requested: Mutex<Option<Instant>>,
    /// Set once the server starts shutting down, so the endless event
    /// streams end and graceful shutdown doesn't wait on open tabs.
    pub shutdown: watch::Sender<bool>,
}

#[derive(Clone, Copy, Debug)]
pub enum Notice {
    /// What the page shows may have changed.
    Changed,
    /// A poll of GitHub started (`true`) or ended.
    Polling(bool),
}

/// The outcome of the last poll.
#[derive(Default)]
pub struct Latest {
    pub prs: Vec<Pr>,
    /// Seconds since the epoch; `None` until a poll has succeeded.
    pub fetched_at: Option<u64>,
    pub error: Option<String>,
}

impl App {
    pub fn new(config: Config, github: GitHub, store: Store) -> Result<App> {
        // Show the tagged pull requests as they last were until the first
        // poll comes back.
        let prs = store
            .tagged()?
            .into_values()
            .map(|tagged| tagged.snapshot)
            .collect();
        Ok(App {
            config,
            github,
            store: Mutex::new(store),
            latest: RwLock::new(Latest {
                prs,
                ..Latest::default()
            }),
            updates: broadcast::channel(16).0,
            polling: AtomicBool::new(false),
            refresh: Notify::new(),
            last_requested: Mutex::new(None),
            shutdown: watch::Sender::new(false),
        })
    }

    pub fn store(&self) -> Result<std::sync::MutexGuard<'_, Store>> {
        self.store
            .lock()
            .map_err(|_| eyre!("the tag store's lock is poisoned"))
    }

    /// End every open event stream; the server is shutting down.
    pub fn shut_down(&self) {
        self.shutdown.send_replace(true);
    }

    pub fn changed(&self) {
        // Nobody listening is fine.
        let _ = self.updates.send(Notice::Changed);
    }

    /// The pull request with this node id, from the last poll or a tag.
    pub fn find(&self, id: &str) -> Result<Option<Pr>> {
        let found = self
            .latest
            .read()
            .map_err(|_| eyre!("lock poisoned"))?
            .prs
            .iter()
            .find(|pr| pr.id == id)
            .cloned();
        match found {
            Some(pr) => Ok(Some(pr)),
            None => Ok(self
                .store()?
                .tagged()?
                .remove(id)
                .map(|tagged| tagged.snapshot)),
        }
    }

    pub fn board(&self) -> Result<Board> {
        let (orders, include_approved) = {
            let store = self.store()?;
            (store.repo_orders()?, store.include_approved()?)
        };
        let (prs, tags) = self.known()?;
        Ok(board::build(prs, &tags, &orders, include_approved))
    }

    /// Every pull request from the last poll or a tag, and the tags by pull
    /// request id.
    fn known(&self) -> Result<(Vec<Pr>, HashMap<String, String>)> {
        let tagged = self.store()?.tagged()?;
        let mut prs = self
            .latest
            .read()
            .map_err(|_| eyre!("lock poisoned"))?
            .prs
            .clone();
        let present: HashSet<String> = prs.iter().map(|pr| pr.id.clone()).collect();
        let mut tags = HashMap::new();
        for (id, tagged) in tagged {
            if !present.contains(&id) {
                prs.push(tagged.snapshot);
            }
            tags.insert(id, tagged.tag);
        }
        Ok((prs, tags))
    }

    /// Tags `pr` and the rest of its stack; see [`board::stack_to_tag`].
    pub fn tag_stack(&self, pr: &Pr, tag: &str) -> Result<()> {
        let (known, tags) = self.known()?;
        let store = self.store()?;
        for member in board::stack_to_tag(pr, known, &tags) {
            store.set_tag(&member, tag)?;
        }
        Ok(())
    }

    async fn poll_once(&self) -> Result<()> {
        let tagged = self.store()?.tagged()?;
        // A search for open pull requests can't find one that has finished,
        // so look those up alongside it, in the same request.
        let finished: Vec<String> = tagged
            .iter()
            .filter(|(_, tagged)| tagged.snapshot.is_finished())
            .map(|(id, _)| id.clone())
            .collect();
        let mut prs = self
            .github
            .pull_requests(&self.config.searches(), &finished)
            .await?;
        // Ones that finished since the last poll, or that no search covers.
        let missing: Vec<String> = tagged
            .into_keys()
            .filter(|id| !prs.iter().any(|pr| pr.id == *id))
            .collect();
        prs.extend(self.github.by_id(&missing).await?);
        self.store()?.update_snapshots(&prs)?;
        let mut latest = self.latest.write().map_err(|_| eyre!("lock poisoned"))?;
        latest.prs = prs;
        latest.fetched_at = Some(now());
        latest.error = None;
        Ok(())
    }

    /// Asks for GitHub to be polled. Unless `force` is set, nothing happens
    /// when the last request was within the configured minimum interval, so
    /// that every page load and focus can ask without hammering GitHub.
    pub fn request_refresh(&self, force: bool) -> Result<bool> {
        let limit = Duration::from_secs(self.config.min_refresh_secs);
        let mut last = self
            .last_requested
            .lock()
            .map_err(|_| eyre!("lock poisoned"))?;
        if !force && last.is_some_and(|at| at.elapsed() < limit) {
            return Ok(false);
        }
        *last = Some(Instant::now());
        self.refresh.notify_one();
        Ok(true)
    }

    /// Polls GitHub each time a refresh is requested.
    pub async fn poll_on_request(self: Arc<Self>) {
        loop {
            self.refresh.notified().await;
            self.set_polling(true);
            let outcome = self.poll_once().await;
            self.set_polling(false);
            match outcome {
                Ok(()) => info!("polled GitHub"),
                Err(error) => {
                    warn!("polling GitHub failed: {error:?}");
                    if let Ok(mut latest) = self.latest.write() {
                        latest.error = Some(format!("{error:#}"));
                    }
                }
            }
            self.changed();
        }
    }
}

impl App {
    pub fn is_polling(&self) -> bool {
        self.polling.load(Ordering::Relaxed)
    }

    fn set_polling(&self, polling: bool) {
        self.polling.store(polling, Ordering::Relaxed);
        // Nobody listening is fine.
        let _ = self.updates.send(Notice::Polling(polling));
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
