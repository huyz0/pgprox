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

fn main() {
    let mut args = std::env::args().skip(1);
    let name = args.next().unwrap_or_default();
    let iterations: u64 = args.next().unwrap_or_default().parse().unwrap_or(0);

    match name.as_str() {
        "acquire_and_release" => acquire_and_release(iterations),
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
        println!("reparse_unnamed");
        println!("adaptive_hit");
        println!("rotate_8");
        println!("rotate_64");
        println!("fresh_idle_scan");
    }
}
