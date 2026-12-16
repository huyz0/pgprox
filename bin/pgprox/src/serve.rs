//! Serving one client, and accepting the next.
//!
//! Everything above this file decides things. This one does them: it accepts a
//! socket, runs the handshake, holds the session's place in the registry, and
//! moves frames between the client and whichever upstream connection the pool
//! lends it.
//!
//! # The connection ceiling is refused politely
//!
//! A node at its limit answers with an `ErrorResponse` carrying SQLSTATE
//! 53300 rather than dropping the socket. A dropped socket looks like a
//! network fault to every driver, and sends the operator to the wrong place.
//!
//! # Where the upstream connection lives
//!
//! With the session, for as long as it holds the guard. It is taken out of the
//! pool on acquire and given back on release, because the relay awaits on it
//! and the pool's lock cannot be held across an await. See
//! `LivePool::lease`.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use pgprox_core::admin::ClientState;
use pgprox_core::auth::{CredentialResolver, Grant};
use pgprox_core::clock::Clock;
use pgprox_core::error::ClientError;
use pgprox_core::ids::{ConnId, NodeId, ServerId};
use pgprox_proto::backend::{self, BackendMessage, TxStatus};
use pgprox_proto::encode;
use pgprox_proto::frame::{DEFAULT_MAX_FRAME, Frame};
use pgprox_route::replica::Replicas;
use pgprox_route::router::Routed;
use pgprox_session::cancel::Registry;
use pgprox_session::connect::{Upstream as _, Upstreamed};
use pgprox_session::probe::ParameterCache;
use pgprox_session::relay::{ClientAction, Relay};
use pgprox_session::sequence::{Facts, Held};
use pgprox_session::shell::{
    Handoff, ShellError, Wire, accept, authenticate_scram, authenticate_token, negotiate,
};
use pgprox_session::state::{Credential, Handshake, HandshakeConfig};
use pgprox_session::{TokenAuth, connect::PgConnector};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::dial::TcpUpstream;
use crate::sessions::Sessions;

type UpstreamGuard = pgprox_pool::live::Lease<Box<Upstreamed<crate::dial::Stream>>>;
use crate::wiring::NodePool;

/// How many clients a node will serve at once.
///
/// A counter with a guard rather than a semaphore, because refusing has to
/// happen after the handshake has told the client why, and a permit held
/// across that would count a connection that is being turned away.
#[derive(Debug)]
pub struct Gate {
    live: AtomicU32,
    /// The ceiling, which a configuration reload can move.
    ///
    /// Atomic rather than fixed, because an operator raising it in the
    /// `ConfigMap` is usually doing so while the node is refusing
    /// connections, and a value read once at startup would need the restart
    /// they are trying to avoid.
    ceiling: AtomicU32,
}

/// A client's place under the ceiling, released on drop.
///
/// Holds an `Arc` rather than a borrow, because a session runs on its own task
/// and a borrowed place could not travel there.
#[derive(Debug)]
pub struct Admitted(Arc<Gate>);

impl Drop for Admitted {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Gate {
    /// A gate admitting `ceiling` clients at once.
    #[must_use]
    pub const fn new(ceiling: u32) -> Self {
        Self {
            live: AtomicU32::new(0),
            ceiling: AtomicU32::new(ceiling),
        }
    }

    /// The ceiling in force.
    #[must_use]
    pub fn ceiling(&self) -> u32 {
        self.ceiling.load(Ordering::SeqCst)
    }

    /// Moves the ceiling.
    ///
    /// Lowering it refuses the next client rather than closing an established
    /// one: a limit is about what a node takes on, and taking connections away
    /// from clients that already have them is a drain, which is a different
    /// thing with its own sequence.
    pub fn set_ceiling(&self, ceiling: u32) {
        self.ceiling.store(ceiling, Ordering::SeqCst);
    }

    /// How many clients are being served.
    #[must_use]
    pub fn live(&self) -> u32 {
        self.live.load(Ordering::SeqCst)
    }

    /// Admits a client, or refuses because the node is full.
    pub fn admit(self: &Arc<Self>) -> Option<Admitted> {
        let ceiling = self.ceiling();
        // Deprecated from 1.100; `try_update` is unstable on the 1.94 MSRV.
        // See `pgprox-core`'s `buf.rs`. `M101.0`.
        #[allow(deprecated)]
        self.live
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |live| {
                (live < ceiling).then_some(live + 1)
            })
            .ok()
            .map(|_| Admitted(Arc::clone(self)))
    }
}

/// Everything one session needs that outlives it.
#[derive(Clone)]
pub struct Context {
    pub(crate) shadow: Option<Arc<crate::shadow::Manager>>,
    /// This node.
    pub node: NodeId,
    /// Time.
    pub clock: Arc<dyn Clock>,
    /// How the handshake behaves.
    pub handshake: HandshakeConfig,
    /// Who resolves tokens.
    pub resolver: Arc<dyn CredentialResolver>,
    /// Where upstream connections come from.
    pub connector: Arc<PgConnector<TcpUpstream>>,
    /// A cancel sends only `CancelRequest` and must reach a full server.
    pub(crate) cancel_upstream: TcpUpstream,
    /// Where statements went, for the metric that answers what share of them
    /// a replica served.
    pub routes: Arc<crate::routes::RouteCounts>,
    /// Answers the recorder gave up on for exceeding the per-answer cap.
    ///
    /// Beside `routes` and for the same reason: a count belongs where the
    /// decision is made. The store never sees these, so it cannot report them.
    /// `M25.1`.
    pub recordings: Arc<crate::recording::Recordings>,
    /// Where every connection's read and write buffers come from.
    ///
    /// Shared with the connector, so client and upstream connections draw on
    /// one bound. A connection borrows when its socket has something to say
    /// and gives back when it is quiet, which is what makes an idle connection
    /// cost a socket rather than 32 KiB.
    pub slab: Arc<pgprox_core::buf::BufferSlab>,
    /// The pool they are held in.
    pub pool: Arc<NodePool>,
    /// What a client is told about the server before it has one.
    pub parameters: Arc<ParameterCache>,
    /// Who is being served.
    pub sessions: Arc<Sessions>,
    /// Which queries can be cancelled.
    pub cancels: Arc<Registry>,
    /// How long a client waits for an upstream connection.
    pub acquire_timeout: Duration,
    /// How long a client has to finish authenticating.
    ///
    /// From the moment its socket is accepted to the moment it is told it is
    /// in. A connection that has said nothing costs a slot under the ceiling,
    /// so without this a node is taken out of service by opening sockets and
    /// sending nothing: no credentials, no traffic, no way to tell it from a
    /// slow network.
    pub login_timeout: Duration,
    /// How long an authenticated client may sit idle, between transactions,
    /// before it is closed.
    ///
    /// `None` is off, and is the default: a connection pool sitting on a
    /// deliberately idle connection is a normal, common shape and this must
    /// not close it out from under an operator who never asked for the
    /// behaviour. Distinct from `pgprox_pool::reap::ReapConfig`'s idle
    /// timeout, which reaps upstream connections this node holds against a
    /// database; this is about a client's own connection to the proxy. See
    /// `docs/configuration.md#client_idle_timeout` and ADR 0030.
    pub client_idle_timeout: Option<Duration>,
    /// Whether a lone autocommit statement refused with `25006` is replayed
    /// on the primary that replaces the one that refused it. `M111.8`.
    pub replay_refused: bool,
    /// Repetitions before preparing an unnamed read. Zero disables promotion.
    pub unnamed_prepare_threshold: u8,
    /// Independent per-backend plan budget. Zero disables promotion.
    pub unnamed_plan_slots: u8,
    /// Where to find out where the other nodes are, for a cancel this node
    /// does not own.
    ///
    /// The source rather than a table taken at startup. A cancel arrives on
    /// whichever pod the client's second connection reached, so a node that
    /// held a stale table would drop cancels for every node that joined after
    /// it did, and cancelling a query would work one time in N. `M19.3`.
    pub peers: Arc<dyn pgprox_core::cluster::PeerSource>,
    /// The replica sets this node is watching, one per primary.
    pub replicas: Arc<crate::replicas::ReplicaSets>,
    /// The primaries this node is watching for their own demotion.
    pub primaries: Arc<crate::primary_watch::PrimaryWatches>,
    /// Fired when the node has begun draining.
    ///
    /// A session between transactions closes on it. One inside a transaction
    /// does not: finishing what it holds is the whole point of a drain, and
    /// the grace timer behind [`Context::closing`] is what bounds it.
    pub draining: crate::run::Shutdown,
    /// Fired when the drain's grace has run out.
    ///
    /// Whatever is still connected is closed, mid-transaction or not.
    pub closing: crate::run::Shutdown,
    /// The static users this node accepts, if any.
    ///
    /// `None` is a node with none, which refuses a SCRAM client with the same
    /// message a bad token gets: telling a caller that static users exist here
    /// but they are not one is an oracle.
    pub statics: Option<Arc<crate::admin::StaticAdmin>>,
    /// What the static-user surface reads.
    pub observatory: Arc<dyn pgprox_core::admin::Observatory>,
    /// How a client's connection is upgraded, when the node has certificates.
    ///
    /// `None` is a node with none, which answers `N` to an `SSLRequest` and
    /// serves in the clear. The handshake config is what decides whether that
    /// is allowed; this is only the means.
    pub tls: Option<tokio_rustls::TlsAcceptor>,
    /// The query cache.
    ///
    /// A running node always has one and it serves nobody until a document
    /// names a tenant, which is what ADR 0021 makes the default: the cache
    /// promises bounded staleness and a tenant has to ask for it. Being off is
    /// a property of the store rather than of this field, so an operator can
    /// turn it on without a restart.
    ///
    /// Still an `Option`, because a test that is not about the cache should
    /// not have to build one, and because the type here is the trait rather
    /// than the store: nothing on this path knows which implementation it has.
    pub cache: Option<Arc<dyn pgprox_core::cache::QueryCache>>,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

/// Runs one client to completion.
///
/// # Errors
///
/// Fails when the client disconnects, misbehaves, or is refused. Every case
/// has already been reported to the client where the protocol allows it.
pub async fn session<S>(stream: S, context: &Context, admitted: Admitted) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    session_from(stream, context, admitted, CLIENT_ADDR_UNAVAILABLE).await
}

const CLIENT_ADDR_UNAVAILABLE: std::net::IpAddr =
    std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);

#[derive(Clone, Copy)]
struct Login {
    deadline: tokio::time::Instant,
    client_addr: std::net::IpAddr,
}

async fn session_from<S>(
    stream: S,
    context: &Context,
    admitted: Admitted,
    client_addr: std::net::IpAddr,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // One deadline for the whole handshake rather than one per read: a client
    // sending a byte a second would pass every per-read timeout and still hold
    // its slot for as long as it liked.
    //
    // It covers the steps the client owes this proxy, and stops at the last of
    // them. What the proxy then does on the client's behalf, which is resolve
    // a grant, fetch server parameters and take a connection from a pool, is
    // this node's own latency: a client made to wait by us is refused with a
    // message it can read, or served late, and never dropped in silence.
    let deadline = tokio::time::Instant::now() + context.login_timeout;
    let mut wire = Wire::new(stream, Arc::clone(&context.slab));
    let mut handshake = Box::new(Handshake::new(context.handshake.clone()));
    handshake.allow_replication(
        context
            .shadow
            .as_ref()
            .is_some_and(|manager| manager.live_replication()),
    );

    match until(deadline, Box::pin(negotiate(&mut wire, &mut handshake))).await? {
        Handoff::Upgrade => {
            let Some(acceptor) = context.tls.clone() else {
                // The state machine only answers `S` when it has been told TLS
                // is available, so reaching this means the listener said yes
                // and the node has no certificate. A refusal rather than a
                // silent downgrade: the client asked for TLS.
                return Err(wire
                    .refuse(ClientError::ProtocolViolation("TLS is not available"))
                    .await);
            };

            // The leftover bytes travel with the stream, and there must not be
            // any: a client that sent its ClientHello before reading our `S`
            // would have them buffered here, and handing rustls a stream
            // missing its first bytes fails in a way that reads as a cipher
            // mismatch. See the hazard note in this crate's AGENTS.md.
            let (io, pending) = wire.into_parts();
            if !pending.is_empty() {
                return Err(ShellError::Disconnected);
            }

            // Boxed: rustls' handshake state is over a kilobyte and it is
            // finished with by the time the first query arrives.
            let upgraded = until(
                deadline,
                Box::pin(async {
                    acceptor
                        .accept(io)
                        .await
                        .map_err(|_| ShellError::Disconnected)
                }),
            )
            .await?;

            // What this client actually negotiated. The server is the only
            // side that knows it for every client: some drivers will tell you
            // their cipher and some will not, and "which suite did that driver
            // use" is a question a FIPS deployment has to be able to answer
            // about all of them. Debug rather than info because it is one line
            // per connection, and a node holding a hundred thousand of them
            // must not be logging a hundred thousand lines to say so.
            //
            // Both fields are unwrapped rather than logged as options: a
            // handshake that got this far has agreed on both, and
            // `cipher="Some(TLS13_AES_256_GCM_SHA384)"` is a value every
            // reader of this line then has to strip.
            {
                let (_, session) = upgraded.get_ref();
                if let (Some(protocol), Some(suite)) = (
                    session.protocol_version(),
                    session.negotiated_cipher_suite(),
                ) {
                    tracing::debug!(
                        protocol = ?protocol,
                        cipher = ?suite.suite(),
                        "tls handshake"
                    );
                }
            }

            let mut wire = Wire::new(upgraded, Arc::clone(&context.slab));

            // The same handshake, which is what makes "TLS was accepted"
            // survive the change of stream type.
            match until(deadline, Box::pin(negotiate(&mut wire, &mut handshake))).await? {
                Handoff::Cancel(conn) => cancel(conn, context).await,
                Handoff::Upgrade => Err(wire
                    .refuse(ClientError::ProtocolViolation("TLS was already negotiated"))
                    .await),
                Handoff::Ask(credential) => {
                    serve_client(
                        &mut wire,
                        handshake,
                        credential,
                        context,
                        admitted,
                        Login {
                            deadline,
                            client_addr,
                        },
                    )
                    .await
                }
            }
        }
        Handoff::Cancel(conn) => cancel(conn, context).await,
        Handoff::Ask(credential) => {
            serve_client(
                &mut wire,
                handshake,
                credential,
                context,
                admitted,
                Login {
                    deadline,
                    client_addr,
                },
            )
            .await
        }
    }
}

/// Runs a step of the handshake, or gives up on the client.
///
/// Nothing is sent back on a timeout. A client that has not finished
/// authenticating has not been told what this server is, and an error frame
/// would be read by whatever is on the other end as an answer to a question it
/// did not ask.
async fn until<F, T>(deadline: tokio::time::Instant, step: F) -> Result<T, ShellError>
where
    F: std::future::Future<Output = Result<T, ShellError>>,
{
    tokio::time::timeout_at(deadline, step)
        .await
        .unwrap_or(Err(ShellError::Disconnected))
}

/// What a static user is told about the server it reached.
///
/// The proxy itself, rather than a database: this connection has no upstream,
/// and a `server_version` copied from one would name a server this session
/// cannot reach. The version is what a driver checks before deciding which
/// syntax to use, and every statement here is `SHOW`.
fn proxy_parameters() -> Vec<(String, String)> {
    vec![
        ("server_version".to_owned(), "17.0 (pgprox)".to_owned()),
        ("server_encoding".to_owned(), "UTF8".to_owned()),
        ("client_encoding".to_owned(), "UTF8".to_owned()),
        ("DateStyle".to_owned(), "ISO, MDY".to_owned()),
    ]
}

/// What authentication produced, and all a serving session needs from it.
///
/// The point of this type is what it does *not* carry: the state machine, the
/// SCRAM exchange, the sidecar call and the parameter fetch that got here are
/// all dropped by the time one of these exists. A future is the union of
/// everything alive across its awaits, so a startup that returns rather than
/// falling through into the serving loop is a connection that stops paying for
/// its own beginning.
///
/// The grant is boxed because it is 224 bytes and only one arm uses it.
#[derive(Debug)]
enum Ready {
    Replication(Box<LiveReplication>),
    /// A tenant's session, which will reach a database.
    Tenant {
        /// Where that database is and what it allows.
        grant: Box<Grant>,
        /// The cancel key issued for it.
        conn: ConnId,
        /// The topology generation in force when authentication began.
        grant_epoch: u64,
        /// The runtime settings the client packed into its `options` startup
        /// parameter, in the order it sent them.
        ///
        /// Carried this far because they belong to the session rather than to
        /// the handshake, and the session is built after it. `M20.2`.
        ///
        /// A boxed slice rather than a `Vec`, and moved into the relay rather
        /// than borrowed by it, for the reason `grant` beside it is boxed: this
        /// value is read once, before the first frame, and every byte it
        /// occupies is occupied for the life of the connection.
        /// `one_session_costs_less_than_the_slab_buffer_it_no_longer_holds` had
        /// 72 bytes of headroom when this was written.
        settings: Box<[(String, String)]>,
    },
    /// A static user on the `SHOW` surface, which reaches no database at all.
    Admin,
}

/// Everything after the handshake has settled, whatever the stream turned out
/// to be.
///
/// Split from [`session`] so the plaintext and TLS paths are the same code
/// rather than the same code twice. Generic, so both instantiations are
/// compiled and neither can rot.
async fn serve_client<S>(
    wire: &mut Wire<S>,
    mut handshake: Box<Handshake>,
    credential: Credential,
    context: &Context,
    admitted: Admitted,
    login: Login,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Boxed, and this is the point of the split. Starting up costs a couple of
    // kilobytes of state, and without the box that state sits in this future
    // for as long as the connection lives: at a hundred thousand connections,
    // hundreds of megabytes of work that finished in the first milliseconds.
    let ready = Box::pin(authenticate(
        wire,
        &mut handshake,
        credential,
        context,
        login,
    ))
    .await?;

    match ready {
        Ready::Replication(replication) => {
            drop(handshake);
            let result = Box::pin(replication.relay(wire, context)).await;
            drop(admitted);
            result
        }
        Ready::Admin => {
            drop(handshake);
            drop(admitted);
            Box::pin(crate::admin::serve(
                wire,
                &context.observatory,
                Some(context),
            ))
            .await
        }
        Ready::Tenant {
            grant,
            conn,
            settings,
            grant_epoch,
        } => {
            let shadow = context
                .shadow
                .as_ref()
                .filter(|manager| manager.enabled())
                .and_then(|manager| {
                    use pgprox_session::cancel::Entropy;
                    manager.attach(
                        &grant,
                        handshake.startup()?,
                        crate::entropy::SystemEntropy.next()?,
                        wire.peek_buffered(),
                    )
                });
            drop(handshake);
            if let Some(shadow) = shadow {
                let result = Box::pin(relay_shadow(
                    wire,
                    context,
                    &grant,
                    conn,
                    grant_epoch,
                    settings,
                    shadow,
                ))
                .await;
                drop(admitted);
                return result;
            }
            let shed = crate::run::Shutdown::new();
            let _registered = register_tenant(context, &grant, conn, grant_epoch, &shed);
            let outcome = relay(wire, context, &grant, conn, &shed, settings).await;
            drop(admitted);
            outcome
        }
    }
}

fn register_tenant(
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    grant_epoch: u64,
    shed: &crate::run::Shutdown,
) -> crate::sessions::Registration {
    // The signal a shed decision or an idle timeout fires. Registered
    // with the session rather than held by it, because both decisions
    // are the node's and the session is a task on a socket.
    //
    // The flag that would say which of the two is created here and
    // handed to the registry, never to `relay` itself: nothing in the
    // loop below reads it directly, only `Sessions::was_idle_timeout`
    // does, through `conn`, which the loop already carries. Passing
    // it into `relay` too would hold it live across every await in
    // that loop for a value nothing there uses, which is exactly the
    // cost `M74.0` measured and removed. See ADR 0030.
    let registered = context.sessions.register(
        conn,
        grant.tenant.clone(),
        context.node,
        context.clock.now(),
        // The tenant's own allowance where the grant states one. A
        // grant that does not is a tenant with no per-tenant cap, and
        // the shed decision reads a zero budget as "no headroom
        // anywhere", which refuses rather than moves. Refusing is the
        // direction that costs nobody a reconnect.
        grant.pool.max_upstream.unwrap_or(0),
        shed.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    if grant_epoch != 0 {
        context.sessions.record_grant_epoch(conn, grant_epoch);
    }
    registered
}

async fn relay_shadow<S>(
    wire: &mut Wire<S>,
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    grant_epoch: u64,
    settings: Box<[(String, String)]>,
    shadow: Box<crate::shadow::Attach>,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let shed = crate::run::Shutdown::new();
    let _registered = register_tenant(context, grant, conn, grant_epoch, &shed);
    let mut mirrored = wire.lend(|io| shadow.wire(io));
    relay(&mut mirrored, context, grant, conn, &shed, settings).await
}

/// Authenticates the client and tells it it is in.
///
/// Returns [`Ready`] rather than carrying on into the serving loop, so that
/// everything this needed is dropped before the connection settles.
async fn authenticate<S>(
    wire: &mut Wire<S>,
    handshake: &mut Handshake,
    credential: Credential,
    context: &Context,
    login: Login,
) -> Result<Ready, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // The admin arm returns rather than yielding: a static user reaches no
    // database, so it has no connection to set anything on and no settings to
    // carry.
    let Login {
        deadline,
        client_addr,
    } = login;
    let (grant, settings, grant_epoch) = match credential {
        Credential::Scram => {
            // A static user never reaches a database: it authenticates against
            // this node and gets the `SHOW` surface. An operator credential
            // that could reach a tenant's data would be a way around the whole
            // token path.
            let Some(statics) = context.statics.clone() else {
                return Err(wire.refuse(crate::admin::not_configured()).await);
            };
            let startup = handshake.startup().ok_or(ShellError::Disconnected)?.clone();
            let mut scram = pgprox_session::auth::ScramAuth::new(
                statics,
                pgprox_session::auth::ScramConfig {
                    mock_salt: crate::admin::MOCK_SALT.to_owned(),
                    mock_iterations: crate::admin::ITERATIONS,
                },
                startup.user.clone(),
                // Generated here because entropy is I/O, and the crate that
                // owns the exchange holds none. See its AGENTS.md.
                pgprox_auth::scram::generate_nonce(),
            );
            until(deadline, Box::pin(authenticate_scram(wire, &mut scram))).await?;

            // The exchange ends at SASLFinal, and a client is still waiting to
            // be told it is in: `accept` is what sends AuthenticationOk, the
            // parameters and the first ReadyForQuery. Without it psql hangs
            // after a successful authentication, which is the worst possible
            // shape for a bug in an admin path.
            let Some(conn) = context.cancels.issue() else {
                return Err(wire
                    .refuse(ClientError::Internal("no entropy for a cancel key"))
                    .await);
            };
            accept(wire, conn, &proxy_parameters()).await?;
            return Ok(Ready::Admin);
        }
        Credential::RoleScram => {
            let startup = handshake.startup().ok_or(ShellError::Disconnected)?.clone();
            // Kept for the same reason the token arm keeps them.
            let settings: Box<[(String, String)]> = startup.settings.clone().into();
            let grant = until(
                deadline,
                Box::pin(authenticate_role(wire, &startup, context)),
            )
            .await?;
            (grant, settings, 0)
        }
        Credential::Jwt => {
            let startup = handshake.startup().ok_or(ShellError::Disconnected)?.clone();
            // Kept before the token exchange consumes it. These are the
            // client's own runtime settings, and until `M20.2` this was the
            // last place they existed.
            // Already in the order they apply: `StartupInfo::settings` puts the
            // plain parameters first and the ones from `options` after them, so
            // replaying in order is what makes `options` win. `M20.7`.
            let settings: Box<[(String, String)]> = startup.settings.clone().into();
            let mut auth = TokenAuth::new(&startup, client_addr);
            let grant_epoch = context.primaries.generation();
            let grant = until(
                deadline,
                Box::pin(authenticate_token(
                    wire,
                    &mut auth,
                    context.resolver.as_ref(),
                    std::time::SystemTime::now(),
                )),
            )
            .await?;
            (grant, settings, grant_epoch)
        }
    };

    if let Some(mode) = handshake.replication() {
        return Box::pin(LiveReplication::open(
            wire,
            context,
            &grant,
            mode,
            grant_epoch,
        ))
        .await;
    }

    // Replicas the resolver left to discovery are filled in before anything
    // learns or watches them. ADR 0043.
    let mut grant = grant;
    context.replicas.discover(&mut grant);

    // The grant is what says where this tenant's database is, so the connector
    // learns it here: it is the only moment the credentials exist.
    context.connector.learn(&grant.primary);
    for replica in &grant.replicas {
        context.connector.learn(replica);
    }

    // Told to the client, not merely returned. `ShellError::Refused` says of
    // itself that the client was told why before the socket closed, and three
    // places built one without writing anything: a client whose grant resolved
    // and whose backend then could not be reached had its socket end in
    // silence, which every driver reports as a network fault rather than as
    // the upstream problem it is.
    let parameters = match Box::pin(login_parameters(context, &grant, grant_epoch)).await {
        Ok(parameters) => parameters,
        Err(error) => return Err(wire.refuse(error).await),
    };

    // Refused rather than issued from a fallback: a cancel key is a bearer
    // token, and one drawn from anything predictable lets a tenant cancel its
    // neighbour's queries.
    let Some(conn) = context.cancels.issue() else {
        return Err(wire
            .refuse(ClientError::Internal("no entropy for a cancel key"))
            .await);
    };
    // Deliberately not under the login deadline. That deadline is for what the
    // client owes this proxy: a connection that has said nothing must not hold
    // a slot forever. By this point the client has authenticated and it is the
    // proxy that is keeping it waiting, for a grant, for server parameters, or
    // behind a pool. Dropping it here closed the socket of a client that did
    // everything right, with no message, which every driver reports as a
    // network fault; at a thousand connections it happened to eight of them.
    accept(wire, conn, &parameters).await?;

    Ok(Ready::Tenant {
        grant: Box::new(grant),
        conn,
        settings,
        grant_epoch,
    })
}

struct LiveReplication {
    upstream: Upstreamed<crate::dial::Stream>,
    conn: ConnId,
    key: pgprox_core::ids::PoolKey,
    _slot: crate::shadow::Slot,
}

impl std::fmt::Debug for LiveReplication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveReplication").finish_non_exhaustive()
    }
}

impl LiveReplication {
    async fn open<S: AsyncRead + AsyncWrite + Unpin>(
        wire: &mut Wire<S>,
        context: &Context,
        grant: &Grant,
        mode: pgprox_session::state::ReplicationMode,
        grant_epoch: u64,
    ) -> Result<Ready, ShellError> {
        let Some(slot) = context
            .shadow
            .as_ref()
            .and_then(crate::shadow::Manager::reserve_replication)
        else {
            return Err(wire
                .refuse(ClientError::Unsupported(
                    "live replication capacity unavailable",
                ))
                .await);
        };
        let mut backend = grant.primary.clone();
        let mut binding = None;
        if let Some(local) = context.primaries.local()
            && let Some((server, epoch)) = context
                .primaries
                .local_move(&grant.primary.server, grant_epoch)
        {
            match refreshed_backend(context, grant, local, &server, epoch, grant_epoch).await {
                Ok(Some((current, id))) => {
                    backend = current;
                    binding = Some(id);
                }
                Ok(None) => return Err(wire.refuse(ClientError::UpstreamClosed).await),
                Err(error) => return Err(wire.refuse(error).await),
            }
        }
        let key = binding.map_or_else(
            || {
                context.connector.learn(&backend);
                backend.pool_key()
            },
            |id| context.connector.learn_binding(&backend, id),
        );
        let dial = tokio::time::timeout(
            context.acquire_timeout,
            context.connector.open_replication(&backend, mode),
        )
        .await;
        let upstream = match dial {
            Ok(Ok(upstream)) => upstream,
            Ok(Err(error)) => return Err(wire.refuse(why_upstream_failed(error)).await),
            Err(_) => return Err(wire.refuse(ClientError::UpstreamClosed).await),
        };
        let Some(conn) = context.cancels.issue() else {
            return Err(wire
                .refuse(ClientError::Internal("no entropy for a cancel key"))
                .await);
        };
        accept(wire, conn, &upstream.parameters).await?;
        Ok(Ready::Replication(Box::new(Self {
            upstream,
            conn,
            key,
            _slot: slot,
        })))
    }

    async fn relay<S: AsyncRead + AsyncWrite + Unpin>(
        self: Box<Self>,
        wire: &mut Wire<S>,
        context: &Context,
    ) -> Result<(), ShellError> {
        use tokio::io::AsyncWriteExt as _;
        let Self {
            upstream,
            conn,
            key,
            _slot,
        } = *self;
        if let Some(backend_key) = upstream.backend_key {
            context.cancels.hold(
                conn,
                pgprox_session::cancel::Cancellation {
                    server: key.server().clone(),
                    key,
                    backend_key,
                },
            );
        }
        let _cancel = ReplicationCancellation(&context.cancels, conn);
        let (client, client_pending) = wire.lend(|io| io).into_parts();
        let (mut upstream, upstream_pending) = upstream.wire.into_parts();
        tokio::select! {
            () = context.closing.waited() => Ok(()),
            result = async {
                upstream.write_all(&client_pending).await?;
                client.write_all(&upstream_pending).await?;
                tokio::io::copy_bidirectional(client, &mut upstream).await?;
                Ok::<(), std::io::Error>(())
            } => result.map_err(ShellError::from)
        }
    }
}

struct ReplicationCancellation<'a>(&'a Registry, ConnId);

impl Drop for ReplicationCancellation<'_> {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}

/// Fetch startup parameters from the same primary the session will borrow.
async fn login_parameters(
    context: &Context,
    grant: &Grant,
    grant_epoch: u64,
) -> Result<pgprox_session::probe::Parameters, ClientError> {
    if let Some(local) = context.primaries.local() {
        let mut renewed = false;
        while let Some((server, epoch)) = context
            .primaries
            .local_move(&grant.primary.server, grant_epoch)
        {
            let Some((backend, binding)) =
                refreshed_backend(context, grant, local, &server, epoch, grant_epoch).await?
            else {
                continue;
            };
            let key = pool_for_backend(context, &backend, Some(binding), true);
            let parameters = pooled_parameters(context, &key).await;
            if local_move_changed(context, grant, grant_epoch, Some((&server, epoch))) {
                continue;
            }
            if !renewed
                && parameters
                    .as_ref()
                    .is_err_and(pgprox_session::connect::password_rejected)
            {
                local.reject_binding(grant, epoch, binding);
                renewed = true;
                continue;
            }
            return parameters.map_err(why_upstream_failed);
        }
    }
    // The primary a transaction would borrow from: a followed promotion
    // keeps the grant, so a login after one must not wait on the old
    // server. ADR 0043.
    let backend = crate::replicas::backend_for(
        grant,
        pgprox_core::route::RouteTarget::Primary,
        &context.primaries,
    );
    let key = pool_for_backend(
        context,
        &backend,
        None,
        matches!(backend, std::borrow::Cow::Owned(_)),
    );
    pooled_parameters(context, &key)
        .await
        .map_err(why_upstream_failed)
}

/// The startup parameters of a database no client on this node has reached
/// yet, read from a connection borrowed through the pool. `M140.0`.
///
/// Borrowed rather than opened beside the pool, so a login waits in the same
/// queue and under the same deadline as the session's first transaction, and
/// counts as demand while it does. Opened beside it, a full server cap
/// refused the login with `53300` at once. And given back rather than closed:
/// the client that asked is about to send a query, and the connection it
/// would borrow for it is the one this just opened.
async fn pooled_parameters(
    context: &Context,
    key: &pgprox_core::ids::PoolKey,
) -> Result<pgprox_session::probe::Parameters, pgprox_core::pool::PoolError> {
    context
        .parameters
        .ensure_through(key.server(), key.database(), || async {
            let mut deadline = None;
            let on_miss =
                || *deadline.get_or_insert_with(|| context.clock.now() + context.acquire_timeout);
            let (guard, taken) = context.pool.lease(key, on_miss).await?;
            let Some(taken) = taken else {
                return Err(pgprox_core::pool::PoolError::ConnectFailed {
                    server: key.server().clone(),
                    reason: "the pool lent no connection to read parameters from".to_owned(),
                });
            };
            let parameters = taken.parameters.clone();
            guard.recycle(taken);
            Ok(parameters)
        })
        .await
}

/// Runs SCRAM for a tenant role, against the verifier the sidecar returned for
/// it. ADR 0038.
///
/// The sidecar is asked first, while the client composes its first SASL
/// message, because the challenge needs the role's salt. Its grant is used
/// only once the proof has passed. A role it refuses still gets a full
/// exchange, against a mock salt, and fails at the proof: the same two round
/// trips and the same message as a wrong password.
async fn authenticate_role<S>(
    wire: &mut Wire<S>,
    startup: &pgprox_session::state::StartupInfo,
    context: &Context,
) -> Result<Grant, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use pgprox_core::auth::{AuthError, RoleRequest};
    use pgprox_core::error::AuthRejection;

    let request = RoleRequest {
        role: startup.user.clone(),
        startup_database: startup.database.clone(),
        client_addr: std::net::IpAddr::from([0, 0, 0, 0]),
    };
    let (verifier, grant) = match context.resolver.resolve_role(request.clone()).await {
        Ok(role) => (Some(role.verifier), Some(role.grant)),
        Err(AuthError::Refused(_)) => (None, None),
        // A sidecar that is down is not a wrong password, and saying so
        // reveals nothing about which roles exist.
        Err(err) => return Err(wire.refuse(err.into()).await),
    };
    let Some(mock_salt) = crate::role_scram::mock_salt(&startup.user) else {
        return Err(wire
            .refuse(ClientError::Internal("no entropy for a mock salt"))
            .await);
    };

    let known = verifier.is_some();
    let mut scram = pgprox_session::auth::ScramAuth::new(
        crate::role_scram::RoleCredentials::new(startup.user.clone(), verifier),
        pgprox_session::auth::ScramConfig {
            mock_salt,
            mock_iterations: crate::role_scram::MOCK_ITERATIONS,
        },
        startup.user.clone(),
        pgprox_auth::scram::generate_nonce(),
    );
    match authenticate_scram(wire, &mut scram).await {
        Ok(()) => {}
        Err(err) => {
            // A known role whose proof failed: perhaps its password changed
            // and the cached verifier is the old one, so the next login asks
            // the sidecar afresh.
            if known && matches!(err, ShellError::Refused(ClientError::AuthRefused(_))) {
                context.resolver.role_proof_failed(&request);
            }
            return Err(err);
        }
    }

    // Not reachable: an unknown role has no verifier and cannot pass. Refused
    // rather than unwrapped, because this is on a path a client can reach.
    let Some(grant) = grant else {
        return Err(wire
            .refuse(ClientError::AuthRefused(AuthRejection::TokenRejected))
            .await);
    };
    if grant.is_expired(std::time::SystemTime::now()) {
        return Err(wire
            .refuse(ClientError::AuthRefused(AuthRejection::TokenExpired))
            .await);
    }
    Ok(grant)
}

/// Puts the client's connection-string settings on the session, before it runs.
///
/// Before the first frame, because these are what the session already is rather
/// than something it does: a `search_path` from the connection string has to be
/// on the first connection this session borrows, not the second.
///
/// Borrows the settings; the caller drops them, so nothing about them is alive
/// across the relay loop's awaits. See the field's own note.
fn apply_startup_settings(
    live: &mut Live,
    context: &Context,
    conn: ConnId,
    settings: &[(String, String)],
) {
    if let Some(reason) = live.relay.on_startup_settings(
        settings.iter().map(|(n, v)| (n.as_str(), v.as_str())),
        &mut live.session.params,
    ) {
        context.sessions.set_pinned(conn, reason.as_str());
    }
}

/// Which error a woken `shed` signal means to tell the client.
///
/// One signal serves both `Sessions::shed` and `Sessions::close_idle`; this is
/// the lookup that tells them apart, at the moment something needs to know,
/// rather than a second signal held across the relay loop's every await. See
/// `Sessions`'s own docs and ADR 0030 for what that would have cost.
fn shed_reason(
    context: &Context,
    conn: ConnId,
    tenant: &pgprox_core::ids::TenantId,
) -> ClientError {
    if context.sessions.was_idle_timeout(conn) {
        ClientError::IdleTimeout
    } else {
        ClientError::Shed {
            tenant: tenant.clone(),
        }
    }
}

/// Queues a `ClientAction::Answer`'s reply.
///
/// A rejected hint gets an `ErrorResponse` naming the bad value first, in the
/// same shape real Postgres uses for a bad `SET`; every other answer,
/// accepted hint included, is unchanged. `M90.4`: `Routed::HintRejected`'s
/// own doc says the caller reports this to the client "so a typo does not
/// leave them believing their reads are on replicas", and until this, the
/// caller sent the identical bare `ReadyForQuery` an accepted hint gets.
fn queue_answer(out: &mut Vec<u8>, routed: Routed) {
    if routed == Routed::HintRejected {
        encode::error_response(out, &ClientError::InvalidRouteHint);
    }
    encode::ready_for_query(out, TxStatus::Idle);
}

/// Honor shutdown even when the peer pipelines forever. A whole frame
/// cannot block, so no upstream flush is due before consuming its header.
fn ready_header<S>(
    wire: &mut Wire<S>,
    context: &Context,
    shed: &crate::run::Shutdown,
    idle: bool,
) -> Option<pgprox_proto::frame::FrameHeader>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if !wire.is_buffered() || stops(context, shed, idle) {
        return None;
    }
    wire.complete_header(DEFAULT_MAX_FRAME)
}

/// The next client frame's header: one already buffered at once, otherwise
/// whatever comes first of the read, a drain, a shed, or the node closing.
async fn next_header<S>(
    wire: &mut Wire<S>,
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    shed: &crate::run::Shutdown,
    idle: bool,
) -> Result<pgprox_proto::frame::FrameHeader, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // A frame that has already arrived is taken without the `select!`
    // below, which would poll the same read first and return it anyway.
    // `M107.6`.
    let buffered = wire.buffered_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)?;
    if let Some(header) = buffered {
        return Ok(header);
    }
    Ok(tokio::select! {
        // Read first. The other arms subscribe to a channel and register
        // a waker on a list every session on the node shares, and polling
        // them for a frame that is already buffered (four of the five in
        // an extended-protocol transaction) did that for nothing: about
        // 2,800 instructions a transaction in `M102.2`'s profile. They
        // are polled only when the read has to wait, and the check above
        // covers the frames that never do.
        biased;
        result = wire.read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME) => result?,
        // One wait for all three signals, on this session's own: the drain
        // and the close ring every session when they change, so a wait here
        // registers one waker on a list nobody else shares, rather than three
        // with two of them on lists every session on the node shares.
        // `M109.2`.
        //
        // What each signal means is unchanged, and `stop_before_reading`
        // decides it, in the order the three arms here used to: a drain or
        // a shed only between transactions, and a close always. A shed or an
        // idle timeout is a lookup there, not a captured flag (ADR 0030).
        // The close still refuses rather than returning `Ok(())`: `M90.13`,
        // a client cut mid-transaction is told `57P01` the same as one a
        // graceful drain reaches between them.
        () = shed.waited_until(|| stops(context, shed, idle)) => {
            let reason = stop_before_reading(context, grant, conn, shed, idle)
                .unwrap_or(ClientError::Draining);
            return Err(wire.refuse(reason).await);
        }
    })
}

/// A dead upstream, at a point where the client can still be told so: what
/// `failover::upstream_lost` says, then on to the next frame. `M111.5`.
///
/// For the relay loop only: it ends in `continue`.
macro_rules! or_recover {
    ($step:expr, $wire:ident, $live:ident, $context:ident, $conn:ident, $ends:expr) => {
        or_recover!($step, $wire, $live, $context, $conn, $ends, 0)
    };
    ($step:expr, $wire:ident, $live:ident, $context:ident, $conn:ident, $ends:expr, $tail:expr) => {
        match recovered($step)? {
            Some(done) => done,
            None => {
                // Boxed: the cold path stays out of every session's future.
                Box::pin(recover_pending(
                    $wire, &mut $live, $context, $conn, $ends, $tail,
                ))
                .await?;
                continue;
            }
        }
    };
}

/// Moves frames between a client and the upstream connections it borrows.
async fn relay<S>(
    wire: &mut Wire<S>,
    context: &Context,
    issued: &Grant,
    conn: ConnId,
    shed: &crate::run::Shutdown,
    settings: Box<[(String, String)]>,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // The grant replica discovery last handed this session. ADR 0043.
    let (mut body, mut rediscovered) = (Vec::new(), None::<Box<Grant>>);
    let (mut live, grant_epoch) = Live::for_client(context, issued, conn);

    apply_startup_settings(&mut live, context, conn, &settings);
    // Explicitly, and this is the point rather than tidiness: a future is the
    // union of everything alive across its awaits, and the loop below is
    // nothing but awaits. Dropping here is what keeps these bytes out of every
    // one of a hundred thousand connections.
    drop(settings);

    loop {
        // A session between transactions leaves as soon as the node says it is
        // draining. One holding a connection stays until it gives it back, or
        // until the grace timer says otherwise: finishing in-flight work is
        // what a drain is for.
        let idle = live.upstream.is_none();
        // Only the tenant is read before the header, and discovery never
        // changes that.
        let header = if let Some(header) = ready_header(wire, context, shed, idle) {
            header
        } else {
            let ready = before_reading(wire, &mut live, context, issued, conn, shed, idle).await;
            or_recover!(ready, wire, live, context, conn, false);
            next_header(wire, context, issued, conn, shed, idle).await?
        };
        let grant = rediscover(context, issued, &mut rediscovered, &mut live, idle);
        let tag = header.tag;
        let whole_bind = read_for_cache(context, grant, &live, header);
        let tail = read_client_body(wire, header, &mut body, whole_bind).await?;

        let (message, outgoing, scanned) = match decoded(tag, &body, &mut live.session) {
            Ok(pair) => pair,
            Err(err) => return Err(wire.refuse(err).await),
        };
        let ends = ends_exchange(&message);
        // Copy frames with no connection are what is left of a stream whose
        // upstream died mid-copy, dropped as Postgres drops them (`M114.2`).
        if live.lost.answering() || (live.upstream.is_none() && is_copy_frame(&message)) {
            let local = answer_pending(wire, &mut live.lost, &live.session, &message, tail);
            match Box::pin(local).await? {
                Some(true) => return Ok(()),
                Some(false) => continue,
                None => {}
            }
        }

        if topology_moved(context, grant, &mut live, grant_epoch) {
            return Err(wire.refuse(ClientError::UpstreamClosed).await);
        }

        // The cache, both protocols, and everything it may have to do first:
        // invalidate on a write, answer a simple query, hold an extended
        // sequence back or give one up. Not boxed, and measured rather than
        // assumed: the compiler lays this branch over the one below it, so the
        // session future is the same size either way and a box here would be an
        // allocation per frame for nothing.
        let incoming = Incoming {
            message: &message,
            tag,
            body: &body,
            complete: tail == 0,
        };
        let cacheable = may_cache(context, grant, &live);
        if cacheable {
            let step = cached(wire, context, grant, conn, &mut live, incoming).await;
            let step = noted_unseen(step, &mut live.lost.batch);
            if or_recover!(step, wire, live, context, conn, ends, tail) {
                continue;
            }
        } else {
            // What `cached` would have done for a tenant it does not serve:
            // its first step sets the recording to `cache_key`'s `None`. A
            // recording armed by a served statement that was answered without
            // reaching the server survives otherwise, and the next answer the
            // pump reads would be stored under that statement's key if a
            // reload served the tenant again in between. Found in review.
            live.pumping.recording = None;
        }

        match live_action(context, conn, &mut live, &message, scanned.as_ref()) {
            ClientAction::Close => return Ok(()),
            // `M90.4`: a rejected hint gets an error first, not a bare ready.
            ClientAction::Answer(routed) => {
                wire.queue(|out| queue_answer(out, routed));
                wire.flush().await?;
                continue;
            }
            ClientAction::Send { acquire, target } => {
                let route = (acquire, target);
                let taken = send_to(wire, &mut live, context, grant, conn, &message, route);
                or_recover!(taken.await, wire, live, context, conn, ends, tail);
            }
        }

        let leading = idle && !cacheable;
        if adaptive_parse(wire, &mut live, context, conn, &message, scanned, leading) {
            continue;
        }
        // Only statements the server runs can change its parameters.
        let skip = live.pumping.aborted || !may_touch_session(scanned.as_ref());
        let Some((_guard, upstream)) = live.upstream.as_mut() else {
            return Err(wire.refuse(NO_CONNECTION).await);
        };
        touched(upstream, &mut live.session.params, &message, skip);
        let onward = Frame::new(tag, &outgoing);
        let left = queue_upstream(
            wire,
            upstream,
            &mut live.pumping,
            &message,
            &mut live.session,
            onward,
            tail,
        );
        // Only what has to wait is awaited. `M107.7`. `None` is a dead upstream.
        if matches!(left, Onward::Held | Onward::Answered) {
            continue;
        }
        let sent = recovered(finish_upstream(wire, upstream, &message, left, tail).await)?;
        // Nothing to read back yet: the client is mid-sequence and will say
        // when it wants an answer. See `awaits_more`.
        if sent == Some(false) || (sent.is_some() && awaits_more(&message)) {
            continue;
        }
        let answered = match sent {
            Some(_) => recovered(answer(wire, &mut live, context, grant, conn, &message).await)?,
            None => None,
        };
        if answered.is_none() {
            Box::pin(recover(wire, &mut live, context, conn, ends)).await?;
        } else if ends {
            live.lost.batch.clear();
        }
    }
}

fn live_action(
    context: &Context,
    conn: ConnId,
    live: &mut Live,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    scanned: Option<&pgprox_route::Scanned>,
) -> ClientAction {
    let outcome = decide(
        &mut live.relay,
        live.watch.as_ref(),
        message,
        scanned,
        context.clock.as_ref(),
    );
    if let Some(reason) = outcome.pinned {
        context.sessions.set_pinned(conn, reason.as_str());
    }
    outcome.action
}

/// A step of the cache path, with a dead upstream noted in `batch` as SQL
/// this session cannot see. `M111.5`.
///
/// What went upstream there was a sequence the cache held back, which the
/// relay loop never noted. Read as possibly committing, which keeps whatever
/// the client is told true.
fn noted_unseen<T>(
    step: Result<T, ShellError>,
    batch: &mut pgprox_session::failover::Batch,
) -> Result<T, ShellError> {
    if matches!(step, Err(ShellError::UpstreamLost)) {
        batch.note(None);
    }
    step
}

/// A step's result with [`ShellError::UpstreamLost`] taken out as `None`, for
/// the relay loop to recover from. `M111.5`.
///
/// A function rather than a match at each site so the error is not held
/// across the recovery's await: that cost forty bytes of every session's
/// future at each use.
fn recovered<T>(step: Result<T, ShellError>) -> Result<Option<T>, ShellError> {
    match step {
        Err(ShellError::UpstreamLost) => Ok(None),
        other => other.map(Some),
    }
}

async fn recover_pending<S>(
    wire: &mut Wire<S>,
    live: &mut Live,
    context: &Context,
    conn: ConnId,
    ends: bool,
    tail: usize,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    recover(wire, live, context, conn, ends).await?;
    discard_client_tail(wire, tail).await
}

/// Notes the statement for failover, counts it, and takes a connection if
/// the relay said to: a held acquire that runs out of time comes back as
/// [`ShellError::UpstreamLost`] with no connection held (`M111.6`).
///
/// Split out of the relay loop, which clippy holds to a hundred lines.
async fn send_to<S>(
    wire: &mut Wire<S>,
    live: &mut Live,
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    (acquire, target): (bool, pgprox_core::route::RouteTarget),
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    note_sent(&mut live.lost.batch, &mut live.session, message);
    // Every statement is counted, not every acquire. A transaction that holds
    // its connection sends several statements to the target chosen once at
    // its first, and counting acquires would call that one statement: the
    // first version of this counter did, and reported a share of acquisitions
    // under a name that said statements.
    if acquire {
        live.serving = target;
    }
    record_statement(context, message, live.serving);
    if acquire {
        let taken = take_connection(
            wire,
            context,
            grant,
            live.serving,
            conn,
            &mut live.session.params,
        );
        live.upstream = Some(taken.await?);
        live.relay.acquired(live.serving);
    }
    Ok(())
}

/// Whether a frame is part of a copy's stream from the client.
const fn is_copy_frame(message: &pgprox_proto::frontend::FrontendMessage<'_>) -> bool {
    use pgprox_proto::frontend::FrontendMessage as Message;
    matches!(
        message,
        Message::CopyData | Message::CopyDone | Message::CopyFail
    )
}

/// Whether the server ends its answer to this frame with `ReadyForQuery`.
fn ends_exchange(message: &pgprox_proto::frontend::FrontendMessage<'_>) -> bool {
    use pgprox_proto::frontend::FrontendMessage as Message;
    matches!(
        message,
        Message::Query { .. } | Message::Sync | Message::FunctionCall
    )
}

/// Notes what a frame about to go upstream may do to a transaction.
///
/// `M111.5`. The SQL runs at a `Query`, or at the `Execute` of what a `Bind`
/// named, so those two carry it: a `Bind` by the statement it binds, looked up
/// here because the frame names it only. An `Execute` with nothing noted
/// before it in this exchange runs a portal bound in an earlier one, and a
/// function call runs who knows what; both are noted as SQL this session
/// cannot see. Everything else runs nothing, but is still owed an answer.
fn note_sent(
    batch: &mut pgprox_session::failover::Batch,
    session: &mut pgprox_session::resume::SessionMemory,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
) {
    use pgprox_proto::frontend::FrontendMessage as Message;
    match message {
        Message::Query { sql } => batch.note(Some(sql)),
        Message::Bind { statement, .. } => batch.note_bind(&mut session.statements, statement),
        Message::Execute { .. } if batch.is_empty() => batch.note(None),
        Message::FunctionCall => batch.note(None),
        _ => batch.note_protocol(),
    }
}

/// Goes on without a connection that died, telling the client what
/// [`failover::upstream_lost`] says it may, or after an acquire held past its
/// deadline, what [`failover::hold_expired`] says. `M111.5`, `M111.6`,
/// ADR 0034.
///
/// `ends` is whether the client's last frame asked for a `ReadyForQuery`; if
/// it did not, the client is mid-sequence and the rest of it is dropped up to
/// its `Sync`, as after any error.
///
/// A session that set something on the dead connection ends too, the same as
/// a pinned one: a rolled-back transaction may have undone the `SET`, and
/// with the connection gone there is nothing left to ask what it is now.
///
/// [`failover::upstream_lost`]: pgprox_session::failover::upstream_lost
/// [`failover::hold_expired`]: pgprox_session::failover::hold_expired
async fn recover<S>(
    wire: &mut Wire<S>,
    live: &mut Live,
    context: &Context,
    conn: ConnId,
    ends: bool,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use pgprox_session::failover::{After, Believed, Told, hold_expired, upstream_lost};

    let believed = if live.relay.session().tx_status() == TxStatus::Idle {
        Believed::Idle
    } else {
        Believed::InTransaction
    };
    let unsure = live
        .upstream
        .as_ref()
        .is_some_and(|(_, upstream)| !upstream.params.unknown_names().is_empty());
    let pinned = live.relay.pin_reason().is_some() || unsure;
    // With no connection held, nothing died: an acquire held for a primary
    // that stopped answering ran out of time, and nothing reached a server.
    // `M111.6`.
    let verdict = if live.upstream.is_none() {
        hold_expired(live.lost.batch.in_flight())
    } else {
        upstream_lost(believed, pinned, live.lost.batch.in_flight())
    };
    tracing::warn!(?verdict, "an upstream connection was lost mid-session");
    if verdict.after == After::Ended || verdict.told == Told::Closed {
        return Err(wire.refuse(ClientError::UpstreamClosed).await);
    }

    // Dropped, not given back: a guard without `release_clean` discards its
    // connection. Payload before guard, for the reason `release` gives.
    if let Some((guard, upstream)) = live.upstream.take() {
        drop(upstream);
        drop(guard);
    }
    context.cancels.release(conn);
    context
        .sessions
        .set_state(conn, ClientState::Idle, context.clock.now());
    live.relay.released();
    live.relay.lost_upstream();
    live.pumping = Pumping::default();
    if let Some(held) = live.sequence.as_deref_mut() {
        held.clear();
    }
    let extended = live.lost.batch.is_extended();
    live.lost.batch.clear();

    let aborted = verdict.after == After::Aborted;
    // A lone `ROLLBACK` that was done is answered with its tag only where the
    // client expects exactly that: a simple query, at its end. In the extended
    // protocol it is owed completions this proxy cannot fake, so it is told
    // the same truth as an error. Found in review.
    let told = match verdict.told {
        Told::RollbackDone if !ends || extended => Told::RolledBack,
        other => other,
    };
    wire.queue(|out| match told {
        // A held statement that never ran is told the same as a transaction
        // that rolled back: `40001`, which every driver retries.
        Told::RolledBack | Told::NotRun => {
            encode::error_response(out, &ClientError::TransactionRolledBack);
        }
        Told::OutcomeUnknown => encode::error_response(out, &ClientError::OutcomeUnknown),
        Told::RollbackDone => encode::command_complete(out, "ROLLBACK"),
        // Nothing was in flight, but the transaction it was in is gone.
        Told::Nothing if aborted => {
            encode::error_response(out, &ClientError::TransactionRolledBack);
        }
        _ => {}
    });
    live.lost.aborted = aborted;
    live.lost.ending = false;
    if ends {
        let status = live.lost.status();
        wire.queue(|out| encode::ready_for_query(out, status));
    } else {
        live.lost.draining = true;
    }
    wire.flush().await
}

/// Answers a frame without a server, while a lost connection left the client
/// in an aborted transaction or mid-sequence. `M111.5`.
///
/// What Postgres itself answers in those states: in an aborted transaction
/// every statement is `25P02` and only `ROLLBACK`, `ABORT`, `COMMIT` or `END`
/// ends it, all four answered `ROLLBACK`; after an error, every frame up to
/// `Sync` is skipped. `Some(true)` means close, `Some(false)` means answered,
/// and `None` means the frame goes on as usual.
async fn answer_pending<S>(
    wire: &mut Wire<S>,
    lost: &mut Lost,
    session: &pgprox_session::resume::SessionMemory,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    tail: usize,
) -> Result<Option<bool>, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let answer = answer_while_lost(wire, lost, session, message).await?;
    if answer == Some(false) {
        discard_client_tail(wire, tail).await?;
    }
    Ok(answer)
}

async fn answer_while_lost<S>(
    wire: &mut Wire<S>,
    lost: &mut Lost,
    session: &pgprox_session::resume::SessionMemory,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
) -> Result<Option<bool>, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use pgprox_proto::frontend::FrontendMessage as Message;
    use pgprox_proto::frontend::Target;
    use pgprox_session::failover::ends_transaction;

    let ends_it = |statement: &str| {
        session
            .statements
            .get(statement)
            .is_some_and(|held| ends_transaction(&held.sql))
    };
    match message {
        Message::Terminate => return Ok(Some(true)),
        Message::Sync => {
            lost.draining = false;
            if std::mem::take(&mut lost.ending) {
                lost.aborted = false;
            }
            let status = lost.status();
            wire.queue(|out| encode::ready_for_query(out, status));
        }
        Message::Flush => {}
        // Stray copy frames from a copy the server never started: dropped,
        // as Postgres drops them outside a copy.
        Message::CopyData | Message::CopyDone | Message::CopyFail => return Ok(Some(false)),
        _ if lost.draining => return Ok(Some(false)),
        _ if !lost.aborted => return Ok(None),
        // A function call ends its own exchange, with no `Sync` to wait for.
        Message::FunctionCall => wire.queue(|out| {
            encode::error_response(out, &ClientError::InFailedTransaction);
            encode::ready_for_query(out, TxStatus::Failed);
        }),
        Message::Query { sql } => {
            if ends_transaction(sql) {
                lost.aborted = false;
                wire.queue(|out| encode::command_complete(out, "ROLLBACK"));
            } else {
                wire.queue(|out| encode::error_response(out, &ClientError::InFailedTransaction));
            }
            let status = lost.status();
            wire.queue(|out| encode::ready_for_query(out, status));
        }
        Message::Parse { sql, .. } if ends_transaction(sql) => {
            lost.ending = true;
            wire.queue(|out| empty_frame(out, pgprox_proto::frame::Tag::PARSE_COMPLETE));
        }
        Message::Bind { statement, .. } if ends_it(statement) => {
            lost.ending = true;
            wire.queue(|out| empty_frame(out, pgprox_proto::frame::Tag::BIND_COMPLETE));
        }
        Message::Describe { target, .. } if lost.ending => wire.queue(|out| {
            if *target == Target::Statement {
                // No parameters: `ParameterDescription` with a count of zero.
                out.extend_from_slice(&[b't', 0, 0, 0, 6, 0, 0]);
            }
            empty_frame(out, pgprox_proto::frame::Tag::NO_DATA);
        }),
        Message::Execute { .. } if lost.ending => {
            wire.queue(|out| encode::command_complete(out, "ROLLBACK"));
        }
        Message::Close { .. } => {
            wire.queue(|out| empty_frame(out, pgprox_proto::frame::Tag::CLOSE_COMPLETE));
        }
        _ => {
            lost.ending = false;
            lost.draining = true;
            wire.queue(|out| encode::error_response(out, &ClientError::InFailedTransaction));
        }
    }
    wire.flush().await?;
    Ok(Some(false))
}

/// A backend frame with no body.
fn empty_frame(out: &mut Vec<u8>, tag: pgprox_proto::frame::Tag) {
    out.push(tag.get());
    out.extend_from_slice(&4_u32.to_be_bytes());
}

/// Everything the relay loop does before it reads the next client frame:
/// sends what it held upstream, and stops if a signal it waits on has fired.
///
/// The second half is `M102.2`. The relay loop polls the read before the
/// signals, so a client whose frames are already buffered never reaches the
/// signal arms; asking the same three signals here, by an atomic load each,
/// is what keeps a stop from waiting behind a client that never pauses.
#[allow(clippy::too_many_arguments)]
async fn before_reading<S>(
    wire: &mut Wire<S>,
    live: &mut Live,
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    shed: &crate::run::Shutdown,
    idle: bool,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    before_waiting(wire, live.upstream.as_mut().map(|(_, up)| &mut up.wire)).await?;
    // The three flags first, inline, and the call that names a reason only
    // when one has fired: this runs before every client frame, and nearly
    // always finds nothing. `M110.3`.
    if !stops(context, shed, idle) {
        return Ok(());
    }
    match stop_before_reading(context, grant, conn, shed, idle) {
        Some(reason) => Err(wire.refuse(reason).await),
        None => Ok(()),
    }
}

/// Why a session has to stop before its next read, if one of the signals the
/// relay loop waits on has already fired.
///
/// The level-triggered half of that wait, in the same order and under the same
/// conditions as its arms: a drain or a shed only between transactions, a
/// close always.
fn stop_before_reading(
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    shed: &crate::run::Shutdown,
    idle: bool,
) -> Option<ClientError> {
    if idle && context.draining.fired() {
        return Some(ClientError::Draining);
    }
    if idle && shed.fired() {
        return Some(shed_reason(context, conn, &grant.tenant));
    }
    context.closing.fired().then_some(ClientError::Draining)
}

/// Whether one of the signals `stop_before_reading` reads has fired, by
/// their flags alone and without the lookup that names a shed's reason.
fn stops(context: &Context, shed: &crate::run::Shutdown, idle: bool) -> bool {
    context.closing.fired() || (idle && (context.draining.fired() || shed.fired()))
}

/// Sends what the relay held upstream, if the client read next could wait.
///
/// The other half of the coalescing `send_upstream` does: a frame in the
/// middle of a sequence is left queued when the next one has already arrived.
/// If it has not, the read that follows may wait, and the server must not be
/// left waiting on bytes this proxy is holding. `M104.0`.
async fn before_waiting<S, U>(
    client: &Wire<S>,
    upstream: Option<&mut Wire<U>>,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    if !client.has_frame()
        && let Some(upstream) = upstream
    {
        upstream.flush().await.map_err(upstream_fault)?;
    }
    Ok(())
}

/// Reads a statement's answer back to the client, then does what has to
/// happen on the connection before the next statement: settings put back,
/// settings read back, the connection returned.
///
/// Split out of the relay loop, which clippy holds to a hundred lines.
async fn answer<S>(
    wire: &mut Wire<S>,
    live: &mut Live,
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if context.replay_refused
        && let pgprox_proto::frontend::FrontendMessage::Query { sql } = message
        && replayable(live, grant, sql)
        && Box::pin(replay_if_refused(wire, live, context, grant, conn, sql)).await?
    {
        return Ok(());
    }
    let Some((_guard, upstream)) = live.upstream.as_mut() else {
        return Err(wire.refuse(NO_CONNECTION).await);
    };
    let answered = read_the_answer(
        wire,
        upstream,
        &mut live.relay,
        context,
        conn,
        &mut live.pumping,
        &mut live.session.params,
        message,
    );
    let releasable = answered.await?;
    if live.pumping.failed || live.relay.session().tx_status() != TxStatus::Idle {
        invalidate_plans(upstream, context);
    }

    // A `RESET` of something the client connected with, put back at once on
    // the connection that ran it. See `restore_onto`.
    //
    // Only once the answer ended in `ReadyForQuery`. After a `Flush` the
    // client's sequence is still open: the `RESET` may not have run yet, a
    // simple query would drop its unnamed statement, and after an error the
    // server would ignore the query and never answer it. The names wait in
    // the session until the `Sync`. `M97.1`, found in review.
    let ended = matches!(
        message,
        pgprox_proto::frontend::FrontendMessage::Query { .. }
            | pgprox_proto::frontend::FrontendMessage::Sync
    );
    let restore = if ended {
        live.session.params.restore_statements()
    } else {
        Vec::new()
    };
    if !restore.is_empty()
        && let Some((_, upstream)) = live.upstream.as_mut()
    {
        invalidate_plans(upstream, context);
        upstream.statements.forget_unnamed();
        Box::pin(restore_onto(wire, upstream, &restore)).await?;
    }
    if releasable && grant.pool.mode != pgprox_core::auth::PoolMode::Session {
        if std::mem::take(&mut live.pumping.failed)
            && let Some((_, upstream)) = live.upstream.as_mut()
        {
            Box::pin(settle(upstream, &mut live.session.params)).await;
        }
        release(live, context, conn, !grant.replicas.is_empty()).await?;
    }
    Ok(())
}

/// Whether a simple query may be replayed if a demoted primary refuses it
/// with `25006`. `M111.8`, ADR 0034.
///
/// Only a lone autocommit statement on the primary: one statement, outside a
/// transaction, on an unpinned session, with nothing being recorded for the
/// cache. Anything more and a refusal may not mean nothing ran.
fn replayable(live: &Live, grant: &Grant, sql: &str) -> bool {
    live.serving == pgprox_core::route::RouteTarget::Primary
        && grant.pool.mode != pgprox_core::auth::PoolMode::Session
        && live.relay.session().tx_status() == TxStatus::Idle
        && live.relay.pin_reason().is_none()
        && live
            .upstream
            .as_ref()
            .is_some_and(|(_, upstream)| upstream.params.unknown_names().is_empty())
        && live.pumping.recording.is_none()
        && live.pumping.owed.settled()
        && live.pumping.swallow == 0
        && !live.lost.batch.is_extended()
        && pgprox_session::failover::replay_safe(sql)
}

/// The SQLSTATE a demoted primary refuses a write with:
/// `read_only_sql_transaction`.
const READ_ONLY: &[u8] = b"25006";

/// The largest refusal looked at: a `25006` is a short message, and a first
/// frame bigger than this is an answer, not a refusal.
const REFUSAL_PEEK: usize = 4_096;

/// Looks at the server's first answer to a replayable statement, and if it
/// is `25006`, sends the statement once more to the primary that replaces
/// this one. `M111.8`.
///
/// `true` means this answered the client itself (the refusal, forwarded as
/// it came, when no other primary is named before the hold's deadline) and
/// the caller reads nothing more. `false` means the caller reads the answer
/// as usual, from this connection or the new one.
///
/// Safe because Postgres refuses a write on a server in recovery before
/// running anything, so the statement ran nowhere. Sent once: a second
/// refusal is forwarded like any other answer.
async fn replay_if_refused<S>(
    wire: &mut Wire<S>,
    live: &mut Live,
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    sql: &str,
) -> Result<bool, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some((guard, upstream)) = live.upstream.as_mut() else {
        return Ok(false);
    };
    let first = upstream
        .wire
        .peek_frame(REFUSAL_PEEK)
        .await
        .map_err(upstream_fault)?;
    if refusal_of(first).is_none() {
        return Ok(false);
    }
    let refused = guard.key().server().clone();
    // A read-only database or role refuses with `25006` too, on a primary
    // that never moved: only a server the probe has seen in recovery, or
    // that stopped answering it, is waited out. Found in review of `M111.8`:
    // without this every write of such a tenant waited the whole deadline.
    if !Box::pin(seen_demoted(context, &refused)).await {
        return Ok(false);
    }
    let Some((_, upstream)) = live.upstream.as_mut() else {
        return Ok(false);
    };
    let buffered = upstream
        .wire
        .peek_frame(REFUSAL_PEEK)
        .await
        .map_err(upstream_fault)?;
    let Some(refusal) = refusal_of(buffered) else {
        return Ok(false);
    };
    let refusal = refusal.to_vec();
    // The refusal and its `ReadyForQuery`, off the connection.
    let mut scratch = Vec::new();
    let _ = upstream.wire.take_buffered(refusal.len());
    while upstream
        .wire
        .read_tagged(&mut scratch, pgprox_proto::frame::DEFAULT_MAX_FRAME)
        .await
        .map_err(upstream_fault)?
        != pgprox_proto::frame::Tag::READY_FOR_QUERY
    {}

    // A server in recovery is no primary: dropped, not given back.
    if let Some((guard, upstream)) = live.upstream.take() {
        drop(upstream);
        drop(guard);
    }
    context.cancels.release(conn);
    live.relay.released();
    tracing::warn!(%refused, "a primary refused a write as read-only: waiting for its replacement");

    if !moved_from(context, grant, &refused).await {
        context
            .sessions
            .set_state(conn, ClientState::Idle, context.clock.now());
        wire.queue(|out| {
            out.extend_from_slice(&refusal);
            encode::ready_for_query(out, TxStatus::Idle);
        });
        wire.flush().await?;
        return Ok(true);
    }

    let primary = pgprox_core::route::RouteTarget::Primary;
    let taken = take_connection(
        wire,
        context,
        grant,
        primary,
        conn,
        &mut live.session.params,
    );
    let (guard, mut upstream) = taken.await?;
    live.relay.acquired(primary);
    upstream
        .wire
        .queue(|out| pgprox_proto::encode_frontend::query(out, sql));
    upstream.wire.flush().await.map_err(upstream_fault)?;
    live.upstream = Some((guard, upstream));
    Ok(false)
}

/// The whole frame at the head of `buffered`, if it is an `ErrorResponse`
/// carrying `25006`.
fn refusal_of(buffered: &[u8]) -> Option<&[u8]> {
    if buffered.first() != Some(&pgprox_proto::frame::Tag::ERROR_RESPONSE.get()) {
        return None;
    }
    let mut prefix = [0_u8; 4];
    prefix.copy_from_slice(buffered.get(1..5)?);
    let frame = buffered.get(..1 + u32::from_be_bytes(prefix) as usize)?;
    let read_only = frame
        .get(5..)?
        .split(|b| *b == 0)
        .any(|field| field.strip_prefix(b"C") == Some(READ_ONLY));
    read_only.then_some(frame)
}

/// Waits, to the acquire hold's deadline, for `grant`'s primary to resolve to
/// a server other than `refused`.
/// How long a refusal waits for the probe to see its server in recovery: two
/// polls, since the server has just answered. Also what a write refused by a
/// read-only database, on a primary that never moved, costs with replay on.
const DEMOTION_GRACE: Duration = Duration::from_millis(500);

/// Whether `server` is, or within [`DEMOTION_GRACE`] is seen to be, demoted
/// or suspect.
async fn seen_demoted(context: &Context, server: &ServerId) -> bool {
    let until = tokio::time::Instant::now() + DEMOTION_GRACE;
    loop {
        if context.primaries.is_demoted(server) || context.primaries.is_suspect(server) {
            return true;
        }
        if tokio::time::Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(HOLD_POLL).await;
    }
}

async fn moved_from(context: &Context, grant: &Grant, refused: &ServerId) -> bool {
    let until = tokio::time::Instant::now() + HOLD_DEADLINE;
    loop {
        let now = context.primaries.current_server(&grant.primary.server);
        if now.as_ref().unwrap_or(&grant.primary.server) != refused {
            return true;
        }
        if tokio::time::Instant::now() >= until
            || context.closing.fired()
            || context.draining.fired()
        {
            return false;
        }
        tokio::time::sleep(HOLD_POLL).await;
    }
}

/// Takes a connection for this statement and brings it up to date.
///
/// Split out of the relay loop, which clippy holds to a hundred lines, and
/// they are two steps rather than one: the pool decides which connection, and
/// the session's own parameters decide what has to be replayed onto it.
async fn take_connection<S>(
    wire: &mut Wire<S>,
    context: &Context,
    grant: &Grant,
    target: pgprox_core::route::RouteTarget,
    conn: ConnId,
    session_state: &mut pgprox_pool::params::SessionParams,
) -> Result<(UpstreamGuard, Box<Upstreamed<crate::dial::Stream>>), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut borrowed = told(wire, borrow(context, grant, target, conn).await).await?;
    // Before the client's own frame reaches the server, and only where the
    // connection does not already match: a warm pool serving one tenant
    // replays nothing. Asked before the box, so that case allocates nothing
    // either. `M102.5`.
    let matches = pgprox_session::resume::carries(
        &borrowed.1.params,
        session_state,
        grant.pool.statement_timeout,
    );
    if !matches {
        invalidate_plans(&mut borrowed.1, context);
        borrowed.1.statements.forget_unnamed();
        told(
            wire,
            Box::pin(resume(&mut borrowed.1, session_state, grant)).await,
        )
        .await?;
    }
    Ok(borrowed)
}

/// Runs the relay's decision against whatever replica state this session has.
///
/// A grant with no replicas has no watch, and every decision for it lands on
/// the primary by the same rule that sends a read there when no replica is
/// eligible.
fn decide(
    relay: &mut Relay,
    watch: Option<&Arc<pgprox_route::poller::ReplicaWatch>>,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    scanned: Option<&pgprox_route::Scanned>,
    clock: &dyn pgprox_core::clock::Clock,
) -> pgprox_session::relay::ClientOutcome {
    // The clock is read only if the frame is routed: see `on_client_scanned`.
    let now = || clock.now();
    if let Some(watch) = watch {
        watch.with_replicas(|replicas| relay.on_client_scanned(message, scanned, replicas, now))
    } else {
        // Every session without a watch sees the same immutable empty set.
        static EMPTY: std::sync::LazyLock<Replicas> = std::sync::LazyLock::new(|| {
            Replicas::new(0, pgprox_route::replica::ReplicaConfig::default())
        });
        relay.on_client_scanned(message, scanned, &EMPTY, now)
    }
}

/// Reads the server's answer back to the client and stores it if it may be.
///
/// Returns whether the upstream connection is free, which the caller still
/// overrules for a tenant in session pooling.
///
/// The store is here rather than beside the pump's own return because it has
/// to happen whether or not the connection is released, and because the
/// recording has to be taken out of `pumping` either way: a statement that
/// must not be stored cannot leave bytes behind for the next one to pick up.
#[allow(clippy::too_many_arguments)]
async fn read_the_answer<S>(
    wire: &mut Wire<S>,
    upstream: &mut Upstreamed<crate::dial::Stream>,
    relay: &mut Relay,
    context: &Context,
    conn: ConnId,
    pumping: &mut Pumping,
    params: &mut pgprox_pool::params::SessionParams,
    asked: &pgprox_proto::frontend::FrontendMessage<'_>,
) -> Result<bool, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let releasable = pump(wire, upstream, relay, context, conn, pumping, params, asked).await?;

    // Only when there is something to store, so a node that caches nothing
    // pays one comparison here.
    if pumping.recording.is_some() {
        store_answer(context, pumping);
    }

    Ok(releasable)
}

/// Invalidates on a write, then answers from the cache if it can.
///
/// Returns whether the client has been answered, in which case the statement
/// never reaches `decide` and nothing is taken from the pool. That is the
/// point of the whole milestone: `M7.56` found 45% of this proxy's CPU in the
/// pool's lock, with the cost landing per connection because contention tracks
/// how many are queued, and a statement answered here never queues.
///
/// One function for both halves because they share a guard and the relay loop
/// is held to a hundred lines. They are still two rules: the invalidation must
/// happen whether or not anything is served, and it must happen before the
/// statement is sent, or a reader arriving in between would be served an entry
/// the write was about to make wrong.
async fn cache_before_sending<S>(
    wire: &mut Wire<S>,
    context: &Context,
    grant: &Grant,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    pumping: &mut Pumping,
    session: &pgprox_session::resume::SessionMemory,
) -> Result<bool, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // The guard is here rather than at the call site, so a tenant nobody has
    // opted in for pays a read lock and a map lookup and returns. Boxing this
    // to keep it out of the session's frame was tried and cost more than it
    // saved: the borrow it needs cannot be taken lazily, so the future had to
    // be built either way.
    //
    // `serves` rather than `is_none`, because the store is now built on every
    // node and turned on by a document. A node that caches nothing has one
    // that serves nobody rather than no store at all.
    if !context
        .cache
        .as_ref()
        .is_some_and(|cache| cache.serves(&grant.tenant))
    {
        return Ok(false);
    }

    invalidate_on_write(context, message, &grant.tenant, session);

    let (Some(cache), Some(recording)) = (context.cache.as_ref(), pumping.recording.as_ref())
    else {
        return Ok(false);
    };

    // Queued and then dropped, before the flush. Held across that await the
    // result is another thirty-two bytes in every session's frame, and the
    // ceiling has none to spare.
    let served = match cache.get(&recording.key) {
        Some(hit) => {
            // Assembled rather than replayed, and refused rather than trimmed:
            // a simple query is owed a description for the rows it is about to
            // be sent, and an entry stored by a sequence that asked for none
            // cannot give it one. The terminator is generated here because no
            // payload holds one. See `M9.27`.
            let mut assembled = Ok(());
            wire.queue(|out| {
                assembled = pgprox_session::sequence::assemble_simple(&hit.frames, out);
            });
            assembled.is_ok()
        }
        None => false,
    };

    if served {
        wire.flush().await?;
        // Or the next statement inherits this one's key.
        pumping.recording = None;
    }
    Ok(served)
}

/// The cache key for a simple query, when this statement may be cached.
///
/// `None` covers four different things and does not distinguish them: no cache
/// wired in at all, a tenant that has not opted in, a message that is not a
/// simple query, or a statement the cacheability rule refused. `M9.9` is what
/// will count them apart.
///
/// # This is the simple protocol's half only
///
/// The extended protocol's half is [`serve_held`], which keys off a
/// `HeldSequence` rather than a single frame because its question is spread
/// across a `Parse`, a `Bind` and an `Execute`. Both build their key through
/// [`key_for`], so the two protocols cannot come to disagree about what a key
/// is.
///
/// This said "only the simple protocol, for now" until `M78.0`, and had said it
/// since `M9.9`: the codec could not read a `Bind`'s parameters, so a bound
/// statement was deliberately a miss rather than a wrong key. `M9.12` taught it
/// to, and the sentence outlived the reason for it, which made this function's
/// scope read as the whole feature's.
fn cache_key(
    context: &Context,
    grant: &Grant,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    session: &pgprox_session::resume::SessionMemory,
    relay: &Relay,
) -> Option<Box<Recording>> {
    use pgprox_proto::frontend::FrontendMessage;

    // Before anything that allocates. `normalize` builds a string per
    // statement, and on a node where no tenant has opted in, which is the
    // default and so most nodes, that would be a string built to look up
    // nothing. `serves` is a read lock and a map lookup.
    let cache = context.cache.as_ref()?;
    if !cache.serves(&grant.tenant) {
        return None;
    }

    let FrontendMessage::Query { sql } = message else {
        return None;
    };

    // The transaction status the server last sent, not the SQL. A `COMMIT`
    // inside a failed transaction does not commit, which is the same reason the
    // release rule reads the status byte.
    let in_transaction = !matches!(relay.session().tx_status(), TxStatus::Idle);
    let facts = pgprox_cache::SessionFacts::new(
        relay.wrote(),
        relay.pin_reason().is_some(),
        in_transaction,
    );
    pgprox_cache::cacheable(sql, pgprox_route::classify(sql), facts).ok()?;

    Some(Box::new(Recording {
        // Nothing bound: a simple query has no `Bind` behind it, and an empty
        // run is the same key material as an extended statement with no
        // parameters. That is the same question asked two ways, and `M9.22` is
        // what makes one entry answer both.
        // Nothing bound and everything in text, which is what a simple query
        // is. Both are the same key material as an extended statement with no
        // parameters that asked for text, which is the same question asked two
        // ways and `M9.22` is what makes one entry answer both.
        key: key_for(
            grant,
            sql,
            std::sync::Arc::from(&[][..]),
            std::sync::Arc::from(&[][..]),
            session,
        ),
        frames: Vec::new(),
        failed: false,
    }))
}

/// One session's own state, all of it.
///
/// Held together rather than as eight locals because the cache path needs most
/// of it at once, and eight parameters that always travel together are one
/// parameter wearing a disguise. Nothing else owns one: it lives for exactly as
/// long as [`relay`] does, and its size is a per-connection cost.
struct Live {
    relay: Relay,
    /// The connection this session holds, if it holds one.
    upstream: Option<(UpstreamGuard, Box<Upstreamed<crate::dial::Stream>>)>,
    /// Where that connection points, so a statement sent on it is counted
    /// against the right target.
    serving: pgprox_core::route::RouteTarget,
    pumping: Pumping,
    /// The extended-query sequence being held back, if any.
    ///
    /// A pointer here and everything else behind it, because a session future is
    /// the union of everything alive across its awaits and the ceiling has bytes
    /// rather than kilobytes to spare. Allocated at the first sequence a tenant
    /// opts into and reused after that, so a node that caches nothing never
    /// allocates one at all.
    sequence: Option<Box<pgprox_session::sequence::HeldSequence>>,
    /// The replica state this grant is polled into.
    watch: Option<Arc<pgprox_route::poller::ReplicaWatch>>,
    /// What this session expects any connection it borrows to look like.
    ///
    /// A transaction-pooling proxy hands a session a different connection per
    /// transaction, so without this a `SET` is silently lost at the next
    /// boundary.
    session: pgprox_session::resume::SessionMemory,
    /// The topology generation this session last acted on. `M111.3`.
    topology: u64,
    /// Where an override last moved this session's primary, so a move of some
    /// other primary on the node is told apart from its own.
    moved_to: Option<ServerId>,
    /// What this session has sent that is not answered yet, and what it still
    /// owes the client after losing a connection. `M111.5`.
    lost: Lost,
    /// The discovery generation this session's replicas are from: 0 until it
    /// has looked. ADR 0043.
    discovered: u64,
}

/// What a session that may lose its upstream has to remember. `M111.5`,
/// ADR 0034.
///
/// Eight bytes, inline: all of it lives across every await of the relay loop.
#[derive(Debug, Default)]
struct Lost {
    /// The SQL sent since the last `ReadyForQuery`, as `failover` reads it.
    batch: pgprox_session::failover::Batch,
    /// The proxy is answering for a transaction the server rolled back: every
    /// statement gets `25P02` until the client ends it, as Postgres does.
    aborted: bool,
    /// Every frame is dropped until the client's `Sync`, which is answered
    /// with `ReadyForQuery`: the error has been sent, and the rest of the
    /// sequence is skipped, the same as after any error from the server.
    draining: bool,
    /// The extended sequence in flight while `aborted` ends the transaction.
    ending: bool,
}

impl Lost {
    /// Whether the proxy is answering the client by itself.
    const fn answering(&self) -> bool {
        self.aborted || self.draining
    }

    /// The status the next `ReadyForQuery` reports.
    const fn status(&self) -> TxStatus {
        if self.aborted {
            TxStatus::Failed
        } else {
            TxStatus::Idle
        }
    }
}

impl Live {
    fn for_client(context: &Context, grant: &Grant, conn: ConnId) -> (Self, u64) {
        let mut live = Self::new(context, grant);
        let grant_epoch = if context.primaries.local().is_some() {
            let issued_at = context.sessions.grant_epoch(conn);
            live.topology = issued_at;
            issued_at
        } else {
            0
        };
        (live, grant_epoch)
    }

    /// A session that has authenticated, holds nothing and has run nothing.
    fn new(context: &Context, grant: &Grant) -> Self {
        // Every session's primary is watched for its own demotion, whether or
        // not that grant has replicas: a tenant with no replica configured
        // still writes to a primary that can fail over, and a fleet with no
        // replica routing at all would otherwise never probe anything.
        // Idempotent and cheap; see `PrimaryWatches::ensure_watched`.
        context.primaries.ensure_watched(&grant.primary);

        // Spread by database, the session's reads rank the replicas for its
        // database, which every node does alike. ADR 0042.
        let relay = match context.replicas.spread() {
            pgprox_core::route::ReadSpread::ByDatabase => Relay::for_database(
                pgprox_core::route::stable_hash(grant.primary.database.as_bytes()),
            ),
            _ => Relay::new(),
        };
        Self {
            relay,
            upstream: None,
            serving: pgprox_core::route::RouteTarget::Primary,
            pumping: Pumping::default(),
            sequence: None,
            // Shared with every other session on the same primary. A grant with
            // no replicas gets none, and every route decision for it lands on
            // the primary by the same rule that sends a read there when no
            // replica is eligible.
            watch: context.replicas.watch_for(grant),
            session: pgprox_session::resume::SessionMemory::default(),
            topology: context.primaries.generation(),
            moved_to: None,
            lost: Lost::default(),
            discovered: 0,
        }
    }
}

/// The grant a session routes its next transaction with: `issued`, until
/// replica discovery hands it a new list, which is the one thing about a
/// grant that changes under a session. ADR 0043.
///
/// Called once the next transaction has arrived rather than before waiting
/// for it, so the list is as fresh as the statement, and only between
/// transactions (`idle`). The grant's list and the watch over it change
/// together, so a route index always means the same replica in both. Boxed
/// in `rediscovered`, so a session carries one pointer across its awaits
/// rather than a grant.
fn rediscover<'a>(
    context: &Context,
    issued: &'a Grant,
    rediscovered: &'a mut Option<Box<Grant>>,
    live: &mut Live,
    idle: bool,
) -> &'a Grant {
    // A session whose primary moved has dropped its watch over the old
    // topology (`topology_moved`), and discovery still asks the old primary:
    // its standbys are not this session's to read from. ADR 0043.
    let fresh = if idle && live.moved_to.is_none() {
        let grant = rediscovered.as_deref().unwrap_or(issued);
        context
            .replicas
            .rediscover(grant, &mut live.discovered)
            .map(|fresh| (fresh, grant.clone()))
    } else {
        None
    };
    if let Some((fresh, grant)) = fresh {
        for replica in &fresh {
            context.connector.learn(replica);
        }
        let grant = Box::new(Grant {
            replicas: fresh,
            ..grant
        });
        live.watch = context.replicas.watch_for(&grant);
        *rediscovered = Some(grant);
    }
    rediscovered.as_deref().unwrap_or(issued)
}

/// What a session does when the topology moved since it last looked.
///
/// `M111.3`, ADR 0034. Two things, both only if this session's own primary
/// is the one that moved:
///
/// - **The tenant's cached answers go.** With asynchronous replication they
///   may hold rows for writes the new primary never received, and the cache
///   is consulted before any connection is acquired, so waiting for the next
///   acquire would serve them in between.
/// - **A pinned session holding a connection to the old host ends.** Its
///   state lives on that connection, so it cannot move, and leaving it there
///   keeps a session writing to a host the control plane retired. `true`
///   means refuse the client with `08006`.
///
/// Not the read-your-writes watermark, deliberately: an LSN stays comparable
/// across a promotion, because the new timeline continues from the point it
/// branched. A write at or below that point is at the same position on the
/// new primary, so the watermark is still the right lower bound; one above it
/// was lost, and no watermark can bring it back. Resetting would let a
/// lagging new replica serve a read from before a write that survived.
fn topology_moved(context: &Context, grant: &Grant, live: &mut Live, grant_epoch: u64) -> bool {
    // One load per frame; equal nearly always.
    let generation = context.primaries.generation();
    if generation == live.topology {
        return false;
    }
    let observed = std::mem::replace(&mut live.topology, generation);
    let (now, credentials_changed) = if context.primaries.local().is_some() {
        let replacement = context
            .primaries
            .local_move(&grant.primary.server, grant_epoch);
        let changed = replacement
            .as_ref()
            .is_some_and(|(_, epoch)| *epoch > observed);
        // A followed promotion carries no epoch: the grant's credentials
        // still hold, only the server changed. ADR 0043.
        let now = replacement
            .map(|(server, _)| server)
            .or_else(|| context.primaries.followed(&grant.primary.server));
        (now, changed)
    } else {
        (
            context.primaries.current_server(&grant.primary.server),
            false,
        )
    };
    let Some(now) = now else {
        return false;
    };
    if !credentials_changed && live.moved_to.as_ref() == Some(&now) {
        return false;
    }
    live.moved_to = Some(now.clone());
    if context.primaries.local().is_some() {
        // A refreshed endpoint establishes a new primary. The original
        // grant's replica credentials belong to the previous topology.
        live.watch = None;
    }

    if let Some(cache) = context.cache.as_deref() {
        cache.invalidate_tenant(&grant.tenant);
    }

    live.relay.pin_reason().is_some()
        && live
            .upstream
            .as_ref()
            .is_some_and(|(guard, _)| credentials_changed || *guard.key().server() != now)
}

/// Whether a frame has any business on the cache path at all.
///
/// Every step of that path asks [`QueryCache::serves`] first and returns when
/// the tenant is not served, which is every tenant on a node with no
/// `query_cache` section. Asked once here instead of three times inside, the
/// same answer costs one dynamic call per frame rather than three, and the
/// path's own frames are not built. `M109.1`.
///
/// A sequence already held still goes in whatever `serves` now says: a reload
/// that turns the cache off mid-sequence must not strand the frames it holds,
/// and only the cache path replays them.
///
/// [`QueryCache::serves`]: pgprox_core::cache::QueryCache::serves
fn may_cache(context: &Context, grant: &Grant, live: &Live) -> bool {
    context
        .cache
        .as_ref()
        .is_some_and(|cache| cache.serves(&grant.tenant))
        || live
            .sequence
            .as_deref()
            .is_some_and(|held| !held.is_empty())
}

/// Short Binds already fit the inspection prefix. Only Binds between that
/// prefix and one slab buffer need an early tenant-cache lookup.
fn read_for_cache(
    context: &Context,
    grant: &Grant,
    live: &Live,
    header: pgprox_proto::frame::FrameHeader,
) -> bool {
    header.tag == pgprox_proto::frame::Tag::BIND
        && header.body_len <= pgprox_core::buf::DEFAULT_BUFFER_SIZE
        && header.body_len > client_body_wanted(header.tag, header.body_len, false)
        && may_cache(context, grant, live)
}

/// One client frame, decoded, as the client sent it.
///
/// `body` is the client's own bytes rather than the rewritten ones a `Parse` or
/// a `Bind` goes upstream as, because the rewrite cannot be read back: it writes
/// this proxy's own global name, and no session's statement map is keyed by
/// that. See `M9.26`.
#[derive(Clone, Copy)]
struct Incoming<'a> {
    message: &'a pgprox_proto::frontend::FrontendMessage<'a>,
    tag: pgprox_proto::frame::Tag,
    body: &'a [u8],
    complete: bool,
}

/// The cache path for one frame, both protocols.
///
/// Returns whether the client has already been answered, in which case the
/// relay loop is finished with this frame and nothing was taken from the pool.
/// That is the point of the whole milestone: `M7.56` found 45% of this proxy's
/// CPU in the pool's lock, with the cost landing per connection because
/// contention tracks how many are queued, and a statement answered here never
/// queues.
///
/// One function for the two protocols because a hit is one thing and is counted
/// in one place. They arrive at it differently: a simple query is a statement on
/// its own, and an extended one is a sequence that has to be held back first,
/// because forwarding its `Parse` would acquire a connection before anything was
/// looked up. See ADR 0022.
async fn cached<S>(
    wire: &mut Wire<S>,
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    live: &mut Live,
    incoming: Incoming<'_>,
) -> Result<bool, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let message = incoming.message;
    live.pumping.recording = cache_key(context, grant, message, &live.session, &live.relay);

    let mut hit = cache_before_sending(
        wire,
        context,
        grant,
        message,
        &mut live.pumping,
        &live.session,
    )
    .await?;
    if !hit {
        match withhold(context, grant, live, incoming) {
            Held::Withheld => return Ok(true),
            Held::Complete => hit = Box::pin(serve_held(wire, context, grant, live)).await?,
            Held::Send => {}
        }
    }
    if hit {
        // Counted here rather than left to `record_statement`, which the caller
        // skips on a hit. A hit is a statement the client asked for and got an
        // answer to, and leaving it out makes every ratio built on this counter
        // wrong in the direction that flatters the cache: its best cases vanish
        // from the denominator.
        context.routes.record_cache_hit();
        return Ok(true);
    }

    // Whatever is still held goes upstream in the order it arrived, before this
    // frame does. Both the guard and the box are deliberate: nothing is held on
    // any frame of a node that caches nothing, and boxing unconditionally would
    // be an allocation per frame for a path most frames never take.
    if live
        .sequence
        .as_deref()
        .is_some_and(|held| !held.is_empty())
    {
        Box::pin(replay_held(wire, context, grant, conn, live)).await?;
    }
    Ok(false)
}

/// Holds one frame back, when this session is one a sequence may be held from.
///
/// The entry condition lives here rather than in the machine, because it is the
/// caller's: the tenant's configuration, the pool, the transaction status and
/// the cacheability rule are all things this file can see and `pgprox-session`
/// cannot. See [`facts_for`].
///
/// Nothing is allocated until the first frame is actually held, so a node with
/// no cache pays one `serves` call per frame and no more.
fn withhold(context: &Context, grant: &Grant, live: &mut Live, incoming: Incoming<'_>) -> Held {
    if !incoming.complete
        || (incoming.tag == pgprox_proto::frame::Tag::BIND
            && incoming.body.len() > pgprox_core::buf::DEFAULT_BUFFER_SIZE)
    {
        return Held::Send;
    }
    let facts = facts_for(context, grant, &live.relay, incoming.message, &live.session);
    if live.sequence.is_none() {
        if !facts.may_begin {
            return Held::Send;
        }
        live.sequence = Some(Box::new(pgprox_session::sequence::HeldSequence::new()));
    }
    live.sequence.as_deref_mut().map_or(Held::Send, |held| {
        held.feed(incoming.message, incoming.tag, incoming.body, facts)
    })
}

/// What this file knows about a frame that the sequence machine cannot.
///
/// `may_begin` is the whole of ADR 0022's entry condition. Two of its four parts
/// are about the session rather than the statement:
///
/// - **No connection held.** A session holding one is either mid-sequence, in a
///   transaction, or on session pooling. In the first case part of the sequence
///   is already upstream and answering the rest locally would leave a bound
///   portal nobody executes.
/// - **No transaction open.** A hit generates a `ReadyForQuery('I')`, which is
///   only true for a session with nothing open. `M9.18` is the same rule for
///   the simple protocol.
fn facts_for<'a>(
    context: &Context,
    grant: &Grant,
    relay: &Relay,
    message: &pgprox_proto::frontend::FrontendMessage<'a>,
    session: &'a pgprox_session::resume::SessionMemory,
) -> Facts<'a> {
    use pgprox_proto::frontend::FrontendMessage;

    // Before anything else, because off is the default and therefore every
    // node's hot path. `serves` is a read lock and a map lookup.
    if !context
        .cache
        .as_ref()
        .is_some_and(|cache| cache.serves(&grant.tenant))
    {
        return Facts::default();
    }

    // A `Parse` carries its own SQL. A `Bind` names a statement this session
    // prepared, possibly in a round trip of its own against another connection,
    // which is what every driver with a statement cache does.
    let sql = match message {
        FrontendMessage::Parse { sql, .. } => Some(*sql),
        FrontendMessage::Bind { statement, .. } => session
            .statements
            .get(statement)
            .map(|held| held.sql.as_str()),
        _ => None,
    };
    let Some(sql) = sql else {
        return Facts::default();
    };

    let facts = pgprox_cache::SessionFacts::new(
        relay.wrote(),
        relay.pin_reason().is_some(),
        !matches!(relay.session().tx_status(), TxStatus::Idle),
    );
    Facts {
        sql: Some(sql),
        may_begin: !relay.is_holding()
            && pgprox_cache::cacheable(sql, pgprox_route::classify(sql), facts).is_ok(),
    }
}

/// Answers a complete held sequence from the cache, if the cache can.
///
/// Returns whether the client has been answered. On a miss it arms the recording
/// instead, so the answer the replayed sequence comes back with is stored:
/// `belongs_in_payload` filters the pump's copy down to exactly the payload
/// shape ADR 0022 describes, which is why there is no second recorder here.
async fn serve_held<S>(
    wire: &mut Wire<S>,
    context: &Context,
    grant: &Grant,
    live: &mut Live,
) -> Result<bool, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (Some(cache), Some(held)) = (context.cache.as_ref(), live.sequence.as_deref()) else {
        return Ok(false);
    };
    let Some(sql) = held.sql() else {
        return Ok(false);
    };
    let key = key_for(
        grant,
        sql,
        held.params().clone(),
        held.result_formats().clone(),
        &live.session,
    );

    let Some(entry) = cache.get(&key) else {
        // Armed for the answer the replay is about to bring back. A `Sync` is
        // what the pump will be reading when it arrives, and this is the only
        // place that knows the key it belongs under.
        live.pumping.recording = Some(Box::new(Recording {
            key,
            frames: Vec::new(),
            failed: false,
        }));
        return Ok(false);
    };

    // Written straight into the client's buffer, and nothing is written unless
    // the whole thing can be: `assemble` validates the payload before it emits a
    // byte, so a refusal here leaves the buffer as it was and the sequence goes
    // upstream instead.
    let mut assembled = Ok(());
    wire.queue(|out| assembled = held.assemble(&entry.frames, out));
    if assembled.is_err() {
        return Ok(false);
    }

    wire.flush().await?;
    if let Some(held) = live.sequence.as_deref_mut() {
        held.clear();
    }
    Ok(true)
}

/// Sends a held sequence upstream, in the order the client sent it.
///
/// Every frame goes through the relay's own decision and the same statement
/// readiness check a frame arriving now would, because that is where the pin,
/// the route and the connection's record of what it holds are kept up to date.
/// The first frame acquires and the rest travel on what it took.
///
/// A no-op when nothing is held, which is the common case and the reason it is
/// called unconditionally.
async fn replay_held<S>(
    wire: &mut Wire<S>,
    context: &Context,
    grant: &Grant,
    conn: ConnId,
    live: &mut Live,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some(sequence) = live.sequence.as_deref_mut() else {
        return Ok(());
    };

    for (tag, body) in sequence.replay() {
        let Ok(message) = pgprox_proto::frontend::decode(&Frame::new(tag, body)) else {
            // Unreachable: every held frame decoded on its way in, and nothing
            // has touched the bytes since.
            return Err(wire
                .refuse(ClientError::ProtocolViolation(
                    "a held frame stopped decoding",
                ))
                .await);
        };
        // Mapped here rather than stored mapped, because the map is one way: a
        // `Parse` stored under this proxy's own name decodes to a statement no
        // session's map contains, and what pays for that is the connection's
        // record of which statements it holds. `M9.24` found it by running.
        let Some(mapped) = map_statement_name(&message, body, &mut live.session) else {
            return Err(wire
                .refuse(ClientError::ProtocolViolation(
                    "a held frame named a statement this session never parsed",
                ))
                .await);
        };
        let scanned = pgprox_session::relay::scan_of(&message);

        let outcome = decide(
            &mut live.relay,
            live.watch.as_ref(),
            &message,
            scanned.as_ref(),
            context.clock.as_ref(),
        );
        if let Some(reason) = outcome.pinned {
            context.sessions.set_pinned(conn, reason.as_str());
        }
        let ClientAction::Send { acquire, target } = outcome.action else {
            // Unreachable: only a `Parse`, `Bind`, `Describe` or `Execute` is
            // ever held, and the cacheability rule refuses the statements the
            // relay answers itself. Skipped rather than asserted, because a
            // panic here is on a node serving 100k other connections.
            continue;
        };
        if acquire {
            live.serving = target;
        }
        record_statement(context, &message, live.serving);
        if acquire {
            let taken = take_connection(
                wire,
                context,
                grant,
                live.serving,
                conn,
                &mut live.session.params,
            )
            .await?;
            let mut taken = taken;
            invalidate_plans(&mut taken.1, context);
            live.upstream = Some(taken);
            live.relay.acquired(live.serving);
        }

        let Some((_guard, upstream)) = live.upstream.as_mut() else {
            return Err(wire.refuse(NO_CONNECTION).await);
        };
        // A statement the server skips to `Sync` changes nothing (`M97.6`),
        // and one its scan clears cannot touch either memory (`M102.0`).
        let skip = live.pumping.aborted || !may_touch_session(scanned.as_ref());
        touched(upstream, &mut live.session.params, &message, skip);
        send_upstream(
            wire,
            upstream,
            &mut live.pumping,
            &message,
            &mut live.session,
            Frame::new(tag, &mapped),
            // No tail: these frames come from a sequence this proxy held in
            // full, not from a socket, so the body here is the whole body.
            0,
        )
        .await?;
    }

    sequence.clear();
    Ok(())
}

/// The key a statement's answer is stored under.
///
/// One place, so the two protocols cannot come to disagree about what a key is.
///
/// What goes in it is everything the stored bytes depend on, which is a wider
/// set than everything the rows depend on: the store holds the server's reply
/// verbatim, so how the reply was rendered is as much a part of the question as
/// which rows it holds. `search_path` was the only session setting named here
/// until `M78.0`, and it was named for the narrower reason. See ADR 0031.
///
/// A session that set none of them is on the server's defaults, which every
/// session on that backend shares, and the empty string stands for that.
fn key_for(
    grant: &Grant,
    sql: &str,
    params: std::sync::Arc<[u8]>,
    result_formats: std::sync::Arc<[u8]>,
    session: &pgprox_session::resume::SessionMemory,
) -> pgprox_core::cache::CacheKey {
    pgprox_core::cache::CacheKey {
        tenant: grant.tenant.clone(),
        // From the grant rather than from the startup packet. The startup
        // database is what the client asked for; this is what the sidecar
        // resolved it to, which is where the rows actually came from, and it is
        // the same pair `PoolKey` is built from. `M24.4`.
        database: std::sync::Arc::clone(&grant.primary.database),
        user: std::sync::Arc::clone(&grant.primary.user),
        normalized_sql: std::sync::Arc::from(pgprox_cache::normalize(sql)),
        params,
        result_formats,
        // The list and the order are `pgprox-cache`'s, so the rule about which
        // settings reach an answer lives beside the rule about which statements
        // do rather than here.
        settings: std::sync::Arc::from(pgprox_cache::settings_fingerprint(|name| {
            session.params.get(name)
        })),
    }
}

/// What the relay asks a cached entry to live for.
///
/// The longest there is, which is how a caller with no opinion says so: the
/// cache takes the smaller of this and what the tenant is configured for, so
/// asking for forever means asking for exactly the configured TTL. It is not a
/// request to keep anything forever, and the store could not honour one.
const NO_STALENESS_BOUND_HERE: Duration = Duration::MAX;

/// Stores what the server just said, when it may be stored.
///
/// No TTL of its own. The relay knows nothing about how stale a tenant's reads
/// may be, so it says so with [`NO_STALENESS_BOUND_HERE`] and the cache applies
/// the configured one. It used to pass the grant's TTL, which is a credential's
/// lifetime standing in for a staleness bound: two unrelated numbers that
/// happened to both be durations.
fn store_answer(context: &Context, pumping: &mut Pumping) {
    // Taken whatever happens, so a statement that must not be stored cannot
    // leave bytes behind for the next one to pick up.
    let recorded = pumping.recording.take();

    let (Some(cache), Some(recording)) = (context.cache.as_ref(), recorded) else {
        return;
    };
    if recording.failed || recording.frames.is_empty() {
        return;
    }

    cache.put(
        recording.key,
        pgprox_core::cache::CachedResult {
            frames: std::sync::Arc::from(recording.frames.as_slice()),
            ttl: NO_STALENESS_BOUND_HERE,
        },
    );
}

/// Drops a tenant's cached results when it writes.
///
/// Best-effort, and ADR 0021 says so in as many words: this node sees writes
/// that pass through it, needs gossip for writes through another node, and
/// never sees a migration or an operator with psql. The TTL is the guarantee
/// and this is an improvement on it. It is not read-your-writes.
///
/// Conservative in two directions on purpose. Anything the classifier does not
/// call read-only invalidates, including `Unknown`, because that class exists
/// so a construct nobody has taught it yet is treated as a write. And a `Parse`
/// invalidates without waiting to see whether the statement is executed, so a
/// client that prepares a write and abandons it clears the tenant's entries.
///
/// Both cost a miss. The other direction costs a wrong answer, and the
/// asymmetry is the whole argument: over-invalidating wastes a round trip the
/// client was going to make anyway, while under-invalidating serves data the
/// proxy knew was stale.
fn invalidate_on_write(
    context: &Context,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    tenant: &pgprox_core::ids::TenantId,
    session: &pgprox_session::resume::SessionMemory,
) {
    use pgprox_proto::frontend::FrontendMessage;

    // Nothing to do on a node with no cache. The caller has already checked
    // that this tenant is served, so this is the narrower guard of the two and
    // exists because a function that can drop a tenant's results should not
    // depend on where it was called from to be safe.
    let Some(cache) = context.cache.as_ref() else {
        return;
    };

    // A `Parse` carries its own SQL. A `Bind` names a statement this session
    // prepared, possibly long before this write and possibly on another
    // connection this one borrowed. `facts_for` already resolves a `Bind`
    // this way for the serving side of the cache; invalidation needs the
    // same resolution or it never sees the ordinary "prepare once, execute
    // many" pattern at all â€” a write sent as `Bind`/`Execute` with no fresh
    // `Parse` invalidated nothing, and a later read within the TTL was
    // served an answer that predated it. `M90`, cycle 6.
    let sql = match message {
        FrontendMessage::Query { sql } | FrontendMessage::Parse { sql, .. } => Some(*sql),
        FrontendMessage::Bind { statement, .. } => session
            .statements
            .get(statement)
            .map(|held| held.sql.as_str()),
        _ => None,
    };
    let Some(sql) = sql else {
        return;
    };

    if pgprox_route::classify(sql) != pgprox_core::route::StmtClass::ReadOnly {
        cache.invalidate_tenant(tenant);
    }
}

/// Counts a statement, and only a statement.
///
/// A `Query` in the simple protocol and an `Execute` in the extended one are
/// the two frames that run one. Counting every frame counted `Parse`, `Bind`
/// and `Sync` as statements of their own and reported four times the truth;
/// counting acquires counted a whole transaction as one. Both were tried, and
/// both were wrong under a name that said statements.
fn record_statement(
    context: &Context,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    target: pgprox_core::route::RouteTarget,
) {
    use pgprox_proto::frontend::FrontendMessage;

    if matches!(
        message,
        FrontendMessage::Query { .. } | FrontendMessage::Execute { .. }
    ) {
        context.routes.record(target);
    }
}

/// Sends a refusal to the client before passing it on.
///
/// The functions below are about pools and parameters and hold no wire, so
/// they return the refusal and this puts it where the client can read it. A
/// refusal that never reaches the client is a socket that closes for no stated
/// reason, which is what every one of these paths used to do.
async fn told<S, T>(wire: &mut Wire<S>, result: Result<T, ShellError>) -> Result<T, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match result {
        Ok(value) => Ok(value),
        Err(ShellError::Refused(reason)) => Err(wire.refuse(reason).await),
        Err(other) => Err(other),
    }
}

async fn refreshed_backend(
    context: &Context,
    grant: &Grant,
    local: &crate::resolver::Refresh,
    server: &ServerId,
    epoch: u64,
    grant_epoch: u64,
) -> Result<Option<(pgprox_core::auth::Backend, u64)>, ClientError> {
    if grant.is_expired(context.clock.wall()) {
        return Err(ClientError::AuthRefused(
            pgprox_core::error::AuthRejection::TokenExpired,
        ));
    }
    let result = local.backend(grant, server, epoch).await;
    if local_move_changed(context, grant, grant_epoch, Some((server, epoch))) {
        return Ok(None);
    }
    result.map(Some).map_err(Into::into)
}

fn local_move_changed(
    context: &Context,
    grant: &Grant,
    grant_epoch: u64,
    previous: Option<(&ServerId, u64)>,
) -> bool {
    context.primaries.local().is_some()
        && context
            .primaries
            .local_move(&grant.primary.server, grant_epoch)
            .as_ref()
            .map(|(server, epoch)| (server, *epoch))
            != previous
}

fn pool_for_backend(
    context: &Context,
    backend: &pgprox_core::auth::Backend,
    binding: Option<u64>,
    replacement: bool,
) -> pgprox_core::ids::PoolKey {
    if let Some(binding) = binding {
        context.primaries.ensure_watched_binding(backend, binding);
        return context.connector.learn_binding(backend, binding);
    }
    // A legacy replacement needs its own watch and connector entry. Grants
    // borrowed directly from login already have both.
    if replacement {
        context.primaries.ensure_watched(backend);
        context.connector.learn(backend);
    }
    backend.pool_key()
}

/// Takes an upstream connection for this session to use.
async fn borrow(
    context: &Context,
    grant: &Grant,
    target: pgprox_core::route::RouteTarget,
    conn: ConnId,
) -> Result<(UpstreamGuard, Box<Upstreamed<crate::dial::Stream>>), ShellError> {
    // When this acquire began to wait for a primary that is not answering,
    // so every wait it makes shares one deadline. `M111.6`.
    let mut holding = None;
    // When the primary first refused this acquire, and how many times it has
    // since. `M113.0`.
    let mut refusing = Refusing::default();
    let mut renewed = false;
    let grant_epoch = context
        .primaries
        .local()
        .map_or(0, |_| context.sessions.grant_epoch(conn));
    let (backend, guard, taken) = loop {
        // The route decision names a replica by its index in the grant. This
        // is where that becomes a backend, and therefore a pool.
        let moved = context.primaries.local().and_then(|local| {
            context
                .primaries
                .local_move(&grant.primary.server, grant_epoch)
                .map(|(server, epoch)| (local, server, epoch))
        });
        let (backend, binding) = if let Some((local, server, epoch)) = &moved {
            let Some((backend, binding)) = Box::pin(refreshed_backend(
                context,
                grant,
                local,
                server,
                *epoch,
                grant_epoch,
            ))
            .await
            .map_err(ShellError::Refused)?
            else {
                continue;
            };
            (std::borrow::Cow::Owned(backend), Some(binding))
        } else {
            (
                crate::replicas::backend_for(grant, target, &context.primaries),
                None,
            )
        };
        let key = pool_for_backend(
            context,
            &backend,
            binding,
            matches!(backend, std::borrow::Cow::Owned(_)),
        );
        let primary = binding.is_some() || target == pgprox_core::route::RouteTarget::Primary;
        let can_renew = binding.is_some();
        if (primary && context.primaries.hold_primary(&backend.server, can_renew))
            || context.primaries.is_paused(&backend.server)
        {
            Box::pin(hold(context, &backend.server, can_renew, &mut holding)).await?;
            // A hold that ended in a move gives the new primary its own
            // window of retries: it may still be finishing its promotion.
            // Found in review of `M113.0`.
            refusing.restart();
            continue;
        }

        // The refusal travels back to the caller, which holds the wire and
        // tells the client. This function has no wire on purpose: it is about
        // the pool.
        // Only a primary acquire is let go on a move: a replica acquire has
        // nowhere else to go, and `borrow` retries only primaries.
        let moves_with = primary.then_some(&grant.primary.server);
        let mut rejected = false;
        let acquired = fit_connection(context, conn, &key, moves_with, &mut rejected).await;
        let previous = moved.as_ref().map(|(_, server, epoch)| (server, *epoch));
        if local_move_changed(context, grant, grant_epoch, previous) {
            if let Ok((guard, connection)) = acquired {
                drop(connection);
                drop(guard);
            }
            continue;
        }
        if rejected
            && !renewed
            && let (Some(binding), Some((local, _, epoch))) = (binding, moved)
        {
            local.reject_binding(grant, epoch, binding);
            renewed = true;
            continue;
        }
        match acquired {
            Ok((guard, taken)) => break (backend, guard, taken),
            // A primary that will not take a connection, or whose pooled
            // connections are all dead, is one restarting, or one that just
            // went and whose probes will say so. Nothing reached it, so the
            // acquire may wait and try again (`M113.0`); a suspicion turns
            // the wait into the hold above.
            Err(ShellError::Refused(
                refusal @ (ClientError::UpstreamUnreachable { .. } | ClientError::UpstreamClosed),
            )) if primary => {
                if !Box::pin(refusing.wait(context, &backend.server)).await {
                    return Err(ShellError::Refused(refusal));
                }
            }
            Err(err) => return Err(err),
        }
    };

    // Registered while it is held and only while it is held: cancelling a
    // connection that has gone back to the pool cancels a stranger's query.
    context.cancels.hold(
        conn,
        pgprox_session::cancel::Cancellation {
            server: backend.server.clone(),
            key: guard.key().clone(),
            backend_key: taken.backend_key.unwrap_or((0, 0)),
        },
    );
    context
        .sessions
        .set_state(conn, ClientState::Active, context.clock.now());

    Ok((guard, taken))
}

/// How long an acquire waits for a primary that stopped answering, before the
/// client is told what [`failover::hold_expired`] says. `M111.6`, ADR 0034.
///
/// Long enough for the control plane to name a new primary after its own
/// failover, which typically takes ten to thirty seconds; short enough that a
/// driver's own statement timeout is rarely the first to give up.
///
/// [`failover::hold_expired`]: pgprox_session::failover::hold_expired
const HOLD_DEADLINE: Duration = Duration::from_secs(30);

/// How often a held acquire looks again.
const HOLD_POLL: Duration = Duration::from_millis(100);

/// How long an acquire refused by a primary that is *not* suspect goes on
/// trying it before the client is told. `M113.0`.
///
/// A restart refuses connections for well under a second (`57P03`, then
/// nothing listening), and crash recovery for a few. Refused for longer, a
/// primary that has gone stops answering its probes too, becomes suspect,
/// and the acquire is held for [`HOLD_DEADLINE`] instead. What this bounds is
/// the other case: a primary that answers its probes and still refuses this
/// pool, a refusal that will not pass by waiting, which costs this much
/// delay before the client hears it.
const REFUSAL_GRACE: Duration = Duration::from_secs(10);

/// The first wait between tries at a refusing primary; each doubles, to
/// [`REFUSAL_RETRY_MAX`].
const REFUSAL_RETRY_FIRST: Duration = Duration::from_millis(50);

/// The longest wait between tries at a refusing primary.
const REFUSAL_RETRY_MAX: Duration = Duration::from_secs(1);

/// An acquire's tries at a primary that refused it. `M113.0`, ADR 0034.
///
/// Before this, a refusal waited [`HOLD_POLL`]-by-poll up to one and a half
/// seconds for the primary to become suspect and was otherwise passed on:
/// the session closed with `08006`. A restart is over in a fifth of a second
/// and never makes a primary suspect, so every session whose next
/// transaction arrived during one was closed, 41 of 40 clients in the
/// failover run (`run-2026-12-10-failover.md`), each after the restart had
/// already finished. Waiting is safe for the reason the hold is: nothing was
/// sent.
#[derive(Debug, Default)]
struct Refusing {
    /// The first refusal of this acquire, never reset: the overall bound.
    first: Option<tokio::time::Instant>,
    /// The first refusal by `server`, the one being tried now.
    since: Option<tokio::time::Instant>,
    server: Option<ServerId>,
    tries: u32,
}

impl Refusing {
    /// Starts the grace again, for a primary the acquire has just been moved
    /// to. The overall bound stays.
    fn restart(&mut self) {
        self.since = None;
        self.server = None;
        self.tries = 0;
    }

    /// Waits before the next try. `false` once [`REFUSAL_GRACE`] has passed
    /// since `server` first refused with it not suspect, once
    /// [`REFUSAL_GRACE`] and [`HOLD_DEADLINE`] together have passed since the
    /// acquire was first refused at all, or when the node is going away: the
    /// caller passes the refusal on.
    ///
    /// The overall bound was added in review: a primary flapping between
    /// suspect and answering could otherwise keep an acquire trying for as
    /// long as it flapped, since a suspect primary is never given up on here
    /// and the hold's own deadline is checked only where the loop sees it
    /// suspect.
    async fn wait(&mut self, context: &Context, server: &ServerId) -> bool {
        let now = tokio::time::Instant::now();
        if self.server.as_ref() != Some(server) {
            self.restart();
            self.server = Some(server.clone());
        }
        let first = *self.first.get_or_insert(now);
        let since = *self.since.get_or_insert(now);
        if context.closing.fired() || context.draining.fired() {
            return false;
        }
        if now.duration_since(first) >= REFUSAL_GRACE + HOLD_DEADLINE {
            return false;
        }
        if now.duration_since(since) >= REFUSAL_GRACE && !context.primaries.is_suspect(server) {
            return false;
        }
        let pause = REFUSAL_RETRY_FIRST
            .saturating_mul(1 << self.tries.min(5))
            .min(REFUSAL_RETRY_MAX);
        self.tries = self.tries.saturating_add(1);
        tokio::time::sleep(pause).await;
        true
    }
}

/// Waits while `server` is suspect or paused (`M111.7`): until it answers
/// again or is resumed, until an override
/// moves something, or until the hold's deadline, which is
/// [`ShellError::UpstreamLost`] with no connection held, the relay's sign
/// for a hold that expired. `M111.6`.
///
/// Polled rather than woken, deliberately: a suspect primary is rare, the
/// poll is two atomic loads, and a notification would put a waker in every
/// session's future for a path almost none of them take.
async fn hold(
    context: &Context,
    server: &ServerId,
    can_renew: bool,
    holding: &mut Option<tokio::time::Instant>,
) -> Result<(), ShellError> {
    let deadline = *holding.get_or_insert_with(|| tokio::time::Instant::now() + HOLD_DEADLINE);
    let generation = context.primaries.generation();
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(ShellError::UpstreamLost);
        }
        tokio::time::sleep(HOLD_POLL).await;
        // A node that is draining or closing stops holding, so the client is
        // told before the grace runs out rather than cut off. Found in review.
        if context.closing.fired() || context.draining.fired() {
            return Err(ShellError::UpstreamLost);
        }
        let waits = context.primaries.hold_primary(server, can_renew)
            || context.primaries.is_paused(server);
        if context.primaries.generation() != generation || !waits {
            return Ok(());
        }
    }
}

/// Takes connections from the pool until one is fit to use.
///
/// `M20.5`. Nothing reads a pooled connection while it is idle, so a server
/// that went away between borrowers is discovered here or not at all. Without
/// this, the client's own query was what discovered it, and what the client saw
/// was its statement failing on a connection that was already dead when it
/// arrived.
///
/// A connection that fails the check is dropped rather than returned:
/// `UpstreamGuard` discards unless `recycle` was called, so letting it go
/// is what closes it.
///
/// # Why more than one attempt
///
/// The condition that produces one dead connection produces all of them. A
/// database restart or a failover leaves the whole warm pool stale, and a
/// client that got one retry would meet the second corpse. The bound exists
/// because a pool that is somehow always unfit must become a refusal the client
/// is told about rather than a loop, and because `acquire` already has the
/// deadline that makes waiting finite.
const FITNESS_ATTEMPTS: usize = 4;

/// Turns a pool failure into what the client is told, logging what it is not.
///
/// `PoolError::ConnectFailed` carries an operator-facing reason and
/// `ClientError` deliberately has nowhere to put one, because a `String` on
/// that type is 24 bytes in every session future and the budget has eight to
/// spare. So the reason is written here, at the one boundary where it would
/// otherwise be dropped.
///
/// `M80.0`. Before it, that reason went nowhere *and* the error it became said
/// "upstream is at its connection cap of 0", so an operator watching a fleet
/// that could not reach its database read a capacity problem in the log and had
/// nothing anywhere naming the certificate, the hostname or the route that was
/// actually wrong. One line at `warn` is the whole diagnosis.
///
/// Only the dial case logs. A cap and a timeout are already fully described by
/// the error they become, and a line per refusal on a fleet that is genuinely
/// full is a log nobody can read.
fn why_upstream_failed(err: pgprox_core::pool::PoolError) -> ClientError {
    if let pgprox_core::pool::PoolError::ConnectFailed { server, reason } = &err {
        tracing::warn!(
            %server,
            %reason,
            "could not open an upstream connection; the client is told to retry"
        );
    }
    err.into()
}

/// Waits for a pool slot, and gives up on it if an override moves this
/// acquire's primary meanwhile. `M113.3`.
///
/// A primary that vanished with every pool slot in use leaves each slot held
/// by a request waiting out `TCP_USER_TIMEOUT`, and the next acquire for that
/// pool waited behind them for thirty seconds, though the override naming
/// the new primary landed within five: in the failover run's worst vanish
/// round, writes stopped for the whole thirty and 21 clients were closed when
/// the slots finally freed onto a host that still did not answer. Given up
/// on, the acquire is a refusal of the kind `borrow` waits out, so it goes
/// round again and finds the new primary.
///
/// `moves_with` is the grant's own primary, for a primary acquire, and
/// `None` for a replica one, which is never let go. The override generation
/// is node-wide, so a change is only a hint: the acquire gives up only if
/// its own primary now resolves to a server other than the one this pool
/// dials. Found in review: on the generation alone, any tenant's failover
/// let go of every waiting acquire on the node, replicas included.
///
/// Poll the topology listener only when the checkout suspends.
async fn acquire_unless_moved(
    context: &Context,
    key: &pgprox_core::ids::PoolKey,
    on_miss: impl FnMut() -> std::time::Instant,
    moves_with: Option<&ServerId>,
    rejected: &mut bool,
) -> Result<(UpstreamGuard, Option<Box<Upstreamed<crate::dial::Stream>>>), ShellError> {
    let acquire = context.pool.lease(key, on_miss);
    let report = |err| {
        *rejected = pgprox_session::connect::password_rejected(&err);
        ShellError::Refused(why_upstream_failed(err))
    };
    let Some(original) = moves_with else {
        return acquire.await.map_err(report);
    };
    let generation = context.primaries.generation();
    let moved = async {
        let mut generation = generation;
        loop {
            let changed = context.primaries.changed();
            let now = context.primaries.generation();
            if now == generation {
                changed.await;
                continue;
            }
            generation = now;
            let goes_to = context
                .primaries
                .current_server(original)
                .unwrap_or_else(|| original.clone());
            if goes_to != *key.server() {
                return;
            }
        }
    };
    tokio::select! {
        biased;
        acquired = acquire => {
            if context.primaries.generation() != generation && context.primaries.current_server(original).as_ref().unwrap_or(original) != key.server() {
                if let Ok((guard, socket)) = acquired {
                    drop(socket);
                    drop(guard);
                }
                return Err(ShellError::Refused(ClientError::UpstreamClosed));
            }
            acquired.map_err(report)
        }
        () = moved => Err(ShellError::Refused(ClientError::UpstreamClosed)),
    }
}

async fn fit_connection(
    context: &Context,
    conn: ConnId,
    key: &pgprox_core::ids::PoolKey,
    moves_with: Option<&ServerId>,
    rejected: &mut bool,
) -> Result<(UpstreamGuard, Box<Upstreamed<crate::dial::Stream>>), ShellError> {
    // Set the first time this has to wait, and kept for every attempt after.
    let mut deadline = None;
    for attempt in 0..FITNESS_ATTEMPTS {
        let on_miss = || {
            *deadline.get_or_insert_with(|| {
                let now = context.clock.now();
                context.sessions.set_state(conn, ClientState::Waiting, now);
                now + context.acquire_timeout
            })
        };
        let (guard, taken) =
            acquire_unless_moved(context, key, on_miss, moves_with, rejected).await?;
        let mut taken = taken.ok_or(ShellError::Disconnected)?;

        if !taken.unfit().await {
            return Ok((guard, taken));
        }

        // Dropped in this order for the reason `release` has one: the payload
        // is the socket and the guard is the pool's accounting for it, and a
        // slot freed before its socket is a slot another session can fill while
        // the upstream is still counting the old one.
        drop(taken);
        drop(guard);
        tracing::debug!(
            attempt,
            "an idle upstream connection had unread bytes or had closed, taking another"
        );
    }

    Err(ShellError::Refused(ClientError::UpstreamClosed))
}

/// What a client is told when the relay reached a frame with nothing to send
/// it on.
///
/// Unreachable as the code stands: every path that gets that far has either
/// taken a connection or returned. It is a refusal rather than an unwrap
/// because the alternative to being told is a socket that closes with nothing
/// on it, which is the hardest kind of bug to report.
const NO_CONNECTION: ClientError =
    ClientError::ProtocolViolation("a message arrived with no connection to send it on");

/// Sends one client frame to the server, or answers the client directly.
///
/// Split out of the relay loop because it is a step of its own: the
/// connection's record of what it holds has to agree with what the frame is
/// about to assume, before anything crosses.
///
/// Returns false when the frame was answered here and nothing went upstream,
/// which happens for a `Parse` naming a statement the connection already
/// holds: Postgres refuses a second `Parse` under a name it has, and the
/// client is owed a `ParseComplete` that is true either way.
async fn send_upstream<S>(
    wire: &mut Wire<S>,
    upstream: &mut Upstreamed<crate::dial::Stream>,
    pumping: &mut Pumping,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    session: &mut pgprox_session::resume::SessionMemory,
    onward: Frame<'_>,
    tail: usize,
) -> Result<bool, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let left = queue_upstream(wire, upstream, pumping, message, session, onward, tail);
    finish_upstream(wire, upstream, message, left, tail).await
}

/// What [`queue_upstream`] left for an `await` to finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Onward {
    /// A deferred Bind has lost its mapping. Never send a private name.
    MissingStatement,
    /// Answered here and nothing went upstream; the frame's tail is gone too.
    Answered,
    /// Answered here, with the frame's tail still on the client's socket.
    AnsweredWithTail,
    /// Queued upstream, and held there for the client's next frame.
    Held,
    /// Queued upstream, and the connection has to be sent what is queued.
    Flush,
    /// Queued upstream up to the part of the body still on the client's
    /// socket.
    Tail,
}

fn invalidate_plans(upstream: &mut Upstreamed<crate::dial::Stream>, context: &Context) {
    let count = upstream.statements.adaptive.invalidate();
    if count > 0 {
        context
            .routes
            .invalidated
            .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Only a leading Parse on a fresh checkout can receive an immediate reply.
/// A later Parse must stay behind all earlier replies, including errors.
fn adaptive_parse<S: AsyncRead + AsyncWrite + Unpin>(
    wire: &mut Wire<S>,
    live: &mut Live,
    context: &Context,
    conn: ConnId,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    scanned: Option<pgprox_route::Scanned>,
    leading: bool,
) -> bool {
    use pgprox_pool::statements::Admission;
    use pgprox_proto::frontend::{FrontendMessage as Message, Target};
    use std::sync::atomic::Ordering::Relaxed;

    let Some((_, upstream)) = live.upstream.as_mut() else {
        return false;
    };
    match message {
        Message::Parse {
            statement: "",
            sql,
            param_types,
        } if leading
            && !live.pumping.aborted
            && live.pumping.owed.settled()
            && live.relay.pin_reason().is_none()
            && live.relay.session().tx_status() == TxStatus::Idle
            && scanned.is_some_and(|s| s.class == pgprox_core::route::StmtClass::ReadOnly)
            && !may_touch_session(scanned.as_ref()) =>
        {
            let plans = &mut upstream.statements.adaptive;
            let removed = plans.checkout(conn);
            if removed > 0 {
                context
                    .routes
                    .invalidated
                    .fetch_add(removed as u64, Relaxed);
            }
            match plans.admit(
                sql,
                param_types,
                context.unnamed_prepare_threshold,
                context.unnamed_plan_slots,
            ) {
                Admission::Cold => return false,
                Admission::Reuse => {
                    context.routes.reused.fetch_add(1, Relaxed);
                    upstream.statements.forget_unnamed();
                    wire.queue(|out| empty_frame(out, pgprox_proto::frame::Tag::PARSE_COMPLETE));
                    return true;
                }
                Admission::Promote { replace, evicted } => {
                    if replace && let Some(slot) = plans.active() {
                        upstream
                            .wire
                            .queue(|out| pgprox_proto::encode_frontend::close_statement(out, slot));
                        live.pumping.swallow += 1;
                    }
                    if evicted {
                        context.routes.evicted.fetch_add(1, Relaxed);
                    }
                    context.routes.promoted.fetch_add(1, Relaxed);
                    upstream.statements.forget_unnamed();
                }
            }
        }
        Message::Sync => upstream.statements.adaptive.end(),
        Message::Bind { statement: "", .. }
        | Message::Describe { .. }
        | Message::Execute { portal: "", .. }
        | Message::Flush
        | Message::Close {
            target: Target::Portal,
            ..
        } if !leading => {}
        _ => invalidate_plans(upstream, context),
    }
    false
}

/// Insert the backend name directly into the outgoing prefix. The uninspected
/// Bind payload still travels through the normal borrowed-slice relay.
fn adaptive_offset(message: &pgprox_proto::frontend::FrontendMessage<'_>) -> Option<usize> {
    use pgprox_proto::frontend::{FrontendMessage as Message, Target};
    match message {
        Message::Parse { statement: "", .. } => Some(0),
        Message::Bind {
            statement: "",
            portal,
        } => Some(portal.len() + 1),
        Message::Describe {
            target: Target::Statement,
            name: "",
        } => Some(1),
        _ => None,
    }
}

/// The `await`-free part of [`send_upstream`]: the bookkeeping, and every
/// byte that has already arrived queued for the server.
///
/// `M107.7`. Four of an extended-protocol transaction's five frames are
/// queued and held for the next, and building and polling an `async fn` to do
/// that cost more than the work. The relay loop calls this, and awaits
/// [`finish_upstream`] only for what it leaves.
fn queue_upstream<S>(
    wire: &mut Wire<S>,
    upstream: &mut Upstreamed<crate::dial::Stream>,
    pumping: &mut Pumping,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    session: &mut pgprox_session::resume::SessionMemory,
    onward: Frame<'_>,
    tail: usize,
) -> Onward
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // `DISCARD ALL` deallocates every prepared statement on the connection this
    // is about to go to, so both maps have to hear about it. Here rather than
    // beside the parameter half in `observe`, because this is the first point
    // where the connection it will run on is known: `observe` sees the frame
    // before a connection has been acquired.
    //
    // Before the statement is forwarded, not after. Over-clearing costs a
    // re-prepare and under-clearing produces "prepared statement does not
    // exist" on a connection the proxy thought was warm, so the safe direction
    // is to forget early. `M15.3` argued that and `M16.7` connected it.
    let skipped = pumping.aborted;
    if let pgprox_proto::frontend::FrontendMessage::Query { sql }
    | pgprox_proto::frontend::FrontendMessage::Parse { sql, .. } = message
        && !skipped
    {
        pgprox_session::resume::observe_statement(
            &mut session.statements,
            &mut upstream.statements,
            sql,
        );
    }

    // The protocol form of the same thing, and here for the same reason: this
    // is the first point where the connection the `Close` is about to reach is
    // known. The name has already been rewritten into `onward` by `observe`, so
    // dropping the session's entry now cannot leave the frame untranslatable.
    if let pgprox_proto::frontend::FrontendMessage::Close {
        target: pgprox_proto::frontend::Target::Statement,
        name,
    } = message
        && !skipped
    {
        pgprox_session::resume::on_close(&mut session.statements, &mut upstream.statements, name);
    }

    // A `Parse` or a `Bind` names a statement the connection this session was
    // just lent may never have seen, or may already hold.
    // Not while the server is skipping: see `Pumping::aborted`.
    let adaptive =
        adaptive_offset(message).filter(|_| upstream.statements.adaptive.active().is_some());
    let named = statement_of(message, session);
    let bind = match message {
        pgprox_proto::frontend::FrontendMessage::Bind { portal, statement }
            if !statement.is_empty() =>
        {
            let Some(prepared) = named else {
                return Onward::MissingStatement;
            };
            Some((portal.len() + 1, statement.len(), prepared.global.as_str()))
        }
        _ => None,
    };
    let ready = if skipped || adaptive.is_some() {
        Statement::Nothing
    } else {
        ready_statement(upstream, message, session, named)
    };
    match ready {
        Statement::Nothing => {}
        Statement::Prepared(swallow) => pumping.swallow += swallow,
        Statement::AlreadyPrepared => {
            wire.queue(|out| out.extend_from_slice(&[b'1', 0, 0, 0, 4]));
            // Nothing goes upstream, but the rest of this message is still on
            // the client's socket and has to leave it, or the next header is
            // read from inside this body. Unreachable today, because only a
            // `Parse` reaches this arm and a `Parse` is never streamed, and
            // here anyway because the reason it is unreachable lives in another
            // function.
            if stream_buffered(wire, &mut upstream.wire, tail, true) {
                return Onward::Answered;
            }
            return Onward::AnsweredWithTail;
        }
    }

    // Statement name mapped, nothing else touched.
    //
    // The length is what arrived plus what rewriting did to it, not the length
    // of the buffer: `onward` may be a prefix with the rest still on the
    // client's socket, and `rewrite` changes the size of the part that is here.
    // Writing the buffer's length would announce a short message and then send
    // a long one.
    //
    // Header and body in one `queue`, so the write buffer is found and grown
    // once per frame rather than twice. `M110.2`.
    upstream.wire.queue(|out| {
        let body = onward.body();
        let replacement =
            bind.or_else(|| Some((adaptive?, 0, upstream.statements.adaptive.active()?)));
        if let Some((offset, old_len, slot)) = replacement {
            queue_statement_name(out, onward, tail, offset, old_len, slot);
        } else {
            put_header(out, onward.tag(), body.len() + tail);
            out.extend_from_slice(body);
        }
    });
    // Before the tail, which only moves bytes: what is owed an answer is the
    // same whichever side of it this is counted on.
    pumping.owed.sent(message);
    if !stream_buffered(wire, &mut upstream.wire, tail, false) {
        return Onward::Tail;
    }
    // One write per sequence rather than one per frame. A driver sends
    // `Parse`/`Bind`/`Describe`/`Execute`/`Sync` in one packet, and flushing
    // each made five sends where the server needs one: on loopback every send
    // is a segment through the TCP stack and a wakeup of the backend, and the
    // read-only flood measured 6.2 sends per transaction against pgbouncer's
    // 1.9. Held only while the client's next frame is already buffered, so
    // nothing here can wait with bytes queued; the relay loop flushes before
    // any read that could.
    if holds_for_next(message, wire) {
        Onward::Held
    } else {
        Onward::Flush
    }
}

/// Write the decoded name field directly into the upstream buffer. Keep
/// its terminator, the portal and the untouched parameter suffix. The
/// streamed tail counts towards the header but stays on the input wire.
fn queue_statement_name(
    out: &mut Vec<u8>,
    frame: Frame<'_>,
    tail: usize,
    offset: usize,
    old_len: usize,
    slot: &str,
) {
    let (prefix, rest) = frame.body().split_at(offset);
    put_header(
        out,
        frame.tag(),
        frame.body().len() - old_len + slot.len() + tail,
    );
    out.extend_from_slice(prefix);
    out.extend_from_slice(slot.as_bytes());
    out.extend_from_slice(&rest[old_len..]);
}

/// Finishes what [`queue_upstream`] left: the part of a body still on the
/// client's socket, and the write. Returns whether the frame went upstream.
async fn finish_upstream<S>(
    wire: &mut Wire<S>,
    upstream: &mut Upstreamed<crate::dial::Stream>,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    left: Onward,
    tail: usize,
) -> Result<bool, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match left {
        Onward::MissingStatement => {
            return Err(wire
                .refuse(ClientError::ProtocolViolation(
                    "a statement name this session never parsed",
                ))
                .await);
        }
        Onward::Answered => return Ok(false),
        Onward::AnsweredWithTail => {
            stream_body(wire, &mut upstream.wire, tail, true).await?;
            return Ok(false);
        }
        Onward::Held => return Ok(true),
        Onward::Flush => {}
        Onward::Tail => {
            if tail >= STREAM_FLUSH {
                if stream_large(wire, &mut upstream.wire, tail, true).await? {
                    return Err(ShellError::UpstreamLost);
                }
            } else {
                stream_body(wire, &mut upstream.wire, tail, false).await?;
            }
            if holds_for_next(message, wire) {
                return Ok(true);
            }
        }
    }
    // The client's frame has been read in full by here, so a failed write is
    // one the relay can recover from. `M111.5`.
    upstream.wire.flush().await.map_err(upstream_fault)?;
    Ok(true)
}

/// Whether a frame just queued upstream may wait for the client's next one.
///
/// Only a frame in the middle of a sequence, since anything that ends one is
/// owed an answer, and only when the next frame is already buffered, since
/// otherwise the relay would block on the client with the server waiting on
/// bytes this proxy holds.
fn holds_for_next<S>(message: &pgprox_proto::frontend::FrontendMessage<'_>, wire: &Wire<S>) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    awaits_more(message) && wire.has_frame()
}

/// Whether the client will send more before it expects an answer.
///
/// True for the frames in the middle of an extended-query sequence, false for
/// the ones that end one: `Sync` and `Flush` both make the server answer, and
/// a simple `Query` is a sequence of one.
///
/// Reading back after every frame instead would deadlock exactly like the
/// copy-in did, with the proxy waiting for the server and the server waiting
/// for the rest of the sequence.
///
/// `Flush` is included as an ending because a client that sends one is waiting
/// on the answer to what it has sent so far, which is the whole reason the
/// message exists.
fn awaits_more(message: &pgprox_proto::frontend::FrontendMessage<'_>) -> bool {
    use pgprox_proto::frontend::FrontendMessage as Message;

    matches!(
        message,
        Message::Parse { .. }
            | Message::Bind { .. }
            | Message::Describe { .. }
            | Message::Execute { .. }
            | Message::Close { .. }
    )
}

/// What had to happen before a `Parse` or a `Bind` could be forwarded.
enum Statement {
    /// Not a statement-bearing frame.
    Nothing,
    /// The connection is ready, and this many replies are not the client's.
    Prepared(usize),
    /// The connection already holds it, so the client's `Parse` must not go.
    AlreadyPrepared,
}

/// Brings the connection up to what this frame is about to assume.
///
/// A `Bind` for a statement the connection does not hold gets the `Parse`
/// first. A `Parse` for one it already holds gets nothing, because Postgres
/// refuses a second `Parse` under a name it holds and the caller answers the
/// client itself.
fn ready_statement(
    upstream: &mut Upstreamed<crate::dial::Stream>,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    session: &pgprox_session::resume::SessionMemory,
    named: Option<&pgprox_pool::statements::PreparedStatement>,
) -> Statement {
    use pgprox_proto::frontend::FrontendMessage as Message;

    // The unnamed statement, which has no global name and is not one of the
    // statements the connection holds. `M20.6`. It belongs to whichever
    // connection last parsed it, and a session that moved between the `Parse`
    // and the `Bind` has to have it parsed again on the new one.
    if let Some(unnamed) = unnamed_statement(message, session) {
        if !prepare_unnamed(message, &unnamed.global, &mut upstream.statements) {
            return Statement::Nothing;
        }
        upstream.wire.queue(|out| {
            pgprox_proto::encode_frontend::parse_typed(out, "", &unnamed.sql, &unnamed.param_types);
        });
        return Statement::Prepared(1);
    }

    let Some(prepared) = named else {
        return Statement::Nothing;
    };
    let global = &prepared.global;
    let parse = matches!(message, Message::Parse { .. });
    // A hit must refresh the LRU tick too. A miss reserves the new slot
    // before we queue any evictions and the replacement Parse.
    let pgprox_pool::statements::Preparation::Replay { evict } =
        upstream.statements.prepare_for(global)
    else {
        return if parse {
            Statement::AlreadyPrepared
        } else {
            Statement::Prepared(0)
        };
    };
    if !evict.is_empty() {
        upstream.wire.queue(|out| {
            for victim in &evict {
                pgprox_proto::encode_frontend::close_statement(out, victim.as_str());
            }
        });
    }
    if parse {
        return Statement::Prepared(evict.len());
    }
    let swallow = evict.len() + 1;
    // With the types the client declared. `M94.0`: replayed without them, the
    // server infers its own and prepares a different statement under this
    // name.
    upstream.wire.queue(|out| {
        pgprox_proto::encode_frontend::parse_typed(
            out,
            global.as_str(),
            &prepared.sql,
            &prepared.param_types,
        );
    });
    Statement::Prepared(swallow)
}

/// Whether a `Parse` of the unnamed statement has to be sent before this frame.
///
/// Records what the connection ends up holding either way, which is why it takes
/// the map rather than borrowing it: the answer and the bookkeeping are one
/// decision and a caller that did one without the other is the bug.
///
/// `M22.4`. This was three arms inside `ready_statement`, which takes an
/// `Upstreamed` and therefore a socket, so the only tests that could reach it
/// were end-to-end ones and none of them covered the branch that matters.
/// `holds_unnamed` replaced by `true` survived, and that mutant is a session
/// that moved connections binding against whatever the previous borrower left
/// unnamed: not an error, the wrong query's rows. Split out so the decision can
/// be tested without a socket, which is what `docs/internal/standards/testing.md` now says to
/// do and what `M22.7` wrote down.
fn prepare_unnamed(
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    global: &pgprox_pool::statements::GlobalName,
    held: &mut pgprox_pool::statements::ConnectionStatements,
) -> bool {
    use pgprox_proto::frontend::FrontendMessage as Message;

    // The client's own `Parse` is about to go, so the connection ends up with
    // it either way and nothing is owed. By the name the session already
    // holds, rather than by hashing the SQL again: `M102.1`.
    let already = matches!(message, Message::Parse { .. }) || held.holds_unnamed_named(global);
    held.note_unnamed_named(global);
    // Re-parsing rather than refusing, and legal: a `Parse` of the unnamed
    // statement replaces whatever was there, so unlike a named one it cannot
    // collide with itself.
    !already
}

/// The SQL of the unnamed statement, when this message is about it.
///
/// `M20.6`. Separated from [`statement_of`] because the unnamed statement has no
/// global name and is not one of the statements a connection holds: it is
/// replaced rather than added to, and asking the `held` map about it would put
/// something the server does not keep under a cap that decides what it evicts.
fn unnamed_statement<'a>(
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    session: &'a pgprox_session::resume::SessionMemory,
) -> Option<&'a pgprox_pool::statements::PreparedStatement> {
    if !named_statement(message)?.is_empty() {
        return None;
    }
    session.statements.get("")
}

/// The name of the prepared statement a frame is about, if it is about one.
///
/// A `Describe` of a statement is one, and was missed. `M97.5`, from psql's
/// `\gdesc` in the `psql` regression test: it parses the unnamed statement and
/// syncs, then describes it and syncs again. Between the two syncs the session
/// is idle and its connection goes back, so the `Describe` can reach a
/// connection that never saw the `Parse`, and the server answers "unnamed
/// prepared statement does not exist". The same for a named statement, on a
/// connection that does not hold it. Read here, the `Describe` gets the `Parse`
/// first, as a `Bind` does.
fn named_statement<'m>(message: &pgprox_proto::frontend::FrontendMessage<'m>) -> Option<&'m str> {
    use pgprox_proto::frontend::{FrontendMessage as Message, Target};

    match *message {
        Message::Parse { statement, .. } | Message::Bind { statement, .. } => Some(statement),
        Message::Describe {
            target: Target::Statement,
            name,
        } => Some(name),
        _ => None,
    }
}

/// The named statement a `Parse`, a `Bind` or a statement `Describe` uses, as this
/// proxy calls it.
fn statement_of<'a>(
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    session: &'a pgprox_session::resume::SessionMemory,
) -> Option<&'a pgprox_pool::statements::PreparedStatement> {
    let name = named_statement(message)?;
    if name.is_empty() {
        return None;
    }
    session.statements.get(name)
}

/// Decodes one client frame and records what it does to the session.
///
/// Two steps rather than one, and they fail differently, which is why the error
/// comes back rather than a bare `None`: a frame this proxy cannot decode is not
/// the same problem as a `Bind` naming a statement this session never parsed,
/// and an operator reading the log needs to know which.
/// A decoded frame, the bytes to send on for it, and the one scan of its SQL.
type Decoded<'a> = (
    pgprox_proto::frontend::FrontendMessage<'a>,
    Cow<'a, [u8]>,
    Option<pgprox_route::Scanned>,
);

// Always, measured: fat LTO kept this a call from the relay loop, five a
// `pgbench` transaction, and returning the decoded tuple through memory cost
// about a hundred instructions of moves. `#[inline]` alone did not change
// that. `M110.3`.
#[allow(clippy::inline_always)]
#[inline(always)]
fn decoded<'a>(
    tag: pgprox_proto::frame::Tag,
    body: &'a [u8],
    session: &mut pgprox_session::resume::SessionMemory,
) -> Result<Decoded<'a>, ClientError> {
    let frame = Frame::new(tag, body);
    let message = pgprox_proto::frontend::decode(&frame)
        .map_err(|_| ClientError::ProtocolViolation("undecodable message"))?;
    // Once, here, for every reader of the statement's text that follows: the
    // parameter memories, the pin rule and the router. `M102.0`. And not at
    // all for a `Parse` of exactly the statement this name already holds,
    // whose scan was kept with it. `M107.10`.
    let kept = match message {
        pgprox_proto::frontend::FrontendMessage::Parse {
            statement,
            sql,
            param_types,
        } => session.statements.scan_of(statement, sql, param_types),
        _ => None,
    };
    let scanned = match kept {
        Some((class, facts)) => Some(pgprox_route::Scanned { class, facts }),
        None => pgprox_session::relay::scan_of(&message),
    };
    let outgoing = observe(&message, body, session).ok_or(ClientError::ProtocolViolation(
        "a statement name this session never parsed",
    ))?;
    if kept.is_none()
        && let (pgprox_proto::frontend::FrontendMessage::Parse { statement, .. }, Some(scan)) =
            (&message, scanned)
    {
        session
            .statements
            .note_scan(statement, (scan.class, scan.facts));
    }
    Ok((message, outgoing, scanned))
}

/// Maps the name of the prepared statement this frame names.
///
/// What the frame does to the session's settings is recorded later, by
/// [`touched`], once a connection is held: see there for why not here.
fn observe<'a>(
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    body: &'a [u8],
    session: &mut pgprox_session::resume::SessionMemory,
) -> Option<Cow<'a, [u8]>> {
    map_statement_name(message, body, session)
}

/// Whether a frame's statements may change session parameters, as far as its
/// scan can tell. No scan means nothing is known, so the readers run.
fn may_touch_session(scanned: Option<&pgprox_route::Scanned>) -> bool {
    scanned.is_none_or(|scanned| scanned.facts.may_touch_session())
}

/// Gives the borrowed connection back at a transaction boundary.
///
/// Everything that has to happen exactly once per transaction, in the order it
/// has to happen in: the write position is read while a connection to the
/// primary is still held, the connection goes back, and only then is the guard
/// marked clean.
async fn release(
    live: &mut Live,
    context: &Context,
    conn: ConnId,
    replicas: bool,
) -> Result<(), ShellError> {
    let (held, relay) = (&mut live.upstream, &mut live.relay);
    // A grant with no replicas reads only from the primary, so there is no
    // replica a read could reach before it replayed the write and no position
    // worth a round trip. `M109.3`: every write transaction paid one, a
    // `SELECT pg_current_wal_insert_lsn()` after its `COMMIT`, for a watermark
    // nothing compared against.
    if !replicas && relay.wrote() {
        relay.settle_write_without_replicas();
    }

    // Before the connection goes back, and only when the transaction wrote:
    // the position has to come from the primary, and this is the last moment a
    // connection to it is held. A failure leaves the watermark where it was,
    // so the session keeps reading from the primary rather than from a replica
    // that may not have the write.
    if relay.wrote()
        && let Some((_, upstream)) = held.as_mut()
        // Boxed here rather than at the caller, so the transactions that
        // wrote nothing, which are most of them, allocate nothing to be given
        // back. `M102.5`.
        && let Ok(lsn) = Box::pin(pgprox_session::probe::primary_lsn(&mut upstream.wire)).await
    {
        relay.record_write(lsn);
    }

    let (guard, upstream) = held.take().ok_or(ShellError::Disconnected)?;
    // Clear the cancellation target before making the socket available.
    context.cancels.release(conn);
    guard.recycle(upstream);
    context.sessions.count_transaction();
    context
        .sessions
        .set_state(conn, ClientState::Idle, context.clock.now());
    relay.released();
    Ok(())
}

/// Puts this proxy's name for a prepared statement into the frame.
///
/// The client's own name is private to its connection here: two sessions may
/// both call one `s1`, and a session's `s1` is bound on whichever connection
/// the pool lends it next. What goes on the wire is derived from the SQL, so
/// two sessions preparing the same statement share one server-side name.
///
/// `None` means the frame cannot be forwarded: a `Bind` for something this
/// session never parsed, or a body whose name field could not be found. Both
/// are refusals rather than pass-throughs, because forwarding either would
/// send a private name to a server that has never seen it.
///
/// Borrowed when nothing changes, which is every frame but a named `Parse`,
/// `Describe` or `Close`. `M104.2`: every frame was copied here, five
/// allocations per extended-protocol transaction for bytes that went out as
/// they came in.
fn map_statement_name<'a>(
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    body: &'a [u8],
    session: &mut pgprox_session::resume::SessionMemory,
) -> Option<Cow<'a, [u8]>> {
    use pgprox_proto::frontend::FrontendMessage as Message;
    use pgprox_proto::rewrite;

    match message {
        // The unnamed statement keeps its own name, which is no name. `M20.6`:
        // renaming it made it a named one, and the two are different things.
        // The unnamed statement is replaced by the next `Parse` of it and does
        // not survive a `Close`; a named one persists until it is closed, so
        // every one-shot query a driver sent through the unnamed statement
        // became a permanent entry under `per_connection_cap`, evicting real
        // statements and paying a `Close` round trip to do it. pgcat carries an
        // `anonymous()` on four message types for the same reason.
        //
        // The session still records the SQL: a `Bind` of it may land on a
        // connection whose unnamed statement is something else, and
        // `ready_statement` needs to know what to re-parse.
        Message::Parse {
            statement: statement @ "",
            sql,
            param_types,
        } => {
            session.statements.parse(statement, sql, param_types);
            Some(Cow::Borrowed(body))
        }
        Message::Parse {
            statement,
            sql,
            param_types,
        } => {
            let global = session.statements.parse(statement, sql, param_types);
            rewrite::parse_statement(body, global.as_str()).map(Cow::Owned)
        }
        // And every other message naming it travels as it arrived, for the same
        // reason: the name it uses is the one the server knows it by.
        Message::Bind { statement: "", .. } => Some(Cow::Borrowed(body)),
        Message::Bind { statement, .. } => {
            // Reject unknown names before acquiring an upstream. Both the
            // ordinary path and cache replay splice the name at queue time.
            session.statements.get(statement)?;
            Some(Cow::Borrowed(body))
        }
        Message::Describe { name, .. } | Message::Close { name, .. }
            if name.is_empty() && rewrite::describes_statement(body) =>
        {
            Some(Cow::Borrowed(body))
        }
        Message::Describe { name, .. } | Message::Close { name, .. }
            if rewrite::describes_statement(body) =>
        {
            let prepared = session.statements.get(name)?;
            rewrite::described_statement(body, prepared.global.as_str()).map(Cow::Owned)
        }
        // Everything else travels as it arrived. A portal is the client's own
        // name for a result set and this proxy does not rename it.
        _ => Some(Cow::Borrowed(body)),
    }
}

/// Brings a freshly borrowed connection up to this session's parameters.
///
/// Runs before the client's own frame, and sends nothing at all when the
/// connection already matches, which is the common case for a warm pool
/// serving one tenant. Each replayed statement's answer is read and discarded:
/// the client asked for none of them and must not see them.
///
/// # Against what the connection carries, not against nothing
///
/// `M94.1`. This compared the session with a connection memory built empty on
/// every borrow. Two things followed. A parameter the last borrower set and
/// this one never did was never reset, because the empty memory had no name to
/// reset: a `search_path` leaked into 20 of 20 later sessions against
/// Postgres 17. And everything the session wanted went out again on every
/// borrow, the tenant's `statement_timeout` included, as one round trip each.
/// The memory now lives on the connection, which is the thing the pool lends,
/// and is replaced by what was sent only once every statement of it succeeded.
///
/// # One write, then every answer
///
/// The statements are independent simple queries, each its own implicit
/// transaction, so the server runs every one whatever happened to the one
/// before it. Sent together they cost one round trip rather than one each.
/// Every answer is still read before returning, refused or not, or the next
/// thing read from this connection would be a `ReadyForQuery` meant for the
/// replay.
async fn resume(
    upstream: &mut Upstreamed<crate::dial::Stream>,
    session: &mut pgprox_pool::params::SessionParams,
    grant: &Grant,
) -> Result<(), ShellError> {
    // The common case, a warm connection that already matches, answered
    // without building the wanted memory. `M102.1`.
    if pgprox_session::resume::carries(&upstream.params, session, grant.pool.statement_timeout) {
        return Ok(());
    }
    let mut wanted = pgprox_session::resume::wanted(session, grant.pool.statement_timeout);
    let statements = wanted.replay_onto(&upstream.params);
    if statements.is_empty() {
        return Ok(());
    }

    for sql in &statements {
        upstream
            .wire
            .queue(|out| pgprox_proto::encode_frontend::query(out, sql));
    }
    upstream.wire.flush().await?;

    let mut refused = false;
    let mut owed = statements.len();
    let mut body = Vec::new();
    while owed > 0 {
        let tag = upstream
            .wire
            .read_tagged(&mut body, pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await?;
        if tag == pgprox_proto::frame::Tag::READY_FOR_QUERY {
            owed -= 1;
        } else if tag == pgprox_proto::frame::Tag::ERROR_RESPONSE {
            refused = true;
        } else if let Ok(BackendMessage::ParameterStatus { name, value }) =
            backend::decode(&Frame::new(tag, &body))
        {
            // What the replayed value became, which is the session's value
            // from here on. `M97.1`: a server reports a parameter only when it
            // changes, so when the replay is what changed it this is the only
            // report there will be. `SET datestyle TO ymd` replayed before the
            // client's own identical `SET` left that `SET` nothing to report,
            // and the session went on remembering `ymd` rather than
            // `ISO, YMD`.
            session.observe_reported(name, value, pgprox_pool::pin::Replayable::DEFAULT);
            wanted.observe_reported(name, value, pgprox_pool::pin::Replayable::DEFAULT);
        }
    }

    if refused {
        // A parameter the server refuses is the session's problem rather than
        // this connection's, and the client is about to send a statement that
        // depends on a parameter this connection does not have. Carried back
        // to the caller, which holds the wire and tells the client. The
        // connection's memory is left as it was: some of the replay may have
        // landed, and the guard discards a connection lost this way anyway.
        return Err(ShellError::Refused(ClientError::ProtocolViolation(
            "a replayed session parameter was refused",
        )));
    }
    upstream.params = wanted;
    Ok(())
}

/// Puts back, on the connection that just ran a client's `RESET`, the value
/// the client connected with.
///
/// `M97.1`. The server resets to the *connection's* default, which on a pooled
/// connection is not this client's. A session that is not pinned would get
/// its value back at the next checkout, but not for the rest of the
/// transaction; a pinned one would never get it back at all. Answers are read
/// and dropped, and a refusal changes nothing: the names a `RESET` touched are
/// already unknown on the connection, so the next checkout settles them.
async fn restore_onto<S>(
    wire: &mut Wire<S>,
    upstream: &mut Upstreamed<crate::dial::Stream>,
    statements: &[String],
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for sql in statements {
        upstream
            .wire
            .queue(|out| pgprox_proto::encode_frontend::query(out, sql));
    }
    upstream.wire.flush().await?;
    let mut owed = statements.len();
    let mut body = Vec::new();
    let mut reported = false;
    while owed > 0 {
        let tag = upstream
            .wire
            .read_tagged(&mut body, pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await?;
        if tag == pgprox_proto::frame::Tag::READY_FOR_QUERY {
            owed -= 1;
        }
        // The value the restore put back, as the server reports it. The
        // client saw the `RESET`'s report, which is the pooled connection's
        // default, and a driver that tracks reported parameters would go on
        // believing it. The protocol allows a `ParameterStatus` at any time.
        // `M98.1`, from the review of `M97.1`.
        if tag == pgprox_proto::frame::Tag::PARAMETER_STATUS {
            forward_header(wire, tag, body.len());
            wire.queue(|out| out.extend_from_slice(&body));
            reported = true;
        }
    }
    if reported {
        wire.flush().await?;
    }
    Ok(())
}

/// Reads back the settings a failed transaction touched, before the
/// connection goes back to the pool.
///
/// `M97.1`, from the `namespace` regression test: `SET search_path` inside a
/// transaction that then failed was undone by the server and remembered by
/// the session, so the next checkout replayed a path the session no longer
/// had. The names are the ones the connection's memory marked unknown, which
/// are exactly the ones this transaction's statements touched, and the answer
/// is what both the session and the connection now hold.
///
/// A failure here leaves both as they were: the names stay unknown on the
/// connection, so the next borrower sets or resets them, and the session keeps
/// what it had, which is no worse than before this existed.
async fn settle(
    upstream: &mut Upstreamed<crate::dial::Stream>,
    session: &mut pgprox_pool::params::SessionParams,
) {
    // A name the server reported since the client touched it is already
    // known: the pump recorded the report on the connection. From 18 that
    // includes `search_path` after a rollback that undid a `SET` of it, so
    // those cost no round trip. `M98.1`.
    let names = upstream.params.unknown_names();
    if names.is_empty() {
        return;
    }
    let Ok(values) = pgprox_session::probe::current_settings(&mut upstream.wire, &names).await
    else {
        return;
    };
    for (name, value) in names.iter().zip(values) {
        session.record(name, &value);
        upstream.params.record(name, &value);
    }
}

/// Tells the connection's memory what a client statement may have changed.
///
/// Every frame sent upstream on the client's behalf, before it goes. Both
/// memories: the session's records the value the client asked for, and the
/// connection's records doubt rather than a value. See
/// `SessionParams::observe_on_connection` for why the two differ.
///
/// The session's half is here, after the connection was borrowed, and not when
/// the frame was decoded. `M97.4`, from the `date` regression test: recorded at
/// decode, `SET datestyle TO ymd` was in the session's memory before the
/// borrow, so the borrow replayed `datestyle = 'ymd'` onto a connection whose
/// output style was the server default, and the statement then ran on top of
/// it. The session had been in `ISO`, and came out in `Postgres`. Recorded
/// after, the borrow puts back the whole value the session had, the statement
/// changes the half it names, and the server reports what that made.
#[inline]
fn touched(
    upstream: &mut Upstreamed<crate::dial::Stream>,
    session: &mut pgprox_pool::params::SessionParams,
    message: &pgprox_proto::frontend::FrontendMessage<'_>,
    skipped: bool,
) {
    use pgprox_proto::frontend::FrontendMessage as Message;

    // Not while the server is skipping to the next `Sync`: a statement it
    // skips changes nothing. See `Pumping::aborted`. `M97.6`, found in review.
    // Nor when no statement leads with a word either memory acts on: see
    // `Facts::may_touch_session`. `M102.0`. The caller folds both into
    // `skipped`.
    if skipped {
        return;
    }
    if let Message::Query { sql } | Message::Parse { sql, .. } = message {
        session.observe_statement(sql, pgprox_pool::pin::Replayable::DEFAULT);
        upstream
            .params
            .observe_on_connection(sql, pgprox_pool::pin::Replayable::DEFAULT);
    }
}

/// What one session carries from one server answer to the next.
///
/// Two counters that only the response pump reads, kept together so the pump
/// takes one argument for them rather than one each.
#[derive(Default)]
struct Pumping {
    /// Completions for frames the proxy sent on the client's behalf.
    ///
    /// The client sent neither the `Parse` nor the `Close`, and must not see
    /// their completions, or every reply after them is one out of step.
    swallow: usize,
    /// What the server still owes the client.
    ///
    /// Only a `Flush` reads it. A `Sync` and a simple `Query` end with a
    /// `ReadyForQuery`, which is a terminator anything can wait for; a `Flush`
    /// has none, so the only way to know it has been answered is to have
    /// counted what was asked.
    owed: pgprox_session::flush::Outstanding,
    /// The statement in flight, when its answer may be cached.
    ///
    /// `None` on every statement the cache would refuse and on every node
    /// without one, which keeps this off the path of anyone not using it.
    ///
    /// Boxed, and one object rather than three fields, because all of it lives
    /// across the await that reads the server's answer, and a session future
    /// is the union of everything alive across its awaits. Inline it cost 152
    /// bytes and put the future over its ceiling; as a pointer it costs eight,
    /// and the allocation happens only on the path that was already
    /// normalising SQL into a fresh `String`.
    recording: Option<Box<Recording>>,
    /// Whether the transaction holding this connection failed or rolled
    /// back, which may have undone a `SET` the session still remembers.
    /// `M97.1`. Read and cleared when the connection is given back.
    failed: bool,
    /// Whether the server is skipping everything until the next `Sync`.
    ///
    /// After an error in an extended-query sequence the server ignores every
    /// frame up to the `Sync`, answering none of them, and the client knows
    /// it. A `Close` sent in that window closes nothing and a `Parse` prepares
    /// nothing, so neither may change what this proxy believes the connection
    /// holds, and nothing may be sent on the client's behalf, because its
    /// answer will not come and the count of answers to swallow would be one
    /// out for the rest of the session. `M97.6`, from the `psql_pipeline`
    /// regression test: the `Close` of an aborted pipeline was taken as
    /// done, and the next `Parse` of the same statement was refused with
    /// "already exists". Set by an `ErrorResponse`, cleared by
    /// `ReadyForQuery`; known only for frames sent after the error was read.
    aborted: bool,
}

impl Pumping {
    /// Whether this frame is a completion the client must not see, taking it
    /// off the count if it is.
    ///
    /// One rule in one place. It was written out twice, once on the streaming
    /// path and once on the buffering one, and `M17.4` found five mutants
    /// living across the two copies. Each is a session that desynchronises and
    /// never recovers: `+=` for `-=` makes the count grow with every
    /// completion, so every reply after the first is swallowed and the client
    /// waits forever; `/=` never reaches zero from one, which is the same;
    /// and `<` for `>` swallows nothing, so the client sees a `ParseComplete`
    /// it never asked for and reads every answer after it one frame out of
    /// step.
    ///
    /// Consuming rather than a predicate plus a decrement, because the two
    /// have to happen together: the old shape allowed a caller to ask twice.
    fn swallow_one(&mut self, tag: pgprox_proto::frame::Tag) -> bool {
        if matches!(
            tag,
            pgprox_proto::frame::Tag::PARSE_COMPLETE | pgprox_proto::frame::Tag::CLOSE_COMPLETE
        ) && self.swallow > 0
        {
            self.swallow -= 1;
            return true;
        }
        false
    }
}

/// What the cache path needs while a statement is in flight.
struct Recording {
    /// Where the answer will be stored.
    key: pgprox_core::cache::CacheKey,
    /// A copy of what went back to the client.
    ///
    /// The bytes forwarded, not the ones received: a `Parse` the proxy issued
    /// on the client's behalf has its completion swallowed before it gets
    /// here, and a recording including it would replay a frame the client
    /// never asked for.
    frames: Vec<u8>,
    /// Whether the server said no at any point in this answer.
    ///
    /// An error makes the whole thing unfit to store. Part of it may already
    /// be recorded, and replaying that part later would be a result nobody
    /// ever received.
    failed: bool,
}

/// The next server frame's header, for the pump.
///
/// Only when the next frame is not all here does a read risk waiting, and
/// then the client gets what is queued first, so a slow statement's rows are
/// not held back. The header is taken without an await when it is already
/// here (`M107.6`). An upstream that went away is
/// [`ShellError::UpstreamLost`], for the relay loop to recover from.
async fn server_header<S, U>(
    wire: &mut Wire<S>,
    upstream: &mut Wire<U>,
) -> Result<pgprox_proto::frame::FrameHeader, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    if !upstream.has_frame() {
        wire.flush().await?;
    }
    let header = match upstream.buffered_header(pgprox_proto::frame::DEFAULT_MAX_FRAME) {
        Ok(Some(header)) => Ok(header),
        Ok(None) => {
            upstream
                .read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
                .await
        }
        Err(err) => Err(err),
    };
    header.map_err(upstream_fault)
}

/// An upstream read or write that failed, as the relay has to tell it apart
/// from a client one: [`ShellError::UpstreamLost`]. `M111.5`.
///
/// Used only where both sockets are at a frame boundary, so the client can
/// still be told something it can parse. Everywhere else an upstream failure
/// stays what it was, and ends the session.
fn upstream_fault(err: ShellError) -> ShellError {
    match err {
        ShellError::Disconnected | ShellError::Io(_) => ShellError::UpstreamLost,
        other => other,
    }
}

/// What the pump learns from a decoded server frame besides its routing:
/// reported parameters, and whether the exchange failed or was rolled back.
fn note_server(
    decoded: &BackendMessage<'_>,
    pumping: &mut Pumping,
    params: &mut pgprox_pool::params::SessionParams,
    upstream_params: &mut pgprox_pool::params::SessionParams,
) {
    // The value a parameter became, which for `DateStyle`, `TimeZone`
    // and a `SET` that a rollback undid is not what the `SET` said. The
    // session's memory takes the server's word. `M97.1`.
    //
    // So does the connection's: a report is the server saying what this
    // connection now holds, so the name is no longer one to read back.
    // A name the server did not report stays unknown, because a server
    // reports only a value that differs from its last report, and a `SET`
    // undone in the same exchange reports nothing. `M98.1`, which first
    // took the session's record as the answer for any name an 18 server
    // reports, and review showed that record can be a value never applied.
    match *decoded {
        BackendMessage::ParameterStatus { name, value } => {
            params.observe_reported(name, value, pgprox_pool::pin::Replayable::DEFAULT);
            upstream_params.observe_reported(name, value, pgprox_pool::pin::Replayable::DEFAULT);
        }
        // Either may have undone a `SET`. `COMMIT` of a failed transaction
        // completes as `ROLLBACK` too, which is why the tag is read rather
        // than the client's statement.
        BackendMessage::ErrorResponse(_) => {
            pumping.failed = true;
            pumping.aborted = true;
        }
        BackendMessage::CommandComplete { tag } if tag.starts_with("ROLLBACK") => {
            pumping.failed = true;
        }
        _ => {}
    }
}

/// Copies the server's answer back, returning whether the connection is free.
///
/// "Free" is the relay's judgement, and the caller still overrules it for a
/// tenant in session pooling: that tenant asked to keep its connection, and
/// one silently given transaction pooling loses its temporary tables and
/// advisory locks between statements.
///
/// `asked` is the client's last frame, and it decides what ends the answer: a
/// `Flush` is answered when nothing is outstanding, everything else by a
/// `ReadyForQuery`.
#[allow(clippy::too_many_arguments)]
async fn pump<S>(
    wire: &mut Wire<S>,
    upstream: &mut Upstreamed<crate::dial::Stream>,
    relay: &mut Relay,
    context: &Context,
    conn: ConnId,
    pumping: &mut Pumping,
    params: &mut pgprox_pool::params::SessionParams,
    asked: &pgprox_proto::frontend::FrontendMessage<'_>,
) -> Result<bool, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let flushing = matches!(asked, pgprox_proto::frontend::FrontendMessage::Flush);
    // A `Flush` with nothing outstanding. Postgres answers a lone `Flush` with
    // silence, correctly, so reading even one frame here would block on a
    // message that is never sent. Checked before the loop rather than inside
    // it, because the check inside only runs after a read.
    if flushing && pumping.owed.settled() {
        wire.flush().await?;
        return Ok(false);
    }

    let mut body = Vec::new();
    loop {
        // The frames already here, all in one copy. `M107.9`, `M110.1`.
        if let Some(release) = forward_run(
            wire,
            &mut upstream.wire,
            relay,
            context,
            conn,
            pumping,
            params,
            &mut upstream.params,
            flushing,
        ) {
            wire.flush().await?;
            return Ok(release);
        }

        // An upstream that goes away mid-session is not this client's doing,
        // and it is told rather than having its socket closed underneath it.
        // Passing the disconnect straight through made a database restart look
        // to every driver like a network fault against the proxy.
        //
        // The header first, and the body only if something here needs it.
        // `M16.1` measured what reading it unconditionally costs: one 16 MiB
        // DataRow was held in full, twice, once in `body` and once again in the
        // write buffer that `forward` copies it into.
        //
        // Splitting the read is safe here for the simplest possible reason:
        // this loop has no `select!` and nothing races it, so the header and
        // body reads always run back to back regardless. `read_header` alone
        // is also safe to race â€” see its doc â€” which is what lets the relay
        // loop above call it from inside a `select!` the drain and shed
        // branches can win. What neither loop ever does is race the body read
        // that follows a header: dropped there, the wire is left inside a
        // message with no way to say so, which is why both loops keep it on a
        // plain unraced `.await` once the header has already been consumed.
        // `M90`, cycle 6: this comment previously said the relay loop calls
        // `read_tagged` to stay atomic. It does not, and has called
        // `read_header` from inside its own `select!` since `M16.12` â€”
        // correctly, but this comment described a different function than
        // the one actually there.
        // Everything already read is forwarded before anything is sent, so a
        // server answer that arrived in one segment leaves in one write, the
        // way pgbouncer sends it. Only when the next frame is not all here
        // does the read below risk waiting, and then the client gets what is
        // queued first, so a slow statement's rows are not held back.
        let header = match upstream.wire.complete_header(DEFAULT_MAX_FRAME) {
            Some(header) => header,
            None => server_header(wire, &mut upstream.wire).await?,
        };
        let tag = header.tag;
        let keep_body = recording_fits(
            &mut pumping.recording,
            tag,
            header.body_len,
            &context.recordings,
        ) && pgprox_session::sequence::belongs_in_payload(tag);

        // Everything this loop does with a frame besides forwarding it is
        // decided by the tag, except recording for the cache, which is the one
        // thing that wants the bytes. And an uninspected tag decodes to
        // `Opaque` without reading a body at all, which
        // `what_is_not_inspected_is_not_decoded_either` states as a property
        // rather than leaving to two lists that happen to agree.
        //
        // So when both hold, the body is moved straight from one socket to the
        // other and never lands anywhere. That is every DataRow and every
        // CopyData of every uncached statement.
        if pgprox_proto::frame::inspect_policy(pgprox_proto::frame::Direction::Backend, tag)
            == pgprox_proto::frame::Inspect::None
            && !keep_body
        {
            let server = relay.on_server(&BackendMessage::Opaque(tag));
            if let Some(reason) = server.pinned {
                context.sessions.set_pinned(conn, reason.as_str());
            }

            // The swallowed completions are uninspected too, and both have
            // empty bodies, so this is the same check the buffering path makes
            // and it still has to happen before anything is queued.
            let swallowed = pumping.swallow_one(tag);
            if !swallowed {
                forward_header(wire, tag, header.body_len);
            }
            if !stream_buffered(&mut upstream.wire, wire, header.body_len, swallowed) {
                stream_body(&mut upstream.wire, wire, header.body_len, swallowed).await?;
            }

            // `Opaque` is never a ReadyForQuery and never a copy response, so
            // the two terminators below cannot apply to it. What remains is the
            // Flush case, which is the same here as there.
            pumping.owed.received(tag);
            if flushing && pumping.owed.settled() {
                wire.flush().await?;
                return Ok(false);
            }
            continue;
        }

        let wanted = wanted_body(tag, header.body_len, keep_body);
        let tail = header.body_len - wanted;

        if !upstream.wire.buffered_body_into(&mut body, wanted) {
            upstream.wire.read_body_into(&mut body, wanted).await?;
        }
        let frame = Frame::new(tag, &body);
        let decoded = backend::decode(&frame).unwrap_or(BackendMessage::Opaque(tag));
        note_server(&decoded, pumping, params, &mut upstream.params);
        let server = relay.on_server(&decoded);
        if let Some(reason) = server.pinned {
            context.sessions.set_pinned(conn, reason.as_str());
        }

        // The replies to the `Close` and `Parse` this proxy sent on the
        // client's behalf. The client sent neither and must not see their
        // completions, or every reply after them is one out of step.
        if pumping.swallow_one(tag) {
            // The tail still has to leave the socket even though nothing will
            // see it, or the next header would be read from inside this body.
            if !stream_buffered(&mut upstream.wire, wire, tail, true) {
                stream_body(&mut upstream.wire, wire, tail, true).await?;
            }
            continue;
        }

        // The header from what the header said, then the part that was read,
        // then whatever was not. The bytes on the wire are the same either way;
        // only where they were held differs.
        forward_header(wire, tag, header.body_len);
        wire.queue(|out| out.extend_from_slice(&body));
        if !stream_buffered(&mut upstream.wire, wire, tail, false) {
            stream_body(&mut upstream.wire, wire, tail, false).await?;
        }

        // The same bytes, kept for the cache, filtered to the ones that answer
        // the statement rather than the client's framing. A `ReadyForQuery`
        // arrives once per simple query and once per `Sync`, so an entry
        // carrying one could only serve the protocol that filled it; ADR 0022
        // makes the payload a description, the rows and the completion, and
        // both hit paths generate their own terminator.
        //
        // `belongs_in_payload` is the assembler's own list. Two lists here
        // would drift, and the one nobody remembers to fix is always the second.
        record_frame(&mut pumping.recording, tag, &body, &context.recordings);

        // A copy reverses the direction the conversation is going in, and this
        // loop is one-way. Everything else the proxy relays is a request the
        // client made and an answer the server gives, so reading until
        // `ReadyForQuery` is exactly right; a copy-in is the server asking the
        // client for data, and waiting for a `ReadyForQuery` that cannot
        // arrive until the client has sent it wedges both sides. `pgprox-proto`
        // has tracked COPY since M1.8 and nothing here used it.
        if matches!(
            decoded,
            BackendMessage::CopyInResponse | BackendMessage::CopyBothResponse
        ) {
            wire.flush().await?;
            Box::pin(copying(wire, upstream, &mut body)).await?;
            continue;
        }

        if matches!(decoded, BackendMessage::ReadyForQuery(_)) {
            pumping.aborted = false;
            pumping.owed.received(tag);
            wire.flush().await?;
            return Ok(server.release);
        }

        // The other way a client can be waiting. A `Flush` makes the server
        // answer everything outstanding and then say nothing at all, so there
        // is no terminator to read until: the proxy has to know when it has
        // forwarded the last answer and go back to the client itself. Reading
        // on would block on a message that is not coming, with the client
        // blocked on the answer already sitting in this proxy.
        //
        // The connection is not released: the sequence is still open, which is
        // the whole reason the client used a `Flush` rather than a `Sync`.
        pumping.owed.received(tag);
        if flushing && pumping.owed.settled() {
            wire.flush().await?;
            return Ok(false);
        }
    }
}

/// Forwards the run of whole server frames at the front of the upstream buffer
/// that [`pump`] would forward one at a time, as one copy. Returns `Some` when
/// that ended the answer, with whether the connection may be released: a
/// `Flush` settled, or a `ReadyForQuery` arrived.
///
/// `M107.9`. A short statement's answer arrives in one read and four of its
/// six frames (`ParseComplete`, `BindComplete`, `RowDescription`, `DataRow`)
/// are forwarded untouched, each re-encoding its header and copying its body
/// separately. Here each still gets exactly the bookkeeping the verbatim path
/// gives it, in order, and the bytes, which are the same bytes, move once.
///
/// `M110.1` takes the other two into the run: the `CommandComplete` and the
/// `ReadyForQuery` every answer ends with. Both are inspected, so each is
/// decoded where it lies in the upstream buffer and given what the pump's
/// buffering path gives it, `note_server` and then the relay, before its
/// bytes join the run unchanged. Every answer used to leave that path twice,
/// each time copying the body out, decoding it, re-encoding the header and
/// copying the body back in.
///
/// It stops at the first frame the pump would treat differently: one it
/// inspects for anything but those two, one whose completion is swallowed,
/// one not all here, one the codec refuses, one that would make the write
/// side flush first, and every frame while a recording is open. The pump's
/// own path handles that frame exactly as before.
#[allow(clippy::too_many_arguments)]
fn forward_run<S, U>(
    wire: &mut Wire<S>,
    upstream: &mut Wire<U>,
    relay: &mut Relay,
    context: &Context,
    conn: ConnId,
    pumping: &mut Pumping,
    params: &mut pgprox_pool::params::SessionParams,
    upstream_params: &mut pgprox_pool::params::SessionParams,
    flushing: bool,
) -> Option<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    use pgprox_proto::frame::{Direction, Inspect, Tag, inspect_policy};

    if pumping.recording.is_some() {
        return None;
    }
    let queued = wire.queued();
    let mut at = 0;
    let mut done = None;
    let buffered = upstream.peek_buffered();
    while let Some(rest) = buffered.get(at..)
        && let Ok(Some(header)) =
            pgprox_proto::frame::decode_header(rest, pgprox_proto::frame::DEFAULT_MAX_FRAME)
    {
        let tag = header.tag;
        let whole = 1 + 4 + header.body_len;
        let swallows =
            matches!(tag, Tag::PARSE_COMPLETE | Tag::CLOSE_COMPLETE) && pumping.swallow > 0;
        let Some(frame) = rest.get(..whole) else {
            break;
        };
        if swallows
            // The verbatim path queues the header, then flushes before the
            // body when the two would pass one buffer. For the two inspected
            // frames the run takes, the buffering path would not, so there
            // it is only a conservative stop: the pump takes the frame.
            || queued + at + whole > STREAM_FLUSH
        {
            break;
        }
        let decoded = if inspect_policy(Direction::Backend, tag) == Inspect::None {
            BackendMessage::Opaque(tag)
        } else if matches!(tag, Tag::COMMAND_COMPLETE | Tag::READY_FOR_QUERY) {
            // Both are `Inspect::Whole`, so the body the buffering path would
            // read is all of it, and it is all here.
            match backend::decode(&Frame::new(tag, frame.get(5..).unwrap_or_default())) {
                Ok(decoded) => decoded,
                Err(_) => break,
            }
        } else {
            break;
        };
        note_server(&decoded, pumping, params, upstream_params);
        let server = relay.on_server(&decoded);
        if let Some(reason) = server.pinned {
            context.sessions.set_pinned(conn, reason.as_str());
        }
        at += whole;
        if matches!(decoded, BackendMessage::ReadyForQuery(_)) {
            pumping.aborted = false;
            pumping.owed.received(tag);
            done = Some(server.release);
            break;
        }
        pumping.owed.received(tag);
        if flushing && pumping.owed.settled() {
            done = Some(false);
            break;
        }
    }
    if at > 0
        && let Some(run) = upstream.take_buffered(at)
    {
        wire.queue(|out| out.extend_from_slice(run));
    }
    done
}

/// Moves the client's copy data upstream until the copy ends.
///
/// Returns when the client has said it is finished, with `CopyDone` or
/// `CopyFail`, or when it has sent something else: `Terminate` and a stray
/// `Query` both end the copy from the protocol's point of view, and the
/// server's answer to either comes back through the caller's loop.
///
/// The direction is one-way on purpose. During a copy-in the server sends
/// nothing until the stream ends, apart from an `ErrorResponse` it is entitled
/// to send at any point; that error arrives on the caller's next read, which is
/// where every other server message is handled. Racing both directions here
/// would put two readers on the same connection for no case that needs one.
async fn copying<S>(
    wire: &mut Wire<S>,
    upstream: &mut Upstreamed<crate::dial::Stream>,
    body: &mut Vec<u8>,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use pgprox_proto::frame::Tag;

    // `body` is still taken so the caller keeps owning the buffer, and it is
    // still used: everything that ends a copy is small and read whole. What
    // does not land in it is the copy data itself, which is the whole traffic
    // of a `COPY ... FROM STDIN` and the one message here a client chooses the
    // size of. `M16.3` did the other direction; this is the same split, on the
    // side where the sender is the untrusted one.
    //
    // Safe for the same reason it is safe there. Nothing races this loop: the
    // module comment above says why the direction is one-way, so there is no
    // cancellation point between the header and its body.
    //
    // An upstream that fails mid-copy is [`ShellError::UpstreamLost`]
    // (`M114.2`), returned once the client's frame has been read to its end,
    // so the relay can tell the client what ADR 0034 says while both sides
    // are at a frame boundary. The rest of the client's stream is dropped
    // where it arrives, as Postgres drops copy frames after a failed copy.
    loop {
        let header = wire
            .read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await?;
        let tag = header.tag;

        if tag == Tag::COPY_DATA {
            forward_header(&mut upstream.wire, tag, header.body_len);
            let mut lost = copy_body(wire, &mut upstream.wire, header.body_len).await?;
            lost = lost || upstream.wire.flush().await.is_err();
            if lost {
                return Err(ShellError::UpstreamLost);
            }
            continue;
        }

        // `CopyDone`, `CopyFail`, `Terminate`, or a stray `Query`. All of them
        // end the copy, and the caller's loop needs the frame, so this is the
        // path that reads one.
        wire.read_body_into(body, header.body_len).await?;
        forward(&mut upstream.wire, tag, body);
        return upstream.wire.flush().await.map_err(upstream_fault);
    }
}

/// [`stream_body`] for a copy's data, telling a failed upstream apart from a
/// failed client: an upstream write that fails stops the forwarding, and the
/// rest of the client's frame is still read, and dropped. Returns whether the
/// upstream failed. `M114.2`.
async fn copy_body<A, B>(
    from: &mut Wire<A>,
    to: &mut Wire<B>,
    mut remaining: usize,
) -> Result<bool, ShellError>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    if remaining >= STREAM_FLUSH {
        return stream_large(from, to, remaining, true).await;
    }
    let mut lost = false;
    while remaining > 0 {
        if !lost && !from.is_buffered() {
            lost = to.flush().await.is_err();
        }
        let chunk = from.take_body(remaining).await?;
        let taken = chunk.len();
        if !lost && to.queued() + taken > STREAM_FLUSH {
            lost = to.flush().await.is_err();
        }
        if !lost {
            to.queue(|out| out.extend_from_slice(chunk));
        }
        remaining -= taken;
    }
    Ok(lost)
}

/// Keeps one frame of an answer, and gives up if the answer gets too big.
///
/// `belongs_in_payload` is the assembler's own list. Two lists here would
/// drift, and the one nobody remembers to fix is always the second.
///
/// Giving up means dropping the recording, not truncating it. A partial
/// recording stored would be a wrong answer served later, and there is no half
/// measure between keeping all of an answer and keeping none. The rest of the
/// answer then takes the streaming path, because `wanted_body` and the pump's
/// streaming branch both key off whether a recording is live, so giving up here
/// gives up the buffering with it.
fn record_frame(
    recording: &mut Option<Box<Recording>>,
    tag: pgprox_proto::frame::Tag,
    body: &[u8],
    recordings: &crate::recording::Recordings,
) {
    // The live limit can change while the body is being read.
    if !recording_fits(recording, tag, body.len(), recordings) {
        return;
    }
    let Some(live) = recording.as_mut() else {
        return;
    };

    if pgprox_session::sequence::belongs_in_payload(tag) {
        live.frames.push(tag.get());
        let len = u32::try_from(body.len() + 4).unwrap_or(u32::MAX);
        live.frames.extend_from_slice(&len.to_be_bytes());
        live.frames.extend_from_slice(body);
    }
    if tag == pgprox_proto::frame::Tag::ERROR_RESPONSE {
        live.failed = true;
    }
}

/// Decides from the header whether the recorder can keep the whole frame.
fn recording_fits(
    recording: &mut Option<Box<Recording>>,
    tag: pgprox_proto::frame::Tag,
    body_len: usize,
    recordings: &crate::recording::Recordings,
) -> bool {
    let Some(live) = recording.as_ref() else {
        return false;
    };
    let extra = if pgprox_session::sequence::belongs_in_payload(tag) {
        body_len.saturating_add(5)
    } else {
        0
    };
    if live.frames.len().saturating_add(extra) <= recordings.max_bytes() {
        return true;
    }
    *recording = None;
    recordings.abandon();
    false
}

/// Consumes a frame the proxy answered locally or could not send upstream.
async fn discard_client_tail<S>(wire: &mut Wire<S>, mut remaining: usize) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    while remaining > 0 {
        remaining -= wire.take_body(remaining).await?.len();
    }
    Ok(())
}

/// Reads as much of a client message as anything here will read.
///
/// Returns how much of the body is still on the wire, for the caller to forward
/// straight upstream once it knows where upstream is. That order is forced:
/// the destination comes from routing, routing needs the prefix, and the prefix
/// is what this reads. Until then the tail waits in the socket, which is
/// backpressure rather than a buffer.
///
/// `M16.6`. A `Bind` carries the client's parameter values, which can be
/// hundreds of megabytes, and the only part of it anything here reads is the
/// two names at the front.
async fn read_client_body<S>(
    wire: &mut Wire<S>,
    header: pgprox_proto::frame::FrameHeader,
    body: &mut Vec<u8>,
    caching: bool,
) -> Result<usize, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let wanted = client_body_wanted(header.tag, header.body_len, caching);
    if header.tag == pgprox_proto::frame::Tag::BIND
        && header.body_len > pgprox_core::buf::DEFAULT_BUFFER_SIZE
    {
        body.clear();
        return complete_bind_names(wire, body, header.body_len).await;
    }
    if !wire.buffered_body_into(body, wanted) {
        wire.read_body_into(body, wanted).await?;
    }
    let tail = header.body_len - wanted;

    // Long names are legal. For the remaining messages, the inspection prefix
    // can be topped up when it does not contain all the metadata.
    if tail > 0 && pgprox_proto::frontend::decode(&Frame::new(header.tag, body)).is_err() {
        wire.append_body(body, tail).await?;
        return Ok(0);
    }
    Ok(tail)
}

async fn complete_bind_names<S>(
    wire: &mut Wire<S>,
    body: &mut Vec<u8>,
    mut tail: usize,
) -> Result<usize, ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut missing = 2;
    while tail > 0 && missing > 0 {
        let buffered = wire.buffer_stream_body().await?;
        let chunk = &buffered[..tail.min(buffered.len())];
        let mut through_names = chunk.len();
        for (offset, &byte) in chunk.iter().enumerate() {
            if byte == 0 {
                missing -= 1;
                if missing == 0 {
                    through_names = offset + 1;
                    break;
                }
            }
        }
        body.extend_from_slice(&chunk[..through_names]);
        wire.advance_stream_body(through_names);
        tail -= through_names;
    }
    if tail == 0 {
        wire.finish_stream_body();
    }
    Ok(tail)
}

/// How much of a client message must be in memory before it can be acted on.
///
/// `inspect_policy` is the answer for most of them, and for a `Bind` it is four
/// kilobytes of a message that may be hundreds of megabytes: the two names are
/// at the front and the rest is parameter values nothing here reads.
///
/// # Query and Parse are read whole whatever the policy says
///
/// Their SQL is scanned for pin triggers, and `pin_reason` looks at *every*
/// statement in it rather than the first, because the simple query protocol
/// allows several in one message and `SELECT 1; LISTEN c` would otherwise go
/// through unpinned. A truncated scan is a missed pin, and a missed pin hands
/// one client another client's state. `Parse` has a second reason: the global
/// statement name is derived from the SQL, so two long statements sharing a
/// prefix would collide on one name.
///
/// Cache keys use the complete parameter bytes of Binds that fit in a slab
/// buffer. A larger Bind bypasses caching and keeps its parameters on the wire.
fn client_body_wanted(tag: pgprox_proto::frame::Tag, body_len: usize, caching: bool) -> usize {
    use pgprox_proto::frame::{DEFAULT_MAX_INSPECT, Direction, Tag};

    if matches!(tag, Tag::QUERY | Tag::PARSE)
        || (caching && tag == Tag::BIND && body_len <= pgprox_core::buf::DEFAULT_BUFFER_SIZE)
    {
        return body_len;
    }
    pgprox_proto::relay::inspect_budget(Direction::Frontend, tag, body_len, DEFAULT_MAX_INSPECT)
}

/// How much of a server message the pump actually reads.
///
/// `inspect_policy` is the answer, and it is small: eight kilobytes for an
/// `ErrorResponse`, one byte for a `ReadyForQuery`. Reading `body_len` instead
/// bounded it by `DEFAULT_MAX_FRAME`, which is a gigabyte, and that is
/// `M15.1`'s defect one layer up: the relay was given the inspect cap and the
/// pump was not, because the pump does not use the relay.
///
/// A payload frame that fits the recording budget is read whole. The pump
/// checks that budget before calling this function.
fn wanted_body(tag: pgprox_proto::frame::Tag, body_len: usize, recording: bool) -> usize {
    use pgprox_proto::frame::{DEFAULT_MAX_INSPECT, Direction};

    if recording {
        return body_len;
    }
    // The rule lives in pgprox-proto, next to the policy it reads and the relay
    // that applies it to a byte stream. It was written out here as well until
    // `M16.10`, which is one edit away from a proxy that buffers more than the
    // component documenting the bound.
    pgprox_proto::relay::inspect_budget(Direction::Backend, tag, body_len, DEFAULT_MAX_INSPECT)
}

/// Queues a message header, with the body still to come.
///
/// The other half of [`forward`], for the path that never holds a body.
fn forward_header<S>(wire: &mut Wire<S>, tag: pgprox_proto::frame::Tag, body_len: usize)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    wire.queue(|out| put_header(out, tag, body_len));
}

/// Writes a message header, tag and length, for a body of `body_len` bytes.
///
/// One five-byte append rather than a push and a four-byte append, each of
/// which checks capacity on its own. `M110.2`.
fn put_header(out: &mut Vec<u8>, tag: pgprox_proto::frame::Tag, body_len: usize) {
    let [a, b, c, d] = u32::try_from(body_len + 4)
        .unwrap_or(u32::MAX)
        .to_be_bytes();
    out.extend_from_slice(&[tag.get(), a, b, c, d]);
}

/// Moves `remaining` body bytes from one wire to the other without holding them.
///
/// Large bodies go directly from the read slab to the writer. A small body
/// shares the queued write with its neighboring frames. When the next read
/// might wait, send whatever has already arrived first.
///
/// `discard` drops the bytes instead of forwarding them, for a message the
/// proxy asked for on the client's behalf and the client must not see. They
/// still have to be read, or the next header would be taken from the middle of
/// this body.
async fn stream_body<A, B>(
    from: &mut Wire<A>,
    to: &mut Wire<B>,
    mut remaining: usize,
    discard: bool,
) -> Result<(), ShellError>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    if remaining >= STREAM_FLUSH && !discard {
        return stream_large(from, to, remaining, false).await.map(|_| ());
    }
    while remaining > 0 {
        // Whether or not this body is forwarded: what is already queued may
        // be what the peer is waiting on, and the read below may wait.
        if !from.is_buffered() {
            to.flush().await?;
        }
        let chunk = from.take_body(remaining).await?;
        let taken = chunk.len();
        if !discard {
            // Nothing queued makes this a flush of nothing, which writes
            // nothing, so the empty case needs no test of its own.
            if to.queued() + taken > STREAM_FLUSH {
                to.flush().await?;
            }
            to.queue(|out| out.extend_from_slice(chunk));
        }
        remaining -= taken;
    }
    Ok(())
}

/// Keeps the read slab across the large frame and lends each slice to the
/// destination. Frontend transfers may drain the remaining bytes after the
/// upstream fails so recovery can send an error at a frame boundary.
async fn stream_large<A, B>(
    from: &mut Wire<A>,
    to: &mut Wire<B>,
    mut remaining: usize,
    drain_on_loss: bool,
) -> Result<bool, ShellError>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let mut lost = false;
    // Backend rows can spend thousands of syscalls walking a 16 KiB slab.
    // Borrow a wider buffer when there is room for at least two such reads.
    // When those buffers are busy, keep streaming on the basic slab.
    let mut scratch = if !drain_on_loss && remaining >= 2 * RESULT_READ_SIZE {
        RESULT_READS.try_borrow()
    } else {
        None
    };
    while remaining > 0 {
        if !lost && !from.is_buffered() {
            lost = write_lost(to.flush().await, drain_on_loss)?;
        }
        let chunk = from
            .take_stream_body_with(remaining, scratch.as_mut())
            .await?;
        remaining -= chunk.len();
        if !lost {
            lost = write_lost(to.write_borrowed(chunk).await, drain_on_loss)?;
        }
    }
    from.finish_stream_body();
    Ok(lost)
}

fn write_lost(result: Result<(), ShellError>, drain_on_loss: bool) -> Result<bool, ShellError> {
    match result {
        Ok(()) => Ok(false),
        Err(_) if drain_on_loss => Ok(true),
        Err(error) => Err(error),
    }
}

/// [`stream_body`] without an await, when it would not have waited: the whole
/// body has already arrived and queueing it would not make the write side
/// flush first. Returns whether it did the work; nothing changes when it did
/// not.
///
/// `M107.6`. Nearly every server frame of a short statement arrives with the
/// one before it, and nearly every client frame has no unread tail at all, so
/// the call this guards was usually an `async fn` built and polled to move a
/// few bytes, or none.
fn stream_buffered<A, B>(
    from: &mut Wire<A>,
    to: &mut Wire<B>,
    remaining: usize,
    discard: bool,
) -> bool
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    if remaining == 0 {
        return true;
    }
    if !discard {
        let queued = to.queued();
        if remaining >= STREAM_FLUSH || queued + remaining > STREAM_FLUSH {
            return false;
        }
    }
    let Some(chunk) = from.take_buffered(remaining) else {
        return false;
    };
    if !discard {
        to.queue(|out| out.extend_from_slice(chunk));
    }
    true
}

/// The most a streamed body lets queue before it sends.
///
/// One slab buffer, so the write side never grows past what the slab lends.
const STREAM_FLUSH: usize = pgprox_core::buf::DEFAULT_BUFFER_SIZE;

const RESULT_READ_SIZE: usize = 64 * 1024;
// At most 2 MiB of wider read buffers per process, including idle buffers.
const RESULT_READ_SLOTS: usize = 32;
static RESULT_READS: std::sync::LazyLock<Arc<pgprox_core::buf::BufferSlab>> =
    std::sync::LazyLock::new(|| {
        pgprox_core::buf::BufferSlab::new(RESULT_READ_SIZE, RESULT_READ_SLOTS)
    });

/// Queues one frame verbatim.
fn forward<S>(wire: &mut Wire<S>, tag: pgprox_proto::frame::Tag, body: &[u8])
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    wire.queue(|out| {
        out.push(tag.get());
        out.extend_from_slice(
            &u32::try_from(body.len() + 4)
                .unwrap_or(u32::MAX)
                .to_be_bytes(),
        );
        out.extend_from_slice(body);
    });
}

/// Forwards a cancellation, or refuses it.
///
/// Whatever happens, nothing is sent back: a `CancelRequest` gets no answer by
/// design, so a client cannot use one to learn whether a key is real.
async fn cancel(conn: ConnId, context: &Context) -> Result<(), ShellError> {
    context.deliver(conn).await;
    Ok(())
}

impl Context {
    /// Cancels a query this node is running, or passes the request on.
    async fn deliver(&self, conn: ConnId) {
        use pgprox_session::cancel::Routing;

        match self.cancels.route(conn) {
            Routing::Local(cancellation) => {
                let Some(backend) = self.connector.backend(&cancellation.key) else {
                    return;
                };
                let Ok(stream) = self.cancel_upstream.dial(&backend).await else {
                    return;
                };
                let _ = pgprox_session::cancel::send(stream, cancellation.backend_key).await;
            }
            // The node in the key is which pod issued it, and a client's
            // cancel arrives on whichever pod its second connection reached.
            // A peer this node has no address for is a cancel that cannot be
            // delivered, which is the same outcome as an unknown key: nothing.
            Routing::Peer(node) => {
                let peers = self.peers.peers();
                if let Some(peer) = peers.get(&node) {
                    crate::gossip::forward(peer, conn).await;
                }
            }
            Routing::Unknown => {}
        }
    }
}

#[async_trait::async_trait]
impl crate::gossip::CancelSink for Context {
    fn clients(&self) -> Vec<pgprox_core::admin::ClientView> {
        self.sessions.views(self.clock.now())
    }

    async fn cancel(&self, conn: ConnId) {
        // A forwarded cancel is delivered locally or dropped. Forwarding it
        // again would let two nodes with a stale peer table bounce one between
        // them forever.
        use pgprox_session::cancel::Routing;

        if matches!(self.cancels.route(conn), Routing::Local(_)) {
            self.deliver(conn).await;
        }
    }
}

/// Tells a client the node is full, then closes.
///
/// # Errors
///
/// Fails when the socket does. The refusal itself is not an error here: it is
/// the point.
pub async fn refuse_full<S>(
    stream: S,
    cap: u32,
    slab: Arc<pgprox_core::buf::BufferSlab>,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut wire = Wire::new(stream, slab);
    // Read whatever the client opened with, so the error lands where a driver
    // expects one rather than in the middle of its startup.
    let mut body = Vec::new();
    let _ = wire
        .read_untagged(&mut body, pgprox_session::shell::MAX_HANDSHAKE_FRAME)
        .await;

    wire.queue(|out| {
        encode::error_response(
            out,
            &ClientError::UpstreamAtCap {
                server: pgprox_core::ids::ServerId::new("this node", 0),
                cap,
            },
        );
    });
    wire.flush().await
}

/// Accepts clients until the listener stops.
///
/// Each one is served on its own task. A session that fails takes nothing with
/// it: the error is the client's, and a node serving a hundred thousand of
/// them cannot let one end the loop.
///
/// # Errors
///
/// Fails only when accepting itself does, which means the listening socket has
/// gone and there is nothing left to serve.
pub async fn accept_loop(
    listener: tokio::net::TcpListener,
    context: Arc<Context>,
    gate: Arc<Gate>,
) -> std::io::Result<()> {
    loop {
        let (socket, remote) = listener.accept().await?;
        let _ = socket.set_nodelay(true);
        let context = Arc::clone(&context);
        let gate = Arc::clone(&gate);

        tokio::spawn(accepted(socket, remote, context, gate));
    }
}

async fn accepted(
    socket: tokio::net::TcpStream,
    remote: std::net::SocketAddr,
    context: Arc<Context>,
    gate: Arc<Gate>,
) {
    // A draining node refuses rather than stopping its listener. The
    // socket is accepted so the client is told 57P01, which every
    // mainstream driver treats as a clean server-initiated close and
    // reconnects from; a closed listener would leave it retrying
    // against a refused connection instead. It is also what makes a
    // drain reversible: nothing had to be torn down to start it.
    if context.draining.fired() {
        tracing::debug!("refused a client: this node is draining");
        let _ = refuse_draining(socket, Arc::clone(&context.slab)).await;
        return;
    }
    // Then admission, and that refusal is a message too. A driver told
    // 53300 reports it; a driver whose socket vanished reports a
    // network error.
    let Some(admitted) = gate.admit() else {
        // Warn rather than debug: this is the node at its ceiling,
        // which is a capacity decision somebody has to take.
        let ceiling = gate.ceiling();
        tracing::warn!(ceiling, "refused a client: at the connection ceiling");
        let _ = refuse_full(socket, ceiling, Arc::clone(&context.slab)).await;
        return;
    };
    // A session that ends badly says so. The result used to be
    // discarded, so a node that dropped a client's socket left no
    // trace of having done it, and the only evidence was on the
    // client's side. `Disconnected` at the end of a healthy session is
    // the ordinary case and stays quiet.
    let client_addr = context
        .primaries
        .local()
        .map_or(CLIENT_ADDR_UNAVAILABLE, |_| remote.ip());
    match session_from(socket, context.as_ref(), admitted, client_addr).await {
        Ok(()) | Err(ShellError::Disconnected) => {}
        Err(ShellError::Refused(reason)) => {
            tracing::debug!(%reason, "a client was refused");
        }
        Err(error) => {
            tracing::warn!(%error, "a client session ended badly");
        }
    }
}

type IncomingSocket = (std::net::TcpStream, std::net::SocketAddr, Arc<()>);
struct Endpoint {
    tx: tokio::sync::mpsc::Sender<IncomingSocket>,
    owners: Arc<()>,
}
#[derive(Default)]
pub(crate) struct Dispatch {
    endpoints: Vec<Endpoint>,
    room: Arc<tokio::sync::Notify>,
}
impl Dispatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }

    fn choose(&self, cursor: usize) -> Option<usize> {
        // One reference per queued or live connection. Penalize queued
        // handoffs again to steer bursts away from a lagging reactor.
        let n = self.endpoints.len();
        (0..n)
            .map(|offset| (cursor + offset) % n)
            .filter_map(|i| {
                let endpoint = &self.endpoints[i];
                let free = endpoint.tx.capacity();
                (free != 0 && !endpoint.tx.is_closed()).then(|| {
                    (
                        i,
                        Arc::strong_count(&endpoint.owners) + (endpoint.tx.max_capacity() - free),
                    )
                })
            })
            .min_by_key(|&(_, cost)| cost)
            .map(|(i, _)| i)
    }
}

#[test]
fn dispatch_skips_full_and_loaded_workers_and_rotates_ties() {
    let mut queues = Dispatch::default();
    let mut receivers = Vec::new();
    for _ in 0..2 {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        queues.endpoints.push(Endpoint {
            tx,
            owners: Arc::new(()),
        });
        receivers.push(rx);
    }
    assert_eq!(queues.choose(1), Some(1));
    let lease = queues.endpoints[0].owners.clone();
    assert_eq!(queues.choose(0), Some(1));
    let reserved = queues.endpoints[1].tx.try_reserve();
    assert!(reserved.is_ok());
    assert_eq!(queues.choose(1), Some(0));
    drop((reserved, lease));
    assert_eq!(queues.choose(0), Some(0));
    drop(receivers);
    assert_eq!(queues.choose(0), None);
}
pub(crate) type Threads = Vec<std::thread::JoinHandle<std::io::Result<()>>>;

// Wake the coordinator even when the reactor exits on an error or panic.
struct WorkerExit(crate::run::Shutdown);
impl Drop for WorkerExit {
    fn drop(&mut self) {
        self.0.fire();
    }
}

async fn worker_sessions(
    mut rx: tokio::sync::mpsc::Receiver<IncomingSocket>,
    local: Arc<Context>,
    gate: Arc<Gate>,
    room: Arc<tokio::sync::Notify>,
) -> std::io::Result<()> {
    let mut sessions = tokio::task::JoinSet::new();
    // The listener owns the only sender. A forced administrative drain
    // signals session closure but keeps that listener alive for undrain.
    loop {
        tokio::select! {
            incoming = rx.recv() => {
                let Some((raw, remote, lease)) = incoming else { break };
                room.notify_one();
                let socket = tokio::net::TcpStream::from_std(raw)?;
                let session = accepted(socket, remote, local.clone(), gate.clone());
                sessions.spawn(async move {
                    session.await;
                    drop(lease);
                });
            }
            Some(result) = sessions.join_next(), if !sessions.is_empty() => {
                if let Err(err) = result {
                    tracing::error!(%err, "worker session failed");
                }
            }
        }
    }
    // SIGTERM can close dispatch while the coordinator is still draining.
    // Preserve the configured grace before bounding the final frame flush.
    drop(rx);
    if !sessions.is_empty() {
        local.closing.waited().await;
    }
    // Allow sessions to send their closing frame. A client that never
    // finishes its startup packet cannot hold shutdown open indefinitely.
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while sessions.join_next().await.is_some() {}
    })
    .await;
    sessions.shutdown().await;
    Ok(())
}

/// Own both socket registrations and session futures on the receiving reactor.
pub(crate) fn start_workers(
    context: &Context,
    gate: &Arc<Gate>,
    count: usize,
    shutdown: &crate::run::Shutdown,
) -> std::io::Result<(Dispatch, Threads)> {
    let mut queues = Dispatch::default();
    let mut threads = Vec::new();
    if count == 1 {
        return Ok((queues, threads));
    }
    for (id, pool) in context.pool.split_workers(count).into_iter().enumerate() {
        let (tx, rx) = tokio::sync::mpsc::channel::<IncomingSocket>(256);
        let local = Arc::new(Context {
            pool,
            ..context.clone()
        });
        let gate = gate.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let room = queues.room.clone();
        let stopped = WorkerExit(shutdown.clone());
        let worker = std::thread::Builder::new()
            .name(format!("pgprox-io-{id}"))
            .spawn(move || {
                let result = runtime.block_on(worker_sessions(rx, local, gate, room));
                drop(stopped);
                result
            })?;
        queues.endpoints.push(Endpoint {
            tx,
            owners: Arc::new(()),
        });
        threads.push(worker);
    }
    Ok((queues, threads))
}

pub(crate) async fn distribute(
    listener: tokio::net::TcpListener,
    queues: Dispatch,
) -> std::io::Result<()> {
    let mut cursor = 0;
    loop {
        let (socket, remote) = listener.accept().await?;
        socket.set_nodelay(true)?;
        let i = loop {
            if let Some(i) = queues.choose(cursor) {
                break i;
            }
            if queues.endpoints.iter().any(|e| e.tx.is_closed()) {
                return Err(std::io::Error::other("worker stopped"));
            }
            queues.room.notified().await;
        };
        let endpoint = &queues.endpoints[i];
        endpoint
            .tx
            .send((socket.into_std()?, remote, endpoint.owners.clone()))
            .await
            .map_err(|_| std::io::Error::other("worker stopped"))?;
        cursor = (i + 1) % queues.endpoints.len();
    }
}

/// Tells a client the node is going away, then closes.
///
/// # Errors
///
/// Fails when the socket does.
pub async fn refuse_draining<S>(
    stream: S,
    slab: Arc<pgprox_core::buf::BufferSlab>,
) -> Result<(), ShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut wire = Wire::new(stream, slab);
    let mut body = Vec::new();
    let _ = wire
        .read_untagged(&mut body, pgprox_session::shell::MAX_HANDSHAKE_FRAME)
        .await;

    wire.queue(|out| encode::error_response(out, &ClientError::Draining));
    wire.flush().await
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
    use crate::fakepg::{
        PRIMARY_WRITTEN, fake_postgres, fake_postgres_after, row_description, statements_seen,
        text_row,
    };
    use pgprox_core::pool::UpstreamPool;
    use pgprox_proto::frame::Tag;

    /// A counter for the tests that do not care about it, so the ones that do
    /// are the ones that assert on it.
    fn counter() -> crate::recording::Recordings {
        crate::recording::Recordings::new()
    }

    /// A recording armed for an answer, with a key nothing here reads.
    fn recording() -> Recording {
        Recording {
            key: pgprox_core::cache::CacheKey {
                tenant: pgprox_core::ids::TenantId::new("acme"),
                database: Arc::from("acme"),
                user: Arc::from("acme_app"),
                normalized_sql: std::sync::Arc::from("select $1"),
                params: std::sync::Arc::from(&b""[..]),
                result_formats: std::sync::Arc::from(&[][..]),
                settings: std::sync::Arc::from("public"),
            },
            frames: Vec::new(),
            failed: false,
        }
    }

    /// A stream that counts the writes that carried bytes.
    ///
    /// `M104.0`: what the coalescing changed is how many sends an answer
    /// takes, and the bytes alone cannot show that.
    struct Counted<S> {
        inner: S,
        writes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl<S> Counted<S> {
        fn new(inner: S) -> (Self, Arc<std::sync::atomic::AtomicUsize>) {
            let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            (
                Self {
                    inner,
                    writes: Arc::clone(&writes),
                },
                writes,
            )
        }
    }

    impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let polled = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
            if matches!(polled, std::task::Poll::Ready(Ok(n)) if n > 0) {
                self.writes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            polled
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// A wire that has already read `bytes`, and the peer that sent them.
    async fn wire_holding(
        bytes: &[u8],
    ) -> (Wire<tokio::io::DuplexStream>, tokio::io::DuplexStream) {
        let (ours, mut theirs) = tokio::io::duplex(256 * 1024);
        theirs.write_all(bytes).await.unwrap();
        let mut wire = Wire::new(ours, test_slab());
        // The header read is what pulls the bytes into the buffer.
        wire.read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await
            .unwrap();
        (wire, theirs)
    }

    /// A `DataRow` frame whose body is `len` bytes.
    fn data_row(len: usize) -> Vec<u8> {
        let mut frame = vec![Tag::DATA_ROW.get()];
        frame.extend_from_slice(&u32::try_from(len + 4).unwrap().to_be_bytes());
        frame.extend(std::iter::repeat_n(b'x', len));
        frame
    }

    #[tokio::test]
    async fn a_body_that_has_already_arrived_is_queued_not_sent() {
        // `M104.0`. Flushing every chunk made a three-frame answer three sends,
        // and on loopback each one is a trip through the TCP stack and a
        // wakeup of the client. A body that is already here waits for the
        // rest of the answer and leaves with it.
        let (mut from, _peer) = wire_holding(&data_row(100)).await;
        let (sink, _far) = tokio::io::duplex(256 * 1024);
        let (sink, writes) = Counted::new(sink);
        let mut to = Wire::new(sink, test_slab());

        forward_header(&mut to, Tag::DATA_ROW, 100);
        stream_body(&mut from, &mut to, 100, false).await.unwrap();

        assert_eq!(
            writes.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the body was sent on its own"
        );
        assert_eq!(to.queued(), 105, "the frame is not all queued");
    }

    #[tokio::test]
    async fn a_body_that_has_to_wait_sends_what_is_queued_first() {
        // The other half of the rule: when the rest of a body is not here, the
        // read may wait on a slow server, and the client must not wait with it
        // on bytes this proxy already holds.
        let row = data_row(100);
        let (mut from, mut peer) = wire_holding(&row[..40]).await;
        let (sink, _far) = tokio::io::duplex(256 * 1024);
        let (sink, writes) = Counted::new(sink);
        let mut to = Wire::new(sink, test_slab());

        let rest = row[40..].to_vec();
        let late = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            peer.write_all(&rest).await.unwrap();
            peer
        });

        forward_header(&mut to, Tag::DATA_ROW, 100);
        stream_body(&mut from, &mut to, 100, false).await.unwrap();
        drop(late.await.unwrap());

        assert_eq!(
            writes.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "what had arrived was not sent before waiting for the rest"
        );
        assert_eq!(to.queued(), 65, "the tail should still be queued");
    }

    #[tokio::test]
    async fn a_long_body_is_never_queued_past_one_buffer() {
        // Streaming exists so that neither side holds a whole message. Not
        // flushing per chunk must not turn into holding the body on the write
        // side instead.
        let len = 6 * STREAM_FLUSH;
        let (mut from, mut peer) = wire_holding(&data_row(len)[..5]).await;
        let body = vec![b'x'; len];
        let feeding = tokio::spawn(async move {
            peer.write_all(&body).await.unwrap();
            peer
        });
        let (sink, mut far) = tokio::io::duplex(1024 * 1024);
        let (sink, writes) = Counted::new(sink);
        let mut to = Wire::new(sink, test_slab());

        stream_body(&mut from, &mut to, len, false).await.unwrap();
        drop(feeding.await.unwrap());
        to.flush().await.unwrap();

        assert_eq!(to.queued(), 0);
        assert!(
            writes.load(std::sync::atomic::Ordering::Relaxed) >= len / STREAM_FLUSH,
            "a {len}-byte body went out in fewer writes than the bound allows"
        );
        let mut got = vec![0; len];
        far.read_exact(&mut got).await.unwrap();
        assert!(
            got.iter().all(|&b| b == b'x'),
            "the body changed in transit"
        );
    }

    #[tokio::test]
    async fn a_large_body_writes_from_the_read_slab() {
        let len = 3 * STREAM_FLUSH;
        let row = data_row(len);
        let (mut from, _sender) = wire_holding(&row).await;
        let slab_address = from.peek_buffered().as_ptr() as usize;
        let (io, mut receiver) = tokio::io::duplex(4 * STREAM_FLUSH);
        let mut to = Wire::new(FirstWrite::new(io), test_slab());

        stream_body(&mut from, &mut to, len, false).await.unwrap();
        assert_eq!(to.io_mut().address, Some(slab_address));
        assert_eq!(to.queued(), 0);
        let mut bytes = vec![0; len];
        receiver.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, row[5..]);
    }

    #[tokio::test]
    async fn a_large_result_uses_wider_reads_and_preserves_the_next_frame() {
        use pgprox_proto::frame::DEFAULT_MAX_FRAME;

        let len = 1024 * 1024;
        let row = data_row(len);
        let (ours, mut server) = tokio::io::duplex(len + 16);
        server.write_all(&row).await.unwrap();
        server.write_all(b"Z\0\0\0\x05I").await.unwrap();
        let mut from = Wire::new(ours, test_slab());
        let header = from.read_header(DEFAULT_MAX_FRAME).await.unwrap();
        let (sink, mut client) = tokio::io::duplex(len);
        let (sink, writes) = Counted::new(sink);
        let mut to = Wire::new(sink, test_slab());

        stream_body(&mut from, &mut to, header.body_len, false)
            .await
            .unwrap();

        let calls = writes.load(std::sync::atomic::Ordering::Relaxed);
        assert!(calls <= 18, "a 1 MiB result took {calls} writes");
        let mut received = vec![0; len];
        client.read_exact(&mut received).await.unwrap();
        assert_eq!(received, row[5..]);
        assert_eq!(
            from.read_header(DEFAULT_MAX_FRAME).await.unwrap().tag,
            Tag::READY_FOR_QUERY
        );
        assert_eq!(from.take_body(1).await.unwrap(), b"I");
    }

    #[tokio::test]
    async fn a_failed_large_copy_write_drains_to_the_next_frame() {
        let len = 3 * STREAM_FLUSH;
        let mut frame = data_row(len);
        frame.extend_from_slice(b"S\0\0\0\x04");
        let (mut from, _sender) = wire_holding(&frame).await;
        let (io, receiver) = tokio::io::duplex(64);
        let mut to = Wire::new(io, test_slab());
        drop(receiver);

        assert!(copy_body(&mut from, &mut to, len).await.unwrap());
        let header = from
            .read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await
            .unwrap();
        assert_eq!(header.tag, Tag::SYNC);
        assert_eq!(header.body_len, 0);
    }

    struct FirstWrite {
        io: tokio::io::DuplexStream,
        address: Option<usize>,
    }

    impl FirstWrite {
        fn new(io: tokio::io::DuplexStream) -> Self {
            Self { io, address: None }
        }
    }

    impl AsyncRead for FirstWrite {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for FirstWrite {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            this.address.get_or_insert(bytes.as_ptr() as usize);
            std::pin::Pin::new(&mut this.io).poll_write(cx, bytes)
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().io).poll_flush(cx)
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn a_discarded_body_that_has_to_wait_still_sends_what_was_queued() {
        // Review of `M104.0`: the flush before a waiting read was skipped when
        // the body was being discarded, so bytes queued for the other side
        // earlier could sit there while this read waited.
        let row = data_row(50);
        let (mut from, mut peer) = wire_holding(&row[..20]).await;
        let (sink, _far) = tokio::io::duplex(1024);
        let (sink, writes) = Counted::new(sink);
        let mut to = Wire::new(sink, test_slab());
        to.queue(|out| out.extend_from_slice(b"held"));

        let rest = row[20..].to_vec();
        let late = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            peer.write_all(&rest).await.unwrap();
            peer
        });
        stream_body(&mut from, &mut to, 50, true).await.unwrap();
        drop(late.await.unwrap());

        assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(to.queued(), 0);
    }

    /// A sink that counts its writes, with `queued` bytes already waiting.
    fn counted_sink(
        queued: usize,
    ) -> (
        Wire<Counted<tokio::io::DuplexStream>>,
        tokio::io::DuplexStream,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (sink, far) = tokio::io::duplex(1024 * 1024);
        let (sink, writes) = Counted::new(sink);
        let mut to = Wire::new(sink, test_slab());
        to.queue(|out| out.extend(std::iter::repeat_n(b'q', queued)));
        (to, far, writes)
    }

    #[tokio::test]
    async fn a_body_that_exactly_fills_the_bound_is_still_held() {
        // The edge of `STREAM_FLUSH`: a queue of exactly one buffer is within
        // it. Found by the mutation run on `M104.0`, which nothing else here
        // could tell from a bound one byte lower.
        let body = 100;
        let (mut from, _peer) = wire_holding(&data_row(body)).await;
        let (mut to, _far, writes) = counted_sink(STREAM_FLUSH - body);

        stream_body(&mut from, &mut to, body, false).await.unwrap();

        assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(to.queued(), STREAM_FLUSH);
    }

    #[tokio::test]
    async fn a_body_one_byte_past_the_bound_sends_the_queue_first() {
        let body = 100;
        let (mut from, _peer) = wire_holding(&data_row(body)).await;
        let (mut to, _far, writes) = counted_sink(STREAM_FLUSH - body + 1);

        stream_body(&mut from, &mut to, body, false).await.unwrap();

        assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(to.queued(), body, "only the body should be left queued");
    }

    #[tokio::test]
    async fn the_server_gets_what_was_held_before_the_client_read_waits() {
        // `M104.0`: a frame held for the next one is sent once the client has
        // nothing more buffered, or the server waits on bytes this proxy is
        // holding while the proxy waits on the client.
        let (client, _peer) = tokio::io::duplex(1024);
        let client = Wire::new(client, test_slab());
        let (mut upstream, _far, writes) = counted_sink(4);

        before_waiting(&client, Some(&mut upstream)).await.unwrap();

        assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(upstream.queued(), 0);
    }

    #[tokio::test]
    async fn what_was_held_waits_while_the_client_has_a_frame_buffered() {
        // A `DataRow` whose body is itself a whole frame: once its header is
        // read, what is buffered is a complete `Sync`, so the next read cannot
        // wait and the held bytes can go out with whatever follows.
        let mut outer = vec![Tag::DATA_ROW.get(), 0, 0, 0, 9];
        outer.extend_from_slice(&[b'S', 0, 0, 0, 4]);
        let (client, _peer) = wire_holding(&outer).await;
        assert!(client.has_frame());
        let (mut upstream, _far, writes) = counted_sink(4);

        before_waiting(&client, Some(&mut upstream)).await.unwrap();

        assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(upstream.queued(), 4);
    }

    #[tokio::test]
    async fn nothing_is_flushed_without_a_server() {
        let (client, _peer) = tokio::io::duplex(1024);
        let client = Wire::new(client, test_slab());
        before_waiting::<_, tokio::io::DuplexStream>(&client, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_buffered_stream_does_only_what_stream_body_would_have_without_waiting() {
        // `M107.6`. It may skip the `await` only when `stream_body` would not
        // have reached one: the whole body here, and no flush owed for it.
        // Everywhere else it must refuse and leave both wires untouched.
        let (sink, _far) = tokio::io::duplex(256 * 1024);
        let (sink, writes) = Counted::new(sink);
        let mut to = Wire::new(sink, test_slab());

        // Nothing to move is done at once, even on a wire holding nothing.
        let (mut empty, _quiet) = wire_holding(&data_row(0)).await;
        assert!(stream_buffered(&mut empty, &mut to, 0, false));

        // Part of the body: refused, nothing taken.
        let row = data_row(100);
        let (mut from, _peer) = wire_holding(&row[..40]).await;
        assert!(!stream_buffered(&mut from, &mut to, 100, false));
        assert!(!stream_buffered(&mut from, &mut to, 100, true));
        assert_eq!(to.queued(), 0);
        assert!(from.is_buffered(), "a refused stream consumed the body");

        // All of it: queued behind what is there, nothing written.
        let (mut from, _peer) = wire_holding(&row).await;
        forward_header(&mut to, Tag::DATA_ROW, 100);
        assert!(stream_buffered(&mut from, &mut to, 100, false));
        assert_eq!(to.queued(), 105);
        assert!(!from.is_buffered());

        // Discarded: taken off the wire and queued nowhere.
        let (mut from, _peer) = wire_holding(&data_row(50)).await;
        assert!(stream_buffered(&mut from, &mut to, 50, true));
        assert_eq!(to.queued(), 105);
        assert!(!from.is_buffered());

        // A body that would push the queue past one buffer owes a flush first,
        // which only `stream_body` can do.
        let filler = vec![b'y'; STREAM_FLUSH - 150];
        to.queue(|out| out.extend_from_slice(&filler));
        let (mut from, _peer) = wire_holding(&data_row(100)).await;
        assert!(!stream_buffered(&mut from, &mut to, 100, false));
        assert_eq!(to.queued(), STREAM_FLUSH - 45);
        // Discarding owes no flush, so the same body goes.
        assert!(stream_buffered(&mut from, &mut to, 100, true));
        assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_discarded_body_is_neither_queued_nor_sent() {
        let (mut from, _peer) = wire_holding(&data_row(50)).await;
        let (sink, _far) = tokio::io::duplex(1024);
        let (sink, writes) = Counted::new(sink);
        let mut to = Wire::new(sink, test_slab());

        stream_body(&mut from, &mut to, 50, true).await.unwrap();

        assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(to.queued(), 0);
        assert!(
            !from.is_buffered(),
            "the discarded body was left on the wire"
        );
    }

    #[tokio::test]
    async fn a_mid_sequence_frame_waits_only_for_a_frame_already_here() {
        // `M104.0`, the upstream direction. A driver's Parse, Bind, Describe,
        // Execute and Sync arrive together and went out as five writes. They
        // may share one, but only while the client's next frame is already
        // buffered: holding for a frame still on the network would leave the
        // server waiting on this proxy.
        use pgprox_proto::frontend::FrontendMessage as Message;

        let parse = Message::Parse {
            statement: "",
            sql: "SELECT 1",
            param_types: &[],
        };
        let mut sync_frame = Vec::new();
        pgprox_proto::encode_frontend::sync(&mut sync_frame);

        let (behind, _peer) =
            wire_holding(&[sync_frame.clone(), sync_frame.clone()].concat()).await;
        assert!(
            holds_for_next(&parse, &behind),
            "a Parse with a Sync behind it was sent alone"
        );
        assert!(
            !holds_for_next(&Message::Sync, &behind),
            "a Sync waited although the client is owed an answer"
        );

        let (alone, _peer) = wire_holding(&sync_frame).await;
        assert!(
            !holds_for_next(&parse, &alone),
            "a Parse waited for a frame that has not arrived"
        );
    }

    #[tokio::test]
    async fn a_simple_query_s_answer_reaches_the_client_in_one_write() {
        // `M104.0`, end to end. The fake answers a `SELECT` with a row
        // description, a completion and a ready in one write, as Postgres
        // does. Before this the proxy sent the row description on its own and
        // then the rest: two sends where pgbouncer makes one.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(16384);
        let (ours, writes) = Counted::new(ours);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut out = Vec::new();
        pgprox_proto::encode_frontend::query(&mut out, "SELECT 1");
        let before = writes.load(std::sync::atomic::Ordering::Relaxed);
        client.write_all(&out).await.unwrap();
        let answer = expect_answer(&mut client).await;
        let after = writes.load(std::sync::atomic::Ordering::Relaxed);

        assert_eq!(
            answer.first().map(|frame| frame.0),
            Some(Tag::ROW_DESCRIPTION)
        );
        assert_eq!(
            after - before,
            1,
            "the answer took {} writes",
            after - before
        );

        drop(client);
        let _ = served.await;
    }

    #[test]
    fn an_answer_too_big_to_cache_is_dropped_rather_than_held() {
        let counted = counter();
        // `M17.1`. The cache rejects an oversized entry at `put`, which is the
        // end of the answer. Until this existed the pump accumulated the whole
        // thing first, so a large result was held in full and then thrown away:
        // the cache's guard protected the cache and nothing protected the
        // proxy.
        let mut held = Some(Box::new(recording()));

        // Rows until it gives up. Each is 64 KiB, so this is bounded.
        let row = vec![b'x'; 64 * 1024];
        for _ in 0..64 {
            record_frame(&mut held, Tag::DATA_ROW, &row, &counted);
            if held.is_none() {
                break;
            }
        }

        assert!(
            held.is_none(),
            "the pump kept accumulating past {} bytes",
            counted.max_bytes()
        );
    }

    #[test]
    fn an_answer_that_fits_is_kept_whole() {
        let counted = counter();
        // The cost side. Giving up too eagerly would make the cache miss
        // everything, which is worse than not having one: the work is done and
        // the entry is thrown away.
        let mut held = Some(Box::new(recording()));
        let row = vec![b'x'; 1024];
        for _ in 0..16 {
            record_frame(&mut held, Tag::DATA_ROW, &row, &counted);
        }

        let kept = held.expect("an answer well under the bound was dropped");
        // Each frame is a tag, a four-byte length and the body.
        assert_eq!(kept.frames.len(), 16 * (1 + 4 + 1024));
        assert!(!kept.failed);
    }

    #[test]
    fn only_the_frames_that_answer_the_statement_are_kept() {
        let counted = counter();
        // `belongs_in_payload` decides, and a `ReadyForQuery` arrives once per
        // simple query and once per `Sync`, so an entry carrying one could only
        // serve the protocol that filled it.
        let mut held = Some(Box::new(recording()));
        record_frame(&mut held, Tag::DATA_ROW, b"row", &counted);
        record_frame(&mut held, Tag::READY_FOR_QUERY, b"I", &counted);
        record_frame(&mut held, Tag::PARAMETER_STATUS, b"x\0y\0", &counted);

        let kept = held.expect("nothing here should have dropped the recording");
        assert_eq!(kept.frames.len(), 1 + 4 + 3, "a framing message was kept");
    }

    #[test]
    fn an_error_marks_the_recording_failed_rather_than_dropping_it() {
        let counted = counter();
        // The distinction the storing side needs: a failed answer is one that
        // must not be stored, and it is not the same as no answer at all.
        let mut held = Some(Box::new(recording()));
        record_frame(&mut held, Tag::ERROR_RESPONSE, b"SERROR\0\0", &counted);

        let kept = held.expect("an error should not drop the recording here");
        assert!(kept.failed);
    }

    #[test]
    fn recording_nothing_stays_nothing() {
        let counted = counter();
        // A session with no recording armed must not acquire one by being fed
        // frames, which is what the pump does for every uncached statement.
        let mut none: Option<Box<Recording>> = None;
        record_frame(&mut none, Tag::DATA_ROW, b"row", &counted);
        assert!(none.is_none());
    }

    #[tokio::test]
    async fn a_name_past_the_prefix_is_topped_up_rather_than_refused() {
        // `read_client_body`'s fallback, and `M17.3` found it unconstrained:
        // all four mutants of its guard survived, because nothing here ever
        // sent a message whose names ran past the prefix.
        //
        // A `Bind` whose statement name is longer than the 4 KiB
        // `inspect_policy` allots. Legal, rare, and the client must not be
        // refused over it.
        let slab = test_slab();
        let (server, client) = tokio::io::duplex(64 * 1024);
        let mut wire = Wire::new(server, slab);
        let mut peer = client;

        let long_name = "s".repeat(6000);
        let mut body = Vec::new();
        body.extend_from_slice(b"portal\0");
        body.extend_from_slice(long_name.as_bytes());
        body.push(0);
        body.extend_from_slice(&[0, 0, 0, 0, 0, 0]);

        let mut frame = vec![Tag::BIND.get()];
        frame.extend_from_slice(&u32::try_from(body.len() + 4).expect("fits").to_be_bytes());
        frame.extend_from_slice(&body);

        let sent = frame.clone();
        let writer = tokio::spawn(async move {
            tokio::io::AsyncWriteExt::write_all(&mut peer, &sent)
                .await
                .expect("the frame is written");
            peer
        });

        let header = wire
            .read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await
            .expect("the header decodes");
        let mut got = Vec::new();
        let tail = read_client_body(&mut wire, header, &mut got, false)
            .await
            .expect("the body reads");
        drop(writer.await.expect("the writer finishes"));

        // The whole body, and no tail, because the name did not fit the prefix
        // and the rest was read rather than the client refused.
        assert_eq!(tail, 0, "a name past the prefix left a tail behind");
        assert_eq!(got.len(), body.len(), "the top-up did not read the rest");
        assert_eq!(got, body);

        // And it decodes now, which is the point of having read more.
        let decoded = pgprox_proto::frontend::decode(&Frame::new(Tag::BIND, &got))
            .expect("a complete Bind decodes");
        assert_eq!(
            decoded,
            pgprox_proto::frontend::FrontendMessage::Bind {
                portal: "portal",
                statement: &long_name,
            }
        );
    }

    #[tokio::test]
    async fn a_long_bind_name_does_not_buffer_the_parameters_after_it() {
        let (server, mut client) = tokio::io::duplex(64 * 1024);
        let mut wire = Wire::new(server, test_slab());
        let name = "s".repeat(6000);
        let value = vec![b'v'; 40_000];
        let mut frame = Vec::new();
        pgprox_proto::encode_frontend::bind_with_parameters(&mut frame, "", &name, &[Some(&value)]);
        client.write_all(&frame).await.unwrap();
        let header = wire
            .read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await
            .unwrap();
        let mut prefix = Vec::new();
        let tail = read_client_body(&mut wire, header, &mut prefix, true)
            .await
            .unwrap();
        assert!(tail > value.len() / 2);
        assert_eq!(prefix.len() + tail, header.body_len);
        let decoded = pgprox_proto::frontend::decode(&Frame::new(Tag::BIND, &prefix)).unwrap();
        assert_eq!(
            decoded,
            pgprox_proto::frontend::FrontendMessage::Bind {
                portal: "",
                statement: &name
            },
        );
        discard_client_tail(&mut wire, tail).await.unwrap();
    }

    #[tokio::test]
    async fn a_bind_whose_names_fit_keeps_its_tail_on_the_wire() {
        // The other side of the same guard. A `Bind` with ordinary names and a
        // large parameter must read the prefix and leave the rest, which is the
        // whole of `M16.6`. Without this the guard could top up every message
        // and nothing would notice except the memory.
        let slab = test_slab();
        let (server, client) = tokio::io::duplex(64 * 1024);
        let mut wire = Wire::new(server, slab);
        let mut peer = client;

        let body_len = 40_000;
        let mut frame = vec![Tag::BIND.get()];
        frame.extend_from_slice(&u32::try_from(body_len + 4).expect("fits").to_be_bytes());
        frame.extend_from_slice(b"p\0s\0");
        frame.resize(5 + body_len, b'v');

        let writer = tokio::spawn(async move {
            tokio::io::AsyncWriteExt::write_all(&mut peer, &frame)
                .await
                .expect("the frame is written");
            peer
        });

        let header = wire
            .read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await
            .expect("the header decodes");
        let mut got = Vec::new();
        let tail = read_client_body(&mut wire, header, &mut got, false)
            .await
            .expect("the prefix reads");

        assert_eq!(got, b"p\0s\0", "parameter bytes were copied for inspection");
        assert_eq!(tail, body_len - 4, "the tail was read instead of left");

        // Drain so the writer can finish.
        let mut sink = Vec::new();
        wire.append_body(&mut sink, tail)
            .await
            .expect("the tail drains");
        drop(writer.await.expect("the writer finishes"));
    }

    #[test]
    fn giving_up_on_an_answer_is_counted_and_finishing_one_is_not() {
        // `M25.1`. The recording is dropped here and `put` is never reached, so
        // `CacheStats::rejected` cannot see it, and the lookup that started it
        // counted a plain miss before anything knew how big the answer would
        // be. A tenant whose results sit just over the cap therefore saw a hit
        // rate of zero with every counter agreeing that nothing was wrong.
        let counted = counter();

        // An answer that fits moves nothing.
        let mut held = Some(Box::new(recording()));
        record_frame(&mut held, Tag::DATA_ROW, b"small", &counted);
        assert!(held.is_some());
        assert_eq!(counted.abandoned(), 0, "a kept answer was counted");

        // One that does not is counted once, at the frame that crossed.
        let body = vec![b'x'; counted.max_bytes()];
        record_frame(&mut held, Tag::DATA_ROW, &body, &counted);
        assert!(held.is_none());
        assert_eq!(counted.abandoned(), 1);

        // And the frames that keep arriving on the same answer do not count
        // again: the recording is already gone, and one answer is one event.
        record_frame(&mut held, Tag::DATA_ROW, &body, &counted);
        record_frame(&mut held, Tag::READY_FOR_QUERY, b"I", &counted);
        assert_eq!(
            counted.abandoned(),
            1,
            "one oversized answer was counted once per frame"
        );
    }

    #[test]
    fn the_recorded_bound_is_a_ceiling_rather_than_a_limit_it_may_reach() {
        let counted = counter();
        // `record_frame`'s bound at exactly the limit. `>` becoming `>=`
        // survived, because the test above it loops until the recording gives
        // up and never lands on the boundary.
        let mut held = Some(Box::new(recording()));

        // One frame that takes the recording to exactly the bound. A frame is a
        // tag, four length bytes and the body.
        let body = vec![b'x'; counted.max_bytes() - 5];
        record_frame(&mut held, Tag::DATA_ROW, &body, &counted);

        let kept = held.expect("an answer of exactly the bound was dropped");
        assert_eq!(kept.frames.len(), counted.max_bytes());

        // And one byte more gives up.
        let mut held = Some(kept);
        record_frame(&mut held, Tag::DATA_ROW, b"x", &counted);
        assert!(held.is_none(), "one byte past the bound was kept");
    }

    #[test]
    fn a_large_row_is_rejected_before_the_recorder_allocates_for_it() {
        let counted = counter();
        let mut held = Some(Box::new(recording()));
        let body = vec![b'x'; 4 * counted.max_bytes()];
        let allocated = allocation_counter::measure(|| {
            record_frame(&mut held, Tag::DATA_ROW, &body, &counted);
        });
        assert!(held.is_none());
        assert_eq!(counted.abandoned(), 1);
        assert_eq!(
            allocated.bytes_total, 0,
            "the recorder copied an oversized row"
        );
    }

    #[tokio::test]
    async fn skipping_copy_data_drains_its_tail_before_the_next_header() {
        use pgprox_proto::frontend::FrontendMessage;

        let (server, mut client) = tokio::io::duplex(32 * 1024);
        let mut wire = Wire::new(server, test_slab());
        let trailing = vec![b'x'; 24 * 1024];
        client.write_all(&trailing).await.unwrap();
        client.write_all(b"S\0\0\0\x04").await.unwrap();
        let answer = answer_pending(
            &mut wire,
            &mut Lost::default(),
            &pgprox_session::resume::SessionMemory::default(),
            &FrontendMessage::CopyData,
            trailing.len(),
        )
        .await
        .unwrap();
        assert_eq!(answer, Some(false));
        let next = wire
            .read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await
            .unwrap();
        assert_eq!(next.tag, Tag::SYNC);
        assert_eq!(next.body_len, 0);
    }

    #[tokio::test]
    async fn a_streamed_body_reaches_the_peer_while_it_is_still_streaming() {
        // `stream_body` sends as it goes, and that is the whole point: queuing
        // the body and flushing once would move the buffer from the read side
        // to the write side rather than removing it. Nothing asserted it, so
        // deleting the `!` on the flush guard survived. The bytes come out the
        // same either way; what changes is how many are held to get them there.
        //
        // Short frames can still leave bytes queued for the caller under
        // `M104.0`. This test bounds that queue with a body larger than a slab.
        //
        // The property, stated so a machine can check it: with a receiving
        // window smaller than the body, streaming can only finish if the peer
        // is draining as it goes. Queue-then-flush would return having written
        // nothing, and the reader below would wait for bytes that are sitting
        // in a buffer.
        let slab = test_slab();
        let (from_io, mut source) = tokio::io::duplex(128 * 1024);
        let mut from = Wire::new(from_io, std::sync::Arc::clone(&slab));
        let (to_io, mut peer) = tokio::io::duplex(4096);
        let mut to = Wire::new(to_io, slab);

        let body_len = 32 * 1024;
        let writer = tokio::spawn(async move {
            tokio::io::AsyncWriteExt::write_all(&mut source, &vec![b'z'; body_len])
                .await
                .expect("the body is written");
            source
        });

        let mut got = vec![0_u8; body_len];
        let both = async {
            let (streamed, read) = tokio::join!(
                async {
                    stream_body(&mut from, &mut to, body_len, false).await?;
                    let held = to.queued();
                    to.flush().await?;
                    Ok::<usize, ShellError>(held)
                },
                tokio::io::AsyncReadExt::read_exact(&mut peer, &mut got),
            );
            let held = streamed.expect("the body streams");
            assert!(
                held <= STREAM_FLUSH,
                "{held} of a {body_len}-byte body was still queued when streaming returned"
            );
            read.expect("the body arrives");
        };

        tokio::time::timeout(std::time::Duration::from_secs(10), both)
            .await
            .expect("streaming did not reach the peer; it was queued instead");
        drop(writer.await.expect("the writer finishes"));

        assert!(got.iter().all(|byte| *byte == b'z'));
    }

    #[tokio::test]
    async fn a_whole_frame_announces_the_length_it_carries() {
        // `forward` has computed `body.len() + 4` since M6 and nothing checked
        // it: `+` became `*` and every test stayed green. `M16.3` added
        // `forward_header` beside it and tested that one, which is how the gap
        // showed up.
        let slab = test_slab();
        let (io, mut peer) = tokio::io::duplex(64 * 1024);
        let mut wire = Wire::new(io, slab);

        let body = b"SELECT 1\0";
        forward(&mut wire, Tag::QUERY, body);
        wire.flush().await.expect("the frame goes out");

        let mut got = vec![0_u8; 5 + body.len()];
        tokio::io::AsyncReadExt::read_exact(&mut peer, &mut got)
            .await
            .expect("the frame arrives");

        assert_eq!(got[0], Tag::QUERY.get());
        assert_eq!(
            u32::from_be_bytes(got[1..5].try_into().expect("four bytes")),
            u32::try_from(body.len() + 4).expect("fits"),
            "the length announced does not match the body behind it"
        );
        assert_eq!(&got[5..], body);
    }

    #[test]
    fn a_bind_is_read_by_its_names_and_a_query_is_read_whole() {
        // `M16.6`. A `Bind` is the case this exists for: the two names are at
        // the front and the rest is parameter values nothing here reads, so a
        // 100 MB parameter should cost four kilobytes.
        use pgprox_proto::frame::DEFAULT_MAX_INSPECT;
        let huge = 100 * 1024 * 1024;

        assert_eq!(client_body_wanted(Tag::BIND, huge, false), 4096);
        assert_eq!(client_body_wanted(Tag::BIND, 300, false), 300);

        // Query and Parse are read whole whatever inspect_policy says, and this
        // is the assertion that keeps them that way. `pin_reason` scans every
        // statement in the SQL, so a truncated scan is a missed pin, and a
        // missed pin hands one client another client's state. `Parse` has a
        // second reason: its global name is derived from the SQL, so two long
        // statements sharing a prefix would collide on one name.
        assert_eq!(
            client_body_wanted(Tag::QUERY, huge, false),
            huge,
            "a Query was truncated, so a LISTEN past the prefix would be missed"
        );
        assert_eq!(client_body_wanted(Tag::PARSE, huge, false), huge);

        // Bulk frontend messages read nothing at all.
        assert_eq!(client_body_wanted(Tag::COPY_DATA, huge, false), 0);
        assert_eq!(client_body_wanted(Tag::FUNCTION_CALL, huge, false), 0);

        // The cache needs all the parameters for a small Bind. A large Bind
        // needs only its names and COPY never needs a cache key.
        assert_eq!(client_body_wanted(Tag::BIND, 9000, true), 9000);
        assert_eq!(client_body_wanted(Tag::BIND, huge, true), 4096);
        assert_eq!(client_body_wanted(Tag::COPY_DATA, huge, true), 0);

        // And whatever is read stays under the ceiling.
        assert!(client_body_wanted(Tag::SYNC, huge, false) <= DEFAULT_MAX_INSPECT);
    }

    #[tokio::test]
    async fn a_rewritten_prefix_and_its_tail_announce_one_length() {
        // The hazard that made this task worth designing before writing. The
        // forwarded header is built from what arrived plus what rewriting did
        // to the part that is here, not from the length of the buffer. Writing
        // the buffer's length would announce a short message and then send a
        // long one, and every frame after it would be read from the wrong
        // offset.
        use tokio::io::AsyncReadExt;

        let slab = test_slab();
        let (from_io, mut client_side) = tokio::io::duplex(64 * 1024);
        let mut from = Wire::new(from_io, std::sync::Arc::clone(&slab));
        let (to_io, mut server_side) = tokio::io::duplex(64 * 1024);
        let mut to = Wire::new(to_io, slab);

        // A tail waiting on the client's socket, as it would be mid-message.
        let tail_bytes = vec![b'v'; 5000];
        let sent = tail_bytes.clone();
        let writer = tokio::spawn(async move {
            tokio::io::AsyncWriteExt::write_all(&mut client_side, &sent)
                .await
                .expect("the tail is written");
            client_side
        });

        // A prefix that rewriting made longer than what arrived.
        let prefix = b"portal\0pgprox_a_much_longer_global_name\0".to_vec();
        forward_header(&mut to, Tag::BIND, prefix.len() + tail_bytes.len());
        to.queue(|out| out.extend_from_slice(&prefix));
        stream_body(&mut from, &mut to, tail_bytes.len(), false)
            .await
            .expect("the tail streams");
        to.flush().await.expect("the message goes out");
        drop(writer.await.expect("the writer finishes"));

        let mut got = vec![0_u8; 5 + prefix.len() + tail_bytes.len()];
        server_side
            .read_exact(&mut got)
            .await
            .expect("the message arrives");

        assert_eq!(got[0], Tag::BIND.get());
        let declared = u32::from_be_bytes(got[1..5].try_into().expect("four bytes")) as usize;
        assert_eq!(
            declared,
            prefix.len() + tail_bytes.len() + 4,
            "the length announced does not match the bytes behind it"
        );
        assert_eq!(&got[5..5 + prefix.len()], &prefix[..]);
        assert_eq!(&got[5 + prefix.len()..], &tail_bytes[..]);
    }

    #[test]
    fn an_inspected_body_is_bounded_by_the_inspect_cap_not_the_relay_cap() {
        // `M16.11`. The pump read every inspected body whole, and whole means
        // whatever the peer declared, up to DEFAULT_MAX_FRAME. That is a
        // gigabyte, and inspect_policy wants eight kilobytes of an
        // ErrorResponse and one byte of a ReadyForQuery.
        use pgprox_proto::frame::{DEFAULT_MAX_FRAME, DEFAULT_MAX_INSPECT};

        // A server declaring a gigabyte for a message that is one byte long.
        assert_eq!(
            wanted_body(Tag::READY_FOR_QUERY, DEFAULT_MAX_FRAME, false),
            DEFAULT_MAX_INSPECT,
            "a Whole-policy body was read against the relay cap"
        );

        // A prefix is the policy's number, not the body's, whichever is smaller.
        assert_eq!(
            wanted_body(Tag::ERROR_RESPONSE, DEFAULT_MAX_FRAME, false),
            8192
        );
        assert_eq!(wanted_body(Tag::ERROR_RESPONSE, 100, false), 100);

        // The ordinary cases are untouched, which is what says the cap costs
        // nothing where it is not needed.
        assert_eq!(wanted_body(Tag::READY_FOR_QUERY, 1, false), 1);
        assert_eq!(wanted_body(Tag::COMMAND_COMPLETE, 9, false), 9);

        // Uninspected messages read nothing at all: that is M16.3's path.
        assert_eq!(wanted_body(Tag::DATA_ROW, DEFAULT_MAX_FRAME, false), 0);

        // And a recording session reads whole, because a truncated cache entry
        // is a wrong answer rather than a smaller one.
        assert_eq!(
            wanted_body(Tag::DATA_ROW, 50_000_000, true),
            50_000_000,
            "a recorded frame was truncated, which corrupts the entry"
        );
    }

    #[tokio::test]
    async fn a_body_streams_across_without_being_held() {
        // `M16.3`. The mechanism the pump now uses for every uninspected
        // message: the header is queued from what the header said, and the body
        // is moved a chunk at a time. Nothing here ever holds the message.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let body = vec![b'r'; 400 * 1024];
        let slab = test_slab();

        // The upstream side, holding a body the pump is about to move.
        let (from_io, mut server) = tokio::io::duplex(64 * 1024);
        let mut from = Wire::new(from_io, std::sync::Arc::clone(&slab));
        // The client side, which reads what comes out.
        let (to_io, mut client) = tokio::io::duplex(1024 * 1024);
        let mut to = Wire::new(to_io, slab);

        let sent = body.clone();
        let writer = tokio::spawn(async move {
            server.write_all(&sent).await.expect("the body is written");
            server
        });

        forward_header(&mut to, Tag::DATA_ROW, body.len());
        stream_body(&mut from, &mut to, body.len(), false)
            .await
            .expect("the body streams");
        to.flush().await.expect("the last chunk goes out");
        drop(writer.await.expect("the writer finishes"));

        // What arrived is the message, byte for byte, with a length prefix that
        // agrees with what follows it. A header written from `body_len` and a
        // body streamed separately are two places the count could disagree.
        let mut got = vec![0_u8; 5 + body.len()];
        client
            .read_exact(&mut got)
            .await
            .expect("the message arrives");
        assert_eq!(got[0], Tag::DATA_ROW.get());
        assert_eq!(
            u32::from_be_bytes(got[1..5].try_into().expect("four bytes")),
            u32::try_from(body.len() + 4).expect("the fixture fits"),
        );
        assert_eq!(&got[5..], &body[..], "the body did not arrive intact");
    }

    #[tokio::test]
    async fn a_discarded_body_is_still_read_off_the_wire() {
        // The swallow case. A `ParseComplete` the proxy asked for has an empty
        // body, but the rule has to hold for any length: bytes the client must
        // not see still have to leave the socket, or the next header would be
        // taken from the middle of this body.
        use tokio::io::AsyncWriteExt;

        let slab = test_slab();
        let (from_io, mut server) = tokio::io::duplex(64 * 1024);
        let mut from = Wire::new(from_io, std::sync::Arc::clone(&slab));
        let (to_io, _client) = tokio::io::duplex(64 * 1024);
        let mut to = Wire::new(to_io, slab);

        // A body to discard, then a header that must be readable afterwards.
        let writer = tokio::spawn(async move {
            server.write_all(&vec![b'x'; 8192]).await.expect("body");
            let mut next = vec![Tag::READY_FOR_QUERY.get()];
            next.extend_from_slice(&5_u32.to_be_bytes());
            next.push(b'I');
            server.write_all(&next).await.expect("the next header");
            server
        });

        stream_body(&mut from, &mut to, 8192, true)
            .await
            .expect("the body is consumed");
        drop(writer.await.expect("the writer finishes"));

        let header = from
            .read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
            .await
            .expect("the next header decodes");
        assert_eq!(
            header.tag,
            Tag::READY_FOR_QUERY,
            "the discarded body left the wire mid-message"
        );
        assert_eq!(header.body_len, 1);
    }

    #[test]
    fn a_gate_admits_up_to_its_ceiling() {
        let gate = Arc::new(Gate::new(2));
        let first = gate.admit().expect("room for one");
        let second = gate.admit().expect("room for two");

        assert_eq!(gate.live(), 2);
        assert!(
            gate.admit().is_none(),
            "a full node admitted a third client"
        );

        drop(first);
        assert!(
            gate.admit().is_some(),
            "a departed client did not free its place"
        );
        drop(second);
    }

    #[test]
    fn a_gate_follows_a_ceiling_that_moves() {
        // An operator raising the limit is usually doing so while the node is
        // refusing connections, which is the worst moment to need a restart.
        let gate = Arc::new(Gate::new(1));
        let first = gate.admit().expect("room for one");
        assert!(gate.admit().is_none());

        gate.set_ceiling(2);
        let second = gate.admit().expect("the raised ceiling was not read");

        // And lowering it refuses the next client rather than closing one that
        // already has a connection: taking those away is a drain, which is a
        // different thing with its own sequence.
        gate.set_ceiling(1);
        assert!(gate.admit().is_none());
        assert_eq!(gate.live(), 2, "an established client was closed");

        drop((first, second));
    }

    #[test]
    fn a_gate_of_zero_admits_nobody() {
        // Configuration validation refuses this, and the gate must not be the
        // thing that decides otherwise.
        assert!(Arc::new(Gate::new(0)).admit().is_none());
    }

    #[tokio::test]
    async fn a_client_that_says_nothing_is_closed_and_gives_its_slot_back() {
        // The cheapest denial of service there is: open the ceiling's worth of
        // sockets, send nothing, and the node is out of service with no
        // credentials and no traffic.
        let addr = fake_postgres().await;
        let mut context = context_for(addr);
        context.login_timeout = Duration::from_millis(150);
        let context = Arc::new(context);

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, _client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            session(ours, held.as_ref(), admitted),
        )
        .await
        .expect("a silent client was served forever");

        assert!(outcome.is_err());
        assert_eq!(gate.live(), 0, "its place under the ceiling was not freed");
        assert!(context.sessions.is_empty());
    }

    #[tokio::test]
    async fn a_client_that_authenticates_is_not_closed_by_the_login_timeout() {
        // The timeout ends where the client is told it is in. After that the
        // session is the client's to keep idle for as long as it likes, which
        // is what a connection pool is for.
        let addr = fake_postgres().await;
        let mut context = context_for(addr);
        context.login_timeout = Duration::from_millis(300);
        let context = Arc::new(context);

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // Well past the login timeout, doing nothing.
        tokio::time::sleep(Duration::from_millis(600)).await;

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        let answer = expect_answer(&mut client).await;
        assert_eq!(
            answer.first().map(|frame| frame.0),
            Some(Tag::ROW_DESCRIPTION),
            "a query with rows was answered without a description"
        );
        assert_eq!(answer[answer.len() - 2].0, Tag::COMMAND_COMPLETE);

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_client_the_proxy_kept_waiting_is_served_rather_than_dropped() {
        // The login deadline is for what the client owes this proxy. Once it
        // has authenticated, the waiting is the proxy's own: a grant, server
        // parameters, a connection from a pool. Ending its socket there closes
        // on a client that did everything right, with no message, which every
        // driver reports as a network fault. At a thousand connections that
        // was eight of them per run.
        let addr = fake_postgres_after(Duration::from_millis(400)).await;
        let mut context = context_for(addr);
        context.login_timeout = Duration::from_millis(150);
        let context = Arc::new(context);

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        // Small on purpose. The proxy's parameter burst does not fit, so the
        // write that tells the client it is in has to wait for the client to
        // read, which is what makes an expired deadline reachable here at all:
        // a write that completes on the first poll never sees one.
        let (ours, mut client) = tokio::io::duplex(64);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();

        // The upstream takes longer than the login timeout to answer, so the
        // deadline is long past by the time this client can be told it is in.
        //
        // This test does not fail deterministically against the old code: the
        // silent drop needed the write that tells the client it is in to be
        // pending on its first poll, and over a duplex that is a race. The
        // evidence for the fix is the stack: eight of a thousand clients per
        // run were dropped this way, and none are now.
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        let answer = expect_answer(&mut client).await;
        assert_eq!(
            answer.first().map(|frame| frame.0),
            Some(Tag::ROW_DESCRIPTION),
            "a query with rows was answered without a description"
        );
        assert_eq!(answer[answer.len() - 2].0, Tag::COMMAND_COMPLETE);

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn an_upstream_that_could_not_be_dialled_is_not_reported_as_a_full_one() {
        // `M80.0`, on the wire rather than in the type. A dial that fails is
        // the condition an operator most needs named correctly, because every
        // cause of it is outside the proxy: a certificate, a hostname, a route.
        // It used to arrive as `53300 too many connections`, which is the one
        // answer that sends them to look at capacity instead.
        //
        // Found by reverting `M75.0` and watching the e2e stack report a fleet
        // that could not reach its database as a fleet that was full.
        use tokio::io::AsyncReadExt;

        let (ours, mut client) = tokio::io::duplex(4096);
        let mut wire = Wire::new(ours, test_slab());

        let failed = why_upstream_failed(pgprox_core::pool::PoolError::ConnectFailed {
            server: ServerId::new("db-secret-internal.prod", 5432),
            reason: "TLS handshake failed: certificate has expired".to_owned(),
        });
        let refused: Result<(), ShellError> = Err(ShellError::Refused(failed));
        let _ = told(&mut wire, refused).await.unwrap_err();

        let mut header = [0_u8; 5];
        client.read_exact(&mut header).await.unwrap();
        assert_eq!(Tag(header[0]), Tag::ERROR_RESPONSE);
        let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        let mut body = vec![0; len - 4];
        client.read_exact(&mut body).await.unwrap();
        let rendered = String::from_utf8_lossy(&body);

        assert!(
            rendered.contains("08006"),
            "a dial failure did not report a connection failure: {rendered}"
        );
        assert!(
            !rendered.contains("53300"),
            "a dial failure still reports a capacity problem: {rendered}"
        );
        assert!(
            !rendered.contains("too many connections"),
            "the client is still told the server is full: {rendered}"
        );
        // And the operator's detail stays on the operator's side. The reason
        // names an upstream certificate; the client learns neither the reason
        // nor the host it belongs to.
        assert!(
            !rendered.contains("certificate") && !rendered.contains("db-secret-internal"),
            "the dial reason reached the client: {rendered}"
        );
    }

    #[tokio::test]
    async fn a_refusal_reaches_the_client_and_anything_else_passes_through() {
        // `told` is the one place a refusal from the pool or the parameter
        // fetch becomes a message on the wire. Both of its branches matter:
        // one has to write, and the other has to not invent a message for a
        // client that has already gone.
        use tokio::io::AsyncReadExt;

        let (ours, mut client) = tokio::io::duplex(4096);
        let mut wire = Wire::new(ours, test_slab());

        let refused: Result<(), ShellError> = Err(ShellError::Refused(ClientError::Draining));
        let error = told(&mut wire, refused).await.unwrap_err();
        assert!(matches!(error, ShellError::Refused(ClientError::Draining)));

        let mut header = [0_u8; 5];
        client.read_exact(&mut header).await.unwrap();
        assert_eq!(Tag(header[0]), Tag::ERROR_RESPONSE);
        let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        let mut body = vec![0; len - 4];
        client.read_exact(&mut body).await.unwrap();
        assert!(
            String::from_utf8_lossy(&body).contains("57P01"),
            "the client was not told why"
        );

        // A disconnect is not a refusal: there is nobody to tell.
        let gone: Result<(), ShellError> = Err(ShellError::Disconnected);
        assert!(matches!(
            told(&mut wire, gone).await.unwrap_err(),
            ShellError::Disconnected
        ));

        // And a success passes through untouched.
        assert_eq!(told(&mut wire, Ok(7)).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn one_session_costs_less_than_the_slab_buffer_it_no_longer_holds() {
        // Every connection is one spawned task holding one of these futures,
        // so its size is a per-connection cost that no buffer pool reduces.
        // It was 11,640 bytes and is 2,352. A future is the union of
        // everything alive across its awaits, and what was alive included a
        // 4 KiB stack array in `Wire::fill`, the startup negotiation, the
        // authentication exchange, and the frames of the two functions that
        // ran them, none of which a connection needs once it is serving.
        // The ceiling is 5 KiB, which the comment said was 3 for two
        // milestones after M7.50 lowered it from 6. A change that adds a
        // kilobyte fails this; one that adds a pointer does not.
        //
        // It is 5,048 bytes as `M9.23` left it, and that is 16 fewer than
        // before it, which is not luck: holding one session's state in one
        // struct costs less across an await than the same fields as eight
        // locals, and it paid for the sequence the cache holds back.
        //
        // 5,112 as `M74.0` leaves it, for the idle timeout. Two designs cost
        // more and were rejected rather than shipped: a second
        // `tokio::sync::watch::Receiver::changed()` alongside `shed`'s own
        // measured at 5,288, and a `tokio::time::Sleep` held directly at
        // 5,224. Both would have failed this. What is here instead is a
        // lookup through state the loop already carries; see
        // `Sessions::was_idle_timeout` and ADR 0030.
        //
        // 5,128 as `M90` cycle 6 leaves it, and the ceiling moves to 5.25 KiB
        // to hold it: `Relay` traded an 8-bit `holding` flag for a 16-byte
        // `Option<RouteTarget>`, because "is anything held" was not enough to
        // tell a pipelined statement that changed target from one that
        // didn't â€” the fix that closed the bug needs to know *what* is held,
        // not just whether. `RouteTarget` costs 16 bytes fully niched (an
        // `Option` of it costs no more, measured directly), which is not
        // reducible without a smaller hand-rolled encoding, and the modest,
        // deliberate bump here is preferred to complicating a type this
        // crate does not own for eight bytes of headroom.
        let context = Arc::new(context_for("127.0.0.1:1".parse().unwrap()));
        let gate = Arc::new(Gate::new(1));
        let admitted = gate.admit().unwrap();
        let (ours, _theirs) = tokio::io::duplex(64);

        let future = session(ours, context.as_ref(), admitted);
        let bytes = std::mem::size_of_val(&future);
        assert!(
            bytes < 5 * 1024 + 256,
            "the session future is {bytes} bytes, so a hundred thousand of them is {} MB \
             before a single buffer, socket or registry entry",
            bytes * 100_000 / 1024 / 1024
        );
    }

    #[tokio::test]
    async fn a_first_login_waits_for_a_full_server_rather_than_being_refused() {
        // `M140.0`. The first login of a database on a node reads the server's
        // startup parameters from a connection. That connection used to be
        // opened beside the pool, so when other databases already held the
        // server's whole allowance the open was refused at once and the
        // client was told `53300` at login, though its first query would
        // have waited its turn. In the fleet model and a real run, most
        // tenants that arrived after the cap filled were turned away this way.
        let addr = crate::fakepg::fake_postgres().await;
        let server = ServerId::new("127.0.0.1", addr.port());
        let clock = Arc::new(FakeClock::new());
        let cluster = pgprox_cluster::service::GossipCoordinator::new(
            NodeId::new(1),
            pgprox_cluster::coordinator::CoordinatorConfig {
                fleet_size: 1,
                ..pgprox_cluster::coordinator::CoordinatorConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn Clock>,
        );
        cluster.set_cap(
            server.clone(),
            pgprox_cluster::coordinator::ServerQuota {
                cap: 1,
                guaranteed_fraction: 1.0,
            },
        );
        let mut config = pgprox_core::config::Config::default();
        config.servers.push(pgprox_core::config::ServerConfig {
            server: server.clone(),
            max_connections: 1,
            guaranteed_fraction: 1.0,
        });
        let (_publish, current) = tokio::sync::watch::channel(Arc::new(config));
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let dialer = TcpUpstream::new(tls).with_admission(cluster, current);
        let mut context = context_dialling_with(addr, dialer);
        context.pool = LivePool::quota_managed(
            Arc::clone(&context.connector),
            Arc::clone(&context.clock),
            Arc::new(pgprox_pool::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let context = Arc::new(context);

        // Another database holds the server's one connection.
        let grant = grant_for(addr);
        let mut other = grant.primary.clone();
        other.database = "other".into();
        context.connector.learn(&other);
        context.connector.learn(&grant.primary);
        let held = context
            .pool
            .lease(&other.pool_key(), || {
                std::time::Instant::now() + Duration::from_secs(5)
            })
            .await
            .unwrap();

        let login = tokio::spawn({
            let context = Arc::clone(&context);
            async move { login_parameters(&context, &grant, 0).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !login.is_finished(),
            "a login was answered while the server was full: {:?}",
            login.await.unwrap()
        );

        // The other database's connection closes, and the quota pass gives
        // the waiting database its allowance.
        drop(held);
        context
            .pool
            .set_limit(&grant_for(addr).primary.pool_key(), 1);
        let parameters = tokio::time::timeout(Duration::from_secs(5), login)
            .await
            .expect("the login was still waiting once the server had room")
            .unwrap()
            .expect("the login failed once the server had room");
        assert!(
            parameters.iter().any(|(name, _)| name == "server_version"),
            "{parameters:?}"
        );
        // And the connection it read them from stays for the client's first
        // query rather than being closed after one question.
        assert_eq!(
            context
                .pool
                .all_stats()
                .into_iter()
                .find(|(key, _)| *key == grant_for(addr).primary.pool_key())
                .map(|(_, stats)| stats.idle),
            Some(1)
        );
    }

    #[tokio::test]
    async fn a_full_node_says_so_rather_than_dropping_the_socket() {
        // A dropped socket reads as a network fault to every driver and sends
        // the operator to the wrong place.
        use tokio::io::AsyncReadExt;

        let (ours, mut theirs) = tokio::io::duplex(4096);
        let client = tokio::spawn(async move {
            // A startup packet, so the refusal lands where a driver expects.
            let mut packet = Vec::new();
            pgprox_proto::encode_frontend::startup_message(
                &mut packet,
                pgprox_proto::encode::PROTOCOL_3_0,
                &[("user", "acme_app")],
            );
            tokio::io::AsyncWriteExt::write_all(&mut theirs, &packet)
                .await
                .unwrap();

            let mut header = [0_u8; 5];
            theirs.read_exact(&mut header).await.unwrap();
            let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
            let mut body = vec![0; len - 4];
            theirs.read_exact(&mut body).await.unwrap();
            (Tag(header[0]), body)
        });

        refuse_full(ours, 10, test_slab()).await.unwrap();
        let (tag, body) = client.await.unwrap();

        assert_eq!(tag, Tag::ERROR_RESPONSE);
        let rendered = String::from_utf8_lossy(&body);
        assert!(rendered.contains("53300"), "{rendered}");
        assert!(
            rendered.contains("too many connections"),
            "the client was not told why: {rendered}"
        );
    }

    use pgprox_core::auth::{Backend, ClaimSet, FakeCredentialResolver, PoolHints, TlsMode};
    use pgprox_core::clock::FakeClock;
    use pgprox_core::ids::{PoolKey, ServerId};
    use pgprox_core::secret::SecretString;
    use pgprox_pool::live::LivePool;
    use pgprox_pool::pool::PoolConfig;
    use pgprox_session::state::TlsPosture;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Entropy that is not, so a test's cancel keys are predictable.
    #[derive(Debug, Default)]
    struct Fixed;

    impl pgprox_session::cancel::Entropy for Fixed {
        fn next(&self) -> Option<u64> {
            Some(42)
        }
    }

    fn grant_for(addr: SocketAddr) -> Grant {
        Grant {
            replica_source: pgprox_core::auth::ReplicaSource::default(),
            shadow: None,
            tenant: pgprox_core::ids::TenantId::new("acme"),
            primary: Backend {
                zone: None,
                server: ServerId::new("127.0.0.1", addr.port()),
                database: "acme".into(),
                user: "acme_app".into(),
                password: SecretString::new("hunter2"),
                tls: TlsMode::Disabled,
            },
            replicas: Vec::new(),
            pool: PoolHints::default(),
            ttl: Duration::from_secs(60),
            claims: ClaimSet::default(),
        }
    }

    fn context_for(addr: SocketAddr) -> Context {
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        context_dialling_with(addr, TcpUpstream::new(tls))
    }

    /// [`context_for`], with the pool dialling through `dialer`, so a test
    /// can hold a clone of it and end its connections. `M114.1`.
    fn context_dialling_with(addr: SocketAddr, dialer: TcpUpstream) -> Context {
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let cancel_upstream = dialer.without_admission();
        let connector = Arc::new(PgConnector::new(dialer, test_slab()));
        let cancels = Arc::new(Registry::new(NodeId::new(1), Box::new(Fixed)));
        // `M90.5`. `context_for` built `sessions` and `cancels` as two
        // independent registries, same as production did before this: a
        // `Registration` dropped mid-transaction had no way to reach the
        // cancel registry it should also clean up.
        let sessions = Sessions::new();
        sessions.wire_cancels(Arc::clone(&cancels));

        Context {
            shadow: None,
            cache: None,
            slab: test_slab(),
            routes: Arc::new(crate::routes::RouteCounts::new()),
            recordings: Arc::new(crate::recording::Recordings::new()),
            node: NodeId::new(1),
            clock: Arc::clone(&clock),
            handshake: HandshakeConfig {
                // No certificates are configured in a test, and a listener
                // that required TLS would refuse every client before the part
                // under test.
                tls: TlsPosture::Optional,
                static_users: Vec::new(),
                tenant_scram: false,
            },
            resolver: Arc::new(
                FakeCredentialResolver::new().with_grant("good.token", grant_for(addr)),
            ),
            pool: LivePool::new(
                Arc::clone(&connector),
                clock,
                Arc::new(pgprox_pool::jitter::FixedJitter(0.0)),
                PoolConfig::default(),
            ),
            connector,
            cancel_upstream,
            parameters: Arc::new(ParameterCache::new()),
            sessions: Arc::clone(&sessions),
            cancels,
            acquire_timeout: Duration::from_secs(5),
            login_timeout: Duration::from_secs(30),
            client_idle_timeout: None,
            replay_refused: false,
            unnamed_prepare_threshold: 3,
            unnamed_plan_slots: 8,
            statics: None,
            observatory: pgprox_core::admin::FakeObservatory::new(NodeId::new(1)),
            tls: None,
            draining: crate::run::Shutdown::ringing(Arc::clone(&sessions)),
            closing: crate::run::Shutdown::ringing(Arc::clone(&sessions)),
            peers: pgprox_core::cluster::StaticPeers::new(std::collections::BTreeMap::new()),
            replicas: Arc::new(crate::replicas::ReplicaSets::new(
                TcpUpstream::new(
                    pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty())
                        .unwrap(),
                ),
                Arc::new(FakeClock::new()),
                crate::run::Shutdown::new(),
                test_slab(),
            )),
            primaries: Arc::new(crate::primary_watch::PrimaryWatches::new(
                TcpUpstream::new(
                    pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty())
                        .unwrap(),
                ),
                crate::run::Shutdown::new(),
                test_slab(),
                None,
                None,
            )),
        }
    }

    /// Reads one tagged message from a client's end.
    async fn expect<S: AsyncRead + Unpin>(io: &mut S) -> (Tag, Vec<u8>) {
        let mut header = [0_u8; 5];
        io.read_exact(&mut header).await.unwrap();
        let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        let mut body = vec![0; len - 4];
        io.read_exact(&mut body).await.unwrap();
        (Tag(header[0]), body)
    }

    fn startup_and_password(token: &str) -> Vec<u8> {
        startup_with_options(token, None)
    }

    /// The same, with runtime settings packed into `options` the way libpq
    /// packs a connection string's `options=` into the startup packet.
    fn startup_with_options(token: &str, options: Option<&str>) -> Vec<u8> {
        startup_with(token, options, &[])
    }

    /// The same, plus plain startup parameters the way libpq sends
    /// `client_encoding` and `application_name`.
    fn startup_with(token: &str, options: Option<&str>, extra: &[(&str, &str)]) -> Vec<u8> {
        let mut params = vec![("user", "acme_app"), ("database", "acme")];
        params.extend_from_slice(extra);
        if let Some(options) = options {
            params.push(("options", options));
        }
        let mut out = Vec::new();
        pgprox_proto::encode_frontend::startup_message(
            &mut out,
            pgprox_proto::encode::PROTOCOL_3_0,
            &params,
        );
        pgprox_proto::encode_frontend::password_message(&mut out, token);
        out
    }

    /// A context with a cache in it, and the cache, so a test can look inside.
    use pgprox_core::cache::{FakeQueryCache, QueryCache};

    fn context_with_cache(addr: SocketAddr) -> (Context, Arc<FakeQueryCache>) {
        let cache = FakeQueryCache::new();
        let mut context = context_for(addr);
        context.cache = Some(cache.clone());
        (context, cache)
    }

    /// A context with the real store in it, configured for `tenants`.
    ///
    /// The fake serves everybody, which is right for the tests that are about
    /// the relay and wrong for the ones that are about who the cache is for.
    /// Its clock comes back so a test can walk past a TTL.
    fn context_with_store(
        addr: SocketAddr,
        tenants: &[&str],
        ttl: Duration,
    ) -> (Context, Arc<pgprox_cache::Store>, Arc<FakeClock>) {
        use pgprox_core::config::{QueryCacheConfig, TenantCache};

        let clock = Arc::new(FakeClock::new());
        let store = pgprox_cache::Store::new(clock.clone());
        store.reconfigure(&QueryCacheConfig {
            max_bytes: 1024 * 1024,
            max_entry_bytes: QueryCacheConfig::default().max_entry_bytes,
            ttl_cap: Duration::from_secs(60),
            tenants: tenants
                .iter()
                .map(|name| (pgprox_core::ids::TenantId::new(name), TenantCache { ttl }))
                .collect(),
        });

        let mut context = context_for(addr);
        context.cache = Some(store.clone());
        (context, store, clock)
    }

    /// An entry for `acme`, so a test can watch it disappear.
    fn seed(cache: &Arc<FakeQueryCache>) -> pgprox_core::cache::CacheKey {
        let key = pgprox_core::cache::CacheKey {
            tenant: pgprox_core::ids::TenantId::new("acme"),
            // What `grant_for` resolves to, because the proxy under test
            // builds its keys from the grant rather than from the startup
            // packet. `M24.4`.
            database: Arc::from("acme"),
            user: Arc::from("acme_app"),
            normalized_sql: Arc::from("select 1"),
            params: Arc::from(&[][..]),
            result_formats: Arc::from(&[][..]),
            settings: Arc::from("public"),
        };
        let value = pgprox_core::cache::CachedResult {
            frames: Arc::from([0_u8; 4].as_slice()),
            ttl: Duration::from_secs(60),
        };
        cache.put(key.clone(), value);
        key
    }

    #[tokio::test]
    async fn a_move_of_this_sessions_primary_drops_its_tenants_cached_answers_once() {
        // `M111.3`. The cache is read before any acquire, so a session must
        // drop answers that may predate the promotion as soon as it sees the
        // topology moved, not at its next connection.
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let (context, cache) = context_with_cache(addr);
        let grant = grant_for(addr);
        let mut live = Live::new(&context, &grant);
        seed(&cache);

        assert!(
            !topology_moved(&context, &grant, &mut live, 0),
            "nothing moved yet"
        );
        assert_eq!(cache.len(), 1, "dropped answers with no move");

        // Some other primary on the node moving is not this session's move.
        context.primaries.override_for_test(
            ServerId::new("elsewhere", 5432),
            Backend {
                server: ServerId::new("elsewhere-2", 5432),
                ..grant.primary.clone()
            },
        );
        assert!(!topology_moved(&context, &grant, &mut live, 0));
        assert_eq!(
            cache.len(),
            1,
            "another primary's move dropped this tenant's answers"
        );

        context.primaries.override_for_test(
            grant.primary.server.clone(),
            Backend {
                server: ServerId::new("db-new", 5432),
                ..grant.primary.clone()
            },
        );
        assert_ne!(context.primaries.generation(), live.topology);
        assert!(
            !topology_moved(&context, &grant, &mut live, 0),
            "an unpinned session holding nothing must not be ended"
        );
        assert_eq!(
            cache.len(),
            0,
            "the moved primary's tenant kept its cached answers"
        );
        assert_eq!(live.moved_to, Some(ServerId::new("db-new", 5432)));

        // Seen once is acted on once.
        seed(&cache);
        assert!(!topology_moved(&context, &grant, &mut live, 0));
        assert_eq!(
            cache.len(),
            1,
            "the same move dropped the cache a second time"
        );
    }

    /// Drives a session far enough to have authenticated, then runs `sql`.
    async fn query_through_a_session(context: Arc<Context>, sql: &str) {
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let served = tokio::spawn(async move { session(ours, context.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut out = Vec::new();
        pgprox_proto::encode_frontend::query(&mut out, sql);
        client.write_all(&out).await.unwrap();
        expect(&mut client).await;

        drop(client);
        let _ = served.await;
    }

    /// Reads one query's whole answer, up to and including its `ReadyForQuery`.
    ///
    /// By terminator rather than by a frame count, because how many frames a
    /// query's answer has is the server's business: a `SELECT` carries a row
    /// description and an `UPDATE` does not, and a test that counted them was
    /// asserting the shape of the fake rather than the behaviour under test.
    async fn expect_answer<S: AsyncRead + Unpin>(io: &mut S) -> Vec<(Tag, Vec<u8>)> {
        let mut frames = Vec::new();
        loop {
            let frame = expect(io).await;
            let last = frame.0 == Tag::READY_FOR_QUERY;
            frames.push(frame);
            if last {
                return frames;
            }
        }
    }

    /// What the fake at `addr` was sent by sessions, with the replica poller's
    /// own probe left out.
    ///
    /// # Why a filter rather than a total
    ///
    /// `statements_seen` records every frame body the fake was sent, and the
    /// fake in these tests is the primary *and* the replica, so the poller's
    /// `REPLICA_QUERY` arrives on it too, on the poller's schedule rather than
    /// on the test's. A test that captured a total before a statement and
    /// compared it after was comparing a number a background task could change
    /// between the two reads.
    ///
    /// That is a flake in one direction and something worse in the other. The
    /// equality assertions failed about once in fifteen suite runs at high
    /// parallelism, reporting "a differently spelled statement missed" when the
    /// cache had hit and the poller had simply spoken. The `>` assertions could
    /// pass on a poller probe while the statement they were about never went
    /// upstream at all, which is a test that holds when the behaviour it names
    /// is broken. `M81.0`.
    ///
    /// The poller is doing its job here and is not the problem: what it exposed
    /// is that "what the server heard" and "what this session sent" were being
    /// treated as one number.
    fn client_traffic(addr: SocketAddr) -> Vec<String> {
        statements_seen(addr)
            .into_iter()
            .filter(|sql| sql != pgprox_session::probe::REPLICA_QUERY)
            .collect()
    }

    /// Runs `sql` through a session and returns what the client was sent back.
    async fn query_and_collect(context: Arc<Context>, sql: &str) -> Vec<(Tag, Vec<u8>)> {
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let served = tokio::spawn(async move { session(ours, context.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut out = Vec::new();
        pgprox_proto::encode_frontend::query(&mut out, sql);
        client.write_all(&out).await.unwrap();

        let got = expect_answer(&mut client).await;

        drop(client);
        let _ = served.await;
        got
    }

    #[tokio::test]
    async fn a_set_the_session_cannot_vouch_for_is_sent_again_next_transaction() {
        // `M102.8`. `touched` records a client's `SET` in both memories: the
        // session's takes the value, and the connection's records doubt,
        // because the `SET` may sit in a transaction that rolls back. So the
        // session's next transaction sends it again rather than trusting
        // what the connection was last told: the client's own `SET`, then
        // one replay.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });
        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        for sql in ["SET search_path = a", "SELECT 1"] {
            let mut out = Vec::new();
            pgprox_proto::encode_frontend::query(&mut out, sql);
            client.write_all(&out).await.unwrap();
            expect_answer(&mut client).await;
        }
        drop(client);
        let _ = served.await;

        let sets = client_traffic(addr)
            .iter()
            .filter(|sql| sql.starts_with("SET search_path = "))
            .count();
        assert_eq!(
            sets,
            2,
            "a parameter nobody could vouch for was trusted: {:?}",
            client_traffic(addr)
        );
    }

    #[tokio::test]
    async fn a_hit_is_served_without_taking_anything_from_the_pool() {
        // The property the whole milestone is for. M7.56 found 45% of this
        // proxy's CPU in the pool's lock, with the cost landing per connection
        // because contention tracks how many are queued. A statement answered
        // here never queues.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);
        let context = Arc::new(context);

        // First time through, from the server: a description, a completion and
        // a ReadyForQuery, which is what a real server answers a `SELECT` with.
        let first = query_and_collect(Arc::clone(&context), "SELECT 1").await;
        assert_eq!(first[0].0, Tag::ROW_DESCRIPTION);
        assert_eq!(cache.len(), 1, "the answer was not stored");

        let before = client_traffic(addr).len();

        // Second time, from the cache: the same bytes, and the fake server
        // never hears about it.
        let second = query_and_collect(Arc::clone(&context), "SELECT 1").await;
        assert_eq!(
            second, first,
            "the cached answer differed from the stored one"
        );
        assert_eq!(
            client_traffic(addr).len(),
            before,
            "a hit still sent the statement upstream: {:?}",
            client_traffic(addr)
        );

        // And it is still a statement. A hit that went uncounted makes every
        // ratio built on this counter wrong in the direction that flatters the
        // cache: the statements it served best are the ones missing from the
        // denominator, which is what `M9.16` was opened for.
        assert_eq!(
            context.routes.cache(),
            1,
            "a hit was answered and not counted"
        );
        assert_eq!(
            context.routes.primary(),
            1,
            "the miss that filled the cache was not counted as a primary statement"
        );
    }

    #[tokio::test]
    async fn what_is_stored_is_the_statements_answer_and_not_the_sessions() {
        // ADR 0022's payload shape. A `ReadyForQuery` answers the client's
        // framing rather than its question: the simple protocol gets one per
        // statement, an extended sequence gets one per `Sync`, and an entry
        // carrying one could only ever serve the protocol that filled it.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);
        let context = Arc::new(context);
        query_and_collect(Arc::clone(&context), "SELECT 1").await;

        let key = pgprox_core::cache::CacheKey {
            tenant: pgprox_core::ids::TenantId::new("acme"),
            // What `grant_for` resolves to, because the proxy under test
            // builds its keys from the grant rather than from the startup
            // packet. `M24.4`.
            database: Arc::from("acme"),
            user: Arc::from("acme_app"),
            normalized_sql: Arc::from("select 1"),
            params: Arc::from(&[][..]),
            // Never set, so the server's own default, which every session on
            // this tenant shares.
            result_formats: Arc::from(&[][..]),
            settings: Arc::from(""),
        };
        let stored = (cache.get(&key)).expect("nothing was stored");

        // What the fake answers a query with, and nothing else: the description
        // and the completion, and no `ReadyForQuery`.
        let text = b"SELECT 1\0";
        let mut want = row_description();
        want.push(Tag::COMMAND_COMPLETE.get());
        want.extend_from_slice(&u32::try_from(text.len() + 4).unwrap().to_be_bytes());
        want.extend_from_slice(text);

        assert_eq!(
            stored.frames.as_ref(),
            want.as_slice(),
            "the stored payload is not the statement's answer alone"
        );
    }

    #[tokio::test]
    async fn a_read_inside_a_transaction_is_neither_served_nor_stored() {
        // Two sessions rather than one, because a `BEGIN` drops the tenant's
        // entries on its way past: the entry this session could be wrongly
        // served has to be stored by somebody else after that.
        //
        // What the bug looked like. A cached answer ends in the transaction
        // status the server sent when it was recorded, which for an entry
        // stored by an idle session is `I`. Served to a session with a
        // transaction open, that tells the client its transaction ended while
        // the proxy goes on holding a connection with an open one on it.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);
        let context = Arc::new(context);
        let gate = Arc::new(Gate::new(10));

        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });
        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut out = Vec::new();
        pgprox_proto::encode_frontend::query(&mut out, "BEGIN");
        client.write_all(&out).await.unwrap();
        expect(&mut client).await;
        assert_eq!(
            expect(&mut client).await.1,
            vec![b'T'],
            "the fake did not open a transaction"
        );

        // Somebody else fills the cache while that transaction is open.
        query_through_a_session(Arc::clone(&context), "SELECT 1").await;
        assert_eq!(cache.len(), 1, "the other session stored nothing");

        let before = client_traffic(addr).len();
        let mut out = Vec::new();
        pgprox_proto::encode_frontend::query(&mut out, "SELECT 1");
        client.write_all(&out).await.unwrap();
        let answer = expect_answer(&mut client).await;
        assert_eq!(
            answer.last().map(|frame| frame.1.clone()),
            Some(vec![b'T']),
            "a hit told the client its transaction had ended"
        );
        assert!(
            client_traffic(addr).len() > before,
            "a read inside a transaction was answered from the cache: {:?}",
            client_traffic(addr)
        );

        // And nothing new was stored: its answer is visible only to this
        // transaction, and it ends in `T` rather than `I`.
        assert_eq!(
            cache.len(),
            1,
            "a read inside a transaction was stored for everyone else"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_tenant_nobody_opted_in_for_is_never_cached_for() {
        // ADR 0021's first consequence, at the layer a client would notice it.
        // Every node has a store now, so this is what makes "off by default"
        // true: the store is there and it serves nobody.
        let addr = fake_postgres().await;
        let (context, store, _clock) = context_with_store(addr, &[], Duration::from_secs(5));
        let context = Arc::new(context);

        query_and_collect(Arc::clone(&context), "SELECT 1").await;
        let after_first = client_traffic(addr).len();
        query_and_collect(Arc::clone(&context), "SELECT 1").await;

        assert_eq!(store.stats().entries, 0, "a result was stored for nobody");
        assert!(
            client_traffic(addr).len() > after_first,
            "the second statement was answered from a cache serving nobody: {:?}",
            client_traffic(addr)
        );
    }

    #[tokio::test]
    async fn an_entry_lives_for_the_configured_ttl_rather_than_the_grants() {
        // The relay has no opinion about staleness and says so. It used to
        // pass the grant's TTL, which is how long a credential may be trusted:
        // a different question that happens to have the same units.
        let addr = fake_postgres().await;
        let (context, store, clock) = context_with_store(addr, &["acme"], Duration::from_secs(5));
        let context = Arc::new(context);

        query_and_collect(Arc::clone(&context), "SELECT 1").await;
        assert_eq!(store.stats().entries, 1, "the answer was not stored");
        let after_first = client_traffic(addr).len();

        // Inside the TTL, the server hears nothing.
        query_and_collect(Arc::clone(&context), "SELECT 1").await;
        assert_eq!(client_traffic(addr).len(), after_first);
        assert_eq!(store.stats().hits, 1);

        // Past it, the statement goes upstream again. Whatever the grant said,
        // this is the number the document chose.
        clock.advance(Duration::from_secs(5));
        query_and_collect(Arc::clone(&context), "SELECT 1").await;
        assert!(
            client_traffic(addr).len() > after_first,
            "an entry outlived the configured TTL: {:?}",
            client_traffic(addr)
        );
        assert_eq!(store.stats().expired, 1);
    }

    #[tokio::test]
    async fn a_hit_survives_a_difference_in_layout_and_case() {
        // What normalisation buys. Two clients asking the same question in
        // different words share an entry.
        let addr = fake_postgres().await;
        let (context, _cache) = context_with_cache(addr);
        let context = Arc::new(context);

        query_and_collect(Arc::clone(&context), "SELECT 1").await;
        let before = client_traffic(addr).len();
        query_and_collect(Arc::clone(&context), "select   1").await;

        assert_eq!(
            client_traffic(addr).len(),
            before,
            "a differently spelled statement missed: {:?}",
            client_traffic(addr)
        );
    }

    #[tokio::test]
    async fn a_statement_the_rule_refuses_is_never_stored() {
        // Read-only, replica-safe, and never the same answer twice. The
        // cacheability rule is what keeps it out, and without that check this
        // would be stored and served.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);

        query_and_collect(Arc::new(context), "SELECT random()").await;

        assert_eq!(cache.len(), 0, "a volatile statement was cached");
    }

    #[test]
    fn the_cache_key_carries_the_database_and_the_role_the_grant_resolved_to() {
        // `M24.4`, the wiring half. `pgprox-cache` proves the two fields are
        // part of the key; this proves the proxy fills them from the grant
        // rather than leaving two sessions of one tenant to share an entry.
        //
        // From the grant and not from the startup packet: the startup database
        // is what the client asked for, and this is what the sidecar resolved
        // it to, which is where the rows actually came from.
        let addr: SocketAddr = "127.0.0.1:5432".parse().unwrap();
        let grant = grant_for(addr);
        let session = pgprox_session::resume::SessionMemory::default();
        let params: Arc<[u8]> = Arc::from(&[][..]);

        let text: Arc<[u8]> = Arc::from(&[][..]);
        let base = key_for(
            &grant,
            "SELECT 1",
            Arc::clone(&params),
            Arc::clone(&text),
            &session,
        );
        assert_eq!(base.database.as_ref(), "acme");
        assert_eq!(base.user.as_ref(), "acme_app");

        let mut elsewhere = grant_for(addr);
        elsewhere.primary.database = "acme_reporting".into();
        assert_ne!(
            key_for(
                &elsewhere,
                "SELECT 1",
                Arc::clone(&params),
                Arc::clone(&text),
                &session
            ),
            base,
            "one tenant's two databases built the same key"
        );

        let mut readonly = grant_for(addr);
        readonly.primary.user = "acme_readonly".into();
        assert_ne!(
            key_for(&readonly, "SELECT 1", params, text, &session),
            base,
            "two roles of one tenant built the same key"
        );
    }

    #[test]
    fn role_and_session_authorization_stay_off_the_replay_list() {
        // `M88.18`. `pgprox-cache`'s `settings.rs` says, in its own doc
        // comment, that `role` and `session_authorization` are absent from
        // `ANSWER_SHAPING` because they are absent from `pgprox-pool`'s
        // replay allowlist: a session that sets either is pinned, and a
        // pinned session is never cacheable, so the cache key does not need
        // to name them. That is two lists agreeing by design, not by
        // accident, and neither crate can check the other's list -
        // `pgprox-cache` depends on `pgprox-core` and nothing else in the
        // workspace, the same rule this test would otherwise violate. `bin/
        // pgprox` is the one place both are already dependencies, since
        // `key_for` above and `Replayable::DEFAULT` at the pin call site are
        // the two places this session's design actually meets.
        //
        // If `pgprox-pool` ever put either on the replay list, this
        // assumption would break silently: a session that set `role` would
        // stop pinning, its cache key would still omit `role`, and a cached
        // answer would be shared across roles - the exact hazard
        // `the_cache_key_carries_the_database_and_the_role_the_grant_resolved_to`
        // above exists to prevent for the grant's own role.
        let replayable = pgprox_pool::pin::Replayable::DEFAULT;
        for name in ["role", "session_authorization"] {
            assert!(
                !replayable.contains(name),
                "{name} became replayable in pgprox-pool; pgprox-cache's \
                 settings.rs assumes it never is and omits it from \
                 ANSWER_SHAPING on that assumption"
            );
            assert!(
                !pgprox_cache::settings::ANSWER_SHAPING.contains(&name),
                "{name} is in ANSWER_SHAPING while still absent from the \
                 replay allowlist - a session setting it is pinned and never \
                 reaches the cache, so this is dead weight in the key rather \
                 than a wrong one, but it means the two lists were edited \
                 out of step"
            );
        }
    }

    #[test]
    fn the_cache_key_carries_the_settings_the_answer_was_rendered_under() {
        // `M78.0`. `TimeZone` is on the replay allowlist, so a session sets it
        // without pinning and keeps it across a connection change. It reaches
        // no row and it renders every `timestamptz` in every row, so two
        // sessions of one tenant differing only in it were sharing an entry and
        // one of them was being told the wrong time.
        let addr: SocketAddr = "127.0.0.1:5432".parse().unwrap();
        let grant = grant_for(addr);
        let none: Arc<[u8]> = Arc::from(&[][..]);

        let default = pgprox_session::resume::SessionMemory::default();
        let base = key_for(
            &grant,
            "SELECT ts FROM t",
            Arc::clone(&none),
            Arc::clone(&none),
            &default,
        );

        let mut utc = pgprox_session::resume::SessionMemory::default();
        utc.params.record("timezone", "UTC");
        let mut york = pgprox_session::resume::SessionMemory::default();
        york.params.record("timezone", "America/New_York");

        let utc = key_for(
            &grant,
            "SELECT ts FROM t",
            Arc::clone(&none),
            Arc::clone(&none),
            &utc,
        );
        let york = key_for(
            &grant,
            "SELECT ts FROM t",
            Arc::clone(&none),
            Arc::clone(&none),
            &york,
        );

        assert_ne!(utc, york, "two time zones built the same key");
        assert_ne!(utc, base, "a set time zone keyed as the server default");
        assert!(
            base.settings.is_empty(),
            "a session that set nothing paid for a fingerprint"
        );
    }

    #[test]
    fn the_cache_key_carries_the_format_the_answer_was_encoded_in() {
        // The other half of `M78.0`. A `Bind` says how the server should encode
        // the columns it returns, and what is stored is the reply verbatim, so
        // an entry recorded in text served to a client that asked for binary is
        // rows it cannot decode.
        let addr: SocketAddr = "127.0.0.1:5432".parse().unwrap();
        let grant = grant_for(addr);
        let session = pgprox_session::resume::SessionMemory::default();
        let params: Arc<[u8]> = Arc::from(&[][..]);
        let text: Arc<[u8]> = Arc::from(&[][..]);
        let binary: Arc<[u8]> = Arc::from(&[0_u8, 1, 0, 1][..]);

        let as_text = key_for(
            &grant,
            "SELECT 1",
            Arc::clone(&params),
            Arc::clone(&text),
            &session,
        );
        let as_binary = key_for(&grant, "SELECT 1", Arc::clone(&params), binary, &session);

        assert_ne!(as_text, as_binary, "two encodings built the same key");
        // And a text-format bind still shares with the simple query of the same
        // SQL, which is what `M9.22` arranged and this had to leave standing.
        assert_eq!(
            as_text,
            key_for(&grant, "SELECT 1", params, text, &session),
            "a text bind stopped keying as a simple query"
        );
    }

    #[tokio::test]
    async fn a_write_through_the_relay_drops_the_tenants_entries() {
        // ADR 0021's improvement on the TTL bound, and the half that has to
        // land before anything is ever served: a cache that could serve but
        // never invalidate would hand out data this node watched go stale.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);
        let key = seed(&cache);
        assert_eq!(cache.len(), 1);

        query_through_a_session(Arc::new(context), "UPDATE t SET x = 1").await;

        assert!(
            (cache.get(&key)).is_none(),
            "a write left the tenant's entries in place"
        );
    }

    #[tokio::test]
    async fn a_write_sent_only_as_bind_still_invalidates() {
        // `M90`, cycle 6. The "prepare once, execute many" pattern: a
        // statement `Parse`d once and run again later via `Bind`/`Execute`/
        // `Sync` alone, which is how a driver with its own statement cache
        // sends every repeat execution. The first round trip below carries
        // the `Parse` and already invalidated correctly before this fix; the
        // second is the one this test is about, and is the ordinary shape a
        // session doing this pattern uses for every write after its first.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);
        let context = Arc::new(context);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(16384);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // Prepares the write once and runs it, which already invalidates
        // via the `Parse` this message carries.
        let mut first = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut first, "s1", "UPDATE t SET x = 1");
        pgprox_proto::encode_frontend::bind(&mut first, "", "s1");
        pgprox_proto::encode_frontend::execute(&mut first, "");
        pgprox_proto::encode_frontend::sync(&mut first);
        client.write_all(&first).await.unwrap();
        expect_answer(&mut client).await;

        // Seeded after that round trip rather than before, so this entry's
        // disappearance can only be explained by the second round below.
        let key = seed(&cache);
        assert_eq!(cache.len(), 1);

        // The same write again, with no `Parse` this time â€” the statement
        // is already prepared on this connection.
        let mut again = Vec::new();
        pgprox_proto::encode_frontend::bind(&mut again, "", "s1");
        pgprox_proto::encode_frontend::execute(&mut again, "");
        pgprox_proto::encode_frontend::sync(&mut again);
        client.write_all(&again).await.unwrap();
        expect_answer(&mut client).await;

        assert!(
            cache.get(&key).is_none(),
            "a write sent only as Bind, with no fresh Parse, left the tenant's entries in place"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_read_through_the_relay_leaves_the_cache_alone() {
        // The other half of the same claim. If every statement invalidated,
        // the test above would pass for a cache that was simply never used.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);
        let key = seed(&cache);

        query_through_a_session(Arc::new(context), "SELECT 1").await;

        assert!((cache.get(&key)).is_some(), "a read invalidated the cache");
    }

    #[tokio::test]
    async fn a_write_that_rolls_back_still_invalidates() {
        // Deliberately conservative, and worth a test so it is deliberate.
        // Waiting for the commit would buy a better hit rate and would mean
        // detecting a commit correctly on every path; getting that wrong means
        // not invalidating when we should, which is the unsafe direction.
        // Throwing entries away for a transaction that changed nothing costs a
        // miss.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);
        let key = seed(&cache);

        let context = Arc::new(context);
        query_through_a_session(Arc::clone(&context), "BEGIN; DELETE FROM t; ROLLBACK").await;

        assert!(
            (cache.get(&key)).is_none(),
            "a rolled-back write left the entries in place"
        );
    }

    #[tokio::test]
    async fn a_node_with_no_cache_serves_a_write_without_noticing() {
        // The default, and the guard that keeps the feature free for a node
        // that never asked for it: with no cache there is no classification
        // either.
        let addr = fake_postgres().await;
        let context = context_for(addr);
        assert!(context.cache.is_none(), "the default is not off");

        query_through_a_session(Arc::new(context), "UPDATE t SET x = 1").await;
    }

    #[tokio::test]
    async fn a_client_connects_queries_and_the_connection_goes_back_to_the_pool() {
        // The milestone in one test. Every crate in this workspace is on this
        // path: the handshake, the token exchange, the parameter probe, the
        // pool, the relay's release rule, and the session registry.
        let addr = fake_postgres().await;
        let context = context_for(addr);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let served = tokio::spawn({
            // The context has to outlive the task, and everything in it is
            // already shared.
            let context = Arc::new(context);
            let held = Arc::clone(&context);
            async move {
                let _ = session(ours, held.as_ref(), admitted).await;
                context
            }
        });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();

        // The credential request, then the acceptance: two authentication
        // messages, and reading one would leave the next assertion off by one.
        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);
        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);
        assert_eq!(
            expect(&mut client).await.0,
            Tag::PARAMETER_STATUS,
            "the client was not told what server it reached"
        );
        assert_eq!(expect(&mut client).await.0, Tag::BACKEND_KEY_DATA);
        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::READY_FOR_QUERY);
        assert_eq!(body, b"I");

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();

        // A row description first, as a real server sends for a query with
        // rows.
        assert_eq!(expect(&mut client).await.0, Tag::ROW_DESCRIPTION);
        assert_eq!(expect(&mut client).await.0, Tag::COMMAND_COMPLETE);
        assert_eq!(expect(&mut client).await.0, Tag::READY_FOR_QUERY);

        // Terminate, so the session ends and the task returns the context.
        let mut bye = Vec::new();
        pgprox_proto::encode_frontend::terminate(&mut bye);
        client.write_all(&bye).await.unwrap();

        let context = served.await.unwrap();
        let key = PoolKey::new(ServerId::new("127.0.0.1", addr.port()), "acme", "acme_app");
        let stats = pgprox_core::pool::UpstreamPool::stats(context.pool.as_ref(), &key);
        assert_eq!(
            stats.idle, 1,
            "the connection did not go back to the pool: {stats:?}"
        );
        assert_eq!(stats.active, 0);
        assert_eq!(context.sessions.transactions(), 1);
    }

    /// A context whose grant names one replica, both fakes on real sockets.
    ///
    /// A real clock, because the poller's freshness window is measured on one
    /// and a fake clock would leave every reading eternally new.
    fn with_a_replica(primary: SocketAddr, replica: SocketAddr) -> Context {
        let mut context = context_for(primary);
        let clock: Arc<dyn Clock> = Arc::new(pgprox_core::clock::SystemClock);
        context.clock = Arc::clone(&clock);
        context.replicas = Arc::new(crate::replicas::ReplicaSets::new(
            TcpUpstream::new(
                pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap(),
            ),
            clock,
            crate::run::Shutdown::new(),
            test_slab(),
        ));

        let mut grant = grant_for(primary);
        grant.replicas = vec![Backend {
            server: ServerId::new("127.0.0.1", replica.port()),
            ..grant_for(replica).primary
        }];
        context.resolver = Arc::new(FakeCredentialResolver::new().with_grant("good.token", grant));
        context
    }

    /// Sends one simple query and reads its whole answer.
    async fn said(client: &mut tokio::io::DuplexStream, sql: &str) {
        let mut out = Vec::new();
        pgprox_proto::encode_frontend::query(&mut out, sql);
        client.write_all(&out).await.unwrap();
        expect_answer(client).await;
    }

    /// A context whose grant leaves its replicas to discovery, and whose
    /// discovery finds standbys on `replica_port`. ADR 0043.
    fn discovering(primary: SocketAddr, replica_port: u16) -> Context {
        let mut context = context_for(primary);
        let clock: Arc<dyn Clock> = Arc::new(pgprox_core::clock::SystemClock);
        context.clock = Arc::clone(&clock);
        let upstream = TcpUpstream::new(
            pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap(),
        );
        let shutdown = crate::run::Shutdown::new();
        let discovery = crate::discovery::Discovery::new(
            pgprox_core::config::DiscoveryConfig {
                login_file: "unused".into(),
                tls_name: pgprox_core::config::DiscoveredTlsName::Primary,
                port: Some(replica_port),
                interval: Duration::from_millis(20),
                zones: Vec::new(),
                follow_promotion: false,
            },
            crate::discovery::tests::login(),
            upstream.clone(),
            Arc::clone(&clock),
            shutdown.clone(),
            test_slab(),
        );
        context.replicas = Arc::new(
            crate::replicas::ReplicaSets::new(upstream, clock, shutdown, test_slab())
                .with_discovery(Some(Arc::new(discovery))),
        );
        context
    }

    #[tokio::test]
    async fn a_session_follows_discovered_replicas_between_transactions() {
        // ADR 0043. The grant names no replicas and the resolver did not
        // say, so the primary's standbys are used. They arrive after the
        // session started, and go while it is still connected: each time the
        // session takes the new list at its next transaction.
        let primary = fake_postgres().await;
        let replica = fake_postgres().await;
        crate::fakepg::set_standbys(primary, &[(Some("127.0.0.1"), Some("streaming"))]);
        let context = Arc::new(discovering(primary, replica.port()));

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });
        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // Before discovery has answered there is nothing to read from but
        // the primary. Once it has, the next statement takes the list and
        // starts its poll, and once the replica is polled reads go to it.
        said(&mut client, "SELECT 'first'").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        said(&mut client, "SELECT 'second'").await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        said(&mut client, "SELECT 'third'").await;
        assert!(
            statements_seen(replica)
                .iter()
                .any(|sql| sql == "SELECT 'third'"),
            "a read did not reach the discovered replica: {:?}",
            statements_seen(replica)
        );

        // The standby goes. The session's next transaction takes the empty
        // list, and its read goes to the primary.
        crate::fakepg::set_standbys(primary, &[]);
        tokio::time::sleep(Duration::from_millis(150)).await;
        said(&mut client, "SELECT 'fourth'").await;
        assert!(
            statements_seen(primary)
                .iter()
                .any(|sql| sql == "SELECT 'fourth'"),
            "a read went to a replica discovery no longer lists"
        );

        drop(client);
        let _ = served.await;
    }

    /// How many connections a pool holds for a server.
    fn held_for(context: &Context, addr: SocketAddr) -> u32 {
        let key = PoolKey::new(ServerId::new("127.0.0.1", addr.port()), "acme", "acme_app");
        let stats = pgprox_core::pool::UpstreamPool::stats(context.pool.as_ref(), &key);
        stats.active + stats.idle
    }

    #[tokio::test]
    async fn a_session_that_wrote_does_not_read_from_a_replica_behind_its_write() {
        // Read-your-writes. The replica reports a position behind where the
        // primary says the write landed, so it is ineligible to this session
        // and eligible to everyone else.
        let primary = fake_postgres().await;
        let replica = fake_postgres().await;
        let context = Arc::new(with_a_replica(primary, replica));

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // Long enough for the poll loop, which the first statement starts, to
        // have made the replica eligible.
        let mut write = Vec::new();
        pgprox_proto::encode_frontend::query(&mut write, "INSERT INTO t VALUES (1)");
        client.write_all(&write).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;
        tokio::time::sleep(Duration::from_millis(600)).await;

        let mut read = Vec::new();
        pgprox_proto::encode_frontend::query(&mut read, "SELECT 1");
        client.write_all(&read).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        assert_eq!(
            held_for(&context, replica),
            0,
            "a session read from a replica that had not replayed its own write"
        );
        assert!(held_for(&context, primary) > 0);

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_write_asks_the_primary_its_position_only_when_a_replica_could_read() {
        // `M109.3`. The position is for keeping a session's reads off a
        // replica behind its write. A grant with no replicas sends every read
        // to the primary, so the round trip after its `COMMIT` measured
        // nothing anything compared against.
        let probe = "pg_current_wal_insert_lsn";
        let alone = fake_postgres().await;
        query_through_a_session(Arc::new(context_for(alone)), "UPDATE t SET x = 1").await;
        assert!(
            !statements_seen(alone).iter().any(|sql| sql.contains(probe)),
            "a grant with no replicas asked for a write position: {:?}",
            statements_seen(alone)
        );

        let primary = fake_postgres().await;
        let replica = fake_postgres().await;
        query_through_a_session(
            Arc::new(with_a_replica(primary, replica)),
            "UPDATE t SET x = 1",
        )
        .await;
        assert!(
            statements_seen(primary)
                .iter()
                .any(|sql| sql.contains(probe)),
            "a grant with a replica no longer asked for a write position: {:?}",
            statements_seen(primary)
        );
    }

    #[tokio::test]
    async fn a_prepared_statement_is_replayed_onto_the_connection_that_binds_it() {
        // The client's name for a statement is private to its connection to
        // this proxy: two sessions may both call one `s1`, and a session's
        // `s1` is bound on whichever connection the pool lends it next. What
        // goes on the wire is a name derived from the SQL, and the `Parse`
        // goes with it.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut extended = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut extended, "s1", "SELECT $1");
        pgprox_proto::encode_frontend::bind(&mut extended, "", "s1");
        pgprox_proto::encode_frontend::sync(&mut extended);
        client.write_all(&extended).await.unwrap();

        // The fake answers everything with a completion, so what matters is
        // what it was sent.
        expect(&mut client).await;
        expect(&mut client).await;

        let seen = statements_seen(addr);
        assert!(
            !seen.iter().any(|sql| sql.contains("s1")),
            "the client's private statement name reached the server: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn the_same_sql_declared_with_other_types_is_prepared_again() {
        // `M94.0`. Two sessions prepare `SELECT $1`, one declaring int8 and one
        // text, and share a pool. The statement name was derived from the SQL
        // alone, so the second session's `Parse` found its name already held
        // on the connection, was answered locally, and its `Bind` ran the
        // int8 statement. Against a real server that returned `bigint` to the
        // text client 400 times out of 600.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));

        for oid in [20_u32, 25] {
            let admitted = gate.admit().unwrap();
            let (ours, mut client) = tokio::io::duplex(8192);
            let held = Arc::clone(&context);
            let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

            client
                .write_all(&startup_and_password("good.token"))
                .await
                .unwrap();
            for _ in 0..5 {
                expect(&mut client).await;
            }

            let mut extended = Vec::new();
            pgprox_proto::encode_frontend::parse_typed(
                &mut extended,
                "s1",
                "SELECT $1",
                &oid.to_be_bytes(),
            );
            pgprox_proto::encode_frontend::bind(&mut extended, "", "s1");
            pgprox_proto::encode_frontend::sync(&mut extended);
            client.write_all(&extended).await.unwrap();
            expect(&mut client).await;
            expect(&mut client).await;

            drop(client);
            let _ = served.await;
        }

        let prepared: std::collections::HashSet<String> = statements_seen(addr)
            .into_iter()
            .filter(|frame| frame.starts_with("pgprox_") && frame.contains("SELECT $1"))
            .filter_map(|frame| frame.split('\0').next().map(str::to_owned))
            .collect();
        assert_eq!(
            prepared.len(),
            2,
            "two declared types reached the server as one statement: {prepared:?}"
        );
    }

    #[tokio::test]
    async fn a_statement_is_prepared_once_per_connection_rather_than_once_per_bind() {
        // The whole point of a prepared statement. The connection carries its
        // own record of what it holds, so the second transaction to bind the
        // same SQL sends no extra messages.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(16384);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut first = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut first, "s1", "SELECT $1");
        pgprox_proto::encode_frontend::bind(&mut first, "", "s1");
        pgprox_proto::encode_frontend::sync(&mut first);
        client.write_all(&first).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        let after_first = statements_seen(addr).len();
        assert!(
            after_first > 0,
            "nothing reached the server for the first statement"
        );

        // The same statement again, on a connection that has now seen it.
        let mut again = Vec::new();
        pgprox_proto::encode_frontend::bind(&mut again, "", "s1");
        pgprox_proto::encode_frontend::sync(&mut again);
        client.write_all(&again).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        // Counting `Parse`s rather than frames: the second `Bind` and its
        // `Sync` are new frames and are supposed to be.
        let parses = |from: usize| {
            statements_seen(addr)
                .into_iter()
                .skip(from)
                .filter(|sql| sql.contains("SELECT $1"))
                .count()
        };
        assert_eq!(
            parses(after_first),
            0,
            "the statement was prepared again on a connection that already held it: {:?}",
            statements_seen(addr)
        );

        drop(client);
        let _ = served.await;
    }

    /// A fake upstream that speaks the extended protocol the way Postgres does.
    ///
    /// The one property that matters: it sends no `ReadyForQuery` until it
    /// sees a `Sync`. A `Flush` gets nothing of its own, because there is no
    /// message meaning "that was all". `fake_postgres` answers every frame as
    /// though it were a simple query, which is enough for the rest of the
    /// suite and cannot show this.
    /// One frame's answer from the fake extended-protocol server.
    ///
    /// Split out of the accept loop, which clippy holds to a hundred lines.
    /// `parsed` is what this connection has been asked to prepare, by name.
    fn extended_answer(
        tag: u8,
        body: &[u8],
        parsed: &mut std::collections::BTreeSet<String>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let completion = |out: &mut Vec<u8>| {
            out.push(Tag::COMMAND_COMPLETE.get());
            let text = b"SELECT 1\0";
            out.extend_from_slice(&u32::try_from(text.len() + 4).unwrap().to_be_bytes());
            out.extend_from_slice(text);
        };

        // The position the proxy asks the primary for after a write, before it
        // lets the connection go. A fake that answered it with a bare completion
        // left every session that had written looking like one that still had:
        // `relay.wrote()` never cleared, so nothing after a write was cacheable
        // and `M9.26`'s test could not reach the path it was written for.
        // The replica poller's question, answered as a replica answers it.
        if tag == b'Q' && String::from_utf8_lossy(body).contains("pg_last_wal_replay_lsn") {
            out.extend_from_slice(&text_row(&[
                Some(crate::fakepg::REPLICA_REPLAYED),
                Some("t"),
            ]));
            encode::ready_for_query(&mut out, TxStatus::Idle);
            return out;
        }
        if tag == b'Q' && String::from_utf8_lossy(body).contains("pg_current_wal_insert_lsn") {
            out.extend_from_slice(&text_row(&[Some(PRIMARY_WRITTEN)]));
            encode::ready_for_query(&mut out, TxStatus::Idle);
            return out;
        }

        match tag {
            // Parse, answered with ParseComplete unless this connection already
            // holds the name. Postgres refuses that with 42P05, and a fake that
            // accepted it let the desync `M9.24` found pass every test in this
            // file: the proxy's record of what a connection holds is only
            // correct if something notices when it is not.
            b'P' => {
                let name = String::from_utf8_lossy(
                    &body[..body.iter().position(|b| *b == 0).unwrap_or(0)],
                )
                .into_owned();
                if String::from_utf8_lossy(body).contains("fail_here") {
                    let text = "SERROR\0C42703\0Mcolumn \"fail_here\" does not exist\0\0";
                    out.push(Tag::ERROR_RESPONSE.get());
                    out.extend_from_slice(&u32::try_from(text.len() + 4).unwrap().to_be_bytes());
                    out.extend_from_slice(text.as_bytes());
                } else if !name.is_empty() && parsed.contains(&name) {
                    let text = format!(
                        "SERROR\0C42P05\0Mprepared statement \"{name}\" already exists\0\0"
                    );
                    out.push(Tag::ERROR_RESPONSE.get());
                    out.extend_from_slice(&u32::try_from(text.len() + 4).unwrap().to_be_bytes());
                    out.extend_from_slice(text.as_bytes());
                } else {
                    parsed.insert(name);
                    out.extend_from_slice(&[b'1', 0, 0, 0, 4]);
                }
            }
            // Describe of a statement: the parameters it takes, then the row it
            // returns. Two messages, one of which ends the exchange.
            b'D' => {
                out.extend_from_slice(&[b't', 0, 0, 0, 6, 0, 0]);
                out.extend_from_slice(&[b'n', 0, 0, 0, 4]);
            }
            // Close of a statement. The server deallocates it, so this
            // connection no longer holds it and a later `Bind` naming it must
            // fail. Modelled because the proxy's record of what a connection
            // holds is only correct if something notices when it is not, which
            // is the argument the `42P05` arm above already makes for `Parse`.
            b'C' if body.first() == Some(&b'S') => {
                // The target byte, then the name.
                let rest = &body[1..];
                let name = String::from_utf8_lossy(
                    &rest[..rest.iter().position(|b| *b == 0).unwrap_or(0)],
                )
                .into_owned();
                parsed.remove(&name);
                out.extend_from_slice(&[b'3', 0, 0, 0, 4]);
            }
            b'B' => {
                // The statement name is the second string: the portal comes
                // first. A `Bind` naming a statement this connection does not
                // hold is `26000`, which is what Postgres answers and what a
                // proxy that lost track of a `Close` would provoke.
                let after_portal = body.iter().position(|b| *b == 0).map_or(0, |at| at + 1);
                let rest = &body[after_portal..];
                let name = String::from_utf8_lossy(
                    &rest[..rest.iter().position(|b| *b == 0).unwrap_or(0)],
                )
                .into_owned();
                if name.is_empty() || parsed.contains(&name) {
                    out.extend_from_slice(&[b'2', 0, 0, 0, 4]);
                } else {
                    let text = format!(
                        "SERROR\0C26000\0Mprepared statement \"{name}\" does not exist\0\0"
                    );
                    out.push(Tag::ERROR_RESPONSE.get());
                    out.extend_from_slice(&u32::try_from(text.len() + 4).unwrap().to_be_bytes());
                    out.extend_from_slice(text.as_bytes());
                }
            }
            b'E' => completion(&mut out),
            // Sync, and only Sync, produces a ReadyForQuery.
            b'S' => encode::ready_for_query(&mut out, TxStatus::Idle),
            // Flush. Postgres pushes out what it has and says nothing else,
            // which is what an empty buffer does here.
            b'H' => {}
            // A simple query, which a real server answers with a description
            // for anything that returns rows.
            _ => {
                if String::from_utf8_lossy(body)
                    .trim_start()
                    .to_uppercase()
                    .starts_with("SELECT")
                {
                    out.extend_from_slice(&row_description());
                }
                completion(&mut out);
                encode::ready_for_query(&mut out, TxStatus::Idle);
            }
        }
        out
    }

    async fn fake_postgres_extended() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = crate::fakepg::log_statements(addr);

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut len = [0_u8; 4];
                    if socket.read_exact(&mut len).await.is_err() {
                        return;
                    }
                    let mut body = vec![0; u32::from_be_bytes(len) as usize - 4];
                    let _ = socket.read_exact(&mut body).await;

                    let mut out = Vec::new();
                    encode::authentication_ok(&mut out);
                    encode::parameter_status(&mut out, "server_version", "17.2");
                    encode::backend_key_data(&mut out, ConnId::new(NodeId::new(9), 0x00AB_CDEF));
                    encode::ready_for_query(&mut out, TxStatus::Idle);
                    let _ = socket.write_all(&out).await;

                    // What this connection has been asked to prepare, by name.
                    let mut parsed: std::collections::BTreeSet<String> =
                        std::collections::BTreeSet::new();
                    // Whether an error in an extended-query sequence has the
                    // server skipping everything up to the next `Sync`, as a
                    // real one does: those frames get no answer and change
                    // nothing. `M97.6`.
                    let mut aborted = false;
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

                        // One entry per frame, by tag, so a test can see what
                        // reached the server. A held sequence that was answered
                        // from the cache leaves nothing here at all, which is
                        // the property `M9.23` is about.
                        // A simple query carries its SQL, so a test can tell
                        // the proxy's own statements (a replay, a restore, a
                        // read-back) from the replica poller's probe.
                        log.record(if header[0] == b'Q' {
                            format!(
                                "Q:{}",
                                String::from_utf8_lossy(&body).trim_end_matches('\0')
                            )
                        } else {
                            (header[0] as char).to_string()
                        });

                        if aborted && header[0] != b'S' {
                            continue;
                        }
                        let out = extended_answer(header[0], &body, &mut parsed);
                        aborted =
                            header[0] != b'Q' && out.first() == Some(&Tag::ERROR_RESPONSE.get());
                        if !out.is_empty() && socket.write_all(&out).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        addr
    }

    /// An authenticated client on a session of its own, for tests that send
    /// extended-protocol frames by hand.
    ///
    /// The gate lives inside the admitted guard, so the caller keeps only the
    /// two ends it needs: the client's socket and the session's task.
    async fn extended_client(
        context: &Arc<Context>,
    ) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(context);
        let served = tokio::spawn(async move {
            let _ = session(ours, held.as_ref(), admitted).await;
        });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        (client, served)
    }

    /// `Parse`, `Bind`, `Execute`, `Sync`: what a driver sends the first time it
    /// runs a parameterised statement.
    fn one_binding(sql: &str, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut out, "s1", sql);
        pgprox_proto::encode_frontend::bind_with_parameters(&mut out, "", "s1", &[Some(value)]);
        pgprox_proto::encode_frontend::execute(&mut out, "");
        pgprox_proto::encode_frontend::sync(&mut out);
        out
    }

    /// `Bind`, `Execute`, `Sync`: what a driver sends for a statement it has
    /// already parsed on this connection, which is every run after the first.
    ///
    /// The shape `M9.26` was wrong about. It carries no `Parse`, so nothing in
    /// the sequence names the statement by the client's own name, and a replay
    /// that could not read the name back had nothing to fall back on.
    fn a_binding(value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        pgprox_proto::encode_frontend::bind_with_parameters(&mut out, "", "s1", &[Some(value)]);
        pgprox_proto::encode_frontend::execute(&mut out, "");
        pgprox_proto::encode_frontend::sync(&mut out);
        out
    }

    /// The four frames the client is owed for [`one_binding`].
    async fn four_answers(client: &mut tokio::io::DuplexStream) -> Vec<Tag> {
        let mut tags = Vec::new();
        for _ in 0..4 {
            tags.push(
                tokio::time::timeout(Duration::from_secs(5), expect(client))
                    .await
                    .expect("the sequence was never answered")
                    .0,
            );
        }
        tags
    }

    #[tokio::test]
    async fn repeated_unnamed_reads_reuse_the_third_parse() {
        use pgprox_proto::encode_frontend as frontend;
        let addr = fake_postgres_extended().await;
        let context = Arc::new(context_for(addr));
        let (mut client, served) = extended_client(&context).await;
        let mut batch = Vec::new();
        frontend::parse(&mut batch, "", "SELECT $1");
        frontend::bind_with_parameters(&mut batch, "", "", &[Some(b"abc")]);
        frontend::execute(&mut batch, "");
        frontend::sync(&mut batch);
        for _ in 0..5 {
            client.write_all(&batch).await.unwrap();
            assert_eq!(
                four_answers(&mut client).await,
                [
                    Tag::PARSE_COMPLETE,
                    Tag::BIND_COMPLETE,
                    Tag::COMMAND_COMPLETE,
                    Tag::READY_FOR_QUERY
                ]
            );
        }
        let seen = statements_seen(addr);
        assert_eq!(seen.iter().filter(|frame| *frame == "P").count(), 3);
        assert_eq!(seen.iter().filter(|frame| *frame == "B").count(), 5);
        drop(client);
        served.await.unwrap();
    }

    #[tokio::test]
    async fn adaptive_eviction_and_close_keep_replies_in_order() {
        use pgprox_proto::encode_frontend as frontend;
        use std::sync::atomic::Ordering::Relaxed;
        let addr = fake_postgres_extended().await;
        let mut context = context_for(addr);
        context.unnamed_plan_slots = 1;
        context.unnamed_prepare_threshold = 1;
        let context = Arc::new(context);
        let (mut client, served) = extended_client(&context).await;
        for sql in ["SELECT 1", "SELECT 2", "SELECT 2"] {
            let mut batch = Vec::new();
            frontend::parse(&mut batch, "", sql);
            frontend::bind(&mut batch, "", "");
            frontend::execute(&mut batch, "");
            frontend::sync(&mut batch);
            client.write_all(&batch).await.unwrap();
            assert_eq!(
                four_answers(&mut client).await,
                [
                    Tag::PARSE_COMPLETE,
                    Tag::BIND_COMPLETE,
                    Tag::COMMAND_COMPLETE,
                    Tag::READY_FOR_QUERY
                ]
            );
        }
        let mut close = Vec::new();
        frontend::close_statement(&mut close, "");
        frontend::sync(&mut close);
        client.write_all(&close).await.unwrap();
        assert_eq!(expect(&mut client).await.0, Tag::CLOSE_COMPLETE);
        assert_eq!(expect(&mut client).await.0, Tag::READY_FOR_QUERY);
        assert_eq!(context.routes.promoted.load(Relaxed), 2);
        assert_eq!(context.routes.evicted.load(Relaxed), 1);
        assert_eq!(context.routes.reused.load(Relaxed), 1);
        assert_eq!(context.routes.invalidated.load(Relaxed), 1);
        drop(client);
        served.await.unwrap();
    }

    #[tokio::test]
    async fn failed_promotions_and_later_pipeline_parses_reach_the_server() {
        use pgprox_proto::encode_frontend as frontend;
        let addr = fake_postgres_extended().await;
        let mut context = context_for(addr);
        context.unnamed_prepare_threshold = 1;
        let context = Arc::new(context);
        let (mut client, served) = extended_client(&context).await;
        let mut bad = Vec::new();
        frontend::parse(&mut bad, "", "SELECT fail_here");
        frontend::sync(&mut bad);
        for _ in 0..2 {
            client.write_all(&bad).await.unwrap();
            assert_eq!(expect(&mut client).await.0, Tag::ERROR_RESPONSE);
            assert_eq!(expect(&mut client).await.0, Tag::READY_FOR_QUERY);
        }
        let mut batch = Vec::new();
        frontend::parse(&mut batch, "", "SELECT 1");
        frontend::parse(&mut batch, "", "SELECT 2");
        frontend::bind(&mut batch, "", "");
        frontend::sync(&mut batch);
        client.write_all(&batch).await.unwrap();
        assert_eq!(
            four_answers(&mut client).await,
            [
                Tag::PARSE_COMPLETE,
                Tag::PARSE_COMPLETE,
                Tag::BIND_COMPLETE,
                Tag::READY_FOR_QUERY,
            ]
        );
        assert_eq!(
            statements_seen(addr)
                .iter()
                .filter(|frame| *frame == "P")
                .count(),
            4
        );
        drop(client);
        served.await.unwrap();
    }

    #[tokio::test]
    async fn shadow_replays_named_statements_after_a_new_transaction_connection() {
        use pgprox_core::shadow::{Delivery, Offer, Rule, Sampling, Target, Writes};

        let live = fake_postgres_extended().await;
        let shadow = fake_postgres_extended().await;
        let mut context = context_for(live);
        let mut grant = grant_for(live);
        let backend = grant_for(shadow).primary;
        grant.shadow = Some(Box::new(pgprox_core::shadow::OfferSource::Offered(Offer {
            backend: Some(backend.clone()),
            sampling: Sampling::Transaction,
        })));
        context.resolver = Arc::new(FakeCredentialResolver::new().with_grant("good.token", grant));
        let mut config = pgprox_core::config::Config::default();
        config.shadow.targets.insert(
            "migration".into(),
            Target {
                server: backend.server,
                database: backend.database.to_string(),
                role: backend.user.to_string(),
                password_env: None,
                isolated: true,
                tls: false,
            },
        );
        config.shadow.tenants.insert(
            "acme".into(),
            Rule {
                targets: vec!["migration".into()],
                resolver: true,
                database: Some("acme".into()),
                role: Some("acme_app".into()),
                application: None,
                percent: 100,
                client_opt_in: false,
                sampling: Sampling::Session,
                writes: Writes::Commit,
                delivery: Delivery::Wait,
            },
        );
        config.shadow.wait_timeout = Duration::from_secs(3);
        let (tx, watch) = tokio::sync::watch::channel(Arc::new(config));
        let roots = tokio_rustls::rustls::RootCertStore::empty();
        let manager = crate::shadow::Manager::new(
            watch,
            TcpUpstream::new(pgprox_tls::client_config(roots).unwrap()),
            Arc::clone(&context.slab),
            Arc::clone(&context.primaries),
            Arc::clone(&context.replicas),
        );
        context.shadow = Some(Arc::clone(&manager));
        let (mut client, served) = extended_client(&Arc::new(context)).await;

        client
            .write_all(&one_binding("SELECT $1", b"first"))
            .await
            .unwrap();
        assert_eq!(
            four_answers(&mut client).await.last(),
            Some(&Tag::READY_FOR_QUERY)
        );
        client.write_all(&a_binding(b"second")).await.unwrap();
        for _ in 0..2 {
            expect(&mut client).await;
        }
        assert_eq!(expect(&mut client).await.0, Tag::READY_FOR_QUERY);
        let logged = crate::fakepg::statements_seen(shadow);
        assert_eq!(logged.iter().filter(|tag| tag.as_str() == "P").count(), 2);
        assert_eq!(logged.iter().filter(|tag| tag.as_str() == "B").count(), 2);
        assert!(manager.metrics().contains("outcome=\"match\"} 2"));

        let mut disabled = tx.borrow().as_ref().clone();
        disabled.shadow.tenants.clear();
        tx.send(Arc::new(disabled)).unwrap();
        client
            .write_all(&a_binding(b"after revocation"))
            .await
            .unwrap();
        for _ in 0..3 {
            expect(&mut client).await;
        }
        assert_eq!(crate::fakepg::statements_seen(shadow), logged);
        drop(client);
        served.await.unwrap();
    }

    #[tokio::test]
    async fn shadowing_leaves_live_replication_on_its_dedicated_socket() {
        let live = fake_postgres_extended().await;
        let mut context = context_for(live);
        let (_owner, watch) = tokio::sync::watch::channel(Arc::new(pgprox_core::config::Config {
            live_replication_limit: 1,
            ..pgprox_core::config::Config::default()
        }));
        let roots = tokio_rustls::rustls::RootCertStore::empty();
        let manager = crate::shadow::Manager::new(
            watch,
            TcpUpstream::new(pgprox_tls::client_config(roots).unwrap()),
            Arc::clone(&context.slab),
            Arc::clone(&context.primaries),
            Arc::clone(&context.replicas),
        );
        context.shadow = Some(Arc::clone(&manager));
        let context = Arc::new(context);
        let gate = Arc::new(Gate::new(2));
        let connect = || {
            let (socket, client) = tokio::io::duplex(8192);
            let context = Arc::clone(&context);
            let slot = gate.admit().unwrap();
            let served = tokio::spawn(async move { session(socket, &context, slot).await });
            (client, served)
        };
        let (mut first, served) = connect();
        let replication = startup_with("good.token", None, &[("replication", "database")]);
        first.write_all(&replication).await.unwrap();
        for _ in 0..5 {
            expect(&mut first).await;
        }
        let (mut second, refused) = connect();
        second.write_all(&replication).await.unwrap();
        assert_eq!(expect(&mut second).await.0, Tag::AUTHENTICATION);
        let (tag, body) = expect(&mut second).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(String::from_utf8_lossy(&body).contains("replication capacity"));
        assert!(refused.await.unwrap().is_err());

        assert_eq!(simple(&mut first, "IDENTIFY_SYSTEM").await.1, b'I');
        assert!(crate::fakepg::statements_seen(live).contains(&"Q:IDENTIFY_SYSTEM".into()));
        assert!(manager.metrics().contains("outcome=\"submitted\"} 0"));
        drop(first);
        served.await.unwrap().unwrap();
        assert!(manager.reserve_replication().is_some());
    }

    /// A `Parse` or a `Bind` of the unnamed statement, decoded.
    fn unnamed_frame(parse: bool, sql: &str) -> (Vec<u8>, Tag) {
        let mut out = Vec::new();
        if parse {
            pgprox_proto::encode_frontend::parse(&mut out, "", sql);
            (out[5..].to_vec(), Tag::PARSE)
        } else {
            pgprox_proto::encode_frontend::bind(&mut out, "", "");
            (out[5..].to_vec(), Tag::BIND)
        }
    }

    #[test]
    fn a_describe_of_a_statement_is_about_that_statement() {
        // `M97.5`, from psql's `\gdesc`: `Parse` and `Sync`, then `Describe`
        // and `Sync`. The connection can change between the two, and only a
        // frame read as being about a statement gets that statement parsed on
        // the new one first.
        use pgprox_proto::frontend::{FrontendMessage as Message, Target};

        let mut session = pgprox_session::resume::SessionMemory::default();
        for name in ["", "named"] {
            let mut out = Vec::new();
            pgprox_proto::encode_frontend::parse(&mut out, name, "SELECT 1");
            let frame = Frame::new(Tag::PARSE, &out[5..]);
            let parse = pgprox_proto::frontend::decode(&frame).unwrap();
            assert!(observe(&parse, &out[5..], &mut session).is_some());
        }

        let unnamed = Message::Describe {
            target: Target::Statement,
            name: "",
        };
        assert_eq!(
            unnamed_statement(&unnamed, &session).map(|s| s.sql.as_str()),
            Some("SELECT 1"),
            "a Describe of the unnamed statement was not read as one"
        );
        let named = Message::Describe {
            target: Target::Statement,
            name: "named",
        };
        assert!(
            statement_of(&named, &session).is_some(),
            "a Describe of a named statement was not read as one"
        );

        // A portal is not a statement, and the unnamed portal is not the
        // unnamed statement.
        let portal = Message::Describe {
            target: Target::Portal,
            name: "",
        };
        assert!(unnamed_statement(&portal, &session).is_none());
        assert!(statement_of(&portal, &session).is_none());
    }

    #[test]
    fn a_bind_of_the_unnamed_statement_reparses_it_on_a_connection_that_has_something_else() {
        use pgprox_pool::statements::GlobalName;

        // `M22.4`, and the mutant that made this worth writing: `holds_unnamed`
        // replaced by `true` survived every test in this file. That mutant is a
        // session that moved connections binding against whatever the previous
        // borrower left unnamed, which is not an error, it is the wrong query's
        // rows.
        let mut held = pgprox_pool::statements::ConnectionStatements::new(
            pgprox_pool::statements::StatementConfig::default(),
        );
        let (body, tag) = unnamed_frame(false, "");
        let frame = Frame::new(tag, &body);
        let bind = pgprox_proto::frontend::decode(&frame).unwrap();

        // A connection carrying somebody else's unnamed statement.
        held.note_unnamed("SELECT 'not yours'", &[]);
        assert!(
            prepare_unnamed(&bind, &GlobalName::for_sql("SELECT $1::int"), &mut held),
            "a bind was sent against a connection holding a different statement"
        );
        assert!(
            held.holds_unnamed("SELECT $1::int", &[]),
            "the parse was not recorded"
        );

        // And on the connection that now has it, nothing more is owed.
        assert!(
            !prepare_unnamed(&bind, &GlobalName::for_sql("SELECT $1::int"), &mut held),
            "the statement was parsed twice on one connection"
        );
    }

    #[test]
    fn the_clients_own_parse_of_the_unnamed_statement_needs_no_help() {
        use pgprox_pool::statements::GlobalName;

        // It is about to go upstream itself, so a second `Parse` would be this
        // proxy sending a frame the client did not ask for and owing the client
        // a `ParseComplete` it must not be shown.
        let mut held = pgprox_pool::statements::ConnectionStatements::new(
            pgprox_pool::statements::StatementConfig::default(),
        );
        let (body, tag) = unnamed_frame(true, "SELECT 1");
        let frame = Frame::new(tag, &body);
        let parse = pgprox_proto::frontend::decode(&frame).unwrap();

        assert!(!prepare_unnamed(
            &parse,
            &GlobalName::for_sql("SELECT 1"),
            &mut held
        ));
        // Recorded even so: the connection ends up holding it either way, and a
        // connection that forgot would re-parse on the next bind.
        assert!(held.holds_unnamed("SELECT 1", &[]));
    }

    #[test]
    fn only_a_parse_or_a_bind_naming_nothing_is_the_unnamed_statement() {
        // `unnamed_statement` replaced by `None` survived, which makes the whole
        // branch above dead and sends every unnamed frame down the named path.
        let mut session = pgprox_session::resume::SessionMemory::default();
        session.statements.parse("", "SELECT 1", &[]);
        session.statements.parse("s1", "SELECT 2", &[]);

        let (body, tag) = unnamed_frame(true, "SELECT 1");
        let frame = Frame::new(tag, &body);
        assert_eq!(
            unnamed_statement(&pgprox_proto::frontend::decode(&frame).unwrap(), &session)
                .map(|held| held.sql.as_str()),
            Some("SELECT 1"),
            "an unnamed Parse was not recognised as the unnamed statement"
        );

        // A named one is not it, however much else it looks the same.
        let mut named = Vec::new();
        pgprox_proto::encode_frontend::bind(&mut named, "", "s1");
        let body = named[5..].to_vec();
        let frame = Frame::new(Tag::BIND, &body);
        assert_eq!(
            unnamed_statement(&pgprox_proto::frontend::decode(&frame).unwrap(), &session)
                .map(|held| held.sql.as_str()),
            None
        );

        // Nor is a frame that names no statement at all.
        assert_eq!(
            unnamed_statement(&pgprox_proto::frontend::FrontendMessage::Sync, &session)
                .map(|held| held.sql.as_str()),
            None
        );

        // Nor one this session never parsed, which is the case that would
        // otherwise re-parse an empty string.
        let mut fresh = pgprox_session::resume::SessionMemory::default();
        let (body, tag) = unnamed_frame(false, "");
        let frame = Frame::new(tag, &body);
        assert_eq!(
            unnamed_statement(&pgprox_proto::frontend::decode(&frame).unwrap(), &fresh)
                .map(|held| held.sql.as_str()),
            None
        );
        let _ = &mut fresh;
    }

    #[test]
    fn a_describe_or_close_of_the_unnamed_statement_keeps_its_name() {
        // The third of the four `M22.4` found: the guard that routes these to
        // the pass-through arm survived being made `false`, which sends this
        // proxy's global name on a `Describe` of a statement the server knows
        // as the unnamed one.
        let mut session = pgprox_session::resume::SessionMemory::default();
        session.statements.parse("", "SELECT 1", &[]);

        // Built by hand: there is no `describe_statement` encoder, and both
        // frames are a target byte and a name, so writing them out says more
        // than a helper would.
        let mut described = vec![Tag::DESCRIBE.get(), 0, 0, 0, 6, b'S', 0];
        let mut closed = Vec::new();
        pgprox_proto::encode_frontend::close_statement(&mut closed, "");

        for whole in [std::mem::take(&mut described), closed] {
            let body = whole[5..].to_vec();
            let frame = Frame::new(Tag(whole[0]), &body);
            let message = pgprox_proto::frontend::decode(&frame).unwrap();

            assert_eq!(
                map_statement_name(&message, &body, &mut session).unwrap(),
                body,
                "an unnamed statement was renamed on the way out"
            );
        }
    }

    #[test]
    fn an_unnamed_parse_keeps_its_name_and_a_named_one_does_not() {
        // `M20.6`, and the assertion the end-to-end test below cannot make: it
        // is about which name left this process, and both behaviours produce a
        // working sequence.
        let mut session = pgprox_session::resume::SessionMemory::default();

        let mut named = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut named, "s1", "SELECT $1");
        let body = named[5..].to_vec();
        let frame = Frame::new(Tag::PARSE, &body);
        let message = pgprox_proto::frontend::decode(&frame).unwrap();
        let mapped = map_statement_name(&message, &body, &mut session).unwrap();
        assert!(
            mapped.starts_with(b"pgprox_"),
            "a named statement was not rewritten: {:?}",
            String::from_utf8_lossy(&mapped)
        );

        // The unnamed one goes as it arrived. Renaming it would make it a named
        // statement, which persists until it is closed, occupies a slot under
        // `per_connection_cap` and costs a `Close` round trip to evict.
        let mut unnamed = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut unnamed, "", "SELECT $1");
        let body = unnamed[5..].to_vec();
        let frame = Frame::new(Tag::PARSE, &body);
        let message = pgprox_proto::frontend::decode(&frame).unwrap();
        let mapped = map_statement_name(&message, &body, &mut session).unwrap();
        assert_eq!(
            mapped, body,
            "the unnamed statement was given a name, which makes it a different statement"
        );

        // And the session still knows its SQL, which is what lets a `Bind` of
        // it be re-parsed on a connection that has something else unnamed.
        assert_eq!(
            session.statements.get("").map(|held| held.sql.as_str()),
            Some("SELECT $1")
        );
    }

    #[tokio::test]
    async fn idle_release_enters_the_pool_without_allocating_a_future() {
        use pgprox_core::ids::NodeId;
        let addr = "127.0.0.1:1".parse().unwrap();
        let context = context_for(addr);
        let mut live = Live::new(&context, &grant_for(addr));
        let conn = ConnId::new(NodeId::new(1), 7);
        // No guard isolates the cost up to the handoff from the pool's own
        // bookkeeping. An empty handoff must still report disconnection.
        let measured = allocation_counter::measure(|| {
            let mut future = std::pin::pin!(release(&mut live, &context, conn, false));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(matches!(
                std::future::Future::poll(future.as_mut(), &mut cx),
                std::task::Poll::Ready(Err(ShellError::Disconnected))
            ));
        });
        assert_eq!(measured.count_total, 0, "{measured:?}");
    }

    #[test]
    fn named_bind_borrows_the_parameters_and_the_prepared_sql() {
        let mut session = pgprox_session::resume::SessionMemory::default();
        let sql = format!("SELECT $1 /*{}*/", "q".repeat(64 * 1024));
        session.statements.parse("cached", &sql, &[0, 0, 0, 23]);
        let mut input = Vec::new();
        let value = vec![42; 4096];
        pgprox_proto::encode_frontend::bind_with_parameters(
            &mut input,
            "cursor",
            "cached",
            &[Some(&value), None],
        );
        let mut out = Vec::with_capacity(input.len() + 64);
        let measured = allocation_counter::measure(|| {
            let (message, body, _) = decoded(Tag::BIND, &input[5..], &mut session).unwrap();
            let prepared = statement_of(&message, &session).unwrap();
            assert_eq!(prepared.sql, sql);
            queue_statement_name(
                &mut out,
                Frame::new(Tag::BIND, &body),
                0,
                7,
                6,
                prepared.global.as_str(),
            );
        });
        assert_eq!(measured.count_total, 0, "{measured:?}");
        let global = session.statements.get("cached").unwrap().global.as_str();
        assert_eq!(
            out[5..],
            pgprox_proto::rewrite::bind_statement(&input[5..], global).unwrap()
        );
        assert_eq!(
            out[1..5],
            u32::try_from(out.len() - 1).unwrap().to_be_bytes()
        );
    }

    #[test]
    fn a_bind_of_the_unnamed_statement_keeps_its_name_too() {
        let mut session = pgprox_session::resume::SessionMemory::default();
        session.statements.parse("", "SELECT $1", &[]);

        let mut out = Vec::new();
        pgprox_proto::encode_frontend::bind(&mut out, "", "");
        let body = out[5..].to_vec();
        let frame = Frame::new(Tag::BIND, &body);
        let message = pgprox_proto::frontend::decode(&frame).unwrap();

        assert_eq!(
            map_statement_name(&message, &body, &mut session).unwrap(),
            body,
            "a bind of the unnamed statement was pointed at a global name"
        );
    }

    #[tokio::test]
    async fn the_unnamed_statement_stays_unnamed_on_the_wire() {
        // `M20.6`. The unnamed statement and a named one are different things.
        // The unnamed one is replaced by the next `Parse` of it and does not
        // survive a `Close`; a named one persists until it is closed. Renaming
        // it made every one-shot query a driver sent through it a permanent
        // entry under `per_connection_cap`, evicting real statements and paying
        // a `Close` round trip to do it. pgcat excludes anonymous statements
        // from its own rewriting for the same reason.
        let addr = fake_postgres_extended().await;
        let context = Arc::new(context_for(addr));
        let (mut client, served) = extended_client(&context).await;

        let mut out = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut out, "", "SELECT $1");
        pgprox_proto::encode_frontend::bind_with_parameters(
            &mut out,
            "",
            "",
            &[Some(b"1".as_slice())],
        );
        pgprox_proto::encode_frontend::execute(&mut out, "");
        pgprox_proto::encode_frontend::sync(&mut out);
        client.write_all(&out).await.unwrap();

        let mut saw = Vec::new();
        loop {
            let (tag, body) = expect(&mut client).await;
            saw.push((tag, String::from_utf8_lossy(&body).into_owned()));
            if tag == Tag::READY_FOR_QUERY {
                break;
            }
        }
        assert!(
            !saw.iter().any(|(tag, _)| *tag == Tag::ERROR_RESPONSE),
            "the unnamed sequence failed: {saw:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_statement_the_client_closed_is_prepared_again_before_the_next_bind() {
        // A driver rotating its statement cache sends `Close` and then re-uses
        // the name. The `Close` is rewritten to this proxy's global name and
        // forwarded, so the server deallocates it; if nothing tells the
        // connection's record that, the next `Bind` names a statement the
        // server no longer has.
        let addr = fake_postgres_extended().await;
        let context = Arc::new(context_for(addr));
        let (mut client, served) = extended_client(&context).await;

        let mut first = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut first, "s1", "SELECT $1");
        pgprox_proto::encode_frontend::bind_with_parameters(
            &mut first,
            "",
            "s1",
            &[Some(b"1".as_slice())],
        );
        pgprox_proto::encode_frontend::execute(&mut first, "");
        pgprox_proto::encode_frontend::sync(&mut first);
        client.write_all(&first).await.unwrap();
        loop {
            if expect(&mut client).await.0 == Tag::READY_FOR_QUERY {
                break;
            }
        }

        // The client gives the name back.
        let mut closing = Vec::new();
        pgprox_proto::encode_frontend::close_statement(&mut closing, "s1");
        pgprox_proto::encode_frontend::sync(&mut closing);
        client.write_all(&closing).await.unwrap();
        loop {
            if expect(&mut client).await.0 == Tag::READY_FOR_QUERY {
                break;
            }
        }

        // And prepares it again, which is the whole point of having closed it.
        let mut again = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut again, "s1", "SELECT $1");
        pgprox_proto::encode_frontend::bind_with_parameters(
            &mut again,
            "",
            "s1",
            &[Some(b"1".as_slice())],
        );
        pgprox_proto::encode_frontend::execute(&mut again, "");
        pgprox_proto::encode_frontend::sync(&mut again);
        client.write_all(&again).await.unwrap();

        let mut saw = Vec::new();
        loop {
            let (tag, body) = expect(&mut client).await;
            saw.push((tag, String::from_utf8_lossy(&body).into_owned()));
            if tag == Tag::READY_FOR_QUERY {
                break;
            }
        }
        assert!(
            !saw.iter()
                .any(|(tag, body)| *tag == Tag::ERROR_RESPONSE && body.contains("26000")),
            "the bind named a statement the server had deallocated: {saw:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_close_the_server_skipped_after_an_error_is_not_taken_as_done() {
        // `M97.6`, from the `psql_pipeline` regression test. After an error in
        // an extended-query sequence the server skips every frame up to the
        // `Sync`. A `Close` in that window closes nothing, and the proxy took
        // it as done: the connection's record lost the statement the server
        // still held, and the next `Parse` of it was refused with `42P05`.
        let addr = fake_postgres_extended().await;
        let context = Arc::new(context_for(addr));
        let (mut client, served) = extended_client(&context).await;

        let mut first = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut first, "s1", "SELECT $1");
        pgprox_proto::encode_frontend::bind_with_parameters(
            &mut first,
            "",
            "s1",
            &[Some(b"1".as_slice())],
        );
        pgprox_proto::encode_frontend::execute(&mut first, "");
        pgprox_proto::encode_frontend::sync(&mut first);
        client.write_all(&first).await.unwrap();
        while expect(&mut client).await.0 != Tag::READY_FOR_QUERY {}

        // An error the client reads with a `Flush`, so the sequence is still
        // open and the server is skipping.
        let mut failing = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut failing, "", "SELECT fail_here");
        failing.extend_from_slice(&[b'H', 0, 0, 0, 4]);
        client.write_all(&failing).await.unwrap();
        assert_eq!(expect(&mut client).await.0, Tag::ERROR_RESPONSE);

        // A `Close` the server skips, then the `Sync` that ends the skipping.
        let mut closing = Vec::new();
        pgprox_proto::encode_frontend::close_statement(&mut closing, "s1");
        pgprox_proto::encode_frontend::sync(&mut closing);
        client.write_all(&closing).await.unwrap();
        assert_eq!(
            expect(&mut client).await.0,
            Tag::READY_FOR_QUERY,
            "a skipped Close was answered"
        );

        let mut again = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut again, "s1", "SELECT $1");
        pgprox_proto::encode_frontend::bind_with_parameters(
            &mut again,
            "",
            "s1",
            &[Some(b"1".as_slice())],
        );
        pgprox_proto::encode_frontend::execute(&mut again, "");
        pgprox_proto::encode_frontend::sync(&mut again);
        client.write_all(&again).await.unwrap();
        let mut saw = Vec::new();
        loop {
            let (tag, body) = expect(&mut client).await;
            saw.push((tag, String::from_utf8_lossy(&body).into_owned()));
            if tag == Tag::READY_FOR_QUERY {
                break;
            }
        }
        assert!(
            !saw.iter().any(|(tag, _)| *tag == Tag::ERROR_RESPONSE),
            "the statement the server still held was prepared again: {saw:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_discard_all_the_server_skipped_after_an_error_forgets_nothing() {
        // `M97.6`, found by mutation testing: the `Close` half of the skip
        // had a test and the `Parse` half did not. A `Parse` of `DISCARD ALL`
        // in the skipped window runs nothing, so the statements the session
        // and the connection hold are still held, and a `Bind` with no fresh
        // `Parse` must still reach them.
        let addr = fake_postgres_extended().await;
        let context = Arc::new(context_for(addr));
        let (mut client, served) = extended_client(&context).await;

        let mut first = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut first, "s1", "SELECT $1");
        pgprox_proto::encode_frontend::bind_with_parameters(
            &mut first,
            "",
            "s1",
            &[Some(b"1".as_slice())],
        );
        pgprox_proto::encode_frontend::execute(&mut first, "");
        pgprox_proto::encode_frontend::sync(&mut first);
        client.write_all(&first).await.unwrap();
        while expect(&mut client).await.0 != Tag::READY_FOR_QUERY {}

        let mut failing = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut failing, "", "SELECT fail_here");
        failing.extend_from_slice(&[b'H', 0, 0, 0, 4]);
        client.write_all(&failing).await.unwrap();
        assert_eq!(expect(&mut client).await.0, Tag::ERROR_RESPONSE);

        let mut discarding = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut discarding, "", "DISCARD ALL");
        pgprox_proto::encode_frontend::sync(&mut discarding);
        client.write_all(&discarding).await.unwrap();
        assert_eq!(
            expect(&mut client).await.0,
            Tag::READY_FOR_QUERY,
            "a skipped Parse was answered"
        );

        let mut again = Vec::new();
        pgprox_proto::encode_frontend::bind_with_parameters(
            &mut again,
            "",
            "s1",
            &[Some(b"1".as_slice())],
        );
        pgprox_proto::encode_frontend::execute(&mut again, "");
        pgprox_proto::encode_frontend::sync(&mut again);
        client.write_all(&again).await.unwrap();
        let mut saw = Vec::new();
        loop {
            let (tag, body) = expect(&mut client).await;
            saw.push((tag, String::from_utf8_lossy(&body).into_owned()));
            if tag == Tag::READY_FOR_QUERY {
                break;
            }
        }
        assert!(
            !saw.iter().any(|(tag, _)| *tag == Tag::ERROR_RESPONSE),
            "a DISCARD ALL the server never ran forgot s1: {saw:?}"
        );

        drop(client);
        let _ = served.await;
    }

    /// A session on the extended fake whose client connected with
    /// `application_name=from_startup`, past the startup answers.
    async fn extended_client_with_startup_name(
        context: &Arc<Context>,
    ) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(context);
        let served = tokio::spawn(async move {
            let _ = session(ours, held.as_ref(), admitted).await;
        });
        client
            .write_all(&startup_with_options(
                "good.token",
                Some("-c application_name=from_startup"),
            ))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        (client, served)
    }

    /// Reads frames up to and including the next `ReadyForQuery`.
    async fn to_ready(client: &mut tokio::io::DuplexStream) -> Vec<Tag> {
        let mut saw = Vec::new();
        loop {
            let (tag, _) = expect(client).await;
            saw.push(tag);
            if tag == Tag::READY_FOR_QUERY {
                return saw;
            }
        }
    }

    /// The simple queries the proxy itself sent after the last frame tagged
    /// `after`, the replica poller's probe left out.
    fn queries_after(addr: SocketAddr, after: &str) -> Vec<String> {
        let seen = statements_seen(addr);
        let from = seen
            .iter()
            .rposition(|tag| tag == after)
            .map_or(0, |i| i + 1);
        seen[from..]
            .iter()
            .filter_map(|tag| tag.strip_prefix("Q:"))
            .filter(|sql| *sql != pgprox_session::probe::REPLICA_QUERY)
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn a_reset_answered_by_a_flush_is_restored_only_once_the_sequence_ends() {
        // `M97.1`, found in review. The restore ran after every answer, a
        // `Flush`'s included. After `Parse(RESET x)` and a `Flush` nothing has
        // run yet: a `SET` sent then runs before the client's `Execute` resets
        // the value again, and a simple query in the middle of a sequence
        // drops the client's unnamed statement. It waits for the `Sync`.
        let addr = fake_postgres_extended().await;
        let context = Arc::new(context_for(addr));
        let (mut client, served) = extended_client_with_startup_name(&context).await;

        let mut parsing = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut parsing, "", "RESET application_name");
        parsing.extend_from_slice(&[b'H', 0, 0, 0, 4]);
        client.write_all(&parsing).await.unwrap();
        assert_eq!(expect(&mut client).await.0, Tag::PARSE_COMPLETE);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            queries_after(addr, "P"),
            Vec::<String>::new(),
            "a restore ran before the RESET did: {:?}",
            statements_seen(addr)
        );

        let mut running = Vec::new();
        pgprox_proto::encode_frontend::bind_with_parameters(&mut running, "", "", &[]);
        pgprox_proto::encode_frontend::execute(&mut running, "");
        pgprox_proto::encode_frontend::sync(&mut running);
        client.write_all(&running).await.unwrap();
        to_ready(&mut client).await;
        for _ in 0..50 {
            if !queries_after(addr, "S").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            queries_after(addr, "S"),
            vec!["SET application_name = 'from_startup'".to_owned()],
            "the client's value was not put back once: {:?}",
            statements_seen(addr)
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_set_the_server_skipped_after_an_error_changes_no_setting() {
        // `M97.6`, found in review. A `Parse` the server skips runs nothing,
        // and the `SET` in it was still recorded as the session's value and
        // as a name the connection could no longer vouch for, so the proxy
        // went on to ask the server about a setting nothing had changed.
        let addr = fake_postgres_extended().await;
        let context = Arc::new(context_for(addr));
        let (mut client, served) = extended_client(&context).await;

        let mut failing = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut failing, "", "SELECT fail_here");
        failing.extend_from_slice(&[b'H', 0, 0, 0, 4]);
        client.write_all(&failing).await.unwrap();
        assert_eq!(expect(&mut client).await.0, Tag::ERROR_RESPONSE);

        let mut skipped = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut skipped, "", "SET application_name = 'skipped'");
        pgprox_proto::encode_frontend::sync(&mut skipped);
        client.write_all(&skipped).await.unwrap();
        to_ready(&mut client).await;

        let mut next = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut next, "", "SELECT 1");
        pgprox_proto::encode_frontend::bind_with_parameters(&mut next, "", "", &[]);
        pgprox_proto::encode_frontend::execute(&mut next, "");
        pgprox_proto::encode_frontend::sync(&mut next);
        client.write_all(&next).await.unwrap();
        to_ready(&mut client).await;

        let seen = statements_seen(addr);
        let failed = seen.iter().position(|tag| tag == "P").unwrap();
        let ours: Vec<&String> = seen[failed..]
            .iter()
            .filter(|tag| {
                tag.strip_prefix("Q:")
                    .is_some_and(|sql| sql != pgprox_session::probe::REPLICA_QUERY)
            })
            .collect();
        assert!(
            ours.is_empty(),
            "a SET the server never ran was replayed or read back: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn two_bindings_of_one_statement_are_served_separately() {
        // The acceptance criterion `M9.17` was opened for. Until the parameters
        // reached the key, `SELECT $1` with 1 and with 2 shared an entry, which
        // is one question answered with another's rows.
        let addr = fake_postgres_extended().await;
        let (context, cache) = context_with_cache(addr);
        let context = Arc::new(context);
        let (mut client, served) = extended_client(&context).await;

        // A miss: the whole sequence goes upstream and its answer is stored.
        client
            .write_all(&one_binding("SELECT $1", b"1"))
            .await
            .unwrap();
        assert_eq!(
            four_answers(&mut client).await,
            vec![
                Tag(b'1'),
                Tag(b'2'),
                Tag::COMMAND_COMPLETE,
                Tag::READY_FOR_QUERY
            ]
        );
        assert_eq!(cache.len(), 1, "the sequence's answer was not stored");

        // The same binding again: answered here, and the server never hears it.
        let before = client_traffic(addr).len();
        client
            .write_all(&one_binding("SELECT $1", b"1"))
            .await
            .unwrap();
        assert_eq!(
            four_answers(&mut client).await,
            vec![
                Tag(b'1'),
                Tag(b'2'),
                Tag::COMMAND_COMPLETE,
                Tag::READY_FOR_QUERY
            ],
            "the assembled hit is not the answer the client was owed"
        );
        assert_eq!(context.routes.cache(), 1, "the hit was not counted");
        assert_eq!(
            client_traffic(addr).len(),
            before,
            "a hit still sent the sequence upstream: {:?}",
            client_traffic(addr)
        );

        // A different binding is a different question. The parameter also
        // crosses the inspection prefix and still fits the cache input budget.
        let other = vec![b'2'; 9000];
        client
            .write_all(&one_binding("SELECT $1", &other))
            .await
            .unwrap();
        four_answers(&mut client).await;
        assert_eq!(
            context.routes.cache(),
            1,
            "a second binding was served the first's answer"
        );
        assert_eq!(cache.len(), 2, "two bindings shared one entry");

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_replayed_sequence_leaves_the_connection_recorded_correctly() {
        // What `M9.24`'s first run found, at 177 errors in fifteen seconds.
        //
        // A held frame was stored after the statement-name rewrite, so the
        // replay decoded a `Parse` whose name was already this proxy's own.
        // `statement_of` looks that name up in a map keyed by the client's name,
        // found nothing, and the connection's record of what it holds was never
        // updated. The server held the statement and the proxy believed it did
        // not, so the next `Bind` on that connection prepared it again:
        // `prepared statement "pgprox_..." already exists`, and after that
        // `does not exist` as the two sides diverged further.
        //
        // The second sequence is the assertion. It only reaches the server
        // because the write in between drops the entry the first one stored.
        let addr = fake_postgres_extended().await;
        let (context, _cache) = context_with_cache(addr);
        let context = Arc::new(context);
        let (mut client, served) = extended_client(&context).await;

        client
            .write_all(&one_binding("SELECT $1", b"1"))
            .await
            .unwrap();
        assert_eq!(
            four_answers(&mut client).await,
            vec![
                Tag(b'1'),
                Tag(b'2'),
                Tag::COMMAND_COMPLETE,
                Tag::READY_FOR_QUERY
            ]
        );

        // A write, which drops what the read stored.
        let mut write = Vec::new();
        pgprox_proto::encode_frontend::query(&mut write, "UPDATE t SET a = 1");
        client.write_all(&write).await.unwrap();
        for _ in 0..2 {
            expect(&mut client).await;
        }

        // The same sequence again, now a miss, and it is replayed onto the same
        // connection the first one prepared the statement on.
        client
            .write_all(&one_binding("SELECT $1", b"1"))
            .await
            .unwrap();
        assert_eq!(
            four_answers(&mut client).await,
            vec![
                Tag(b'1'),
                Tag(b'2'),
                Tag::COMMAND_COMPLETE,
                Tag::READY_FOR_QUERY
            ],
            "the replayed statement was prepared twice on one connection"
        );

        // And the shape with no `Parse` in it at all, which is every run after
        // a driver's first: another write to drop the entry, then a `Bind` for
        // the statement this session parsed earlier. Nothing in this sequence
        // carries the client's name for it, so a replay that reads the name out
        // of the frames it holds has to have held the client's own bytes.
        client.write_all(&write).await.unwrap();
        for _ in 0..2 {
            expect(&mut client).await;
        }

        client.write_all(&a_binding(b"1")).await.unwrap();
        let mut tags = Vec::new();
        for _ in 0..3 {
            tags.push(
                tokio::time::timeout(Duration::from_secs(5), expect(&mut client))
                    .await
                    .expect("the second binding was never answered")
                    .0,
            );
        }
        assert_eq!(
            tags,
            vec![Tag(b'2'), Tag::COMMAND_COMPLETE, Tag::READY_FOR_QUERY],
            "a sequence with no Parse in it could not be replayed"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_sequence_with_no_parse_in_it_can_still_be_replayed() {
        // `M9.26`, and the ordering is the whole test.
        //
        // A held frame was stored after the statement-name rewrite, so a replay
        // decoded a `Bind` naming this proxy's own global name and looked it up
        // in a map keyed by the client's name. It only shows when the sequence
        // that would have inserted an alias never ran: a hit replays nothing, so
        // the next sequence is the first thing to reach the server, and a
        // `Bind`, `Execute`, `Sync` is what every driver sends once it believes
        // the statement is prepared.
        //
        // The simple query is how the entry gets there without a replay: `M9.22`
        // made both protocols store the same payload, so a `Bind` with nothing
        // bound has the same key as the simple query of the same SQL.
        let addr = fake_postgres_extended().await;
        let (context, cache) = context_with_cache(addr);
        let context = Arc::new(context);
        let (mut client, served) = extended_client(&context).await;

        let mut simple = Vec::new();
        pgprox_proto::encode_frontend::query(&mut simple, "SELECT 1");
        client.write_all(&simple).await.unwrap();
        expect_answer(&mut client).await;
        assert_eq!(cache.len(), 1, "the simple query stored nothing");

        // The extended sequence for the same statement: a hit, so nothing is
        // replayed and nothing upstream learns the name.
        let mut prepared = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut prepared, "s1", "SELECT 1");
        pgprox_proto::encode_frontend::bind(&mut prepared, "", "s1");
        pgprox_proto::encode_frontend::execute(&mut prepared, "");
        pgprox_proto::encode_frontend::sync(&mut prepared);
        client.write_all(&prepared).await.unwrap();
        assert_eq!(
            four_answers(&mut client).await,
            vec![
                Tag(b'1'),
                Tag(b'2'),
                Tag::COMMAND_COMPLETE,
                Tag::READY_FOR_QUERY
            ]
        );
        assert_eq!(context.routes.cache(), 1, "the sequence was not a hit");

        // A write drops it, and now the `Bind` has to go upstream.
        let mut write = Vec::new();
        pgprox_proto::encode_frontend::query(&mut write, "UPDATE t SET a = 1");
        client.write_all(&write).await.unwrap();
        for _ in 0..2 {
            expect(&mut client).await;
        }

        let mut rebind = Vec::new();
        pgprox_proto::encode_frontend::bind(&mut rebind, "", "s1");
        pgprox_proto::encode_frontend::execute(&mut rebind, "");
        pgprox_proto::encode_frontend::sync(&mut rebind);
        client.write_all(&rebind).await.unwrap();

        let mut tags = Vec::new();
        for _ in 0..3 {
            tags.push(
                tokio::time::timeout(Duration::from_secs(5), expect(&mut client))
                    .await
                    .expect("the replayed sequence was never answered")
                    .0,
            );
        }
        assert_eq!(
            tags,
            vec![Tag(b'2'), Tag::COMMAND_COMPLETE, Tag::READY_FOR_QUERY],
            "a sequence with no Parse in it was refused rather than replayed"
        );
        assert_eq!(
            context.routes.cache(),
            1,
            "the replayed sequence was answered from the cache after a write"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_simple_query_is_not_served_a_sequences_payload_without_a_description() {
        // `M9.27`. ADR 0022 says one payload serves both protocols, and `M9.22`
        // built it, but the two do not store the same thing: a server sends a
        // `RowDescription` for every simple query with rows, and for an
        // `Execute` only if the client sent a `Describe`. So a sequence that
        // asked for none stores a payload with none, and a simple query served
        // that entry would get its rows with nothing describing them, which no
        // driver can read.
        //
        // The extended sequence goes first, so the entry in the cache is the
        // one without a description.
        let addr = fake_postgres_extended().await;
        let (context, cache) = context_with_cache(addr);
        let context = Arc::new(context);
        let (mut client, served) = extended_client(&context).await;

        let mut prepared = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut prepared, "s1", "SELECT 1");
        pgprox_proto::encode_frontend::bind(&mut prepared, "", "s1");
        pgprox_proto::encode_frontend::execute(&mut prepared, "");
        pgprox_proto::encode_frontend::sync(&mut prepared);
        client.write_all(&prepared).await.unwrap();
        four_answers(&mut client).await;
        assert_eq!(cache.len(), 1, "the sequence stored nothing");

        // The same statement, asked the simple way. It is owed a description
        // and the entry has none, so this has to reach the server.
        let mut simple = Vec::new();
        pgprox_proto::encode_frontend::query(&mut simple, "SELECT 1");
        client.write_all(&simple).await.unwrap();
        let answer = expect_answer(&mut client).await;

        assert_eq!(
            answer.first().map(|frame| frame.0),
            Some(Tag::ROW_DESCRIPTION),
            "a simple query was served a payload with nothing describing its rows"
        );
        assert_eq!(
            context.routes.cache(),
            0,
            "a simple query was answered from an entry it could not use"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_served_sequence_takes_nothing_from_the_pool() {
        // The whole point of holding the sequence back rather than serving at
        // the `Execute`. Forwarding a `Parse` acquires, so a hit there would
        // have paid for the pool before it looked anything up, and `M7.56` put
        // 45% of this proxy's CPU in that lock.
        // The pool is emptied and capped before the hit, so a sequence that
        // needed a connection could not have one: the assertion is that the
        // client is answered anyway.
        let addr = fake_postgres_extended().await;
        let (mut context, _cache) = context_with_cache(addr);
        // Short, so a version of this that did acquire fails on the answer
        // rather than on the clock.
        context.acquire_timeout = Duration::from_millis(250);
        let context = Arc::new(context);
        let key = grant_for(addr).primary.pool_key();

        // Fill the cache, on a session that then goes away and leaves its
        // connection idle in the pool.
        let (mut first, first_task) = extended_client(&context).await;
        first
            .write_all(&one_binding("SELECT $1", b"1"))
            .await
            .unwrap();
        four_answers(&mut first).await;
        drop(first);
        let _ = first_task.await;

        // A second session takes that idle connection and keeps it: a `Parse`
        // the cacheability rule refuses, ended with a `Flush` rather than a
        // `Sync`, so the sequence stays open and the connection stays out.
        // `random()` rather than a write, because a write would drop the entry
        // this test is about.
        let (mut holding, holding_task) = extended_client(&context).await;
        let mut open = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut open, "volatile", "SELECT random()");
        open.extend_from_slice(&[b'H', 0, 0, 0, 4]);
        holding.write_all(&open).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), expect(&mut holding))
                .await
                .expect("the holding session was never answered")
                .0,
            Tag(b'1')
        );
        assert_eq!(
            context.pool.stats(&key),
            pgprox_core::pool::PoolStats {
                active: 1,
                idle: 0,
                waiting: 0,
                limit: 20,
            },
            "the holding session did not take the only connection"
        );

        // And now nothing more may be opened.
        context.pool.set_limit(&key, 1);

        let (mut client, served) = extended_client(&context).await;
        client
            .write_all(&one_binding("SELECT $1", b"1"))
            .await
            .unwrap();
        assert_eq!(
            four_answers(&mut client).await,
            vec![
                Tag(b'1'),
                Tag(b'2'),
                Tag::COMMAND_COMPLETE,
                Tag::READY_FOR_QUERY
            ],
            "a hit could not be served without a connection to take"
        );
        assert_eq!(
            context.pool.stats(&key).active,
            1,
            "the served session is holding a connection of its own"
        );

        drop(client);
        drop(holding);
        let _ = served.await;
        let _ = holding_task.await;
    }

    #[tokio::test]
    async fn a_sequence_the_cache_gives_up_on_is_answered_as_it_always_was() {
        // asyncpg's prepare round trip, on a tenant that has opted in. A
        // statement `Describe` is not held, so the `Parse` that was held has to
        // reach the server before the `Describe` does, in that order, and the
        // client sees exactly what it saw before any of this existed.
        let addr = fake_postgres_extended().await;
        let (context, _cache) = context_with_cache(addr);
        let context = Arc::new(context);
        let (mut client, served) = extended_client(&context).await;

        let mut prepare = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut prepare, "s1", "SELECT $1");
        prepare.push(b'D');
        let described = b"S\x73\x31\x00";
        prepare.extend_from_slice(&u32::try_from(described.len() + 4).unwrap().to_be_bytes());
        prepare.extend_from_slice(described);
        prepare.extend_from_slice(&[b'H', 0, 0, 0, 4]);
        client.write_all(&prepare).await.unwrap();

        let mut tags = Vec::new();
        for _ in 0..3 {
            tags.push(
                tokio::time::timeout(Duration::from_secs(5), expect(&mut client))
                    .await
                    .expect("the proxy never answered the Flush")
                    .0,
            );
        }
        assert_eq!(
            tags,
            vec![Tag(b'1'), Tag(b't'), Tag(b'n')],
            "the held Parse did not reach the server before the Describe"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_session_that_never_binds_holds_nothing() {
        // "Allocates nothing new", at the line that would do the allocating. A
        // node with no cache pays one `serves` call per frame and never builds
        // the buffer a sequence would need.
        //
        // `tokio::test` rather than `test`: `Live::new` now starts a primary
        // watch, which needs a runtime to spawn onto. `M71.0`.
        let context = context_for("127.0.0.1:1".parse().unwrap());
        let grant = grant_for("127.0.0.1:1".parse().unwrap());

        let mut out = Vec::new();
        pgprox_proto::encode_frontend::query(&mut out, "SELECT 1");
        let body = out[5..].to_vec();
        let frame = Frame::new(Tag::QUERY, &body);
        let message = pgprox_proto::frontend::decode(&frame).unwrap();

        let mut live = Live::new(&context, &grant);
        let incoming = Incoming {
            message: &message,
            tag: Tag::QUERY,
            body: &body,
            complete: true,
        };
        assert_eq!(withhold(&context, &grant, &mut live, incoming), Held::Send);
        assert!(
            live.sequence.is_none(),
            "a session that never binds allocated a sequence buffer"
        );
    }

    #[tokio::test]
    async fn a_flush_is_answered_without_waiting_for_a_ready_for_query() {
        // The asyncpg deadlock. It prepares with Parse, Describe, Flush rather
        // than with a Sync, and the relay read until ReadyForQuery, which a
        // Flush never produces: the server had answered, the answer was inside
        // the proxy, and both ends waited.
        //
        // The timeout is the assertion. Without it a regression here does not
        // fail the test, it hangs the suite.
        let addr = fake_postgres_extended().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut prepare = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut prepare, "s1", "SELECT $1");
        // Describe of a statement, hand-encoded: 'D', the target byte, the
        // name. `encode_frontend` has no helper for it because nothing in the
        // proxy has ever needed to send one.
        prepare.push(b'D');
        let described = b"S\x73\x31\x00";
        prepare.extend_from_slice(&u32::try_from(described.len() + 4).unwrap().to_be_bytes());
        prepare.extend_from_slice(described);
        prepare.extend_from_slice(&[b'H', 0, 0, 0, 4]);
        client.write_all(&prepare).await.unwrap();

        let answered = tokio::time::timeout(Duration::from_secs(5), async {
            let mut tags = Vec::new();
            for _ in 0..3 {
                tags.push(expect(&mut client).await.0);
            }
            tags
        })
        .await
        .expect("the proxy never answered the Flush");

        assert_eq!(
            answered,
            vec![Tag(b'1'), Tag(b't'), Tag(b'n')],
            "the client did not get its ParseComplete and description"
        );

        // And the sequence is still open: a Sync after it gets the
        // ReadyForQuery, which is what tells the client the exchange is over.
        client.write_all(&[b'S', 0, 0, 0, 4]).await.unwrap();
        let (tag, _) = tokio::time::timeout(Duration::from_secs(5), expect(&mut client))
            .await
            .expect("the Sync after the Flush was never answered");
        assert_eq!(tag, Tag::READY_FOR_QUERY);

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn asyncpg_s_prepare_stays_on_the_replica_its_parse_went_to() {
        // `M97.7`, from asyncpg in the driver matrix, which hung on every other
        // run against a stack with replicas. It prepares with `Parse`,
        // `Describe`, `Flush`. The `Parse` routed to a replica and the
        // `Describe`, which carries no SQL, went to the primary, so the
        // client never got its `ParseComplete` and the replica's connection
        // was left holding an answer nobody read. Three sessions, so the
        // second and third meet a warm replica connection and a cache.
        let addr = fake_postgres_extended().await;
        let replica = fake_postgres_extended().await;
        let mut context = with_a_replica(addr, replica);
        let (cached, _cache) = context_with_cache(addr);
        context.cache = cached.cache;
        let context = Arc::new(context);

        for round in 0..3 {
            let (mut client, served) = extended_client(&context).await;
            tokio::time::sleep(Duration::from_millis(700)).await;
            let mut simple = Vec::new();
            pgprox_proto::encode_frontend::query(&mut simple, "SELECT 1");
            client.write_all(&simple).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while expect(&mut client).await.0 != Tag::READY_FOR_QUERY {}
            })
            .await
            .unwrap_or_else(|_| panic!("round {round}: SELECT 1 was never answered"));
            let mut prepare = Vec::new();
            pgprox_proto::encode_frontend::parse(&mut prepare, "s1", "SELECT $1::int + 1");
            prepare.push(b'D');
            let described = b"Ss1\x00";
            prepare.extend_from_slice(&u32::try_from(described.len() + 4).unwrap().to_be_bytes());
            prepare.extend_from_slice(described);
            prepare.extend_from_slice(&[b'H', 0, 0, 0, 4]);
            client.write_all(&prepare).await.unwrap();
            let mut answered = Vec::new();
            for _ in 0..3 {
                match tokio::time::timeout(Duration::from_secs(1), expect(&mut client)).await {
                    Ok((tag, _)) => answered.push(tag),
                    Err(_) => break,
                }
            }
            assert_eq!(
                answered,
                vec![Tag(b'1'), Tag(b't'), Tag(b'n')],
                "round {round}"
            );

            let mut run = Vec::new();
            pgprox_proto::encode_frontend::bind_with_parameters(
                &mut run,
                "",
                "s1",
                &[Some(b"41".as_slice())],
            );
            run.extend_from_slice(&[b'E', 0, 0, 0, 9, 0, 0, 0, 0, 1]);
            pgprox_proto::encode_frontend::sync(&mut run);
            client.write_all(&run).await.unwrap();
            let tags = tokio::time::timeout(Duration::from_secs(3), async {
                let mut tags = Vec::new();
                loop {
                    let tag = expect(&mut client).await.0;
                    tags.push(tag);
                    if tag == Tag::READY_FOR_QUERY {
                        break tags;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("round {round}: the Sync was never answered"));
            assert!(
                !tags.contains(&Tag::ERROR_RESPONSE),
                "round {round}: {tags:?}"
            );
            drop(client);
            let _ = served.await;
        }
    }

    #[tokio::test]
    async fn a_flush_with_nothing_outstanding_returns_rather_than_blocking() {
        // Postgres answers a lone Flush with silence, correctly. A proxy that
        // read one frame anyway would block on a message that is not coming,
        // and the client's next statement would never be looked at.
        let addr = fake_postgres_extended().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        client.write_all(&[b'H', 0, 0, 0, 4]).await.unwrap();

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();

        let (tag, _) = tokio::time::timeout(Duration::from_secs(5), expect(&mut client))
            .await
            .expect("a lone Flush wedged the session");
        assert_eq!(tag, Tag::ROW_DESCRIPTION);

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_bind_for_a_statement_never_parsed_is_refused() {
        // Postgres would refuse it too, but not for the same reason: here the
        // name cannot even be translated, so forwarding it would send a
        // private name to a server that has never seen it.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut orphan = Vec::new();
        pgprox_proto::encode_frontend::bind(&mut orphan, "", "never_parsed");
        client.write_all(&orphan).await.unwrap();

        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(String::from_utf8_lossy(&body).contains("08P01"));
        assert!(served.await.unwrap().is_err());
    }

    /// A fake that answers one statement per connection and then goes away.
    ///
    /// The shape a `pg_terminate_backend`, an `idle_session_timeout` or a
    /// database restart leaves behind: the connection the pool is holding is
    /// dead, and nothing on this side has looked at it since it went idle.
    async fn fake_postgres_that_dies_when_idle() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = crate::fakepg::log_statements(addr);

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut len = [0_u8; 4];
                    if socket.read_exact(&mut len).await.is_err() {
                        return;
                    }
                    let mut body = vec![0; u32::from_be_bytes(len) as usize - 4];
                    let _ = socket.read_exact(&mut body).await;

                    let mut out = Vec::new();
                    encode::authentication_ok(&mut out);
                    encode::parameter_status(&mut out, "server_version", "17.2");
                    encode::backend_key_data(&mut out, ConnId::new(NodeId::new(9), 0x00AB_CDEF));
                    encode::ready_for_query(&mut out, TxStatus::Idle);
                    let _ = socket.write_all(&out).await;

                    // One statement, answered, and then the backend is gone.
                    let mut header = [0_u8; 5];
                    if socket.read_exact(&mut header).await.is_err() {
                        return;
                    }
                    let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
                    let mut body = vec![0; len - 4];
                    if socket.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    log.record(
                        String::from_utf8_lossy(&body)
                            .trim_end_matches('\0')
                            .to_owned(),
                    );

                    let mut out = Vec::new();
                    out.extend_from_slice(&crate::fakepg::row_description());
                    out.push(Tag::COMMAND_COMPLETE.get());
                    let text = b"SELECT 1\0";
                    out.extend_from_slice(&u32::try_from(text.len() + 4).unwrap().to_be_bytes());
                    out.extend_from_slice(text);
                    encode::ready_for_query(&mut out, TxStatus::Idle);
                    let _ = socket.write_all(&out).await;
                });
            }
        });

        addr
    }

    /// A backend that answers simple queries until one says `DIE`, and then
    /// closes its socket without a word, as a host that crashed mid-statement
    /// looks from here. Every connection is a new one, so a statement after
    /// the death is answered by a fresh backend. `M111.5`.
    async fn fake_postgres_that_dies_on_cue() -> SocketAddr {
        fake_postgres_on_cue(None).await
    }

    /// The same backend, refusing every `INSERT` with `25006`. `in_recovery`
    /// is what it tells the demotion probe: `true` is a demoted primary,
    /// `false` a primary whose database is read-only. `M111.8`.
    async fn fake_read_only_postgres(in_recovery: bool) -> SocketAddr {
        fake_postgres_on_cue(Some(in_recovery)).await
    }

    async fn fake_postgres_on_cue(read_only: Option<bool>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        serve_fake_postgres(listener, read_only)
    }

    /// The fake backend on a listener the caller bound, so a test can bring
    /// it up on an address that was refusing a moment ago. `M113.0`.
    fn serve_fake_postgres(
        listener: tokio::net::TcpListener,
        read_only: Option<bool>,
    ) -> SocketAddr {
        let addr = listener.local_addr().unwrap();
        let log = crate::fakepg::log_statements(addr);

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut len = [0_u8; 4];
                    if socket.read_exact(&mut len).await.is_err() {
                        return;
                    }
                    let mut body = vec![0; u32::from_be_bytes(len) as usize - 4];
                    let _ = socket.read_exact(&mut body).await;

                    let mut out = Vec::new();
                    encode::authentication_ok(&mut out);
                    encode::parameter_status(&mut out, "server_version", "17.2");
                    encode::backend_key_data(&mut out, ConnId::new(NodeId::new(9), 0x00AB_CDEF));
                    encode::ready_for_query(&mut out, TxStatus::Idle);
                    let _ = socket.write_all(&out).await;

                    let mut status = TxStatus::Idle;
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
                        let sql = String::from_utf8_lossy(&body)
                            .trim_end_matches('\0')
                            .to_owned();
                        log.record(sql.clone());
                        // A copy whose server dies once the data starts to
                        // arrive. `M114.2`.
                        if sql.starts_with("COPY") && sql.contains("DIE") {
                            let mut invitation = vec![Tag::COPY_IN_RESPONSE.get()];
                            invitation.extend_from_slice(&7_u32.to_be_bytes());
                            invitation.extend_from_slice(&[0, 0, 0]);
                            let _ = socket.write_all(&invitation).await;
                            let _ = socket.read_exact(&mut header).await;
                            return;
                        }
                        if sql.contains("DIE") {
                            return;
                        }
                        // A host that vanished with the statement: the socket
                        // stays open and nothing ever comes back. `M114.1`.
                        if sql.contains("STALL") {
                            std::future::pending::<()>().await;
                        }
                        if let Some(in_recovery) = read_only
                            && sql.contains("pg_is_in_recovery")
                        {
                            let flag = if in_recovery { "t" } else { "f" };
                            let mut out = crate::fakepg::text_row(&[None, Some(flag)]);
                            encode::ready_for_query(&mut out, TxStatus::Idle);
                            if socket.write_all(&out).await.is_err() {
                                return;
                            }
                            continue;
                        }
                        if read_only.is_some() && sql.starts_with("INSERT") {
                            let mut out = vec![Tag::ERROR_RESPONSE.get(), 0, 0, 0, 0];
                            for field in [
                                &b"SERROR"[..],
                                b"C25006",
                                b"Mcannot execute INSERT in a read-only transaction",
                            ] {
                                out.extend_from_slice(field);
                                out.push(0);
                            }
                            out.push(0);
                            let len = u32::try_from(out.len() - 1).unwrap();
                            out[1..5].copy_from_slice(&len.to_be_bytes());
                            encode::ready_for_query(&mut out, TxStatus::Idle);
                            if socket.write_all(&out).await.is_err() {
                                return;
                            }
                            continue;
                        }
                        let word = sql.split_whitespace().next().unwrap_or("").to_uppercase();
                        let (tag, next) = match word.as_str() {
                            "BEGIN" => ("BEGIN", TxStatus::InTransaction),
                            "COMMIT" | "ROLLBACK" => (word.as_str(), TxStatus::Idle),
                            "LISTEN" => ("LISTEN", status),
                            "INSERT" => ("INSERT 0 1", status),
                            _ => ("SELECT 0", status),
                        };
                        status = next;
                        let mut out = Vec::new();
                        encode::command_complete(&mut out, tag);
                        encode::ready_for_query(&mut out, status);
                        if socket.write_all(&out).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        addr
    }

    /// Sends one simple query and reads its answer up to `ReadyForQuery`:
    /// the SQLSTATE of any error, any completion tag, and the status.
    async fn simple(client: &mut tokio::io::DuplexStream, sql: &str) -> (Vec<String>, u8) {
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, sql);
        client.write_all(&query).await.unwrap();
        read_to_ready(client).await
    }

    /// Everything up to the next `ReadyForQuery`, as [`simple`] reports it.
    async fn read_to_ready<S: AsyncRead + Unpin>(client: &mut S) -> (Vec<String>, u8) {
        let mut saw = Vec::new();
        loop {
            let (tag, body) = expect(client).await;
            match tag {
                Tag::READY_FOR_QUERY => return (saw, body[0]),
                Tag::ERROR_RESPONSE => {
                    let code = body
                        .split(|b| *b == 0)
                        .find_map(|field| field.strip_prefix(b"C"))
                        .unwrap();
                    saw.push(String::from_utf8_lossy(code).into_owned());
                }
                Tag::COMMAND_COMPLETE => {
                    saw.push(
                        String::from_utf8_lossy(&body)
                            .trim_end_matches('\0')
                            .to_owned(),
                    );
                }
                _ => saw.push(format!("{}", char::from(tag.get()))),
            }
        }
    }

    /// A logged-in session against [`fake_postgres_that_dies_on_cue`].
    async fn session_that_can_lose_its_upstream() -> (
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<Result<(), ShellError>>,
        SocketAddr,
    ) {
        let addr = fake_postgres_that_dies_on_cue().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let served = tokio::spawn(async move { session(ours, context.as_ref(), admitted).await });
        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        (client, served, addr)
    }

    /// A logged-in session whose grant names `primary`, with replay of
    /// `25006` turned on. `M111.8`.
    async fn session_with_replay(primary: SocketAddr) -> (tokio::io::DuplexStream, Arc<Context>) {
        let mut context = context_for(primary);
        context.replay_refused = true;
        let context = Arc::new(context);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });
        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        (client, context)
    }

    #[tokio::test]
    async fn a_write_a_demoted_primary_refused_runs_once_on_its_replacement() {
        // `M111.8`. Postgres refused the write before running it, so it ran
        // nowhere: with replay on, the client sees it succeed on the new
        // primary, and never sees the refusal.
        let demoted = fake_read_only_postgres(true).await;
        let promoted = fake_postgres_that_dies_on_cue().await;
        let (mut client, context) = session_with_replay(demoted).await;
        let grant = grant_for(demoted);

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "INSERT INTO t VALUES (1)");
        client.write_all(&query).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        context.primaries.override_for_test(
            grant.primary.server.clone(),
            Backend {
                server: ServerId::new("127.0.0.1", promoted.port()),
                ..grant.primary.clone()
            },
        );
        let answered = tokio::time::timeout(Duration::from_secs(5), read_to_ready(&mut client))
            .await
            .expect("the held write was never answered");
        assert_eq!(answered, (vec!["INSERT 0 1".into()], b'I'));
        assert_eq!((inserts(demoted), inserts(promoted)), (1, 1));
    }

    /// How many `INSERT`s reached the fake at `addr`.
    fn inserts(addr: SocketAddr) -> usize {
        crate::fakepg::statements_seen(addr)
            .iter()
            .filter(|sql| sql.starts_with("INSERT"))
            .count()
    }

    #[tokio::test]
    async fn a_refusal_with_no_replacement_reaches_the_client_as_it_came() {
        // `M111.8`. Nothing names another primary before the hold gives up,
        // here because the node starts draining while the write waits: the
        // client gets the server's own `25006`, and nothing ran anywhere.
        let demoted = fake_read_only_postgres(true).await;
        let (mut client, context) = session_with_replay(demoted).await;
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "INSERT INTO t VALUES (1)");
        client.write_all(&query).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        context.draining.fire();
        let answered = tokio::time::timeout(Duration::from_secs(5), read_to_ready(&mut client))
            .await
            .expect("the refusal was never forwarded");
        assert_eq!(answered, (vec!["25006".into()], b'I'));
        assert_eq!(
            inserts(demoted),
            1,
            "the write was sent again to the same server"
        );
    }

    #[tokio::test]
    async fn a_read_only_database_on_a_primary_that_never_moved_is_refused_at_once() {
        // Found in review of `M111.8`. A role or database set read-only
        // refuses with `25006` too, on a primary still in charge. The probe
        // says it is no replica, so the refusal goes straight to the client
        // rather than after the whole hold, on a connection that stays.
        let readonly = fake_read_only_postgres(false).await;
        let (mut client, _context) = session_with_replay(readonly).await;
        // Let the probe read the server at least once.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let started = tokio::time::Instant::now();
        let answered = tokio::time::timeout(
            Duration::from_secs(5),
            simple(&mut client, "INSERT INTO t VALUES (1)"),
        )
        .await
        .expect("the refusal was never forwarded");
        assert_eq!(answered, (vec!["25006".into()], b'I'));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "waited {:?} for a replacement nobody will name",
            started.elapsed()
        );
        assert_eq!(inserts(readonly), 1);
        assert_eq!(
            simple(&mut client, "SELECT 1").await,
            (vec!["SELECT 0".into()], b'I'),
            "the session goes on"
        );
    }

    #[tokio::test]
    async fn nothing_but_a_lone_write_outside_a_transaction_is_replayed() {
        // Found in review of `M111.8`: the gate had no negative test. Each of
        // these is refused by the demoted primary and must reach the client
        // as it came, never sent anywhere else.
        let demoted = fake_read_only_postgres(true).await;
        let promoted = fake_postgres_that_dies_on_cue().await;
        let (mut client, context) = session_with_replay(demoted).await;
        let grant = grant_for(demoted);
        // The transaction's connection is to the old server, taken before
        // anything moved; the override only matters to a replay.
        assert_eq!(simple(&mut client, "BEGIN").await.1, b'T');
        context.primaries.override_for_test(
            grant.primary.server.clone(),
            Backend {
                server: ServerId::new("127.0.0.1", promoted.port()),
                ..grant.primary.clone()
            },
        );
        let in_transaction = simple(&mut client, "INSERT INTO t VALUES (1)").await;
        assert_eq!(in_transaction.0, vec!["25006".to_owned()]);
        assert_eq!(
            inserts(promoted),
            0,
            "a write inside a transaction was replayed"
        );
    }

    #[tokio::test]
    async fn a_transaction_whose_upstream_died_is_rolled_back_and_the_session_goes_on() {
        // `M111.5`, ADR 0034. The server died mid-transaction, before any
        // COMMIT reached it, so the transaction certainly rolled back. The
        // client is told so with `40001`, which every driver's retry loop
        // knows, and the session is left the way Postgres leaves a failed
        // transaction: `25P02` until the client ends it. Before this the
        // client's socket was closed.
        let (mut client, served, addr) = session_that_can_lose_its_upstream().await;

        assert_eq!(
            simple(&mut client, "BEGIN").await,
            (vec!["BEGIN".into()], b'T')
        );
        assert_eq!(
            simple(&mut client, "INSERT INTO t VALUES (1)").await,
            (vec!["INSERT 0 1".into()], b'T')
        );
        assert_eq!(
            simple(&mut client, "UPDATE t SET DIE = 1").await,
            (vec!["40001".into()], b'E'),
            "the transaction rolled back with its server, and the client must hear that"
        );
        assert_eq!(
            simple(&mut client, "SELECT 1").await,
            (vec!["25P02".into()], b'E'),
            "a failed transaction refuses everything until it is ended"
        );
        assert_eq!(
            simple(&mut client, "COMMIT").await,
            (vec!["ROLLBACK".into()], b'I'),
            "a COMMIT of a failed transaction is answered ROLLBACK, as Postgres does"
        );
        assert_eq!(
            simple(&mut client, "SELECT 2").await,
            (vec!["SELECT 0".into()], b'I'),
            "the next statement runs, on a fresh connection"
        );
        assert!(!served.is_finished(), "the session ended");
        let seen = crate::fakepg::statements_seen(addr);
        assert!(
            !seen.iter().any(|sql| sql == "SELECT 1" || sql == "COMMIT"),
            "what the proxy answered itself went to a server: {seen:?}"
        );
    }

    #[tokio::test]
    async fn an_autocommit_statement_whose_upstream_died_is_reported_as_unknown_never_replayed() {
        // `M111.5`. An autocommit write may have committed before the server
        // died: nothing here can know. So `08007`, and the statement is not
        // sent again, which could apply it twice.
        let (mut client, served, addr) = session_that_can_lose_its_upstream().await;

        assert_eq!(
            simple(&mut client, "INSERT INTO DIE VALUES (1)").await,
            (vec!["08007".into()], b'I')
        );
        assert_eq!(
            simple(&mut client, "SELECT 2").await,
            (vec!["SELECT 0".into()], b'I')
        );
        assert!(!served.is_finished(), "the session ended");
        let sent = crate::fakepg::statements_seen(addr)
            .into_iter()
            .filter(|sql| sql.contains("DIE"))
            .count();
        assert_eq!(sent, 1, "a statement whose outcome is unknown was replayed");
    }

    #[tokio::test]
    async fn a_copy_whose_upstream_dies_mid_stream_is_answered_and_the_session_goes_on() {
        // `M114.2`. The server dies while the client is streaming
        // `COPY ... FROM STDIN`. Before this the session ended. Now the
        // client is told what ADR 0034 says for a statement in flight, the
        // rest of its stream is dropped as Postgres drops copy frames after
        // a failed copy, and the session carries on: `08007` for an
        // autocommit copy, `40001` and a failed transaction inside one.
        use tokio::io::AsyncWriteExt as _;

        for in_transaction in [false, true] {
            let (client, served, _addr) = session_that_can_lose_its_upstream().await;
            let (mut reading, mut writing) = tokio::io::split(client);
            let mut query = Vec::new();
            if in_transaction {
                pgprox_proto::encode_frontend::query(&mut query, "BEGIN");
            }
            pgprox_proto::encode_frontend::query(&mut query, "COPY t FROM STDIN DIE");
            writing.write_all(&query).await.unwrap();
            if in_transaction {
                assert_eq!(read_to_ready(&mut reading).await.1, b'T');
            }
            let (tag, _) = expect(&mut reading).await;
            assert_eq!(tag, Tag::COPY_IN_RESPONSE);

            // The client streams until it is told, as libpq does, and then
            // ends its copy; what it sent after the death is dropped.
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stopping = Arc::clone(&stop);
            let streaming = tokio::spawn(async move {
                let row = b"1\tone\n";
                let mut frame = vec![Tag::COPY_DATA.get()];
                frame.extend_from_slice(&u32::try_from(row.len() + 4).unwrap().to_be_bytes());
                frame.extend_from_slice(row);
                for _ in 0..5000 {
                    if stopping.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    writing.write_all(&frame).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let mut done = vec![Tag::COPY_DONE.get()];
                done.extend_from_slice(&4_u32.to_be_bytes());
                writing.write_all(&done).await.unwrap();
                writing
            });
            let told = tokio::time::timeout(Duration::from_secs(5), read_to_ready(&mut reading))
                .await
                .expect("the client was never told its copy failed");
            stop.store(true, std::sync::atomic::Ordering::Release);
            let expected = if in_transaction {
                (vec!["40001".to_owned()], b'E')
            } else {
                (vec!["08007".to_owned()], b'I')
            };
            assert_eq!(told, expected);

            let mut client = reading.unsplit(streaming.await.unwrap());
            if in_transaction {
                assert_eq!(
                    simple(&mut client, "ROLLBACK").await,
                    (vec!["ROLLBACK".into()], b'I')
                );
            }
            assert_eq!(
                simple(&mut client, "SELECT 2").await,
                (vec!["SELECT 0".into()], b'I'),
                "the session goes on, its copy frames dropped"
            );
            assert!(!served.is_finished(), "the session ended");
        }
    }

    #[tokio::test]
    async fn a_request_on_a_severed_primary_is_answered_at_once_not_after_the_user_timeout() {
        // `M114.1`. A statement sent to a host that then vanished gets no
        // answer and no reset; before this its session waited out the 30 s
        // `TCP_USER_TIMEOUT`. Once the control plane names another primary
        // the dialer ends every connection to the old one, and the client
        // is told what ADR 0034 says, straight away: `08007` for an
        // autocommit statement, `40001` inside a transaction. The session
        // carries on in both cases.
        let addr = fake_postgres_that_dies_on_cue().await;
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let dialer = TcpUpstream::new(tls);
        let context = Arc::new(context_dialling_with(addr, dialer.clone()));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });
        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        let primary = grant_for(addr).primary.server;

        for (sql, begin, told) in [
            (
                "INSERT INTO STALL VALUES (1)",
                false,
                (vec!["08007".to_owned()], b'I'),
            ),
            (
                "UPDATE t SET STALL = 1",
                true,
                (vec!["40001".to_owned()], b'E'),
            ),
        ] {
            if begin {
                assert_eq!(simple(&mut client, "BEGIN").await.1, b'T');
            }
            let mut query = Vec::new();
            pgprox_proto::encode_frontend::query(&mut query, sql);
            client.write_all(&query).await.unwrap();
            // Until the statement is waiting on the server.
            while !crate::fakepg::statements_seen(addr)
                .iter()
                .any(|seen| seen == sql)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let started = tokio::time::Instant::now();
            assert!(
                dialer.sever(&primary) >= 1,
                "no connection to the server was ended"
            );
            let answered = tokio::time::timeout(Duration::from_secs(5), read_to_ready(&mut client))
                .await
                .expect("the client waited on a connection that was ended");
            assert_eq!(answered, told, "for {sql}");
            assert!(started.elapsed() < Duration::from_secs(2));
            if begin {
                assert_eq!(
                    simple(&mut client, "ROLLBACK").await,
                    (vec!["ROLLBACK".into()], b'I')
                );
            }
        }
        assert_eq!(
            simple(&mut client, "SELECT 2").await,
            (vec!["SELECT 0".into()], b'I'),
            "the next statement runs, on a fresh connection"
        );
        assert!(!served.is_finished(), "the session ended");
    }

    #[tokio::test]
    async fn a_pinned_session_whose_upstream_died_ends_with_08006() {
        // `M111.5`. A pinned session's state was on the connection that died,
        // and no other connection has it: the session ends, and says so.
        let (mut client, served, _) = session_that_can_lose_its_upstream().await;

        assert_eq!(
            simple(&mut client, "LISTEN jobs").await,
            (vec!["LISTEN".into()], b'I')
        );
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT DIE");
        client.write_all(&query).await.unwrap();
        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(String::from_utf8_lossy(&body).contains("08006"));
        assert!(matches!(
            served.await.unwrap(),
            Err(ShellError::Refused(ClientError::UpstreamClosed))
        ));
    }

    #[tokio::test]
    async fn an_aborted_session_answers_an_extended_rollback_and_refuses_anything_else() {
        // `M111.5`. What `answer_while_lost` says for each frame of the
        // extended protocol, against what Postgres says in a failed
        // transaction.
        use pgprox_proto::frontend::{FrontendMessage as M, Target};

        let (ours, mut theirs) = tokio::io::duplex(8192);
        let mut wire = Wire::new(ours, test_slab());
        let mut session = pgprox_session::resume::SessionMemory::default();
        session.statements.parse("end", "ROLLBACK", &[]);
        let mut lost = Lost {
            aborted: true,
            ..Lost::default()
        };

        let mut step = async |lost: &mut Lost, message: M<'_>| {
            answer_while_lost(&mut wire, lost, &session, &message)
                .await
                .unwrap()
        };

        // A statement that is not the end of the transaction: refused, then
        // every frame to the `Sync` dropped, then `ReadyForQuery` failed.
        assert_eq!(
            step(
                &mut lost,
                M::Parse {
                    statement: "",
                    sql: "SELECT 1",
                    param_types: &[]
                }
            )
            .await,
            Some(false)
        );
        assert_eq!(
            step(
                &mut lost,
                M::Bind {
                    portal: "",
                    statement: ""
                }
            )
            .await,
            Some(false)
        );
        assert_eq!(
            step(
                &mut lost,
                M::Execute {
                    portal: "",
                    max_rows: 0
                }
            )
            .await,
            Some(false)
        );
        assert_eq!(step(&mut lost, M::Sync).await, Some(false));
        assert_eq!(
            read_to_ready(&mut theirs).await,
            (vec!["25P02".into()], b'E')
        );

        // A named statement holding `ROLLBACK`, bound and run.
        step(
            &mut lost,
            M::Bind {
                portal: "",
                statement: "end",
            },
        )
        .await;
        step(
            &mut lost,
            M::Describe {
                target: Target::Portal,
                name: "",
            },
        )
        .await;
        step(
            &mut lost,
            M::Execute {
                portal: "",
                max_rows: 0,
            },
        )
        .await;
        step(&mut lost, M::Sync).await;
        assert_eq!(
            read_to_ready(&mut theirs).await,
            (vec!["2".into(), "n".into(), "ROLLBACK".into()], b'I')
        );
        assert!(
            !lost.answering(),
            "the session is still answering for itself"
        );

        // Back to normal: the frame goes on.
        assert_eq!(step(&mut lost, M::Query { sql: "SELECT 1" }).await, None);
        assert_eq!(
            step(&mut lost, M::Terminate).await,
            Some(true),
            "a Terminate closes, whatever state the session is in"
        );

        // Found in review: a function call has no `Sync` after it, so it is
        // answered in full, and stray copy frames are dropped without a word.
        lost.aborted = true;
        assert_eq!(step(&mut lost, M::CopyData).await, Some(false));
        assert_eq!(step(&mut lost, M::FunctionCall).await, Some(false));
        assert_eq!(
            read_to_ready(&mut theirs).await,
            (vec!["25P02".into()], b'E')
        );
        assert!(!lost.draining);
    }

    #[tokio::test]
    async fn an_acquire_refused_by_a_vanished_primary_waits_and_moves_with_the_override() {
        // `M111.6`, with `M111.1` under it. The primary refuses connections,
        // which is a host that just went. The acquire is not refused at
        // once: the primary's own probes call it suspect within a second, and
        // the acquire holds until the control plane names another primary,
        // then takes its connection there. Nothing reached the old one, so
        // nothing the client is told is untrue.
        let gone: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let alive = fake_postgres_that_dies_on_cue().await;
        let context = Arc::new(context_for(gone));
        let grant = grant_for(gone);
        context.primaries.ensure_watched(&grant.primary);
        let conn = ConnId::new(NodeId::new(1), 7);

        let held = Arc::clone(&context);
        let wanted = grant.clone();
        let started = tokio::time::Instant::now();
        let borrowed = tokio::spawn(async move {
            borrow(
                &held,
                &wanted,
                pgprox_core::route::RouteTarget::Primary,
                conn,
            )
            .await
            .map(|(guard, _)| guard.key().server().clone())
        });

        while !context.primaries.is_suspect(&grant.primary.server) {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "the refusing primary was never suspected"
            );
            assert!(
                !borrowed.is_finished(),
                "the acquire gave up before the probes could speak"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!borrowed.is_finished(), "a held acquire did not hold");

        let promoted = ServerId::new("127.0.0.1", alive.port());
        context.primaries.override_for_test(
            grant.primary.server.clone(),
            Backend {
                server: promoted.clone(),
                ..grant.primary.clone()
            },
        );
        let server = tokio::time::timeout(Duration::from_secs(5), borrowed)
            .await
            .expect("the held acquire did not move with the override")
            .unwrap()
            .unwrap();
        assert_eq!(server, promoted);
    }

    #[tokio::test]
    async fn an_acquire_refused_by_a_restarting_primary_waits_and_takes_it_back() {
        // `M113.0`. The primary refuses connections for a moment, as one
        // restarting does, and is back on the same address before its probes
        // could call it suspect. The acquire is not refused: nothing reached
        // the server, so it waits and tries again, and the session keeps its
        // client. Before this, every such session was closed with `08006`.
        let parked = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = parked.local_addr().unwrap();
        drop(parked);
        let context = Arc::new(context_for(addr));
        let grant = grant_for(addr);
        // As login does, so the pool knows how to dial the primary.
        context.connector.learn(&grant.primary);
        let conn = ConnId::new(NodeId::new(1), 7);

        let held = Arc::clone(&context);
        let wanted = grant.clone();
        let borrowed = tokio::spawn(async move {
            borrow(
                &held,
                &wanted,
                pgprox_core::route::RouteTarget::Primary,
                conn,
            )
            .await
            .map(|(guard, _)| guard.key().server().clone())
        });

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !borrowed.is_finished(),
            "a refused acquire gave up while the primary restarted"
        );
        serve_fake_postgres(tokio::net::TcpListener::bind(addr).await.unwrap(), None);

        let server = tokio::time::timeout(Duration::from_secs(3), borrowed)
            .await
            .expect("the acquire never took the primary back")
            .unwrap()
            .map_err(|err| format!("{err:?}"))
            .unwrap();
        assert_eq!(server, grant.primary.server);
    }

    #[tokio::test]
    async fn an_acquire_waiting_on_a_full_pool_gives_up_when_the_primary_moves() {
        // `M113.3`. Every slot of the old primary's pool is held, as by
        // requests waiting on a host that vanished. An acquire waiting for a
        // slot is let go as soon as an override moves *its* primary, rather
        // than after the slots free, so `borrow` can go round and find the
        // new primary. A move of some other server lets go of nothing, and
        // a replica acquire (`None`) is never let go. Both found in review.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let grant = grant_for(addr);
        context.connector.learn(&grant.primary);
        let key = grant.primary.pool_key();
        context.pool.set_limit(&key, 1);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let _held = context.pool.acquire(&key, deadline).await.unwrap();

        let spawn_waiter = |moves: bool| {
            let waiting = Arc::clone(&context);
            let wanted = key.clone();
            let original = grant.primary.server.clone();
            tokio::spawn(async move {
                let moves_with = moves.then_some(&original);
                acquire_unless_moved(&waiting, &wanted, || deadline, moves_with, &mut false)
                    .await
                    .map(|_| ())
            })
        };
        let primary = spawn_waiter(true);
        let replica = spawn_waiter(false);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!primary.is_finished(), "an acquire at the cap did not wait");

        // Another tenant's primary moves: the node-wide generation changes,
        // and this acquire stays where it is.
        context.primaries.override_for_test(
            ServerId::new("db-elsewhere", 5432),
            Backend {
                server: ServerId::new("db-elsewhere-2", 5432),
                ..grant.primary.clone()
            },
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !primary.is_finished(),
            "an unrelated move let go of a waiting acquire"
        );

        context.primaries.override_for_test(
            grant.primary.server.clone(),
            Backend {
                server: ServerId::new("127.0.0.1", 1),
                ..grant.primary.clone()
            },
        );
        let given_up = tokio::time::timeout(Duration::from_secs(1), primary)
            .await
            .expect("the waiting acquire did not notice the move")
            .unwrap();
        assert!(matches!(
            given_up,
            Err(ShellError::Refused(ClientError::UpstreamClosed))
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !replica.is_finished(),
            "a replica acquire was let go on a primary's move"
        );
        replica.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_after_a_move_gets_a_grace_of_its_own_and_all_of_it_is_bounded() {
        // Found in review of `M113.0`. The grace is per server: an acquire
        // that was refused by the old primary for longer than the grace and
        // then moved still tries the new one. And however the primary flaps,
        // an acquire is given up on after the grace and the hold together.
        let context = context_for("127.0.0.1:1".parse().unwrap());
        let old = ServerId::new("127.0.0.1", 1);
        let new = ServerId::new("127.0.0.1", 2);
        let mut refusing = Refusing::default();
        while refusing.wait(&context, &old).await {}
        assert!(
            refusing.wait(&context, &new).await,
            "the new primary was given no try of its own"
        );

        context
            .primaries
            .ensure_watched(&grant_for("127.0.0.1:1".parse().unwrap()).primary);
        context.primaries.suspect_for_test(&old, true);
        let started = tokio::time::Instant::now();
        let mut refusing = Refusing::default();
        let mut laps = 0;
        while refusing.wait(&context, &old).await {
            laps += 1;
            assert!(laps < 1_000, "a suspect primary was tried for ever");
        }
        assert!(started.elapsed() >= REFUSAL_GRACE + HOLD_DEADLINE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_primary_that_keeps_refusing_and_is_not_suspect_is_refused_after_the_grace() {
        // `M113.0`. A primary that answers its probes and still refuses a
        // pool (a credential or a certificate it will not accept) is not
        // something waiting fixes: the refusal reaches the client after
        // REFUSAL_GRACE, not after the hold, and not never.
        let context = context_for("127.0.0.1:1".parse().unwrap());
        let server = ServerId::new("127.0.0.1", 1);
        let mut refusing = Refusing::default();
        let started = tokio::time::Instant::now();
        let mut tries = 0;
        while refusing.wait(&context, &server).await {
            tries += 1;
            assert!(tries < 100, "the waits never ran out");
        }
        let waited = started.elapsed();
        assert!(waited >= REFUSAL_GRACE, "gave up after {waited:?}");
        assert!(
            waited < REFUSAL_GRACE + REFUSAL_RETRY_MAX * 2,
            "waited {waited:?}"
        );
        assert!(
            tries > 5,
            "the first waits back off from short ones: {tries}"
        );
    }

    #[tokio::test]
    async fn an_operator_pause_holds_new_acquires_until_resume() {
        // `M111.7`. `PAUSE` on the admin surface holds new acquires for the
        // server, and `RESUME` releases them; a `RESUME` where nothing was
        // paused says so rather than pretending.
        let alive = fake_postgres_that_dies_on_cue().await;
        let context = Arc::new(context_for(alive));
        let grant = grant_for(alive);
        let server = grant.primary.server.clone();
        let (ours, mut theirs) = tokio::io::duplex(8192);
        let console = Arc::clone(&context);
        let admin = tokio::spawn(async move {
            let mut wire = Wire::new(ours, test_slab());
            let observatory = Arc::clone(&console.observatory);
            crate::admin::serve(&mut wire, &observatory, Some(&console)).await
        });
        assert_eq!(
            simple(&mut theirs, &format!("PAUSE {server}")).await,
            (vec!["08P01".into()], b'I'),
            "a server this node has never served is not paused as though drained"
        );
        assert!(!context.primaries.is_paused(&server));

        // What a login does before any acquire.
        context.connector.learn(&grant.primary);
        context.primaries.ensure_watched(&grant.primary);
        assert_eq!(
            simple(&mut theirs, &format!("PAUSE {server}")).await,
            (vec!["PAUSE".into()], b'I')
        );
        assert!(context.primaries.is_paused(&server));
        assert_eq!(context.primaries.local_pauses(), vec![server.clone()]);

        let held = Arc::clone(&context);
        let wanted = grant.clone();
        let borrowed = tokio::spawn(async move {
            let conn = ConnId::new(NodeId::new(1), 7);
            borrow(
                &held,
                &wanted,
                pgprox_core::route::RouteTarget::Primary,
                conn,
            )
            .await
            .is_ok()
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!borrowed.is_finished(), "an acquire went through a pause");

        assert_eq!(
            simple(&mut theirs, &format!("RESUME {server}")).await,
            (vec!["RESUME".into()], b'I')
        );
        let went = tokio::time::timeout(Duration::from_secs(5), borrowed)
            .await
            .expect("the held acquire did not resume")
            .unwrap();
        assert!(went);
        assert_eq!(
            simple(&mut theirs, &format!("RESUME {server}")).await,
            (vec!["08P01".into()], b'I'),
            "a second RESUME is refused, not answered as though it lifted something"
        );
        assert!(!context.primaries.is_paused(&server));
        drop(theirs);
        let _ = admin.await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_acquire_held_past_its_deadline_comes_back_with_no_connection_held() {
        // `M111.6`. The primary stays suspect and nothing moves: the hold ends
        // at its deadline, as the relay's sign for `hold_expired`.
        let gone: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let context = context_for(gone);
        let grant = grant_for(gone);
        context.primaries.ensure_watched(&grant.primary);
        context
            .primaries
            .suspect_for_test(&grant.primary.server, true);

        let started = tokio::time::Instant::now();
        let held = borrow(
            &context,
            &grant,
            pgprox_core::route::RouteTarget::Primary,
            ConnId::new(NodeId::new(1), 7),
        )
        .await;
        assert!(matches!(held, Err(ShellError::UpstreamLost)));
        let waited = started.elapsed();
        assert!(
            (HOLD_DEADLINE..HOLD_DEADLINE + Duration::from_secs(1)).contains(&waited),
            "held for {waited:?}"
        );
    }

    #[tokio::test]
    async fn a_begin_whose_hold_expired_leaves_the_session_aborted() {
        // `M111.6`. What the relay says once a hold runs out: nothing reached
        // a server, the transaction the `BEGIN` would have opened is as good as
        // rolled back, and the client is told so and left to end it.
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let context = context_for(addr);
        let grant = grant_for(addr);
        let mut live = Live::new(&context, &grant);
        live.lost.batch.note(Some("BEGIN"));

        let (ours, mut theirs) = tokio::io::duplex(8192);
        let mut wire = Wire::new(ours, test_slab());
        recover(
            &mut wire,
            &mut live,
            &context,
            ConnId::new(NodeId::new(1), 7),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            read_to_ready(&mut theirs).await,
            (vec!["40001".into()], b'E')
        );
        assert!(live.lost.aborted);
        assert!(live.lost.batch.is_empty());
    }

    #[tokio::test]
    async fn recovering_a_failed_bind_acquire_drains_the_parameter_tail() {
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let context = context_for(addr);
        let mut live = Live::new(&context, &grant_for(addr));
        live.lost.batch.note(Some("SELECT $1"));

        let (server, mut client) = tokio::io::duplex(32 * 1024);
        let mut wire = Wire::new(server, test_slab());
        let parameters = vec![b'x'; 24 * 1024];
        client.write_all(&parameters).await.unwrap();
        client.write_all(b"S\0\0\0\x04").await.unwrap();

        recover_pending(
            &mut wire,
            &mut live,
            &context,
            ConnId::new(NodeId::new(1), 7),
            false,
            parameters.len(),
        )
        .await
        .unwrap();
        assert_eq!(expect(&mut client).await.0, Tag::ERROR_RESPONSE);
        assert_eq!(
            wire.read_header(pgprox_proto::frame::DEFAULT_MAX_FRAME)
                .await
                .unwrap()
                .tag,
            Tag::SYNC,
        );
    }

    #[tokio::test]
    async fn a_connection_that_died_while_idle_is_not_handed_to_a_client() {
        // `M20.5`. Nothing reads a pooled connection while it is idle: the pool
        // holds them in a `VecDeque` and no task polls it. So a server that
        // went away between borrowers was discovered by the next client's own
        // query, and what that client saw was its statement failing on a
        // connection that was already dead when it arrived.
        let addr = fake_postgres_that_dies_when_idle().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        loop {
            if expect(&mut client).await.0 == Tag::READY_FOR_QUERY {
                break;
            }
        }
        assert_eq!(
            context.pool.all_stats()[0].1.idle,
            1,
            "the connection did not go back to the pool"
        );

        // The backend goes while the connection sits in the pool. Parked on
        // rather than yielded to: the close has to reach this process's I/O
        // driver, and on a current-thread runtime that only runs when the
        // runtime parks. See the note in
        // `a_reaped_connection_says_goodbye_rather_than_vanishing`.
        //
        // This test is a known flake and this sleep is not the cause. See
        // `M81.2` in the backlog: waiting for an explicit close signal instead
        // was tried, did not fix it, and raised the failure rate by making the
        // dead-connection path deterministic, so it was reverted rather than
        // committed.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // The second statement. It must be answered, from a fresh connection.
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 2");
        client.write_all(&query).await.unwrap();
        let mut saw: Vec<(Tag, String)> = Vec::new();
        loop {
            // Read fallibly rather than through `expect`, which unwraps. This
            // test is a known flake whose one observed symptom is an
            // `UnexpectedEof` here: the session ends without answering and
            // without writing an error, so the client sees its half of the
            // duplex close. `M82.0`.
            //
            // Unwrapping reports that as "early eof" at a line in a shared
            // helper, which is every bit of what two sessions of debugging had
            // to work from. This branch runs only when that happens, so it
            // costs the passing path nothing, and it turns the next occurrence
            // into the answer: what the session returned, whether it panicked
            // rather than returned, and what the client had been sent so far.
            let mut header = [0_u8; 5];
            if let Err(err) = tokio::io::AsyncReadExt::read_exact(&mut client, &mut header).await {
                let joined = served.await;
                let panicked = joined
                    .as_ref()
                    .err()
                    .is_some_and(tokio::task::JoinError::is_panic);
                panic!(
                    "the session closed without answering SELECT 2.\n  \
                     read: {err:?}\n  session panicked: {panicked}\n  \
                     session returned: {joined:?}\n  client had been sent: {saw:?}\n  \
                     pools: {:?}\n\
                     See M81.2 and M82.0 in the backlog for what has been ruled out.",
                    context.pool.all_stats()
                );
            }
            let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
            let mut body = vec![0; len - 4];
            tokio::io::AsyncReadExt::read_exact(&mut client, &mut body)
                .await
                .unwrap();
            let tag = Tag(header[0]);
            saw.push((tag, String::from_utf8_lossy(&body).into_owned()));
            if tag == Tag::READY_FOR_QUERY {
                break;
            }
        }
        assert!(
            !saw.iter().any(|(tag, _)| *tag == Tag::ERROR_RESPONSE),
            "a client was handed a connection that had already died: {saw:?}"
        );

        // And it really did run, on a connection this fake opened for it.
        assert!(
            crate::fakepg::statements_seen(addr).contains(&"SELECT 2".to_owned()),
            "the second statement never reached a server: {:?}",
            crate::fakepg::statements_seen(addr)
        );

        drop(client);
    }

    #[tokio::test]
    async fn a_reaped_connection_says_goodbye_rather_than_vanishing() {
        // `M20.4`. Postgres logs a client that disappears without a
        // `Terminate`, and this node reaps idle connections after thirty
        // seconds with `min_pool` at zero, deliberately. So reaping is the
        // steady state, and without a goodbye every routine close is a line on
        // the database that reads like a crash, which makes a real fault
        // indistinguishable from housekeeping.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // `M140.0`. Login read the server's parameters from a connection it
        // borrowed through the pool and gave back, so nothing has closed yet:
        // the statement below takes that same connection. (`M88.9` closed a
        // separate probe here and counted its goodbye as the baseline.)
        let before_reap = crate::fakepg::statements_seen(addr)
            .iter()
            .filter(|entry| *entry == crate::fakepg::TERMINATED)
            .count();
        assert_eq!(
            before_reap, 0,
            "login closed a connection it could have kept"
        );

        // One statement, so a connection exists and goes back to the pool.
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        drop(client);
        let _ = served.await;

        assert_eq!(
            crate::fakepg::statements_seen(addr)
                .iter()
                .filter(|entry| *entry == crate::fakepg::TERMINATED)
                .count(),
            before_reap,
            "the connection was said goodbye to before anything reaped it"
        );

        // Now retire it, which is what the node's own timer does every second.
        let reaped = context.pool.reap_idle(&pgprox_pool::reap::ReapConfig {
            idle_timeout: std::time::Duration::ZERO,
            ..pgprox_pool::reap::ReapConfig::default()
        });
        assert_eq!(reaped.len(), 1, "nothing was idle to reap");
        crate::dial::retire(reaped).await;

        // The fake records a `Terminate` by name, because its body is empty and
        // recording that would record the empty string.
        //
        // Polled rather than waited on, and the interval is not a deadline this
        // test depends on. The bytes have already left this side: `goodbye`
        // flushed and returned `Ok`. What is outstanding is the fake's own task
        // being woken to read them, and on a current-thread runtime that needs
        // the runtime to park so the I/O driver runs at all. `yield_now` does
        // not park, which is why it is not what is here. The loop stops on the
        // first sight of the goodbye, so the interval is what a *failure* costs
        // rather than what a pass does, and widening it would fix nothing.
        let mut after_reap = before_reap;
        for _ in 0..100 {
            after_reap = crate::fakepg::statements_seen(addr)
                .iter()
                .filter(|entry| *entry == crate::fakepg::TERMINATED)
                .count();
            if after_reap > before_reap {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert!(
            after_reap > before_reap,
            "the socket was dropped without a Terminate: {:?}",
            crate::fakepg::statements_seen(addr)
        );
    }

    #[tokio::test]
    async fn a_plain_startup_parameter_reaches_the_server_too() {
        // `M20.7`. `M20.2` did the `options` half. libpq sends
        // `client_encoding` and `application_name` as plain parameters, and
        // `StartupInfo` did not even carry them: the upstream startup packet
        // was `user`, `database` and a hard-coded `application_name=pgprox`.
        //
        // The client's `application_name` is honoured, which reverses what the
        // proxy used to put on the connection. A connection actively serving a
        // tenant showing that tenant's application is the more useful of the
        // two facts available to a DBA, and which node holds it is already in
        // the pool key. `probe.rs`'s separate rule stands: `pgprox` is still
        // not reported back to the client as its own application name.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_with(
                "good.token",
                None,
                &[("application_name", "reporting")],
            ))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // The client sends no `SET`, so anything naming it came from the
        // startup packet.
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        assert!(
            statements_seen(addr)
                .iter()
                .any(|sql| sql.contains("application_name") && sql.contains("reporting")),
            "a plain startup parameter never reached the server: {:?}",
            statements_seen(addr)
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_search_path_from_the_connection_string_reaches_the_server() {
        // `M20.2`. libpq packs `options=-c search_path=...` into the startup
        // packet, and the proxy parsed it into `StartupInfo::options` and read
        // it nowhere. So every statement ran under whatever `search_path` the
        // pooled connection happened to carry, which in a proxy that separates
        // tenants is the wrong schema and no error.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_with_options(
                "good.token",
                Some("-c search_path=tenant_acme"),
            ))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // The client never sends a `SET`. Anything on the wire naming
        // `search_path` came from the startup packet by way of the replay.
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        assert!(
            statements_seen(addr)
                .iter()
                .any(|sql| sql.contains("search_path") && sql.contains("tenant_acme")),
            "the connection-string search_path never reached the server: {:?}",
            statements_seen(addr)
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_replayable_parameter_survives_a_change_of_connection() {
        // The point of transaction pooling is that a session gets a different
        // upstream connection per transaction, so a `SET` that was not
        // replayed is a session that forgets things between statements.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // A replayable parameter, then a statement on what may be another
        // connection.
        let mut set = Vec::new();
        pgprox_proto::encode_frontend::query(&mut set, "SET application_name = 'reporting'");
        client.write_all(&set).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        // Twice: once because the client sent it, and once replayed onto the
        // connection borrowed for the statement after it. Asserting it was
        // merely present would pass with no replay at all, since the client's
        // own `SET` reached the server.
        let sets = statements_seen(addr)
            .iter()
            .filter(|sql| sql.contains("application_name"))
            .count();
        assert!(
            sets >= 2,
            "the parameter was not replayed onto the next connection: {:?}",
            statements_seen(addr)
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_read_lands_on_a_replica_once_one_has_been_polled() {
        // M5 built the routing rule, M5.18 built the poller and M6.14 built
        // the prober, and the session path used none of them: it made a fresh
        // empty `Replicas` per session, so every replica was permanently
        // ineligible and every read went to the primary.
        let primary = fake_postgres().await;
        let replica = fake_postgres().await;
        let context = Arc::new(with_a_replica(primary, replica));

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // The first statement starts the poll loop and routes before it has an
        // answer, so it goes to the primary. That is the safe direction and it
        // is what the second statement is here to move past.
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        tokio::time::sleep(Duration::from_millis(600)).await;
        client.write_all(&query).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        assert!(
            held_for(&context, replica) > 0,
            "a read-only statement never reached the replica"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_copy_from_stdin_completes_rather_than_wedging() {
        // The first pgbench run the e2e stack ever did found this: the server
        // answers a COPY with CopyInResponse and then waits for the client,
        // while a one-way pump waits for a ReadyForQuery that cannot arrive
        // until the client has been let through. Both sides waited forever and
        // the session held an upstream connection while they did.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut copy = Vec::new();
        pgprox_proto::encode_frontend::query(&mut copy, "COPY t FROM STDIN");
        client.write_all(&copy).await.unwrap();

        // The server's invitation reaches the client.
        let (tag, _) = expect(&mut client).await;
        assert_eq!(tag, Tag::COPY_IN_RESPONSE);

        // Which the client answers with data and an end, and only then does
        // the exchange finish.
        let mut rows = Vec::new();
        for row in ["1\tone\n", "2\ttwo\n"] {
            rows.push(Tag::COPY_DATA.get());
            rows.extend_from_slice(&u32::try_from(row.len() + 4).unwrap().to_be_bytes());
            rows.extend_from_slice(row.as_bytes());
        }
        rows.push(Tag::COPY_DONE.get());
        rows.extend_from_slice(&4_u32.to_be_bytes());

        client.write_all(&rows).await.unwrap();

        let finished = tokio::time::timeout(Duration::from_secs(5), async {
            let mut seen = Vec::new();
            while seen.len() < 2 {
                seen.push(expect(&mut client).await.0);
            }
            seen
        })
        .await
        .expect("the copy never finished: the relay is wedged");

        assert_eq!(finished.last(), Some(&Tag::READY_FOR_QUERY));
        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_copy_from_stdin_aborted_with_copy_fail_reports_an_error_not_success() {
        // `M88.18`. `fakepg` used to answer `CopyDone` and `CopyFail` the same
        // way, so a client that aborted a copy got the same `CommandComplete`
        // as one that finished it. This is the companion to
        // `a_copy_from_stdin_completes_rather_than_wedging`, ending the same
        // exchange with `CopyFail` instead of `CopyDone`.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut copy = Vec::new();
        pgprox_proto::encode_frontend::query(&mut copy, "COPY t FROM STDIN");
        client.write_all(&copy).await.unwrap();

        let (tag, _) = expect(&mut client).await;
        assert_eq!(tag, Tag::COPY_IN_RESPONSE);

        // One row, then the client gives up rather than finishing.
        let mut rows = Vec::new();
        rows.push(Tag::COPY_DATA.get());
        let row = "1\tone\n";
        rows.extend_from_slice(&u32::try_from(row.len() + 4).unwrap().to_be_bytes());
        rows.extend_from_slice(row.as_bytes());

        let reason = b"aborted\0";
        rows.push(Tag::COPY_FAIL.get());
        rows.extend_from_slice(&u32::try_from(reason.len() + 4).unwrap().to_be_bytes());
        rows.extend_from_slice(reason);

        client.write_all(&rows).await.unwrap();

        let finished = tokio::time::timeout(Duration::from_secs(5), async {
            let mut seen = Vec::new();
            while seen.len() < 2 {
                seen.push(expect(&mut client).await.0);
            }
            seen
        })
        .await
        .expect("the aborted copy never finished: the relay is wedged");

        assert_eq!(
            finished.first(),
            Some(&Tag::ERROR_RESPONSE),
            "a CopyFail was answered as though the copy had succeeded: {finished:?}"
        );
        assert_eq!(finished.last(), Some(&Tag::READY_FOR_QUERY));
        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_tenant_s_statement_timeout_reaches_the_connection_it_borrows() {
        // The sidecar sends it and nothing applied it, so a tenant's cap on
        // its own runaway queries did nothing. It is per connection, and a
        // connection from the pool carries whatever the last borrower set.
        let addr = fake_postgres().await;
        let mut context = context_for(addr);
        let mut grant = grant_for(addr);
        grant.pool.statement_timeout = Some(Duration::from_secs(7));
        context.resolver = Arc::new(FakeCredentialResolver::new().with_grant("good.token", grant));
        let context = Arc::new(context);

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        let seen = statements_seen(addr);
        assert!(
            seen.iter()
                .any(|sql| sql.contains("statement_timeout = '7000'")),
            "the tenant's statement timeout never reached the server: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    /// Logs one client in on `context` and runs each statement to its end.
    ///
    /// Returns the session's task so a test can end it and wait, which is what
    /// puts its connection back for the next session.
    async fn run_statements(
        context: &Arc<Context>,
        statements: &[&str],
    ) -> (
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<Result<(), ShellError>>,
    ) {
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        for sql in statements {
            let mut query = Vec::new();
            pgprox_proto::encode_frontend::query(&mut query, sql);
            client.write_all(&query).await.unwrap();
            // To the `ReadyForQuery`, not a count of frames: a reported
            // parameter adds a `ParameterStatus` to an answer.
            while expect(&mut client).await.0 != Tag::READY_FOR_QUERY {}
        }
        (client, served)
    }

    #[tokio::test]
    async fn a_warm_connection_is_not_told_the_tenant_s_timeout_again() {
        // `M94.1`. The connection's memory was a fresh empty one on every
        // borrow, so the tenant's `statement_timeout` went out as its own
        // round trip before every transaction, on a connection that already
        // had it. The pool hands one session the same connection back each
        // time, so three statements are one `SET`, not three.
        let addr = fake_postgres().await;
        let mut context = context_for(addr);
        let mut grant = grant_for(addr);
        grant.pool.statement_timeout = Some(Duration::from_secs(7));
        context.resolver = Arc::new(FakeCredentialResolver::new().with_grant("good.token", grant));
        let context = Arc::new(context);

        let (client, served) =
            run_statements(&context, &["SELECT 1", "SELECT 1", "SELECT 1"]).await;

        let seen = statements_seen(addr);
        let sets = seen
            .iter()
            .filter(|sql| sql.contains("statement_timeout"))
            .count();
        assert_eq!(
            sets, 1,
            "a connection that already had the timeout was told it again: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_parameter_one_session_set_is_reset_before_the_next_borrows_its_connection() {
        // `M94.1`. The other direction, and the one that leaks. A connection
        // goes back to the pool carrying the `search_path` its last session
        // set, and the next session, which never set one, read the previous
        // tenant's tables. `replay_onto` has always emitted the `RESET`; it was
        // handed an empty memory of the connection and so never had a name to
        // reset. Reproduced against PostgreSQL 17: 20 of 20 later sessions
        // inherited it.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));

        let (first, served) =
            run_statements(&context, &["SET search_path = tenant_a", "SELECT 1"]).await;
        drop(first);
        let _ = served.await;

        let before = statements_seen(addr).len();
        let (second, served) = run_statements(&context, &["SELECT 1"]).await;

        let seen = statements_seen(addr);
        assert!(
            seen[before..]
                .iter()
                .any(|sql| sql.trim() == "RESET search_path"),
            "the next session was lent a connection still carrying the last one's search_path: \
             {:?}",
            &seen[before..]
        );

        drop(second);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_search_path_list_reaches_the_next_connection_as_a_list() {
        // `M97.1`, from Postgres's own regression suite run through the proxy:
        // `SET search_path TO public, s1` was replayed as one quoted name,
        // and `SHOW search_path` on the next checkout answered `"public, s1"`.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));

        let (client, served) =
            run_statements(&context, &["SET search_path TO public, s1", "SELECT 1"]).await;

        let seen = statements_seen(addr);
        assert!(
            seen.iter()
                .any(|sql| sql == "SET search_path = 'public', 's1'"),
            "the list was not replayed element by element: {seen:?}"
        );
        assert!(
            !seen.iter().any(|sql| sql.contains("'public, s1'")),
            "the list was replayed as one name: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn the_value_the_server_reports_is_the_one_replayed() {
        // `M97.1`. `SET datestyle TO ymd` leaves the output style as it was,
        // and the server reports what the whole value became. Replaying the
        // `SET` as written put `ymd` onto a connection with some other output
        // style; replaying what the server reported puts back what the
        // session actually had.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));

        let (client, served) =
            run_statements(&context, &["SET datestyle TO ymd", "SELECT 1"]).await;

        // `M98.1`: the connection's memory takes the report too, so the
        // checkout for `SELECT 1`, back onto the same connection, sends
        // nothing: the connection already holds what the session has. Before
        // that it replayed the reported value, and before `M97.1` the text.
        let seen = statements_seen(addr);
        let set = seen
            .iter()
            .position(|sql| sql == "SET datestyle TO ymd")
            .unwrap();
        assert!(
            !seen[set + 1..]
                .iter()
                .any(|sql| sql.to_lowercase().contains("datestyle")),
            "a value the server had reported was replayed onto the connection that reported it: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_set_runs_on_top_of_what_the_session_had_not_on_its_own_text() {
        // `M97.4`, from the `date` regression test. Recorded when the frame
        // was decoded, a `SET` was in the session's memory before the borrow,
        // and the borrow replayed its bare text: `datestyle = 'ymd'` onto a
        // connection in another output style, then the statement on top. The
        // borrow has to put back what the session had, and leave the change
        // to the statement.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));

        let (client, served) =
            run_statements(&context, &["SET datestyle TO iso", "SET datestyle TO ymd"]).await;

        let seen = statements_seen(addr);
        for bare in ["SET datestyle = 'iso'", "SET datestyle = 'ymd'"] {
            assert!(
                !seen.iter().any(|sql| sql == bare),
                "the statement's own text was replayed before it ran: {seen:?}"
            );
        }

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_setting_a_plain_rollback_undid_is_read_back_from_the_server() {
        // `M97.1`, found by mutation testing. A `ROLLBACK` with no error
        // before it undoes a `SET` just the same, and the only sign of it is
        // the command tag. Nothing covered that half: the test below fails a
        // statement first, which marks the transaction by its error.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));

        let (client, served) = run_statements(
            &context,
            &["BEGIN", "SET search_path TO undone", "ROLLBACK", "SELECT 1"],
        )
        .await;

        let seen = statements_seen(addr);
        assert!(
            seen.iter()
                .any(|sql| sql.contains("current_setting('search_path')")),
            "a rollback with no error was not taken as undoing the SET: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_setting_a_rolled_back_transaction_made_is_read_back_from_the_server() {
        // `M97.1`, from the `namespace` regression test. A `SET` inside a
        // transaction that fails is undone by the server, and the session's
        // memory went on holding it, so the next checkout replayed a
        // `search_path` the session no longer had. Nothing that reads SQL can
        // tell a savepoint rolled back from one that was not, so the proxy
        // asks the server, once, only after a transaction failed, and only
        // for the names that transaction touched.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));

        let (client, served) = run_statements(
            &context,
            &[
                "BEGIN",
                "SET search_path TO undone",
                "SELECT fail_here",
                "ROLLBACK",
                "SELECT 1",
            ],
        )
        .await;

        let seen = statements_seen(addr);
        let asked = seen
            .iter()
            .position(|sql| sql.contains("current_setting('search_path')"))
            .unwrap_or_else(|| panic!("the setting was never read back: {seen:?}"));
        assert!(
            !seen[asked..].iter().any(|sql| sql.contains("undone")),
            "a setting the rollback undid was replayed anyway: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_search_path_postgres_18_reported_after_a_rollback_is_not_asked_for_again() {
        // `M98.1`. From 18 the server reports `search_path`, and a rollback
        // that undoes a `SET` of it is followed by the value it went back to.
        // The session already holds the answer the read-back would fetch.
        let addr = crate::fakepg::fake_postgres_18().await;
        let context = Arc::new(context_for(addr));

        let (client, served) = run_statements(
            &context,
            &[
                "BEGIN",
                "SET search_path TO undone",
                "SELECT fail_here",
                "ROLLBACK",
                "SELECT 1",
            ],
        )
        .await;

        let seen = statements_seen(addr);
        assert!(
            !seen.iter().any(|sql| sql.contains("current_setting")),
            "a value the server had reported was read back anyway: {seen:?}"
        );
        let rolled_back = seen.iter().position(|sql| sql == "ROLLBACK").unwrap();
        assert!(
            !seen[rolled_back..].iter().any(|sql| sql.contains("undone")),
            "the setting the rollback undid was replayed: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_search_path_postgres_18_never_reported_is_still_asked_for() {
        // `M98.1`, found in review. A server reports a parameter only when its
        // value at `ReadyForQuery` differs from the last one it reported, so a
        // `SET` and the failure that undoes it in one exchange report nothing.
        // Taking the session's record as the answer then wrote the requested
        // path into the connection's memory while the connection held the
        // old one. Only a value the server actually reported is trusted.
        let addr = crate::fakepg::fake_postgres_18().await;
        let context = Arc::new(context_for(addr));

        let (client, served) = run_statements(
            &context,
            &[
                "SET search_path TO never_applied; SELECT fail_here",
                "SELECT 1",
            ],
        )
        .await;

        let seen = statements_seen(addr);
        assert!(
            seen.iter().any(|sql| sql.contains("current_setting")),
            "a value the server never reported was trusted: {seen:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_reset_puts_back_what_the_client_connected_with_on_the_same_connection() {
        // `M97.1`, from the `guc` regression test. A session pinned to one
        // connection has nothing replayed onto it, so `RESET` of a value the
        // client connected with left the connection at its own default for
        // the rest of the session. The client's value goes back right after
        // the reset, on the connection that ran it.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_with_options(
                "good.token",
                Some("-c application_name=from_startup"),
            ))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "RESET application_name");
        client.write_all(&query).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;
        // The restore runs after the answer, so wait for it to have.
        for _ in 0..50 {
            if statements_seen(addr).len() > 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(client);
        let _ = served.await;

        let seen = statements_seen(addr);
        let reset = seen
            .iter()
            .position(|sql| sql == "RESET application_name")
            .unwrap_or_else(|| panic!("the reset never arrived: {seen:?}"));
        assert!(
            seen[reset..]
                .iter()
                .any(|sql| sql == "SET application_name = 'from_startup'"),
            "the client's own value was not put back after its reset: {seen:?}"
        );
    }

    #[tokio::test]
    async fn the_answers_to_a_restore_are_read_and_not_handed_to_the_next_query() {
        // `M97.1`, found by mutation testing: nothing checked that the
        // restore's own answers were drained. Left on the connection, they are
        // read as the answer to whatever the client asks next.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_with_options(
                "good.token",
                Some("-c application_name=from_startup"),
            ))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "RESET application_name");
        client.write_all(&query).await.unwrap();
        while expect(&mut client).await.0 != Tag::READY_FOR_QUERY {}

        let mut select = Vec::new();
        pgprox_proto::encode_frontend::query(&mut select, "SELECT 1");
        client.write_all(&select).await.unwrap();
        let mut saw = Vec::new();
        loop {
            let (tag, _) = expect(&mut client).await;
            saw.push(tag);
            if tag == Tag::READY_FOR_QUERY {
                break;
            }
        }
        assert_eq!(
            saw.first(),
            Some(&Tag::ROW_DESCRIPTION),
            "the SELECT was answered with what the restore left behind: {saw:?}"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn the_value_a_restore_put_back_is_reported_to_the_client() {
        // `M98.1`, from the review of `M97.1`. The client saw the `RESET`'s
        // report, which is the pooled connection's default, and the restore's
        // report of its own value was read and dropped, so a driver that
        // tracks reported parameters believed the wrong one. Postgres 18
        // reports `search_path`, and the restore's report reaches the client.
        let addr = crate::fakepg::fake_postgres_18().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_with_options(
                "good.token",
                Some("-c search_path=from_startup"),
            ))
            .await
            .unwrap();
        while expect(&mut client).await.0 != Tag::READY_FOR_QUERY {}

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "RESET search_path");
        client.write_all(&query).await.unwrap();
        while expect(&mut client).await.0 != Tag::READY_FOR_QUERY {}

        let (tag, body) = tokio::time::timeout(Duration::from_secs(2), expect(&mut client))
            .await
            .expect("the restored value was never reported");
        assert_eq!(tag, Tag::PARAMETER_STATUS);
        assert!(
            String::from_utf8_lossy(&body).contains("from_startup"),
            "reported {:?}",
            String::from_utf8_lossy(&body)
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_tenant_that_asked_for_session_pooling_keeps_its_connection() {
        // The sidecar sends the mode and nothing read it, so every tenant got
        // transaction pooling. One that asked for session pooling and did not
        // get it loses temporary tables and advisory locks between statements,
        // which the pin list catches only for the cases it knows.
        let addr = fake_postgres().await;
        let mut context = context_for(addr);
        let mut grant = grant_for(addr);
        grant.pool.mode = pgprox_core::auth::PoolMode::Session;
        context.resolver = Arc::new(FakeCredentialResolver::new().with_grant("good.token", grant));
        let context = Arc::new(context);

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        // The transaction ended and the connection did not go back.
        let key = PoolKey::new(ServerId::new("127.0.0.1", addr.port()), "acme", "acme_app");
        let stats = pgprox_core::pool::UpstreamPool::stats(context.pool.as_ref(), &key);
        assert_eq!(
            stats.idle, 0,
            "a session-pooled connection was returned at a transaction boundary: {stats:?}"
        );
        assert_eq!(stats.active, 1);

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_rejected_token_never_reaches_the_database() {
        // The proxy is the authentication boundary. A bad token must cost the
        // upstream nothing at all.
        let addr = fake_postgres().await;
        let context = context_for(addr);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let served = tokio::spawn({
            let context = Arc::new(context);
            let held = Arc::clone(&context);
            async move {
                let result = session(ours, held.as_ref(), admitted).await;
                (result, context)
            }
        });

        client
            .write_all(&startup_and_password("wrong.token"))
            .await
            .unwrap();
        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);
        let (tag, body) = expect(&mut client).await;

        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(String::from_utf8_lossy(&body).contains("28000"));

        let (result, context) = served.await.unwrap();
        assert!(result.is_err());
        assert_eq!(
            context.connector.known(),
            0,
            "a refused client taught the connector where a database lives"
        );
        assert!(context.sessions.is_empty());
    }

    #[tokio::test]
    async fn a_client_is_refused_when_there_is_no_entropy_for_its_cancel_key() {
        // The alternative is a key drawn from something predictable, which
        // lets one tenant cancel another's queries, and the client would have
        // no way to know it had been handed one.
        #[derive(Debug)]
        struct Dry;

        impl pgprox_session::cancel::Entropy for Dry {
            fn next(&self) -> Option<u64> {
                None
            }
        }

        let addr = fake_postgres().await;
        let mut context = context_for(addr);
        context.cancels = Arc::new(Registry::new(NodeId::new(1), Box::new(Dry)));
        let context = Arc::new(context);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        // The credential request, then the refusal: the client never reaches
        // AuthenticationOk, because the key it would be given cannot be made.
        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);

        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        let rendered = String::from_utf8_lossy(&body);
        assert!(rendered.contains("XX000"), "{rendered}");
        assert!(
            !rendered.contains("entropy"),
            "the client was told which internal condition failed: {rendered}"
        );
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn an_idle_client_is_told_why_when_the_node_drains() {
        // Between transactions, so it leaves at once. 57P01 is the code every
        // mainstream driver treats as a clean server-initiated close and
        // reconnects from, which is what makes a drain invisible to the app.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        context.draining.fire();

        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(String::from_utf8_lossy(&body).contains("57P01"));
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_shed_client_is_told_to_reconnect_rather_than_cut_off() {
        // 57P01 is the code every mainstream driver treats as a clean
        // server-initiated close and reconnects from, which is the entire
        // mechanism: the client comes back and lands on its home node.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let conn = context.sessions.views(context.clock.now())[0].conn;
        assert!(context.sessions.shed(conn, context.clock.now()));

        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(
            String::from_utf8_lossy(&body).contains("57P01"),
            "{}",
            String::from_utf8_lossy(&body)
        );
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_client_closed_for_being_idle_is_told_57p05_and_reconnects() {
        // The end-to-end proof, over a real session and a real socket: the
        // tick loop's `idle_timeout_pass` fires exactly this signal
        // (`Sessions::close_idle`), and this is what a client sees when it
        // does. 57P05 rather than 57P01, and the idle-session-timeout message
        // rather than the shed one, is the property `was_idle_timeout` exists
        // to guarantee even though both share one `select!` branch.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let conn = context.sessions.views(context.clock.now())[0].conn;
        assert!(context.sessions.close_idle(conn));

        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        let rendered = String::from_utf8_lossy(&body);
        assert!(rendered.contains("57P05"), "{rendered}");
        assert!(
            rendered.contains("idle-session timeout"),
            "the wrong reason reached the client: {rendered}"
        );
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn the_cache_path_is_skipped_only_when_nothing_is_served_or_held() {
        // `M109.1`. A tenant the cache does not serve skips the whole path,
        // a served one takes it, and a sequence already held takes it
        // whatever `serves` says now, or a reload that turned the cache off
        // mid-sequence would strand the frames it holds.
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let grant = grant_for(addr);
        let (context, cache) = context_with_cache(addr);
        let mut live = Live::new(&context, &grant);
        assert!(
            may_cache(&context, &grant, &live),
            "a served tenant skipped the cache"
        );

        cache.serve_only([]);
        assert!(
            !may_cache(&context, &grant, &live),
            "an unserved tenant took the cache path"
        );

        let mut held = pgprox_session::sequence::HeldSequence::new();
        let parse = pgprox_proto::frontend::FrontendMessage::Parse {
            statement: "",
            sql: "SELECT 1",
            param_types: &[],
        };
        let facts = Facts {
            sql: Some("SELECT 1"),
            may_begin: true,
        };
        let _ = held.feed(&parse, Tag::PARSE, b"\0SELECT 1\0\0\0", facts);
        assert!(!held.is_empty(), "the test's sequence held nothing");
        live.sequence = Some(Box::new(held));
        assert!(
            may_cache(&context, &grant, &live),
            "a held sequence was stranded when the cache stopped serving"
        );

        let mut uncached = context_for(addr);
        uncached.cache = None;
        live.sequence = None;
        assert!(!may_cache(&uncached, &grant, &live));
    }

    #[tokio::test]
    async fn buffered_headers_respect_shutdown_before_consuming_bytes() {
        let context = context_for("127.0.0.1:1".parse().unwrap());
        let shed = crate::run::Shutdown::new();
        let (mut wire, _peer) = wire_holding(b"S\0\0\0\x04S\0\0\0\x04S\0\0\0\x04").await;
        shed.fire();
        assert!(ready_header(&mut wire, &context, &shed, true).is_none());
        assert!(ready_header(&mut wire, &context, &shed, false).is_some());
        context.closing.fire();
        assert!(ready_header(&mut wire, &context, &shed, false).is_none());
        assert_eq!(wire.peek_buffered(), b"S\0\0\0\x04");
    }

    #[test]
    fn a_fired_signal_stops_a_session_before_it_reads_whatever_is_buffered() {
        // `M102.2`. The relay loop polls the client read before the signal
        // arms, so a client whose next frame is already buffered never
        // reaches them. This check is what stops that client anyway, and it
        // has to apply each signal under the same condition its arm does: a
        // drain and a shed only between transactions, a close always.
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let context = context_for(addr);
        let grant = grant_for(addr);
        let conn = ConnId::new(NodeId::new(1), 7);
        let shed = crate::run::Shutdown::new();
        let stop = |idle| stop_before_reading(&context, &grant, conn, &shed, idle);

        assert_eq!(stop(true), None);
        assert_eq!(stop(false), None);

        context.draining.fire();
        assert_eq!(stop(true), Some(ClientError::Draining));
        assert_eq!(
            stop(false),
            None,
            "a drain stopped a session mid-transaction"
        );
        context.draining.clear();
        assert_eq!(stop(true), None, "an undrain was not seen");

        shed.fire();
        assert!(matches!(stop(true), Some(ClientError::Shed { .. })));
        assert_eq!(
            stop(false),
            None,
            "a shed stopped a session mid-transaction"
        );

        context.closing.fire();
        assert_eq!(stop(false), Some(ClientError::Draining));
    }

    #[tokio::test]
    async fn a_drain_that_fired_mid_transaction_stops_a_buffered_next_statement() {
        // `M102.8`. The relay loop polls the client read first, so a
        // client whose next statement is already buffered when its
        // transaction ends would be served it, and the drain would wait for
        // a read that never blocks. `before_reading` is what stops it.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });
        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        let mut begin = Vec::new();
        pgprox_proto::encode_frontend::query(&mut begin, "BEGIN");
        client.write_all(&begin).await.unwrap();
        expect_answer(&mut client).await;

        context.draining.fire();
        let mut both = Vec::new();
        pgprox_proto::encode_frontend::query(&mut both, "COMMIT");
        pgprox_proto::encode_frontend::query(&mut both, "SELECT 1");
        client.write_all(&both).await.unwrap();
        expect_answer(&mut client).await;

        let (tag, body) = expect(&mut client).await;
        assert_eq!(
            tag,
            Tag::ERROR_RESPONSE,
            "the buffered statement was served after the drain: {}",
            String::from_utf8_lossy(&body)
        );
        assert!(String::from_utf8_lossy(&body).contains("57P01"));
        assert!(
            !client_traffic(addr).contains(&"SELECT 1".to_owned()),
            "the buffered statement reached the server: {:?}",
            client_traffic(addr)
        );
        let _ = tokio::time::timeout(Duration::from_secs(5), served).await;
    }

    #[tokio::test]
    async fn a_client_holding_a_connection_is_not_closed_by_the_drain_alone() {
        // Finishing in-flight work is what a drain is for. The grace timer
        // behind `closing` is what bounds it, and this asserts the two are
        // different signals rather than one.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // BEGIN, which the fake answers as it answers everything. What matters
        // is that the session now holds an upstream connection.
        let mut begin = Vec::new();
        pgprox_proto::encode_frontend::query(&mut begin, "BEGIN");
        client.write_all(&begin).await.unwrap();
        expect(&mut client).await;
        expect(&mut client).await;

        context.draining.fire();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !served.is_finished(),
            "a session mid-transaction was closed by the drain rather than by the grace timer"
        );

        context.closing.fire();

        // `M90.13`. The grace timer's own force-close used to drop the
        // socket with no `ErrorResponse` queued, so a client caught by it
        // saw a bare disconnect indistinguishable from a crash. `bin/pgload`
        // models this force-close as the *same* `57P01` a graceful drain
        // sends, arriving after work had already started
        // (`Failed::work_lost`) â€” this is what proves that assumption holds.
        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(
            String::from_utf8_lossy(&body).contains("57P01"),
            "a mid-transaction client force-closed by the grace timer got no error: {}",
            String::from_utf8_lossy(&body)
        );

        let ended = tokio::time::timeout(Duration::from_secs(5), served)
            .await
            .expect("the grace timer did not close a session that would not leave");
        assert!(ended.is_ok());
    }

    #[tokio::test]
    async fn a_client_that_disconnects_mid_transaction_frees_its_cancel_key() {
        // `M90.5`. `context.cancels.release(conn)` has exactly one call
        // site: the free `release()` function's clean transaction-boundary
        // path. `context.sessions` gets an RAII guard (`_registered` above)
        // that runs on every exit, clean or not; `context.cancels`'s entry,
        // inserted by `borrow()` on every acquire, gets no such guard. A
        // client that disconnects mid-transaction never reaches the clean
        // boundary, so the entry survives the session that made it â€”
        // forever, since a cancel key is random and reused by nobody.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut out = Vec::new();
        pgprox_proto::encode_frontend::query(&mut out, "BEGIN");
        client.write_all(&out).await.unwrap();
        expect(&mut client).await;
        assert_eq!(
            expect(&mut client).await.1,
            vec![b'T'],
            "the fake did not open a transaction, so this connection was never held"
        );
        assert_eq!(
            context.cancels.len(),
            1,
            "the connection was not registered"
        );

        // Gone without a COMMIT or ROLLBACK: the clean boundary release()
        // guards is never reached.
        drop(client);
        let _ = served.await;

        assert!(
            context.cancels.is_empty(),
            "a cancel key for a connection nobody holds any more was still live"
        );
    }

    #[tokio::test]
    async fn a_session_that_ends_leaves_no_client_behind() {
        // The registry is what SHOW CLIENTS reads. A row for a client that has
        // gone is worse than no row: an operator chasing it finds nothing.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let admitted = gate.admit().unwrap();
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }
        assert_eq!(context.sessions.len(), 1);

        drop(client);
        let _ = served.await.unwrap();

        assert!(
            context.sessions.is_empty(),
            "a disconnected client was still listed"
        );
        assert_eq!(gate.live(), 0, "its place under the ceiling was not freed");
    }

    #[tokio::test]
    async fn a_route_hint_is_answered_without_touching_the_database() {
        // SET pgprox.route is about the session, and Postgres would reject it
        // as an unknown parameter. Answering it here is what makes it a
        // feature rather than an error, and it must cost no connection.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // `M140.0`: login's own connection is back in the pool, idle. The
        // hint must not take or open another.
        let key = PoolKey::new(ServerId::new("127.0.0.1", addr.port()), "acme", "acme_app");
        let at_login = pgprox_core::pool::UpstreamPool::stats(context.pool.as_ref(), &key);
        let seen_at_login = crate::fakepg::statements_seen(addr);

        let mut hint = Vec::new();
        pgprox_proto::encode_frontend::query(&mut hint, "SET pgprox.route = 'replica'");
        client.write_all(&hint).await.unwrap();

        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::READY_FOR_QUERY);
        assert_eq!(body, b"I");

        let stats = pgprox_core::pool::UpstreamPool::stats(context.pool.as_ref(), &key);
        assert_eq!(
            (stats.active, stats.idle),
            (at_login.active, at_login.idle),
            "a statement the server never sees took or opened a connection"
        );
        assert_eq!(
            crate::fakepg::statements_seen(addr),
            seen_at_login,
            "the hint reached the server"
        );

        drop(client);
        let _ = served.await.unwrap();
    }

    #[tokio::test]
    async fn a_rejected_route_hint_is_reported_as_an_error_not_a_bare_ready() {
        // `M90.4`. `Routed::HintRejected`'s own doc says the caller reports
        // this to the client so a typo does not leave it believing its reads
        // are pinned somewhere they are not â€” this used to send the exact
        // same bare `ReadyForQuery` an accepted hint gets, indistinguishable
        // to a driver watching the wire. Contrast with
        // `a_route_hint_is_answered_without_touching_the_database` above,
        // which is the accepted case and asserts `ReadyForQuery` is the only
        // message.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut hint = Vec::new();
        pgprox_proto::encode_frontend::query(&mut hint, "SET pgprox.route = 'sideways'");
        client.write_all(&hint).await.unwrap();

        let (tag, body) = expect(&mut client).await;
        assert_eq!(
            tag,
            Tag::ERROR_RESPONSE,
            "a rejected hint got the same bare ReadyForQuery an accepted one does"
        );
        assert!(
            body.windows(5).any(|w| w == b"22023"),
            "wrong SQLSTATE for a rejected route hint: {body:?}"
        );

        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::READY_FOR_QUERY);
        assert_eq!(body, b"I");

        drop(client);
        let _ = served.await.unwrap();
    }

    /// A self-signed certificate and the client configuration that trusts it.
    fn certificate() -> (
        Arc<tokio_rustls::rustls::ServerConfig>,
        Arc<tokio_rustls::rustls::ClientConfig>,
    ) {
        use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

        let issued = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let cert = CertificateDer::from(issued.cert.der().to_vec());
        let key = PrivateKeyDer::try_from(issued.signing_key.serialize_der()).unwrap();

        let server = pgprox_tls::server_config(vec![cert.clone()], key).unwrap();

        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        (server, pgprox_tls::client_config(roots).unwrap())
    }

    #[tokio::test]
    async fn a_client_that_asks_for_tls_gets_it() {
        // Until this, every JWT crossed the network in cleartext: the listener
        // answered `N` and the session refused a client that insisted.
        use tokio_rustls::rustls::pki_types::ServerName;

        let addr = fake_postgres().await;
        let (server_tls, client_tls) = certificate();
        let mut context = context_for(addr);
        context.tls = Some(tokio_rustls::TlsAcceptor::from(server_tls));
        context.handshake.tls = TlsPosture::Required;
        let context = Arc::new(context);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = listener.local_addr().unwrap();
        let gate = Arc::new(Gate::new(10));
        tokio::spawn(accept_loop(listener, Arc::clone(&context), gate));

        let mut socket = tokio::net::TcpStream::connect(proxy).await.unwrap();
        let mut request = Vec::new();
        pgprox_proto::encode_frontend::ssl_request(&mut request);
        socket.write_all(&request).await.unwrap();

        let mut answer = [0_u8; 1];
        socket.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer[0], b'S', "the listener refused to upgrade");

        let connector = tokio_rustls::TlsConnector::from(client_tls);
        let mut tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), socket)
            .await
            .expect("the TLS handshake failed");

        // And the session continues on the encrypted stream: same startup,
        // same token, same answer.
        tls.write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        assert_eq!(expect(&mut tls).await.0, Tag::AUTHENTICATION);
        assert_eq!(expect(&mut tls).await.0, Tag::AUTHENTICATION);
        for _ in 0..3 {
            expect(&mut tls).await;
        }

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        tls.write_all(&query).await.unwrap();
        assert_eq!(expect(&mut tls).await.0, Tag::ROW_DESCRIPTION);
        assert_eq!(expect(&mut tls).await.0, Tag::COMMAND_COMPLETE);
    }

    #[tokio::test]
    async fn a_client_that_skips_tls_is_refused_when_it_is_required() {
        // The posture that matters for a deployment carrying JWTs: a token
        // must not be readable on the wire because a client chose not to ask.
        let addr = fake_postgres().await;
        let (server_tls, _) = certificate();
        let mut context = context_for(addr);
        context.tls = Some(tokio_rustls::TlsAcceptor::from(server_tls));
        context.handshake.tls = TlsPosture::Required;
        let context = Arc::new(context);

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();

        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(
            String::from_utf8_lossy(&body).contains("28000"),
            "{}",
            String::from_utf8_lossy(&body)
        );
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_static_user_reaches_the_show_surface_over_scram() {
        // ADR 0002 chose SCRAM for the clients that have no token, M6.4 built
        // the exchange, and the listener refused every one of them until now.
        let addr = fake_postgres().await;
        let mut context = context_for(addr);
        let admin = Arc::new(
            crate::admin::StaticAdmin::new("pgprox_admin", "hunter2", b"salted".to_vec()).unwrap(),
        );
        context.handshake.static_users = vec!["pgprox_admin".to_owned()];
        context.statics = Some(Arc::clone(&admin));
        let context = Arc::new(context);

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        let mut packet = Vec::new();
        pgprox_proto::encode_frontend::startup_message(
            &mut packet,
            pgprox_proto::encode::PROTOCOL_3_0,
            &[("user", "pgprox_admin"), ("database", "pgprox")],
        );
        client.write_all(&packet).await.unwrap();

        // AuthenticationSASL, then the exchange, driven with this project's
        // own client-side SCRAM so the two halves are held together.
        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);

        let nonce = pgprox_auth::scram::generate_nonce();
        let first = pgprox_auth::scram::client_first("", &nonce);
        let mut out = Vec::new();
        pgprox_proto::encode_frontend::sasl_initial_response(&mut out, "SCRAM-SHA-256", &first);
        client.write_all(&out).await.unwrap();

        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::AUTHENTICATION);
        // The payload follows the four-byte authentication type.
        let server_first = String::from_utf8_lossy(&body[4..]).into_owned();
        let parsed = pgprox_auth::scram::parse_server_first(&server_first, &nonce).unwrap();
        let keys =
            pgprox_auth::scram::ScramKeys::derive(b"hunter2", &parsed.salt, parsed.iterations)
                .unwrap();
        let without_proof = pgprox_auth::scram::client_final_without_proof(&parsed.nonce);
        let auth_message = pgprox_auth::scram::auth_message(
            &pgprox_auth::scram::client_first_bare("", &nonce),
            &server_first,
            &without_proof,
        );
        let proof = pgprox_auth::scram::client_proof(&keys, &auth_message);

        let final_message = format!(
            "{without_proof},p={}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, proof)
        );
        let mut out = Vec::new();
        pgprox_proto::encode_frontend::sasl_response(&mut out, &final_message);
        client.write_all(&out).await.unwrap();

        // SASLFinal, then AuthenticationOk, the parameters this proxy reports
        // about itself, the key, and the first ReadyForQuery.
        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);
        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);
        let mut seen = Vec::new();
        loop {
            let (tag, _) = expect(&mut client).await;
            seen.push(tag);
            if tag == Tag::READY_FOR_QUERY {
                break;
            }
        }
        assert!(
            seen.contains(&Tag::PARAMETER_STATUS),
            "an authenticated admin was told nothing about the server it reached: {seen:?}"
        );

        // And the surface answers.
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SHOW STATS");
        client.write_all(&query).await.unwrap();
        assert_eq!(expect(&mut client).await.0, Tag::ROW_DESCRIPTION);

        drop(client);
        let _ = served.await;
    }

    /// A role's grant and verifier as the sidecar would return them, for a
    /// role whose password is `password`. ADR 0038.
    fn role_grant_for(addr: SocketAddr, password: &str) -> pgprox_core::auth::RoleGrant {
        use base64::Engine as _;
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let salt = b"role-salt-16byte";
        let keys = pgprox_auth::scram::ScramKeys::derive(password.as_bytes(), salt, 4096).unwrap();
        let verifier = pgprox_core::auth::ScramVerifier::parse_postgres(&format!(
            "SCRAM-SHA-256$4096:{}${}:{}",
            b64(salt),
            b64(&keys.stored_key),
            b64(&keys.server_key)
        ))
        .unwrap();
        pgprox_core::auth::RoleGrant {
            verifier,
            grant: grant_for(addr),
        }
    }

    /// A node whose tenants log in with SCRAM, knowing role `acme_app` with
    /// password `hunter2`.
    fn scram_context(addr: SocketAddr) -> Arc<Context> {
        let mut context = context_for(addr);
        context.handshake.tenant_scram = true;
        context.resolver = Arc::new(
            FakeCredentialResolver::new().with_role("acme_app", role_grant_for(addr, "hunter2")),
        );
        Arc::new(context)
    }

    /// Runs a client's half of SCRAM as `user` with `password`, and returns
    /// the first frame after the proof. The server-first message is checked
    /// for shape on the way, so an unknown role's mock challenge is too.
    async fn scram_login(
        client: &mut tokio::io::DuplexStream,
        user: &str,
        password: &str,
    ) -> (Tag, Vec<u8>) {
        let mut packet = Vec::new();
        pgprox_proto::encode_frontend::startup_message(
            &mut packet,
            pgprox_proto::encode::PROTOCOL_3_0,
            &[("user", user), ("database", "whatever")],
        );
        client.write_all(&packet).await.unwrap();
        assert_eq!(expect(client).await.0, Tag::AUTHENTICATION);

        let nonce = pgprox_auth::scram::generate_nonce();
        let first = pgprox_auth::scram::client_first("", &nonce);
        let mut out = Vec::new();
        pgprox_proto::encode_frontend::sasl_initial_response(&mut out, "SCRAM-SHA-256", &first);
        client.write_all(&out).await.unwrap();

        let (tag, body) = expect(client).await;
        assert_eq!(tag, Tag::AUTHENTICATION);
        let server_first = String::from_utf8_lossy(&body[4..]).into_owned();
        let parsed = pgprox_auth::scram::parse_server_first(&server_first, &nonce).unwrap();
        let keys = pgprox_auth::scram::ScramKeys::derive(
            password.as_bytes(),
            &parsed.salt,
            parsed.iterations,
        )
        .unwrap();
        let without_proof = pgprox_auth::scram::client_final_without_proof(&parsed.nonce);
        let auth_message = pgprox_auth::scram::auth_message(
            &pgprox_auth::scram::client_first_bare("", &nonce),
            &server_first,
            &without_proof,
        );
        let proof = pgprox_auth::scram::client_proof(&keys, &auth_message);
        let final_message = format!(
            "{without_proof},p={}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, proof)
        );
        let mut out = Vec::new();
        pgprox_proto::encode_frontend::sasl_response(&mut out, &final_message);
        client.write_all(&out).await.unwrap();

        let (tag, body) = expect(client).await;
        if tag == Tag::AUTHENTICATION {
            // SASLFinal: the server proving it knew the verifier too.
            let server_final = String::from_utf8_lossy(&body[4..]).into_owned();
            pgprox_auth::scram::verify_server_final(&server_final, &keys, &auth_message)
                .expect("the proxy's signature did not verify");
        }
        (tag, body)
    }

    #[tokio::test]
    async fn a_tenant_role_logs_in_with_scram_and_reaches_its_database() {
        // `M118.0`, ADR 0038: no password crosses the wire, the role names the
        // database, and the session then runs like any other.
        let addr = fake_postgres().await;
        let context = scram_context(addr);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        let (tag, _) = scram_login(&mut client, "acme_app", "hunter2").await;
        assert_eq!(tag, Tag::AUTHENTICATION, "SASLFinal did not arrive");
        // AuthenticationOk, then the parameters, the key and ReadyForQuery.
        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);
        loop {
            if expect(&mut client).await.0 == Tag::READY_FOR_QUERY {
                break;
            }
        }

        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        client.write_all(&query).await.unwrap();
        let answer = expect_answer(&mut client).await;
        assert_eq!(
            answer.first().map(|frame| frame.0),
            Some(Tag::ROW_DESCRIPTION)
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_wrong_password_and_an_unknown_role_fail_alike_after_a_full_exchange() {
        // Both get a challenge, both send a proof, both get the same refusal:
        // the exchange cannot be used to ask which roles exist.
        let addr = fake_postgres().await;
        let context = scram_context(addr);
        let mut refusals = Vec::new();
        for (user, password) in [("acme_app", "hunter3"), ("nobody", "hunter2")] {
            let gate = Arc::new(Gate::new(10));
            let admitted = gate.admit().unwrap();
            let (ours, mut client) = tokio::io::duplex(8192);
            let held = Arc::clone(&context);
            let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

            let (tag, body) = scram_login(&mut client, user, password).await;
            assert_eq!(tag, Tag::ERROR_RESPONSE, "{user} was let in");
            assert!(served.await.unwrap().is_err());
            refusals.push(body);
        }
        assert_eq!(
            refusals[0], refusals[1],
            "the two refusals can be told apart"
        );
    }

    #[tokio::test]
    async fn a_sidecar_that_is_down_is_reported_before_any_exchange() {
        // Not a wrong password, and saying so reveals nothing about roles.
        let addr = fake_postgres().await;
        let mut context = context_for(addr);
        context.handshake.tenant_scram = true;
        let fake = Arc::new(FakeCredentialResolver::new());
        fake.set_unavailable(true);
        context.resolver = fake;
        let context = Arc::new(context);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        let mut packet = Vec::new();
        pgprox_proto::encode_frontend::startup_message(
            &mut packet,
            pgprox_proto::encode::PROTOCOL_3_0,
            &[("user", "acme_app"), ("database", "acme")],
        );
        client.write_all(&packet).await.unwrap();
        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);
        let (tag, body) = expect(&mut client).await;
        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(
            String::from_utf8_lossy(&body).contains("unavailable"),
            "{}",
            String::from_utf8_lossy(&body)
        );
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_static_user_is_refused_when_the_node_has_none_configured() {
        // The same message a bad token gets: telling a caller that static
        // users exist here but they are not one is an oracle.
        let addr = fake_postgres().await;
        let mut context = context_for(addr);
        context.handshake.static_users = vec!["pgprox_admin".to_owned()];
        let context = Arc::new(context);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(8192);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        let mut packet = Vec::new();
        pgprox_proto::encode_frontend::startup_message(
            &mut packet,
            pgprox_proto::encode::PROTOCOL_3_0,
            &[("user", "pgprox_admin"), ("database", "pgprox")],
        );
        client.write_all(&packet).await.unwrap();

        assert_eq!(expect(&mut client).await.0, Tag::AUTHENTICATION);
        assert_eq!(expect(&mut client).await.0, Tag::ERROR_RESPONSE);
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_cancel_for_a_query_this_node_is_not_running_is_dropped_silently() {
        // A CancelRequest gets no answer by design, so a client cannot use one
        // to learn whether a key is real.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(4096);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        let mut packet = Vec::new();
        let (process_id, secret) =
            pgprox_proto::backend::key_from_conn_id(ConnId::new(NodeId::new(1), 7));
        pgprox_proto::encode_frontend::cancel_request(&mut packet, process_id, secret);
        client.write_all(&packet).await.unwrap();

        served.await.unwrap().unwrap();
        let mut anything = [0_u8; 1];
        assert_eq!(
            client.read(&mut anything).await.unwrap(),
            0,
            "a cancel request was answered, which tells a prober the key was real"
        );
    }

    #[tokio::test]
    async fn a_cancel_for_a_held_query_reaches_the_server() {
        // The whole point: the key the proxy issued resolves to the key the
        // server issued, on a fresh connection carrying nothing else.
        //
        // `M17.4`: this asserted only that the session finished, which it does
        // whether or not anything was cancelled, so replacing `cancel` with
        // `Ok(())` survived and the test's own name was the thing it did not
        // check. It now runs against the catcher rather than the fake server,
        // because a cancel arrives on its own connection carrying no startup
        // packet and what proves it arrived is the bytes.
        let (addr, caught) = cancel_catcher().await;
        let context = Arc::new(context_for(addr));
        let backend = grant_for(addr).primary;
        context.connector.learn(&backend);

        let conn = context.cancels.issue().unwrap();
        context.cancels.hold(
            conn,
            pgprox_session::cancel::Cancellation {
                server: backend.server.clone(),
                key: backend.pool_key(),
                backend_key: (4242, 99),
            },
        );

        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();
        let (ours, mut client) = tokio::io::duplex(4096);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        let mut packet = Vec::new();
        let (process_id, secret) = pgprox_proto::backend::key_from_conn_id(conn);
        pgprox_proto::encode_frontend::cancel_request(&mut packet, process_id, secret);
        client.write_all(&packet).await.unwrap();

        served.await.unwrap().unwrap();

        let key = tokio::time::timeout(Duration::from_secs(5), caught)
            .await
            .expect("the cancel never reached the server")
            .unwrap();
        assert_eq!(
            key,
            (4242, 99),
            "the cancel carried a key the server never issued"
        );
    }

    /// A server that captures the one `CancelRequest` sent to it.
    ///
    /// Not the fake Postgres above: a cancel arrives on its own connection
    /// carrying no startup packet, so what proves it arrived is the bytes
    /// themselves rather than a session that behaved.
    async fn cancel_catcher() -> (SocketAddr, tokio::sync::oneshot::Receiver<(i32, i32)>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (caught, catch) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut packet = [0_u8; 16];
            if socket.read_exact(&mut packet).await.is_ok() {
                let key = (
                    i32::from_be_bytes(packet[8..12].try_into().unwrap_or([0; 4])),
                    i32::from_be_bytes(packet[12..16].try_into().unwrap_or([0; 4])),
                );
                let _ = caught.send(key);
            }
        });

        (addr, catch)
    }

    #[tokio::test]
    async fn a_cancel_for_another_node_s_connection_is_forwarded_to_it() {
        // A client's cancel arrives on whichever pod its second connection
        // reached, which with three pods is usually the wrong one. Until this
        // it was dropped, so cancelling a query worked one time in three.
        let (upstream, caught) = cancel_catcher().await;
        let owner = Arc::new(context_for(upstream));
        let backend = grant_for(upstream).primary;
        owner.connector.learn(&backend);

        let conn = owner.cancels.issue().unwrap();
        owner.cancels.hold(
            conn,
            pgprox_session::cancel::Cancellation {
                server: backend.server.clone(),
                key: backend.pool_key(),
                backend_key: (4242, 99),
            },
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gossip_at = listener.local_addr().unwrap();
        let cluster = pgprox_cluster::service::GossipCoordinator::new(
            NodeId::new(1),
            pgprox_cluster::coordinator::CoordinatorConfig::default(),
            Arc::new(FakeClock::new()),
        );
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(crate::gossip::serve(
            listener,
            cluster,
            Arc::clone(&owner) as Arc<dyn crate::gossip::CancelSink>,
            async {
                let _ = stopped.await;
            },
        ));

        // The node the cancel lands on owns no such connection and knows only
        // where node 1 is.
        let mut elsewhere = context_for(upstream);
        elsewhere.node = NodeId::new(2);
        elsewhere.cancels = Arc::new(Registry::new(NodeId::new(2), Box::new(Fixed)));
        elsewhere.peers = pgprox_core::cluster::StaticPeers::new(std::collections::BTreeMap::from(
            [(NodeId::new(1), gossip_at.to_string())],
        ));
        elsewhere.deliver(conn).await;

        let key = tokio::time::timeout(Duration::from_secs(5), caught)
            .await
            .expect("the cancel never reached the node that owned the connection")
            .unwrap();
        assert_eq!(
            key,
            (4242, 99),
            "the forwarded cancel carried the wrong server key"
        );

        stop.send(()).unwrap();
        let _ = serving.await;
    }

    #[tokio::test]
    async fn a_forwarded_cancel_is_not_forwarded_again() {
        // Two nodes with stale peer tables would otherwise bounce one between
        // them for as long as both were up.
        let (upstream, _caught) = cancel_catcher().await;
        let mut context = context_for(upstream);
        context.node = NodeId::new(2);
        context.cancels = Arc::new(Registry::new(NodeId::new(2), Box::new(Fixed)));
        // A peer address that would answer, so the assertion is about the rule
        // rather than about the address being missing.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        context.peers =
            pgprox_core::cluster::StaticPeers::new(std::collections::BTreeMap::from([(
                NodeId::new(1),
                listener.local_addr().unwrap().to_string(),
            )]));

        crate::gossip::CancelSink::cancel(&context, ConnId::new(NodeId::new(1), 7)).await;

        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "a forwarded cancel was forwarded on"
        );
    }

    #[tokio::test]
    async fn a_full_node_refuses_the_next_client_and_keeps_serving_the_others() {
        // Refusal must not be contagious: the clients already connected are
        // mid-transaction and have done nothing wrong.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let gate = Arc::new(Gate::new(1));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = listener.local_addr().unwrap();

        tokio::spawn(accept_loop(
            listener,
            Arc::clone(&context),
            Arc::clone(&gate),
        ));

        let mut first = tokio::net::TcpStream::connect(proxy).await.unwrap();
        first
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut first).await;
        }

        let mut second = tokio::net::TcpStream::connect(proxy).await.unwrap();
        second
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        let (tag, body) = expect(&mut second).await;

        assert_eq!(tag, Tag::ERROR_RESPONSE);
        assert!(String::from_utf8_lossy(&body).contains("53300"));

        // The first client is still being served.
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        first.write_all(&query).await.unwrap();
        let answer = expect_answer(&mut first).await;
        assert_eq!(
            answer.first().map(|frame| frame.0),
            Some(Tag::ROW_DESCRIPTION),
            "a query with rows was answered without a description"
        );
        assert_eq!(answer[answer.len() - 2].0, Tag::COMMAND_COMPLETE);
    }

    #[test]
    fn a_static_session_is_told_it_reached_the_proxy_and_not_a_database() {
        // `M17.4`: all four mutants of this list survived, so it could have
        // answered a single empty pair, or `xyzzy`, to every admin session.
        // The version is what a driver reads before deciding which syntax to
        // use, and the encodings are what it decodes bytes with, so a wrong
        // answer here is a client that mis-parses everything that follows.
        // Named `(pgprox)` on purpose: this session has no upstream, and a
        // version copied from one would name a server it cannot reach.
        assert_eq!(
            proxy_parameters(),
            vec![
                ("server_version".to_owned(), "17.0 (pgprox)".to_owned()),
                ("server_encoding".to_owned(), "UTF8".to_owned()),
                ("client_encoding".to_owned(), "UTF8".to_owned()),
                ("DateStyle".to_owned(), "ISO, MDY".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn a_context_prints_which_node_it_is_and_no_credential() {
        // `M17.4`: this `Debug` could return an empty string, because nothing
        // read it. It holds a resolver, and a resolver holds tokens, so both
        // halves matter: it must say enough to identify the node in a panic
        // and it must not say what the node authenticated with.
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let rendered = format!("{:?}", context_for(addr));

        assert!(
            rendered.contains("Context") && rendered.contains("NodeId"),
            "the debug output names neither the type nor the node: {rendered}"
        );
        assert!(!rendered.to_lowercase().contains("token"), "{rendered}");
        assert!(!rendered.to_lowercase().contains("good."), "{rendered}");
    }

    #[tokio::test]
    async fn an_answer_the_server_failed_is_not_stored_however_much_of_it_arrived() {
        // `M17.4`: `||` for `&&` here stores a recording that carries both a
        // failure and frames, which is exactly the shape a partial answer has
        // when the server raised an error partway. Replaying it later serves a
        // truncated result nobody ever received, with no error attached, and
        // the cache keeps doing so until the TTL runs out.
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let (context, cache) = context_with_cache(addr);
        let mut pumping = Pumping {
            swallow: 0,
            owed: pgprox_session::flush::Outstanding::new(),
            recording: None,
            failed: false,
            aborted: false,
        };

        // Failed, and with bytes already recorded.
        let mut failed = recording();
        failed.failed = true;
        failed.frames = vec![b'D', 0, 0, 0, 4];
        pumping.recording = Some(Box::new(failed));
        store_answer(&context, &mut pumping);
        assert_eq!(cache.len(), 0, "a failed answer reached the cache");

        // An answer that carries nothing is not an answer either, whatever it
        // says about failing.
        pumping.recording = Some(Box::new(recording()));
        store_answer(&context, &mut pumping);
        assert_eq!(cache.len(), 0, "an empty answer reached the cache");

        // And the one that is fit to store is stored, so the two assertions
        // above are about the condition rather than about a path that never
        // stores anything.
        let mut good = recording();
        good.frames = vec![b'D', 0, 0, 0, 4];
        pumping.recording = Some(Box::new(good));
        store_answer(&context, &mut pumping);
        assert_eq!(cache.len(), 1, "a complete answer was not stored");

        // Taken whatever happens, so nothing is left for the next statement.
        assert!(pumping.recording.is_none());
    }

    /// A frame with this tag and body.
    fn frame_of(tag: Tag, body: &[u8]) -> Vec<u8> {
        let mut frame = vec![tag.get()];
        frame.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_be_bytes());
        frame.extend_from_slice(body);
        frame
    }

    /// `forward_run`'s fixture: a run of verbatim frames, the inspected
    /// completion after it, and both behind the frame `wire_holding` reads.
    fn verbatim_run() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let run: Vec<u8> = [
            frame_of(Tag::BIND_COMPLETE, b""),
            frame_of(Tag::ROW_DESCRIPTION, b"\0\x01a\0"),
            frame_of(Tag::DATA_ROW, b"\0\x01\0\0\0\x011"),
        ]
        .concat();
        let complete = frame_of(Tag::COMMAND_COMPLETE, b"SELECT 1\0");
        // The first frame's header is what `wire_holding` reads to fill.
        let held = [frame_of(Tag::NO_DATA, b""), run.clone(), complete.clone()].concat();
        (run, complete, held)
    }

    /// A pump state with nothing owed, swallowed or recorded.
    fn idle_pumping() -> Pumping {
        Pumping {
            swallow: 0,
            owed: pgprox_session::flush::Outstanding::new(),
            recording: None,
            failed: false,
            aborted: false,
        }
    }

    /// `forward_run` with session and connection parameters nobody reads
    /// back, for the tests that are about the run rather than the reports.
    fn run_ahead(
        to: &mut Wire<tokio::io::DuplexStream>,
        from: &mut Wire<tokio::io::DuplexStream>,
        relay: &mut Relay,
        context: &Context,
        pumping: &mut Pumping,
        flushing: bool,
    ) -> Option<bool> {
        let conn = ConnId::new(NodeId::new(1), 7);
        let mut params = pgprox_pool::params::SessionParams::new();
        let mut theirs = pgprox_pool::params::SessionParams::new();
        forward_run(
            to,
            from,
            relay,
            context,
            conn,
            pumping,
            &mut params,
            &mut theirs,
            flushing,
        )
    }

    #[tokio::test]
    async fn a_run_of_verbatim_frames_moves_in_one_copy_and_stops_where_the_pump_must_look() {
        // `M107.9`. What `forward_run` takes has to be exactly what the pump
        // would have forwarded, byte for byte and in order. `M110.1`: the
        // `CommandComplete` after the verbatim frames joins the run, and an
        // answer that does not end there leaves the pump reading.
        let context = context_for("127.0.0.1:1".parse().unwrap());
        let (run, complete, held) = verbatim_run();
        let (sink, _far) = tokio::io::duplex(1024);

        let (mut from, _peer) = wire_holding(&held).await;
        let mut to = Wire::new(sink, test_slab());
        let mut owed = idle_pumping();
        let mut relay = Relay::new();
        assert_eq!(
            run_ahead(&mut to, &mut from, &mut relay, &context, &mut owed, false),
            None,
            "an answer with no ReadyForQuery yet was taken as ended"
        );
        assert_eq!(
            to.queued(),
            run.len() + complete.len(),
            "the run is not exactly what was queued"
        );
        assert!(
            from.peek_buffered().is_empty(),
            "the run left a frame behind"
        );
    }

    #[tokio::test]
    async fn a_ready_for_query_ends_the_run_and_the_answer() {
        // `M110.1`. The `ReadyForQuery` the pump used to read on its own path
        // ends the run there, with what that path did: the server is no longer
        // skipping, the frame is counted, and nothing after it is taken.
        let context = context_for("127.0.0.1:1".parse().unwrap());
        let (run, complete, _held) = verbatim_run();
        let ready = frame_of(Tag::READY_FOR_QUERY, b"I");
        // Uninspected, so only the `ReadyForQuery` ending the run keeps it
        // out: it is the next answer's.
        let after = frame_of(Tag::DATA_ROW, b"\0\x01\0\0\0\x011");
        let held = [
            frame_of(Tag::NO_DATA, b""),
            run.clone(),
            complete.clone(),
            ready.clone(),
            after.clone(),
        ]
        .concat();
        let (mut from, _peer) = wire_holding(&held).await;
        let (sink, _far) = tokio::io::duplex(1024);
        let mut to = Wire::new(sink, test_slab());
        let mut pumping = idle_pumping();
        pumping.aborted = true;
        // Owed a `ParseComplete` the fixture never sends: only the
        // `ReadyForQuery` clears it.
        pumping
            .owed
            .sent(&pgprox_proto::frontend::FrontendMessage::Parse {
                statement: "",
                sql: "",
                param_types: &[],
            });
        assert!(!pumping.owed.settled());
        let mut relay = Relay::new();
        relay.acquired(pgprox_core::route::RouteTarget::Primary);

        // An idle `ReadyForQuery` on a held connection releases it.
        assert_eq!(
            run_ahead(
                &mut to,
                &mut from,
                &mut relay,
                &context,
                &mut pumping,
                false
            ),
            Some(true)
        );
        assert!(!pumping.aborted, "a ReadyForQuery left the pump skipping");
        assert!(pumping.owed.settled(), "the ReadyForQuery was not counted");
        assert_eq!(to.queued(), run.len() + complete.len() + ready.len());
        assert_eq!(
            from.peek_buffered(),
            &after[..],
            "the run went past the ReadyForQuery"
        );
    }

    #[tokio::test]
    async fn a_completion_in_the_run_is_read_as_the_pump_reads_it() {
        // `M110.1`. A `ROLLBACK` may have undone a `SET`, so its completion
        // marks the exchange failed whichever path it took, and an error still
        // stops the run for the pump to read.
        let context = context_for("127.0.0.1:1".parse().unwrap());
        let rollback = frame_of(Tag::COMMAND_COMPLETE, b"ROLLBACK\0");
        let error = frame_of(Tag::ERROR_RESPONSE, b"SERROR\0\0");
        let held = [frame_of(Tag::NO_DATA, b""), rollback.clone(), error.clone()].concat();
        let (mut from, _peer) = wire_holding(&held).await;
        let (sink, _far) = tokio::io::duplex(1024);
        let mut to = Wire::new(sink, test_slab());
        let mut pumping = idle_pumping();
        let mut relay = Relay::new();

        assert_eq!(
            run_ahead(
                &mut to,
                &mut from,
                &mut relay,
                &context,
                &mut pumping,
                false
            ),
            None
        );
        assert!(pumping.failed, "a ROLLBACK in the run was not noted");
        assert!(!pumping.aborted, "the error was read by the run");
        assert_eq!(to.queued(), rollback.len());
        assert_eq!(from.peek_buffered(), &error[..]);

        // A completion the codec refuses, no terminator in its tag, is left
        // for the pump too, which forwards it as it arrived.
        let broken = frame_of(Tag::COMMAND_COMPLETE, b"SELECT 1");
        let held = [frame_of(Tag::NO_DATA, b""), broken.clone()].concat();
        let (mut from, _peer) = wire_holding(&held).await;
        let (sink, _far) = tokio::io::duplex(1024);
        let mut to = Wire::new(sink, test_slab());
        assert_eq!(
            run_ahead(
                &mut to,
                &mut from,
                &mut relay,
                &context,
                &mut idle_pumping(),
                false
            ),
            None
        );
        assert_eq!(to.queued(), 0, "an undecodable completion joined the run");
        assert_eq!(from.peek_buffered(), &broken[..]);
    }

    #[tokio::test]
    async fn a_verbatim_run_stops_before_what_the_pump_must_handle_itself() {
        // `M107.9`, continued: every condition that ends a run early.
        let context = context_for("127.0.0.1:1".parse().unwrap());
        let (run, complete, held) = verbatim_run();
        let mut relay = Relay::new();

        // A completion this proxy is owed stops the run before it.
        let parsed = [
            frame_of(Tag::NO_DATA, b""),
            frame_of(Tag::PARSE_COMPLETE, b""),
            run.clone(),
        ]
        .concat();
        let (mut from, _peer) = wire_holding(&parsed).await;
        let (sink, _far) = tokio::io::duplex(1024);
        let mut to = Wire::new(sink, test_slab());
        let mut swallowing = idle_pumping();
        swallowing.swallow = 1;
        assert_eq!(
            run_ahead(
                &mut to,
                &mut from,
                &mut relay,
                &context,
                &mut swallowing,
                false
            ),
            None
        );
        assert_eq!(to.queued(), 0, "a swallowed completion was forwarded");
        assert_eq!(
            swallowing.swallow, 1,
            "the run consumed what the pump swallows"
        );

        // So does an open recording, and a frame not all here.
        let mut recording_pump = idle_pumping();
        recording_pump.recording = Some(Box::new(recording()));
        let (mut from, _peer) = wire_holding(&held).await;
        assert_eq!(
            run_ahead(
                &mut to,
                &mut from,
                &mut relay,
                &context,
                &mut recording_pump,
                false
            ),
            None
        );
        assert_eq!(to.queued(), 0, "a recorded answer skipped the recording");
        let (mut from, _peer) = wire_holding(&held[..held.len() - 3]).await;
        assert_eq!(
            run_ahead(
                &mut to,
                &mut from,
                &mut relay,
                &context,
                &mut idle_pumping(),
                false
            ),
            None
        );
        assert_eq!(to.queued(), run.len(), "a partial frame was forwarded");
        assert_eq!(from.peek_buffered(), &complete[..complete.len() - 3]);

        // A frame that would take the write side past one buffer stops it,
        // and what fits before that frame still goes.
        let (mut from, _peer) = wire_holding(&held).await;
        let (sink, _far) = tokio::io::duplex(1024);
        let mut to = Wire::new(sink, test_slab());
        to.queue(|out| out.resize(STREAM_FLUSH - 8, b'y'));
        assert_eq!(
            run_ahead(
                &mut to,
                &mut from,
                &mut relay,
                &context,
                &mut idle_pumping(),
                false
            ),
            None
        );
        assert_eq!(to.queued(), STREAM_FLUSH - 3, "the run ignored the bound");

        // A `Flush` with nothing outstanding is answered by the first frame.
        let (mut from, _peer) = wire_holding(&held).await;
        let (sink, _far) = tokio::io::duplex(1024);
        let mut to = Wire::new(sink, test_slab());
        assert_eq!(
            run_ahead(
                &mut to,
                &mut from,
                &mut relay,
                &context,
                &mut idle_pumping(),
                true
            ),
            Some(false)
        );
        assert_eq!(to.queued(), 5, "a settled flush kept forwarding");
    }

    #[test]
    fn a_completion_the_proxy_asked_for_is_swallowed_exactly_once_each() {
        // `M17.4`. Five mutants lived in the two copies of this rule, and each
        // desynchronises a session past recovery. The count is what the proxy
        // is owed: it sent a `Parse` and a `Close` the client never sent, so
        // it must eat exactly that many completions and no more.
        let mut pumping = Pumping {
            swallow: 2,
            owed: pgprox_session::flush::Outstanding::new(),
            recording: None,
            failed: false,
            aborted: false,
        };

        assert!(pumping.swallow_one(Tag::PARSE_COMPLETE));
        assert_eq!(pumping.swallow, 1, "the count did not come down by one");
        assert!(pumping.swallow_one(Tag::CLOSE_COMPLETE));
        assert_eq!(pumping.swallow, 0);

        // The third is the client's own, and swallowing it would leave the
        // client reading every answer after it one frame out of step.
        assert!(
            !pumping.swallow_one(Tag::PARSE_COMPLETE),
            "a completion the client asked for was eaten"
        );
        assert_eq!(pumping.swallow, 0, "the count went below zero");

        // And nothing else is ever swallowed, however much is owed.
        let mut owing = Pumping {
            swallow: 5,
            owed: pgprox_session::flush::Outstanding::new(),
            recording: None,
            failed: false,
            aborted: false,
        };
        for tag in [Tag::ROW_DESCRIPTION, Tag::DATA_ROW, Tag::COMMAND_COMPLETE] {
            assert!(!owing.swallow_one(tag), "{tag:?} was swallowed");
        }
        assert_eq!(owing.swallow, 5, "an unrelated frame moved the count");
    }

    #[test]
    fn a_describe_of_a_statement_is_renamed_and_one_of_a_portal_is_not() {
        // `M17.4`: the `describes_statement` guard could be forced `false`,
        // which sends the client's own name upstream for a statement this
        // proxy prepared under a global one. The server answers "prepared
        // statement does not exist" on a connection the proxy thought was
        // warm, which is the failure `M15.3` and `M16.7` were both about.
        //
        // The two bodies differ in one byte: `S` names a statement, `P` names
        // a portal. A portal is the client's own name for a result set and
        // this proxy does not rename it, so forcing the guard `true` is the
        // opposite failure and equally silent.
        use pgprox_proto::frontend::FrontendMessage as Message;

        let mut session = pgprox_session::resume::SessionMemory::default();
        let global = session
            .statements
            .parse("s1", "SELECT $1", &[])
            .as_str()
            .to_owned();
        assert_ne!(global, "s1", "the global name is the client's own");

        let describe_statement = Message::Describe {
            name: "s1",
            target: pgprox_proto::frontend::Target::Statement,
        };
        let mapped = map_statement_name(&describe_statement, b"Ss1\0", &mut session)
            .expect("a statement this session prepared was not mapped");
        assert_eq!(
            mapped,
            [b"S".as_slice(), global.as_bytes(), b"\0"].concat(),
            "the client's own name went upstream"
        );

        // And travelling as it arrived means not copied. `M104.2`.
        assert!(
            matches!(
                map_statement_name(&Message::Sync, b"", &mut session),
                Some(Cow::Borrowed(_))
            ),
            "a frame nothing renames was copied"
        );

        // A portal of the same name travels as it arrived.
        let describe_portal = Message::Describe {
            name: "s1",
            target: pgprox_proto::frontend::Target::Portal,
        };
        assert_eq!(
            map_statement_name(&describe_portal, b"Ps1\0", &mut session),
            Some(Cow::Borrowed(&b"Ps1\0"[..])),
            "a portal was renamed"
        );
    }

    #[tokio::test]
    async fn a_bind_larger_than_the_inspect_prefix_announces_its_whole_length() {
        // `M17.4`. `send_upstream` builds the forwarded header from the part
        // that is here plus the part still on the client's socket, and `+`
        // could become `-` with nothing to notice: every test's `Bind` was
        // small enough to arrive whole, so the tail was always zero and the
        // two spellings agreed.
        //
        // With a tail they do not. A header short by twice the tail makes the
        // server read a truncated body and then take the next header from
        // inside the bytes it did not read, which desynchronises the
        // connection for good. `a_rewritten_prefix_and_its_tail_announce_one_length`
        // asserts the same rule against `forward_header` directly; this is the
        // caller that has to get it right, driven end to end.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);
        let context = Arc::new(context);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(256 * 1024);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        // A `Bind` well past the 4 KiB prefix, so `read_client_body` leaves a
        // tail and `send_upstream` has to account for it.
        let mut extended = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut extended, "s1", "SELECT $1");
        let value = vec![b'v'; 40_000];
        pgprox_proto::encode_frontend::bind_with_parameters(
            &mut extended,
            "",
            "s1",
            &[Some(&value)],
        );
        pgprox_proto::encode_frontend::execute(&mut extended, "");
        pgprox_proto::encode_frontend::sync(&mut extended);
        client.write_all(&extended).await.unwrap();

        // The session stays in step: the server answered and the answer came
        // back. Under a short header the fake reads into the next frame and
        // nothing arrives.
        let answered = tokio::time::timeout(Duration::from_secs(5), async {
            expect(&mut client).await;
            expect(&mut client).await;
        })
        .await;
        assert!(
            answered.is_ok(),
            "the connection desynchronised on a bind with a tail"
        );
        assert!(cache.is_empty(), "a streamed Bind was recorded for caching");

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_client_at_the_pool_cap_waits_for_the_deadline_rather_than_being_refused() {
        // `M17.4`: `now + acquire_timeout` could become `now - acquire_timeout`
        // and every test passed, because the pool in a test always had room
        // and `acquire` consults the deadline only when a caller has to wait.
        // A deadline already in the past refuses every waiting client the
        // instant it arrives, which turns "wait up to five seconds for a
        // connection" into "fail immediately whenever the pool is busy". That
        // is the pool's entire contract with a client under load.
        let addr = fake_postgres().await;
        let context = Arc::new(context_for(addr));
        let key = grant_for(addr).primary.pool_key();
        // One connection for the whole node, so the second client must wait.
        context.pool.set_limit(&key, 1);

        let gate = Arc::new(Gate::new(10));

        // The first client opens a transaction and keeps it open, so the
        // connection is not released at a statement boundary.
        let (first_io, mut first) = tokio::io::duplex(64 * 1024);
        let held = Arc::clone(&context);
        let holding = gate.admit().unwrap();
        let one = tokio::spawn(async move { session(first_io, held.as_ref(), holding).await });
        first
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut first).await;
        }
        let mut begin = Vec::new();
        pgprox_proto::encode_frontend::query(&mut begin, "BEGIN");
        first.write_all(&begin).await.unwrap();
        expect_answer(&mut first).await;

        // The second finds the pool full.
        let (second_io, mut second) = tokio::io::duplex(64 * 1024);
        let also = Arc::clone(&context);
        let waiting = gate.admit().unwrap();
        let two = tokio::spawn(async move { session(second_io, also.as_ref(), waiting).await });
        second
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut second).await;
        }
        let mut query = Vec::new();
        pgprox_proto::encode_frontend::query(&mut query, "SELECT 1");
        second.write_all(&query).await.unwrap();

        // One-sided on purpose. Correct code *cannot* answer here: the only
        // connection is held and the deadline is five seconds away, so
        // nothing arrives however slow the machine is. A deadline in the past
        // answers with a refusal at once, and 300ms is a long time for a
        // duplex to carry an error that has already been written.
        let early = tokio::time::timeout(Duration::from_millis(300), expect(&mut second)).await;
        assert!(
            early.is_err(),
            "a client at the cap was refused instead of waiting: {early:?}"
        );

        // And it is served once the first client lets go, which is what makes
        // the assertion above about the deadline rather than about a hang.
        let mut commit = Vec::new();
        pgprox_proto::encode_frontend::query(&mut commit, "COMMIT");
        first.write_all(&commit).await.unwrap();
        expect_answer(&mut first).await;

        let answer = tokio::time::timeout(Duration::from_secs(5), expect_answer(&mut second))
            .await
            .expect("the waiting client was never served");
        assert_eq!(
            answer.first().map(|frame| frame.0),
            Some(Tag::ROW_DESCRIPTION),
            "the waiting client got something other than its answer"
        );

        drop(first);
        drop(second);
        let _ = one.await;
        let _ = two.await;
    }

    #[tokio::test]
    async fn a_volatile_statement_in_the_extended_protocol_is_never_held() {
        // `M17.4`: `may_begin`'s `&&` could become `||`, and the simple-query
        // test that covers the same rule cannot see it. `facts_for` returns
        // nothing at all for a `Query`, because only a `Parse` carries SQL and
        // only a `Bind` names a statement the session prepared, so
        // `a_statement_the_rule_refuses_is_never_stored` exercises a path
        // where the condition is never reached.
        //
        // With `||`, a session holding no connection begins a sequence for
        // *any* statement, including one the cacheability rule refuses. What
        // gets stored is then a volatile answer that will be served to the
        // next caller as though it were stable, which is the one failure ADR
        // 0022's entry condition exists to prevent.
        let addr = fake_postgres().await;
        let (context, cache) = context_with_cache(addr);
        let context = Arc::new(context);
        let gate = Arc::new(Gate::new(10));
        let admitted = gate.admit().unwrap();

        let (ours, mut client) = tokio::io::duplex(64 * 1024);
        let held = Arc::clone(&context);
        let served = tokio::spawn(async move { session(ours, held.as_ref(), admitted).await });

        client
            .write_all(&startup_and_password("good.token"))
            .await
            .unwrap();
        for _ in 0..5 {
            expect(&mut client).await;
        }

        let mut extended = Vec::new();
        pgprox_proto::encode_frontend::parse(&mut extended, "s1", "SELECT random()");
        pgprox_proto::encode_frontend::bind(&mut extended, "", "s1");
        pgprox_proto::encode_frontend::execute(&mut extended, "");
        pgprox_proto::encode_frontend::sync(&mut extended);
        client.write_all(&extended).await.unwrap();

        // Drained rather than counted: what the fake answers with is not the
        // point, only that the exchange completed before the cache is read.
        let drained = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if expect(&mut client).await.0 == Tag::READY_FOR_QUERY {
                    return;
                }
            }
        })
        .await;
        assert!(drained.is_ok(), "the extended sequence never finished");

        assert_eq!(
            cache.len(),
            0,
            "a volatile statement was held and stored through the extended protocol"
        );

        drop(client);
        let _ = served.await;
    }

    #[tokio::test]
    async fn a_peer_asking_this_node_for_its_clients_gets_them() {
        // `M17.4`, and a correction: the baseline entry accepting the *trait
        // default* for `CancelSink::clients` claimed this override "is a
        // separate mutant and is caught". It was not. Returning an empty list
        // here makes `SHOW CLIENTS` at cluster scope report every peer's
        // sessions and none of this node's, which reads as a node serving
        // nobody while it serves thousands.
        use crate::gossip::CancelSink as _;

        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let context = context_for(addr);
        assert!(
            context.clients().is_empty(),
            "a node serving nobody listed somebody"
        );

        let now = context.clock.now();
        let _held = context.sessions.register(
            ConnId::new(NodeId::new(1), 1),
            pgprox_core::ids::TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let _also = context.sessions.register(
            ConnId::new(NodeId::new(1), 2),
            pgprox_core::ids::TenantId::new("globex"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let listed = context.clients();
        assert_eq!(listed.len(), 2, "a peer was told this node serves nobody");
        assert!(
            listed
                .iter()
                .any(|view| view.tenant == pgprox_core::ids::TenantId::new("acme"))
        );
    }

    #[tokio::test]
    async fn a_cancel_for_a_node_added_after_startup_is_forwarded_to_it() {
        // `M19.3`. The seam's whole point, asked of the consumer that would
        // have been silently wrong: a cancel arrives on whichever pod the
        // client's second connection reached, so a node holding a table taken
        // at startup drops cancels for every node that joined after it did, and
        // cancelling a query works one time in N. That is the defect `M6.30`
        // fixed once already, and a stale table would have brought it back
        // without touching the routing.
        let (upstream, _caught) = cancel_catcher().await;
        let mut context = context_for(upstream);
        context.node = NodeId::new(2);
        context.cancels = Arc::new(Registry::new(NodeId::new(2), Box::new(Fixed)));

        // Built knowing about nobody, which is what a node that started first
        // sees.
        let source = pgprox_core::cluster::FakePeerSource::new(std::collections::BTreeMap::new());
        context.peers = source.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_at = listener.local_addr().unwrap();
        let (caught, catch) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let mut lines = BufReader::new(socket).lines();
            if let Ok(Some(line)) = lines.next_line().await {
                let _ = caught.send(line);
            }
        });

        // Node 1 joins. Nothing is rebuilt and nothing is restarted.
        source.publish(std::collections::BTreeMap::from([(
            NodeId::new(1),
            peer_at.to_string(),
        )]));

        context
            .deliver(ConnId::new(NodeId::new(1), 0x00AB_CDEF))
            .await;

        let line = tokio::time::timeout(Duration::from_secs(5), catch)
            .await
            .expect("the cancel was not forwarded to a node that joined after startup")
            .unwrap();
        assert!(
            line.contains(r#""kind":"cancel""#),
            "the peer got something other than a cancel: {line}"
        );
    }
}
