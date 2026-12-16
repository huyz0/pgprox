//! What to tell a client about a server it has not connected to yet.
//!
//! A client finishes authenticating and expects a `ParameterStatus` set before
//! its first `ReadyForQuery`: `server_version`, `client_encoding`, `DateStyle`
//! and the rest. Drivers read them. `server_version` in particular decides
//! which syntax a driver will use, so inventing a value here produces bugs
//! that look like the database is broken.
//!
//! But no upstream connection has been opened at that point, and opening one
//! per client would defeat the entire design: a client that connects and sits
//! idle is supposed to cost a socket and no database connection at all.
//!
//! So the values come from a probe connection, opened once per server and
//! database and then remembered. Every real connection refreshes the entry as
//! it opens, so the probe is only ever paid for the first client of a
//! database.
//!
//! # What is deliberately not passed on
//!
//! `application_name`. The proxy sets its own on upstream connections so a DBA
//! reading `pg_stat_activity` can see which process holds them. Reporting that
//! back to a client would tell it its application is called `pgprox`, silently
//! overwriting what it set in its own startup packet.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pgprox_core::auth::Backend;
use pgprox_core::buf::BufferSlab;
use pgprox_core::ids::{Lsn, PoolKey, ServerId};
use pgprox_core::pool::PoolError;
use pgprox_proto::backend::{self, BackendMessage};
use pgprox_proto::encode_frontend;
use pgprox_proto::frame::{DEFAULT_MAX_FRAME, Frame, Tag};
use pgprox_route::poller::{Probe, ReplicaProbe};

use crate::connect::{PgConnector, Upstream, Upstreamed};
use crate::shell::Wire;

/// Parameters a client is told about, in the order the server sent them.
pub type Parameters = Arc<[(String, String)]>;

/// Parameters the proxy sets for its own purposes and does not pass on.
///
/// One entry, and it is here rather than inline so the reason travels with the
/// list if it ever grows.
const NOT_THE_CLIENTS: [&str; 1] = ["application_name"];

/// One `ParameterStatus` set per server and database.
#[derive(Debug, Default)]
pub struct ParameterCache {
    entries: Mutex<HashMap<(ServerId, String), Parameters>>,
    probes: AtomicU64,
}

impl ParameterCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many probe connections have been opened.
    ///
    /// Exposed because "the cache works" is not observable any other way, and
    /// a cache that silently stopped hitting would show up as latency rather
    /// than as an error.
    #[must_use]
    pub fn probes(&self) -> u64 {
        self.probes.load(Ordering::Relaxed)
    }

    /// How many server-and-database pairs are known.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether nothing is known yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// What a client of this database should be told, if it is known.
    #[must_use]
    pub fn get(&self, server: &ServerId, database: &str) -> Option<Parameters> {
        self.lock()
            .get(&(server.clone(), database.to_owned()))
            .cloned()
    }

    /// Records what a server said, from any connection.
    ///
    /// Called for every connection the connector opens, not only for probes,
    /// so the first real client of a database usually makes the probe
    /// unnecessary for the second.
    pub fn record(&self, server: &ServerId, database: &str, parameters: &[(String, String)]) {
        let kept: Parameters = parameters
            .iter()
            .filter(|(name, _)| !NOT_THE_CLIENTS.contains(&name.as_str()))
            .cloned()
            .collect();
        self.lock()
            .insert((server.clone(), database.to_owned()), kept);
    }

    /// What to tell a client, opening a probe connection if nothing is known.
    ///
    /// # Errors
    ///
    /// Fails when the probe connection cannot be opened, which is the same
    /// failure the client's first query would hit anyway, reported earlier.
    pub async fn ensure<U: Upstream + 'static>(
        &self,
        connector: &PgConnector<U>,
        backend: &Backend,
    ) -> Result<Parameters, PoolError> {
        self.ensure_pool(connector, &backend.pool_key()).await
    }

    /// What to tell a client whose upstream credentials have a pool binding.
    ///
    /// # Errors
    ///
    /// Fails when the probe connection cannot be opened or reports no parameters.
    pub async fn ensure_pool<U: Upstream + 'static>(
        &self,
        connector: &PgConnector<U>,
        key: &PoolKey,
    ) -> Result<Parameters, PoolError> {
        let server = key.server();
        let database = key.database();
        if let Some(known) = self.get(server, database) {
            return Ok(known);
        }

        self.probes.fetch_add(1, Ordering::Relaxed);
        let mut opened = connector.open(key).await?;
        self.record(server, database, &opened.parameters);

        // The connection is dropped here rather than kept. It was opened to
        // ask one question, and holding it would mean the first client of a
        // database costs an upstream connection it never uses, which is what
        // this whole module exists to avoid.
        //
        // `M88.9`. It leaves the same way `bin/pgprox/src/dial.rs`'s `retire`
        // leaves a connection the pool is done with: a `goodbye()` first. This
        // connection is fresh off `connector.open`, past authentication and at
        // `ReadyForQuery` with no query ever sent on it, which is exactly the
        // clean-close state `goodbye`'s own doc requires — not a connection
        // discarded mid-transaction or mid-COPY. Without it the backend has no
        // `Terminate` to notice and holds the slot until its own TCP timeout
        // fires, which under load is a real connection leak for a socket that
        // asked one question.
        opened.goodbye().await;

        self.get(server, database)
            .ok_or_else(|| PoolError::ConnectFailed {
                server: server.clone(),
                reason: "the probe connection reported no parameters".to_owned(),
            })
    }

    /// What to tell a client, asking `fetch` for a connection's parameters
    /// if nothing is known.
    ///
    /// `M140.0`. [`ensure_pool`](Self::ensure_pool) opens its probe straight
    /// through the connector, past the pool's queue and limits. When the
    /// server's connection cap was already held by other databases, that
    /// open was refused at once and the client's login failed with `53300`,
    /// though a transaction from it would have waited its turn like any
    /// other. The refusal never reached the pool either, so it was never
    /// counted as demand for the quota pass to answer. A caller passes a
    /// `fetch` that borrows through the pool instead, and the first login of
    /// a database waits in the same queue as its first query.
    ///
    /// # Errors
    ///
    /// Whatever `fetch` fails with.
    pub async fn ensure_through<F, Fut>(
        &self,
        server: &ServerId,
        database: &str,
        fetch: F,
    ) -> Result<Parameters, PoolError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<(String, String)>, PoolError>>,
    {
        if let Some(known) = self.get(server, database) {
            return Ok(known);
        }
        self.probes.fetch_add(1, Ordering::Relaxed);
        let parameters = fetch().await?;
        self.record(server, database, &parameters);
        self.get(server, database)
            .ok_or_else(|| PoolError::ConnectFailed {
                server: server.clone(),
                reason: "the probe connection reported no parameters".to_owned(),
            })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<(ServerId, String), Parameters>> {
        // Recovered rather than propagated: a poisoned lock here means another
        // thread panicked holding a map of version strings, and taking the
        // node down over that would be the larger failure.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The query a replica is asked, once per poll.
///
/// Two functions in one round trip. `pg_last_wal_replay_lsn()` answers how far
/// it has replayed, and `pg_is_in_recovery()` answers whether it is still a
/// replica at all: a promoted one keeps answering queries and its replay
/// position stops moving, which is the shape of a stale read that never
/// recovers.
///
/// The third, `pg_postmaster_start_time()`, says which postmaster answered,
/// so a primary's watcher can tell that a different server now answers at
/// the same address (`M114.3`). It is cheap: a value the server already holds.
///
/// The first column is the replay position on a server in recovery and the
/// current write position, `pg_current_wal_lsn()`, on one that is not. The
/// primary's watch asks the same question, and its answer is what a
/// replica's lag is measured against for `max_replica_lag` (ADR 0036). A
/// `CASE` rather than `COALESCE`, because `pg_current_wal_lsn()` raises an
/// error during recovery and must not be reached there.
pub const REPLICA_QUERY: &str = "SELECT CASE WHEN pg_is_in_recovery() \
     THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_lsn() END, \
     pg_is_in_recovery(), pg_postmaster_start_time()";

/// [`REPLICA_QUERY`] and the server's transaction count, for replicas whose
/// load decides whether reads stay in a zone. ADR 0043.
///
/// `pg_stat_database` is readable by every role and a standby counts its own
/// read-only transactions there, so no extra privilege is needed. Summing it
/// costs about half a millisecond over a thousand databases, which is why
/// only a watch with zones asks.
pub const REPLICA_LOAD_QUERY: &str = "SELECT CASE WHEN pg_is_in_recovery() \
     THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_lsn() END, \
     pg_is_in_recovery(), pg_postmaster_start_time(), \
     (SELECT sum(xact_commit + xact_rollback) FROM pg_stat_database)";

/// Why a server probe failed.
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    /// The node has no slot available for this endpoint.
    #[error("upstream probe has no connection slot")]
    AtCap,
    /// The server answered and refused the login password.
    #[error("{0}")]
    PasswordRejected(String),
    /// No valid answer was obtained for another reason.
    #[error("{0}")]
    Other(String),
}

/// Asks replicas where they have got to, over a real connection.
///
/// Holds one connection per replica rather than dialing per poll. At a quarter
/// second per poll a fresh TCP, TLS and authentication handshake each time
/// would cost more than the question, and would show up on the database as a
/// login storm from the proxy.
pub struct SqlReplicaProbe<U: Upstream> {
    connector: PgConnector<U>,
    replicas: Vec<Mutex<PoolKey>>,
    /// One live connection per replica, opened lazily and dropped on failure.
    held: Vec<tokio::sync::Mutex<Option<Upstreamed<U::Stream>>>>,
    /// The query each probe sends.
    query: &'static str,
}

impl<U: Upstream> fmt::Debug for SqlReplicaProbe<U> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqlReplicaProbe")
            .field("replicas", &self.replicas.len())
            .finish_non_exhaustive()
    }
}

impl<U: Upstream + 'static> SqlReplicaProbe<U> {
    /// A prober for the replicas in a grant, in the order the grant lists them.
    ///
    /// The order is the index the router uses, so it has to be preserved
    /// exactly: probing them in a different order would attribute one
    /// replica's position to another and route reads at a replica that never
    /// replayed them.
    #[must_use]
    pub fn new(upstream: U, replicas: Vec<Backend>, slab: Arc<BufferSlab>) -> Self {
        let connector = PgConnector::new(upstream, slab);
        for replica in &replicas {
            connector.learn(replica);
        }
        let held = replicas
            .iter()
            .map(|_| tokio::sync::Mutex::new(None))
            .collect();
        let replicas = replicas
            .into_iter()
            .map(|backend| Mutex::new(backend.pool_key()))
            .collect();
        Self {
            connector,
            replicas,
            held,
            query: REPLICA_QUERY,
        }
    }

    /// Also reads each server's transaction count, with
    /// [`REPLICA_LOAD_QUERY`]. ADR 0043.
    #[must_use]
    pub const fn with_load(mut self) -> Self {
        self.query = REPLICA_LOAD_QUERY;
        self
    }

    /// How many replicas are watched.
    #[must_use]
    pub fn len(&self) -> usize {
        self.replicas.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.replicas.is_empty()
    }

    /// Use refreshed credentials the next time a probe opens its connection.
    pub fn refresh_backend(&self, index: usize, backend: &Backend) {
        if let Some(slot) = self.replicas.get(index) {
            let mut key = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let replacement = backend.pool_key();
            self.connector.learn(backend);
            if *key != replacement {
                self.connector.forget_binding(&key);
                *key = replacement;
            }
        }
    }

    /// Runs the probe and distinguishes a refused login from other failures.
    ///
    /// # Errors
    ///
    /// Returns the reason the probe could not connect or get a valid answer.
    pub async fn diagnostic_probe(&self, index: usize) -> Result<Probe, ProbeError> {
        let rows = self.rows(index, self.query).await?;
        probe_from(rows.into_iter().next()).map_err(ProbeError::Other)
    }

    /// Runs `sql`, a simple query of this crate's own, on the server at
    /// `index` over its held connection, and returns its rows as text.
    ///
    /// For questions besides where a server has got to, such as which
    /// standbys a primary has. At most [`MAX_ROWS`] rows are kept. ADR 0043.
    ///
    /// # Errors
    ///
    /// Returns the reason the query could not connect or get a valid answer.
    pub async fn rows(&self, index: usize, sql: &str) -> Result<Vec<Row>, ProbeError> {
        let key = self
            .replicas
            .get(index)
            .ok_or_else(|| ProbeError::Other(format!("no replica at index {index}")))?;
        let slot = self
            .held
            .get(index)
            .ok_or_else(|| ProbeError::Other(format!("no replica at index {index}")))?;
        let mut held = slot.lock().await;

        // Taken out of the slot while the query runs, and put back only once
        // its answer has been read. A caller that gives up on a probe drops
        // this future mid-read, and with it the connection: left in the slot,
        // it carried an answer nobody read and, on a host that stopped
        // answering, was asked again on every later poll and timed out every
        // time, so the primary behind a moved address stayed suspect until
        // the kernel gave up on the socket. `M113.2`.
        let mut connection = if let Some(connection) = held.take() {
            connection
        } else {
            let key = key
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            self.connector.open(&key).await.map_err(|err| {
                if matches!(err, pgprox_core::pool::PoolError::AtCap { .. }) {
                    ProbeError::AtCap
                } else if crate::connect::password_rejected(&err) {
                    ProbeError::PasswordRejected(err.to_string())
                } else {
                    ProbeError::Other(err.to_string())
                }
            })?
        };

        // A failure drops the connection rather than keeping it, because the
        // most likely reason a query failed is that the connection is no
        // longer usable, and reusing it would fail every poll from here on.
        //
        // `goodbye` first, same as `ParameterCache::ensure` (`M88.9`): this
        // connection only ever runs one simple query and never enters COPY,
        // so a `Terminate` here is always the safe kind `goodbye`'s own doc
        // requires, never the protocol error a mid-COPY one would be. A
        // flapping replica polled every quarter second (`M88.9`'s writeup on
        // why a per-poll dial would be a login storm is exactly why this
        // connection is held rather than reopened) abandoned one un-terminated
        // backend connection per failed poll otherwise, each reclaimed only by
        // the replica's own timeout rather than promptly.
        match run_query(&mut connection.wire, sql).await {
            Ok(rows) => {
                *held = Some(connection);
                Ok(rows)
            }
            Err(reason) => {
                connection.goodbye().await;
                Err(ProbeError::Other(reason))
            }
        }
    }
}

#[async_trait::async_trait]
impl<U: Upstream + 'static> ReplicaProbe for SqlReplicaProbe<U> {
    async fn probe(&self, index: usize) -> Result<Probe, String> {
        self.diagnostic_probe(index)
            .await
            .map_err(|err| err.to_string())
    }
}

/// One row of a probe's answer, as text, `None` for NULL.
pub type Row = Vec<Option<String>>;

/// The most rows [`SqlReplicaProbe::rows`] keeps. A primary with more
/// standbys than this has more than any replica list is for.
pub const MAX_ROWS: usize = 256;

/// Sends the query and reads its rows.
async fn run_query<S>(wire: &mut Wire<S>, query: &str) -> Result<Vec<Row>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    wire.queue(|out| encode_frontend::query(out, query));
    wire.flush().await.map_err(|err| err.to_string())?;

    let mut body = Vec::new();
    let mut rows = Vec::new();

    loop {
        let tag = wire
            .read_tagged(&mut body, DEFAULT_MAX_FRAME)
            .await
            .map_err(|err| err.to_string())?;

        if tag == Tag::DATA_ROW {
            // The one place this project parses a DataRow, and it is parsing
            // its own query's answer rather than a tenant's result. Relayed
            // rows stay opaque; see pgprox-proto's module docs.
            let row = text_row(&body).ok_or("the server sent an unreadable row")?;
            if rows.len() < MAX_ROWS {
                rows.push(row);
            }
        } else if tag == Tag::ERROR_RESPONSE {
            // Returned at once: the caller drops a connection whose query
            // failed, so there is nothing to read through to.
            let frame = Frame::new(tag, &body);
            return Err(match backend::decode(&frame) {
                Ok(BackendMessage::ErrorResponse(error)) => {
                    format!("{} ({})", error.message, error.code)
                }
                _ => "the server refused the query".to_owned(),
            });
        } else if tag == Tag::READY_FOR_QUERY {
            break;
        }
    }
    Ok(rows)
}

/// Reads a [`Probe`] from the first row of [`REPLICA_QUERY`]'s answer.
fn probe_from(row: Option<Row>) -> Result<Probe, String> {
    let row = row.ok_or("the replica answered with no rows")?;
    let replayed = match row.first().and_then(Option::as_deref) {
        // NULL, which a server in recovery that has replayed nothing yet
        // answers. Not an error: pg_is_in_recovery below is what decides
        // whether this is still a replica, and reporting the pair honestly
        // lets the router take it out of service for the right reason.
        None => Lsn::ZERO,
        Some(text) => text
            .parse()
            .map_err(|_| format!("the replica reported an unparseable LSN: {text}"))?,
    };
    let in_recovery = matches!(row.get(1).and_then(Option::as_deref), Some("t"));
    let started = row.get(2).and_then(Option::as_deref).map(digest);
    // A sum Postgres returns as numeric. Unreadable is unknown, not an error:
    // the position above is what the probe is for.
    let transactions = row
        .get(3)
        .and_then(Option::as_deref)
        .and_then(|text| text.parse().ok());

    Ok(Probe {
        replayed,
        in_recovery,
        started,
        transactions,
    })
}

/// FNV-1a over the text, which is all an identity comparison needs: equal
/// texts give equal digests, and two start times colliding is not a risk
/// worth a dependency.
fn digest(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// What the proxy asks the primary after a write.
///
/// `pg_current_wal_insert_lsn()` rather than `pg_current_wal_lsn()`: the
/// insert position is at or ahead of the flush position, so a watermark taken
/// from it can only be conservative, and conservative here means a replica is
/// held ineligible slightly too long rather than serving a read that predates
/// the write.
pub const PRIMARY_LSN_QUERY: &str = "SELECT pg_current_wal_insert_lsn()";

/// Asks the primary where the write it just ran landed.
///
/// One round trip on the connection the session already holds, run only for a
/// transaction that wrote. A session that only reads never pays it.
///
/// # Errors
///
/// Fails when the connection does or the answer cannot be read. The caller
/// treats that as "the position is unknown", which leaves the watermark where
/// it was: the session keeps reading from the primary until it learns
/// otherwise, which is the safe direction.
pub async fn primary_lsn<S>(wire: &mut Wire<S>) -> Result<Lsn, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    wire.queue(|out| encode_frontend::query(out, PRIMARY_LSN_QUERY));
    wire.flush().await.map_err(|err| err.to_string())?;

    let mut body = Vec::new();
    let mut row: Option<Vec<Option<String>>> = None;

    loop {
        let tag = wire
            .read_tagged(&mut body, DEFAULT_MAX_FRAME)
            .await
            .map_err(|err| err.to_string())?;

        if tag == Tag::DATA_ROW {
            row = Some(text_row(&body).ok_or("the primary sent an unreadable row")?);
        } else if tag == Tag::ERROR_RESPONSE {
            return Err("the primary refused the position query".to_owned());
        } else if tag == Tag::READY_FOR_QUERY {
            break;
        }
    }

    match row.and_then(|row| row.into_iter().next()).flatten() {
        Some(text) => text
            .parse()
            .map_err(|_| format!("the primary reported an unparseable LSN: {text}")),
        // NULL, which a server not writing WAL answers. Unknown rather than
        // zero: a watermark of zero admits every replica, which is the exact
        // opposite of what an unknown position should mean.
        None => Err("the primary reported no position".to_owned()),
    }
}

/// Reads the current value of each named setting, in one statement.
///
/// `M97.1`. Used after a transaction that failed, for the settings it
/// touched: the server undid any `SET` the transaction made, and nothing that
/// reads SQL can say which, because a savepoint may have kept some of them.
/// One round trip, only on that path.
///
/// The names come from the replay allowlist, never from client text, and are
/// quoted as literals regardless.
///
/// # Errors
///
/// A string saying what went wrong: the wire failed, the server refused the
/// statement, or the row was missing or the wrong shape. The caller leaves
/// the settings unknown, which costs a replay rather than a wrong one.
pub async fn current_settings<S>(
    wire: &mut Wire<S>,
    names: &[String],
) -> Result<Vec<String>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let columns: Vec<String> = names
        .iter()
        .map(|name| format!("pg_catalog.current_setting('{}')", name.replace('\'', "''")))
        .collect();
    let sql = format!("SELECT {}", columns.join(", "));
    wire.queue(|out| encode_frontend::query(out, &sql));
    wire.flush().await.map_err(|err| err.to_string())?;

    let mut body = Vec::new();
    let mut row = None;
    let mut refused = false;
    loop {
        let tag = wire
            .read_tagged(&mut body, DEFAULT_MAX_FRAME)
            .await
            .map_err(|err| err.to_string())?;
        if tag == Tag::DATA_ROW {
            row = text_row(&body);
        } else if tag == Tag::ERROR_RESPONSE {
            refused = true;
        } else if tag == Tag::READY_FOR_QUERY {
            break;
        }
    }
    if refused {
        return Err("the server refused to say what its settings are".to_owned());
    }
    let values: Vec<String> = row
        .ok_or("the server sent no settings")?
        .into_iter()
        .collect::<Option<_>>()
        .ok_or("the server reported a setting as NULL")?;
    if values.len() != names.len() {
        return Err("the server sent the wrong number of settings".to_owned());
    }
    Ok(values)
}

/// Splits a `DataRow` body into its text fields.
///
/// `None` is a SQL NULL, which the wire encodes as a length of -1 rather than
/// as an empty value. Treating the two the same would read a NULL replay
/// position as LSN zero, and a replica at zero is a replica that has replayed
/// nothing, which is a very different claim.
fn text_row(body: &[u8]) -> Option<Vec<Option<String>>> {
    let count = i16::from_be_bytes(body.get(..2)?.try_into().ok()?);
    let mut at = 2;
    // Not `with_capacity(count)`. The count comes from the message being
    // parsed and the columns behind it have not been read, so reserving on it
    // lets a three-byte body ask for thirty-two thousand `Option<String>`.
    // `pgprox_proto::frontend::bind_parameters` refuses the same shape for the
    // same reason and says so; this is the other half of that rule.
    //
    // Nothing is lost by growing instead: this is the only `DataRow` the
    // project parses and its answer has two columns.
    let mut fields = Vec::new();

    for _ in 0..count.max(0) {
        let len = i32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?);
        at += 4;
        if len < 0 {
            fields.push(None);
            continue;
        }
        let len = usize::try_from(len).ok()?;
        let value = body.get(at..at + len)?;
        at += len;
        fields.push(Some(String::from_utf8(value.to_vec()).ok()?));
    }

    Some(fields)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {

    /// A slab for a test wire.
    ///
    /// Sized for one connection's worth of borrowing, which is what a test
    /// has. The bound is what makes an exhausted slab reachable in a test at
    /// all, so it is small on purpose.
    fn test_slab() -> std::sync::Arc<pgprox_core::buf::BufferSlab> {
        pgprox_core::buf::BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8)
    }
    use super::*;
    use pgprox_core::auth::TlsMode;
    use pgprox_core::secret::SecretString;

    use crate::connect::UpstreamScram;
    use pgprox_proto::encode;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    fn server() -> ServerId {
        ServerId::new("db-1", 5432)
    }

    fn backend(database: &str) -> Backend {
        Backend {
            zone: None,
            server: server(),
            database: database.into(),
            user: "acme_app".into(),
            password: SecretString::new("hunter2"),
            tls: TlsMode::Disabled,
        }
    }

    /// A dialer that answers every connection with a scripted startup.
    ///
    /// It speaks the real protocol rather than pretending to: the connector
    /// under test decodes every byte of it.
    #[derive(Debug, Default)]
    struct Scripted {
        version: &'static str,
        dials: AtomicU64,
    }

    #[async_trait::async_trait]
    impl Upstream for Scripted {
        type Stream = DuplexStream;

        async fn dial(&self, _backend: &Backend) -> Result<Self::Stream, PoolError> {
            self.dials.fetch_add(1, Ordering::Relaxed);
            let (ours, mut theirs) = duplex(4096);
            let version = self.version.to_owned();

            tokio::spawn(async move {
                // The startup packet, whatever it is.
                let mut len = [0_u8; 4];
                theirs.read_exact(&mut len).await.unwrap();
                let mut body = vec![0; u32::from_be_bytes(len) as usize - 4];
                theirs.read_exact(&mut body).await.unwrap();

                let mut out = Vec::new();
                encode::authentication_ok(&mut out);
                encode::parameter_status(&mut out, "server_version", &version);
                encode::parameter_status(&mut out, "application_name", "pgprox");
                encode::ready_for_query(&mut out, pgprox_proto::backend::TxStatus::Idle);
                theirs.write_all(&out).await.unwrap();
                // Held open until the connector drops its end.
                let mut sink = Vec::new();
                let _ = theirs.read_to_end(&mut sink).await;
            });

            Ok(ours)
        }

        fn scram(&self) -> Box<dyn UpstreamScram> {
            unreachable!("this server never asks for SASL")
        }
    }

    /// A dialer that refuses.
    #[derive(Debug)]
    struct Unreachable;

    #[async_trait::async_trait]
    impl Upstream for Unreachable {
        type Stream = DuplexStream;

        async fn dial(&self, backend: &Backend) -> Result<Self::Stream, PoolError> {
            Err(PoolError::ConnectFailed {
                server: backend.server.clone(),
                reason: "connection refused".to_owned(),
            })
        }

        fn scram(&self) -> Box<dyn UpstreamScram> {
            unreachable!("this server is never reached")
        }
    }

    fn connector(version: &'static str) -> PgConnector<Scripted> {
        let connector = PgConnector::new(
            Scripted {
                version,
                dials: AtomicU64::new(0),
            },
            test_slab(),
        );
        for database in ["acme", "globex"] {
            connector.learn(&backend(database));
        }
        connector
    }

    #[tokio::test]
    async fn the_first_client_of_a_database_pays_for_a_probe() {
        let cache = ParameterCache::new();
        let connector = connector("17.2");

        let parameters = cache.ensure(&connector, &backend("acme")).await.unwrap();
        assert_eq!(cache.probes(), 1);
        assert!(
            parameters
                .iter()
                .any(|(name, value)| name == "server_version" && value == "17.2"),
            "the probe reported no server version: {parameters:?}"
        );
    }

    #[tokio::test]
    async fn a_fetched_probe_is_asked_once_and_its_failure_is_the_callers() {
        // `M140.0`. The caller chooses where the connection comes from, so the
        // pool's queue and deadline apply to a first login. The cache still
        // decides whether to ask at all, counts what it asked, and keeps only
        // what a client should be told.
        let cache = ParameterCache::new();
        let server = ServerId::new("db.internal", 5432);
        let full = cache
            .ensure_through(&server, "acme", || async {
                Err(PoolError::AtCap {
                    server: ServerId::new("db.internal", 5432),
                    cap: 1,
                })
            })
            .await;
        assert!(matches!(full, Err(PoolError::AtCap { cap: 1, .. })));
        assert!(cache.is_empty(), "a failed fetch left an entry behind");

        let reported = vec![
            ("server_version".to_owned(), "17.2".to_owned()),
            ("application_name".to_owned(), "pgprox".to_owned()),
        ];
        let parameters = cache
            .ensure_through(&server, "acme", || async { Ok(reported) })
            .await
            .unwrap();
        assert_eq!(
            parameters.as_ref(),
            &[("server_version".to_owned(), "17.2".to_owned())]
        );
        assert_eq!(cache.probes(), 2);

        let again = cache
            .ensure_through(&server, "acme", || async {
                panic!("a known database was asked again")
            })
            .await
            .unwrap();
        assert_eq!(again, parameters);
        assert_eq!(cache.probes(), 2);
    }

    #[tokio::test]
    async fn the_cache_says_how_many_pairs_it_holds() {
        // `probes` counts what it cost and `len` counts what it has, and only
        // the first was ever read. They answer different questions: a cache
        // that probed twice and holds one entry is working, and one that
        // probed twice and holds two is not caching.
        let cache = ParameterCache::new();
        let connector = connector("17.2");
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);

        cache.ensure(&connector, &backend("acme")).await.unwrap();
        assert!(!cache.is_empty());
        assert_eq!(cache.len(), 1);

        cache.ensure(&connector, &backend("globex")).await.unwrap();
        assert_eq!(cache.len(), 2);
    }

    #[tokio::test]
    async fn a_second_pool_for_the_same_database_opens_no_second_probe() {
        // The acceptance criterion. Without the cache every new pool would
        // open a connection to ask a question whose answer has not changed.
        let cache = ParameterCache::new();
        let connector = connector("17.2");

        cache.ensure(&connector, &backend("acme")).await.unwrap();
        cache.ensure(&connector, &backend("acme")).await.unwrap();

        assert_eq!(cache.probes(), 1, "the second pool opened its own probe");
    }

    #[tokio::test]
    async fn a_different_database_on_the_same_server_is_probed_separately() {
        // Two databases on one host can report different values, notably
        // client_encoding and DateStyle, so the key is the pair.
        let cache = ParameterCache::new();
        let connector = connector("17.2");

        cache.ensure(&connector, &backend("acme")).await.unwrap();
        cache.ensure(&connector, &backend("globex")).await.unwrap();

        assert_eq!(cache.probes(), 2);
        assert_eq!(cache.len(), 2);
    }

    #[tokio::test]
    async fn a_real_connection_saves_the_next_client_a_probe() {
        // Every connection the connector opens reports its parameters, so the
        // probe is only ever paid for a database nothing has reached yet.
        let cache = ParameterCache::new();
        let connector = connector("17.2");

        let opened = connector.open(&backend("acme").pool_key()).await.unwrap();
        cache.record(&server(), "acme", &opened.parameters);

        cache.ensure(&connector, &backend("acme")).await.unwrap();
        assert_eq!(cache.probes(), 0, "a known database was probed anyway");
    }

    #[tokio::test]
    async fn the_proxys_own_application_name_is_not_reported_to_the_client() {
        // The proxy names its upstream connections so a DBA can see them in
        // pg_stat_activity. Passing that back would tell the client its
        // application is called pgprox, overwriting what it set itself.
        let cache = ParameterCache::new();
        let connector = connector("17.2");

        let parameters = cache.ensure(&connector, &backend("acme")).await.unwrap();
        assert!(
            !parameters
                .iter()
                .any(|(name, _)| name == "application_name"),
            "the proxy told the client its own application name: {parameters:?}"
        );
    }

    #[tokio::test]
    async fn a_probe_that_cannot_connect_reports_it_rather_than_caching_nothing() {
        // Caching an empty answer would mean every later client of this
        // database silently gets no parameters at all, which presents as a
        // driver misbehaving rather than as a server being down.
        let cache = ParameterCache::new();
        let connector = PgConnector::new(Unreachable, test_slab());
        connector.learn(&backend("acme"));

        assert!(cache.ensure(&connector, &backend("acme")).await.is_err());
        assert!(cache.is_empty(), "a failed probe left an entry behind");
    }

    /// A dialer whose fake server records every byte it reads after the
    /// startup handshake, then reports it once the connection closes.
    ///
    /// A one-shot rather than a shared buffer plus a sleep: the spawned
    /// server task's `read_to_end` and the test's assertion are two separate
    /// tasks, and a fixed sleep between "the probe returned" and "the fake
    /// server noticed the close and recorded what it read" would be exactly
    /// the wall-clock-timing bug `docs/internal/standards/testing.md` rules
    /// out. The channel makes the test wait for the actual event instead.
    #[derive(Debug)]
    struct RecordingScripted {
        version: &'static str,
        report: Mutex<Option<tokio::sync::oneshot::Sender<Vec<u8>>>>,
    }

    impl RecordingScripted {
        fn new(version: &'static str) -> (Self, tokio::sync::oneshot::Receiver<Vec<u8>>) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (
                Self {
                    version,
                    report: Mutex::new(Some(tx)),
                },
                rx,
            )
        }
    }

    #[async_trait::async_trait]
    impl Upstream for RecordingScripted {
        type Stream = DuplexStream;

        async fn dial(&self, _backend: &Backend) -> Result<Self::Stream, PoolError> {
            let (ours, mut theirs) = duplex(4096);
            let version = self.version.to_owned();
            let report = self
                .report
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .expect("this fake is dialed at most once per test");

            tokio::spawn(async move {
                let mut len = [0_u8; 4];
                theirs.read_exact(&mut len).await.unwrap();
                let mut body = vec![0; u32::from_be_bytes(len) as usize - 4];
                theirs.read_exact(&mut body).await.unwrap();

                let mut out = Vec::new();
                encode::authentication_ok(&mut out);
                encode::parameter_status(&mut out, "server_version", &version);
                encode::ready_for_query(&mut out, pgprox_proto::backend::TxStatus::Idle);
                theirs.write_all(&out).await.unwrap();

                let mut sink = Vec::new();
                let _ = theirs.read_to_end(&mut sink).await;
                let _ = report.send(sink);
            });

            Ok(ours)
        }

        fn scram(&self) -> Box<dyn UpstreamScram> {
            unreachable!("this server never asks for SASL")
        }
    }

    /// `M88.9`. The probe connection is a connection like any other retired
    /// cleanly: `bin/pgprox/src/dial.rs`'s `retire` says goodbye to a pool
    /// connection the reaper is done with, and this is the same shape — open,
    /// ask one question, leave. Without a `Terminate` the backend has nothing
    /// to notice the client is gone and holds the slot until its own TCP
    /// timeout fires instead, which under load is a real connection leak for
    /// a socket that asked one question.
    #[tokio::test]
    async fn ensure_says_goodbye_to_its_probe_connection() {
        let (dialer, closed) = RecordingScripted::new("17.2");
        let connector = PgConnector::new(dialer, test_slab());
        connector.learn(&backend("acme"));
        let cache = ParameterCache::new();

        cache.ensure(&connector, &backend("acme")).await.unwrap();

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), closed)
            .await
            .expect("the fake server never saw the probe connection close")
            .unwrap();

        assert_eq!(
            received.first().copied(),
            Some(Tag::TERMINATE.get()),
            "the probe connection closed without sending Terminate: {received:?}"
        );
    }

    #[tokio::test]
    async fn an_evicted_connection_says_goodbye() {
        // `M141.2`. The pool retires an idle connection it takes for another
        // database through the connector, which closes it the way a reaped
        // one closes, so the server logs housekeeping, not a vanished client.
        use pgprox_pool::Connector as _;
        let (dialer, closed) = RecordingScripted::new("17.2");
        let connector = PgConnector::new(dialer, test_slab());
        connector.learn(&backend("acme"));
        let opened = connector
            .connect(&backend("acme").pool_key())
            .await
            .unwrap();
        connector.retire(opened).await;

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), closed)
            .await
            .expect("the fake server never saw the evicted connection close")
            .unwrap();
        assert_eq!(received.first().copied(), Some(Tag::TERMINATE.get()));
    }

    #[test]
    fn recording_the_same_database_twice_replaces_rather_than_grows() {
        // A server can be upgraded under a running proxy, and the newer answer
        // is the true one.
        let cache = ParameterCache::new();
        cache.record(
            &server(),
            "acme",
            &[("server_version".into(), "17.2".into())],
        );
        cache.record(
            &server(),
            "acme",
            &[("server_version".into(), "18.0".into())],
        );

        let parameters = cache.get(&server(), "acme").unwrap();
        assert_eq!(parameters.len(), 1);
        assert_eq!(parameters[0].1, "18.0");
    }

    /// A replica that refuses the probe query, then records whatever the
    /// prober sends afterward — the same recording shape as
    /// [`RecordingScripted`], for the replica handshake instead of
    /// `ParameterCache`'s.
    #[derive(Debug)]
    struct RefusingRecorded {
        report: Mutex<Option<tokio::sync::oneshot::Sender<Vec<u8>>>>,
    }

    impl RefusingRecorded {
        fn new() -> (Self, tokio::sync::oneshot::Receiver<Vec<u8>>) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (
                Self {
                    report: Mutex::new(Some(tx)),
                },
                rx,
            )
        }
    }

    #[async_trait::async_trait]
    impl Upstream for RefusingRecorded {
        type Stream = DuplexStream;

        async fn dial(&self, _backend: &Backend) -> Result<Self::Stream, PoolError> {
            let (ours, mut theirs) = duplex(4096);
            let report = self
                .report
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .expect("this fake is dialed at most once per test");

            tokio::spawn(async move {
                let mut len = [0_u8; 4];
                theirs.read_exact(&mut len).await.unwrap();
                let mut body = vec![0; u32::from_be_bytes(len) as usize - 4];
                theirs.read_exact(&mut body).await.unwrap();

                let mut out = Vec::new();
                encode::authentication_ok(&mut out);
                encode::ready_for_query(&mut out, pgprox_proto::backend::TxStatus::Idle);
                theirs.write_all(&out).await.unwrap();

                // The probe query, refused every time.
                let mut header = [0_u8; 5];
                theirs.read_exact(&mut header).await.unwrap();
                let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
                let mut body = vec![0; len - 4];
                theirs.read_exact(&mut body).await.unwrap();

                let mut out = Vec::new();
                out.push(Tag::ERROR_RESPONSE.get());
                let fields = b"SERROR\0C57P03\0Mthe database system is starting up\0\0";
                out.extend_from_slice(&u32::try_from(fields.len() + 4).unwrap().to_be_bytes());
                out.extend_from_slice(fields);
                theirs.write_all(&out).await.unwrap();

                let mut sink = Vec::new();
                let _ = theirs.read_to_end(&mut sink).await;
                let _ = report.send(sink);
            });

            Ok(ours)
        }

        fn scram(&self) -> Box<dyn UpstreamScram> {
            unreachable!("this replica never asks for SASL")
        }
    }

    /// What every scripted replica says `pg_postmaster_start_time()` is.
    const STARTED: &str = "2026-12-10 08:00:00.123456+00";

    /// A replica that answers the probe query with a scripted row.
    #[derive(Debug)]
    struct Replica {
        /// The replay position, or None for a SQL NULL.
        replayed: Option<&'static str>,
        in_recovery: bool,
        /// Answer the first query with an error instead.
        refuse: bool,
    }

    fn data_row(values: &[Option<&str>]) -> Vec<u8> {
        let mut body = i16::try_from(values.len()).unwrap().to_be_bytes().to_vec();
        for value in values {
            match value {
                None => body.extend_from_slice(&(-1_i32).to_be_bytes()),
                Some(text) => {
                    body.extend_from_slice(&i32::try_from(text.len()).unwrap().to_be_bytes());
                    body.extend_from_slice(text.as_bytes());
                }
            }
        }
        let mut out = vec![Tag::DATA_ROW.get()];
        out.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[async_trait::async_trait]
    impl Upstream for Replica {
        type Stream = DuplexStream;

        async fn dial(&self, _backend: &Backend) -> Result<Self::Stream, PoolError> {
            let (ours, mut theirs) = duplex(4096);
            let replayed = self.replayed;
            let in_recovery = self.in_recovery;
            let refuse = self.refuse;

            tokio::spawn(async move {
                // The startup packet.
                let mut len = [0_u8; 4];
                theirs.read_exact(&mut len).await.unwrap();
                let mut body = vec![0; u32::from_be_bytes(len) as usize - 4];
                theirs.read_exact(&mut body).await.unwrap();

                let mut out = Vec::new();
                encode::authentication_ok(&mut out);
                encode::ready_for_query(&mut out, pgprox_proto::backend::TxStatus::Idle);
                theirs.write_all(&out).await.unwrap();

                // Then answer every query the same way.
                loop {
                    let mut header = [0_u8; 5];
                    if theirs.read_exact(&mut header).await.is_err() {
                        return;
                    }
                    let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
                    let mut body = vec![0; len - 4];
                    if theirs.read_exact(&mut body).await.is_err() {
                        return;
                    }

                    let mut out = Vec::new();
                    if refuse {
                        out.push(Tag::ERROR_RESPONSE.get());
                        let fields = b"SERROR\0C57P03\0Mthe database system is starting up\0\0";
                        out.extend_from_slice(
                            &u32::try_from(fields.len() + 4).unwrap().to_be_bytes(),
                        );
                        out.extend_from_slice(fields);
                    } else {
                        out.extend_from_slice(&data_row(&[
                            replayed,
                            Some(if in_recovery { "t" } else { "f" }),
                            Some(STARTED),
                        ]));
                    }
                    encode::ready_for_query(&mut out, pgprox_proto::backend::TxStatus::Idle);
                    if theirs.write_all(&out).await.is_err() {
                        return;
                    }
                }
            });

            Ok(ours)
        }

        fn scram(&self) -> Box<dyn UpstreamScram> {
            unreachable!("this replica never asks for SASL")
        }
    }

    fn prober(replica: Replica, count: usize) -> SqlReplicaProbe<Replica> {
        let replicas = (0..count).map(|n| backend(&format!("r{n}"))).collect();
        SqlReplicaProbe::new(replica, replicas, test_slab())
    }

    #[test]
    fn a_prober_counts_its_replicas_and_prints_nothing_else() {
        // The count decides whether the poller runs at all, and the Debug ends
        // up in a log line beside a type that holds live connections. It has
        // to name the count and stop there.
        let none = prober(
            Replica {
                replayed: None,
                in_recovery: true,
                refuse: false,
            },
            0,
        );
        assert_eq!(none.len(), 0);
        assert!(none.is_empty());

        let two = prober(
            Replica {
                replayed: None,
                in_recovery: true,
                refuse: false,
            },
            2,
        );
        assert_eq!(two.len(), 2);
        assert!(!two.is_empty());

        let shown = format!("{two:?}");
        assert!(shown.contains("replicas: 2"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
    }

    #[tokio::test]
    async fn a_replica_reports_its_replay_position() {
        let prober = prober(
            Replica {
                replayed: Some("16/B374D848"),
                in_recovery: true,
                refuse: false,
            },
            1,
        );

        assert_eq!(
            prober.probe(0).await.unwrap(),
            Probe {
                transactions: None,
                replayed: "16/B374D848".parse().unwrap(),
                in_recovery: true,
                started: Some(digest(STARTED)),
            }
        );
    }

    #[test]
    fn two_start_times_are_two_identities_and_one_is_one() {
        // `M114.3`. The digest is only compared, so all it must do is keep
        // equal texts equal and these unequal.
        assert_eq!(digest(STARTED), digest(STARTED));
        assert_ne!(digest(STARTED), digest("2026-12-10 08:00:00.123457+00"));
        assert_ne!(digest(STARTED), digest("2026-12-10 09:00:00.123456+00"));
    }

    #[tokio::test]
    async fn a_promoted_replica_reports_that_it_is_no_longer_one() {
        // The failure this query's second half exists for. A promoted replica
        // keeps answering and its replay position stops moving, which is a
        // stale read that never recovers.
        let prober = prober(
            Replica {
                replayed: None,
                in_recovery: false,
                refuse: false,
            },
            1,
        );

        let probe = prober.probe(0).await.unwrap();
        assert!(!probe.in_recovery);
        assert_eq!(probe.replayed, Lsn::ZERO);
    }

    #[tokio::test]
    async fn a_replica_that_refuses_the_query_is_a_failure_rather_than_a_reading() {
        let prober = prober(
            Replica {
                replayed: Some("16/B374D848"),
                in_recovery: true,
                refuse: true,
            },
            1,
        );

        let err = prober.probe(0).await.unwrap_err();
        assert!(err.contains("57P03"), "{err}");
    }

    /// `M90`, cycle 6, sibling to `M88.9`. The failure branch dropped the
    /// held connection outright, with no `Terminate`: a flapping replica —
    /// refused every quarter-second poll rather than every startup, which is
    /// the ordinary shape of "the database system is starting up" during a
    /// failover — abandoned one un-terminated backend connection per failed
    /// poll, each reclaimed only by the replica's own timeout rather than
    /// promptly. This connection never enters COPY, so `goodbye`'s own "only
    /// on a clean close" restriction does not apply here.
    #[tokio::test]
    async fn a_refused_probe_says_goodbye_before_dropping_the_connection() {
        let (fake, closed) = RefusingRecorded::new();
        let prober = SqlReplicaProbe::new(fake, vec![backend("r0")], test_slab());

        let err = prober.probe(0).await.unwrap_err();
        assert!(err.contains("57P03"), "{err}");

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), closed)
            .await
            .expect("the fake server never saw the probe connection close")
            .unwrap();

        assert_eq!(
            received.first().copied(),
            Some(Tag::TERMINATE.get()),
            "the probe connection closed without sending Terminate: {received:?}"
        );
    }

    #[tokio::test]
    async fn an_index_that_names_no_replica_fails_rather_than_reading_another() {
        // Attributing one replica's position to another routes reads at a
        // replica that never replayed them.
        let prober = prober(
            Replica {
                replayed: Some("0/1"),
                in_recovery: true,
                refuse: false,
            },
            1,
        );

        assert!(prober.probe(7).await.is_err());
        assert_eq!(prober.len(), 1);
        assert!(!prober.is_empty());
    }

    /// A replica whose first connection never answers a query, and whose
    /// later ones answer at once: a host behind an address that moved.
    #[derive(Debug, Default)]
    struct StallsFirst {
        dials: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Upstream for StallsFirst {
        type Stream = DuplexStream;

        async fn dial(&self, backend: &Backend) -> Result<Self::Stream, PoolError> {
            let first = self.dials.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            if !first {
                return Replica {
                    replayed: Some("0/10"),
                    in_recovery: false,
                    refuse: false,
                }
                .dial(backend)
                .await;
            }
            let (ours, mut theirs) = duplex(4096);
            tokio::spawn(async move {
                let mut len = [0_u8; 4];
                theirs.read_exact(&mut len).await.unwrap();
                let mut body = vec![0; u32::from_be_bytes(len) as usize - 4];
                theirs.read_exact(&mut body).await.unwrap();
                let mut out = Vec::new();
                encode::authentication_ok(&mut out);
                encode::ready_for_query(&mut out, pgprox_proto::backend::TxStatus::Idle);
                theirs.write_all(&out).await.unwrap();
                // Reads the query and never answers it.
                let mut sink = vec![0; 4096];
                while theirs.read(&mut sink).await.is_ok_and(|n| n > 0) {}
            });
            Ok(ours)
        }

        fn scram(&self) -> Box<dyn UpstreamScram> {
            unreachable!("this replica never asks for SASL")
        }
    }

    #[tokio::test]
    async fn a_probe_given_up_on_does_not_leave_its_connection_to_the_next() {
        // `M113.2`. The poller bounds each probe with a timeout and drops the
        // future when it fires. The connection that never answered must go
        // with it, so the next probe dials again rather than asking a dead
        // socket and timing out for as long as the kernel keeps it.
        let upstream = StallsFirst::default();
        let dials = std::sync::Arc::clone(&upstream.dials);
        let prober = SqlReplicaProbe::new(upstream, vec![backend("r0")], test_slab());

        let first =
            tokio::time::timeout(std::time::Duration::from_millis(100), prober.probe(0)).await;
        assert!(first.is_err(), "the stalled probe answered");

        let second = tokio::time::timeout(std::time::Duration::from_secs(2), prober.probe(0))
            .await
            .expect("the next probe asked the stalled connection again");
        assert!(!second.unwrap().in_recovery);
        assert_eq!(dials.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn polling_twice_reuses_one_connection() {
        // At four polls a second per replica, dialing each time would cost a
        // TCP, TLS and authentication handshake per question and would look
        // like a login storm from the database's side.
        let prober = prober(
            Replica {
                replayed: Some("0/10"),
                in_recovery: true,
                refuse: false,
            },
            1,
        );

        prober.probe(0).await.unwrap();
        prober.probe(0).await.unwrap();
        assert_eq!(
            prober.connector.known(),
            1,
            "the prober learned a second backend for one replica"
        );
    }

    #[test]
    fn a_null_field_is_not_an_empty_one() {
        // The wire encodes NULL as a length of -1. Reading it as an empty
        // string would make a NULL replay position parse as LSN zero, which
        // claims the replica has replayed nothing rather than that it is not
        // replaying at all.
        let row = data_row(&[None, Some("t")]);
        let fields = text_row(&row[5..]).unwrap();

        assert_eq!(fields, vec![None, Some("t".to_owned())]);
    }

    #[test]
    fn an_empty_field_is_not_a_null_one() {
        // The other direction of the test above, and the one it does not
        // cover: a length of zero is an empty string, and only -1 is NULL. The
        // test above pairs a NULL with a non-empty value, so a rule that read
        // "nothing there" as NULL passed it. `pg_is_in_recovery` never returns
        // an empty string, but this function reads whatever a server sends.
        let row = data_row(&[Some(""), Some("t")]);
        let fields = text_row(&row[5..]).unwrap();

        assert_eq!(fields, vec![Some(String::new()), Some("t".to_owned())]);
    }

    #[test]
    fn a_truncated_row_is_rejected_rather_than_panicking() {
        // These bytes come from the network like any others.
        let row = data_row(&[Some("16/B374D848"), Some("t")]);
        for cut in 5..row.len() {
            assert!(
                text_row(&row[5..cut]).is_none(),
                "a row truncated at {cut} was read as complete"
            );
        }
    }

    #[test]
    fn a_row_with_no_fields_reads_as_no_fields() {
        assert_eq!(text_row(&[0, 0]), Some(Vec::new()));
    }

    #[test]
    fn a_count_with_nothing_behind_it_is_refused_rather_than_reserved() {
        // The rule `pgprox_proto::frontend::bind_parameters` states and this
        // function used to break: a count is a number the peer sent, and the
        // columns it counts have not been read yet. Reserving on it let these
        // three bytes ask for thirty-two thousand `Option<String>`.
        //
        // The observable half is that it is refused. That it is refused without
        // reserving first is the reason, and it is why there is no
        // `with_capacity` above.
        let mut body = i16::MAX.to_be_bytes().to_vec();
        assert_eq!(
            text_row(&body),
            None,
            "a count with no columns was accepted"
        );

        // One column short of what it claims, so the walk has to notice at the
        // end rather than at the start.
        body.extend_from_slice(&4_i32.to_be_bytes());
        body.extend_from_slice(b"16/B");
        assert_eq!(text_row(&body), None);

        // And an honest row of the shape a probe actually gets still reads.
        let row = data_row(&[Some("16/B374D848"), Some("t")]);
        assert_eq!(
            text_row(&row[5..]),
            Some(vec![Some("16/B374D848".to_owned()), Some("t".to_owned())])
        );
    }

    /// Answers one query with the given frames, as a server would.
    ///
    /// Returns what `primary_lsn` made of them, over a real `Wire`.
    async fn primary_answering(frames: Vec<u8>) -> Result<Lsn, String> {
        let (ours, mut theirs) = duplex(4096);
        tokio::spawn(async move {
            // The query itself, which is read and discarded: what is under
            // test is the reading of the answer.
            let mut header = [0_u8; 5];
            if theirs.read_exact(&mut header).await.is_err() {
                return;
            }
            let len = u32::from_be_bytes(header[1..].try_into().unwrap_or([0; 4])) as usize;
            let mut body = vec![0; len.saturating_sub(4)];
            let _ = theirs.read_exact(&mut body).await;
            let _ = theirs.write_all(&frames).await;
        });

        primary_lsn(&mut Wire::new(ours, test_slab())).await
    }

    fn ready() -> Vec<u8> {
        let mut out = Vec::new();
        encode::ready_for_query(&mut out, pgprox_proto::backend::TxStatus::Idle);
        out
    }

    #[tokio::test]
    async fn the_primary_s_position_is_read_back() {
        let mut frames = data_row(&[Some("16/B374D848")]);
        frames.extend_from_slice(&ready());

        assert_eq!(
            primary_answering(frames).await,
            Ok("16/B374D848".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn a_null_position_is_unknown_rather_than_zero() {
        // A watermark of zero admits every replica, which is the exact
        // opposite of what an unknown position should mean.
        let mut frames = data_row(&[None]);
        frames.extend_from_slice(&ready());

        assert!(primary_answering(frames).await.is_err());
    }

    #[tokio::test]
    async fn a_position_that_does_not_parse_is_an_error() {
        let mut frames = data_row(&[Some("not an lsn")]);
        frames.extend_from_slice(&ready());

        let err = primary_answering(frames).await.unwrap_err();
        assert!(err.contains("not an lsn"), "{err}");
    }

    #[tokio::test]
    async fn a_refused_position_query_is_an_error_rather_than_a_hang() {
        // A primary that refuses the query still has to end the exchange, or
        // the session waits on it holding a connection.
        let mut frames = vec![Tag::ERROR_RESPONSE.get()];
        let fields = b"SERROR\0C42883\0Mfunction does not exist\0\0";
        frames.extend_from_slice(&u32::try_from(fields.len() + 4).unwrap().to_be_bytes());
        frames.extend_from_slice(fields);
        frames.extend_from_slice(&ready());

        assert!(primary_answering(frames).await.is_err());
    }

    #[tokio::test]
    async fn an_answer_with_no_row_is_an_error() {
        assert!(primary_answering(ready()).await.is_err());
    }
    /// Answers one query with the given frames, and returns what
    /// `current_settings` made of them for two names.
    async fn settings_answering(frames: Vec<u8>) -> Result<Vec<String>, String> {
        let (ours, mut theirs) = duplex(4096);
        let asked = tokio::spawn(async move {
            let mut header = [0_u8; 5];
            if theirs.read_exact(&mut header).await.is_err() {
                return String::new();
            }
            let len = u32::from_be_bytes(header[1..].try_into().unwrap_or([0; 4])) as usize;
            let mut body = vec![0; len.saturating_sub(4)];
            let _ = theirs.read_exact(&mut body).await;
            let _ = theirs.write_all(&frames).await;
            String::from_utf8_lossy(&body)
                .trim_end_matches('\0')
                .to_owned()
        });
        let names = ["search_path".to_owned(), "it's".to_owned()];
        let answer = current_settings(&mut Wire::new(ours, test_slab()), &names).await;
        let sql = asked.await.unwrap_or_default();
        // One statement, every name a literal, an embedded quote doubled.
        assert_eq!(
            sql,
            "SELECT pg_catalog.current_setting('search_path'), \
             pg_catalog.current_setting('it''s')"
        );
        answer
    }

    #[tokio::test]
    async fn the_settings_a_failed_transaction_touched_are_read_back_in_one_statement() {
        let mut frames = data_row(&[Some("public, s1"), Some("x")]);
        frames.extend_from_slice(&ready());
        assert_eq!(
            settings_answering(frames).await,
            Ok(vec!["public, s1".to_owned(), "x".to_owned()])
        );
    }

    #[tokio::test]
    async fn a_settings_answer_that_cannot_be_trusted_is_an_error() {
        // Refused.
        let mut refused = Vec::new();
        encode::error_response(
            &mut refused,
            &pgprox_core::error::ClientError::ProtocolViolation("no"),
        );
        refused.extend_from_slice(&ready());
        assert!(settings_answering(refused).await.is_err());

        // No row at all.
        assert!(settings_answering(ready()).await.is_err());

        // A NULL, which `current_setting` never answers for a real setting.
        let mut null = data_row(&[Some("public"), None]);
        null.extend_from_slice(&ready());
        assert!(settings_answering(null).await.is_err());

        // The wrong number of columns.
        let mut short = data_row(&[Some("public")]);
        short.extend_from_slice(&ready());
        assert!(settings_answering(short).await.is_err());
    }
}
