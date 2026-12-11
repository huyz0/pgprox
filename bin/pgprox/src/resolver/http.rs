use http_body_util::BodyExt;
use hyper::Request;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{RootCertStore, pki_types::ServerName};
use wasmtime_wasi_http::bindings::http::types::ErrorCode;
use wasmtime_wasi_http::body::HyperOutgoingBody;
use wasmtime_wasi_http::types::{
    HostFutureIncomingResponse, IncomingResponse, OutgoingRequestConfig,
};

#[derive(Clone)]
pub(super) struct Transport(TlsConnector);

impl Transport {
    pub(super) fn new() -> Result<Self, &'static str> {
        let certificates = rustls_native_certs::load_native_certs();
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(certificates.certs);
        pgprox_tls::client_config(roots)
            .map(TlsConnector::from)
            .map(Self)
            .map_err(|_| "could not initialize the resolver HTTPS trust store")
    }

    pub(super) fn send(
        &self,
        request: Request<HyperOutgoingBody>,
        config: OutgoingRequestConfig,
    ) -> HostFutureIncomingResponse {
        let transport = self.clone();
        HostFutureIncomingResponse::pending(wasmtime_wasi::runtime::spawn(async move {
            Ok(transport.request(request, config).await)
        }))
    }

    async fn request(
        &self,
        mut request: Request<HyperOutgoingBody>,
        config: OutgoingRequestConfig,
    ) -> Result<IncomingResponse, ErrorCode> {
        let authority = request
            .uri()
            .authority()
            .ok_or(ErrorCode::HttpRequestUriInvalid)?
            .clone();
        let host = authority.host().trim_matches(['[', ']']);
        let port = authority
            .port_u16()
            .unwrap_or(if config.use_tls { 443 } else { 80 });
        let connection = timeout(config.connect_timeout, TcpStream::connect((host, port)))
            .await
            .map_err(|_| ErrorCode::ConnectionTimeout)?
            .map_err(|_| ErrorCode::ConnectionRefused)?;

        let path = request
            .uri()
            .path_and_query()
            .map_or("/", hyper::http::uri::PathAndQuery::as_str)
            .parse()
            .map_err(|_| ErrorCode::HttpRequestUriInvalid)?;
        *request.uri_mut() = path;
        if !request.headers().contains_key(hyper::header::HOST) {
            let host_header = hyper::header::HeaderValue::from_str(authority.as_str())
                .map_err(|_| ErrorCode::HttpRequestUriInvalid)?;
            request
                .headers_mut()
                .insert(hyper::header::HOST, host_header);
        }

        if config.use_tls {
            let name =
                ServerName::try_from(host.to_owned()).map_err(|_| ErrorCode::TlsProtocolError)?;
            let connection = timeout(config.connect_timeout, self.0.connect(name, connection))
                .await
                .map_err(|_| ErrorCode::ConnectionTimeout)?
                .map_err(|_| ErrorCode::TlsProtocolError)?;
            exchange(connection, request, config).await
        } else {
            exchange(connection, request, config).await
        }
    }
}

async fn exchange(
    connection: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    request: Request<HyperOutgoingBody>,
    config: OutgoingRequestConfig,
) -> Result<IncomingResponse, ErrorCode> {
    let (mut sender, connection) = timeout(
        config.connect_timeout,
        hyper::client::conn::http1::handshake(TokioIo::new(connection)),
    )
    .await
    .map_err(|_| ErrorCode::ConnectionTimeout)?
    .map_err(|_| ErrorCode::HttpProtocolError)?;
    let worker = wasmtime_wasi::runtime::spawn(async move {
        let _ = connection.await;
    });
    let response = timeout(config.first_byte_timeout, sender.send_request(request))
        .await
        .map_err(|_| ErrorCode::ConnectionReadTimeout)?
        .map_err(|_| ErrorCode::HttpProtocolError)?;
    Ok(IncomingResponse {
        resp: response.map(|body| body.map_err(|_| ErrorCode::HttpProtocolError).boxed()),
        worker: Some(worker),
        between_bytes_timeout: config.between_bytes_timeout,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;

    #[tokio::test]
    async fn an_https_request_uses_checked_tls_and_origin_form() {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let server = tokio_rustls::rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let reply = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(socket).await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(tls.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"GET /resolve?tenant=a HTTP/1.1\r\n"));
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            tls.shutdown().await.unwrap();
        });
        let mut trust = RootCertStore::empty();
        trust.add(cert.der().clone()).unwrap();
        let transport = Transport(TlsConnector::from(
            pgprox_tls::client_config(trust).unwrap(),
        ));
        let request = Request::builder()
            .uri(format!("https://localhost:{port}/resolve?tenant=a"))
            .body(HyperOutgoingBody::default())
            .unwrap();
        let deadline = Duration::from_secs(2);
        let response = transport
            .request(
                request,
                OutgoingRequestConfig {
                    use_tls: true,
                    connect_timeout: deadline,
                    first_byte_timeout: deadline,
                    between_bytes_timeout: deadline,
                },
            )
            .await
            .unwrap();
        assert_eq!(response.resp.status(), hyper::StatusCode::OK);
        assert_eq!(
            response
                .resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
            "ok"
        );
        reply.await.unwrap();
    }
}
