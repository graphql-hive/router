use ntex::{
    http::{HeaderMap, Method},
    url::Url,
    web::HttpRequest,
};

/// The parts of a request the pipeline reads: method, URI and headers.
///
/// Lets the pipeline run without an `HttpRequest`, which is an `Rc` (not `Send`) and doesn't
/// exist for operations that don't arrive over HTTP.
#[derive(Clone, Copy)]
pub struct RequestView<'a> {
    pub method: &'a Method,
    pub uri: &'a Url,
    pub headers: &'a HeaderMap,
}

impl<'a> From<&'a HttpRequest> for RequestView<'a> {
    #[inline]
    fn from(req: &'a HttpRequest) -> Self {
        Self {
            method: req.method(),
            uri: req.uri(),
            headers: req.headers(),
        }
    }
}
