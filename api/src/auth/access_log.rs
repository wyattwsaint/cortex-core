//! Per-request access logging for the writer inventory.
//!
//! Every authenticated request passes through `AuthExtractor`, so emitting one
//! structured line from there yields a complete inventory of the clients
//! currently talking to Cortex — including the many writers that live outside
//! this repository and cannot be found by searching it.
//!
//! This module is observability only. It never rejects, alters, or delays a
//! request, and it never logs a token, an API key, or a request body.

use axum::http::request::Parts;
use axum::http::Method;
use uuid::Uuid;

use super::jwt::Claims;

/// The `tracing` target every access line carries, so the inventory can be
/// extracted without matching on message text.
///
/// It sits under `cortex_api` deliberately: the deployed `RUST_LOG` starts with
/// `cortex_api=info`, so these lines are enabled by the existing configuration
/// and no ops change is needed to turn the inventory on.
pub const ACCESS_TARGET: &str = "cortex_api::access";

/// The prefix every route is nested under, stripped before route matching so
/// classification does not depend on where the router is mounted.
const API_PREFIX: &str = "/api/v1";

/// Routes that use a non-safe HTTP method but do not modify the corpus.
///
/// `/search` is a `POST` only because its query does not fit in a URL. Left to
/// method alone it would be recorded as a write, and the inventory would name
/// every reader as a writer — which is exactly the question this log exists to
/// answer. Add a route here only when it provably writes nothing;
/// `/memories/{id}/reembed` does not qualify, as it updates the row.
const READ_ONLY_NON_SAFE_ROUTES: &[&str] = &["/search"];

/// Whether a request could have modified the corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    Read,
    Write,
}

impl AccessKind {
    /// Classifies a request by method, then by route.
    ///
    /// The RFC 9110 safe methods are reads. Everything else is a write unless
    /// its route is a known read-only exception, so an unrecognised method or a
    /// route added later is never mistaken for harmless.
    pub fn classify(method: &Method, path: &str) -> Self {
        if matches!(
            *method,
            Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
        ) {
            return AccessKind::Read;
        }

        let route = path.strip_prefix(API_PREFIX).unwrap_or(path);
        if READ_ONLY_NON_SAFE_ROUTES.contains(&route) {
            return AccessKind::Read;
        }

        AccessKind::Write
    }

    pub fn as_str(self) -> &'static str {
        match self {
            AccessKind::Read => "read",
            AccessKind::Write => "write",
        }
    }
}

/// One authenticated request, reduced to the fields the inventory needs.
///
/// Borrows from the claims and the request head rather than owning, so the
/// auth path allocates nothing to describe a request it is about to serve.
#[derive(Debug)]
pub struct AccessLogEntry<'a> {
    pub client_id: Uuid,
    pub client_name: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub access: AccessKind,
}

impl<'a> AccessLogEntry<'a> {
    /// Builds an entry from the validated claims and the request head.
    ///
    /// The path is taken without its query string: query values can carry
    /// search terms, which are user content and do not belong in an access log.
    pub fn from_request(claims: &'a Claims, parts: &'a Parts) -> Self {
        let path = parts.uri.path();
        Self {
            client_id: claims.sub,
            client_name: &claims.name,
            method: parts.method.as_str(),
            path,
            access: AccessKind::classify(&parts.method, path),
        }
    }

    /// Emits the entry as a structured line on the [`ACCESS_TARGET`] target.
    pub fn emit(&self) {
        tracing::info!(
            target: ACCESS_TARGET,
            client_id = %self.client_id,
            client_name = %self.client_name,
            method = %self.method,
            path = %self.path,
            access = self.access.as_str(),
            "authenticated request"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use std::io;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::EnvFilter;

    /// The value both `docker/docker-compose.yml` and `api/Dockerfile` set.
    const DEPLOYED_RUST_LOG: &str = "cortex_api=info,tower_http=info";

    fn claims() -> Claims {
        Claims {
            sub: Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap(),
            name: "mail-poller".to_string(),
            scopes: vec!["read".into(), "write".into()],
            write_realm: None,
            read_realms: vec![],
            iat: 0,
            exp: 0,
        }
    }

    fn parts(method: Method, uri: &str) -> Parts {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("request should build")
            .into_parts()
            .0
    }

    #[test]
    fn safe_methods_are_reads() {
        for method in [Method::GET, Method::HEAD, Method::OPTIONS, Method::TRACE] {
            assert_eq!(
                AccessKind::classify(&method, "/api/v1/memories"),
                AccessKind::Read,
                "{method} should classify as a read"
            );
        }
    }

    #[test]
    fn mutating_methods_are_writes() {
        for method in [
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::CONNECT,
        ] {
            assert_eq!(
                AccessKind::classify(&method, "/api/v1/memories"),
                AccessKind::Write,
                "{method} should classify as a write"
            );
        }
    }

    #[test]
    fn unknown_method_is_treated_as_a_write() {
        let method = Method::from_bytes(b"FROBNICATE").expect("valid method token");
        assert_eq!(
            AccessKind::classify(&method, "/api/v1/memories"),
            AccessKind::Write
        );
    }

    /// `/search` is the one route whose method lies about what it does. Getting
    /// this wrong would report every reader as a writer.
    #[test]
    fn post_search_is_a_read_despite_its_method() {
        assert_eq!(
            AccessKind::classify(&Method::POST, "/api/v1/search"),
            AccessKind::Read
        );
    }

    #[test]
    fn read_only_route_matching_ignores_the_api_prefix() {
        assert_eq!(
            AccessKind::classify(&Method::POST, "/search"),
            AccessKind::Read,
            "an unmounted router must classify the same way"
        );
    }

    #[test]
    fn a_route_merely_containing_search_is_still_a_write() {
        for path in [
            "/api/v1/memories/search-index",
            "/api/v1/ingest/search",
            "/search/reindex",
        ] {
            assert_eq!(
                AccessKind::classify(&Method::POST, path),
                AccessKind::Write,
                "{path} is not the read-only /search route"
            );
        }
    }

    /// Re-embedding rewrites the row, so it is a write however it is spelled.
    #[test]
    fn reembed_is_a_write() {
        assert_eq!(
            AccessKind::classify(&Method::POST, "/api/v1/memories/abc/reembed"),
            AccessKind::Write
        );
    }

    #[test]
    fn entry_carries_client_identity_endpoint_and_access_kind() {
        let claims = claims();
        let parts = parts(Method::POST, "/api/v1/ingest/text");
        let entry = AccessLogEntry::from_request(&claims, &parts);

        assert_eq!(entry.client_id, claims.sub);
        assert_eq!(entry.client_name, "mail-poller");
        assert_eq!(entry.method, "POST");
        assert_eq!(entry.path, "/api/v1/ingest/text");
        assert_eq!(entry.access, AccessKind::Write);
    }

    #[test]
    fn entry_path_excludes_the_query_string() {
        let claims = claims();
        let parts = parts(Method::GET, "/api/v1/memories?q=registrar+password&limit=5");
        let entry = AccessLogEntry::from_request(&claims, &parts);

        assert_eq!(entry.path, "/api/v1/memories");
        assert_eq!(entry.access, AccessKind::Read);
    }

    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("buffer lock").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for SharedBuf {
        type Writer = SharedBuf;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Emits through the same JSON subscriber and env-filter directive that
    /// `main.rs` builds in production, and returns the raw output.
    fn capture_with_filter(entry: &AccessLogEntry, directive: &str) -> String {
        let buf = SharedBuf(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_env_filter(EnvFilter::new(directive))
            .with_writer(buf.clone())
            .finish();

        tracing::subscriber::with_default(subscriber, || entry.emit());

        let raw = buf.0.lock().expect("buffer lock").clone();
        String::from_utf8(raw).expect("log output should be utf-8")
    }

    fn capture(entry: &AccessLogEntry) -> Value {
        let line = capture_with_filter(entry, DEPLOYED_RUST_LOG);
        serde_json::from_str(line.trim()).expect("log line should be json")
    }

    #[test]
    fn emit_writes_one_structured_line_on_the_access_target() {
        let claims = claims();
        let parts = parts(Method::POST, "/api/v1/memories");
        let line = capture(&AccessLogEntry::from_request(&claims, &parts));

        assert_eq!(line["target"], ACCESS_TARGET);
        assert_eq!(line["fields"]["client_id"], claims.sub.to_string());
        assert_eq!(line["fields"]["client_name"], "mail-poller");
        assert_eq!(line["fields"]["method"], "POST");
        assert_eq!(line["fields"]["path"], "/api/v1/memories");
        assert_eq!(line["fields"]["access"], "write");
    }

    /// The deployed directive must actually let these lines through, or the
    /// inventory is silent in the one place it matters.
    #[test]
    fn deployed_rust_log_directive_enables_the_access_target() {
        let claims = claims();
        let parts = parts(Method::POST, "/api/v1/memories");
        let entry = AccessLogEntry::from_request(&claims, &parts);
        let output = capture_with_filter(&entry, DEPLOYED_RUST_LOG);

        assert!(
            output.contains(ACCESS_TARGET),
            "RUST_LOG={DEPLOYED_RUST_LOG} filtered out {ACCESS_TARGET}"
        );
    }

    /// The documented kill switch must silence the inventory and nothing else.
    #[test]
    fn documented_kill_switch_silences_only_the_access_target() {
        let claims = claims();
        let parts = parts(Method::POST, "/api/v1/memories");
        let entry = AccessLogEntry::from_request(&claims, &parts);
        let kill_switch = format!("{DEPLOYED_RUST_LOG},{ACCESS_TARGET}=off");

        assert!(
            capture_with_filter(&entry, &kill_switch).trim().is_empty(),
            "kill switch {kill_switch} should suppress the access line"
        );
        assert!(
            kill_switch.contains("tower_http=info"),
            "the kill switch must retain every other deployed directive"
        );
    }

    #[test]
    fn emit_never_logs_scopes_or_token_material() {
        let claims = claims();
        let parts = parts(Method::GET, "/api/v1/memories");
        let line = capture(&AccessLogEntry::from_request(&claims, &parts)).to_string();

        assert!(
            !line.contains("scopes"),
            "access line leaked scopes: {line}"
        );
        assert!(
            !line.contains("Bearer"),
            "access line leaked a token: {line}"
        );
    }
}
