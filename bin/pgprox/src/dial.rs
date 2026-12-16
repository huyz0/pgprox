//! Opening the sockets everything else is written against.
//!
//! `pgprox-session` describes what it needs from an upstream: a stream, and
//! somebody to do SCRAM arithmetic. Both are traits there because that crate
//! may not depend on `pgprox-tls` or on `pgprox-auth`. This is where they are
//! filled in, which is the whole reason a composition root exists.
//!
//! # TLS to the backend is not optional by omission
//!
//! A `Backend` says whether it wants TLS, and there is deliberately no "verify
//! nothing" mode. A backend that asks for `Verified` and cannot get a verified
//! connection is refused rather than downgraded, because a proxy that quietly
//! fell back to plaintext would move a tenant's credentials onto the wire in
//! the clear and report nothing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use pgprox_auth::scram;
use pgprox_cluster::service::GossipCoordinator;
use pgprox_core::auth::{Backend, TlsMode};
use pgprox_core::config::Config;
use pgprox_core::ids::ServerId;
use pgprox_core::pool::PoolError;
use pgprox_core::secret::SecretString;
use pgprox_session::connect::Upstreamed;
use pgprox_session::connect::{Upstream, UpstreamScram};
use tokio::net::{TcpStream, UnixStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

/// A stream to a backend, encrypted or not.
///
/// An enum rather than a boxed trait object: there are two cases, they are
/// known at compile time, and the relay loop is a declared hot path where a
/// virtual call per read would be paid on every byte.
#[derive(Debug)]
pub enum Stream {
    /// Plaintext, for a backend inside a trusted boundary.
    Plain(TcpStream, Severable),
    /// TLS, with the certificate verified against the configured roots.
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>, Severable),
    /// A Unix-domain socket, for a backend on the same host.
    Unix(UnixStream, Severable),
}

impl tokio::io::AsyncRead for Stream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io, _) => std::pin::Pin::new(io).poll_read(cx, buf),
            Self::Tls(io, _) => std::pin::Pin::new(io.as_mut()).poll_read(cx, buf),
            Self::Unix(io, _) => std::pin::Pin::new(io).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for Stream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(io, _) => std::pin::Pin::new(io).poll_write(cx, buf),
            Self::Tls(io, _) => std::pin::Pin::new(io.as_mut()).poll_write(cx, buf),
            Self::Unix(io, _) => std::pin::Pin::new(io).poll_write(cx, buf),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Plain(io, _) => io.is_write_vectored(),
            Self::Tls(io, _) => io.is_write_vectored(),
            Self::Unix(io, _) => io.is_write_vectored(),
        }
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffers: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(io, _) => std::pin::Pin::new(io).poll_write_vectored(cx, buffers),
            Self::Tls(io, _) => std::pin::Pin::new(io.as_mut()).poll_write_vectored(cx, buffers),
            Self::Unix(io, _) => std::pin::Pin::new(io).poll_write_vectored(cx, buffers),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io, _) => std::pin::Pin::new(io).poll_flush(cx),
            Self::Tls(io, _) => std::pin::Pin::new(io.as_mut()).poll_flush(cx),
            Self::Unix(io, _) => std::pin::Pin::new(io).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io, _) => std::pin::Pin::new(io).poll_shutdown(cx),
            Self::Tls(io, _) => std::pin::Pin::new(io.as_mut()).poll_shutdown(cx),
            Self::Unix(io, _) => std::pin::Pin::new(io).poll_shutdown(cx),
        }
    }
}

/// Dials backends over TCP, with TLS where the backend asks for it, or over a
/// Unix-domain socket when the backend's host is a socket directory.
///
/// The name stayed when Unix sockets arrived in `M105.0`: TCP is still the
/// case nearly every deployment has, and a rename would touch every place that
/// builds one for no change in behaviour.
///
/// # A socket directory is the operator's to allow, not the sidecar's
///
/// Only directories passed to [`TcpUpstream::with_socket_dirs`] (the
/// `--upstream-socket-dir` flag) are dialled. Two reasons, both from review of
/// `M105.0`. A socket path names a different machine on every node, so a grant
/// naming one is only right on nodes that have that Postgres beside them, and
/// only the operator knows which those are. And Postgres commonly
/// authenticates `local` connections by `peer` or `trust`, which checks this
/// process's operating-system user instead of the password the sidecar
/// returned, so a sidecar answer alone must not be able to reach one.
///
/// `Clone` because a node has one TLS configuration and several things that
/// dial with it: the pool's connector and one replica prober per replica set.
/// The configuration itself is shared rather than copied.
#[derive(Debug, Clone)]
pub struct TcpUpstream {
    tls: Arc<ClientConfig>,
    socket_dirs: Arc<[PathBuf]>,
    severance: Severance,
    admission: Option<Arc<Admission>>,
    /// Derived SCRAM keys, shared by every clone of this dialer. `M141.0`.
    scram_keys: Option<Arc<scram::KeyCache>>,
    /// What a server found by address must prove over TLS, by server and
    /// then by the primary whose discovery claimed it, shared by every clone.
    /// ADR 0043.
    identities: Arc<std::sync::RwLock<Identities>>,
    /// The roots verified connections trust, for building the configuration
    /// a [`TlsIdentity::UnderDomain`] server is verified with.
    roots: Option<Arc<tokio_rustls::rustls::RootCertStore>>,
}

/// Per server, what each claiming primary says it must prove.
type Identities = HashMap<ServerId, HashMap<ServerId, TlsIdentity>>;

/// What a server dialled by address proves over TLS, in place of the address
/// it was dialled at. ADR 0043.
#[derive(Clone, Debug)]
pub enum TlsIdentity {
    /// A certificate valid for this name: the primary's, for a cluster that
    /// shares one certificate.
    Named(Arc<str>),
    /// A certificate valid for some name in this domain, verified with this
    /// configuration.
    UnderDomain(Arc<ClientConfig>),
}

impl TcpUpstream {
    /// A dialer using this client configuration for verified connections, and
    /// dialling no Unix-domain socket.
    #[must_use]
    pub fn new(tls: Arc<ClientConfig>) -> Self {
        Self {
            tls,
            socket_dirs: Arc::from([]),
            severance: Severance::default(),
            admission: None,
            scram_keys: scram::KeyCache::new().map(Arc::new),
            identities: Arc::default(),
            roots: None,
        }
    }

    /// Keeps the roots `tls` was built from, so a configuration for a domain
    /// can be built from the same ones. ADR 0043.
    #[must_use]
    pub fn with_roots(self, roots: tokio_rustls::rustls::RootCertStore) -> Self {
        Self {
            roots: Some(Arc::new(roots)),
            ..self
        }
    }

    /// A configuration that accepts any certificate under `domain` signed by
    /// this dialer's roots, or [`None`] without roots or for a domain that
    /// names everything. ADR 0043.
    #[must_use]
    pub fn domain_config(&self, domain: &str) -> Option<Arc<ClientConfig>> {
        let roots = self.roots.as_deref()?.clone();
        pgprox_tls::client_config_for_domain(roots, domain).ok()
    }

    /// Verifies `server` as `identity` rather than by its own address, from
    /// its next dial on, as `primary`'s discovery claims it. ADR 0043.
    ///
    /// Claims are kept per primary. An address two primaries claim at once
    /// (a pod address one cluster still lists after another took it) is
    /// verified by its own address, which no certificate names, so it fails
    /// closed rather than passing as whichever cluster wrote last.
    pub fn verify_as(&self, server: ServerId, primary: ServerId, identity: TlsIdentity) {
        self.identities
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(server)
            .or_default()
            .insert(primary, identity);
    }

    /// Withdraws `primary`'s claim on `server`.
    pub fn forget_identity(&self, server: &ServerId, primary: &ServerId) {
        let mut identities = self
            .identities
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(claims) = identities.get_mut(server) {
            claims.remove(primary);
            if claims.is_empty() {
                identities.remove(server);
            }
        }
    }

    /// What `server` must prove, when exactly one primary claims it.
    pub(crate) fn identity(&self, server: &ServerId) -> Option<TlsIdentity> {
        let identities = self
            .identities
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let claims = identities.get(server)?;
        if claims.len() == 1 {
            claims.values().next().cloned()
        } else {
            None
        }
    }

    pub(crate) fn with_admission(
        self,
        cluster: Arc<GossipCoordinator>,
        config: tokio::sync::watch::Receiver<Arc<Config>>,
    ) -> Self {
        Self {
            admission: Some(Arc::new(Admission {
                cluster,
                config,
                state: Mutex::new(AdmissionState::default()),
            })),
            ..self
        }
    }

    pub(crate) fn without_admission(&self) -> Self {
        Self {
            admission: None,
            ..self.clone()
        }
    }

    pub(crate) fn watch_replica_caps(&self, replicas: &Arc<crate::replicas::ReplicaSets>) {
        if let Some(admission) = &self.admission {
            admission.lock().replicas = Arc::downgrade(replicas);
        }
    }

    /// Refused dials can precede the first pool, especially on cold login.
    /// The quota loop takes at most one observation per endpoint per pass.
    pub(crate) fn take_quota_pressure(&self) -> HashMap<ServerId, u32> {
        self.admission
            .as_ref()
            .map_or_else(HashMap::new, |admission| {
                std::mem::take(&mut admission.lock().pressure)
            })
    }

    fn reserve(&self, server: &ServerId) -> Result<Option<SocketSlot>, PoolError> {
        self.admission
            .as_ref()
            .map(|admission| admission.reserve(server))
            .transpose()
    }

    /// Ends every TCP connection this dialer, or any clone of it, holds to
    /// `server`, and answers how many.
    ///
    /// `M114.1`. For a primary that stopped answering and that the control
    /// plane has replaced: a request already sent to it would otherwise wait
    /// out `USER_TIMEOUT` before its session is told anything, though the
    /// verdict it gets then is the same one it can be given now. Each read
    /// blocked on one of these connections returns end of file at once, which
    /// the relay already turns into what ADR 0034 says the client is told.
    pub fn sever(&self, server: &ServerId) -> usize {
        self.severance.sever(server, u64::MAX)
    }

    /// [`TcpUpstream::sever`], for the connections opened before
    /// [`TcpUpstream::opened`] answered `mark`, and no later one. `M114.3`.
    pub fn sever_opened_before(&self, server: &ServerId, mark: u64) -> usize {
        self.severance.sever(server, mark)
    }

    /// A mark that orders connections by when they were opened: every
    /// connection opened from now on is at or after it.
    #[must_use]
    pub fn opened(&self) -> u64 {
        self.severance
            .table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .next
    }

    /// The same dialer, also allowed to dial Postgres sockets in these
    /// directories.
    ///
    /// Compared after normalising, so `/run/postgresql/` and `/run/postgresql`
    /// are one directory.
    #[must_use]
    pub fn with_socket_dirs(self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            socket_dirs: dirs
                .into_iter()
                .map(|dir| dir.components().collect())
                .collect(),
            ..self
        }
    }
}

#[async_trait::async_trait]
impl Upstream for TcpUpstream {
    type Stream = Stream;

    async fn dial(&self, backend: &Backend) -> Result<Self::Stream, PoolError> {
        let refused = |reason: String| PoolError::ConnectFailed {
            server: backend.server.clone(),
            reason,
        };

        if let Some(path) = unix_socket_path(backend) {
            let allowed = path
                .parent()
                .is_some_and(|dir| self.socket_dirs.iter().any(|ok| ok == dir));
            if !allowed {
                return Err(refused(format!(
                    "{} is not a socket directory this node was started with \
                     --upstream-socket-dir for",
                    backend.server.host()
                )));
            }
            return match backend.tls {
                TlsMode::Disabled => {
                    let slot = self.reserve(&backend.server)?;
                    let socket = UnixStream::connect(&path)
                        .await
                        .map_err(|err| refused(format!("{}: {err}", path.display())))?;
                    let ticket = self.severance.register(&backend.server, None, slot);
                    Ok(Stream::Unix(socket, ticket))
                }
                // Postgres refuses TLS on a Unix-domain socket: it answers `N`
                // to an SSLRequest there. Refusing here says so before dialling
                // rather than after, and never downgrades.
                _ => Err(refused(
                    "TLS was requested for a Unix-domain socket, which Postgres does not offer"
                        .to_owned(),
                )),
            };
        }

        // The server name is checked before the socket is opened. A name TLS
        // cannot verify cannot be verified after connecting either, and
        // dialling first means waiting out a connection attempt to learn
        // something already known.
        let identity = self.identity(&backend.server);
        let tls = match &identity {
            Some(TlsIdentity::UnderDomain(config)) => Arc::clone(config),
            _ => Arc::clone(&self.tls),
        };
        let name = match backend.tls {
            TlsMode::Verified => Some({
                let name = match &identity {
                    Some(TlsIdentity::Named(name)) => name.to_string(),
                    _ => backend.server.host().to_owned(),
                };
                ServerName::try_from(name).map_err(|_| {
                    refused(format!("{} is not a valid server name", backend.server))
                })?
            }),
            TlsMode::Disabled => None,
            // New TLS modes must be recognised before opening a socket.
            _ => {
                return Err(refused(
                    "this proxy does not implement the requested TLS mode".to_owned(),
                ));
            }
        };

        // Bounded, because a host that vanished drops the SYN rather than
        // refusing it, and the kernel's own retries wait about two minutes.
        // `M111.2`, found in review: `TCP_USER_TIMEOUT` is set only once the
        // socket exists, so it does nothing for the connect itself.
        let slot = self.reserve(&backend.server)?;
        let connect = TcpStream::connect((backend.server.host(), backend.server.port()));
        let socket = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| refused(format!("no answer to connect within {CONNECT_TIMEOUT:?}")))?
            .map_err(|err| refused(err.to_string()))?;
        // Postgres is request-response on a latency-sensitive path, so waiting
        // to coalesce a write with one that has not been asked for yet costs
        // every round trip.
        let _ = socket.set_nodelay(true);
        // Best-effort for the same reason: a socket that refuses an option is
        // still a working connection, only a slower one to notice dying.
        let _ = bound_dead_host_wait(&socket);
        let copy = socket2::SockRef::from(&socket).try_clone().ok();
        let severable = self.severance.register(&backend.server, copy, slot);

        let Some(name) = name else {
            return Ok(Stream::Plain(socket, severable));
        };
        let socket = request_tls(socket, &refused).await?;
        let stream = TlsConnector::from(tls)
            .connect(name, socket)
            .await
            .map_err(|err| refused(format!("TLS handshake failed: {err}")))?;
        Ok(Stream::Tls(Box::new(stream), severable))
    }

    fn scram(&self) -> Box<dyn UpstreamScram> {
        Box::new(ClientScram(
            self.scram_keys
                .as_ref()
                .map_or_else(scram::ClientExchange::default, |keys| {
                    scram::ClientExchange::with_cache(Arc::clone(keys))
                }),
        ))
    }
}

/// Shared by all the live dialer's clones. Counts opening connections and
/// retained sockets using the same endpoint key as the quota distribution.
#[derive(Debug)]
struct Admission {
    cluster: Arc<GossipCoordinator>,
    config: tokio::sync::watch::Receiver<Arc<Config>>,
    state: Mutex<AdmissionState>,
}

#[derive(Debug, Default)]
struct AdmissionState {
    replicas: Weak<crate::replicas::ReplicaSets>,
    occupied: HashMap<ServerId, u32>,
    pressure: HashMap<ServerId, u32>,
}

impl Admission {
    fn lock(&self) -> std::sync::MutexGuard<'_, AdmissionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reserve(self: &Arc<Self>, server: &ServerId) -> Result<SocketSlot, PoolError> {
        let config = self.config.borrow();
        let mut state = self.lock();
        let replicas = state.replicas.upgrade();
        let Some(quota) = crate::run::declared_quota(&config, replicas.as_deref(), server) else {
            return Err(PoolError::AtCap {
                server: server.clone(),
                cap: 0,
            });
        };
        let cap = self
            .cluster
            .allowance_for(server, quota)
            .total()
            .min(quota.cap);
        let occupied = state.occupied.get(server).copied().unwrap_or_default();
        if occupied >= cap {
            state.pressure.insert(server.clone(), occupied);
            return Err(PoolError::AtCap {
                server: server.clone(),
                cap,
            });
        }
        *state.occupied.entry(server.clone()).or_default() += 1;
        Ok(SocketSlot {
            admission: Arc::clone(self),
            server: server.clone(),
        })
    }
}

#[derive(Debug)]
struct SocketSlot {
    admission: Arc<Admission>,
    server: ServerId,
}

impl Drop for SocketSlot {
    fn drop(&mut self) {
        let mut state = self.admission.lock();
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            state.occupied.entry(self.server.clone())
        {
            if *entry.get() == 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }
}

/// The socket file a backend names, when its host is a directory.
///
/// The libpq convention: a host that starts with `/` is the directory holding
/// the server's socket, and the port names the file in it, so
/// `/var/run/postgresql:5432` is `/var/run/postgresql/.s.PGSQL.5432`. The
/// sidecar and the configuration name a co-located backend the way every
/// Postgres client already does, and the connection cap still keys on the same
/// `host:port` string.
///
/// The directory is normalised, so a trailing or doubled `/` does not make it
/// a different directory. A host with a `..` in it is not a socket directory
/// at all, and falls through to the TCP dial, which fails on it: a path that
/// climbs out of where it starts is not one an operator meant to allow.
fn unix_socket_path(backend: &Backend) -> Option<PathBuf> {
    use std::path::Component;

    let host = Path::new(backend.server.host());
    if !host.has_root() || host.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    let dir: PathBuf = host.components().collect();
    Some(dir.join(format!(".s.PGSQL.{}", backend.server.port())))
}

/// Asks a Postgres server to start TLS, and refuses every answer but yes.
///
/// # TLS on 5432 is in-band, not a port
///
/// Postgres does not speak TLS from the first byte. A client sends an
/// `SSLRequest`, a bare length and a magic code with no message tag, and the
/// server answers one byte: `S` to proceed with the handshake, `N` to say it
/// has no TLS to offer. Only after `S` is a `ClientHello` legal.
///
/// This proxy sent the `ClientHello` first, so a real server read the TLS
/// record header as a startup packet declaring a 369 MB message and hung up.
/// The mode is the default one, and every deployment fixture in the repository
/// sets `PGPROX_MOCK_TLS=disabled`, so no upstream this code ever met was one
/// that would have said `S`. `M75.0`.
///
/// Direct TLS, the `sslnegotiation=direct` a modern libpq can ask for, is not
/// what this does and would not be a smaller change: the server requires the
/// `postgresql` ALPN protocol for it, and refusing a connection that omits ALPN
/// is precisely how it tells a stray `ClientHello` from a client that meant it.
///
/// # `N` is a refusal, not a fallback
///
/// A server that answers `N` gets no further conversation. Carrying on would
/// send this tenant's backend password over the plaintext socket that was just
/// established, after asking for encryption and being told there is none, which
/// is the silent downgrade this module's own header says must not happen.
async fn request_tls<F>(mut socket: TcpStream, refused: &F) -> Result<TcpStream, PoolError>
where
    F: Fn(String) -> PoolError,
{
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // Encoded by `pgprox-proto`, which owns what this message is, rather than
    // written out here. `bin/pgload` sends the same bytes through the same
    // encoder: two spellings of one wire message is the mistake
    // `pgprox_core::sql` exists to argue against.
    let mut request = Vec::new();
    pgprox_proto::encode_frontend::ssl_request(&mut request);
    socket
        .write_all(&request)
        .await
        .map_err(|err| refused(format!("could not ask for TLS: {err}")))?;

    let mut answer = [0_u8; 1];
    socket
        .read_exact(&mut answer)
        .await
        .map_err(|err| refused(format!("no answer to the TLS request: {err}")))?;

    match answer[0] {
        b'S' => Ok(socket),
        // Both the explicit no and anything else. A server that answered
        // neither has not agreed to anything, and the safe reading of a byte
        // nobody documents is that this is not the protocol we think it is.
        other => Err(refused(format!(
            "this server does not offer TLS: it answered {} to an SSLRequest",
            char::from(other)
        ))),
    }
}

/// The client half of SCRAM, as `pgprox-session`'s trait wants it.
///
/// The exchange itself is `pgprox_auth::ClientExchange` and this is a wrapper
/// over it. The split is a layering one rather than a design one:
/// [`UpstreamScram`] lives in `pgprox-session`, which `pgprox-auth` may not
/// depend on, so the type is shared and the trait implementation is not.
///
/// It was the exchange until `M32.1`, when `bin/pgload` needed the same three
/// messages to reach a pooler that asks for SCRAM. Two implementations of an
/// authentication exchange is a worse version of the mistake
/// `pgprox_core::sql` exists to prevent.
#[derive(Debug, Default)]
pub struct ClientScram(scram::ClientExchange);

impl UpstreamScram for ClientScram {
    fn client_first(&mut self, user: &str) -> String {
        self.0.client_first(user)
    }

    fn client_final(
        &mut self,
        password: &SecretString,
        server_first: &str,
    ) -> Result<String, String> {
        self.0
            .client_final(password, server_first)
            .map_err(|err| err.to_string())
    }

    fn verify(&mut self, server_final: &str) -> Result<(), String> {
        self.0.verify(server_final).map_err(|err| err.to_string())
    }

    fn has_keys_for(&self, password: &SecretString, server_first: &str) -> bool {
        self.0.has_keys_for(password, server_first)
    }
}

/// Says goodbye to connections the pool has finished with, then drops them.
///
/// `M20.4`. The reaper decides which connections go while holding a lock it may
/// not await inside, so it hands the sockets back and this is where they are
/// told. Postgres logs a client that vanishes without a `Terminate`, and this
/// node reaps idle connections after thirty seconds with `min_pool` at zero, on
/// purpose: reaping is the steady state here, so without this every routine
/// close is a line on the database that reads like a crash.
///
/// Sequential rather than concurrent. These are connections nobody is waiting
/// on, and a `Terminate` is five bytes into a socket that is already writable;
/// spawning for them would trade a real cost against a saving nobody would
/// measure.
pub async fn retire(connections: Vec<Box<Upstreamed<Stream>>>) {
    for mut connection in connections {
        connection.goodbye().await;
    }
}

/// Idle time before the first keepalive probe on an upstream socket.
/// How long a TCP connect to an upstream may take before it counts as
/// failed. Generous next to any real round trip, short next to the kernel's
/// SYN retries.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const KEEPALIVE_IDLE: std::time::Duration = std::time::Duration::from_secs(10);
/// Time between keepalive probes once they start.
const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// Unanswered probes before an idle connection is declared dead.
const KEEPALIVE_RETRIES: u32 = 3;

/// How long sent data may go unacknowledged before the kernel declares the
/// connection dead, and the bound on a keepalive run once it starts.
///
/// Not a statement timeout. A query that runs for an hour sends nothing back
/// for an hour, and that is fine: the request was acknowledged long ago, and
/// a live host's kernel answers every keepalive probe meanwhile. What this
/// bounds is a host that is *gone*: without it, a read on a connection whose
/// host vanished without a reset waits for the kernel's retransmission limit,
/// about fifteen minutes on Linux defaults. Thirty seconds is far above any
/// legitimate wait for an acknowledgement on a database link. `M111.2`, ADR
/// 0034; the TLA+ model's liveness check fails without it.
const USER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

// The user timeout also caps a keepalive run, so it must outlast the idle
// wait before the first probe, or an idle connection is killed by the cap
// before keepalive ever looks at it.
const _: () = assert!(USER_TIMEOUT.as_secs() > KEEPALIVE_IDLE.as_secs());

/// The TCP connections a dialer has open, by the server each one reaches,
/// so they can be ended from outside the task that owns them (`M114.1`).
///
/// Each entry is a duplicate of the connection's descriptor, not the
/// connection: `shutdown(2)` acts on the socket, so shutting the duplicate
/// down wakes a read blocked on the original. Keeping a descriptor of its own
/// also means there is no window in which a number this table holds could
/// have been closed and handed to some other socket.
#[derive(Debug, Clone, Default)]
struct Severance {
    table: Arc<Mutex<SeverTable>>,
}

#[derive(Debug, Default)]
struct SeverTable {
    next: u64,
    open: HashMap<u64, OpenSocket>,
}

#[derive(Debug)]
struct OpenSocket {
    server: ServerId,
    // The duplicate drops before the admission slot, so the next dial
    // cannot pass the cap while this descriptor still keeps a socket open.
    copy: Option<socket2::Socket>,
    _slot: Option<SocketSlot>,
}

impl Severance {
    /// Records `socket` as a connection to `server`, until the returned
    /// handle is dropped with the stream it travels in.
    ///
    /// With no duplicate descriptor the connection cannot be severed here,
    /// but it still holds its admission slot until the socket closes.
    fn register(
        &self,
        server: &ServerId,
        copy: Option<socket2::Socket>,
        slot: Option<SocketSlot>,
    ) -> Severable {
        if copy.is_none() && slot.is_none() {
            return Severable { _ticket: None };
        }
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let id = table.next;
        table.next += 1;
        table.open.insert(
            id,
            OpenSocket {
                server: server.clone(),
                copy,
                _slot: slot,
            },
        );
        drop(table);
        Severable {
            _ticket: Some(Ticket {
                table: Arc::clone(&self.table),
                id,
            }),
        }
    }

    fn sever(&self, server: &ServerId, before: u64) -> usize {
        let table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        table
            .open
            .iter()
            .filter(|(id, entry)| **id < before && &entry.server == server)
            .filter_map(|(_, entry)| entry.copy.as_ref())
            // Already shut down, or reset by the peer: either way the
            // connection is over, which is what was asked.
            .filter(|socket| socket.shutdown(std::net::Shutdown::Both).is_ok())
            .count()
    }
}

/// A connection's place in its dialer's `Severance` table, given up when the
/// stream is dropped.
#[derive(Debug)]
pub struct Severable {
    _ticket: Option<Ticket>,
}

#[derive(Debug)]
struct Ticket {
    table: Arc<Mutex<SeverTable>>,
    id: u64,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // The duplicate descriptor closes here, after the stream's own, so
        // the connection is closed once both are.
        self.table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .open
            .remove(&self.id);
    }
}

/// Sets keepalives and, on Linux, `TCP_USER_TIMEOUT`, so a dead upstream is
/// noticed in seconds. Both the pool's connections and the demotion and
/// replica probes dial through here.
fn bound_dead_host_wait(socket: &TcpStream) -> std::io::Result<()> {
    let socket = socket2::SockRef::from(socket);
    socket.set_tcp_keepalive(
        &socket2::TcpKeepalive::new()
            .with_time(KEEPALIVE_IDLE)
            .with_interval(KEEPALIVE_INTERVAL)
            .with_retries(KEEPALIVE_RETRIES),
    )?;
    #[cfg(target_os = "linux")]
    socket.set_tcp_user_timeout(Some(USER_TIMEOUT))?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    // The trait, for the `encode` and `decode` the SCRAM tests below call. It
    // was imported at module level until `M32.1` moved the exchange into
    // `pgprox-auth`, after which nothing outside these tests encodes anything.
    use base64::Engine as _;
    use pgprox_core::ids::ServerId;
    use tokio_rustls::rustls::RootCertStore;

    fn dialer() -> TcpUpstream {
        TcpUpstream::new(pgprox_tls::client_config(RootCertStore::empty()).unwrap())
    }

    /// A dialer allowed to use sockets in `dir`, and a backend host naming it.
    fn socket_dialer(dir: &tempfile::TempDir) -> (TcpUpstream, String) {
        let host = dir.path().to_str().unwrap().to_owned();
        (dialer().with_socket_dirs([dir.path().to_owned()]), host)
    }

    fn backend(tls: TlsMode, server: ServerId) -> Backend {
        Backend {
            zone: None,
            server,
            database: "acme".into(),
            user: "acme_app".into(),
            password: SecretString::new("hunter2"),
            tls,
        }
    }

    #[tokio::test]
    async fn a_plaintext_backend_is_dialled_over_tcp() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let stream = dialer()
            .dial(&backend(
                TlsMode::Disabled,
                ServerId::new("127.0.0.1", addr.port()),
            ))
            .await
            .unwrap();
        assert!(matches!(stream, Stream::Plain(..)));
    }

    fn admit_on(
        dialer: TcpUpstream,
        server: &ServerId,
        cap: u32,
        guaranteed_fraction: f64,
    ) -> (
        TcpUpstream,
        tokio::sync::watch::Sender<Arc<Config>>,
        Arc<GossipCoordinator>,
        Arc<pgprox_core::clock::FakeClock>,
    ) {
        let clock = Arc::new(pgprox_core::clock::FakeClock::new());
        let cluster = GossipCoordinator::new(
            pgprox_core::ids::NodeId::new(1),
            pgprox_cluster::coordinator::CoordinatorConfig {
                fleet_size: 1,
                ..pgprox_cluster::coordinator::CoordinatorConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn pgprox_core::clock::Clock>,
        );
        let mut config = Config::default();
        config.servers.push(pgprox_core::config::ServerConfig {
            server: server.clone(),
            max_connections: cap,
            guaranteed_fraction,
        });
        cluster.set_cap(
            server.clone(),
            pgprox_cluster::coordinator::ServerQuota {
                cap,
                guaranteed_fraction,
            },
        );
        let (publish, current) = tokio::sync::watch::channel(Arc::new(config));
        (
            dialer.with_admission(Arc::clone(&cluster), current),
            publish,
            cluster,
            clock,
        )
    }

    #[tokio::test]
    async fn several_pool_identities_share_the_same_socket_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = ServerId::new("127.0.0.1", listener.local_addr().unwrap().port());
        let (dialer, publish, _, _) = admit_on(dialer(), &server, 2, 1.0);
        let mut openings = tokio::task::JoinSet::new();
        for i in 0..16 {
            let dialer = dialer.clone();
            let mut backend = backend(TlsMode::Disabled, server.clone());
            backend.user = format!("role_{i}").into();
            backend.database = format!("tenant_{i}").into();
            openings.spawn(async move { dialer.dial(&backend).await });
        }
        let mut streams = Vec::new();
        let mut refused = 0;
        while let Some(result) = openings.join_next().await {
            match result.unwrap() {
                Ok(stream) => streams.push(stream),
                Err(PoolError::AtCap { cap: 2, .. }) => refused += 1,
                Err(error) => panic!("{error:?}"),
            }
        }
        assert_eq!((streams.len(), refused), (2, 14));
        let backend = backend(TlsMode::Disabled, server);
        assert!(dialer.without_admission().dial(&backend).await.is_ok());
        drop(streams.pop());
        streams.push(dialer.dial(&backend).await.unwrap());
        let mut config = publish.borrow().as_ref().clone();
        config.servers[0].max_connections = 1;
        publish.send_replace(Arc::new(config));
        drop(streams.pop());
        assert!(matches!(
            dialer.dial(&backend).await,
            Err(PoolError::AtCap { cap: 1, .. })
        ));
        drop(streams);
        assert!(dialer.dial(&backend).await.is_ok());
        publish.send_replace(Arc::new(Config::default()));
        assert!(matches!(
            dialer.dial(&backend).await,
            Err(PoolError::AtCap { cap: 0, .. })
        ));
    }

    #[tokio::test]
    async fn a_cancelled_tls_open_releases_its_server_slot() {
        use tokio::io::AsyncReadExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = ServerId::new("127.0.0.1", listener.local_addr().unwrap().port());
        let (dialer, _, _, _) = admit_on(dialer(), &server, 1, 1.0);
        let tls = backend(TlsMode::Verified, server.clone());
        let plain = backend(TlsMode::Disabled, server);
        let opening = tokio::spawn({
            let dialer = dialer.clone();
            async move { dialer.dial(&tls).await }
        });
        let (mut socket, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
        let mut ssl_request = [0; 8];
        socket.read_exact(&mut ssl_request).await.unwrap();
        assert!(matches!(
            dialer.dial(&plain).await,
            Err(PoolError::AtCap { cap: 1, .. })
        ));
        opening.abort();
        assert!(opening.await.unwrap_err().is_cancelled());
        assert_eq!(socket.read(&mut ssl_request).await.unwrap(), 0);
        assert!(dialer.dial(&plain).await.is_ok());
    }

    #[tokio::test]
    async fn lease_expiry_fences_new_dials_and_preserves_existing_streams() {
        use pgprox_core::cluster::ClusterCoordinator as _;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = ServerId::new("127.0.0.1", listener.local_addr().unwrap().port());
        let (dialer, _, cluster, clock) = admit_on(dialer(), &server, 4, 0.5);
        let config = pgprox_cluster::coordinator::CoordinatorConfig::default();
        cluster.tick();
        clock.advance(config.effective_lease().takeover_wait + Duration::from_secs(1));
        cluster.tick();
        assert_eq!(
            cluster
                .request_quota(&server, 2)
                .await
                .unwrap()
                .nominal_count(),
            2
        );

        let backend = backend(TlsMode::Disabled, server);
        let mut first = dialer.dial(&backend).await.unwrap();
        let (mut remote, _) = listener.accept().await.unwrap();
        let second = dialer.dial(&backend).await.unwrap();
        let borrowed = dialer.dial(&backend).await.unwrap();
        clock.advance(config.lease.ttl + Duration::from_secs(1));
        assert!(matches!(
            dialer.dial(&backend).await,
            Err(PoolError::AtCap { cap: 2, .. })
        ));
        drop(borrowed);
        assert!(matches!(
            dialer.dial(&backend).await,
            Err(PoolError::AtCap { cap: 2, .. })
        ));
        first.write_all(b"alive").await.unwrap();
        let mut actual = [0; 5];
        remote.read_exact(&mut actual).await.unwrap();
        assert_eq!(&actual, b"alive");
        drop(second);
        assert!(dialer.dial(&backend).await.is_ok());
    }

    #[tokio::test]
    async fn a_failed_unix_dial_releases_its_slot_and_a_connected_socket_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let (dialer, host) = socket_dialer(&dir);
        let server = ServerId::new(host, 5432);
        let (dialer, _, _, _) = admit_on(dialer, &server, 1, 1.0);
        let backend = backend(TlsMode::Disabled, server);
        assert!(matches!(
            dialer.dial(&backend).await,
            Err(PoolError::ConnectFailed { .. })
        ));
        let _listener = tokio::net::UnixListener::bind(dir.path().join(".s.PGSQL.5432")).unwrap();
        let stream = dialer.dial(&backend).await.unwrap();
        assert!(matches!(
            dialer.dial(&backend).await,
            Err(PoolError::AtCap { cap: 1, .. })
        ));
        drop(stream);
        assert!(dialer.dial(&backend).await.is_ok());
    }

    #[tokio::test]
    async fn severing_a_server_ends_its_connections_and_no_others() {
        // `M114.1`. A read blocked on a connection to the severed server
        // returns at once; a connection to another server is untouched; and
        // a stream that was dropped is no longer counted.
        use tokio::io::AsyncReadExt as _;

        let mut addrs = Vec::new();
        for _ in 0..2 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            addrs.push(listener.local_addr().unwrap());
            tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((socket, _)) = listener.accept().await {
                    held.push(socket);
                }
            });
        }
        let dialer = dialer();
        let clone = dialer.clone();
        let gone = ServerId::new("127.0.0.1", addrs[0].port());
        let other = ServerId::new("127.0.0.1", addrs[1].port());
        let mut first = dialer
            .dial(&backend(TlsMode::Disabled, gone.clone()))
            .await
            .unwrap();
        let dropped = clone
            .dial(&backend(TlsMode::Disabled, gone.clone()))
            .await
            .unwrap();
        drop(dropped);
        let mut elsewhere = dialer
            .dial(&backend(TlsMode::Disabled, other))
            .await
            .unwrap();

        let reading = tokio::spawn(async move {
            let mut byte = [0_u8; 1];
            first.read(&mut byte).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            clone.sever(&gone),
            1,
            "a clone shares the table, a dropped stream left it"
        );
        let read = tokio::time::timeout(std::time::Duration::from_secs(2), reading)
            .await
            .expect("the blocked read was not woken")
            .unwrap();
        assert!(matches!(read, Ok(0) | Err(_)), "read {read:?}");

        let mut byte = [0_u8; 1];
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                elsewhere.read(&mut byte)
            )
            .await
            .is_err(),
            "a connection to another server was ended"
        );
    }

    #[tokio::test]
    async fn a_dialled_upstream_socket_bounds_how_long_a_dead_host_is_waited_on() {
        // `M111.2`. Read back from the socket the dialer returned, not from
        // the constants, so a dialer that stopped calling the setter fails.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let stream = dialer()
            .dial(&backend(
                TlsMode::Disabled,
                ServerId::new("127.0.0.1", addr.port()),
            ))
            .await
            .unwrap();
        let Stream::Plain(socket, _) = stream else {
            panic!("a plaintext backend was not dialled as plain TCP");
        };
        let socket = socket2::SockRef::from(&socket);
        assert!(socket.keepalive().unwrap(), "keepalive is off");
        assert_eq!(socket.tcp_keepalive_time().unwrap(), KEEPALIVE_IDLE);
        assert_eq!(socket.tcp_keepalive_interval().unwrap(), KEEPALIVE_INTERVAL);
        assert_eq!(socket.tcp_keepalive_retries().unwrap(), KEEPALIVE_RETRIES);
        #[cfg(target_os = "linux")]
        assert_eq!(socket.tcp_user_timeout().unwrap(), Some(USER_TIMEOUT));
        assert!(
            USER_TIMEOUT > KEEPALIVE_IDLE,
            "the user timeout must outlast keepalive idle"
        );
    }

    #[tokio::test]
    async fn a_backend_named_by_a_socket_directory_is_dialled_over_a_unix_socket() {
        // The libpq convention: the host is the directory, the port names the
        // file. A co-located Postgres skips the TCP stack on both ends.
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::UnixListener::bind(dir.path().join(".s.PGSQL.5433")).unwrap();
        let accepted = tokio::spawn(async move { listener.accept().await.is_ok() });

        let (dialer, host) = socket_dialer(&dir);
        let stream = dialer
            .dial(&backend(TlsMode::Disabled, ServerId::new(&host, 5433)))
            .await
            .unwrap();
        assert!(matches!(stream, Stream::Unix(..)));
        assert!(accepted.await.unwrap(), "nothing reached the socket file");
    }

    #[tokio::test]
    async fn a_socket_directory_the_operator_did_not_allow_is_refused_before_dialling() {
        // The sidecar names the backend, but only the operator knows which
        // nodes have that Postgres beside them, and a `local` connection is
        // often authenticated by who this process is rather than by the
        // password the sidecar returned.
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::UnixListener::bind(dir.path().join(".s.PGSQL.5432")).unwrap();
        let host = dir.path().to_str().unwrap();

        let elsewhere = tempfile::tempdir().unwrap();
        for dialer in [
            dialer(),
            dialer().with_socket_dirs([elsewhere.path().to_owned()]),
        ] {
            let err = dialer
                .dial(&backend(TlsMode::Disabled, ServerId::new(host, 5432)))
                .await
                .unwrap_err();
            let PoolError::ConnectFailed { reason, .. } = &err else {
                panic!("not a connect failure: {err:?}")
            };
            assert!(reason.contains("--upstream-socket-dir"), "{reason}");
        }
        let nobody = tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept());
        assert!(
            nobody.await.is_err(),
            "the socket was dialled before refusing"
        );
    }

    #[tokio::test]
    async fn an_allowed_socket_directory_matches_however_its_slashes_are_spelled() {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::UnixListener::bind(dir.path().join(".s.PGSQL.5432")).unwrap();
        tokio::spawn(async move { while listener.accept().await.is_ok() {} });

        let plain = dir.path().to_str().unwrap().to_owned();
        let allowed_with_slash = dialer().with_socket_dirs([PathBuf::from(format!("{plain}/"))]);
        assert!(
            allowed_with_slash
                .dial(&backend(TlsMode::Disabled, ServerId::new(&plain, 5432)))
                .await
                .is_ok()
        );
        let allowed_plain = dialer().with_socket_dirs([dir.path().to_owned()]);
        assert!(
            allowed_plain
                .dial(&backend(
                    TlsMode::Disabled,
                    ServerId::new(format!("{plain}//"), 5432)
                ))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn bytes_travel_through_a_unix_stream_both_ways() {
        // The same four forwarding methods as the TCP test further down, for
        // the third variant: one forwarding to the wrong half is a hang, not
        // an error.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::UnixListener::bind(dir.path().join(".s.PGSQL.5432")).unwrap();
        let echo = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 5];
            socket.read_exact(&mut buf).await.unwrap();
            socket.write_all(&buf).await.unwrap();
            let mut rest = Vec::new();
            socket.read_to_end(&mut rest).await.unwrap();
            (buf, rest)
        });

        let (dialer, host) = socket_dialer(&dir);
        let mut stream = dialer
            .dial(&backend(TlsMode::Disabled, ServerId::new(&host, 5432)))
            .await
            .unwrap();

        stream.write_all(b"hello").await.unwrap();
        stream.flush().await.unwrap();
        let mut echoed = [0_u8; 5];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello");
        stream.shutdown().await.unwrap();

        // The first bytes the server saw were the client's own, so no
        // SSLRequest went ahead of them, and nothing followed the shutdown.
        let (first, rest) = echo.await.unwrap();
        assert_eq!(&first, b"hello");
        assert!(rest.is_empty());
    }

    #[tokio::test]
    async fn a_unix_socket_that_is_not_there_is_a_connect_failure_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (dialer, host) = socket_dialer(&dir);
        let err = dialer
            .dial(&backend(TlsMode::Disabled, ServerId::new(&host, 5432)))
            .await
            .unwrap_err();
        let PoolError::ConnectFailed { reason, .. } = &err else {
            panic!("not a connect failure: {err:?}")
        };
        assert!(reason.contains(".s.PGSQL.5432"), "{reason}");
    }

    #[tokio::test]
    async fn tls_to_a_unix_socket_is_refused_rather_than_downgraded() {
        // Postgres answers `N` to an SSLRequest on a Unix-domain socket, so a
        // backend that asks for both can only be refused. The listener is
        // there to show the refusal comes before dialling, not from it.
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::UnixListener::bind(dir.path().join(".s.PGSQL.5432")).unwrap();

        let (dialer, host) = socket_dialer(&dir);
        let err = dialer
            .dial(&backend(TlsMode::Verified, ServerId::new(&host, 5432)))
            .await
            .unwrap_err();
        let PoolError::ConnectFailed { reason, .. } = &err else {
            panic!("not a connect failure: {err:?}")
        };
        assert!(reason.contains("Unix-domain socket"), "{reason}");
        let nobody = tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept());
        assert!(
            nobody.await.is_err(),
            "the socket was dialled before refusing"
        );
    }

    #[test]
    fn only_a_host_starting_with_a_slash_is_a_socket_directory() {
        let path =
            |host: &str| unix_socket_path(&backend(TlsMode::Disabled, ServerId::new(host, 6432)));
        assert_eq!(
            path("/var/run/postgresql"),
            Some(std::path::PathBuf::from(
                "/var/run/postgresql/.s.PGSQL.6432"
            ))
        );
        assert_eq!(path("db-1.internal"), None);
        assert_eq!(path("127.0.0.1"), None);
        assert_eq!(path("[::1]"), None);
        assert_eq!(
            path("/var/run//postgresql/"),
            Some(std::path::PathBuf::from(
                "/var/run/postgresql/.s.PGSQL.6432"
            )),
            "doubled and trailing slashes name the same directory"
        );
        assert_eq!(
            path("/var/run/../tmp"),
            None,
            "a path that climbs is not one"
        );
        // Relative paths are not a convention anyone uses, and reading one as
        // a hostname is the reading that fails loudly rather than oddly.
        assert_eq!(path("run/postgresql"), None);
    }

    #[tokio::test]
    async fn a_backend_that_closes_immediately_still_dials() {
        // The connect-refused path is deliberately not tested here. This
        // environment drops connections to a closed port rather than refusing
        // them, so a test that dialled one would hang for two minutes and take
        // the tier-1 budget with it. What is asserted instead is that a socket
        // which opens and closes is still a successful dial, because the
        // failure belongs to the handshake that follows.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((socket, _)) = listener.accept().await {
                drop(socket);
            }
        });

        assert!(
            dialer()
                .dial(&backend(
                    TlsMode::Disabled,
                    ServerId::new("127.0.0.1", addr.port())
                ))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_backend_that_wants_tls_and_gets_a_plain_socket_is_refused() {
        // The failure that must not be a downgrade. A proxy that fell back to
        // plaintext would put a tenant's credentials on the wire and say
        // nothing.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                // Answer the TLS ClientHello with nonsense.
                use tokio::io::AsyncWriteExt;
                let _ = socket.write_all(b"not a tls record").await;
            }
        });

        assert!(
            dialer()
                .dial(&backend(
                    TlsMode::Verified,
                    ServerId::new("127.0.0.1", addr.port())
                ))
                .await
                .is_err(),
            "a backend asking for TLS was given something else"
        );
    }

    #[tokio::test]
    async fn a_server_name_tls_cannot_verify_is_refused_before_dialling() {
        // An empty host cannot be a certificate subject, so there is nothing
        // to verify against and no safe way to proceed.
        let err = dialer()
            .dial(&backend(TlsMode::Verified, ServerId::new(" ", 5432)))
            .await
            .unwrap_err();
        assert!(matches!(err, PoolError::ConnectFailed { .. }));

        // The reason, which is what makes the name of this test true.
        // `M17.4`: deleting the `Verified` arm that resolves the name survived,
        // because without it the dial fails anyway, just later and for a
        // different reason. "Before dialling" is the whole point: a name TLS
        // cannot verify cannot be verified after connecting either, so waiting
        // out a connection attempt buys nothing, and on a host that blackholes
        // rather than refuses that wait is minutes long.
        let PoolError::ConnectFailed { reason, .. } = &err else {
            unreachable!("the assertion above")
        };
        assert!(
            reason.contains("not a valid server name"),
            "the dial failed for the wrong reason: {reason}"
        );
    }

    #[test]
    fn the_scram_exchange_refuses_a_server_final_it_never_challenged() {
        let mut exchange = ClientScram::default();
        assert!(exchange.verify("v=U0lHTg==").is_err());
    }

    #[test]
    fn the_scram_exchange_produces_a_client_first_naming_the_user() {
        let mut exchange = ClientScram::default();
        let first = exchange.client_first("acme_app");

        assert!(first.starts_with("n,,n=acme_app,r="), "{first}");
        assert!(
            first.len() > "n,,n=acme_app,r=".len(),
            "the client-first message carried no nonce"
        );
    }

    #[test]
    fn two_exchanges_do_not_share_a_nonce() {
        // A repeated client nonce lets a recorded exchange be replayed.
        let mut one = ClientScram::default();
        let mut two = ClientScram::default();

        assert_ne!(one.client_first("u"), two.client_first("u"));
    }

    #[test]
    fn a_malformed_server_first_is_an_error_rather_than_a_panic() {
        let mut exchange = ClientScram::default();
        exchange.client_first("acme_app");

        assert!(
            exchange
                .client_final(&SecretString::new("hunter2"), "not a scram message")
                .is_err()
        );
    }

    #[test]
    fn the_client_half_and_the_server_half_agree() {
        // Both halves of SCRAM exist in this project: the client one here, and
        // the server-side arithmetic in pgprox-auth that pgprox-session's
        // static-user path uses. This runs one against the other, which is the
        // only way to find out that they agree about the AuthMessage.
        use base64::engine::general_purpose::STANDARD as BASE64;

        let password = SecretString::new("hunter2");
        let salt = b"a-sixteen-byte!!";
        let iterations = 4096;

        let mut exchange = ClientScram::default();
        let client_first = exchange.client_first("acme_app");
        let client_nonce = client_first
            .rsplit_once("r=")
            .expect("client-first carries a nonce")
            .1
            .to_owned();

        let server_first = format!(
            "r={client_nonce}SERVERNONCE,s={},i={iterations}",
            BASE64.encode(salt)
        );
        let client_final = exchange
            .client_final(&password, &server_first)
            .expect("a well-formed server-first is answerable");

        // What the server would compute, from what it stores.
        let keys = scram::ScramKeys::derive(password.expose().as_bytes(), salt, iterations)
            .expect("the keys derive");
        let without_proof = client_final
            .rsplit_once(",p=")
            .expect("client-final carries a proof");
        let auth_message = scram::auth_message(
            &scram::client_first_bare("acme_app", &client_nonce),
            &server_first,
            without_proof.0,
        );
        let proof = BASE64.decode(without_proof.1).expect("the proof is base64");

        scram::verify_client_proof(&proof, &keys.stored_key, &auth_message)
            .expect("the server rejected a proof this client computed");

        // And the other direction: the client checks the server back.
        let signature = scram::server_signature(&keys, &auth_message);
        exchange
            .verify(&format!("v={}", BASE64.encode(signature)))
            .expect("the client rejected a signature the server computed");
    }

    #[test]
    fn every_clone_of_a_dialer_shares_its_derived_scram_keys() {
        // `M141.0`. The pool opens through clones of one dialer, so a cache
        // held per exchange or per clone would derive PBKDF2 on every open
        // all the same.
        use base64::engine::general_purpose::STANDARD as BASE64;

        let dialer = dialer();
        let password = SecretString::new("hunter2");
        for upstream in [dialer.clone(), dialer.clone(), dialer.without_admission()] {
            let mut exchange = upstream.scram();
            let first = exchange.client_first("acme_app");
            let nonce = first.rsplit_once("r=").unwrap().1.to_owned();
            let server_first =
                format!("r={nonce}S,s={},i=4096", BASE64.encode(b"one-role-salt!!!"));
            exchange.client_final(&password, &server_first).unwrap();
        }
        let keys = dialer
            .scram_keys
            .as_ref()
            .expect("the dialer has a key cache");
        assert_eq!(
            keys.derivations(),
            1,
            "a known role's keys were derived again"
        );
    }

    #[test]
    fn a_server_signature_that_does_not_match_is_refused() {
        // The direction that authenticates the server. Skipping it turns SCRAM
        // into a one-way check and lets anything that answered the socket
        // through.
        use base64::engine::general_purpose::STANDARD as BASE64;

        let mut exchange = ClientScram::default();
        let client_first = exchange.client_first("acme_app");
        let nonce = client_first.rsplit_once("r=").unwrap().1.to_owned();
        let server_first = format!("r={nonce}X,s={},i=4096", BASE64.encode(b"salt-salt-salt!!"));

        exchange
            .client_final(&SecretString::new("hunter2"), &server_first)
            .unwrap();

        assert!(
            exchange
                .verify(&format!("v={}", BASE64.encode([0_u8; 32])))
                .is_err(),
            "a wrong server signature was accepted"
        );
    }

    #[test]
    fn a_server_first_with_a_nonce_that_is_not_ours_is_refused() {
        // A server that replaced the client's nonce rather than extending it
        // is replaying somebody else's exchange.
        use base64::engine::general_purpose::STANDARD as BASE64;

        let mut exchange = ClientScram::default();
        exchange.client_first("acme_app");

        let forged = format!(
            "r=SOMEONEELSE,s={},i=4096",
            BASE64.encode(b"salt-salt-salt!!")
        );
        assert!(
            exchange
                .client_final(&SecretString::new("hunter2"), &forged)
                .is_err()
        );
    }

    #[tokio::test]
    async fn bytes_travel_through_a_plaintext_stream_both_ways() {
        // The enum exists so the relay loop pays no virtual call per read. It
        // is also four trait methods that forward, and a forwarding method
        // that forwards to the wrong half is the kind of bug that only shows
        // up as a hang.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 5];
            socket.read_exact(&mut buf).await.unwrap();
            socket.write_all(&buf).await.unwrap();
        });

        let mut stream = dialer()
            .dial(&backend(
                TlsMode::Disabled,
                ServerId::new("127.0.0.1", addr.port()),
            ))
            .await
            .unwrap();

        stream.write_all(b"hello").await.unwrap();
        stream.flush().await.unwrap();

        let mut echoed = [0_u8; 5];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello");

        stream.shutdown().await.unwrap();
    }

    #[test]
    fn the_dialer_supplies_a_fresh_scram_exchange_each_time() {
        // Shared state between two connections' exchanges would leak one
        // connection's nonce into another's proof.
        let dialer = dialer();
        let mut first = dialer.scram();
        let mut second = dialer.scram();

        assert_ne!(first.client_first("u"), second.client_first("u"));
    }

    /// A certificate for `localhost`, and a root store that trusts it.
    ///
    /// Generated per test rather than shared, because a client config that
    /// trusts nothing, which is what the rest of this module uses, cannot
    /// complete a handshake and so cannot tell a working path from a missing
    /// one.
    fn trusted_localhost() -> (
        tokio_rustls::rustls::pki_types::CertificateDer<'static>,
        tokio_rustls::rustls::pki_types::PrivateKeyDer<'static>,
        RootCertStore,
    ) {
        let generated = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert =
            tokio_rustls::rustls::pki_types::CertificateDer::from(generated.cert.der().to_vec());
        let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::try_from(
            generated.signing_key.serialize_der(),
        )
        .expect("the generated key is a valid DER private key");

        let mut roots = RootCertStore::empty();
        roots
            .add(cert.clone())
            .expect("the generated cert is valid");
        (cert, key, roots)
    }

    /// The `SSLRequest` a Postgres server expects before any TLS record.
    ///
    /// Written out rather than encoded, so the test is a statement about the
    /// bytes on the wire rather than a second call to the same encoder the
    /// implementation uses.
    const SSL_REQUEST_ON_THE_WIRE: [u8; 8] = [0x00, 0x00, 0x00, 0x08, 0x04, 0xd2, 0x16, 0x2f];

    #[tokio::test]
    async fn the_first_bytes_upstream_are_an_ssl_request() {
        // `M75.0`. Postgres does not accept a bare `ClientHello` on 5432: TLS
        // is negotiated in-band, by an `SSLRequest` answered with one byte.
        // This proxy sent the `ClientHello`, so a real server read `0x16 0x03
        // 0x01 ...` as a startup packet declaring a 369 MB message and closed
        // the connection. Every deployment fixture sets `PGPROX_MOCK_TLS=
        // disabled`, so the default mode had never met a Postgres.
        //
        // Asserted on the bytes rather than on the dial succeeding, because
        // the shape of the old bug is exactly a handshake that completes
        // against something that is not a Postgres.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let observed = tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut first = [0_u8; 8];
            let read = socket.read(&mut first).await.unwrap_or(0);
            first[..read].to_vec()
        });

        let _ = dialer()
            .dial(&backend(
                TlsMode::Verified,
                ServerId::new("localhost", addr.port()),
            ))
            .await;

        assert_eq!(
            observed.await.unwrap(),
            SSL_REQUEST_ON_THE_WIRE,
            "the dialler did not ask for TLS the way Postgres is asked"
        );
    }

    #[tokio::test]
    async fn a_verified_backend_is_dialled_over_tls() {
        // `M17.4`. Every `TlsMode::Verified` test in this file asserted a
        // *failure*: a name TLS cannot verify, and a server that answers the
        // ClientHello with nonsense. Nothing had ever proved the path works,
        // so deleting the arm that performs the handshake survived, and what
        // that leaves is a proxy that refuses every verified backend with "an
        // upstream TLS mode this build does not know" while the mode is one it
        // has known since M1.
        //
        // `M75.0` made the fixture negotiate the way Postgres does rather than
        // accept TLS immediately. That is the difference between proving the
        // handshake code runs and proving it reaches a Postgres, and until the
        // fixture drew it this test passed against a proxy that could not
        // connect to any real server.
        let (cert, key, roots) = trusted_localhost();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(
            pgprox_tls::server_config(vec![cert], key).expect("a valid server config"),
        );
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0_u8; 8];
                if socket.read_exact(&mut request).await.is_err()
                    || request != SSL_REQUEST_ON_THE_WIRE
                {
                    return;
                }
                if socket.write_all(b"S").await.is_err() {
                    return;
                }
                // Held rather than dropped: the handshake completes on this
                // side before the dialler's future resolves.
                let _ = acceptor.accept(socket).await;
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });

        let dialler = TcpUpstream::new(pgprox_tls::client_config(roots).unwrap());
        let stream = dialler
            .dial(&backend(
                TlsMode::Verified,
                ServerId::new("localhost", addr.port()),
            ))
            .await
            .expect("a verified backend with a trusted certificate was refused");
        assert!(
            matches!(stream, Stream::Tls(..)),
            "a verified backend was given a plaintext socket"
        );
    }

    #[tokio::test]
    async fn a_server_that_refuses_tls_is_not_carried_on_in_the_clear() {
        // `N` is the other legal answer to an `SSLRequest`, and it is the one
        // that matters here: a server built without TLS, or one whose
        // certificate has gone, answers it. A client that carried on would
        // send the tenant's backend password over the plaintext socket it
        // just established, having asked for encryption and been told no.
        //
        // The same refusal `bin/pgload` makes, and for the same reason.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0_u8; 8];
                let _ = socket.read_exact(&mut request).await;
                let _ = socket.write_all(b"N").await;
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });

        let err = dialer()
            .dial(&backend(
                TlsMode::Verified,
                ServerId::new("localhost", addr.port()),
            ))
            .await
            .unwrap_err();

        let PoolError::ConnectFailed { reason, .. } = &err else {
            unreachable!("a refused upstream is a failed connect: {err:?}")
        };
        assert!(
            reason.contains("does not offer TLS"),
            "the dial failed for the wrong reason: {reason}"
        );
    }

    #[tokio::test]
    async fn a_server_that_vanishes_before_answering_the_ssl_request_is_refused() {
        // The third answer, which is not an answer. A socket that closes
        // between the request and the byte must be a refusal rather than a
        // read of whatever the buffer held.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0_u8; 8];
                let _ = socket.read_exact(&mut request).await;
                drop(socket);
            }
        });

        assert!(
            dialer()
                .dial(&backend(
                    TlsMode::Verified,
                    ServerId::new("localhost", addr.port()),
                ))
                .await
                .is_err(),
            "a server that closed mid-negotiation was treated as having agreed"
        );
    }

    /// A Postgres-shaped TLS server on loopback presenting a certificate for
    /// `names`, accepting connections until the test ends, and the roots that
    /// trust it.
    async fn tls_server_for(names: &[&str]) -> (std::net::SocketAddr, RootCertStore) {
        let generated = rcgen::generate_simple_self_signed(
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let cert =
            tokio_rustls::rustls::pki_types::CertificateDer::from(generated.cert.der().to_vec());
        let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::try_from(
            generated.signing_key.serialize_der(),
        )
        .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone()).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(
            pgprox_tls::server_config(vec![cert], key).expect("a valid server config"),
        );
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            while let Ok((mut socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let mut request = [0_u8; 8];
                    if socket.read_exact(&mut request).await.is_err()
                        || socket.write_all(b"S").await.is_err()
                    {
                        return;
                    }
                    let _ = acceptor.accept(socket).await;
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                });
            }
        });
        (addr, roots)
    }

    #[tokio::test]
    async fn a_replica_found_by_address_is_verified_as_the_primary_name() {
        // ADR 0043. A replica found in `pg_stat_replication` is known by its
        // address alone, and a cluster that shares one certificate names the
        // primary's host in it, not the address. Without an identity the dial
        // checks the address and fails; with one it checks the primary's name
        // and succeeds; forgetting it goes back to the address.
        let (addr, roots) = tls_server_for(&["primary.cluster.test"]).await;
        let dialler =
            TcpUpstream::new(pgprox_tls::client_config(roots.clone()).unwrap()).with_roots(roots);
        let replica = backend(TlsMode::Verified, ServerId::new("127.0.0.1", addr.port()));

        assert!(
            dialler.dial(&replica).await.is_err(),
            "a certificate that does not name the address was accepted for it"
        );

        let primary = ServerId::new("primary.cluster.test", 5432);
        dialler.verify_as(
            replica.server.clone(),
            primary.clone(),
            TlsIdentity::Named(Arc::from("primary.cluster.test")),
        );
        assert!(
            matches!(dialler.dial(&replica).await, Ok(Stream::Tls(..))),
            "a replica presenting the primary's certificate was refused"
        );

        // A second cluster claims the same address: neither claim is used.
        let other = ServerId::new("other.cluster.test", 5432);
        dialler.verify_as(
            replica.server.clone(),
            other.clone(),
            TlsIdentity::Named(Arc::from("other.cluster.test")),
        );
        assert!(
            dialler.dial(&replica).await.is_err(),
            "an address two clusters claim passed as one of them"
        );
        dialler.forget_identity(&replica.server, &other);
        assert!(
            matches!(dialler.dial(&replica).await, Ok(Stream::Tls(..))),
            "withdrawing one claim removed the other"
        );

        dialler.verify_as(
            replica.server.clone(),
            primary.clone(),
            TlsIdentity::Named(Arc::from("elsewhere.test")),
        );
        assert!(
            dialler.dial(&replica).await.is_err(),
            "a certificate was accepted for a name it does not hold"
        );

        dialler.forget_identity(&replica.server, &primary);
        assert!(
            dialler.dial(&replica).await.is_err(),
            "a forgotten identity was still used"
        );
    }

    #[tokio::test]
    async fn a_replica_found_by_address_may_hold_any_name_under_the_domain() {
        // ADR 0043, the `domain` policy: services that give each replica its
        // own certificate name it under the primary's parent domain.
        let (addr, roots) = tls_server_for(&["replica-2.cluster.test"]).await;
        let dialler =
            TcpUpstream::new(pgprox_tls::client_config(roots.clone()).unwrap()).with_roots(roots);
        let replica = backend(TlsMode::Verified, ServerId::new("127.0.0.1", addr.port()));

        let inside = dialler
            .domain_config("cluster.test")
            .expect("a dialler with roots builds a domain configuration");
        let primary = ServerId::new("db.cluster.test", 5432);
        dialler.verify_as(
            replica.server.clone(),
            primary.clone(),
            TlsIdentity::UnderDomain(inside),
        );
        assert!(
            matches!(dialler.dial(&replica).await, Ok(Stream::Tls(..))),
            "a certificate inside the domain was refused"
        );

        let outside = dialler.domain_config("other.test").unwrap();
        dialler.verify_as(
            replica.server.clone(),
            primary,
            TlsIdentity::UnderDomain(outside),
        );
        assert!(
            dialler.dial(&replica).await.is_err(),
            "a certificate outside the domain was accepted"
        );
    }

    #[test]
    fn a_domain_configuration_needs_roots() {
        assert!(
            dialer().domain_config("cluster.test").is_none(),
            "a dialler without roots built a configuration that trusts nothing"
        );
    }
}
