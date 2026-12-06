//! For either helper, see [`Either`].

use std::{
    future::Future,
    mem,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_core::ready;
use pin_project_lite::pin_project;

use crate::{
    body::EitherBody,
    dev,
    types::{
        form::{FormConfig, DEFAULT_LIMIT as FORM_DEFAULT_LIMIT},
        json::{JsonConfig, DEFAULT_LIMIT as JSON_DEFAULT_LIMIT},
        payload::{
            bytes_extract_with_limit, PayloadConfig, DEFAULT_CONFIG_LIMIT as PAYLOAD_DEFAULT_LIMIT,
        },
    },
    web::{Form, Json},
    Error, FromRequest, HttpRequest, HttpResponse, Responder,
};

/// Combines two extractor or responder types into a single type.
///
/// # Extractor
/// Provides a mechanism for trying two extractors, a primary and a fallback. Useful for
/// "polymorphic payloads" where, for example, a form might be JSON or URL-encoded.
///
/// It is important to note that this extractor, by necessity, buffers the entire request payload
/// as part of its implementation. The buffer is bounded by the largest limit configured for the
/// branches it has to try. The `JsonConfig`, `FormConfig`, and `PayloadConfig` limits are all
/// considered, including their built-in defaults, so a body that fits at least one branch is not
/// rejected by pre-buffering before extraction starts. Each branch still enforces its own,
/// potentially tighter, limit while parsing the buffered body.
///
/// ```
/// use actix_web::{post, web, Either};
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct Info {
///     name: String,
/// }
///
/// // handler that accepts form as JSON or URL-encoded.
/// #[post("/")]
/// async fn index(form: Either<web::Json<Info>, web::Form<Info>>) -> String {
///     let name: String = match form {
///         Either::Left(json) => json.name.to_owned(),
///         Either::Right(form) => form.name.to_owned(),
///     };
///
///     format!("Welcome {}!", name)
/// }
/// ```
///
/// # Responder
/// It may be desirable to use a concrete type for a response with multiple branches. As long as
/// both types implement `Responder`, so will the `Either` type, enabling it to be used as a
/// handler's return type.
///
/// All properties of a response are determined by the Responder branch returned.
///
/// ```
/// use actix_web::{get, Either, Error, HttpResponse};
///
/// #[get("/")]
/// async fn index() -> Either<&'static str, Result<HttpResponse, Error>> {
///     if 1 == 2 {
///         // respond with Left variant
///         Either::Left("Bad data")
///     } else {
///         // respond with Right variant
///         Either::Right(
///             Ok(HttpResponse::Ok()
///                 .content_type(mime::TEXT_HTML)
///                 .body("<p>Hello!</p>"))
///         )
///     }
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub enum Either<L, R> {
    /// A value of type `L`.
    Left(L),

    /// A value of type `R`.
    Right(R),
}

impl<T> Either<Form<T>, Json<T>> {
    pub fn into_inner(self) -> T {
        match self {
            Either::Left(form) => form.into_inner(),
            Either::Right(form) => form.into_inner(),
        }
    }
}

impl<T> Either<Json<T>, Form<T>> {
    pub fn into_inner(self) -> T {
        match self {
            Either::Left(form) => form.into_inner(),
            Either::Right(form) => form.into_inner(),
        }
    }
}

#[cfg(test)]
impl<L, R> Either<L, R> {
    pub(self) fn unwrap_left(self) -> L {
        match self {
            Either::Left(data) => data,
            Either::Right(_) => {
                panic!("Cannot unwrap Left branch; Either contains an R type")
            }
        }
    }

    pub(self) fn unwrap_right(self) -> R {
        match self {
            Either::Left(_) => {
                panic!("Cannot unwrap Right branch; Either contains an L type")
            }
            Either::Right(data) => data,
        }
    }
}

/// See [here](#responder) for example of usage as a handler return type.
impl<L, R> Responder for Either<L, R>
where
    L: Responder,
    R: Responder,
{
    type Body = EitherBody<L::Body, R::Body>;

    fn respond_to(self, req: &HttpRequest) -> HttpResponse<Self::Body> {
        match self {
            Either::Left(a) => a.respond_to(req).map_into_left_body(),
            Either::Right(b) => b.respond_to(req).map_into_right_body(),
        }
    }
}

/// A composite error resulting from failure to extract an `Either<L, R>`.
///
/// The implementation of `Into<actix_web::Error>` will return the payload buffering error or the
/// error from the primary extractor. To access the fallback error, use a match clause.
#[derive(Debug)]
pub enum EitherExtractError<L, R> {
    /// Error from payload buffering, such as exceeding payload max size limit.
    Bytes(Error),

    /// Error from primary and fallback extractors.
    Extract(L, R),
}

impl<L, R> From<EitherExtractError<L, R>> for Error
where
    L: Into<Error>,
    R: Into<Error>,
{
    fn from(err: EitherExtractError<L, R>) -> Error {
        match err {
            EitherExtractError::Bytes(err) => err,
            EitherExtractError::Extract(a_err, _b_err) => a_err.into(),
        }
    }
}

/// See [here](#extractor) for example of usage as an extractor.
impl<L, R> FromRequest for Either<L, R>
where
    L: FromRequest + 'static,
    R: FromRequest + 'static,
{
    type Error = EitherExtractError<L::Error, R::Error>;
    type Future = EitherExtractFut<L, R>;

    fn from_request(req: &HttpRequest, payload: &mut dev::Payload) -> Self::Future {
        EitherExtractFut {
            req: req.clone(),
            state: EitherExtractState::Bytes {
                bytes: bytes_extract_with_limit(req, payload, buffering_limit(req)),
            },
        }
    }
}

/// Calculates the maximum payload size that may need to be buffered before either branch can be
/// tried.
///
/// The whole body has to be read once, up-front, so that it can be fed to each branch in turn.
/// Using the largest of the relevant configured limits ensures the pre-buffering never rejects a
/// body that one of the branches would have accepted. The branches still enforce their own,
/// potentially tighter, limits when they parse the buffered bytes.
fn buffering_limit(req: &HttpRequest) -> usize {
    fn configured_limit<C: 'static>(
        req: &HttpRequest,
        default_limit: usize,
        limit_value: impl FnOnce(&C) -> usize,
    ) -> usize {
        req.app_data::<C>()
            .or_else(|| req.app_data::<crate::web::Data<C>>().map(|data| data.as_ref()))
            .map(limit_value)
            .unwrap_or(default_limit)
    }

    [
        configured_limit::<JsonConfig>(req, JSON_DEFAULT_LIMIT, JsonConfig::limit_value),
        configured_limit::<FormConfig>(req, FORM_DEFAULT_LIMIT, FormConfig::limit_value),
        configured_limit::<PayloadConfig>(req, PAYLOAD_DEFAULT_LIMIT, PayloadConfig::limit_value),
    ]
    .into_iter()
    .max()
    .unwrap()
}

pin_project! {
    pub struct EitherExtractFut<L, R>
    where
        R: FromRequest,
        L: FromRequest,
    {
        req: HttpRequest,
        #[pin]
        state: EitherExtractState<L, R>,
    }
}

pin_project! {
    #[project = EitherExtractProj]
    pub enum EitherExtractState<L, R>
    where
        L: FromRequest,
        R: FromRequest,
    {
        Bytes {
            #[pin]
            bytes: <Bytes as FromRequest>::Future,
        },
        Left {
            #[pin]
            left: L::Future,
            fallback: Bytes,
        },
        Right {
            #[pin]
            right: R::Future,
            left_err: Option<L::Error>,
        },
    }
}

impl<R, RF, RE, L, LF, LE> Future for EitherExtractFut<L, R>
where
    L: FromRequest<Future = LF, Error = LE>,
    R: FromRequest<Future = RF, Error = RE>,
    LF: Future<Output = Result<L, LE>> + 'static,
    RF: Future<Output = Result<R, RE>> + 'static,
    LE: Into<Error>,
    RE: Into<Error>,
{
    type Output = Result<Either<L, R>, EitherExtractError<LE, RE>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let ready = loop {
            let next = match this.state.as_mut().project() {
                EitherExtractProj::Bytes { bytes } => {
                    let res = ready!(bytes.poll(cx));
                    match res {
                        Ok(bytes) => {
                            let fallback = bytes.clone();
                            let left = L::from_request(this.req, &mut dev::Payload::from(bytes));
                            EitherExtractState::Left { left, fallback }
                        }
                        Err(err) => break Err(EitherExtractError::Bytes(err)),
                    }
                }
                EitherExtractProj::Left { left, fallback } => {
                    let res = ready!(left.poll(cx));
                    match res {
                        Ok(extracted) => break Ok(Either::Left(extracted)),
                        Err(left_err) => {
                            let right = R::from_request(
                                this.req,
                                &mut dev::Payload::from(mem::take(fallback)),
                            );
                            EitherExtractState::Right {
                                left_err: Some(left_err),
                                right,
                            }
                        }
                    }
                }
                EitherExtractProj::Right { right, left_err } => {
                    let res = ready!(right.poll(cx));
                    match res {
                        Ok(data) => break Ok(Either::Right(data)),
                        Err(err) => {
                            break Err(EitherExtractError::Extract(left_err.take().unwrap(), err));
                        }
                    }
                }
            };
            this.state.set(next);
        };
        Poll::Ready(ready)
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::{http::StatusCode, test::TestRequest};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct TestForm {
        hello: String,
    }

    #[tokio::test(flavor = "local")]
    async fn test_either_extract_first_try() {
        let (req, mut pl) = TestRequest::default()
            .set_form(TestForm {
                hello: "world".to_owned(),
            })
            .to_http_parts();

        let form = Either::<Form<TestForm>, Json<TestForm>>::from_request(&req, &mut pl)
            .await
            .unwrap()
            .unwrap_left()
            .into_inner();
        assert_eq!(&form.hello, "world");
    }

    #[tokio::test(flavor = "local")]
    async fn test_either_extract_fallback() {
        let (req, mut pl) = TestRequest::default()
            .set_json(TestForm {
                hello: "world".to_owned(),
            })
            .to_http_parts();

        let form = Either::<Form<TestForm>, Json<TestForm>>::from_request(&req, &mut pl)
            .await
            .unwrap()
            .unwrap_right()
            .into_inner();
        assert_eq!(&form.hello, "world");
    }

    #[tokio::test(flavor = "local")]
    async fn test_either_extract_recursive_fallback() {
        let (req, mut pl) = TestRequest::default()
            .set_payload(Bytes::from_static(b"!@$%^&*()"))
            .to_http_parts();

        let payload =
            Either::<Either<Form<TestForm>, Json<TestForm>>, Bytes>::from_request(&req, &mut pl)
                .await
                .unwrap()
                .unwrap_right();
        assert_eq!(&payload.as_ref(), &b"!@$%^&*()");
    }

    #[tokio::test(flavor = "local")]
    async fn test_either_extract_recursive_fallback_inner() {
        let (req, mut pl) = TestRequest::default()
            .set_json(TestForm {
                hello: "world".to_owned(),
            })
            .to_http_parts();

        let form =
            Either::<Either<Form<TestForm>, Json<TestForm>>, Bytes>::from_request(&req, &mut pl)
                .await
                .unwrap()
                .unwrap_left()
                .unwrap_right()
                .into_inner();
        assert_eq!(&form.hello, "world");
    }

    #[tokio::test(flavor = "local")]
    async fn test_either_allows_body_larger_than_payload_default_limit() {
        // 800 KiB exceeds the 256 KiB `PayloadConfig` default used for pre-buffering, but fits
        // the 2 MiB JSON limit of the primary branch.
        let body = serde_json::to_vec(&serde_json::json!({
            "hello": "x".repeat(800 * 1024)
        }))
        .unwrap();
        assert!(body.len() > 256 * 1024);

        let (req, mut pl) = TestRequest::default()
            .insert_header(("Content-Type", "application/json"))
            .set_payload(Bytes::from(body))
            .to_http_parts();

        let form = Either::<Json<TestForm>, Form<TestForm>>::from_request(&req, &mut pl)
            .await
            .unwrap()
            .unwrap_left()
            .into_inner();
        assert_eq!(form.hello.len(), 800 * 1024);
    }

    #[tokio::test(flavor = "local")]
    async fn test_either_rejects_body_exceeding_all_branch_limits() {
        let body = vec![b'a'; 256 * 1024 + 1];

        let (req, mut pl) = TestRequest::default()
            .insert_header(("Content-Type", "application/json"))
            .app_data(JsonConfig::default().limit(128 * 1024))
            .app_data(FormConfig::default().limit(128 * 1024))
            .app_data(PayloadConfig::default().limit(64 * 1024))
            .set_payload(Bytes::from(body))
            .to_http_parts();

        let err = Either::<Json<TestForm>, Form<TestForm>>::from_request(&req, &mut pl)
            .await
            .err()
            .unwrap();

        match err {
            EitherExtractError::Bytes(err) => assert_eq!(
                err.as_response_error().status_code(),
                StatusCode::PAYLOAD_TOO_LARGE
            ),
            EitherExtractError::Extract(..) => panic!("buffering should fail with a 413"),
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_either_buffering_uses_max_configured_branch_limit() {
        // A body between the two branch limits must still be buffered so both branches get a
        // chance to reject it based on parsing rather than an early size error.
        let body = vec![b'x'; 200 * 1024];

        let (req, mut pl) = TestRequest::default()
            .insert_header(("Content-Type", "application/json"))
            .app_data(JsonConfig::default().limit(256 * 1024))
            .app_data(FormConfig::default().limit(64 * 1024))
            .set_payload(Bytes::from(body))
            .to_http_parts();

        let err = Either::<Json<TestForm>, Form<TestForm>>::from_request(&req, &mut pl)
            .await
            .err()
            .unwrap();

        assert!(matches!(err, EitherExtractError::Extract(..)));
    }

    #[tokio::test(flavor = "local")]
    async fn test_either_branch_still_enforces_its_own_tighter_limit() {
        // Buffering accepts up to the largest branch limit, but a branch whose own limit is
        // exceeded must surface its extraction error rather than silently accepting the body.
        let body = serde_json::to_vec(&serde_json::json!({
            "hello": "x".repeat(100 * 1024)
        }))
        .unwrap();

        let (req, mut pl) = TestRequest::default()
            .insert_header(("Content-Type", "application/json"))
            .app_data(JsonConfig::default().limit(64 * 1024))
            .app_data(FormConfig::default().limit(128 * 1024))
            .set_payload(Bytes::from(body))
            .to_http_parts();

        let err = Either::<Json<TestForm>, Form<TestForm>>::from_request(&req, &mut pl)
            .await
            .err()
            .unwrap();

        match err {
            EitherExtractError::Extract(json_err, _) => assert_eq!(
                json_err.as_response_error().status_code(),
                StatusCode::PAYLOAD_TOO_LARGE
            ),
            EitherExtractError::Bytes(..) => panic!("body fits the buffer; branch limits apply"),
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_either_content_type_mismatch_still_falls_back() {
        // A small form body with a media type the primary JSON branch rejects must fall through
        // to the form branch instead of being confused with a size error.
        let (req, mut pl) = TestRequest::default()
            .set_form(TestForm {
                hello: "world".to_owned(),
            })
            .to_http_parts();

        let form = Either::<Json<TestForm>, Form<TestForm>>::from_request(&req, &mut pl)
            .await
            .unwrap()
            .unwrap_right()
            .into_inner();
        assert_eq!(&form.hello, "world");
    }

    #[cfg(feature = "__compress")]
    #[tokio::test(flavor = "local")]
    async fn test_either_decompressed_body_is_still_size_bounded() {
        use std::io::Write;

        use flate2::{write::GzEncoder, Compression};

        // A small compressed payload that expands well past every configured branch limit. The
        // decompression layer must enforce the buffering limit so raising the pre-buffer cap does
        // not allow a compression bomb to be fully buffered.
        let decoded = vec![b'x'; 512 * 1024];
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&decoded).unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < decoded.len());

        let (req, mut pl) = TestRequest::default()
            .insert_header(("Content-Type", "application/json"))
            .insert_header(("Content-Encoding", "gzip"))
            .app_data(JsonConfig::default().limit(128 * 1024))
            .app_data(FormConfig::default().limit(128 * 1024))
            .set_payload(Bytes::from(compressed))
            .to_http_parts();

        let err = Either::<Json<TestForm>, Form<TestForm>>::from_request(&req, &mut pl)
            .await
            .err()
            .unwrap();

        match err {
            EitherExtractError::Bytes(err) => assert_eq!(
                err.as_response_error().status_code(),
                StatusCode::PAYLOAD_TOO_LARGE
            ),
            EitherExtractError::Extract(..) => panic!("decompressed body should hit the 413 limit"),
        }
    }
}
