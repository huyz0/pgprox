//! Opt-in shadow replay. The live wire remains the authority for replies.

mod protocol;
mod spool;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use pgprox_core::auth::{Backend, Grant, TlsMode};
use pgprox_core::buf::BufferSlab;
use pgprox_core::config::Config;
use pgprox_core::ids::ServerId;
use pgprox_core::secret::SecretString;
use pgprox_core::shadow::{Delivery, Offer, OfferSource, Rule, Sampling, Target, Writes};
use pgprox_session::connect::PgConnector;
use pgprox_session::state::StartupInfo;
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Chain, ReadBuf, ReadHalf, WriteHalf,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::dial::{Stream, TcpUpstream};
use protocol::{Capture, Outcome, Unit, UnnamedChange};

type Wait = Pin<Box<dyn Future<Output = ()> + Send + Sync>>;

const MAX_DURABLE_WORKERS: usize = 16;

#[derive(Default)]
struct DurableDestinations(Mutex<BTreeMap<ServerId, usize>>);

impl DurableDestinations {
    fn admit(self: &Arc<Self>, server: &ServerId, limit: usize) -> Option<DurablePermit> {
        let mut active = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let count = active.entry(server.clone()).or_default();
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(DurablePermit {
            destinations: Arc::clone(self),
            server: server.clone(),
        })
    }
}

struct DurablePermit {
    destinations: Arc<DurableDestinations>,
    server: ServerId,
}

impl Drop for DurablePermit {
    fn drop(&mut self) {
        let mut active = self
            .destinations
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = active.get_mut(&self.server) {
            *count -= 1;
            if *count == 0 {
                active.remove(&self.server);
            }
        }
    }
}

type PendingEntries = std::iter::Peekable<std::vec::IntoIter<spool::Entry>>;

fn next_stream(pending: &mut PendingEntries) -> Option<(String, Vec<spool::Entry>)> {
    let first = pending.next()?;
    let stream = first.stream().to_owned();
    let mut entries = vec![first];
    while let Some(entry) = pending.next_if(|entry| entry.stream() == stream) {
        entries.push(entry);
    }
    Some((stream, entries))
}

struct Link {
    read: Chain<std::io::Cursor<Vec<u8>>, ReadHalf<Stream>>,
    write: WriteHalf<Stream>,
    unnamed: Option<Vec<u8>>,
    named: NamedPreparations,
}

struct Response {
    outcome: Outcome,
    status: u8,
    parsed: usize,
    closed: usize,
}

struct NamedPreparations {
    frames: BTreeMap<String, Vec<u8>>,
    bytes: usize,
    limit: usize,
}

impl NamedPreparations {
    fn observe(&mut self, frames: &[Vec<u8>], mut parsed: usize, mut closed: usize) {
        for frame in frames {
            if parsed == 0 && closed == 0 {
                break;
            }
            match frame.first() {
                Some(b'P') if parsed > 0 => parsed -= 1,
                Some(b'C') if closed > 0 => closed -= 1,
                _ => continue,
            }
            if let Some(name) = protocol::statement_name(frame).filter(|name| !name.is_empty()) {
                if let Some(old) = self.frames.remove(name) {
                    self.bytes -= old.len();
                }
                if frame[0] == b'P' && self.bytes.saturating_add(frame.len()) <= self.limit {
                    self.bytes += frame.len();
                    self.frames.insert(name.to_owned(), frame.clone());
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Counts {
    submitted: AtomicU64,
    matches: AtomicU64,
    mismatches: AtomicU64,
    dropped: AtomicU64,
    timeouts: AtomicU64,
    failed: AtomicU64,
    live_micros: AtomicU64,
    shadow_micros: AtomicU64,
    queued: AtomicUsize,
    connected: AtomicUsize,
    capturing: AtomicUsize,
    replication: AtomicUsize,
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct Stalled {
    pub(crate) stream: String,
    pub(crate) unit: u64,
    pub(crate) reason: &'static str,
    discarded: bool,
}

pub(crate) struct Manager {
    configuration: watch::Receiver<Arc<Config>>,
    upstream: TcpUpstream,
    slab: Arc<BufferSlab>,
    primaries: Arc<crate::primary_watch::PrimaryWatches>,
    replicas: Arc<crate::replicas::ReplicaSets>,
    counts: Counts,
    stalled: Mutex<BTreeMap<String, Stalled>>,
    journal: Mutex<Option<spool::Journal>>,
}

impl Manager {
    pub(crate) fn new(
        configuration: watch::Receiver<Arc<Config>>,
        upstream: TcpUpstream,
        slab: Arc<BufferSlab>,
        primaries: Arc<crate::primary_watch::PrimaryWatches>,
        replicas: Arc<crate::replicas::ReplicaSets>,
    ) -> Arc<Self> {
        Arc::new(Self {
            configuration,
            upstream,
            slab,
            primaries,
            replicas,
            counts: Counts::default(),
            stalled: Mutex::new(BTreeMap::new()),
            journal: Mutex::default(),
        })
    }

    pub(crate) fn attach(
        self: &Arc<Self>,
        grant: &Grant,
        startup: &StartupInfo,
        seed: u64,
        pending: &[u8],
    ) -> Option<Box<Attach>> {
        let config = self.configuration.borrow();
        let tenant = grant.tenant.as_str();
        let rule = config.shadow.tenants.get(tenant)?;
        if rule.percent == 0 || !rule.matches(startup) {
            return None;
        }
        let Some(selection) = Selection::from_grant(&config.shadow, rule, grant) else {
            self.counts.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        if selection.ready().is_some_and(|selected| {
            selected.sampling == Sampling::Session && !sample(seed, rule.percent)
        }) {
            return None;
        }
        let capture_slot = Slot::take(
            self,
            Capacity::Capture,
            config
                .shadow
                .connections
                .saturating_add(config.shadow.queue),
        )?;
        let mut capture = Capture::new(config.shadow.unit_bytes);
        capture.startup(&startup.settings, rule.writes);
        if !capture.input(pending) {
            return None;
        }
        Some(Box::new(Attach {
            capture,
            capture_slot: Some(capture_slot),
            manager: Arc::clone(self),
            selection,
            seed,
            index: 0,
            disabled: false,
            worker: None,
        }))
    }

    pub(crate) fn live_replication(&self) -> bool {
        self.configuration.borrow().live_replication_limit != 0
    }

    pub(crate) fn reserve_replication(self: &Arc<Self>) -> Option<Slot> {
        Slot::take(
            self,
            Capacity::Replication,
            self.configuration.borrow().live_replication_limit as usize,
        )
    }

    pub(crate) fn enabled(&self) -> bool {
        !self.configuration.borrow().shadow.tenants.is_empty()
    }

    fn allowed(&self, selected: &Selected) -> bool {
        let config = self.configuration.borrow();
        config.shadow.tenants.get(&selected.tenant) == Some(&selected.rule)
            && config.shadow.targets.get(&selected.target_name) == Some(&selected.target)
            && !self.primaries.is_live_endpoint(&selected.target.server)
            && self.replicas.probes_to(&selected.target.server) == 0
            && !config
                .servers
                .iter()
                .any(|entry| entry.server == selected.target.server)
    }

    async fn revoked(&self, selected: &Selected) {
        let mut configuration = self.configuration.clone();
        let mut replicas = self.replicas.topology_changes();
        loop {
            let _ = configuration.borrow_and_update();
            if !self.allowed(selected) {
                return;
            }
            tokio::select! {
                Ok(()) = configuration.changed() => {}
                Ok(()) = replicas.changed() => {}
            }
        }
    }

    pub(crate) fn stalled(&self) -> Vec<Stalled> {
        self.stalled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|entry| !entry.discarded)
            .cloned()
            .collect()
    }

    pub(crate) fn metrics(&self) -> String {
        let c = &self.counts;
        let names = [
            ("submitted", c.submitted.load(Ordering::Relaxed)),
            ("match", c.matches.load(Ordering::Relaxed)),
            ("mismatch", c.mismatches.load(Ordering::Relaxed)),
            ("dropped", c.dropped.load(Ordering::Relaxed)),
            ("timeout", c.timeouts.load(Ordering::Relaxed)),
            ("failed", c.failed.load(Ordering::Relaxed)),
        ];
        let mut out = String::new();
        for (name, value) in names {
            let _ = writeln!(
                out,
                "pgprox_shadow_units_total{{outcome=\"{name}\"}} {value}"
            );
        }
        let _ = writeln!(
            out,
            "pgprox_shadow_duration_microseconds_total{{leg=\"live\"}} {}",
            c.live_micros.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "pgprox_shadow_duration_microseconds_total{{leg=\"shadow\"}} {}",
            c.shadow_micros.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "pgprox_shadow_queued {}",
            c.queued.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "pgprox_shadow_stalled {}",
            self.stalled
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .filter(|entry| !entry.discarded)
                .count()
        );
        out
    }

    fn is_stalled(&self, stream: &str) -> bool {
        self.stalled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(stream)
    }

    pub(crate) async fn discard(self: &Arc<Self>, stream: String) -> bool {
        if !self.is_stalled(&stream) {
            return false;
        }
        let directory = self.configuration.borrow().shadow.spool.clone();
        let Some(directory) = directory else {
            return false;
        };
        let manager = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let mut journal = manager
                .journal
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let discarded = spool::entries(&directory)
                .into_iter()
                .filter(|entry| entry.stream() == stream)
                .all(|entry| spool::Journal::remove(journal.as_mut(), &entry).is_ok());
            if discarded
                && let Some(entry) = manager
                    .stalled
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get_mut(&stream)
            {
                entry.discarded = true;
            }
            discarded
        })
        .await
        .unwrap_or(false)
    }

    pub(crate) async fn recover(self: Arc<Self>) {
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let destinations = Arc::new(DurableDestinations::default());
        let mut workers = tokio::task::JoinSet::new();
        let mut active = HashMap::new();
        let mut pending: PendingEntries = Vec::new().into_iter().peekable();
        loop {
            let (directory, retention, timeout, limit, destination_limit) = {
                let config = self.configuration.borrow();
                let limit = config.shadow.connections.min(MAX_DURABLE_WORKERS);
                let mut servers = config.shadow.targets.values().map(|target| &target.server);
                let first = servers.next();
                let independent = servers.any(|server| Some(server) != first);
                (
                    config.shadow.spool.clone(),
                    config.shadow.retention,
                    config.shadow.timeout,
                    limit,
                    if independent {
                        limit.div_ceil(2)
                    } else {
                        limit
                    },
                )
            };
            while workers.len() < limit
                && let Some((stream, entries)) = next_stream(&mut pending)
            {
                if self.is_stalled(&stream) {
                    continue;
                }
                let manager = Arc::clone(&self);
                let destinations = Arc::clone(&destinations);
                let name = stream.clone();
                let handle = workers.spawn(async move {
                    manager
                        .recover_stream(
                            stream,
                            entries,
                            retention,
                            timeout,
                            &destinations,
                            destination_limit,
                        )
                        .await;
                });
                active.insert(handle.id(), name);
            }
            tokio::select! {
                Some(joined) = workers.join_next_with_id(), if !workers.is_empty() => {
                    let id = joined.map_or_else(|error| error.id(), |(id, ())| id);
                    active.remove(&id);
                }
                _ = ticks.tick() => {
                    if pending.peek().is_none() && workers.len() < limit
                        && let Some(directory) = directory
                        && let Ok(mut entries) = tokio::task::spawn_blocking(move || spool::entries(&directory)).await
                    {
                        // Workers may have removed files while the directory was
                        // being scanned. Keep their stream out of the snapshot.
                        entries.retain(|entry| !active.values().any(|name| name == entry.stream()));
                        pending = entries.into_iter().peekable();
                    }
                }
            }
        }
    }

    async fn recover_stream(
        self: &Arc<Self>,
        stream: String,
        entries: Vec<spool::Entry>,
        retention: Duration,
        timeout: Duration,
        destinations: &Arc<DurableDestinations>,
        limit: usize,
    ) {
        let mut permit: Option<DurablePermit> = None;
        let mut connection = None;
        for entry in entries {
            if entry.uncertain() {
                self.stall(stream, entry.index(), "uncertain_write");
                return;
            }
            let entry_data = tokio::task::spawn_blocking(move || {
                let record = if entry.expired(retention) {
                    None
                } else {
                    entry.read()
                };
                (entry, record)
            })
            .await;
            let Ok((mut entry, record)) = entry_data else {
                return;
            };
            let Some(record) = record else {
                self.counts.dropped.fetch_add(1, Ordering::Relaxed);
                spool::remove(self, entry).await;
                self.stall(stream, 0, "invalid_or_expired_entry");
                return;
            };
            let Some(selected) = self.recover_selection(&record) else {
                self.counts.dropped.fetch_add(1, Ordering::Relaxed);
                spool::remove(self, entry).await;
                connection = None;
                permit = None;
                continue;
            };
            if connection.is_none() && record.unit.requires_connection
                || permit
                    .as_ref()
                    .is_some_and(|permit| permit.server != selected.backend.server)
            {
                self.stall(stream, record.index, "unrecoverable_session_state");
                return;
            }
            if permit.is_none() {
                permit = destinations.admit(&selected.backend.server, limit);
                if permit.is_none() {
                    return;
                }
            }
            let started = Instant::now();
            let result = self
                .replay_pending(
                    &mut connection,
                    &selected,
                    &record.unit,
                    &mut entry,
                    timeout,
                )
                .await;
            if let Some(outcome) = result {
                if !spool::remove(self, entry).await {
                    self.stall(stream, record.index, "uncertain_write");
                    return;
                }
                compare(self, &record.unit, &outcome, started.elapsed());
            } else if entry.uncertain() {
                self.stall(stream, record.index, "uncertain_write");
                return;
            } else {
                self.counts.failed.fetch_add(1, Ordering::Relaxed);
                return;
            }
            if selected.sampling == Sampling::Transaction {
                connection = None;
            }
        }
    }

    async fn replay_pending(
        self: &Arc<Self>,
        connection: &mut Option<(Link, Slot)>,
        selected: &Selected,
        unit: &Unit,
        entry: &mut spool::Entry,
        timeout: Duration,
    ) -> Option<Outcome> {
        let deadline = tokio::time::Instant::now() + timeout;
        let fresh = connection.is_none();
        if fresh {
            *connection = tokio::time::timeout_at(deadline, self.connect(selected))
                .await
                .ok()?;
        }
        let (link, _) = connection.as_mut()?;
        // Finish the disk barrier without cancellation. If the node dies
        // after this marker, recovery must hold the entry for investigation.
        if selected.rule.writes == Writes::Commit
            && unit.commits
            && !spool::mark_intent(self, entry).await
        {
            return None;
        }
        tokio::time::timeout_at(deadline, async {
            tokio::select! {
                biased;
                () = self.revoked(selected) => None,
                result = replay(link, selected, unit, self, fresh) => result,
            }
        })
        .await
        .ok()
        .flatten()
    }

    fn recover_selection(&self, record: &spool::Record) -> Option<Selected> {
        let config = self.configuration.borrow();
        let target = config.shadow.targets.get(&record.target)?;
        let rule = config.shadow.tenants.get(&record.tenant)?;
        if !rule.targets.contains(&record.target)
            || !record.target_matches(target)
            || expired(record.expires_at)
            || rule.delivery != Delivery::Durable
            || spool::policy(rule, target) != record.policy
        {
            return None;
        }
        Some(Selected {
            tenant: record.tenant.clone(),
            target_name: record.target.clone(),
            target: target.clone(),
            rule: rule.clone(),
            backend: configured_backend(target)?,
            sampling: if record.transaction_sampling {
                Sampling::Transaction
            } else {
                Sampling::Session
            },
            expires_at: record.expires_at,
        })
    }

    fn stall(&self, stream: String, unit: u64, reason: &'static str) {
        let report = Stalled {
            stream: stream.clone(),
            unit,
            reason,
            discarded: false,
        };
        self.stalled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(stream, report.clone());
        tracing::warn!(shadow_stream = %report.stream, shadow_unit = unit, reason, "shadow replay stopped");
    }

    async fn connect(self: &Arc<Self>, selected: &Selected) -> Option<(Link, Slot)> {
        if !self.allowed(selected) {
            return None;
        }
        let (capacity, unit_bytes) = {
            let config = self.configuration.borrow();
            (config.shadow.connections, config.shadow.unit_bytes)
        };
        let slot = Slot::take(self, Capacity::Connections, capacity)?;
        let connector = PgConnector::new(self.upstream.clone(), Arc::clone(&self.slab));
        let key = selected.backend.pool_key();
        connector.learn(&selected.backend);
        let (stream, buffered) = connector.open(&key).await.ok()?.wire.into_parts();
        let (read, write) = tokio::io::split(stream);
        let mut connection = Link {
            read: std::io::Cursor::new(buffered).chain(read),
            write,
            unnamed: None,
            named: NamedPreparations {
                frames: BTreeMap::new(),
                bytes: 0,
                limit: unit_bytes,
            },
        };
        if selected.rule.writes == Writes::ReadOnly {
            let result = query(&mut connection, "SET default_transaction_read_only = on").await?;
            if result.outcome.error.is_some() || result.status != b'I' {
                return None;
            }
        }
        Some((connection, slot))
    }
}

trait StartupMatch {
    fn matches(&self, startup: &StartupInfo) -> bool;
}

impl StartupMatch for Rule {
    fn matches(&self, startup: &StartupInfo) -> bool {
        let app = startup
            .settings
            .iter()
            .rev()
            .find(|(key, _)| key == "application_name");
        self.database
            .as_ref()
            .is_none_or(|name| name == &startup.database)
            && self.role.as_ref().is_none_or(|role| role == &startup.user)
            && self
                .application
                .as_ref()
                .is_none_or(|value| app.is_some_and(|(_, name)| value == name))
    }
}

struct Selected {
    tenant: String,
    target_name: String,
    target: Target,
    rule: Rule,
    backend: Backend,
    sampling: Sampling,
    expires_at: Option<std::time::SystemTime>,
}

#[derive(Clone)]
enum Selection {
    Ready(Arc<Selected>),
    Pending(Arc<PendingSelection>),
}

struct PendingSelection {
    grant: Grant,
    rule: Rule,
    offer: watch::Receiver<Option<Offer>>,
}

impl Selection {
    fn from_grant(
        config: &pgprox_core::shadow::Config,
        rule: &Rule,
        grant: &Grant,
    ) -> Option<Self> {
        let offer = match grant.shadow.as_deref() {
            Some(OfferSource::Offered(offer)) => Some(offer.clone()),
            Some(OfferSource::Pending(pending)) => {
                let offer = pending.borrow().clone();
                if offer.is_none() && pending.has_changed().is_ok() {
                    return Some(Self::Pending(Arc::new(PendingSelection {
                        grant: grant.clone(),
                        rule: rule.clone(),
                        offer: pending.clone(),
                    })));
                }
                // The sender may have published between borrow and checking
                // for closure.
                offer.or_else(|| pending.borrow().clone())
            }
            None => None,
        };
        select(config, rule, grant, offer.as_ref()).map(|value| Self::Ready(Arc::new(value)))
    }

    fn ready(&self) -> Option<&Selected> {
        match self {
            Self::Ready(selected) => Some(selected),
            Self::Pending(_) => None,
        }
    }

    fn rule(&self) -> &Rule {
        match self {
            Self::Ready(selected) => &selected.rule,
            Self::Pending(pending) => &pending.rule,
        }
    }

    async fn resolve(self, manager: &Manager) -> Option<Arc<Selected>> {
        match self {
            Self::Ready(selected) => Some(selected),
            Self::Pending(pending) => {
                let mut offer = pending.offer.clone();
                // The provider owns the callback deadline. All jobs and the
                // attached session must see the same proposal or fallback.
                let _ = offer.wait_for(Option::is_some).await;
                pending.select(manager, offer.borrow().as_ref())
            }
        }
    }
}

impl PendingSelection {
    fn select(&self, manager: &Manager, offer: Option<&Offer>) -> Option<Arc<Selected>> {
        let config = manager.configuration.borrow();
        if config.shadow.tenants.get(self.grant.tenant.as_str()) != Some(&self.rule) {
            return None;
        }
        select(&config.shadow, &self.rule, &self.grant, offer).map(Arc::new)
    }
}

fn configured_backend(target: &Target) -> Option<Backend> {
    Some(Backend {
        zone: None,
        server: target.server.clone(),
        database: Arc::from(target.database.as_str()),
        user: Arc::from(target.role.as_str()),
        tls: tls(target),
        password: SecretString::new(std::env::var(target.password_env.as_ref()?).ok()?),
    })
}

fn tls(target: &Target) -> TlsMode {
    if target.tls {
        TlsMode::Verified
    } else {
        TlsMode::Disabled
    }
}

fn matches_target(backend: &Backend, target: &Target) -> bool {
    backend.server == target.server
        && backend.database.as_ref() == target.database
        && backend.user.as_ref() == target.role
        && backend.tls == tls(target)
}

fn select(
    config: &pgprox_core::shadow::Config,
    rule: &Rule,
    grant: &Grant,
    offer: Option<&Offer>,
) -> Option<Selected> {
    let (name, target, backend, sampling) = if rule.resolver {
        let offer = offer?;
        let backend = offer.backend.as_ref()?;
        let (name, target) = rule
            .targets
            .iter()
            .filter_map(|name| config.targets.get(name).map(|t| (name, t)))
            .find(|(_, target)| matches_target(backend, target))?;
        (name, target, backend.clone(), offer.sampling)
    } else {
        let name = rule.targets.first()?;
        let target = config.targets.get(name)?;
        (
            name,
            target,
            configured_backend(target)?,
            offer.map_or(rule.sampling, |value| value.sampling),
        )
    };
    if target.server == grant.primary.server
        || grant.replicas.iter().any(|r| target.server == r.server)
    {
        return None;
    }
    Some(Selected {
        tenant: grant.tenant.as_str().into(),
        target_name: name.clone(),
        target: target.clone(),
        backend,
        rule: rule.clone(),
        sampling,
        expires_at: grant.claims.expires_at,
    })
}

fn sample(seed: u64, percent: u8) -> bool {
    let mixed = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (mixed ^ (mixed >> 31)) % 100 < u64::from(percent)
}

#[derive(Clone, Copy)]
enum Capacity {
    Queue,
    Connections,
    Replication,
    Capture,
}

pub(crate) struct Slot {
    manager: Arc<Manager>,
    kind: Capacity,
}

impl Slot {
    fn take(manager: &Arc<Manager>, kind: Capacity, limit: usize) -> Option<Self> {
        counter(manager, kind)
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < limit).then(|| n + 1)
            })
            .ok()?;
        Some(Self {
            manager: Arc::clone(manager),
            kind,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        counter(&self.manager, self.kind).fetch_sub(1, Ordering::Relaxed);
    }
}

fn counter(manager: &Manager, kind: Capacity) -> &AtomicUsize {
    match kind {
        Capacity::Queue => &manager.counts.queued,
        Capacity::Connections => &manager.counts.connected,
        Capacity::Replication => &manager.counts.replication,
        Capacity::Capture => &manager.counts.capturing,
    }
}

struct Job {
    unit: Unit,
    index: u64,
    _slot: Slot,
    done: oneshot::Sender<()>,
    sampled: bool,
}

pub(crate) struct Attach {
    capture: Capture,
    capture_slot: Option<Slot>,
    manager: Arc<Manager>,
    selection: Selection,
    seed: u64,
    index: u64,
    disabled: bool,
    worker: Option<mpsc::Sender<Job>>,
}

impl Attach {
    pub(crate) fn wire<S>(self: Box<Self>, io: S) -> Io<S> {
        Io {
            inner: io,
            session: self,
            observed: 0,
            wait: None,
        }
    }

    fn stop(&mut self) {
        if !self.disabled {
            self.manager.counts.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.disabled = true;
        self.capture = Capture::new(0);
        self.capture_slot = None;
        self.worker = None;
    }

    fn received(&mut self, bytes: &[u8]) {
        if !self.disabled && !self.capture.input(bytes) {
            self.stop();
        }
    }

    fn sent(&mut self, bytes: &[u8]) -> Option<Wait> {
        if self.disabled {
            return None;
        }
        if let Selection::Pending(pending) = &self.selection {
            let offer = pending.offer.borrow().clone();
            if offer.is_some() || pending.offer.has_changed().is_err() {
                let offer = offer.or_else(|| pending.offer.borrow().clone());
                let Some(selected) = pending.select(&self.manager, offer.as_ref()) else {
                    self.stop();
                    return None;
                };
                if selected.sampling == Sampling::Session
                    && !sample(self.seed, selected.rule.percent)
                {
                    self.stop();
                    return None;
                }
                self.selection = Selection::Ready(selected);
            }
        }
        let rule = self.selection.rule();
        let sampling = self.selection.ready().map(|ready| ready.sampling);
        let delivery = rule.delivery;
        let mut units = Vec::new();
        let index = Cell::new(self.index);
        let ok = self.capture.output_sampled(
            bytes,
            rule.writes,
            rule.client_opt_in,
            || {
                let next = index.get().wrapping_add(1);
                index.set(next);
                sampling != Some(Sampling::Transaction)
                    || sample(self.seed.wrapping_add(next), rule.percent)
            },
            |unit| units.push((index.get(), unit)),
        );
        self.index = index.get();
        if !units.is_empty()
            && self
                .selection
                .ready()
                .is_some_and(|selected| !self.manager.allowed(selected))
        {
            self.stop();
            return None;
        }
        let mut replies = Vec::new();
        for (index, unit) in units {
            if let Some(reply) = self.submit(index, unit, sampling.is_some()) {
                replies.push(reply);
            }
        }
        if !ok {
            self.stop();
        }
        if replies.is_empty() || delivery != Delivery::Wait {
            return None;
        }
        let manager = Arc::clone(&self.manager);
        let limit = manager.configuration.borrow().shadow.wait_timeout;
        Some(Box::pin(async move {
            if tokio::time::timeout(limit, async {
                for reply in replies {
                    let _ = reply.await;
                }
            })
            .await
            .is_err()
            {
                manager.counts.timeouts.fetch_add(1, Ordering::Relaxed);
            }
        }))
    }

    fn submit(&mut self, index: u64, unit: Unit, sampled: bool) -> Option<oneshot::Receiver<()>> {
        if self.disabled {
            return None;
        }
        let capacity = self.manager.configuration.borrow().shadow.queue;
        let Some(slot) = Slot::take(&self.manager, Capacity::Queue, capacity) else {
            // A pending offer can select session sampling. Drain the prefix
            // already queued, and close capture before it can queue past a gap.
            if self
                .selection
                .ready()
                .is_none_or(|selected| selected.sampling == Sampling::Session)
            {
                self.stop();
            } else {
                self.manager.counts.dropped.fetch_add(1, Ordering::Relaxed);
            }
            return None;
        };
        let sender = self.worker.get_or_insert_with(|| {
            let (sender, receiver) = mpsc::channel(capacity);
            tokio::spawn(serve_stream(
                Arc::clone(&self.manager),
                self.selection.clone(),
                self.seed,
                receiver,
            ));
            sender
        });
        let (done, reply) = oneshot::channel();
        if sender
            .try_send(Job {
                unit,
                index,
                _slot: slot,
                done,
                sampled,
            })
            .is_err()
        {
            self.stop();
            return None;
        }
        self.manager
            .counts
            .submitted
            .fetch_add(1, Ordering::Relaxed);
        Some(reply)
    }
}

pub(crate) struct Io<S> {
    inner: S,
    session: Box<Attach>,
    observed: usize,
    wait: Option<Wait>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Io<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) {
            self.session.received(&buf.filled()[before..]);
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Io<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.observed == 0 && !buf.is_empty() {
            self.observed = buf.len();
            self.wait = self.session.sent(buf);
        }
        if let Some(wait) = &mut self.wait {
            if wait.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.wait = None;
        }
        let written = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = written {
            self.observed = self.observed.saturating_sub(written);
        }
        written
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn serve_stream(
    manager: Arc<Manager>,
    selection: Selection,
    seed: u64,
    mut rx: mpsc::Receiver<Job>,
) {
    let Some(selected) = selection.resolve(&manager).await else {
        return;
    };
    if selected.sampling == Sampling::Session && !sample(seed, selected.rule.percent) {
        return;
    }
    let stream = format!("{seed:016x}");
    let mut connection = None;
    while let Some(job) = rx.recv().await {
        if !job.sampled
            && selected.sampling == Sampling::Transaction
            && !sample(seed.wrapping_add(job.index), selected.rule.percent)
        {
            continue;
        }
        let timeout = manager.configuration.borrow().shadow.timeout;
        if !manager.allowed(&selected) || expired(selected.expires_at) {
            manager.counts.dropped.fetch_add(1, Ordering::Relaxed);
            break;
        }
        if selected.rule.delivery == Delivery::Durable {
            if manager.is_stalled(&stream)
                || !spool::persist(
                    &manager,
                    spool::Record::from_unit(&selected, &stream, job.index, job.unit),
                )
                .await
            {
                manager.counts.dropped.fetch_add(1, Ordering::Relaxed);
                break;
            }
            let _ = job.done.send(());
            continue;
        }

        let started = Instant::now();
        let result = tokio::time::timeout(timeout, async {
            let fresh = connection.is_none();
            if fresh {
                connection = manager.connect(&selected).await;
            }
            let (connection, _) = connection.as_mut()?;
            tokio::select! {
                biased;
                () = manager.revoked(&selected) => None,
                result = replay(connection, &selected, &job.unit, &manager, fresh) => result,
            }
        })
        .await;
        let _ = job.done.send(());
        if let Ok(Some(shadow)) = result {
            compare(&manager, &job.unit, &shadow, started.elapsed());
        } else {
            manager.counts.failed.fetch_add(1, Ordering::Relaxed);
            if selected.sampling == Sampling::Session {
                break;
            }
        }
        if selected.sampling == Sampling::Transaction {
            connection = None;
        }
    }
}

fn expired(at: Option<std::time::SystemTime>) -> bool {
    at.is_some_and(|time| time <= std::time::SystemTime::now())
}

fn compare(manager: &Manager, unit: &Unit, shadow: &Outcome, elapsed: Duration) {
    let shadow_micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    manager
        .counts
        .live_micros
        .fetch_add(unit.live_micros, Ordering::Relaxed);
    manager
        .counts
        .shadow_micros
        .fetch_add(shadow_micros, Ordering::Relaxed);
    if unit.live == *shadow {
        manager.counts.matches.fetch_add(1, Ordering::Relaxed);
    } else {
        manager.counts.mismatches.fetch_add(1, Ordering::Relaxed);
        tracing::info!(live = ?unit.live, shadow = ?shadow, live_micros = unit.live_micros,
            shadow_micros, "shadow outcome differs");
    }
}

async fn replay(
    connection: &mut Link,
    selected: &Selected,
    unit: &Unit,
    manager: &Manager,
    restore_state: bool,
) -> Option<Outcome> {
    let read_only = selected.rule.writes == Writes::ReadOnly;
    let rollback = selected.rule.writes == Writes::Rollback || !unit.commits;
    let protect = read_only || rollback;
    let wrapped = protect && !unit.explicit_tx;
    if restore_state && unit.requires_connection {
        return None;
    }
    restore_state_for_unit(connection, unit, read_only, restore_state).await?;
    if read_only && unit.explicit_tx {
        let default = query(connection, "SET default_transaction_read_only = on").await?;
        if default.outcome.error.is_some() || default.status != b'I' {
            return None;
        }
    }
    if wrapped {
        let command = if read_only {
            "BEGIN READ ONLY"
        } else {
            "BEGIN"
        };
        let opened = query(connection, command).await?;
        if opened.outcome.error.is_some() || opened.status != b'T' {
            return None;
        }
    }
    // Simple-query transaction controls clear the unnamed prepared statement on
    // both fresh and reused connections. Restore it in the new transaction.
    if protocol::needs_unnamed(&unit.frames)
        && let Some(unnamed) = exchanges(&unit.restore).find(|batch| unnamed_parse(batch))
        && connection.unnamed.as_deref() != Some(unnamed[0].as_slice())
    {
        let restored = exchange(connection, unnamed).await?;
        let expected = if wrapped { b'T' } else { b'I' };
        if restored.outcome.error.is_some() || restored.status != expected {
            return None;
        }
    }
    let mut outcome = Outcome::default();
    let mut batches = exchanges(&unit.frames).peekable();
    while let Some(batch) = batches.next() {
        if !manager.allowed(selected) {
            return None;
        }
        let response = exchange(connection, batch).await?;
        if (wrapped || (protect && batches.peek().is_some())) && response.status == b'I' {
            // The shadow exited the protected transaction early. Sending a
            // later exchange could execute it in an autocommit transaction.
            return None;
        }
        if !wrapped && batches.peek().is_none() && response.status != b'I' {
            return None;
        }
        outcome.extend(response.outcome);
    }
    if wrapped {
        let command = if rollback { "ROLLBACK" } else { "COMMIT" };
        let closed = query(connection, command).await?;
        if closed.outcome.error.is_some() || closed.status != b'I' {
            return None;
        }
    }
    if selected.rule.writes == Writes::Rollback && unit.commits {
        for setting in exchanges(&unit.projection) {
            if exchange(connection, setting).await?.outcome.error.is_some() {
                return None;
            }
        }
    }
    Some(outcome)
}

fn unnamed_parse(batch: &[Vec<u8>]) -> bool {
    matches!(
        batch
            .first()
            .and_then(|frame| protocol::unnamed_change(frame)),
        Some(UnnamedChange::Replace(_))
    )
}

async fn restore_state_for_unit(
    connection: &mut Link,
    unit: &Unit,
    read_only: bool,
    fresh: bool,
) -> Option<()> {
    let mut prepares = Vec::new();
    for restore in exchanges(&unit.restore) {
        let frame = &restore[0];
        if frame[0] == b'P' {
            if let Some(name) = protocol::statement_name(frame).filter(|name| !name.is_empty())
                && connection.named.frames.get(name) != Some(frame)
            {
                if !fresh {
                    // A skipped Close or an untracked statement can leave an older definition.
                    let mut close = Vec::new();
                    pgprox_proto::encode_frontend::close_statement(&mut close, name);
                    prepares.push(close);
                }
                prepares.push(frame.clone());
            }
        } else if fresh
            && (!read_only
                || protocol::sql(b'Q', &frame[5..])
                    .is_some_and(|text| protocol::can_restore(text, Writes::ReadOnly)))
            && exchange(connection, restore).await?.outcome.error.is_some()
        {
            return None;
        }
    }
    if !prepares.is_empty() {
        prepares.push(protocol::packet(b'S', &[]));
        let restored = exchange(connection, &prepares).await?;
        if restored.outcome.error.is_some() || restored.status != b'I' {
            return None;
        }
    }
    Some(())
}

fn exchanges(frames: &[Vec<u8>]) -> impl Iterator<Item = &[Vec<u8>]> {
    let mut left = frames;
    std::iter::from_fn(move || {
        let end = left
            .iter()
            .position(|frame| matches!(frame.first(), Some(b'Q' | b'S')))?
            + 1;
        let mut end_with_copy = end;
        while left
            .get(end_with_copy)
            .is_some_and(|frame| matches!(frame.first(), Some(b'd' | b'c' | b'f')))
        {
            end_with_copy += 1;
        }
        let (batch, tail) = left.split_at(end_with_copy);
        left = tail;
        Some(batch)
    })
}

async fn query(connection: &mut Link, sql: &str) -> Option<Response> {
    let mut frame = Vec::new();
    pgprox_proto::encode_frontend::query(&mut frame, sql);
    exchange(connection, &[frame]).await
}

async fn exchange(connection: &mut Link, frames: &[Vec<u8>]) -> Option<Response> {
    // A server may be sending rows or COPY output while a pipelined client
    // still has more frames to send. Let both socket directions make progress.
    let write = async {
        for frame in frames {
            connection.write.write_all(frame).await?;
        }
        connection.write.flush().await
    };
    let ((), outcome) = tokio::try_join!(write, replies(&mut connection.read)).ok()?;
    connection
        .named
        .observe(frames, outcome.parsed, outcome.closed);
    if let Some(change) = frames
        .iter()
        .rev()
        .find_map(|frame| protocol::unnamed_change(frame))
    {
        connection.unnamed = match change {
            UnnamedChange::Replace(frame) if outcome.outcome.error.is_none() => {
                Some(frame.to_vec())
            }
            UnnamedChange::Clear | UnnamedChange::Replace(_) => None,
        };
    }
    Some(outcome)
}

async fn replies(read: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Response> {
    let mut result = Outcome::default();
    let mut scratch = [0; 8192];
    let mut body = Vec::new();
    let mut parsed = 0;
    let mut closed = 0;
    loop {
        let mut header = [0; 5];
        read.read_exact(&mut header).await?;
        let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let tag = header[0];
        if !(4..=pgprox_proto::frame::DEFAULT_MAX_FRAME).contains(&length) {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let length = length - 4;
        parsed += usize::from(tag == b'1' && length == 0);
        closed += usize::from(tag == b'3' && length == 0);
        if matches!(tag, b'C' | b'E' | b'Z') && length <= 64 * 1024 {
            body.resize(length, 0);
            read.read_exact(&mut body).await?;
            if tag == b'Z' {
                return match body.as_slice() {
                    &[status @ (b'I' | b'T' | b'E')] => Ok(Response {
                        outcome: result,
                        status,
                        parsed,
                        closed,
                    }),
                    _ => Err(std::io::ErrorKind::InvalidData.into()),
                };
            }
            result.observe(tag, &body);
        } else {
            result.observe(tag, &[]);
            let mut left = length;
            while left != 0 {
                let chunk = left.min(scratch.len());
                read.read_exact(&mut scratch[..chunk]).await?;
                left -= chunk;
            }
        }
    }
}
