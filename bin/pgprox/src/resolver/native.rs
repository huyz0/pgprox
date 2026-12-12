use std::path::Path;
use std::sync::Arc;

use libloading::Library;
use pgprox_core::auth::AuthError;
use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

use super::{CONCURRENCY, DEADLINE, Failure, failure, malformed, unavailable};

pub(super) const RESOLVE: u32 = 1;
pub(super) const TOPOLOGY: u32 = 2;
pub(super) const CREDENTIAL: u32 = 3;
const LIMIT: u32 = 256 * 1024;

type Callback = unsafe extern "C" fn(u32, *const u8, u32, *mut u8, u32, *mut u32) -> u32;

#[derive(Debug)]
pub(super) struct Native {
    library: Arc<Loaded>,
    calls: Arc<Semaphore>,
}

#[derive(Debug)]
struct Loaded {
    _library: Library,
    call: Callback,
}

impl Native {
    pub(super) fn load(path: &Path) -> Result<Self, &'static str> {
        let file = path
            .canonicalize()
            .map_err(|_| "native resolver file could not be found")?;
        Ok(Self {
            library: Arc::new(Loaded::open(&file)?),
            calls: Arc::new(Semaphore::new(CONCURRENCY)),
        })
    }

    pub(super) async fn call<I, O>(&self, operation: u32, input: &I) -> Result<O, AuthError>
    where
        I: Serialize + Sync,
        O: DeserializeOwned + Send + 'static,
    {
        let permit = Arc::clone(&self.calls)
            .try_acquire_owned()
            .map_err(|_| unavailable("native resolver is busy"))?;
        let input = Zeroizing::new(
            serde_json::to_vec(input)
                .map_err(|_| malformed("native resolver request could not be encoded"))?,
        );
        let library = Arc::clone(&self.library);
        let call = tokio::task::spawn_blocking(move || {
            // Timed out callers cannot release the permit while the callback is running.
            let _permit = permit;
            library.invoke(operation, &input)
        });
        tokio::time::timeout(DEADLINE, call)
            .await
            .map_err(|_| unavailable("native resolver timed out"))?
            .map_err(|_| unavailable("native resolver callback did not complete"))?
    }
}

impl Loaded {
    // SAFETY-POLICY: resolver-native-ffi
    #[allow(unsafe_code)]
    fn open(path: &Path) -> Result<Self, &'static str> {
        // SAFETY: native mode explicitly authorizes a trusted operator-provided
        // library and its initialization code. The canonical path is local.
        let library = unsafe { Library::new(path) }
            .map_err(|_| "native resolver is incompatible or could not be loaded")?;
        // SAFETY: the versioned C symbol is specified by pgprox_resolver.h.
        // The library handle stays live for every call through the pointer.
        let call = *unsafe { library.get::<Callback>(b"pgprox_resolver_v1\0") }
            .map_err(|_| "native resolver is missing pgprox_resolver_v1")?;
        Ok(Self {
            _library: library,
            call,
        })
    }

    // SAFETY-POLICY: resolver-native-ffi
    #[allow(unsafe_code)]
    fn invoke<O: DeserializeOwned>(&self, operation: u32, input: &[u8]) -> Result<O, AuthError> {
        let length = u32::try_from(input.len())
            .ok()
            .filter(|length| *length <= LIMIT)
            .ok_or_else(|| malformed("native resolver request is too large"))?;
        let mut output = Zeroizing::new(vec![0u8; LIMIT as usize]);
        let mut written = 0u32;
        // SAFETY: the versioned ABI grants the trusted callback these live
        // bounded buffers for the duration of the call. They do not overlap.
        // The callback must honor the bounds and must not unwind.
        let status = unsafe {
            (self.call)(
                operation,
                input.as_ptr(),
                length,
                output.as_mut_ptr(),
                LIMIT,
                &raw mut written,
            )
        };
        decode_reply(status, &output, written)
    }
}

fn decode_reply<O: DeserializeOwned>(
    status: u32,
    output: &[u8],
    written: u32,
) -> Result<O, AuthError> {
    match status {
        0 => (),
        1 => return Err(failure(Failure::TokenRejected)),
        2 => return Err(failure(Failure::TokenExpired)),
        3 => return Err(failure(Failure::NotPermitted)),
        4 => return Err(failure(Failure::Unavailable)),
        _ => return Err(malformed("invalid native resolver status")),
    }
    let bytes = output
        .get(..written as usize)
        .ok_or_else(|| malformed("invalid native resolver response length"))?;
    serde_json::from_slice(bytes).map_err(|_| malformed("invalid native resolver response"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn validates_native_reply_before_decoding() {
        assert_eq!(
            decode_reply::<String>(0, b"\"ok\"ignored", 4).unwrap(),
            "ok"
        );
        for (status, length) in [(0, 99), (99, 0), (0, 3)] {
            assert!(matches!(
                decode_reply::<String>(status, b"\"ok\"", length),
                Err(AuthError::Malformed { .. })
            ));
        }
        for status in [1, 2, 3] {
            assert!(matches!(
                decode_reply::<String>(status, &[], 0),
                Err(AuthError::Refused(_))
            ));
        }
        assert!(matches!(
            decode_reply::<String>(4, &[], 0),
            Err(AuthError::Unavailable { .. })
        ));
    }

    #[cfg(not(miri))]
    #[tokio::test]
    async fn a_real_native_library_refreshes_each_grant_separately() {
        use super::super::{LocalResolver, Module, Refresh, WasiAccess};
        use pgprox_core::auth::CredentialResolver;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resolver.so");
        assert!(
            std::process::Command::new("cc")
                .args(["-std=c11", "-shared", "-fPIC", "-Werror", "-o"])
                .arg(&path)
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/resolver/example.c"))
                .status()
                .unwrap()
                .success()
        );
        let plugin = Arc::new(
            LocalResolver::load(&Module::Native(path), &WasiAccess::default())
                .await
                .unwrap(),
        );
        let request = |role: &str| pgprox_core::auth::AuthRequest {
            token: pgprox_core::SecretString::new("eyJhbGciOiJFUzI1NiJ9.e30.signature"),
            startup_database: "db".into(),
            startup_user: role.into(),
            client_addr: std::net::Ipv4Addr::LOCALHOST.into(),
        };
        assert!(matches!(
            plugin.resolve(request("unknown")).await,
            Err(AuthError::Refused(_))
        ));
        let a = plugin.resolve(request("writer_a")).await.unwrap();
        let b = plugin.resolve(request("writer_b")).await.unwrap();
        let replacement = plugin.replacement(&a.primary.server).await.unwrap();
        let watches = crate::primary_watch::PrimaryWatches::new(
            crate::dial::TcpUpstream::new(
                pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap(),
            ),
            crate::run::Shutdown::new(),
            pgprox_core::buf::BufferSlab::new(8192, 8),
            None,
            None,
        )
        .with_local(Some(Arc::clone(&plugin)));
        assert!(watches.ask_where(&a.primary.server).await);
        assert_eq!(
            watches.current_server(&a.primary.server),
            Some(replacement.clone())
        );
        assert!(!watches.ask_where(&a.primary.server).await);
        let refresh = Refresh::new(plugin);
        let (first_a, first_b) = tokio::join!(
            refresh.backend(&a, &replacement, 1),
            refresh.backend(&b, &replacement, 1)
        );
        let (first_a, binding_a) = first_a.unwrap();
        let (first_b, binding_b) = first_b.unwrap();
        assert_eq!(first_a.user, a.primary.user);
        assert_eq!(first_b.user, b.primary.user);
        assert_eq!(first_a.server, first_b.server);
        let distinct_credentials =
            first_a.password.expose() == "new-a" && first_b.password.expose() == "new-b";
        assert!(distinct_credentials);
        assert_ne!(binding_a, binding_b);
        assert_eq!(
            refresh.backend(&a, &replacement, 1).await.unwrap().1,
            binding_a
        );
        assert_ne!(
            refresh.backend(&a, &replacement, 2).await.unwrap().1,
            binding_a
        );
        assert!(refresh.backend(&a, &replacement, 1).await.is_err());
    }
}
