//! Stateless streamable HTTP for MCP on 127.0.0.1: one JSON-RPC message per
//! POST to `/mcp`, answered as `application/json`. Every request needs
//! exactly one `Authorization: Bearer <FREEFALL_MCP_TOKEN>` header.

use std::convert::Infallible;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde_json::Value;

use super::{Server, rpc_error};
use crate::error::{Error, Result};

const MAX_BODY: usize = 4 << 20;

/// The bearer token from the environment value, or why it is unusable.
pub fn check_token(token: Option<&str>) -> Result<String> {
    let token = token.unwrap_or("");
    let printable = token.chars().all(|c| c.is_ascii() && !c.is_ascii_control());
    if token.len() < 32 || !printable || token.contains(' ') {
        return Err(Error::value(
            "Set FREEFALL_MCP_TOKEN to a random token (32+ printable ASCII characters, no spaces)",
        ));
    }
    Ok(token.to_string())
}

fn respond(status: StatusCode, body: Option<Value>) -> Response<Full<Bytes>> {
    let mut b = Response::builder().status(status);
    if status == StatusCode::UNAUTHORIZED {
        b = b.header("WWW-Authenticate", "Bearer");
    }
    if status == StatusCode::METHOD_NOT_ALLOWED {
        b = b.header("Allow", "POST");
    }
    let body = match body {
        Some(v) => {
            b = b.header("Content-Type", "application/json");
            Bytes::from(v.to_string())
        }
        None => Bytes::new(),
    };
    b.body(Full::new(body)).unwrap_or_default()
}

fn authorized<B>(req: &Request<B>, expected: &[u8]) -> bool {
    let values: Vec<_> = req.headers().get_all("authorization").iter().collect();
    values.len() == 1 && crate::server::constant_time(values[0].as_bytes(), expected)
}

/// Answer one HTTP request.
pub async fn handle<B>(server: Arc<Server>, expected: Arc<Vec<u8>>, req: Request<B>) -> Response<Full<Bytes>>
where
    B: hyper::body::Body,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    if !authorized(&req, &expected) {
        return respond(StatusCode::UNAUTHORIZED, None);
    }
    if req.uri().path() != "/mcp" {
        return respond(StatusCode::NOT_FOUND, None);
    }
    if req.method() != Method::POST {
        return respond(StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let Ok(body) = Limited::new(req.into_body(), MAX_BODY).collect().await else {
        return respond(StatusCode::PAYLOAD_TOO_LARGE, None);
    };
    let msg: Value = match serde_json::from_slice(&body.to_bytes()) {
        Ok(v) => v,
        Err(_) => return respond(StatusCode::BAD_REQUEST, Some(rpc_error(Value::Null, -32700, "Parse error"))),
    };
    match server.handle(&msg).await {
        Some(reply) => respond(StatusCode::OK, Some(reply)),
        None => respond(StatusCode::ACCEPTED, None),
    }
}

/// Serve MCP over HTTP on `listener` (bound to 127.0.0.1) with `token`.
pub async fn serve(server: Arc<Server>, listener: tokio::net::TcpListener, token: &str) {
    let expected = Arc::new(format!("Bearer {token}").into_bytes());
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(crate::server::ACCEPT_BACKOFF).await;
            continue;
        };
        let (server, expected) = (server.clone(), expected.clone());
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                let (server, expected) = (server.clone(), expected.clone());
                async move { Ok::<_, Infallible>(handle(server, expected, req).await) }
            });
            let io = hyper_util::rt::TokioIo::new(stream);
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).await;
        });
    }
}
