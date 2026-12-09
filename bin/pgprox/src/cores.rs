//! SPIKE: serve clients thread-per-core instead of on the shared runtime.
//!
//! Off unless `PGPROX_CORES` is set. Then the client listener is replaced by
//! one `SO_REUSEPORT` listener per core, each core gets its own pool shard
//! holding `1/N` of the per-pool size, and a client and its upstream
//! connections are driven by one thread for their whole life. Everything else
//! (admin, gossip, config reload, ticks, the sidecar client) stays on the
//! multi-threaded runtime it was on.
//!
//! `PGPROX_RUNTIME` picks what each core runs:
//!
//! - `tokio` (the default): a current-thread tokio runtime per core. The
//!   session code is unchanged.
//! - `own`: [`crate::rt`], an epoll loop written for this spike, with tokio
//!   kept only for timers.

#![allow(missing_docs, clippy::missing_panics_doc, clippy::expect_used)]

use std::sync::Arc;

use crate::serve::{Context, Gate, serve_socket};
use crate::wiring::App;

/// Which runtime each core runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Tokio,
    Own,
}

/// How many cores to serve on, if the spike is turned on.
#[must_use]
pub fn from_env() -> Option<(usize, Flavor)> {
    let cores = std::env::var("PGPROX_CORES").ok()?.parse::<usize>().ok()?;
    let flavor = match std::env::var("PGPROX_RUNTIME").as_deref() {
        Ok("own") => Flavor::Own,
        _ => Flavor::Tokio,
    };
    Some((cores.max(1), flavor))
}

/// Starts `cores` serving threads on `listener`'s address. They run until the
/// process exits.
pub fn start(
    (cores, flavor): (usize, Flavor),
    listener: tokio::net::TcpListener,
    app: &App,
    context: &Arc<Context>,
    gate: &Arc<Gate>,
) -> std::io::Result<()> {
    let addr = listener.local_addr()?;
    drop(listener);
    tracing::info!(cores, ?flavor, %addr, "SPIKE: serving thread-per-core");
    for core in 0..cores {
        let std_listener = crate::rt::reuseport_listener(addr)?;
        let shard = Arc::new(Context {
            pool: crate::wiring::shard_pool(
                &app.connector,
                &app.deps.clock,
                &app.config,
                u32::try_from(cores).unwrap_or(1),
            ),
            ..Context::clone(context)
        });
        let gate = Arc::clone(gate);
        std::thread::Builder::new()
            .name(format!("pgprox-core-{core}"))
            .spawn(move || match flavor {
                Flavor::Tokio => {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("a current-thread runtime");
                    rt.block_on(async move {
                        std_listener.set_nonblocking(true).expect("non-blocking");
                        let listener = tokio::net::TcpListener::from_std(std_listener)
                            .expect("a tokio listener");
                        let _ = crate::serve::accept_loop(listener, shard, gate).await;
                    });
                }
                Flavor::Own => {
                    let timers = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                        .expect("a timer runtime");
                    crate::rt::run(&timers, async move {
                        let listener =
                            crate::rt::RtListener::from_std(std_listener).expect("registered");
                        loop {
                            match listener.accept().await {
                                Ok(socket) => {
                                    let context = Arc::clone(&shard);
                                    let gate = Arc::clone(&gate);
                                    crate::rt::spawn(serve_socket(socket, context, gate));
                                }
                                Err(error) => tracing::warn!(%error, "accept failed"),
                            }
                        }
                    });
                }
            })?;
    }
    Ok(())
}
