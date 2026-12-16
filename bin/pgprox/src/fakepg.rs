//! A Postgres that authenticates anyone and answers every query the same way.
//!
//! A real socket speaking the real protocol: everything the proxy sends it is
//! decoded by this project's own decoder, and everything it sends back goes
//! through the proxy's relay untouched.
//!
//! Test-only, and its own module because two test modules need it. It lived
//! inside `serve.rs`'s tests until `M17.4`, which is why `observatory.rs` had
//! no way to hold a real upstream connection: `reset_pool` closes idle
//! connections, a pool has none until something opens one, and opening one
//! means completing the startup handshake. The mutant that deleted the reset's
//! `idle_timeout` therefore survived, not because the behaviour is untestable
//! but because the only thing that could test it was in the wrong file.
//!
//! # Why a socket rather than a duplex
//!
//! The connector under test dials. `PgConnector` is generic over `Upstream`,
//! but the node wires it to the concrete `TcpUpstream`, so a test that wants a
//! connection the *node's own pool* holds has to give it an address. Every
//! other layer is tested against a duplex pair, and that is still right for
//! them.
//!
//! # What it answers
//!
//! Enough to be a server and no more: the startup handshake, a canned
//! completion for any query, the two replication positions the replica poller
//! asks for, and a copy-in that stays silent until the client finishes. The
//! transaction status is tracked, because that is what the relay releases on
//! and a fake that always answered `Idle` would make every session look
//! releasable mid-transaction.

// Test-only code, held to the same lints as the test modules it serves rather
// than to production's. `unwrap` on a bind that cannot fail, in a fake whose
// job is to be simple enough to read, is the same trade every `mod tests` in
// this crate already makes.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use pgprox_core::ids::{ConnId, NodeId};
use pgprox_proto::backend::TxStatus;
use pgprox_proto::encode;
use pgprox_proto::frame::Tag;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How far the fake replica says it has replayed.
pub const REPLICA_REPLAYED: &str = "16/B374D848";

/// What this fake records when a client says goodbye properly.
///
/// A `Terminate` has an empty body, so recording the body would be recording
/// the empty string and no test could tell it from anything else. `M20.4`.
pub const TERMINATED: &str = "<terminate>";

/// Where the fake primary says the last write landed, which is ahead of it.
pub const PRIMARY_WRITTEN: &str = "16/C0000000";

fn seen() -> &'static Mutex<HashMap<SocketAddr, StatementLog>> {
    static SEEN: OnceLock<Mutex<HashMap<SocketAddr, StatementLog>>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Statement log attached to one listener and the connections it accepted.
#[derive(Clone, Debug, Default)]
pub struct StatementLog(Arc<Mutex<Vec<String>>>);

impl StatementLog {
    /// Records one message for this incarnation of the listener.
    pub fn record(&self, entry: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }
}

/// Starts a fresh log when a fake server binds, including a reused address.
pub fn log_statements(addr: SocketAddr) -> StatementLog {
    let log = StatementLog::default();
    seen()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(addr, log.clone());
    log
}

/// What one fake server was sent.
#[must_use]
pub fn statements_seen(addr: SocketAddr) -> Vec<String> {
    let log = seen()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&addr)
        .cloned();
    log.map(|log| log.0.lock().unwrap_or_else(PoisonError::into_inner).clone())
        .unwrap_or_default()
}

/// Standby rows, or [`None`] for a primary that refuses the question.
type StandbyRows = Option<Vec<Vec<Option<String>>>>;

fn standbys() -> &'static Mutex<HashMap<SocketAddr, StandbyRows>> {
    static STANDBYS: OnceLock<Mutex<HashMap<SocketAddr, StandbyRows>>> = OnceLock::new();
    STANDBYS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// What the fake at `addr` answers `pg_stat_replication` with from now on:
/// one row per standby, address then state. ADR 0043.
pub fn set_standbys(addr: SocketAddr, rows: &[(Option<&str>, Option<&str>)]) {
    let rows = Some(
        rows.iter()
            .map(|(address, state)| vec![address.map(str::to_owned), state.map(str::to_owned)])
            .collect(),
    );
    standbys()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(addr, rows);
}

/// Makes the fake at `addr` answer `pg_stat_replication` with an error from
/// now on, as a primary that is going away might.
pub fn fail_standbys(addr: SocketAddr) {
    standbys()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(addr, None);
}

/// Per address, a timeline a primary reports, and what a replica answers
/// when asked whether it was promoted.
#[derive(Clone, Default)]
struct Promotion {
    timeline: Option<String>,
    promoted: Option<(String, Option<String>)>,
}

fn promotions() -> &'static Mutex<HashMap<SocketAddr, Promotion>> {
    static PROMOTIONS: OnceLock<Mutex<HashMap<SocketAddr, Promotion>>> = OnceLock::new();
    PROMOTIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn promotion_of(addr: SocketAddr) -> Promotion {
    promotions()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&addr)
        .cloned()
        .unwrap_or_default()
}

/// The timeline the fake at `addr` reports beside its standbys from now on,
/// as eight hex digits. ADR 0043.
pub fn set_timeline(addr: SocketAddr, timeline: &str) {
    promotions()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(addr)
        .or_default()
        .timeline = Some(timeline.to_owned());
}

/// What the fake at `addr` answers when asked whether it was promoted:
/// `pg_is_in_recovery()` as `t` or `f`, then its timeline. Until this is
/// said it answers that it is still in recovery. ADR 0043.
pub fn set_promoted(addr: SocketAddr, in_recovery: &str, timeline: Option<&str>) {
    promotions()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(addr)
        .or_default()
        .promoted = Some((in_recovery.to_owned(), timeline.map(str::to_owned)));
}

fn standbys_of(addr: SocketAddr) -> StandbyRows {
    standbys()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&addr)
        .cloned()
        .unwrap_or_else(|| Some(Vec::new()))
}

/// Starts one, and answers immediately.
pub async fn fake_postgres() -> SocketAddr {
    fake_postgres_after(Duration::ZERO).await
}

/// Starts one that says it is Postgres 18, and reports `search_path` the way
/// 18 does: when a `SET` changes it, and when a rollback puts it back.
/// `M98.1`.
pub async fn fake_postgres_18() -> SocketAddr {
    serve_fake(Duration::ZERO, "18.1").await
}

/// A fake upstream that waits before answering its first connection.
///
/// Models the proxy-side work a client waits through after it has
/// authenticated: resolving a grant, fetching server parameters, taking a
/// connection from a pool. The client owes nothing during it.
pub async fn fake_postgres_after(delay: Duration) -> SocketAddr {
    serve_fake(delay, "17.2").await
}

/// The fake itself, claiming to be `version`.
#[allow(clippy::too_many_lines)]
async fn serve_fake(delay: Duration, version: &'static str) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log = log_statements(addr);

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                // The startup packet.
                let mut len = [0_u8; 4];
                if socket.read_exact(&mut len).await.is_err() {
                    return;
                }
                let mut body = vec![0; u32::from_be_bytes(len) as usize - 4];
                let _ = socket.read_exact(&mut body).await;

                let mut out = Vec::new();
                encode::authentication_ok(&mut out);
                encode::parameter_status(&mut out, "server_version", version);
                encode::backend_key_data(&mut out, ConnId::new(NodeId::new(9), 0x00AB_CDEF));
                encode::ready_for_query(&mut out, TxStatus::Idle);
                let _ = socket.write_all(&out).await;

                // Then one canned answer per query.
                let mut in_transaction = false;
                // `search_path` now and when the transaction began, for a fake
                // that reports it as 18 does.
                let reports_search_path = version.starts_with("18");
                let mut search_path = String::from("\"$user\", public");
                let mut search_path_at_begin = search_path.clone();
                // Whether this connection's `DateStyle` has been reported as
                // changed already. A real server reports a parameter only when
                // its value changes, so a second identical `SET` says nothing.
                let mut datestyle_reported = false;
                loop {
                    let mut header = [0_u8; 5];
                    if socket.read_exact(&mut header).await.is_err() {
                        return;
                    }
                    let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
                    let mut body = vec![0; len - 4];
                    if socket.read_exact(&mut body).await.is_err() {
                        return;
                    }

                    // Said goodbye rather than vanished, which is the whole of
                    // what `M20.4` is about. Recorded and then gone: there is
                    // nothing to answer a `Terminate` with.
                    if Tag(header[0]) == Tag::TERMINATE {
                        log.record(TERMINATED.to_owned());
                        return;
                    }

                    let mut out = Vec::new();
                    // The replica poller's own question, answered as a replica
                    // answers it: a replay position and t for
                    // pg_is_in_recovery. Every other query gets the canned
                    // completion below.
                    let sql = String::from_utf8_lossy(&body)
                        .trim_end_matches('\0')
                        .to_owned();
                    log.record(sql.clone());

                    // Replica discovery's question, answered from what the
                    // test said this primary's standbys are. ADR 0043.
                    if sql.contains("pg_stat_replication") {
                        let Some(rows) = standbys_of(addr) else {
                            let mut body = b"SERROR\0C57P01\0Mshutting down\0\0".to_vec();
                            out.push(Tag::ERROR_RESPONSE.get());
                            out.extend_from_slice(
                                &u32::try_from(body.len() + 4).unwrap().to_be_bytes(),
                            );
                            out.append(&mut body);
                            encode::ready_for_query(&mut out, TxStatus::Idle);
                            if socket.write_all(&out).await.is_err() {
                                return;
                            }
                            continue;
                        };
                        for row in rows {
                            let values: Vec<Option<&str>> =
                                row.iter().map(Option::as_deref).collect();
                            out.extend_from_slice(&text_row(&values));
                        }
                        if let Some(timeline) = promotion_of(addr).timeline {
                            out.extend_from_slice(&text_row(&[
                                None,
                                Some("timeline"),
                                Some(&timeline),
                            ]));
                        }
                        encode::ready_for_query(&mut out, TxStatus::Idle);
                        if socket.write_all(&out).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    // Whether a replica was promoted, asked once its primary
                    // is gone. ADR 0043.
                    if sql.contains("pg_walfile_name") {
                        let (in_recovery, timeline) = promotion_of(addr)
                            .promoted
                            .unwrap_or_else(|| ("t".to_owned(), None));
                        out.extend_from_slice(&text_row(&[
                            Some(&in_recovery),
                            timeline.as_deref(),
                        ]));
                        encode::ready_for_query(&mut out, TxStatus::Idle);
                        if socket.write_all(&out).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    if sql.contains("pg_last_wal_replay_lsn") {
                        out.extend_from_slice(&text_row(&[Some(REPLICA_REPLAYED), Some("t")]));
                        encode::ready_for_query(&mut out, TxStatus::Idle);
                        if socket.write_all(&out).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    // The proxy reading back settings after a transaction that
                    // failed: every one of them is answered `public`, which is
                    // a value no test sets. `M97.1`.
                    if sql.contains("current_setting") {
                        let asked = sql.matches("current_setting").count();
                        let values = vec![Some("public"); asked];
                        out.extend_from_slice(&text_row(&values));
                        encode::ready_for_query(&mut out, TxStatus::Idle);
                        if socket.write_all(&out).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    // A statement that fails, the way a real one does: an
                    // error, then a transaction the client has to roll back.
                    if sql.contains("fail_here") {
                        let mut body =
                            b"SERROR\0C42703\0Mcolumn \"fail_here\" does not exist\0\0".to_vec();
                        out.push(Tag::ERROR_RESPONSE.get());
                        out.extend_from_slice(
                            &u32::try_from(body.len() + 4).unwrap().to_be_bytes(),
                        );
                        out.append(&mut body);
                        encode::ready_for_query(
                            &mut out,
                            if in_transaction {
                                TxStatus::Failed
                            } else {
                                TxStatus::Idle
                            },
                        );
                        if socket.write_all(&out).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    // The position the proxy asks for after a write, ahead of
                    // anything the replica reports having replayed.
                    if sql.contains("pg_current_wal_insert_lsn") {
                        out.extend_from_slice(&text_row(&[Some(PRIMARY_WRITTEN)]));
                        encode::ready_for_query(&mut out, TxStatus::Idle);
                        if socket.write_all(&out).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    // A copy-in, answered as the server answers one: an
                    // invitation, then nothing until the client says it is
                    // done.
                    if sql.contains("COPY") && sql.contains("FROM STDIN") {
                        if serve_copy_in(&mut socket).await.is_err() {
                            return;
                        }
                        continue;
                    }

                    // The transaction status is what the relay releases on, so
                    // the fake has to track it: answering Idle to a BEGIN
                    // would make every session look releasable while it was
                    // mid-transaction.
                    if sql.contains("BEGIN") {
                        in_transaction = true;
                        search_path_at_begin.clone_from(&search_path);
                    } else if sql.contains("COMMIT") || sql.contains("ROLLBACK") {
                        in_transaction = false;
                        if sql.contains("ROLLBACK") && search_path != search_path_at_begin {
                            search_path.clone_from(&search_path_at_begin);
                            if reports_search_path {
                                encode::parameter_status(&mut out, "search_path", &search_path);
                            }
                        }
                    }
                    // `RESET` goes back to the server's own default, and is
                    // reported like any other change. `M98.1`.
                    if sql.trim_end_matches(';').trim() == "RESET search_path" {
                        let default = String::from("\"$user\", public");
                        if search_path != default {
                            search_path = default;
                            if reports_search_path {
                                encode::parameter_status(&mut out, "search_path", &search_path);
                            }
                        }
                    }
                    if let Some(value) = sql
                        .strip_prefix("SET search_path TO ")
                        .or_else(|| sql.strip_prefix("SET search_path = "))
                    {
                        let value = value.trim_end_matches(';').trim().to_owned();
                        if value != search_path {
                            search_path = value;
                            if reports_search_path {
                                encode::parameter_status(&mut out, "search_path", &search_path);
                            }
                        }
                    }

                    // What a real server reports after a `SET` of a reported
                    // parameter, once, when it changes: the value it became,
                    // which is not always the value the `SET` named. `DateStyle` is the case that
                    // matters, because `SET datestyle TO ymd` keeps the output
                    // style it found. `M97.1`.
                    if sql.to_uppercase().starts_with("SET DATESTYLE") && !datestyle_reported {
                        encode::parameter_status(&mut out, "DateStyle", "ISO, YMD");
                        datestyle_reported = true;
                    }

                    // A row description, for anything that returns rows.
                    // Postgres sends one for every simple query with a result,
                    // and a fake that did not send it stored a payload shape no
                    // server produces: `M9.27` is what that hid.
                    if sql.to_uppercase().starts_with("SELECT") {
                        out.extend_from_slice(&row_description());
                    }
                    out.push(Tag::COMMAND_COMPLETE.get());
                    // The tag a real server sends for a rollback, which the
                    // proxy reads to learn that `SET`s may have been undone
                    // with no error to say so. `M97.1`, found by mutation
                    // testing: every answer here said `SELECT 1`, so nothing
                    // reached that branch.
                    let text: &[u8] = if sql.to_uppercase().starts_with("ROLLBACK") {
                        b"ROLLBACK\0"
                    } else {
                        b"SELECT 1\0"
                    };
                    out.extend_from_slice(&u32::try_from(text.len() + 4).unwrap().to_be_bytes());
                    out.extend_from_slice(text);
                    encode::ready_for_query(
                        &mut out,
                        if in_transaction {
                            TxStatus::InTransaction
                        } else {
                            TxStatus::Idle
                        },
                    );
                    if socket.write_all(&out).await.is_err() {
                        return;
                    }
                }
            });
        }
    });

    addr
}

/// Answers a `COPY ... FROM STDIN` the way a server does: an invitation,
/// silence until the client finishes, then a completion.
///
/// Silence is the point. A server that answered a copy-in immediately would not
/// reproduce the deadlock this fake exists to catch.
///
/// `M88.18`. A real server does not answer `CopyDone` and `CopyFail` the same
/// way: `CopyDone` completes the copy, `CopyFail` aborts it with an
/// `ErrorResponse` carrying `57014` (`query_canceled`, the code real Postgres
/// uses here) and nothing was copied. Answering both with the same
/// `CommandComplete` would make a test that aborts a copy with `CopyFail`
/// indistinguishable, through this fake, from one that let it finish.
async fn serve_copy_in(socket: &mut tokio::net::TcpStream) -> std::io::Result<()> {
    let mut invitation = vec![Tag::COPY_IN_RESPONSE.get()];
    // Length, the overall format (text), and no per-column formats.
    invitation.extend_from_slice(&7_u32.to_be_bytes());
    invitation.extend_from_slice(&[0, 0, 0]);
    socket.write_all(&invitation).await?;

    let mut failed = false;
    loop {
        let mut header = [0_u8; 5];
        socket.read_exact(&mut header).await?;
        let len = u32::from_be_bytes(header[1..].try_into().unwrap_or([0; 4])) as usize;
        let mut chunk = vec![0; len.saturating_sub(4)];
        socket.read_exact(&mut chunk).await?;
        if header[0] == Tag::COPY_FAIL.get() {
            failed = true;
            break;
        }
        if header[0] != Tag::COPY_DATA.get() {
            break;
        }
    }

    let mut done = Vec::new();
    if failed {
        done.push(Tag::ERROR_RESPONSE.get());
        let mut body = vec![b'S'];
        body.extend_from_slice(b"ERROR\0");
        body.push(b'C');
        body.extend_from_slice(b"57014\0");
        body.push(b'M');
        body.extend_from_slice(b"COPY from stdin failed: aborted by client\0");
        body.push(0);
        done.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_be_bytes());
        done.extend_from_slice(&body);
    } else {
        done.push(Tag::COMMAND_COMPLETE.get());
        let text = b"COPY 2\0";
        done.extend_from_slice(&u32::try_from(text.len() + 4).unwrap().to_be_bytes());
        done.extend_from_slice(text);
    }
    encode::ready_for_query(&mut done, TxStatus::Idle);
    socket.write_all(&done).await
}

/// A `RowDescription` for one text column.
///
/// What a real server sends before the rows of any query that returns them. It
/// is in the payload the cache stores, and whether it is there decides whether
/// an entry can answer a given client: a simple query is always owed one, and
/// an extended sequence only if it asked. See ADR 0022.
#[must_use]
pub fn row_description() -> Vec<u8> {
    let mut body = 1_i16.to_be_bytes().to_vec();
    body.extend_from_slice(b"abalance\0");
    body.extend_from_slice(&0_i32.to_be_bytes()); // table oid
    body.extend_from_slice(&0_i16.to_be_bytes()); // column
    body.extend_from_slice(&23_i32.to_be_bytes()); // int4
    body.extend_from_slice(&4_i16.to_be_bytes()); // width
    body.extend_from_slice(&(-1_i32).to_be_bytes()); // type modifier
    body.extend_from_slice(&0_i16.to_be_bytes()); // text format
    let mut out = vec![Tag::ROW_DESCRIPTION.get()];
    out.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// One `DataRow` carrying text values.
#[must_use]
pub fn text_row(values: &[Option<&str>]) -> Vec<u8> {
    let mut body = i16::try_from(values.len()).unwrap().to_be_bytes().to_vec();
    for value in values {
        match *value {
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

#[tokio::test]
async fn a_reused_address_starts_a_new_statement_log() {
    let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = reserved.local_addr().unwrap();
    let old = log_statements(addr);
    old.record("SELECT old".into());
    assert_eq!(statements_seen(addr), ["SELECT old"]);

    let new = log_statements(addr);
    old.record("SELECT late".into());
    assert!(statements_seen(addr).is_empty());
    new.record("SELECT new".into());
    assert_eq!(statements_seen(addr), ["SELECT new"]);
}
