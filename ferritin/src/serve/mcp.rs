//! Stateless [Model Context Protocol](https://modelcontextprotocol.io) endpoint.
//!
//! A single HTTP endpoint (`/mcp`, a sibling to `/api`) implementing the
//! **Streamable HTTP** transport in its simplest conformant form: stateless,
//! JSON-only, no SSE and no sessions. A `POST` carrying one JSON-RPC *request*
//! gets a single `application/json` response; a *notification* gets `202
//! Accepted` with no body; a `GET` gets `405` (this server offers no
//! server-initiated stream), which the [method gate](super::method_gate)
//! answers before the request gets here. The spec permits all of this — SSE and
//! `Mcp-Session-Id` sessions are optional, and a documentation lookup needs
//! neither.
//!
//! The endpoint is also answered at the [`ALIASES`]: the wrong URLs clients are
//! actually given. Those paths serve pages too, so there a `POST` has to
//! [look like MCP](looks_like_mcp) to be taken for it.
//!
//! The protocol itself comes from [`mcplease`], taken with `default-features =
//! false, features = ["server"]`: the message types, the tool-authoring traits,
//! and [`handle_request`], which maps a decoded request to a response without
//! doing any I/O. That last part is what lets this module be only the HTTP
//! framing around it. Everything here was once a trimmed copy of those types
//! carried in-tree; the copy is gone, along with the protocol revision it had
//! frozen at.
//!
//! Two tools are exposed, mirroring the JSON API: [`Get`] (`GET /api/crates/…`)
//! and [`Search`] (`GET /api/search/:crate`). Both return the **agent** render
//! of the same `Document` the CLI produces — token-efficient Markdown, exactly
//! what an LLM tool result wants. Both search surfaces use **complete-word**
//! semantics ([`QueryCompletion::Complete`](ferritin_common::search::QueryCompletion)):
//! agent queries are whole words, so the as-you-type trailing-prefix expansion
//! the interactive surfaces rely on is deliberately not inherited here.
//!
//! [`Search`] without a `crate` is the discovery mode: it answers from the
//! resident crates.io namespace (names, descriptions, declared keywords — see
//! [`CrateSearchService::search`]) rather than from any crate's documentation,
//! returning crates instead of items. The two modes search different datasets,
//! and the tool docs say so emphatically, because an agent that already knows
//! the crate should always scope to it.
//!
//! The message is decoded and executed *inside* a big-stack
//! [`Workers`](super::workers::Workers) job, for the same reason [`get_crate`](super::get_crate) and
//! [`search_crate`](super::search_crate) run there: the documentation lookups
//! recurse deeply enough to overflow an async worker's 2 MB stack. Nothing
//! borrowed from the per-request `Navigator` crosses the `.await` — the response
//! is serialized to an owned `String` in the worker.

use super::{context, workers::Lane};
use crate::{
    commands::Commands,
    crate_search::{CrateSearchResults, CrateSearchService},
    format_context::FormatContext,
    renderer,
    request::Request,
    serve::RATELIMIT_BURST_DIVISOR,
};
use ferritin_common::{Navigator, Store};
use mcplease::{
    ServerConfig, handle_request, server_info,
    types::{JsonRpcMessage, JsonRpcResponse, RequestContext, ToolAnnotations},
};
use std::{env, net::IpAddr, sync::Arc};
use trillium::{Conn, Headers, KnownHeaderName, Status};
use trillium_ratelimit::{Quota, RateLimiter};
use trillium_router::Router;

mcplease::tools!(
    cli = false,
    McpState,
    (Get, get, "get"),
    (Search, search, "search")
);

/// The endpoint's path: the one clients are configured with, and the only
/// spelling the documentation gives.
const ENDPOINT: &str = "/mcp";

/// Paths other than [`ENDPOINT`] where an MCP `POST` is answered as though it
/// had been sent there, because clients do get pointed at them: the bare origin
/// (a connector form filled in with just the site's address) and `/~mcp`, the
/// page that documents the endpoint and sits one character from it.
///
/// A client sent to either would otherwise get a `405`, which the transport's
/// backward-compatibility rule reads as "legacy server, try `GET` for an SSE
/// stream" — a second failure, and no hint of where the endpoint is.
///
/// Both paths are pages, so a `GET` there is still the page. Only a `POST` that
/// [`looks_like_mcp`] is diverted; any other is refused like a `POST` anywhere
/// else, which keeps scanner traffic at the root legible as scanner traffic.
const ALIASES: &[&str] = &["/", "/~mcp"];

/// Mount the endpoint on `router`, at [`ENDPOINT`] and every one of the
/// [`ALIASES`].
///
/// Each mount gets a clone of one limiter, and clones share their buckets: a
/// client is held to one quota however it spells the endpoint.
pub(super) fn routes(router: Router) -> Router {
    let limiter = limiter();
    ALIASES.iter().fold(
        router.post(ENDPOINT, (limiter.clone(), post)),
        |router, alias| router.post(*alias, (limiter.clone(), post)),
    )
}

/// Whether `path` is the endpoint itself, where a `POST` needs no recognizing.
///
/// With or without a trailing slash: the router ignores one when matching, so
/// the route for [`ENDPOINT`] serves both spellings.
pub(super) fn is_endpoint(path: &str) -> bool {
    path.strip_suffix('/').unwrap_or(path) == ENDPOINT
}

/// Whether a `POST` to `path` carrying `headers` is an MCP message sent to one
/// of the [`ALIASES`], and so should reach the endpoint's handler.
pub(super) fn is_aliased(path: &str, headers: &Headers) -> bool {
    ALIASES.contains(&path) && looks_like_mcp(headers)
}

/// Whether a request's headers mark it as an MCP message, by any one of the
/// things the Streamable HTTP transport obliges a client to send: an `Accept`
/// that lists `text/event-stream` (every revision), or either of the
/// `MCP-Protocol-Version` and `Mcp-Method` headers (`2025-06-18` and
/// `2026-07-28` onward respectively).
///
/// Any one, rather than all, because none is reliably present alone: a legacy
/// `initialize` carries neither MCP header, and nothing here has ever required
/// the `Accept`, so a client that works against [`ENDPOINT`] is not thereby
/// known to send it.
fn looks_like_mcp(headers: &Headers) -> bool {
    headers.has_header(mcplease::headers::MCP_PROTOCOL_VERSION)
        || headers.has_header(mcplease::headers::MCP_METHOD)
        || headers
            .get_values(KnownHeaderName::Accept)
            .is_some_and(|values| {
                values.iter().any(|value| {
                    value.as_str().is_some_and(|accept| {
                        accept.to_ascii_lowercase().contains("text/event-stream")
                    })
                })
            })
}

/// Default result count for the `search` tool — matches the JSON API's
/// [`SEARCH_LIMIT`](super::SEARCH_LIMIT).
const SEARCH_LIMIT: usize = super::SEARCH_LIMIT;

/// The behavior hints both tools carry. The spec's defaults are pessimistic —
/// an undeclared tool is presumed destructive and open-world — and neither of
/// these does anything but read. `open_world_hint` stays true: the corpus is
/// every crate published to crates.io, not a bounded set this server owns.
const READ_ONLY_LOOKUP: ToolAnnotations = ToolAnnotations {
    title: None,
    read_only_hint: Some(true),
    destructive_hint: Some(false),
    idempotent_hint: Some(true),
    open_world_hint: Some(true),
};

/// Guidance handed to the client in the `initialize` response's `instructions`.
const INSTRUCTIONS: &str =
    "Look up Rust documentation. `get` shows an item by path (e.g. `serde::Deserialize`, \
     `std::vec::Vec`, `tokio@1::runtime::Runtime`). `search` with a `crate` finds items within \
     that crate's documentation by name or prose. `search` without a `crate` searches a \
     different, much shallower dataset — crates.io names, descriptions, and declared keywords — \
     to discover which crate to use; it cannot see any crate's actual documentation, so when you \
     already know the crate, always pass it. The part after `@` is a semver requirement, not an \
     exact version — `tokio@1` serves the newest 1.x; use `tokio@=1.40` to pin an exact release. \
     Output is token-efficient Markdown.";

/// Per-request state for a tool call: the shared crate [`Store`], plus the
/// crate-search service for crateless `search` calls. Each tool builds its own
/// short-lived [`Navigator`] over the store, pinning only what the lookup
/// touches, exactly as the JSON API handlers do.
#[derive(Clone)]
pub struct McpState {
    store: Arc<Store>,
    crate_search: Option<Arc<CrateSearchService>>,
}

impl McpState {
    /// Run a documentation [`Commands`] and render its `Document` in agent mode
    /// to an owned `String`. Borrows from the `Navigator` stay inside this call.
    fn render(&self, command: Commands) -> String {
        let navigator = Navigator::new(Arc::clone(&self.store));
        let mut request = Request::new(&navigator, FormatContext::new());
        let (document, is_error, _entry) = command.execute(&mut request);
        if is_error {
            // Pairs with the request log in `handle_message` to make misses —
            // the demand signal for lookups this server couldn't answer —
            // greppable without diffing response sizes.
            log::info!("mcp tool call returned an error document");
        }
        let mut output = String::new();
        // Agent rendering only ever fails if the writer fails; a `String` never
        // does, so the result is infallible here.
        let _ = renderer::render_agent(&document, &mut output);
        output
    }

    /// Answer a crateless `search`: crate-level results from the resident
    /// namespace index (see [`CrateSearchService::search`]), rendered as the
    /// same token-efficient Markdown the documentation tools produce. Purely
    /// resident data — no crate is loaded and nothing recurses, so this needs
    /// neither the `Store` nor a big stack.
    fn search_crates(&self, query: &str) -> String {
        let results = self
            .crate_search
            .as_ref()
            .and_then(|service| service.search(query, SEARCH_LIMIT));
        let Some(CrateSearchResults { entries, total }) = results else {
            log::info!("mcp crate search unavailable for {query:?}");
            return "Crate search is unavailable right now (the crates.io namespace data has not \
                    loaded yet). Retry shortly, or pass `crate` to search within a specific \
                    crate."
                .into();
        };

        log::info!("mcp crate search {query:?}: {total} matches");
        if entries.is_empty() {
            return format!(
                "No crates matched `{query}`. This searched crates.io names, descriptions, and \
                 declared keywords with exact words — try different or fewer capability words \
                 (e.g. `mqtt` rather than `mqtt broker connection`)."
            );
        }

        let mut output = format!("# Crates matching `{query}`\n\n");
        for entry in &entries {
            output.push_str(&format!("- {}@{}", entry.name, entry.version));
            if let Some(description) = &entry.description {
                output.push_str(" — ");
                output.push_str(description);
            }
            output.push('\n');
        }
        let shown = entries.len();
        if total > shown {
            output.push_str(&format!("\n{shown} of {total} matching crates shown.\n"));
        }
        output.push_str(
            "\nTo look inside one, call `search` again with `crate` set, or `get` an item path.\n",
        );
        output
    }
}

/// This server's identity and guidance, reported in `initialize`,
/// `server/discover`, and every result's `_meta`.
fn config() -> ServerConfig {
    // The tool list is fixed at compile time, so mcplease's hour-long default
    // `ttlMs` is right as-is; the `serverInfo` stamped into every result carries
    // the version a client would invalidate on.
    ServerConfig::new(server_info!()).with_instructions(INSTRUCTIONS)
}

/// What decoding-and-executing one client message produced.
enum Outcome {
    /// A JSON-RPC response body to return as `application/json`.
    Response(String),
    /// A notification we accepted — `202 Accepted`, no body.
    Accepted,
    /// The body was not a message we can act on — `400 Bad Request`.
    BadRequest,
}

/// Decode one client message and, if it is a request, execute it. Runs on a
/// big-stack worker (see the module docs).
fn handle_message(
    store: Arc<Store>,
    crate_search: Option<Arc<CrateSearchService>>,
    message: JsonRpcMessage,
) -> Outcome {
    match message {
        JsonRpcMessage::Request(request) => {
            log::info!("{request:?}");
            let state = McpState {
                store,
                crate_search,
            };
            let context = RequestContext::from_request(&request);
            // The tool bodies never await, so this completes on its first
            // poll; blocking here keeps them on this big-stack worker.
            let response = ferritin_common::block_on(handle_request::<Tools, McpState>(
                request,
                state,
                context,
                &config(),
            ));
            // `None` means cancelled, and nothing here can cancel.
            let Some(response) = response else {
                return Outcome::Accepted;
            };
            match sonic_rs::to_string(&response) {
                Ok(json) => Outcome::Response(json),
                Err(error) => {
                    log::error!("failed to serialize MCP response: {error}");
                    Outcome::BadRequest
                }
            }
        }

        // A notification (no `id`) expects no reply. A *response* is a client
        // answering a request this server never makes, but it equally needs no
        // reply, so it takes the same path.
        _ => Outcome::Accepted,
    }
}

/// The MCP endpoint, wherever [`routes`] mounted it. Reads the JSON-RPC body,
/// executes it on the big-stack pool, and returns the response.
async fn post(mut conn: Conn) -> Conn {
    let Some((store, workers)) = context(&conn) else {
        return conn.with_status(Status::InternalServerError).halt();
    };
    let crate_search = conn.state::<Arc<CrateSearchService>>().cloned();

    let body = match conn.request_body_string().await {
        Ok(body) => body,
        Err(_) => return conn.with_status(Status::BadRequest).halt(),
    };

    let message = match sonic_rs::from_str::<JsonRpcMessage>(&body) {
        Ok(message) => message,
        Err(error) => {
            log::error!("unparseable MCP message: {error}");
            return conn.with_status(Status::BadRequest).halt();
        }
    };

    // SEP-2243: the standard headers must agree with the body. Here rather than in
    // `handle_message` because only the transport sees headers.
    if let Err(error) =
        mcplease::headers::validate(&message, |name| conn.request_headers().get_str(name))
    {
        let id = match &message {
            JsonRpcMessage::Request(request) => Some(request.id.clone()),
            _ => None,
        };

        let response = sonic_rs::to_string(&JsonRpcResponse::error(id, error)).unwrap_or_default();

        return conn
            .with_status(Status::BadRequest)
            .with_response_header(KnownHeaderName::ContentType, "application/json")
            .with_body(response)
            .halt();
    }

    // The body is already read, as disconnect detection requires.
    let outcome = workers
        .run(&mut conn, Lane::Mcp, move || {
            handle_message(store, crate_search, message)
        })
        .await;

    // `halt()` so the trailing frontend handler doesn't overwrite the body with
    // the SPA index.
    match outcome {
        Ok(Outcome::Response(body)) => conn
            .with_status(Status::Ok)
            .with_response_header(KnownHeaderName::ContentType, "application/json")
            .with_body(body)
            .halt(),
        Ok(Outcome::Accepted) => conn.with_status(Status::Accepted).halt(),
        Ok(Outcome::BadRequest) => conn.with_status(Status::BadRequest).halt(),
        Err(refusal) => refusal.respond(conn),
    }
}

/// The MCP endpoint's rate limiter, or `None` when `FERRITIN_MCP_RATELIMIT` is
/// unset. Separate from the `/api` limiter so agent traffic — whose profile
/// (few, expensive, non-browser calls) differs from a browser's — is tuned on
/// its own quota. Keyed on the client network, like [`limiter`](super::limiter).
fn limiter() -> Option<RateLimiter<IpAddr>> {
    let per_minute = env::var("FERRITIN_MCP_RATELIMIT")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|&per_minute| per_minute > 0)?;
    Some(
        RateLimiter::by_network(
            Quota::per_minute(per_minute)
                .allow_burst((per_minute / RATELIMIT_BURST_DIVISOR).max(1)),
        )
        .with_policy_name("mcp"),
    )
}

#[cfg(test)]
mod tests {
    use super::{is_aliased, is_endpoint, looks_like_mcp};
    use trillium::{Headers, KnownHeaderName};

    fn headers(pairs: &[(&'static str, &'static str)]) -> Headers {
        let mut headers = Headers::new();
        for (name, value) in pairs {
            headers.insert(*name, *value);
        }
        headers
    }

    #[test]
    fn the_endpoint_tolerates_one_trailing_slash() {
        assert!(is_endpoint("/mcp"));
        assert!(is_endpoint("/mcp/"));
        assert!(!is_endpoint("/mcp//"));
        assert!(!is_endpoint("//mcp"));
        assert!(!is_endpoint("/mcp/extra"));
        assert!(!is_endpoint("/~mcp"));
        assert!(!is_endpoint("/"));
    }

    #[test]
    fn any_one_transport_header_marks_a_request_as_mcp() {
        assert!(looks_like_mcp(&headers(&[(
            "accept",
            "application/json, text/event-stream"
        )])));
        assert!(looks_like_mcp(&headers(&[("accept", "Text/Event-Stream")])));
        assert!(looks_like_mcp(&headers(&[
            ("accept", "*/*"),
            ("mcp-protocol-version", "2026-07-28"),
        ])));
        assert!(looks_like_mcp(&headers(&[(
            "mcp-method",
            "server/discover"
        )])));
    }

    /// A JSON body alone is not enough: plenty of probes `POST` JSON.
    #[test]
    fn ordinary_requests_do_not_look_like_mcp() {
        assert!(!looks_like_mcp(&Headers::new()));
        assert!(!looks_like_mcp(&headers(&[
            ("accept", "application/json"),
            ("content-type", "application/json"),
        ])));
        assert!(!looks_like_mcp(&headers(&[("accept", "*/*")])));
    }

    /// An `Accept` split across header lines is the same `Accept`.
    #[test]
    fn a_repeated_accept_header_is_read_whole() {
        let mut headers = Headers::new();
        headers.append(KnownHeaderName::Accept, "application/json");
        headers.append(KnownHeaderName::Accept, "text/event-stream");
        assert!(looks_like_mcp(&headers));
    }

    #[test]
    fn only_the_listed_paths_are_aliases() {
        let mcp = headers(&[("mcp-method", "tools/list")]);
        assert!(is_aliased("/", &mcp));
        assert!(is_aliased("/~mcp", &mcp));
        assert!(!is_aliased("/~install", &mcp));
        assert!(!is_aliased("/~mcp/", &mcp));
        assert!(!is_aliased("/serde", &mcp));
        assert!(!is_aliased("/", &Headers::new()));
    }
}
