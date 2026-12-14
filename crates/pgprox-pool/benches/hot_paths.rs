//! Instruction count for warm acquire and the release decision: the pair a
//! transaction-pooling proxy runs once per transaction.
//!
//! See `crates/pgprox-proto/benches/hot_paths.rs` for why this is a plain
//! binary rather than a benchmark harness.

#![allow(missing_docs, clippy::unwrap_used)]

use std::time::Instant;

use pgprox_core::ids::{PoolKey, ServerId};
use pgprox_core::pool::ReleaseOutcome;
use pgprox_pool::pool::{Acquired, Pool, PoolConfig};

fn warm_pool(now: Instant) -> Pool {
    let key = PoolKey::new(ServerId::new("db-1", 5432), "tenant_acme", "acme_app");
    let mut pool = Pool::new(
        key,
        PoolConfig {
            max_size: 16,
            ..PoolConfig::default()
        },
    );

    let mut open = Vec::new();
    for _ in 0..8 {
        assert!(matches!(pool.acquire(), Acquired::OpenNew));
        open.push(pool.opened(now));
    }
    for id in open {
        pool.release(id, ReleaseOutcome::Reusable, now);
    }
    pool
}

fn acquire_and_release(iterations: u64) {
    let now = Instant::now();
    let mut pool = warm_pool(now);

    for _ in 0..iterations {
        let Acquired::Reused(id) = pool.acquire() else {
            unreachable!("a warm pool did not reuse")
        };
        std::hint::black_box(pool.release(id, ReleaseOutcome::Reusable, now));
    }
}

/// The unnamed statement prepared again with the same SQL, which is what a
/// driver sends for every one-shot query. `M104.2`.
fn reparse_unnamed(iterations: u64) {
    let mut session = pgprox_pool::statements::SessionStatements::default();
    let sql = "SELECT abalance FROM pgbench_accounts WHERE aid = $1";
    session.parse("", sql, &[]);
    for _ in 0..iterations {
        std::hint::black_box(session.parse("", std::hint::black_box(sql), &[]));
    }
}

/// A hot statement among a full set of plans with similar SQL.
fn adaptive_hit(iterations: u64) {
    let mut plans = pgprox_pool::statements::AdaptivePlans::default();
    for id in 0..64 {
        plans.admit(
            &format!("SELECT amount FROM invoices WHERE id = {id:02}"),
            &[],
            1,
            64,
        );
    }
    for _ in 0..iterations {
        let sql = std::hint::black_box("SELECT amount FROM invoices WHERE id = 63");
        std::hint::black_box(plans.admit(sql, &[], 3, 64));
    }
}

// A full rotation hits the oldest plan every time.
fn rotate(iterations: u64, slots: u8) {
    let mut plans = pgprox_pool::statements::AdaptivePlans::default();
    let sql: Vec<_> = (0..slots)
        .map(|id| format!("SELECT amount FROM invoices WHERE id = {id:02}"))
        .collect();
    for query in &sql {
        plans.admit(query, &[], 1, slots);
    }
    for query in sql
        .iter()
        .cycle()
        .take(usize::try_from(iterations).unwrap())
    {
        std::hint::black_box(plans.admit(std::hint::black_box(query), &[], 3, slots));
    }
}

fn fresh_idle_scan(iterations: u64) {
    let now = Instant::now();
    let pool = warm_pool(now);
    let config = pgprox_pool::ReapConfig::default();
    for _ in 0..iterations {
        std::hint::black_box(pgprox_pool::reap(&pool, &config, now));
    }
}

#[derive(Debug)]
struct Backend;

#[async_trait::async_trait]
impl pgprox_pool::Connector for Backend {
    type Connection = u64;

    async fn connect(&self, _: &PoolKey) -> Result<u64, pgprox_core::pool::PoolError> {
        Ok(1)
    }
}

impl pgprox_pool::jitter::Jitter for Backend {
    fn roll(&self) -> f64 {
        0.0
    }
}

fn fixture() -> std::sync::Arc<pgprox_pool::LivePool<Backend>> {
    pgprox_pool::LivePool::new(
        Backend,
        std::sync::Arc::new(pgprox_core::clock::SystemClock),
        std::sync::Arc::new(Backend),
        PoolConfig {
            max_size: 1,
            ..PoolConfig::default()
        },
    )
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
}

// Carry 512 pending requests across releases. Polling only the next waiter
// keeps scheduler noise out of the instruction budget.
fn saturated(iterations: u64) {
    use std::task::{Context, Poll, Waker};

    runtime().block_on(async {
        let pool = fixture();
        let key = PoolKey::new(ServerId::new("db", 5432), "tenant", "app");
        let deadline = Instant::now() + std::time::Duration::from_secs(3600);
        let mut held = pool.lease(&key, || deadline).await.unwrap();
        let mut queue = std::collections::VecDeque::with_capacity(512);
        let mut cx = Context::from_waker(Waker::noop());
        let enqueue = |cx: &mut Context<'_>| {
            // Only the harness boxes the future to rotate it through the queue.
            let mut request = Box::pin(pool.lease(&key, || deadline));
            assert!(request.as_mut().poll(cx).is_pending());
            request
        };
        for _ in 0..512 {
            queue.push_back(enqueue(&mut cx));
        }
        for _ in 0..iterations {
            held.0.recycle(held.1.unwrap());
            let mut next = queue.pop_front().unwrap();
            let Poll::Ready(Ok((guard, Some(socket)))) = next.as_mut().poll(&mut cx) else {
                unreachable!("released connection was not delivered")
            };
            held = (guard, Some(std::hint::black_box(socket)));
            queue.push_back(enqueue(&mut cx));
        }
    });
}

#[derive(Debug)]
struct SharedCap(std::sync::atomic::AtomicBool);

#[async_trait::async_trait]
impl pgprox_pool::Connector for SharedCap {
    type Connection = u64;

    async fn connect(&self, key: &PoolKey) -> Result<u64, pgprox_core::pool::PoolError> {
        if self.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return Err(pgprox_core::pool::PoolError::AtCap {
                server: key.server().clone(),
                cap: 60,
            });
        }
        Ok(1)
    }
}

// A sibling tenant still holds the extra slot promised by this quota pass.
// One local socket keeps serving requests while server admission is full.
fn quota_handoff(iterations: u64) {
    use std::sync::Arc;
    use std::task::{Context, Waker};
    runtime().block_on(async {
        let pool = pgprox_pool::LivePool::quota_managed(
            SharedCap(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(pgprox_core::clock::SystemClock),
            Arc::new(Backend),
            PoolConfig::default(),
        );
        let key = PoolKey::new(ServerId::new("db", 5432), "tenant", "app");
        let deadline = Instant::now() + std::time::Duration::from_secs(3600);
        let mut held = pool.lease(&key, || deadline).await.unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..iterations {
            pool.set_limit(&key, 2);
            let mut next = std::pin::pin!(pool.lease(&key, || deadline));
            assert!(next.as_mut().poll(&mut cx).is_pending());
            held.0.recycle(held.1.unwrap());
            held = next.await.unwrap();
            assert_eq!(held.1, Some(1));
        }
    });
}

fn bind_lookup(iterations: u64, count: usize) {
    use pgprox_pool::statements::{InFlight, SessionStatements};
    let mut session = SessionStatements::new();
    let names: Vec<_> = (0..count).map(|i| format!("P_{i}")).collect();
    for name in &names {
        session.parse(name, "SELECT $1", &[]);
    }
    for name in names
        .iter()
        .cycle()
        .take(usize::try_from(iterations).unwrap())
    {
        let name = std::hint::black_box(name.as_str());
        std::hint::black_box(session.get(name).unwrap());
        std::hint::black_box(session.classify_for_bind(name, |_| InFlight::Statement));
        std::hint::black_box(session.get(name).unwrap());
    }
}

fn many_tenants(iterations: u64) {
    use pgprox_core::pool::UpstreamPool;

    runtime().block_on(async {
        let pool = fixture();
        let deadline = Instant::now() + std::time::Duration::from_secs(3600);
        let keys: Vec<_> = (0..256)
            .map(|i| PoolKey::new(ServerId::new("db", 5432), format!("tenant{i}"), "app"))
            .collect();
        for key in &keys {
            pool.acquire(key, deadline).await.unwrap().release_clean();
        }
        for key in keys
            .iter()
            .cycle()
            .take(usize::try_from(iterations).unwrap())
        {
            let (guard, socket) = pool.lease(key, || deadline).await.unwrap();
            guard.recycle(std::hint::black_box(socket.unwrap()));
        }
    });
}

fn main() {
    let mut args = std::env::args().skip(1);
    let name = args.next().unwrap_or_default();
    let iterations: u64 = args.next().unwrap_or_default().parse().unwrap_or(0);

    match name.as_str() {
        "acquire_and_release" => acquire_and_release(iterations),
        "saturated" => saturated(iterations),
        "quota_handoff" => quota_handoff(iterations),
        "many_tenants" => many_tenants(iterations),
        "bind_one" => bind_lookup(iterations, 1),
        "bind_many" => bind_lookup(iterations, 64),
        "reparse_unnamed" => reparse_unnamed(iterations),
        "adaptive_hit" => adaptive_hit(iterations),
        "rotate_8" => rotate(iterations, 8),
        "rotate_64" => rotate(iterations, 64),
        "fresh_idle_scan" => fresh_idle_scan(iterations),
        _ => print_names(),
    }
}

fn print_names() {
    #[allow(clippy::print_stdout)]
    {
        println!("acquire_and_release");
        println!("saturated");
        println!("quota_handoff");
        println!("many_tenants");
        println!("bind_one");
        println!("bind_many");
        println!("reparse_unnamed");
        println!("adaptive_hit");
        println!("rotate_8");
        println!("rotate_64");
        println!("fresh_idle_scan");
    }
}
