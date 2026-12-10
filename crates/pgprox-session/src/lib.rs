//! The per-client state machine and the relay loop.
//!
//! One of two crates permitted to compose others. Everything before it was
//! built against fakes on purpose; this is where the pieces meet.
//!
//! # The shape
//!
//! Every stage of a client connection is a sans-I/O state machine, and the I/O
//! shell that drives them is generic over `AsyncRead + AsyncWrite + Unpin`. A
//! test drives a whole session over `tokio::io::duplex` without binding a
//! port, which is what makes the error cases reachable at all: a client that
//! sends `SSLRequest` twice or disconnects mid-frame is a function call here
//! and a piece of theatre in an integration test.
//!
//! # The hazard
//!
//! A read can pull in bytes belonging to the next stage. The buffer therefore
//! belongs to the connection, never to the function handling the current
//! stage. This has already caused one bug in this project, in the SCRAM tests,
//! and the crate's `AGENTS.md` says so at length.

pub mod auth;
pub mod cancel;
pub mod connect;
pub mod failover;
pub mod flush;
pub mod probe;
pub mod relay;
pub mod resume;
pub mod sequence;
pub mod shell;
pub mod state;
pub mod version;

pub use auth::{
    Progress, SCRAM_SHA_256, SaslProgress, ScramAuth, ScramChallenge, ScramConfig,
    StaticCredentials, TokenAuth,
};
pub use cancel::{Cancellation, Entropy, Registry, Routing};
pub use connect::{Need, UpstreamHandshake, UpstreamScram};
pub use probe::{ParameterCache, Parameters, REPLICA_QUERY, SqlReplicaProbe};
pub use relay::{ClientAction, ClientOutcome, Relay, ServerOutcome};
pub use resume::{ConnectionMemory, SessionMemory, Step, before_bind, on_acquire, replayed};
pub use sequence::{Facts, Held, HeldSequence, Unservable, assemble_simple, belongs_in_payload};
pub use shell::{
    Handoff, ShellError, Wire, accept, authenticate_scram, authenticate_token, negotiate,
};
pub use state::{
    Action, Credential, Handshake, HandshakeConfig, Negotiation, Reply, StartupInfo, TlsPosture,
};
