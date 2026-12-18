//! Which methods a path answers, decided before anything else looks at the
//! request.
//!
//! Nearly every route here is a `GET`, and the frontend only ever serves files,
//! so a `POST` has almost nothing legitimate to reach. Without this gate it
//! still gets a `200`: it misses the router, falls through to the static
//! handler, and is answered with `index.html` — the SPA index predicate can't
//! stop it, because `/` resolves through the *assets* handler's directory-index
//! and halts before the fallback is consulted. That is how
//! `POST /?%ADd+allow_url_include%3d1` (a PHP RCE probe) once got a success in
//! the log.
//!
//! The one thing that does take a `POST` is the MCP endpoint, and what it
//! accepts where is [`mcp`](super::mcp)'s to say; this module only asks it.
//!
//! A refusal is a `405` carrying `Allow`, as RFC 9110 requires. The host's
//! fail2ban filters count a `405` outside `/api` and `/mcp` as a strike, which
//! is why a request this gate cannot recognize is refused rather than answered
//! some friendlier way.

use trillium::{Conn, Headers, KnownHeaderName, Method, Status};

/// `Allow` for every path but the MCP endpoint.
///
/// The paths that *also* take an MCP `POST` (see [`mcp`](super::mcp)) say the
/// same: the only request that learns this value there is one that was just
/// refused, and for that request `POST` is not on offer.
const READ_ONLY: &str = "GET, HEAD, OPTIONS";

/// `Allow` for the MCP endpoint, which serves no page and no stream.
#[cfg(feature = "mcp")]
const MCP_ENDPOINT: &str = "POST, OPTIONS";

/// Refuse any method the requested path has no endpoint for.
pub(super) async fn reject_other_methods(conn: Conn) -> Conn {
    match refusal(conn.method(), conn.path(), conn.request_headers()) {
        None => conn,
        Some(allow) => conn
            .with_status(Status::MethodNotAllowed)
            .with_response_header(KnownHeaderName::Allow, allow)
            .halt(),
    }
}

/// The `Allow` value to refuse this request with, or `None` to let it through.
#[cfg_attr(not(feature = "mcp"), allow(unused_variables))]
fn refusal(method: Method, path: &str, headers: &Headers) -> Option<&'static str> {
    #[cfg(feature = "mcp")]
    {
        // Per the Streamable HTTP spec, a `GET` to the endpoint is a client
        // asking for a server-initiated stream this server does not offer, and
        // is answered `405`. Refusing it here also keeps `/mcp` — which has the
        // shape of a crate name — from ever being answered with the SPA index.
        if super::mcp::is_endpoint(path) {
            return (!matches!(method, Method::Post | Method::Options)).then_some(MCP_ENDPOINT);
        }

        if method == Method::Post && super::mcp::is_aliased(path, headers) {
            return None;
        }
    }

    (!matches!(method, Method::Get | Method::Head | Method::Options)).then_some(READ_ONLY)
}

#[cfg(test)]
mod tests {
    use super::{READ_ONLY, refusal};
    use trillium::{Headers, KnownHeaderName, Method};

    fn no_headers() -> Headers {
        Headers::new()
    }

    #[test]
    fn reads_pass_everywhere_else() {
        for method in [Method::Get, Method::Head, Method::Options] {
            for path in ["/", "/~mcp", "/serde", "/api/crates", "/.env"] {
                assert_eq!(
                    refusal(method, path, &no_headers()),
                    None,
                    "{method} {path}"
                );
            }
        }
    }

    /// The scanner signal: a mutating method that is not an MCP message is a
    /// `405` wherever it lands, including the paths that would take one.
    #[test]
    fn refuses_writes_that_are_not_mcp() {
        let mut form = Headers::new();
        form.insert(
            KnownHeaderName::ContentType,
            "application/x-www-form-urlencoded",
        );

        for method in [Method::Post, Method::Put, Method::Delete, Method::Patch] {
            for path in ["/", "/~mcp", "/~install", "/serde", "/api/crates", "/.env"] {
                assert_eq!(
                    refusal(method, path, &form),
                    Some(READ_ONLY),
                    "{method} {path}"
                );
            }
        }
    }

    #[cfg(feature = "mcp")]
    mod mcp {
        use super::super::{MCP_ENDPOINT, READ_ONLY, refusal};
        use trillium::{Headers, KnownHeaderName, Method};

        fn mcp_headers() -> Headers {
            let mut headers = Headers::new();
            headers.insert(
                KnownHeaderName::Accept,
                "application/json, text/event-stream",
            );
            headers
        }

        /// The endpoint needs no recognizing: a `POST` there is taken as sent,
        /// with or without a trailing slash, and nothing else is.
        #[test]
        fn the_endpoint_takes_only_post() {
            for path in ["/mcp", "/mcp/"] {
                assert_eq!(refusal(Method::Post, path, &Headers::new()), None);
                assert_eq!(refusal(Method::Options, path, &Headers::new()), None);
                for method in [Method::Get, Method::Head, Method::Put, Method::Delete] {
                    assert_eq!(
                        refusal(method, path, &mcp_headers()),
                        Some(MCP_ENDPOINT),
                        "{method} {path}"
                    );
                }
            }
        }

        #[test]
        fn an_mcp_post_passes_at_the_aliases() {
            for path in ["/", "/~mcp"] {
                assert_eq!(refusal(Method::Post, path, &mcp_headers()), None, "{path}");
            }
        }

        /// Looking like MCP opens the aliases and nothing else: not another
        /// method there, and not a `POST` anywhere else.
        #[test]
        fn mcp_headers_open_nothing_but_post_at_the_aliases() {
            for method in [Method::Put, Method::Delete] {
                assert_eq!(refusal(method, "/", &mcp_headers()), Some(READ_ONLY));
            }
            for path in [
                "/~install",
                "/~mcp/",
                "/serde",
                "/.env",
                "/api/crates",
                "//",
            ] {
                assert_eq!(
                    refusal(Method::Post, path, &mcp_headers()),
                    Some(READ_ONLY),
                    "{path}"
                );
            }
        }
    }
}
