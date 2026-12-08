use std::convert::Infallible;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri, Version, client, server, upgrade};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time;

use crate::dial::{self, Dialer};
use crate::policy::{self, Target};

const MAX_PER_WORKER: usize = 16;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECTION_LIMIT: Duration = Duration::from_secs(12 * 60 * 60);

type Payload = UnsyncBoxBody<Bytes, hyper::Error>;
type Limits = (OwnedSemaphorePermit, OwnedSemaphorePermit);

pub async fn serve(
    listener: TcpListener,
    rules: Arc<policy::Rules>,
    dialer: Arc<Dialer>,
    global: Arc<Semaphore>,
) -> io::Result<()> {
    let local = Arc::new(Semaphore::new(MAX_PER_WORKER));
    loop {
        let (socket, _) = listener.accept().await?;
        let (Ok(local), Ok(global)) = (
            Arc::clone(&local).try_acquire_owned(),
            Arc::clone(&global).try_acquire_owned(),
        ) else {
            continue;
        };
        let limits = Arc::new((local, global));
        let rules = Arc::clone(&rules);
        let dialer = Arc::clone(&dialer);
        tokio::spawn(async move {
            let service = service_fn(|request| async {
                Ok::<_, Infallible>(respond(request, &rules, &dialer, &limits).await)
            });
            let mut builder = server::conn::http1::Builder::new();
            builder
                .keep_alive(false)
                .max_buf_size(16 * 1024)
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT);
            let connection = builder.serve_connection(TokioIo::new(socket), service);
            let _ = time::timeout(CONNECTION_LIMIT, connection.with_upgrades()).await;
        });
    }
}

fn target(method: &Method, uri: &Uri) -> Option<Target> {
    let mode = if method == Method::CONNECT {
        if uri.scheme().is_some() || uri.path_and_query().is_some() {
            return None;
        }
        policy::Mode::Connect
    } else if uri.scheme_str() == Some("http") {
        policy::Mode::Http
    } else {
        return None;
    };
    Target::from_authority(uri.authority()?, mode)
}

async fn respond(
    mut request: Request<Incoming>,
    rules: &policy::Rules,
    dialer: &Dialer,
    limits: &Arc<Limits>,
) -> Response<Payload> {
    let Some(target) = target(request.method(), request.uri()) else {
        return message(StatusCode::BAD_REQUEST, "invalid proxy destination\n");
    };
    if !rules.permits(&target) {
        return message(StatusCode::FORBIDDEN, "destination not allowed\n");
    }
    let tunnel = request.method() == Method::CONNECT;
    if tunnel
        && (request.body().size_hint().exact() != Some(0)
            || request.headers().contains_key(header::TRANSFER_ENCODING))
    {
        return message(StatusCode::BAD_REQUEST, "CONNECT cannot have a body\n");
    }
    let stream = match dialer.connect(&target).await {
        Ok(stream) => stream,
        Err(dial::Error::Busy) => {
            return message(StatusCode::SERVICE_UNAVAILABLE, "gateway busy\n");
        }
        Err(dial::Error::Forbidden) => {
            return message(StatusCode::FORBIDDEN, "destination address blocked\n");
        }
        Err(dial::Error::Unavailable) => {
            return message(StatusCode::BAD_GATEWAY, "destination unavailable\n");
        }
    };
    if tunnel {
        connect(upgrade::on(&mut request), stream, Arc::clone(limits));
        message(StatusCode::OK, "")
    } else {
        match forward(request, &target, stream, Arc::clone(limits)).await {
            Ok(response) => response,
            Err(_) => message(StatusCode::BAD_GATEWAY, "upstream HTTP failed\n"),
        }
    }
}

fn connect(upgrade: upgrade::OnUpgrade, mut stream: TcpStream, limits: Arc<Limits>) {
    tokio::spawn(async move {
        let _limits = limits;
        let _ = time::timeout(CONNECTION_LIMIT, async {
            let mut client = TokioIo::new(upgrade.await.map_err(io::Error::other)?);
            tokio::io::copy_bidirectional(&mut client, &mut stream).await
        })
        .await;
    });
}

fn remove_hop_headers(headers: &mut HeaderMap) {
    let nominated: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .chain(headers.get_all("proxy-connection").iter())
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .filter_map(|name| HeaderName::from_bytes(name.trim_ascii()).ok())
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    for name in [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
    ] {
        headers.remove(name);
    }
}

fn origin_request<B>(request: &mut Request<B>, target: &Target) {
    // Replace the client Host with the authority whose route was checked.
    let origin = request.uri().path_and_query().cloned();
    *request.uri_mut() = origin.map_or_else(|| Uri::from_static("/"), Uri::from);
    *request.version_mut() = Version::HTTP_11;
    remove_hop_headers(request.headers_mut());
    let host = if target.port() == 80 {
        HeaderValue::from_str(target.host())
    } else {
        HeaderValue::from_str(&format!("{}:{}", target.host(), target.port()))
    };
    request
        .headers_mut()
        .insert(header::HOST, host.expect("validated DNS hostname and port"));
    request
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
}

async fn forward(
    mut request: Request<Incoming>,
    target: &Target,
    stream: TcpStream,
    limits: Arc<Limits>,
) -> Result<Response<Payload>, hyper::Error> {
    origin_request(&mut request, target);
    let (mut sender, connection) = client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _limits = limits;
        let _ = time::timeout(CONNECTION_LIMIT, connection).await;
    });
    let mut response = sender.send_request(request.map(data_only)).await?;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        return Ok(message(
            StatusCode::BAD_GATEWAY,
            "unsupported upstream upgrade\n",
        ));
    }
    remove_hop_headers(response.headers_mut());
    Ok(response.map(data_only))
}

fn data_only(body: Incoming) -> Payload {
    // Trailer fields are not part of the checked header map; do not relay them.
    body.map_frame(|frame| Frame::data(frame.into_data().unwrap_or_default()))
        .boxed_unsync()
}

fn message(status: StatusCode, text: &'static str) -> Response<Payload> {
    let payload = Full::new(Bytes::from_static(text.as_bytes()))
        .map_err(|never: Infallible| match never {})
        .boxed_unsync();
    let mut response = Response::new(payload);
    *response.status_mut() = status;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_proxy_accepts_only_absolute_http_or_connect_authorities() {
        for (method, uri, accepted) in [
            (Method::GET, "http://build.lab/path?part=1", true),
            (Method::GET, "https://build.lab/path", false),
            (Method::GET, "/path", false),
            (Method::CONNECT, "build.lab:443", true),
            (Method::CONNECT, "https://build.lab:443/", false),
            (Method::CONNECT, "build.lab", false),
        ] {
            assert_eq!(
                target(&method, &uri.parse().unwrap()).is_some(),
                accepted,
                "{uri}"
            );
        }
    }

    #[test]
    fn test_forwarded_request_uses_checked_host_and_discards_hop_headers() {
        let mut request = Request::builder()
            .uri("http://build.lab:8080/x?q=1")
            .header("host", "other.lab")
            .header("connection", "x-private, Keep-Alive")
            .header("proxy-connection", "x-also-private")
            .header("x-private", "drop")
            .header("x-also-private", "drop")
            .header("proxy-authorization", "drop")
            .header("keep-alive", "drop")
            .header("x-end-to-end", "keep")
            .body(())
            .unwrap();
        let target = target(request.method(), request.uri()).unwrap();
        origin_request(&mut request, &target);
        assert_eq!(request.uri(), "/x?q=1");
        assert_eq!(request.headers().len(), 3);
        assert_eq!(request.headers()["host"], "build.lab:8080");
        assert_eq!(request.headers()["connection"], "close");
        assert_eq!(request.headers()["x-end-to-end"], "keep");
    }
}
