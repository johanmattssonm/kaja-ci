use gloo_net::http::{Request, RequestBuilder, Response};

pub async fn bootstrap_session() {}

pub async fn session_key() -> Option<String> {
    None
}

pub async fn with_auth_header(request: RequestBuilder) -> RequestBuilder {
    request
}

pub async fn get(url: &str) -> Result<Response, gloo_net::Error> {
    Request::get(url).send().await
}

pub async fn post(url: &str) -> Result<Response, gloo_net::Error> {
    Request::post(url).send().await
}
