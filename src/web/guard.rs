//! Decides who may use the web interface.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::uri::Authority;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

const HEADERS: [(HeaderName, &str); 4] = [
    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (header::REFERRER_POLICY, "no-referrer"),
    (header::X_FRAME_OPTIONS, "DENY"),
    (
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; connect-src 'self'; img-src 'self'; style-src 'self'; script-src 'self'; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
    ),
];

pub struct Guard {
    /// Hashed, so that comparing them always takes the same time
    password: Option<[u8; 32]>,
    /// Name of a reverse proxy in front of us
    host: Option<String>,
}

impl Guard {
    pub fn new(password: Option<String>, host: Option<String>) -> Guard {
        Guard {
            password: password.map(|password| Sha256::digest(password).into()),
            host,
        }
    }

    fn is_authorized(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = self.password else {
            return true;
        };
        let given = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()?.strip_prefix("Basic "))
            .and_then(|encoded| STANDARD.decode(encoded).ok())
            .and_then(|decoded| {
                let colon = decoded.iter().position(|&byte| byte == b':')?;
                Some(<[u8; 32]>::from(Sha256::digest(&decoded[colon + 1..])))
            });
        given == Some(expected)
    }

    /// Any website can have its own name resolve to this computer, and would then be allowed to read our responses.
    /// Those don't know the password however.
    fn is_known_host(&self, host: Option<&Authority>) -> bool {
        if self.password.is_some() {
            return true;
        }
        let Some(host) = host.map(Authority::host) else {
            return false;
        };
        let address = host.trim_start_matches('[').trim_end_matches(']');
        let is_ours = self.host.as_ref().is_some_and(|ours| host.eq_ignore_ascii_case(ours));
        is_ours || host.eq_ignore_ascii_case("localhost") || address.parse::<IpAddr>().is_ok()
    }
}

/// Other websites may let browsers send requests to us, but only ones which look like a form. Anything else is only
/// sent if we'd agree to it.
fn is_same_site(headers: &HeaderMap, host: Option<&Authority>) -> bool {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok()?.split(';').next())
        .is_some_and(|content_type| content_type.trim().eq_ignore_ascii_case("application/json"));
    let is_same_origin = headers.get(header::ORIGIN).is_none_or(|origin| {
        let origin = origin.to_str().ok().and_then(|origin| origin.split_once("://"));
        origin.is_some_and(|(_, origin)| host.is_some_and(|host| host.as_str().eq_ignore_ascii_case(origin)))
    });
    is_json && is_same_origin
}

pub async fn check(State(guard): State<Arc<Guard>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok()?.parse::<Authority>().ok());
    let is_read = matches!(*request.method(), Method::GET | Method::HEAD);

    let mut response = if !guard.is_known_host(host.as_ref()) {
        let message = "Without a password, this is only available by IP address, as localhost, or as MUMZIC_WEB_HOST";
        (StatusCode::FORBIDDEN, message).into_response()
    } else if !guard.is_authorized(headers) {
        if headers.contains_key(header::AUTHORIZATION) {
            tokio::time::sleep(Duration::from_secs(1)).await; // slows down guessing
        }
        let challenge = [(header::WWW_AUTHENTICATE, "Basic realm=\"rumzic\", charset=\"UTF-8\"")];
        (StatusCode::UNAUTHORIZED, challenge, "The password is required").into_response()
    } else if !is_read && !is_same_site(headers, host.as_ref()) {
        (StatusCode::FORBIDDEN, "Requests from other websites aren't allowed").into_response()
    } else {
        next.run(request).await
    };
    for (name, value) in HEADERS {
        response.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    response
}
