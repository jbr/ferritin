//! HTTP server exposing the structured JSON documentation model.
//!
//! Documentation lookups (`resolve_path`, formatting, the `MethodIter`/`TraitIter`
//! index scans) are synchronous and deeply — but finitely — recursive. Run on the
//! async executor's worker threads (~2 MB stacks) they overflow, even though the
//! same work is fine on the CLI's 8 MB main thread. So each request is offloaded to
//! a dedicated [`rayon`] pool whose workers are built with a large stack, and the
//! owned JSON `String` is handed back to the async handler over an
//! [`async_channel`]. Nothing borrowed from the [`Navigator`] crosses the `.await`
//! — the model is serialized to bytes inside the worker. This mirrors the TUI,
//! which likewise owns `Navigator` on a request thread and passes owned results
//! back over a channel.
//!
//! The shared state is an `Arc<Store>` (bounded caches, singleflight, negative
//! TTLs); each request builds its own short-lived [`Navigator`] on the worker,
//! pinning whatever crates it touches for exactly the request's duration. That
//! per-query pinning is what lets the Store evict under memory pressure without
//! invalidating any in-flight request.
//!
//! Admission onto that pool — bounded queue wait, per-lane isolation, and
//! abandoning work whose client has gone — lives in [`workers`].

mod app_page;
mod caching;
mod crawlers;
mod header_census;
#[cfg(feature = "mcp")]
mod mcp;
mod og;
mod responses;
mod spa_route;
mod workers;

use crate::{
    commands::{self, get::JsonOutcome, search::SearchDoc},
    crate_search::{CrateSearchEntry, CrateSearchService},
    format_context::FormatContext,
    json,
    request::Request,
    serve::{
        caching::{CachingPolicy, Validators},
        responses::{Fresh, ResponseCache},
        workers::{Lane, Refusal, Workers},
    },
};
use ferritin_common::{
    Navigator, Store,
    search::QueryCompletion,
    sources::{DocsRsSource, StdSource},
};
use percent_encoding::percent_decode_str;
use querystrong::QueryStrong;
use rayon::ThreadPoolBuilder;
use std::{env, net::IpAddr, sync::Arc};
use trillium::{Conn, Handler, KnownHeaderName, Method, Status, TcpKeepalive};
use trillium_caching_headers::{CachingHeaders, CachingHeadersExt};
use trillium_compression::Compression;
use trillium_conn_id::ConnId;
use trillium_head::Head;
use trillium_logger::{Logger, formatters, log_format};
use trillium_ratelimit::{Quota, RateLimiter};
use trillium_router::{Router, RouterConnExt};

/// Worker-thread stack size. The CLI runs the same lookups on the main thread's
/// 8 MB stack; give the pool workers headroom beyond that.
const WORKER_STACK_SIZE: usize = 16 * 1024 * 1024;

/// Default number of results for the crate-scoped search endpoint.
const SEARCH_LIMIT: usize = 10;

/// Default and maximum result counts for the crate-search endpoint (`/api/crates?q=`).
const CRATE_SEARCH_LIMIT: usize = 10;
const CRATE_SEARCH_MAX_LIMIT: usize = 100;

/// Default byte cap for the in-memory crate cache, overridable via
/// `FERRITIN_CACHE_BYTES` (weight proxy: JSON file size at load).
const DEFAULT_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The crate-cache byte cap: `FERRITIN_CACHE_BYTES` or the default.
fn cache_bytes() -> u64 {
    env::var("FERRITIN_CACHE_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_CACHE_BYTES)
}

/// The share of a quota a partition may spend at once. A browser's API traffic
/// is bursty — the client debounces search and typeahead at 130ms, so a
/// hunt-and-peck typist fires one request per keystroke — while its sustained
/// rate stays low. A burst allowance well above the sustained rate is what lets
/// the limiter tell those apart.
const RATELIMIT_BURST_DIVISOR: u64 = 4;

/// The API rate limit in requests per minute per client network:
/// `FERRITIN_RATELIMIT`. No default — unset means no limiter, so a localhost
/// server is never throttled (an agent hammering its own instance is the point,
/// not an abuse). It exists for the public deployment, where `/api` has no
/// legitimate non-browser caller: the CLI and MCP tools read rustdoc JSON from
/// docs.rs directly and never touch this server.
///
/// 240/minute — 4/second sustained, bursting to 60 — sits far above any browser
/// (a heavy minute of reading is ~65 requests, bursting under 10) and far below
/// a scraper. It is not the memory guard: the Store's weight cap and RSS
/// high-water are. This only sheds traffic no human generates.
fn ratelimit_per_minute() -> Option<u64> {
    env::var("FERRITIN_RATELIMIT")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|&per_minute| per_minute > 0)
}

/// The RSS guard's anonymous-RSS trip point in bytes:
/// `FERRITIN_RSS_HIGH_WATER_BYTES`. No default — unset means no guard, so
/// localhost servers keep the weight cap as their only (and portable)
/// memory bound. The guard reads Linux-only `/proc` state and exists for the
/// public deployment, where the cache's byte-weight proxies drifting from
/// real memory use must mean shed crates, not an OOM kill.
fn rss_high_water_bytes() -> Option<u64> {
    env::var("FERRITIN_RSS_HIGH_WATER_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
}

/// The standard library crates this server can serve, as crate-search entries
/// at the toolchain's version.
///
/// Skips any crate the source claims but has no JSON for (`std_detect`): the
/// search must only offer crates that will actually load. Without a rustup
/// toolchain there is no std to offer, and the list is empty.
fn std_crate_entries(std_source: Option<&StdSource>) -> Vec<CrateSearchEntry> {
    let Some(source) = std_source else {
        return Vec::new();
    };
    let mut entries: Vec<CrateSearchEntry> = source
        .crates()
        .values()
        .filter(|info| info.json_path().is_some())
        .map(|info| CrateSearchEntry {
            name: info.name().to_string(),
            version: info.version().to_string(),
            description: None,
        })
        .collect();
    // The source stores them in a hash map; give the list a stable order.
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

pub fn serve() {
    let cache_bytes = cache_bytes();
    let response_bytes = cache_bytes / RESPONSE_CACHE_DIVISOR;
    let responses = Arc::new(ResponseCache::new(response_bytes));
    let std_source = StdSource::from_rustup();
    let std_crates = std_crate_entries(std_source.as_ref());
    let mut store = Store::default()
        .with_std_source(std_source)
        .with_docsrs_source(DocsRsSource::from_default_cache())
        .with_weight_cap(cache_bytes - response_bytes)
        // Search indexes are far smaller than crate JSON; give them a
        // proportional slice.
        .with_search_weight_cap(cache_bytes / 8);
    if let Some(high_water) = rss_high_water_bytes() {
        store = store.with_rss_high_water(high_water);
    }
    let store = Arc::new(store);

    // Crate search reads the same crate-names artifact the docs.rs source
    // resolves versions from, so it shares that index rather than loading a
    // second copy of it.
    let crate_index = store
        .docsrs_source()
        .map(|source| Arc::clone(source.client().crate_index()));

    // Keep that shared index fresh out of band: a detached task loads it once
    // and revalidates hourly, so no request ever pays to fetch or revalidate
    // the artifact — every lookup just reads what the task last loaded.
    if let Some(index) = crate_index.clone() {
        // Crate search matches descriptions and keywords as well as names, so
        // this process — unlike the CLI — wants those indexes built as part of
        // each load rather than on whichever keystroke first needs them.
        index.search_descriptions();
        trillium_smol::async_global_executor::spawn(async move {
            index.run_periodic_refresh().await;
        })
        .detach();
    }

    let crate_search = Arc::new(CrateSearchService::new(crate_index, std_crates));

    let workers = Arc::new(Workers::new(
        ThreadPoolBuilder::new()
            .thread_name(|i| format!("ferritin-docs-{i}"))
            .stack_size(WORKER_STACK_SIZE)
            .build()
            .expect("failed to build documentation thread pool"),
    ));

    #[cfg(feature = "acme")]
    if let Some(env) = acme::AcmeEnv::from_env() {
        return acme::serve_tls(store, workers, responses, env, crate_search);
    }

    let server_handle = trillium_smol::config()
        .with_shared_state(store)
        .with_shared_state(workers)
        .with_shared_state(responses)
        .with_tcp_keepalive(TcpKeepalive::default())
        .spawn(handler(crate_search));

    let swansong = server_handle.swansong();

    swansong.shutting_down().block();

    log::info!("{}", swansong.guard_report());

    server_handle.block();

    log::info!("{}", swansong.guard_report());
    log::logger().flush();
}

/// Automatic HTTPS (Let's Encrypt via tls-alpn-01) plus HTTP/3, behind the
/// `acme` cargo feature and activated at runtime by environment variables:
///
/// - `FERRITIN_ACME_DOMAIN` (required to activate; comma-separated for multiple domains — the first
///   is the canonical authority insecure requests redirect to)
/// - `FERRITIN_ACME_CACHE_DIR` (required when active): directory persisting the ACME account key
///   and certificates across restarts. Without a cache every restart would re-issue, and Let's
///   Encrypt rate limits re-issuance.
/// - `FERRITIN_ACME_CONTACT` (optional): a contact email; a bare address is prefixed with
///   `mailto:`.
/// - `FERRITIN_ACME_PRODUCTION` (optional, `1`/`true`): use the production Let's Encrypt directory.
///   Defaults to the staging environment, whose certificates are untrusted but generously
///   rate-limited — right for verifying a deployment before flipping to production.
///
/// When active, the server binds TLS on tcp/443 and QUIC on udp/443 (the
/// listener builder auto-advertises `alt-svc` for the matching pair, which is
/// how clients discover h3), plus a cleartext tcp/80 listener that redirects
/// to the canonical https authority. `HOST` overrides the bind address
/// (default `0.0.0.0`). When `FERRITIN_ACME_DOMAIN` is absent, `serve` runs
/// cleartext exactly as it does without this feature.
#[cfg(feature = "acme")]
mod acme {
    use super::{ResponseCache, Workers};
    use crate::crate_search::CrateSearchService;
    use ferritin_common::Store;
    use std::{env, path::PathBuf, sync::Arc};
    use trillium::{Conn, Handler, KnownHeaderName, Status, TcpKeepalive};
    use trillium_acme::{AcmeConfig, rustls_acme::caches::DirCache};
    use trillium_quinn::QuicConfig;

    /// The ACME deployment configuration, parsed from environment variables.
    pub(super) struct AcmeEnv {
        domains: Vec<String>,
        contact: Option<String>,
        cache_dir: PathBuf,
        production: bool,
    }

    impl AcmeEnv {
        /// Returns `None` when `FERRITIN_ACME_DOMAIN` is unset or empty (the
        /// cleartext fallback); panics on a partial configuration, since
        /// silently serving cleartext on a host that meant to serve TLS is
        /// worse than failing to start.
        pub(super) fn from_env() -> Option<Self> {
            let domains: Vec<String> = env::var("FERRITIN_ACME_DOMAIN")
                .ok()?
                .split(',')
                .map(|domain| domain.trim().to_string())
                .filter(|domain| !domain.is_empty())
                .collect();
            if domains.is_empty() {
                return None;
            }

            let cache_dir = PathBuf::from(env::var("FERRITIN_ACME_CACHE_DIR").expect(
                "FERRITIN_ACME_CACHE_DIR is required when FERRITIN_ACME_DOMAIN is set: it \
                 persists the ACME account key and certificates across restarts, and Let's \
                 Encrypt rate-limits re-issuance",
            ));

            let contact = env::var("FERRITIN_ACME_CONTACT").ok().map(|contact| {
                if contact.contains(':') {
                    contact
                } else {
                    format!("mailto:{contact}")
                }
            });

            let production = env::var("FERRITIN_ACME_PRODUCTION")
                .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));

            Some(Self {
                domains,
                contact,
                cache_dir,
                production,
            })
        }
    }

    /// Serve h1/h2 over TLS on tcp/443, h3 over QUIC on udp/443 (sharing the
    /// ACME-managed certificate resolver), and an https redirect on tcp/80.
    pub(super) fn serve_tls(
        store: Arc<Store>,
        workers: Arc<Workers>,
        responses: Arc<ResponseCache>,
        env: AcmeEnv,
        crate_search: Arc<CrateSearchService>,
    ) {
        let AcmeEnv {
            domains,
            contact,
            cache_dir,
            production,
        } = env;
        let authority = domains[0].clone();

        let mut acme_config = AcmeConfig::new(&domains)
            .cache(DirCache::new(cache_dir))
            .directory_lets_encrypt(production);
        if let Some(contact) = &contact {
            acme_config = acme_config.contact_push(contact);
        }

        let (acceptor, acme_future) = trillium_acme::new(acme_config);
        let quic = QuicConfig::from_cert_resolver(acceptor.resolver());
        let host = env::var("HOST").unwrap_or_else(|_| "0.0.0.0".into());

        let handle = trillium_smol::config()
            .with_shared_state(store)
            .with_shared_state(workers)
            .with_shared_state(responses)
            .with_nodelay()
            .with_tcp_keepalive(TcpKeepalive::default())
            .listeners()
            .bind_tcp((&*host, 80))
            .expect("failed to bind the https-redirect listener on tcp/80")
            .bind_tls((&*host, 443), acceptor)
            .expect("failed to bind the TLS listener on tcp/443")
            .bind_quic((&*host, 443), quic)
            .expect("failed to bind the QUIC listener on udp/443")
            .spawn((redirect_insecure(authority), super::handler(crate_search)));
        let swansong = handle.swansong();

        let acme_future = swansong.interrupt(acme_future);
        handle.runtime().spawn(acme_future);

        swansong.shutting_down().block();

        log::info!("{}", swansong.guard_report());

        handle.block();

        log::info!("{}", swansong.guard_report());
        log::logger().flush();
    }

    /// Redirect any request arriving over a non-TLS transport (the tcp/80
    /// listener) to the canonical https authority, preserving path and query.
    fn redirect_insecure(authority: String) -> impl Handler {
        let authority: Arc<str> = authority.into();
        move |conn: Conn| {
            let authority = authority.clone();
            async move {
                if conn.is_secure() {
                    return conn;
                }
                let path = conn.path();
                let querystring = conn.querystring();
                let location = if querystring.is_empty() {
                    format!("https://{authority}{path}")
                } else {
                    format!("https://{authority}{path}?{querystring}")
                };
                conn.with_status(Status::MovedPermanently)
                    .with_response_header(KnownHeaderName::Location, location)
                    .halt()
            }
        }
    }
}

/// Reject any request that does not name this server: `FERRITIN_HOST`, when
/// set, is the only `Host` this server answers; everything else gets a `421
/// Misdirected Request`. Unset means no gate.
///
/// This is the Host/Origin validation the MCP Streamable HTTP transport
/// requires as DNS-rebinding protection: a malicious page resolving its own
/// domain to 127.0.0.1 can make a browser deliver requests to a localhost
/// server, but it cannot forge the `Host` header. Comparison is
/// case-insensitive per RFC 9110; a request with no `Host` at all is equally
/// misdirected.
fn host_gate() -> Option<impl Handler> {
    let expected: Arc<str> = env::var("FERRITIN_HOST").ok()?.into();
    Some(move |conn: Conn| {
        let expected = expected.clone();
        async move {
            if conn
                .host()
                .is_some_and(|host| host.eq_ignore_ascii_case(&expected))
            {
                conn
            } else {
                conn.with_status(Status::MisdirectedRequest).halt()
            }
        }
    })
}

/// Reject any method the server has no endpoint for.
///
/// Every route here is a `GET`, and the frontend only ever serves files, so a
/// `POST` has nothing legitimate to reach. Without this it still gets a `200`:
/// it misses the router, falls through to the static handler, and is answered
/// with `index.html` — the SPA index predicate can't stop it, because `/`
/// resolves through the *assets* handler's directory-index and halts before the
/// fallback is consulted. That is how `POST /?%ADd+allow_url_include%3d1` (a PHP
/// RCE probe) currently gets a success in the log.
async fn reject_other_methods(conn: Conn) -> Conn {
    if matches!(conn.method(), Method::Get | Method::Head | Method::Options) {
        return conn;
    }
    // The MCP endpoint is the one route that legitimately takes a `POST`.
    #[cfg(feature = "mcp")]
    if conn.method() == Method::Post && conn.path() == "/mcp" {
        return conn;
    }
    conn.with_status(Status::MethodNotAllowed).halt()
}

pub(crate) fn handler(crate_search: Arc<CrateSearchService>) -> impl Handler {
    (
        ConnId::new().without_request_header(),
        header_census::HeaderCensus::from_env(),
        Logger::new()
            .with_formatter(log_format!(
                "[{conn_id}] <- {ip} {version} {method} {host}{url} {response_time} {status} \
                 {body_len_human} {content_encoding} {user_agent} {referer}",
                conn_id = trillium_conn_id::log_formatter::conn_id,
                status = workers::logged_status,
                content_encoding = formatters::response_header(KnownHeaderName::ContentEncoding),
            ))
            .with_start_formatter(log_format!(
                "[{conn_id}] <~ {ip} {version} {method} {host}{url}",
                conn_id = trillium_conn_id::log_formatter::conn_id
            )),
        host_gate(),
        reject_other_methods,
        Head::new(),
        Compression::new(),
        CachingHeaders::new(),
        caching_policy(),
        trillium::state(crate_search),
        router(),
        app_page::AppPage,
        frontend(),
        // Last, deliberately: `before_send` runs in reverse tuple order, so this
        // rewrites the index before `CachingHeaders` validates it and before
        // `Compression` encodes it. See [`app_page::rewriter`].
        app_page::rewriter(),
    )
}

/// The route table: the `/api` tree, the og card images, the crawler files, and
/// — under the `mcp` feature — the MCP endpoint (`POST` for messages, `GET`
/// answered `405`).
fn router() -> Router {
    let router = Router::new()
        .get("/api/*", (limiter("api"), api_router()))
        .get(
            format!("{}/*", og::PREFIX).as_str(),
            (limiter("og"), og::handler),
        )
        .get("/robots.txt", crawlers::robots)
        .get("/sitemap.xml", crawlers::sitemap);

    #[cfg(feature = "mcp")]
    let router = router
        .post("/mcp", (mcp::limiter(), mcp::post))
        .get("/mcp", mcp::get);

    router
}

/// The `Cache-Control` policy for every response — except under `dev-proxy`,
/// where `/assets/` is Vite's dev server serving *unhashed* modules that must
/// never be cached, and where telling a browser to hold anything at all is the
/// opposite of what a dev server is for.
fn caching_policy() -> Option<CachingPolicy> {
    (!cfg!(feature = "dev-proxy")).then_some(CachingPolicy)
}

/// The documentation API. Mounted under `/api/*`, which the router strips, so
/// these paths are relative to that prefix.
fn api_router() -> Router {
    Router::new()
        .get("/crates/:crate_name", get_crate)
        .get("/search/:crate_name", search_crate)
        .get("/crates", search_crates)
}

/// A rate limiter for one route tree, or `None` when `FERRITIN_RATELIMIT` is
/// unset.
///
/// One limiter per tree rather than one per endpoint, so a tree's endpoints
/// share a single bucket per client — which is also the only way to share one,
/// since [`RateLimiter`] is not `Clone`; distinct trees (`/api`, the og cards)
/// get distinct buckets under the same quota. Keyed on the client's network
/// (IPv4 address, IPv6 /64), which is available because the server terminates
/// TLS itself and so sees the real peer.
fn limiter(policy_name: &str) -> Option<RateLimiter<IpAddr>> {
    let per_minute = ratelimit_per_minute()?;
    Some(
        RateLimiter::by_network(
            Quota::per_minute(per_minute)
                .allow_burst((per_minute / RATELIMIT_BURST_DIVISOR).max(1)),
        )
        .with_policy_name(policy_name),
    )
}

/// The frontend handler, single-origin with the API.
///
/// `client` is a symlink to the workspace-root client directory, and the path is
/// deliberately *inside* the package rather than `../client`: cargo cannot
/// package files above the package root, so an escaping path would leave the
/// published crate unable to build this feature at all.
///
/// Which mode `frontend!` expands to is decided by what it finds there, and both
/// callers get what they want for free. A repo build sees the client's
/// `package.json` through the symlink and rebuilds the assets at compile time
/// (`--features dev-proxy` instead spawns and proxies the Vite dev server, with
/// HMR). A build from the published tarball sees only the `dist` directory —
/// `include` ships nothing else — and embeds those prebuilt assets, so `serve`
/// compiles from crates.io with no node toolchain present.
///
/// The index predicate confines the SPA fallback to paths the client actually
/// routes; see [`spa_route`]. Without it every unmatched path — every scanner
/// probe — is answered `200` with the index.
fn frontend() -> impl Handler {
    use trillium_client::Client;
    use trillium_compression::client::Compression;
    use trillium_logger::client::{ClientLogger, client_log_format};
    use trillium_smol::ClientConfig;
    trillium_frontend::frontend!("client")
        .with_client(
            Client::new(ClientConfig::default())
                .with_tcp_keepalive(TcpKeepalive::default())
                .with_handler((
                    ClientLogger::new().with_formatter(client_log_format!(
                        "-> {version} {method} {url} {response_time} {status} {body_len_human}"
                    )),
                    Compression::new(),
                )),
        )
        .with_index_file("index.html")
        .with_index_predicate(|conn| spa_route::is_app_route(conn.path()))
}

/// Percent-decode a route param. trillium-router hands params back raw, but the
/// client percent-encodes `::` in item paths (`serde%3A%3ADeserialize`).
fn decoded_param(conn: &Conn, name: &str) -> Option<String> {
    conn.param(name)
        .map(|raw| percent_decode_str(raw).decode_utf8_lossy().into_owned())
}

/// The share of the cache budget given to rendered responses
/// ([`ResponseCache`]), carved out of the crate cache's cap rather than added to
/// it so the server's total cache budget is unchanged. A crate-root body is a
/// few KB, so even a small share holds thousands.
const RESPONSE_CACHE_DIVISOR: u64 = 64;

/// The two shared-state handles every documentation handler needs.
fn context(conn: &Conn) -> Option<(Arc<Store>, Arc<Workers>)> {
    let store = conn.shared_state::<Arc<Store>>().cloned()?;
    let workers = conn.shared_state::<Arc<Workers>>().cloned()?;
    Some((store, workers))
}

/// What a documentation worker hands back to its handler.
enum Rendered {
    /// The client's cached copy is still current — determined from the request's
    /// [`Validators`] alone, without loading a crate or rendering anything. This
    /// is the case the whole [`caching`] module exists to reach.
    NotModified(Validators),

    /// A JSON body, and the validators a later conditional request will be
    /// checked against.
    ///
    /// `validators` is `None` for a body that is not a pure function of the
    /// inputs an identity names — no crate resolved, or one resolved but failed
    /// to load. That is what keeps [`Rendered::NotModified`] (and the
    /// [`ResponseCache`]) sound: one of *our* etags is only ever emitted
    /// alongside a body we would serve again, so a client presenting one is
    /// presenting the identity of a real prior response. Such a response is not
    /// left unvalidated, though — `CachingHeaders` still falls back to hashing
    /// the body, which is correct by construction but saves no work.
    Json {
        status: Status,
        body: String,
        validators: Option<Validators>,
    },
}

/// Apply a worker outcome to the response: the job's refusal when it produced
/// nothing, a 500 when serialization failed.
fn respond_json(conn: Conn, outcome: Result<sonic_rs::Result<Rendered>, Refusal>) -> Conn {
    // `halt()` so the trailing frontend handler doesn't overwrite the JSON body
    // with the SPA index.
    // `Cache-Control` is not set here: `CachingPolicy` applies it to every
    // response the server sends, so there is one place that decides it.
    match outcome {
        Ok(Ok(Rendered::NotModified(validators))) => validators
            .apply(conn)
            .with_status(Status::NotModified)
            .halt(),

        Ok(Ok(Rendered::Json {
            status,
            body,
            validators,
        })) => {
            let conn = match &validators {
                Some(validators) => validators.apply(conn),
                None => conn,
            };

            conn.with_status(status)
                .with_response_header(KnownHeaderName::ContentType, "application/json")
                .with_body(body)
                .halt()
        }

        Ok(Err(_)) => conn.with_status(Status::InternalServerError).halt(),

        Err(refusal) => refusal.respond(conn),
    }
}

async fn get_crate(mut conn: Conn) -> Conn {
    let Some((store, workers)) = context(&conn) else {
        return conn.with_status(Status::InternalServerError).halt();
    };
    let Some(responses) = conn.shared_state::<Arc<ResponseCache>>().cloned() else {
        return conn.with_status(Status::InternalServerError).halt();
    };

    let Some(path) = decoded_param(&conn, "crate_name") else {
        return conn.with_status(Status::InternalServerError).halt();
    };

    // Read before the worker: request headers do not cross into it.
    let if_none_match = conn.if_none_match();

    let outcome = workers
        .run(&mut conn, Lane::Api, move || {
            let navigator = Navigator::new(store);

            // Name the response before producing it. On a conditional request that
            // still matches, this — one phase-1 resolution and a hash — is the
            // entire cost of the 304.
            let validators = caching::documentation(&navigator, "get", &path, &[]);
            if let Some(validators) = &validators
                && validators.matches(if_none_match.as_ref())
            {
                return Ok(Rendered::NotModified(validators.clone()));
            }

            responses.respond(validators, || {
                let mut request = Request::new(&navigator, FormatContext::new());
                match commands::get::model(&mut request, &path, false, false) {
                    JsonOutcome::Found {
                        model,
                        canonical_url,
                    } => json::to_string(&model, Some(canonical_url)).map(|body| Fresh {
                        status: Status::Ok,
                        body,
                        cacheable: true,
                    }),

                    // A miss within a crate that loaded is as much a function of
                    // the crate's data as a hit, and as worth caching: crawlers
                    // re-fetch dead paths as readily as live ones. A crate-level
                    // miss may be a transient load failure, so it is neither.
                    JsonOutcome::NotFound(not_found) => {
                        json::not_found_to_string(&not_found).map(|body| Fresh {
                            status: Status::NotFound,
                            body,
                            cacheable: not_found.crate_loaded,
                        })
                    }
                }
            })
        })
        .await;

    respond_json(conn, outcome)
}

/// Crate search (`GET /crates?q=`): the top crates matching `q` by name,
/// description, or declared keyword, ranked by evidence tier and downloads.
/// As-you-type semantics — the web search box is this endpoint's consumer, so
/// tokens match as prefixes and typos fall back to fuzzy matching; the MCP
/// crate search is the complete-word sibling. Unlike the documentation
/// endpoints this never touches the Store or the worker pool — the query runs
/// over the in-memory artifact index, inline on the async thread.
async fn search_crates(conn: Conn) -> Conn {
    let Some(service) = conn.state::<Arc<CrateSearchService>>().cloned() else {
        return conn.with_status(Status::InternalServerError).halt();
    };

    let query = QueryStrong::parse(conn.querystring());
    let Some(q) = query.get_str("q").map(str::to_string) else {
        return conn.with_status(Status::BadRequest).halt();
    };
    let limit = query
        .get_str("limit")
        .and_then(|limit| limit.parse().ok())
        .unwrap_or(CRATE_SEARCH_LIMIT)
        .min(CRATE_SEARCH_MAX_LIMIT);

    let Some(results) = service.typeahead(&q, limit).await else {
        return conn.with_status(Status::ServiceUnavailable).halt();
    };

    // Unlike the documentation endpoints there is no expensive path to skip here
    // — the query is two binary searches over resident data — so the validators
    // are derived *after* the answer, purely to keep repeat answers off the wire.
    // Setting the etag is enough: `CachingHeaders` honors one we set, so it
    // neither hashes the body nor needs us to compare anything ourselves.
    let validators = caching::crate_search(service.artifact_etag().as_deref(), &q, limit);

    respond_json(
        conn,
        Ok(
            json::crate_search_to_string(&q, results).map(|body| Rendered::Json {
                status: Status::Ok,
                body,
                validators,
            }),
        ),
    )
}

async fn search_crate(mut conn: Conn) -> Conn {
    let Some((store, workers)) = context(&conn) else {
        return conn.with_status(Status::InternalServerError).halt();
    };
    let Some(responses) = conn.shared_state::<Arc<ResponseCache>>().cloned() else {
        return conn.with_status(Status::InternalServerError).halt();
    };

    let Some(crate_name) = decoded_param(&conn, "crate_name") else {
        return conn.with_status(Status::InternalServerError).halt();
    };

    let query = QueryStrong::parse(conn.querystring());
    let Some(q) = query.get_str("q").map(str::to_string) else {
        return conn.with_status(Status::BadRequest).halt();
    };

    // Read before the worker: request headers do not cross into it.
    let if_none_match = conn.if_none_match();

    let outcome = workers
        .run(&mut conn, Lane::Api, move || {
            let navigator = Navigator::new(store);

            // Same short-circuit as `get_crate`, and a bigger win: a search that
            // misses the cache builds the crate's whole TF-IDF index.
            let validators = caching::documentation(&navigator, "search", &crate_name, &[&q]);
            if let Some(validators) = &validators
                && validators.matches(if_none_match.as_ref())
            {
                return Ok(Rendered::NotModified(validators.clone()));
            }

            responses.respond(validators, || {
                let mut request = Request::new(&navigator, FormatContext::new());
                let model = commands::search::model(
                    &mut request,
                    &q,
                    SEARCH_LIMIT,
                    Some(&crate_name),
                    QueryCompletion::AsYouType,
                );
                // `NoCrates` means the crate failed to load, perhaps transiently.
                let cacheable = !matches!(model, SearchDoc::NoCrates { .. });
                json::search_to_string(&model).map(|body| Fresh {
                    status: Status::Ok,
                    body,
                    cacheable,
                })
            })
        })
        .await;

    respond_json(conn, outcome)
}
