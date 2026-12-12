//! Instruction count for the route decision.
//!
//! See `crates/pgprox-proto/benches/hot_paths.rs` for why this is a plain
//! binary rather than a benchmark harness.

#![allow(missing_docs, clippy::unwrap_used)]

use std::time::Instant;

use pgprox_core::ids::Lsn;
use pgprox_route::replica::{ReplicaConfig, Replicas};
use pgprox_route::router::{Routed, SessionRouter};

fn replicas(now: Instant, count: usize, max_lag: Option<u64>) -> Replicas {
    let mut replicas = Replicas::new(
        count,
        ReplicaConfig {
            max_lag,
            ..ReplicaConfig::default()
        },
    );
    replicas.observe_primary(Some((Lsn::new(0x1600_0010), now)));
    for index in 0..count {
        replicas.observe(index, Lsn::new(0x1600_0000), true, now);
    }
    replicas
}

/// Routes one statement, repeatedly, on a warmed session.
///
/// Warmed because the session's replica-states buffer grows on the first call
/// and never again.
fn route(sql: &str, iterations: u64, count: usize, max_lag: Option<u64>) {
    let now = Instant::now();
    let replicas = replicas(now, count, max_lag);
    let mut router = SessionRouter::new();
    router.route(sql, false, &replicas, now);
    router.end_transaction();

    for _ in 0..iterations {
        std::hint::black_box(matches!(
            router.route(std::hint::black_box(sql), false, &replicas, now),
            Routed::To(_)
        ));
        router.end_transaction();
    }
}

/// Classifies one statement and keeps its facts, as the relay does for every
/// statement it forwards: the tokenizer's whole pass, nothing else.
fn scan(sql: &str, iterations: u64) {
    for _ in 0..iterations {
        std::hint::black_box(pgprox_route::classify::scan(std::hint::black_box(sql)));
    }
}

/// Lexes one statement and nothing else.
fn lex(sql: &str, iterations: u64) {
    for _ in 0..iterations {
        std::hint::black_box(pgprox_core::sql::Lexer::new(std::hint::black_box(sql)).count());
    }
}

/// What an ORM sends: every identifier quoted, placeholders for values.
const ORM_SELECT: &str = r#"SELECT "users"."id", "users"."email", "users"."created_at" FROM "users" WHERE "users"."tenant_id" = $1 AND "users"."deleted_at" IS NULL ORDER BY "users"."created_at" DESC LIMIT $2"#;
const ORM_INSERT: &str = r#"INSERT INTO "events" ("id", "tenant_id", "kind", "payload", "created_at") VALUES ($1, $2, $3, $4, $5) RETURNING "id""#;
/// A tagging comment of the kind sqlcommenter and Rails' marginalia prepend,
/// and string literals.
const COMMENTED: &str = "/* app=web,controller=orders,action=show */ SELECT o.id, o.total, o.status FROM orders o WHERE o.status = 'shipped' AND o.created_at > now() - interval '7 days' ORDER BY o.created_at DESC";

/// A driver that interpolates values instead of binding them, with a JSON
/// document in a string literal.
const LITERAL_INSERT: &str = r#"INSERT INTO audit_log (tenant_id, actor, payload) VALUES (42, 'svc-billing', '{"event":"invoice.paid","invoice_id":"in_1PqR8sT2uV3wX4yZ","amount_cents":129900,"currency":"usd","customer":{"id":"cus_9a8b7c6d","email":"ops@example.com"},"lines":[{"sku":"plan-pro","qty":3},{"sku":"seat","qty":12}]}')"#;

const POINT_SELECT: &str = "SELECT abalance FROM pgbench_accounts WHERE aid = 1";
const UPDATE: &str = "UPDATE pgbench_accounts SET abalance = abalance + 1 WHERE aid = 1";

fn main() {
    let mut args = std::env::args().skip(1);
    let name = args.next().unwrap_or_default();
    let iterations: u64 = args.next().unwrap_or_default().parse().unwrap_or(0);

    match name.as_str() {
        "route_point_select" => route(POINT_SELECT, iterations, 2, None),
        "route_update" => route(UPDATE, iterations, 2, None),
        "route_update_64_replicas" => route(UPDATE, iterations, 64, Some(64)),
        "route_begin" => route("BEGIN", iterations, 2, None),
        "scan_point_select" => scan(POINT_SELECT, iterations),
        "scan_orm_select" => scan(ORM_SELECT, iterations),
        "scan_orm_insert" => scan(ORM_INSERT, iterations),
        "scan_commented" => scan(COMMENTED, iterations),
        "scan_literal_insert" => scan(LITERAL_INSERT, iterations),
        "lex_point_select" => lex(POINT_SELECT, iterations),
        "lex_orm_select" => lex(ORM_SELECT, iterations),
        "lex_orm_insert" => lex(ORM_INSERT, iterations),
        "lex_commented" => lex(COMMENTED, iterations),
        _ => print_names(),
    }
}

fn print_names() {
    #[allow(clippy::print_stdout)]
    {
        println!("route_point_select");
        println!("route_update");
        println!("route_update_64_replicas");
        println!("route_begin");
        println!("scan_point_select");
        println!("scan_orm_select");
        println!("scan_orm_insert");
        println!("scan_commented");
        println!("scan_literal_insert");
        println!("lex_point_select");
        println!("lex_orm_select");
        println!("lex_orm_insert");
        println!("lex_commented");
    }
}
