//! Rotating idle clients in a hot tenant, with and without a cold tail.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use pgprox_app::{Sessions, Shutdown};
use pgprox_core::admin::ClientState;
use pgprox_core::ids::{ConnId, NodeId, TenantId};

fn rotate(iterations: u64, cold: u64, tenants: u64) {
    let sessions = Sessions::new();
    let node = NodeId::new(1);
    let mut now = Instant::now();
    let held: Vec<_> = (1..=cold + 100)
        .map(|id| {
            sessions.register(
                ConnId::new(node, id),
                TenantId::new(format!("bench-{}", id % tenants)),
                node,
                now,
                60,
                Shutdown::new(),
                Arc::new(AtomicBool::new(false)),
            )
        })
        .collect();
    for i in 0..iterations {
        let conn = ConnId::new(node, cold + 1 + i % 100);
        now += Duration::from_micros(1);
        if tenants > 1 {
            sessions.set_state(conn, ClientState::Waiting, now);
        }
        sessions.set_state(conn, ClientState::Active, now);
        sessions.set_state(conn, ClientState::Idle, now);
    }
    std::hint::black_box(held);
}

#[allow(clippy::print_stdout)]
fn main() {
    let mut args = std::env::args().skip(1);
    let name = args.next().unwrap_or_default();
    let iterations = args.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    match name.as_str() {
        "idle_cycle" => rotate(iterations, 0, 1),
        "idle_cycle_large" => rotate(iterations, 10_000, 1),
        "waiting_tenants" => rotate(iterations, 10_000, 256),
        _ => println!("idle_cycle\nidle_cycle_large\nwaiting_tenants"),
    }
}
