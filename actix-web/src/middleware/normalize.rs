//! For middleware documentation, see [`NormalizePath`].

use actix_http::uri::{PathAndQuery, Uri};
use actix_http::HttpMessage;
use actix_router::Url;
use actix_service::{Service, Transform};
#[expect(deprecated, reason = "preserve the public ready future type")]
use actix_utils::future::{ready, Ready};
use bytes::Bytes;
use std::cell::RefCell;

use crate::{
    service::{ServiceRequest, ServiceResponse},
    Error,
};

fn build_byte_index_map(old_path: &str, new_path: &str) -> Vec<u16> {
    let old_path = old_path.as_bytes();
    let new_path = new_path.as_bytes();

    let mut map = Vec::with_capacity(old_path.len() + 1);
    map.push(0);

    let mut old_idx = 0usize;
    let mut new_idx = 0usize;

    while old_idx < old_path.len() {
        if new_idx < new_path.len() && old_path[old_idx] == new_path[new_idx] {
            new_idx += 1;
        }

        old_idx += 1;
        map.push(new_idx.min(u16::MAX as usize) as u16);
    }

    map
}

/// Merges consecutive slashes into a single slash without allocating when nothing changes.
///
/// Returns a borrow of `path` when it already contains no consecutive slashes, otherwise an
/// owned, normalized copy. Percent-encoded bytes and every non-slash byte are copied verbatim.
fn merge_slashes(path: &str) -> std::borrow::Cow<'_, str> {
    let bytes = path.as_bytes();

    let mut idx = 0;
    while idx + 1 < bytes.len() {
        if bytes[idx] == b'/' && bytes[idx + 1] == b'/' {
            let mut normalized = String::with_capacity(path.len());
            normalized.push_str(&path[..=idx]);

            let mut rest = idx + 1;
            while rest < bytes.len() {
                if bytes[rest] == b'/' {
                    // Drop every slash in this run; the preceding slash was already pushed.
                    while rest < bytes.len() && bytes[rest] == b'/' {
                        rest += 1;
                    }
                } else {
                    let start = rest;
                    while rest < bytes.len() && bytes[rest] != b'/' {
                        rest += 1;
                    }
                    normalized.push_str(&path[start..rest]);

                    if rest < bytes.len() {
                        normalized.push('/');
                        rest += 1;
                    }
                }
            }

            return std::borrow::Cow::Owned(normalized);
        }

        idx += 1;
    }

    std::borrow::Cow::Borrowed(path)
}

/// The original, unmodified path-and-query of a request as received from the client.
///
/// [`NormalizePath`] rewrites the request URI so that routing, signature verification and audit
/// logging all observe one canonical path. When normalization changes the path, the client's
/// original path-and-query is preserved in the request's extensions under this type. It is only
/// inserted when normalization actually changes the path, so already-canonical requests carry no
/// extra state.
///
/// The contained string includes the path and, when present, the raw query string, matching what
/// the client sent on the wire. Use [`OriginalPath::as_str`] or the
/// [`Deref`](std::ops::Deref) implementation to read it.
#[derive(Debug, Clone)]
pub struct OriginalPath(pub String);

impl OriginalPath {
    /// Returns the original path-and-query exactly as received from the client.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for OriginalPath {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Determines the behavior of the [`NormalizePath`] middleware.
///
/// The default is `TrailingSlash::Trim`.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default)]
pub enum TrailingSlash {
    /// Trim trailing slashes from the end of the path.
    ///
    /// Using this will require all routes to omit trailing slashes for them to be accessible.
    #[default]
    Trim,

    /// Only merge any present multiple trailing slashes.
    ///
    /// This option provides the best compatibility with behavior in actix-web v2.0.
    MergeOnly,

    /// Always add a trailing slash to the end of the path.
    ///
    /// Using this will require all routes have a trailing slash for them to be accessible.
    Always,
}

/// Middleware for normalizing a request's path so that routes can be matched more flexibly.
///
/// # Normalization Steps
/// - Merges consecutive slashes into one. (For example, `/path//one` always becomes `/path/one`.)
/// - Appends a trailing slash if one is not present, removes one if present, or keeps trailing
///   slashes as-is, depending on which [`TrailingSlash`] variant is supplied
///   to [`new`](NormalizePath::new()).
///
/// # Default Behavior
/// The default constructor chooses to strip trailing slashes from the end of paths with them
/// ([`TrailingSlash::Trim`]). The implication is that route definitions should be defined without
/// trailing slashes or else they will be inaccessible (or vice versa when using the
/// `TrailingSlash::Always` behavior), as shown in the example tests below.
///
/// # Examples
/// ```
/// use actix_web::{web, middleware, App};
///
/// # actix_web::rt::System::new().block_on(async {
/// let app = App::new()
///     .wrap(middleware::NormalizePath::trim())
///     .route("/test", web::get().to(|| async { "test" }))
///     .route("/unmatchable/", web::get().to(|| async { "unmatchable" }));
///
/// use actix_web::http::StatusCode;
/// use actix_web::test::{call_service, init_service, TestRequest};
///
/// let app = init_service(app).await;
///
/// let req = TestRequest::with_uri("/test").to_request();
/// let res = call_service(&app, req).await;
/// assert_eq!(res.status(), StatusCode::OK);
///
/// let req = TestRequest::with_uri("/test/").to_request();
/// let res = call_service(&app, req).await;
/// assert_eq!(res.status(), StatusCode::OK);
///
/// let req = TestRequest::with_uri("/unmatchable").to_request();
/// let res = call_service(&app, req).await;
/// assert_eq!(res.status(), StatusCode::NOT_FOUND);
///
/// let req = TestRequest::with_uri("/unmatchable/").to_request();
/// let res = call_service(&app, req).await;
/// assert_eq!(res.status(), StatusCode::NOT_FOUND);
/// # })
/// ```
#[derive(Debug, Clone, Copy)]
pub struct NormalizePath(TrailingSlash);

impl Default for NormalizePath {
    fn default() -> Self {
        log::warn!(
            "`NormalizePath::default()` is deprecated. The default trailing slash behavior changed \
            in v4 from `Always` to `Trim`. Update your call to `NormalizePath::new(...)`."
        );

        Self(TrailingSlash::Trim)
    }
}

impl NormalizePath {
    /// Create new `NormalizePath` middleware with the specified trailing slash style.
    pub fn new(trailing_slash_style: TrailingSlash) -> Self {
        Self(trailing_slash_style)
    }

    /// Constructs a new `NormalizePath` middleware with [trim](TrailingSlash::Trim) semantics.
    ///
    /// Use this instead of `NormalizePath::default()` to avoid deprecation warning.
    pub fn trim() -> Self {
        Self::new(TrailingSlash::Trim)
    }
}

#[expect(deprecated, reason = "preserve the public ready future type")]
impl<S, B> Transform<S, ServiceRequest> for NormalizePath
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    S::Future: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type Transform = NormalizePathNormalization<S>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(NormalizePathNormalization {
            service,
            scratch: RefCell::new(String::new()),
            trailing_slash_behavior: self.0,
        }))
    }
}

pub struct NormalizePathNormalization<S> {
    service: S,
    scratch: RefCell<String>,
    trailing_slash_behavior: TrailingSlash,
}

impl<S, B> Service<ServiceRequest> for NormalizePathNormalization<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    S::Future: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type Future = S::Future;

    actix_service::forward_ready!(service);

    fn call(&self, mut req: ServiceRequest) -> Self::Future {
        // Borrowed for the whole function; the URI is only mutated later, after this is last used.
        let original_path = req.head().uri.path();

        // An empty path here means that the URI has no valid path. We skip normalization in this
        // case, because adding a path can make the URI invalid
        if !original_path.is_empty() {
            // Either adds a string to the end (duplicates will be removed anyways) or trims all
            // slashes from the end
            let trimmed: std::borrow::Cow<'_, str> = match self.trailing_slash_behavior {
                TrailingSlash::Always => {
                    if original_path.ends_with('/') {
                        original_path.into()
                    } else {
                        let mut buf = self.scratch.borrow_mut();
                        buf.clear();
                        buf.reserve(original_path.len() + 1);
                        buf.push_str(original_path);
                        buf.push('/');
                        std::borrow::Cow::Owned(buf.clone())
                    }
                }
                TrailingSlash::MergeOnly => original_path.into(),
                TrailingSlash::Trim => original_path.trim_end_matches('/').into(),
            };

            // normalize multiple /'s to one /
            let path = merge_slashes(&trimmed);

            // Ensure root paths are still resolvable. If resulting path is blank after previous
            // step it means the path was one or more slashes. Reduce to single slash.
            let path: &str = if path.is_empty() { "/" } else { path.as_ref() };

            // Check whether the path has been changed
            //
            // This check was previously implemented as string length comparison
            //
            // That approach fails when a trailing slash is added,
            // and a duplicate slash is removed,
            // since the length of the strings remains the same
            //
            // For example, the path "/v1//s" will be normalized to "/v1/s/"
            // Both of the paths have the same length,
            // so the change can not be deduced from the length comparison
            if path != original_path {
                // Preserve the client's wire path-and-query exactly once so signature verification
                // and audit logging can correlate with the canonical path used for routing. An
                // outer (e.g. App-level) NormalizePath wins when middleware is nested.
                if !req.extensions().contains::<OriginalPath>() {
                    if let Some(original) = req.head().uri.path_and_query() {
                        req.extensions_mut()
                            .insert(OriginalPath(original.as_str().to_owned()));
                    }
                }

                let reindex = build_byte_index_map(original_path, path);
                let mut parts = req.head().uri.clone().into_parts();
                let query = parts.path_and_query.as_ref().and_then(|pq| pq.query());

                let path_bytes = {
                    let mut buf = self.scratch.borrow_mut();
                    buf.clear();
                    buf.reserve(path.len() + query.map(|q| q.len() + 1).unwrap_or(0));
                    buf.push_str(path);
                    if let Some(query) = query {
                        buf.push('?');
                        buf.push_str(query);
                    }
                    Bytes::copy_from_slice(buf.as_bytes())
                };
                let path = path_bytes;
                parts.path_and_query = Some(PathAndQuery::from_maybe_shared(path).unwrap());

                let uri = Uri::from_parts(parts).unwrap();
                req.match_info_mut()
                    .update_with_reindex(Url::new(uri.clone()), |idx| {
                        let idx = usize::from(idx).min(reindex.len() - 1);
                        reindex[idx]
                    });
                req.head_mut().uri = uri;
            }
        }
        self.service.call(req)
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;

    use actix_http::StatusCode;
    use actix_service::IntoService;

    use super::*;
    use crate::{
        guard::fn_guard,
        test::{call_service, init_service, read_body, TestRequest},
        web, App, HttpMessage, HttpResponse,
    };

    #[test]
    fn merge_slashes_collapses_runs() {
        assert_eq!(merge_slashes("/v1/something"), "/v1/something");
        assert_eq!(merge_slashes("/v1//something"), "/v1/something");
        assert_eq!(merge_slashes("//v1////something"), "/v1/something");
        assert_eq!(merge_slashes("///"), "/");
        assert_eq!(merge_slashes("/a//b//c/"), "/a/b/c/");
        assert_eq!(merge_slashes("/a%2F//b"), "/a%2F/b");

        // No consecutive slashes => borrowed, zero-allocation fast path.
        assert!(matches!(
            merge_slashes("/v1/something"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(matches!(
            merge_slashes("/v1//x"),
            std::borrow::Cow::Owned(_)
        ));
    }

    #[tokio::test(flavor = "local")]
    async fn test_wrap() {
        let app = init_service(
            App::new()
                .wrap(NormalizePath::default())
                .service(web::resource("/").to(HttpResponse::Ok))
                .service(web::resource("/v1/something").to(HttpResponse::Ok))
                .service(
                    web::resource("/v2/something")
                        .guard(fn_guard(|ctx| ctx.head().uri.query() == Some("query=test")))
                        .to(HttpResponse::Ok),
                ),
        )
        .await;

        let test_uris = vec![
            "/",
            "/?query=test",
            "///",
            "/v1//something",
            "/v1//something////",
            "//v1/something",
            "//v1//////something",
            "/v2//something?query=test",
            "/v2//something////?query=test",
            "//v2/something?query=test",
            "//v2//////something?query=test",
        ];

        for uri in test_uris {
            let req = TestRequest::with_uri(uri).to_request();
            let res = call_service(&app, req).await;
            assert!(res.status().is_success(), "Failed uri: {}", uri);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn trim_trailing_slashes() {
        let app = init_service(
            App::new()
                .wrap(NormalizePath(TrailingSlash::Trim))
                .service(web::resource("/").to(HttpResponse::Ok))
                .service(web::resource("/v1/something").to(HttpResponse::Ok))
                .service(
                    web::resource("/v2/something")
                        .guard(fn_guard(|ctx| ctx.head().uri.query() == Some("query=test")))
                        .to(HttpResponse::Ok),
                ),
        )
        .await;

        let test_uris = vec![
            "/",
            "///",
            "/v1/something",
            "/v1/something/",
            "/v1/something////",
            "//v1//something",
            "//v1//something//",
            "/v2/something?query=test",
            "/v2/something/?query=test",
            "/v2/something////?query=test",
            "//v2//something?query=test",
            "//v2//something//?query=test",
        ];

        for uri in test_uris {
            let req = TestRequest::with_uri(uri).to_request();
            let res = call_service(&app, req).await;
            assert!(res.status().is_success(), "Failed uri: {}", uri);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn trim_root_trailing_slashes_with_query() {
        let app = init_service(
            App::new().wrap(NormalizePath(TrailingSlash::Trim)).service(
                web::resource("/")
                    .guard(fn_guard(|ctx| ctx.head().uri.query() == Some("query=test")))
                    .to(HttpResponse::Ok),
            ),
        )
        .await;

        let test_uris = vec!["/?query=test", "//?query=test", "///?query=test"];

        for uri in test_uris {
            let req = TestRequest::with_uri(uri).to_request();
            let res = call_service(&app, req).await;
            assert!(res.status().is_success(), "Failed uri: {}", uri);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn ensure_trailing_slash() {
        let app = init_service(
            App::new()
                .wrap(NormalizePath(TrailingSlash::Always))
                .service(web::resource("/").to(HttpResponse::Ok))
                .service(web::resource("/v1/something/").to(HttpResponse::Ok))
                .service(
                    web::resource("/v2/something/")
                        .guard(fn_guard(|ctx| ctx.head().uri.query() == Some("query=test")))
                        .to(HttpResponse::Ok),
                ),
        )
        .await;

        let test_uris = vec![
            "/",
            "///",
            "/v1/something",
            "/v1/something/",
            "/v1/something////",
            "//v1//something",
            "//v1//something//",
            "/v2/something?query=test",
            "/v2/something/?query=test",
            "/v2/something////?query=test",
            "//v2//something?query=test",
            "//v2//something//?query=test",
        ];

        for uri in test_uris {
            let req = TestRequest::with_uri(uri).to_request();
            let res = call_service(&app, req).await;
            assert!(res.status().is_success(), "Failed uri: {}", uri);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn ensure_root_trailing_slash_with_query() {
        let app = init_service(
            App::new()
                .wrap(NormalizePath(TrailingSlash::Always))
                .service(
                    web::resource("/")
                        .guard(fn_guard(|ctx| ctx.head().uri.query() == Some("query=test")))
                        .to(HttpResponse::Ok),
                ),
        )
        .await;

        let test_uris = vec!["/?query=test", "//?query=test", "///?query=test"];

        for uri in test_uris {
            let req = TestRequest::with_uri(uri).to_request();
            let res = call_service(&app, req).await;
            assert!(res.status().is_success(), "Failed uri: {}", uri);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn keep_trailing_slash_unchanged() {
        let app = init_service(
            App::new()
                .wrap(NormalizePath(TrailingSlash::MergeOnly))
                .service(web::resource("/").to(HttpResponse::Ok))
                .service(web::resource("/v1/something").to(HttpResponse::Ok))
                .service(web::resource("/v1/").to(HttpResponse::Ok))
                .service(
                    web::resource("/v2/something")
                        .guard(fn_guard(|ctx| ctx.head().uri.query() == Some("query=test")))
                        .to(HttpResponse::Ok),
                ),
        )
        .await;

        let tests = vec![
            ("/", true), // root paths should still work
            ("/?query=test", true),
            ("///", true),
            ("/v1/something////", false),
            ("/v1/something/", false),
            ("//v1//something", true),
            ("/v1/", true),
            ("/v1", false),
            ("/v1////", true),
            ("//v1//", true),
            ("///v1", false),
            ("/v2/something?query=test", true),
            ("/v2/something/?query=test", false),
            ("/v2/something//?query=test", false),
            ("//v2//something?query=test", true),
        ];

        for (uri, success) in tests {
            let req = TestRequest::with_uri(uri).to_request();
            let res = call_service(&app, req).await;
            assert_eq!(res.status().is_success(), success, "Failed uri: {}", uri);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn scope_dynamic_tail_path_is_reindexed() {
        async fn handler(path: web::Path<String>) -> HttpResponse {
            HttpResponse::Ok().body(path.into_inner())
        }

        let app = init_service(
            App::new().service(
                web::scope("{tail:.*}")
                    .wrap(NormalizePath::trim())
                    .default_service(web::to(handler)),
            ),
        )
        .await;

        let req = TestRequest::with_uri("/uaie//iuaei").to_request();
        let res = call_service(&app, req).await;

        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(read_body(res).await, Bytes::from_static(b"uaie/iuaei"));
    }

    #[tokio::test(flavor = "local")]
    async fn scope_static_prefix_skip_is_reindexed() {
        let app = init_service(
            App::new().service(
                web::scope("/api")
                    .wrap(NormalizePath::trim())
                    .service(web::resource("/v1").to(HttpResponse::Ok)),
            ),
        )
        .await;

        let req = TestRequest::with_uri("/api//v1").to_request();
        let res = call_service(&app, req).await;

        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn no_path() {
        let app = init_service(
            App::new()
                .wrap(NormalizePath::default())
                .service(web::resource("/").to(HttpResponse::Ok)),
        )
        .await;

        // This URI will be interpreted as an authority form, i.e. there is no path nor scheme
        // (https://www.rfc-editor.org/info/rfc7230/#section-5.3.3)
        let req = TestRequest::with_uri("eh").to_request();
        let res = call_service(&app, req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_in_place_normalization() {
        let srv = |req: ServiceRequest| {
            assert_eq!("/v1/something", req.path());
            ready(Ok(req.into_response(HttpResponse::Ok().finish())))
        };

        let normalize = NormalizePath::default()
            .new_transform(srv.into_service())
            .await
            .unwrap();

        let test_uris = vec![
            "/v1//something////",
            "///v1/something",
            "//v1///something",
            "/v1//something",
        ];

        for uri in test_uris {
            let req = TestRequest::with_uri(uri).to_srv_request();
            let res = normalize.call(req).await.unwrap();
            assert!(res.status().is_success(), "Failed uri: {}", uri);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn should_normalize_nothing() {
        const URI: &str = "/v1/something";

        let srv = |req: ServiceRequest| {
            assert_eq!(URI, req.path());
            ready(Ok(req.into_response(HttpResponse::Ok().finish())))
        };

        let normalize = NormalizePath::default()
            .new_transform(srv.into_service())
            .await
            .unwrap();

        let req = TestRequest::with_uri(URI).to_srv_request();
        let res = normalize.call(req).await.unwrap();
        assert!(res.status().is_success());
    }

    #[tokio::test(flavor = "local")]
    async fn should_normalize_no_trail() {
        let srv = |req: ServiceRequest| {
            assert_eq!("/v1/something", req.path());
            ready(Ok(req.into_response(HttpResponse::Ok().finish())))
        };

        let normalize = NormalizePath::default()
            .new_transform(srv.into_service())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/v1/something/").to_srv_request();
        let res = normalize.call(req).await.unwrap();
        assert!(res.status().is_success());
    }

    #[tokio::test(flavor = "local")]
    async fn original_path_is_preserved_and_canonical_path_used() {
        let srv = |req: ServiceRequest| {
            // Routing/verification/audit all observe the single canonical path.
            assert_eq!(req.path(), "/v1/something");
            assert_eq!(req.uri().path(), "/v1/something");

            // The exact client wire value remains available for correlation.
            let original = req.extensions().get::<OriginalPath>().cloned().unwrap();
            assert_eq!(original.as_str(), "//v1//something////?sig=abc");
            assert_eq!(&*original, "//v1//something////?sig=abc");

            ready(Ok(req.into_response(HttpResponse::Ok().finish())))
        };

        let normalize = NormalizePath::trim()
            .new_transform(srv.into_service())
            .await
            .unwrap();

        let req = TestRequest::with_uri("//v1//something////?sig=abc").to_srv_request();
        let res = normalize.call(req).await.unwrap();
        assert!(res.status().is_success());
    }

    #[tokio::test(flavor = "local")]
    async fn canonical_request_carries_no_original_path() {
        let srv = |req: ServiceRequest| {
            assert_eq!(req.path(), "/v1/something");
            assert!(req.extensions().get::<OriginalPath>().is_none());
            ready(Ok(req.into_response(HttpResponse::Ok().finish())))
        };

        let normalize = NormalizePath::trim()
            .new_transform(srv.into_service())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/v1/something").to_srv_request();
        let res = normalize.call(req).await.unwrap();
        assert!(res.status().is_success());
    }

    #[tokio::test(flavor = "local")]
    async fn nested_normalize_records_original_only_once() {
        let app = init_service(
            App::new()
                .wrap(NormalizePath::trim())
                .service(
                    web::scope("/api")
                        .wrap(NormalizePath::trim())
                        .service(web::resource("/v1").to(
                            |req: crate::HttpRequest| {
                                let original =
                                    req.extensions().get::<OriginalPath>().unwrap().clone();
                                async move {
                                    // Outer middleware saw the client path first and wins.
                                    assert_eq!(original.as_str(), "/api//v1//");
                                    HttpResponse::Ok()
                                }
                            },
                        )),
                ),
        )
        .await;

        let req = TestRequest::with_uri("/api//v1//").to_request();
        let res = call_service(&app, req).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn replay_2000_interleaved_paths_all_canonical_and_consistent() {
        // Two routes, deliberately defined without trailing slashes (external shape unchanged).
        let app = init_service(
            App::new()
                .wrap(NormalizePath::trim())
                .service(
                    web::service("/v1/orders")
                        .finish(|req: ServiceRequest| ready(audit_ok(req, "/v1/orders"))),
                )
                .service(
                    web::service("/v2/items")
                        .finish(|req: ServiceRequest| ready(audit_ok(req, "/v2/items"))),
                ),
        )
        .await;

        // Several distinct client spellings that must all collapse onto one of the two routes.
        let spellings = [
            "/v1/orders",
            "/v1/orders/",
            "//v1//orders",
            "/v1////orders//",
            "//v1//orders////?sig=1",
            "/v2/items",
            "/v2/items/",
            "//v2//items",
            "/v2////items//",
            "//v2//items////?sig=2",
        ];

        for i in 0..2000 {
            let uri = spellings[i % spellings.len()];
            let req = TestRequest::with_uri(uri).to_request();
            let res = call_service(&app, req).await;
            assert_eq!(res.status(), StatusCode::OK, "replay failed uri: {uri}");
        }
    }

    // Mimics a downstream handler that verifies a signature against the path it sees and writes
    // an audit record. Asserts routing, verification and audit all use the identical canonical
    // path, while the client spelling is recoverable via `OriginalPath`.
    fn audit_ok(
        req: ServiceRequest,
        expected_canonical: &'static str,
    ) -> Result<ServiceResponse, Error> {
        assert_eq!(req.path(), expected_canonical);
        assert_eq!(req.uri().path(), expected_canonical);

        // The audit record's path component must equal the canonical routing path even when a
        // query string is present.
        assert_eq!(
            req.head().uri.path_and_query().unwrap().path(),
            expected_canonical,
            "audit path must be canonical too"
        );

        Ok(req.into_response(HttpResponse::Ok().finish()))
    }
}
