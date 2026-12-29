//! Defines the Rojo web interface, along with the API used by the
//! Roblox Studio plugin and any other web requests that Rojo has to perform.
//!
//! Eventually, the server's API will be stablized and we'll document it so
//! other consumers can use it.

mod api;
mod assets;
pub mod external;
pub mod interface;
mod origin;
mod ui;
mod util;

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context;
use hyper::{
    body,
    header::CONTENT_TYPE,
    server::{conn::AddrStream, Server},
    service::{make_service_fn, service_fn},
    Body, Request, Response, StatusCode,
};
use tokio::runtime::Runtime;

use crate::serve_session::ServeSession;

/// Callback invoked for evi custom routes such as `/evi/syncback/instance`.
/// Returns an HTTP status code and msgpack response body when handled.
pub type EviHandler =
    Arc<dyn Fn(&ServeSession, &str, &[u8]) -> Option<(u16, Vec<u8>)> + Send + Sync>;

/// A request that Rojo has no answer for, passed on to the project's evi plugins.
#[derive(Debug, Clone)]
pub struct EviRequest {
    pub method: String,
    /// Still percent-encoded.
    pub path: String,
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct EviResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Answers requests for evi plugins, or returns `None` for ones that no plugin
/// is waiting for.
pub type EviRouter = Arc<
    dyn Fn(EviRequest) -> Option<Pin<Box<dyn Future<Output = EviResponse> + Send>>> + Send + Sync,
>;

/// Optional hooks registered by evi when embedding Rojo's live server directly.
#[derive(Clone, Default)]
pub struct EviHook {
    pub syncback: bool,
    pub handler: Option<EviHandler>,
    pub router: Option<EviRouter>,
}

/// Lets evi's plugins answer a request. Gives it back when none of them does.
async fn call_router(
    router: &EviRouter,
    req: Request<Body>,
) -> Result<Response<Body>, Request<Body>> {
    if origin::is_cross_site(&req) {
        return Err(req);
    }

    let (parts, body) = req.into_parts();
    let bytes = match body::to_bytes(body).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return Ok(util::response(
                StatusCode::BAD_REQUEST,
                "text/plain",
                "Could not read the request body",
            ))
        }
    };
    let headers = parts.headers.iter().map(|(name, value)| {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        (name.as_str().to_owned(), value)
    });
    let request = EviRequest {
        method: parts.method.to_string(),
        path: parts.uri.path().to_owned(),
        query: parts.uri.query().map(str::to_owned),
        headers: headers.collect(),
        body: bytes.to_vec(),
    };

    let Some(answer) = router(request) else {
        return Err(Request::from_parts(parts, Body::from(bytes)));
    };
    let answer = answer.await;
    let mut response = Response::builder().status(answer.status);
    for (name, value) in &answer.headers {
        response = response.header(name, value);
    }
    Ok(response
        .body(Body::from(answer.body))
        .unwrap_or_else(|err| {
            util::response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "text/plain",
                format!("The plugin's response is not valid: {err}"),
            )
        }))
}

/// A user agent used for external requests sent via this module.
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"));

pub struct LiveServer {
    serve_session: Arc<ServeSession>,
    evi_hook: EviHook,
}

impl LiveServer {
    pub fn new(serve_session: Arc<ServeSession>) -> Self {
        LiveServer {
            serve_session,
            evi_hook: EviHook::default(),
        }
    }

    pub fn with_evi_hook(mut self, evi_hook: EviHook) -> Self {
        self.evi_hook = evi_hook;
        self
    }

    /// Starts the server on the given address, blocking until it stops.
    ///
    /// `allowed_hosts` are extra `Host`/`Origin` values to accept in addition to
    /// localhost and the bind address (see [`origin::allowed_hosts`]).
    ///
    /// `on_listening` is invoked once the server has successfully bound to the
    /// address, so callers can defer printing any "listening" message until
    /// after binding can no longer fail (e.g. due to the port being in use).
    pub fn start(
        self,
        address: SocketAddr,
        allowed_hosts: Vec<String>,
        on_listening: impl FnOnce(),
    ) -> anyhow::Result<()> {
        let serve_session = Arc::clone(&self.serve_session);
        let evi_hook = self.evi_hook.clone();
        let allowed_hosts = origin::allowed_hosts(address.ip(), address.port(), &allowed_hosts);

        let make_service = make_service_fn(move |conn: &AddrStream| {
            let serve_session = Arc::clone(&serve_session);
            let evi_hook = evi_hook.clone();
            let allowed_hosts = allowed_hosts.clone();
            let remote_addr = conn.remote_addr();

            async move {
                let service = move |req: Request<Body>| {
                    let serve_session = Arc::clone(&serve_session);
                    let evi_hook = evi_hook.clone();
                    let allowed_hosts = allowed_hosts.clone();

                    async move {
                        // Reject cross-origin requests before doing any work, to
                        // defend the local server against DNS rebinding.
                        if let Some(response) =
                            origin::check_request_origin(&req, allowed_hosts.as_ref())
                        {
                            return Ok::<_, Infallible>(response);
                        }

                        if req.uri().path().starts_with("/evi/") {
                            let response = if let Some(handler) = &evi_hook.handler {
                                let path = req.uri().path().to_owned();
                                let bytes = body::to_bytes(req.into_body())
                                    .await
                                    .unwrap_or_default();
                                if let Some((status, payload)) =
                                    handler(&serve_session, &path, &bytes)
                                {
                                    let status = StatusCode::from_u16(status)
                                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                                    Response::builder()
                                        .status(status)
                                        .header(CONTENT_TYPE, "application/msgpack")
                                        .body(Body::from(payload))
                                        .unwrap()
                                } else {
                                    Response::builder()
                                        .status(StatusCode::NOT_FOUND)
                                        .body(Body::from("evi route not found"))
                                        .unwrap()
                                }
                            } else {
                                Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(Body::from("evi hooks are disabled"))
                                    .unwrap()
                            };
                            return Ok::<_, Infallible>(response);
                        }

                        if req.uri().path().starts_with("/api") {
                            Ok::<_, Infallible>(
                                api::call(serve_session, remote_addr, req, evi_hook).await,
                            )
                        } else {
                            let req = match &evi_hook.router {
                                Some(router) => match call_router(router, req).await {
                                    Ok(response) => return Ok(response),
                                    Err(req) => req,
                                },
                                None => req,
                            };
                            Ok::<_, Infallible>(ui::call(serve_session, req).await)
                        }
                    }
                };

                Ok::<_, Infallible>(service_fn(service))
            }
        });

        let rt = Runtime::new().context("Failed to start the async runtime for the web server")?;
        let _guard = rt.enter();
        let server = Server::try_bind(&address)
            .with_context(|| {
                format!(
                    "Could not start the Rojo server on {address}.\n\
                     The address may already be in use or reserved. Another Rojo server might already \
                     be running, or another program may be using that port.\n\
                     You can pick a different port with the --port option."
                )
            })?
            .serve(make_service);

        // Binding succeeded, so it's now safe to tell the user we're listening.
        on_listening();

        rt.block_on(server)
            .context("The Rojo web server encountered a fatal error")?;

        Ok(())
    }
}
