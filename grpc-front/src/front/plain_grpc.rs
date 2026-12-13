//! Keeping a service off everything but plain gRPC.

use futures::TryFutureExt;
use std::task::{Context, Poll};
use tonic::body::Body;
use tonic::codegen::http::{
    HeaderValue, Request, Response, StatusCode, Version, header::CONTENT_TYPE,
};
use tonic::codegen::{Body as HttpBody, Bytes};
use tonic::server::NamedService;
use tower::Service;

/// Answers 415 to requests that are not plain gRPC (HTTP/2 with a gRPC
/// content type), including gRPC-Web.
///
/// Leaving a service out of gRPC-Web is not enough to keep browsers away:
/// tonic does not check the content type, so on a server that accepts
/// HTTP/1.1 (for gRPC-Web) a browser's `text/plain` POST, which needs no
/// preflight, would reach the handler, and CORS only hides the response.
/// Behind a TLS proxy that speaks HTTP/2 to the server the same applies.
/// HTTP/1.1 is refused even with a gRPC content type: a page that reaches
/// the server through DNS rebinding is same-origin to the browser, so it can
/// send any content type, but only over HTTP/1.1 on a cleartext port.
#[derive(Debug, Clone)]
pub(crate) struct RequirePlainGrpc<S> {
    inner: S,
}

pub(crate) fn require_plain_grpc<S>(inner: S) -> RequirePlainGrpc<S> {
    RequirePlainGrpc { inner }
}

impl<S: NamedService> NamedService for RequirePlainGrpc<S> {
    const NAME: &'static str = S::NAME;
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type IntoBody<ResBody> = fn(Response<ResBody>) -> Response<Body>;

impl<S, B, ResBody> Service<Request<B>> for RequirePlainGrpc<S>
where
    S: Service<Request<B>, Response = Response<ResBody>>,
    ResBody: HttpBody<Data = Bytes> + Send + 'static,
    ResBody::Error: Into<BoxError>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = futures::future::Either<
        futures::future::MapOk<S::Future, IntoBody<ResBody>>,
        std::future::Ready<Result<Self::Response, Self::Error>>,
    >;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<B>) -> Self::Future {
        if req.version() == Version::HTTP_2 && is_grpc_content_type(req.headers().get(CONTENT_TYPE))
        {
            // The inner service's body type differs by layer (e.g. the
            // interceptor's), so it is boxed into one type with the 415.
            let into_body: IntoBody<ResBody> = |res| res.map(Body::new);
            futures::future::Either::Left(self.inner.call(req).map_ok(into_body))
        } else {
            let mut res = Response::new(Body::empty());
            *res.status_mut() = StatusCode::UNSUPPORTED_MEDIA_TYPE;
            futures::future::Either::Right(std::future::ready(Ok(res)))
        }
    }
}

/// `application/grpc`, optionally followed by `+codec` or `;parameters`.
fn is_grpc_content_type(content_type: Option<&HeaderValue>) -> bool {
    content_type
        .and_then(|value| value.as_bytes().strip_prefix(b"application/grpc"))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"+") || rest.starts_with(b";"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    #[derive(Clone)]
    struct Ok200;

    impl Service<Request<Body>> for Ok200 {
        type Response = Response<Body>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Response<Body>, Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: Request<Body>) -> Self::Future {
            std::future::ready(Ok(Response::new(Body::empty())))
        }
    }

    async fn status_for(content_type: Option<&str>) -> StatusCode {
        status_over(Version::HTTP_2, content_type).await
    }

    async fn status_over(version: Version, content_type: Option<&str>) -> StatusCode {
        let mut request = Request::new(Body::empty());
        *request.version_mut() = version;
        if let Some(content_type) = content_type {
            request
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_str(content_type).unwrap());
        }
        require_plain_grpc(Ok200)
            .call(request)
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn plain_grpc_passes() {
        for content_type in [
            "application/grpc",
            "application/grpc+proto",
            "application/grpc;charset=utf-8",
        ] {
            assert_eq!(
                status_for(Some(content_type)).await,
                StatusCode::OK,
                "{content_type}"
            );
        }
    }

    #[tokio::test]
    async fn grpc_web_and_browser_requests_are_refused() {
        for content_type in [
            Some("application/grpc-web"),
            Some("application/grpc-web+proto"),
            Some("application/grpc-web-text"),
            Some("text/plain"),
            Some("application/grpcx"),
            None,
        ] {
            assert_eq!(
                status_for(content_type).await,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{content_type:?}"
            );
        }
    }

    #[tokio::test]
    async fn grpc_over_http1_is_refused() {
        for version in [Version::HTTP_10, Version::HTTP_11] {
            assert_eq!(
                status_over(version, Some("application/grpc")).await,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{version:?}"
            );
        }
    }
}
