#![allow(clippy::unwrap_used)]

use super::*;
use crate::fakepg::{fake_postgres, fake_postgres_after, statements_seen};
use crate::shadow::protocol::packet;
use pgprox_core::auth::{ClaimSet, PoolHints};
use pgprox_core::ids::{ServerId, TenantId};

fn manager(config: Config) -> (watch::Sender<Arc<Config>>, Arc<Manager>) {
    let (tx, rx) = watch::channel(Arc::new(config));
    let roots = tokio_rustls::rustls::RootCertStore::empty();
    let upstream = TcpUpstream::new(pgprox_tls::client_config(roots).unwrap());
    let slab = BufferSlab::new(8192, 64);
    let primaries = Arc::new(crate::primary_watch::PrimaryWatches::new(
        upstream.clone(),
        crate::run::Shutdown::new(),
        Arc::clone(&slab),
        None,
        None,
    ));
    let replicas = Arc::new(crate::replicas::ReplicaSets::new(
        upstream.clone(),
        Arc::new(pgprox_core::clock::FakeClock::new()),
        crate::run::Shutdown::new(),
        Arc::clone(&slab),
    ));
    (tx, Manager::new(rx, upstream, slab, primaries, replicas))
}

fn policy(target: ServerId, delivery: Delivery, writes: Writes) -> Config {
    let mut config = Config {
        live_replication_limit: 1,
        ..Config::default()
    };
    config.shadow.wait_timeout = Duration::from_millis(20);
    config.shadow.targets.insert(
        "migration".into(),
        Target {
            server: target,
            database: "accounts".into(),
            role: "dedicated".into(),
            password_env: Some("PATH".into()),
            isolated: true,
            tls: false,
        },
    );
    config.shadow.tenants.insert(
        "acme".into(),
        Rule {
            targets: vec!["migration".into()],
            resolver: false,
            database: Some("accounts".into()),
            role: Some("billing".into()),
            application: Some("invoicing".into()),
            percent: 100,
            client_opt_in: false,
            sampling: Sampling::Session,
            writes,
            delivery,
        },
    );
    config
}

fn grant() -> Grant {
    Grant {
        replica_source: pgprox_core::auth::ReplicaSource::default(),
        tenant: TenantId::new("acme"),
        shadow: None,
        primary: Backend {
            zone: None,
            server: ServerId::new("production", 5432),
            database: "accounts".into(),
            user: "billing".into(),
            password: SecretString::new("fixture-live"),
            tls: TlsMode::Disabled,
        },
        replicas: Vec::new(),
        pool: PoolHints::default(),
        ttl: Duration::ZERO,
        claims: ClaimSet::default(),
    }
}

fn startup() -> StartupInfo {
    StartupInfo {
        database: "accounts".into(),
        user: "billing".into(),
        settings: vec![
            ("application_name".into(), "invoicing".into()),
            ("search_path".into(), "public".into()),
            ("ignored_setting".into(), "ignored".into()),
        ],
    }
}

fn complete(capture: &mut Attach, sql: &str, command: &[u8]) -> Option<Wait> {
    let mut query = Vec::new();
    pgprox_proto::encode_frontend::query(&mut query, sql);
    capture.received(&query);
    capture.sent(&[packet(b'C', command), packet(b'Z', b"I")].concat())
}

async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn idle_backend(disconnect_on: Option<&'static str>) -> std::net::SocketAddr {
    use pgprox_proto::{backend::TxStatus, encode};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log = crate::fakepg::log_statements(addr);
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let length = socket.read_u32().await? as usize;
        socket.read_exact(&mut vec![0; length - 4]).await?;
        let mut greeting = Vec::new();
        encode::authentication_ok(&mut greeting);
        encode::parameter_status(&mut greeting, "server_version", "17.2");
        encode::ready_for_query(&mut greeting, TxStatus::Idle);
        socket.write_all(&greeting).await?;
        while socket.read_u8().await.is_ok() {
            let length = socket.read_u32().await? as usize;
            let mut query = vec![0; length - 4];
            socket.read_exact(&mut query).await?;
            let query = String::from_utf8_lossy(&query)
                .trim_end_matches('\0')
                .to_owned();
            let disconnect = disconnect_on.is_some_and(|needle| query.contains(needle));
            log.record(query);
            if disconnect {
                return Ok(());
            }
            let mut response = Vec::new();
            encode::command_complete(&mut response, "SELECT 0");
            encode::ready_for_query(&mut response, TxStatus::Idle);
            socket.write_all(&response).await?;
        }
        Ok::<_, std::io::Error>(())
    });
    addr
}

#[test]
fn only_approved_startup_identity_and_targets_can_attach() {
    let shadow = ServerId::new("shadow", 5432);
    let config = policy(shadow.clone(), Delivery::BestEffort, Writes::ReadOnly);
    let (tx, manager) = manager(config);
    let mut grant = grant();
    let mut startup = startup();
    assert!(manager.enabled());
    assert!(manager.live_replication());
    let slot = manager.reserve_replication().unwrap();
    assert!(manager.reserve_replication().is_none());
    drop(slot);
    assert!(manager.reserve_replication().is_some());
    assert!(manager.attach(&grant, &startup, 0, &[]).is_some());
    startup
        .settings
        .push(("application_name".into(), "other".into()));
    assert!(manager.attach(&grant, &startup, 0, &[]).is_none());
    startup.settings.pop();
    assert!(
        manager
            .attach(&grant, &startup, 0, &[b'Q', 0xff, 0, 0, 0])
            .is_none()
    );
    grant.primary.server = shadow;
    assert!(manager.attach(&grant, &startup, 0, &[]).is_none());
    let mut disabled = tx.borrow().as_ref().clone();
    disabled.shadow.tenants.get_mut("acme").unwrap().percent = 0;
    tx.send(Arc::new(disabled)).unwrap();
    assert!(manager.attach(&grant, &startup, 0, &[]).is_none());
}

#[tokio::test]
async fn shadow_wait_releases_the_unchanged_live_reply_and_bounds_the_queue() {
    let addr = fake_postgres_after(Duration::from_millis(150)).await;
    let mut config = policy(
        ServerId::new("127.0.0.1", addr.port()),
        Delivery::Wait,
        Writes::ReadOnly,
    );
    config.shadow.queue = 1;
    let (_tx, manager) = manager(config);
    let mut attach = manager.attach(&grant(), &startup(), 0, &[]).unwrap();
    let wait = complete(&mut attach, "SELECT 1", b"SELECT 1\0").unwrap();
    wait.await;
    assert_eq!(manager.counts.timeouts.load(Ordering::Relaxed), 1);
    assert!(complete(&mut attach, "SELECT 2", b"SELECT 1\0").is_none());
    assert_eq!(manager.counts.dropped.load(Ordering::Relaxed), 1);
    until(|| !statements_seen(addr).is_empty()).await;
    assert!(!statements_seen(addr).iter().any(|sql| sql == "SELECT 2"));
}

#[tokio::test]
async fn shadow_does_not_run_writes_when_its_rollback_wrapper_did_not_open() {
    let addr = idle_backend(None).await;
    let mut config = policy(
        ServerId::new("127.0.0.1", addr.port()),
        Delivery::Wait,
        Writes::Rollback,
    );
    config.shadow.wait_timeout = Duration::from_secs(2);
    let (_tx, manager) = manager(config);
    let mut attach = manager.attach(&grant(), &startup(), 1, &[]).unwrap();
    // The minimal fake replies with an idle status to BEGIN. A write after
    // that response would run outside the transaction we intended to undo.
    complete(&mut attach, "INSERT INTO t VALUES (2)", b"INSERT 0 1\0")
        .unwrap()
        .await;
    let statements = statements_seen(addr);
    assert!(statements.iter().any(|sql| sql == "BEGIN"));
    assert!(!statements.iter().any(|sql| sql.starts_with("INSERT")));
    assert_eq!(manager.counts.failed.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn shadow_read_only_wraps_autocommit_and_reasserts_the_default_for_explicit_transactions() {
    let addr = fake_postgres().await;
    let mut config = policy(
        ServerId::new("127.0.0.1", addr.port()),
        Delivery::Wait,
        Writes::ReadOnly,
    );
    config.shadow.wait_timeout = Duration::from_secs(2);
    let (_tx, manager) = manager(config);
    let mut attach = manager.attach(&grant(), &startup(), 1, &[]).unwrap();
    complete(&mut attach, "SELECT 1", b"SELECT 1\0")
        .unwrap()
        .await;
    for (sql, command, status) in [
        (&b"BEGIN\0"[..], &b"BEGIN\0"[..], b'T'),
        (&b"SELECT 2\0"[..], &b"SELECT 0\0"[..], b'T'),
        (&b"COMMIT\0"[..], &b"COMMIT\0"[..], b'I'),
    ] {
        attach.received(&packet(b'Q', sql));
        if let Some(wait) = attach.sent(&[packet(b'C', command), packet(b'Z', &[status])].concat())
        {
            wait.await;
        }
    }
    let seen = statements_seen(addr);
    assert!(
        seen.windows(3)
            .any(|batch| batch == ["BEGIN READ ONLY", "SELECT 1", "COMMIT"])
    );
    assert!(seen.windows(4).any(|batch| batch
        == [
            "SET default_transaction_read_only = on",
            "BEGIN",
            "SELECT 2",
            "COMMIT",
        ]));
}

#[tokio::test]
async fn shadow_recovery_replays_pending_work_and_keeps_uncertain_writes_for_review() {
    let addr = fake_postgres().await;
    let spool_dir = tempfile::tempdir().unwrap();
    let mut config = policy(
        ServerId::new("127.0.0.1", addr.port()),
        Delivery::Durable,
        Writes::Commit,
    );
    config.shadow.spool = Some(spool_dir.path().into());
    let (_tx, manager) = manager(config);
    assert!(!manager.discard("absent".into()).await);

    for (seed, value) in [(1, 1), (1, 2), (2, 3)] {
        let mut attach = manager.attach(&grant(), &startup(), seed, &[]).unwrap();
        let sql = format!("INSERT INTO shadow VALUES ({value})");
        let mut frames = Vec::new();
        pgprox_proto::encode_frontend::query(&mut frames, &sql);
        attach.received(&frames);
        let mut units = Vec::new();
        assert!(attach.capture.output(
            &[packet(b'C', b"INSERT 0 1\0"), packet(b'Z', b"I")].concat(),
            Writes::Commit,
            false,
            |unit| units.push(unit)
        ));
        let record = spool::Record::from_unit(
            attach.selection.ready().unwrap(),
            &format!("{seed:016x}"),
            value,
            units.pop().unwrap(),
        );
        assert!(spool::persist(&manager, record).await);
    }
    let mut entries = spool::entries(spool_dir.path());
    entries[0].intent().unwrap();
    let stalled = entries[0].stream().to_owned();
    let recovery = tokio::spawn(Arc::clone(&manager).recover());
    until(|| !manager.stalled().is_empty() && spool::entries(spool_dir.path()).len() == 2).await;
    let reports = manager.stalled();
    assert_eq!(reports[0].reason, "uncertain_write");
    assert_eq!(reports[0].unit, 1);
    assert_eq!(reports[0].stream, stalled);
    let statements = statements_seen(addr);
    assert!(statements.iter().any(|sql| sql.contains("VALUES (3)")));
    assert!(
        !statements
            .iter()
            .any(|sql| sql.contains("VALUES (1)") || sql.contains("VALUES (2)"))
    );
    assert!(manager.discard(stalled).await);
    assert!(manager.stalled().is_empty());
    assert!(spool::entries(spool_dir.path()).is_empty());

    let mut next = manager.attach(&grant(), &startup(), 3, &[]).unwrap();
    assert!(complete(&mut next, "INSERT INTO shadow VALUES (4)", b"INSERT 0 1\0").is_none());
    until(|| {
        statements_seen(addr)
            .iter()
            .any(|sql| sql.contains("VALUES (4)"))
    })
    .await;
    recovery.abort();
}

#[tokio::test]
async fn shadow_recovery_rechecks_grant_expiry_and_stalls_corrupted_or_unrestorable_units() {
    let addr = fake_postgres().await;
    let spool_dir = tempfile::tempdir().unwrap();
    let mut config = policy(
        ServerId::new("127.0.0.1", addr.port()),
        Delivery::Durable,
        Writes::Commit,
    );
    config.shadow.spool = Some(spool_dir.path().into());
    let (_tx, manager) = manager(config);
    let mut attach = manager.attach(&grant(), &startup(), 3, &[]).unwrap();
    for index in 1..=3 {
        let mut units = Vec::new();
        attach.received(&packet(b'Q', b"SELECT 1\0"));
        assert!(attach.capture.output(
            &[packet(b'C', b"SELECT 1\0"), packet(b'Z', b"I")].concat(),
            Writes::Commit,
            false,
            |unit| units.push(unit)
        ));
        let mut record = spool::Record::from_unit(
            attach.selection.ready().unwrap(),
            &format!("{index:016x}"),
            index,
            units.pop().unwrap(),
        );
        match index {
            1 => record.expires_at = Some(std::time::UNIX_EPOCH),
            2 => record.unit.requires_connection = true,
            _ => record.unit.frames[0].clear(),
        }
        assert!(spool::persist(&manager, record).await);
    }
    let recovery = tokio::spawn(Arc::clone(&manager).recover());
    until(|| manager.stalled().len() == 2).await;
    let reports = manager.stalled();
    assert_eq!(reports[0].reason, "unrecoverable_session_state");
    assert_eq!(reports[1].reason, "invalid_or_expired_entry");
    assert!(statements_seen(addr).is_empty());
    assert_eq!(spool::entries(spool_dir.path()).len(), 1);
    recovery.abort();
}

#[tokio::test]
async fn shadow_durable_replay_stops_if_postgres_disconnects_after_the_write() {
    let addr = idle_backend(Some("DROP_WIRE")).await;
    let spool_dir = tempfile::tempdir().unwrap();
    let mut config = policy(
        ServerId::new("127.0.0.1", addr.port()),
        Delivery::Durable,
        Writes::Commit,
    );
    config.shadow.spool = Some(spool_dir.path().into());
    let (_tx, manager) = manager(config);
    let mut attach = manager.attach(&grant(), &startup(), 4, &[]).unwrap();
    for sql in [
        "INSERT INTO t VALUES (1) /* DROP_WIRE */",
        "INSERT INTO t VALUES (2)",
    ] {
        assert!(complete(&mut attach, sql, b"INSERT 0 1\0").is_none());
    }
    until(|| spool::entries(spool_dir.path()).len() == 2).await;
    let recovery = tokio::spawn(Arc::clone(&manager).recover());
    until(|| !manager.stalled().is_empty()).await;
    let entries = spool::entries(spool_dir.path());
    assert!(entries[0].uncertain());
    assert!(!entries[1].uncertain());
    assert_eq!(manager.stalled()[0].reason, "uncertain_write");
    assert!(
        !statements_seen(addr)
            .iter()
            .any(|sql| sql.contains("VALUES (2)"))
    );
    recovery.abort();
}

#[tokio::test]
async fn shadow_offline_delivery_keeps_the_write_pending_without_marking_an_intent() {
    // Keep the address bound without accepting. Connecting may succeed, but
    // the replay deadline will pass before any authenticated write is sent.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let spool_dir = tempfile::tempdir().unwrap();
    let mut config = policy(
        ServerId::new("127.0.0.1", addr.port()),
        Delivery::Durable,
        Writes::Commit,
    );
    config.shadow.spool = Some(spool_dir.path().into());
    config.shadow.timeout = Duration::from_millis(100);
    let (_tx, manager) = manager(config);
    let mut attach = manager.attach(&grant(), &startup(), 4, &[]).unwrap();
    assert!(complete(&mut attach, "INSERT INTO t VALUES (1)", b"INSERT 0 1\0").is_none());
    until(|| spool::entries(spool_dir.path()).len() == 1).await;
    let recovery = tokio::spawn(Arc::clone(&manager).recover());
    until(|| manager.counts.failed.load(Ordering::Relaxed) > 0).await;
    assert!(!spool::entries(spool_dir.path())[0].uncertain());
    assert!(manager.stalled().is_empty());
    drop(listener);
    recovery.abort();
}

#[tokio::test]
async fn stalled_durable_shadow_sessions_leave_capacity_for_another_destination() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow = ServerId::new("127.0.0.1", silent.local_addr().unwrap().port());
    let fast_addr = fake_postgres().await;
    let fast = ServerId::new("127.0.0.1", fast_addr.port());
    let spool_dir = tempfile::tempdir().unwrap();
    let mut config = policy(slow, Delivery::Durable, Writes::Commit);
    config.shadow.spool = Some(spool_dir.path().into());
    config.shadow.timeout = Duration::from_secs(8);
    config.shadow.connections = 2;
    let mut fast_target = config.shadow.targets["migration"].clone();
    fast_target.server = fast;
    config.shadow.targets.insert("fast".into(), fast_target);
    let mut fast_rule = config.shadow.tenants["acme"].clone();
    fast_rule.targets = vec!["fast".into()];
    config.shadow.tenants.insert("globex".into(), fast_rule);
    let (_config, manager) = manager(config);

    let mut slow_records = Vec::new();
    for seed in 1..=4 {
        let mut attachment = manager.attach(&grant(), &startup(), seed, &[]).unwrap();
        assert!(complete(&mut attachment, "SELECT 1", b"SELECT 1\0").is_none());
        slow_records.push(attachment);
    }
    let mut fast_grant = grant();
    fast_grant.tenant = TenantId::new("globex");
    let mut fast_session = manager.attach(&fast_grant, &startup(), 5, &[]).unwrap();
    assert!(complete(&mut fast_session, "SELECT 21", b"SELECT 1\0").is_none());
    assert!(complete(&mut fast_session, "SELECT 22", b"SELECT 1\0").is_none());
    until(|| spool::entries(spool_dir.path()).len() == 6).await;

    let recovery = tokio::spawn(Arc::clone(&manager).recover());
    let made_progress = tokio::time::timeout(Duration::from_secs(3), async {
        until(|| {
            statements_seen(fast_addr)
                .iter()
                .any(|sql| sql == "SELECT 22")
        })
        .await;
    })
    .await;
    assert!(
        made_progress.is_ok(),
        "a slow destination blocked the healthy stream"
    );
    let statements = statements_seen(fast_addr);
    let first = statements
        .iter()
        .position(|sql| sql == "SELECT 21")
        .unwrap();
    let second = statements
        .iter()
        .position(|sql| sql == "SELECT 22")
        .unwrap();
    assert!(first < second);
    let mut later = manager.attach(&fast_grant, &startup(), 6, &[]).unwrap();
    assert!(complete(&mut later, "SELECT 23", b"SELECT 1\0").is_none());
    let discovered = tokio::time::timeout(Duration::from_secs(3), async {
        until(|| {
            statements_seen(fast_addr)
                .iter()
                .any(|sql| sql == "SELECT 23")
        })
        .await;
    })
    .await;
    assert!(
        discovered.is_ok(),
        "a running stream blocked the next spool scan"
    );
    assert!(
        spool::entries(spool_dir.path())
            .iter()
            .any(|entry| entry.stream() == "0000000000000001")
    );
    assert!(manager.stalled().is_empty());
    recovery.abort();
}

#[tokio::test]
async fn shadow_replies_record_outcomes_and_drain_large_values_without_retaining_them() {
    let bytes = [
        packet(b'1', b""),
        packet(b'3', b""),
        packet(b'D', &[b'X'; 12_000]),
        packet(b'C', b"FETCH 1\0"),
        packet(b'E', b"SERROR\0C42P01\0Mprivate database object\0\0"),
        packet(b'Z', b"E"),
    ]
    .concat();
    let reply = replies(&mut std::io::Cursor::new(bytes)).await.unwrap();
    assert_eq!(reply.status, b'E');
    assert_eq!((reply.parsed, reply.closed), (1, 1));
    assert_eq!(reply.outcome.rows, 1);
    assert_eq!(reply.outcome.affected, 1);
    assert_eq!(reply.outcome.commands, ["FETCH"]);
    assert_eq!(reply.outcome.error.as_deref(), Some("42P01"));
    assert!(!format!("{:?}", reply.outcome).contains("private database object"));

    for bytes in [vec![b'D', 0, 0, 0, 3], packet(b'Z', b"?")] {
        assert_eq!(
            replies(&mut std::io::Cursor::new(bytes))
                .await
                .err()
                .map(|error| error.kind()),
            Some(std::io::ErrorKind::InvalidData),
        );
    }
}

#[test]
fn named_preparations_track_acknowledged_changes_within_the_byte_limit() {
    use pgprox_proto::encode_frontend as encode;

    let mut prepared = Vec::new();
    encode::parse(&mut prepared, "needed", "SELECT 1");
    let mut skipped = Vec::new();
    encode::parse(&mut skipped, "unacknowledged", "SELECT 2");
    let mut state = NamedPreparations {
        frames: BTreeMap::new(),
        bytes: 0,
        limit: prepared.len(),
    };
    state.observe(&[prepared.clone(), skipped.clone()], 1, 0);
    assert_eq!(state.bytes, prepared.len());
    assert_eq!(state.frames.get("needed"), Some(&prepared));
    state.observe(&[skipped], 1, 0);
    assert_eq!(state.frames.len(), 1);
    let mut close = Vec::new();
    encode::close_statement(&mut close, "needed");
    state.observe(&[close], 0, 1);
    assert!(state.frames.is_empty());
    assert_eq!(state.bytes, 0);
}

#[tokio::test]
async fn resolver_cannot_select_a_different_role_or_a_promoted_live_endpoint() {
    use pgprox_core::shadow::Offer;

    let addr = ServerId::new("migration", 5432);
    let mut config = policy(addr.clone(), Delivery::BestEffort, Writes::Commit);
    config.shadow.tenants.get_mut("acme").unwrap().resolver = true;
    let (_tx, manager) = manager(config);
    let mut grant = grant();
    let mut nomination = grant.primary.clone();
    nomination.server = addr;
    grant.shadow = Some(Box::new(pgprox_core::shadow::OfferSource::Offered(Offer {
        backend: Some(nomination.clone()),
        sampling: Sampling::Session,
    })));
    assert!(manager.attach(&grant, &startup(), 1, &[]).is_none());
    nomination.user = "dedicated".into();
    grant.shadow = Some(Box::new(OfferSource::Offered(Offer {
        backend: Some(nomination.clone()),
        sampling: Sampling::Session,
    })));
    let mut attach = manager.attach(&grant, &startup(), 1, &[]).unwrap();
    assert!(manager.allowed(attach.selection.ready().unwrap()));
    manager
        .primaries
        .override_for_test(grant.primary.server, nomination);
    assert!(!manager.allowed(attach.selection.ready().unwrap()));
    assert!(complete(&mut attach, "INSERT INTO t VALUES (1)", b"INSERT 0 1\0").is_none());
    assert!(attach.disabled);
}

#[tokio::test]
async fn shadow_replay_waiter_wakes_when_an_operator_revokes_the_tenant() {
    let config = policy(
        ServerId::new("migration", 5432),
        Delivery::BestEffort,
        Writes::Commit,
    );
    let (tx, manager) = manager(config);
    let attach = manager.attach(&grant(), &startup(), 1, &[]).unwrap();
    let mut revoked = std::pin::pin!(manager.revoked(attach.selection.ready().unwrap()));
    assert!(
        tokio::time::timeout(Duration::ZERO, revoked.as_mut())
            .await
            .is_err()
    );
    let mut config = tx.borrow().as_ref().clone();
    config.shadow.tenants.clear();
    tx.send(Arc::new(config)).unwrap();
    tokio::time::timeout(Duration::from_secs(1), revoked)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_replica_learned_from_another_tenant_revokes_existing_shadow_replay() {
    let endpoint = ServerId::new("127.0.0.1", 1);
    let config = policy(endpoint.clone(), Delivery::BestEffort, Writes::Commit);
    let (_tx, manager) = manager(config);
    let mut attach = manager.attach(&grant(), &startup(), 1, &[]).unwrap();
    {
        let mut revoked = std::pin::pin!(manager.revoked(attach.selection.ready().unwrap()));
        assert!(
            tokio::time::timeout(Duration::ZERO, revoked.as_mut())
                .await
                .is_err()
        );
        let mut other = grant();
        other.tenant = TenantId::new("other");
        other.replicas.push(Backend {
            server: endpoint,
            ..other.primary.clone()
        });
        let _replica_watch = manager.replicas.watch_for(&other);
        tokio::time::timeout(Duration::from_secs(1), revoked)
            .await
            .unwrap();
    }
    assert!(!manager.allowed(attach.selection.ready().unwrap()));
    assert!(complete(&mut attach, "INSERT INTO t VALUES (1)", b"INSERT 0 1\0").is_none());
    assert!(attach.disabled);
}

#[tokio::test]
async fn optional_offer_uses_bounded_delivery_without_delaying_capture() {
    let addr = fake_postgres().await;
    let endpoint = ServerId::new("127.0.0.1", addr.port());
    let mut config = policy(endpoint.clone(), Delivery::Wait, Writes::Commit);
    config.shadow.tenants.get_mut("acme").unwrap().resolver = true;
    config.shadow.wait_timeout = Duration::from_secs(2);
    let (_config, manager) = manager(config);
    let (publish, offer) = watch::channel(None);
    let mut grant = grant();
    grant.shadow = Some(Box::new(OfferSource::Pending(offer)));
    let mut attach = manager.attach(&grant, &startup(), 1, &[]).unwrap();
    assert!(attach.selection.ready().is_none());
    let mut wait = complete(&mut attach, "SELECT 1", b"SELECT 1\0").unwrap();
    assert!(
        tokio::time::timeout(Duration::ZERO, &mut wait)
            .await
            .is_err()
    );
    assert!(statements_seen(addr).is_empty());
    publish
        .send(Some(Offer {
            backend: Some(Backend {
                server: endpoint,
                user: "dedicated".into(),
                ..grant.primary.clone()
            }),
            sampling: Sampling::Transaction,
        }))
        .unwrap();
    wait.await;
    complete(&mut attach, "SELECT 2", b"SELECT 1\0")
        .unwrap()
        .await;
    assert!(attach.selection.ready().is_some());
    let logs = statements_seen(addr);
    assert!(logs.iter().any(|sql| sql == "SELECT 1"));
    assert!(logs.iter().any(|sql| sql == "SELECT 2"));
}

#[tokio::test]
async fn queue_overflow_stops_capture_while_session_sampling_is_pending() {
    let addr = fake_postgres().await;
    let endpoint = ServerId::new("127.0.0.1", addr.port());
    let mut config = policy(endpoint, Delivery::BestEffort, Writes::Commit);
    config.shadow.queue = 1;
    let (_config, manager) = manager(config);
    let (publish, offer) = watch::channel(None);
    let mut grant = grant();
    grant.shadow = Some(Box::new(OfferSource::Pending(offer)));
    let mut attach = manager.attach(&grant, &startup(), 1, &[]).unwrap();

    complete(&mut attach, "SELECT 1", b"SELECT 1\0");
    assert_eq!(manager.counts.queued.load(Ordering::Relaxed), 1);
    complete(&mut attach, "SELECT 2", b"SELECT 1\0");
    assert!(attach.disabled);

    publish
        .send(Some(Offer {
            backend: None,
            sampling: Sampling::Session,
        }))
        .unwrap();
    until(|| manager.counts.matches.load(Ordering::Relaxed) == 1).await;
    complete(&mut attach, "SELECT 3", b"SELECT 1\0");
    assert_eq!(manager.counts.submitted.load(Ordering::Relaxed), 1);
    let logs = statements_seen(addr);
    assert!(logs.iter().any(|sql| sql == "SELECT 1"));
    assert!(
        !logs
            .iter()
            .any(|sql| sql == "SELECT 2" || sql == "SELECT 3")
    );
}

#[tokio::test]
async fn a_missing_optional_offer_uses_operator_policy_or_releases_pending_replay() {
    let addr = fake_postgres().await;
    let endpoint = ServerId::new("127.0.0.1", addr.port());
    for requires_offer in [false, true] {
        let mut config = policy(endpoint.clone(), Delivery::Wait, Writes::Commit);
        config.shadow.tenants.get_mut("acme").unwrap().resolver = requires_offer;
        config.shadow.wait_timeout = Duration::from_secs(2);
        let (_config, manager) = manager(config);
        let (publish, offer) = watch::channel(None);
        let mut grant = grant();
        grant.shadow = Some(Box::new(OfferSource::Pending(offer)));
        let mut attach = manager.attach(&grant, &startup(), 1, &[]).unwrap();
        let first = complete(&mut attach, "SELECT 3", b"SELECT 1\0").unwrap();
        drop(publish);
        first.await;
        let next = complete(&mut attach, "SELECT 4", b"SELECT 1\0");
        if requires_offer {
            assert!(next.is_none());
            assert!(attach.disabled);
            assert!(manager.attach(&grant, &startup(), 2, &[]).is_none());
        } else {
            next.unwrap().await;
            assert!(attach.selection.ready().is_some());
        }
    }
}
