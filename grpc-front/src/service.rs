pub mod error_handle;
pub mod function;
pub mod function_set;
pub mod job;
pub mod job_restore;
pub mod job_result;
pub mod job_status;
pub mod plugin;
pub mod runner;
pub mod validation;
pub mod worker;
pub mod worker_instance;

/// Trace the request without ever passing authentication metadata to a Debug renderer.
/// Keep only validated W3C parent context and a bounded route path so existing distributed
/// tracing remains linked. The borrowed body avoids cloning potentially large Worker arguments.
pub(crate) fn without_metadata<T>(request: &tonic::Request<T>) -> tonic::Request<&T> {
    let mut view = tonic::Request::new(request.get_ref());
    if let Some(parent) = request.metadata().get("traceparent")
        && parent.to_str().is_ok_and(valid_traceparent)
    {
        view.metadata_mut().insert("traceparent", parent.clone());
    }
    if let Some(path) = request.metadata().get("path")
        && path.to_str().is_ok_and(|path| {
            path.len() <= 256
                && path.starts_with('/')
                && path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_'))
        })
    {
        view.metadata_mut().insert("path", path.clone());
    }
    view
}

fn valid_traceparent(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 55
        && bytes[2] == b'-'
        && bytes[35] == b'-'
        && bytes[52] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 2 | 35 | 52) || byte.is_ascii_hexdigit())
}

pub const JOB_RESULT_HEADER_NAME: &str = "x-job-result-bin";
pub const JOB_ID_HEADER_NAME: &str = "x-job-id-bin";

// Shared-secret authentication: clients send the same value as the AUTH_TOKEN env var.
const AUTH_HEADER_KEY: &str = "jobworkerp-auth";

/// Compare without early exit so response timing does not reveal how much of the token matched.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

/// Checks the `jobworkerp-auth` header against `AUTH_TOKEN`.
/// Passes through when `AUTH_TOKEN` is unset, for backward compatibility.
/// The env var is read on every call so a changed token takes effect without restart.
#[allow(clippy::result_large_err)]
pub(crate) fn check_auth(metadata: &tonic::metadata::MetadataMap) -> Result<(), tonic::Status> {
    let Some(auth_token) = jobworkerp_base::auth_token_from_env() else {
        return Ok(());
    };
    match metadata
        .get(AUTH_HEADER_KEY)
        .and_then(|value| value.to_str().ok())
    {
        Some(token) if constant_time_eq(token.as_bytes(), auth_token.as_bytes()) => Ok(()),
        Some(_) => Err(tonic::Status::unauthenticated("Invalid auth token")),
        None => Err(tonic::Status::unauthenticated("Missing auth token")),
    }
}

/// tonic interceptor that protects a whole service with `AUTH_TOKEN`.
#[allow(clippy::result_large_err)]
pub(crate) fn auth_interceptor(
    request: tonic::Request<()>,
) -> Result<tonic::Request<()>, tonic::Status> {
    check_auth(request.metadata())?;
    Ok(request)
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use jobworkerp_base::AUTH_TOKEN_ENV_KEY;
    use std::sync::Mutex;

    // AUTH_TOKEN is process-global, so serialize the tests that touch it.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn with_token<R>(token: Option<&str>, f: impl FnOnce() -> R) -> R {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var(AUTH_TOKEN_ENV_KEY).ok();
        // SAFETY: access is serialized by ENV_LOCK within this module's tests.
        unsafe {
            match token {
                Some(v) => std::env::set_var(AUTH_TOKEN_ENV_KEY, v),
                None => std::env::remove_var(AUTH_TOKEN_ENV_KEY),
            }
        }
        let result = f();
        unsafe {
            match previous {
                Some(v) => std::env::set_var(AUTH_TOKEN_ENV_KEY, v),
                None => std::env::remove_var(AUTH_TOKEN_ENV_KEY),
            }
        }
        result
    }

    fn metadata_with(value: Option<&str>) -> tonic::metadata::MetadataMap {
        let mut m = tonic::metadata::MetadataMap::new();
        if let Some(v) = value {
            m.insert(AUTH_HEADER_KEY, v.parse().unwrap());
        }
        m
    }

    #[test]
    fn passes_without_env_token() {
        with_token(None, || {
            assert!(check_auth(&metadata_with(None)).is_ok());
            assert!(check_auth(&metadata_with(Some("anything"))).is_ok());
        });
    }

    #[test]
    fn rejects_missing_header() {
        with_token(Some("secret"), || {
            let err = check_auth(&metadata_with(None)).unwrap_err();
            assert_eq!(err.code(), tonic::Code::Unauthenticated);
        });
    }

    #[test]
    fn rejects_wrong_token_including_prefix_and_longer() {
        with_token(Some("secret"), || {
            for bad in ["wrong", "secre", "secret1", ""] {
                let err = check_auth(&metadata_with(Some(bad))).unwrap_err();
                assert_eq!(err.code(), tonic::Code::Unauthenticated, "token={bad:?}");
            }
        });
    }

    #[test]
    fn accepts_correct_token() {
        with_token(Some("secret"), || {
            assert!(check_auth(&metadata_with(Some("secret"))).is_ok());
        });
    }
}

#[cfg(test)]
mod trace_safety_tests {
    #[test]
    fn tracing_view_cannot_render_the_jobworkerp_auth_header() {
        let mut request = tonic::Request::new("public request body");
        request.metadata_mut().insert(
            "jobworkerp-auth",
            "private-auth-token".parse().expect("metadata value"),
        );
        request.metadata_mut().insert(
            "traceparent",
            "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01"
                .parse()
                .expect("traceparent"),
        );
        request
            .metadata_mut()
            .insert("path", "/v1/jobs".parse().expect("path"));
        let rendered = format!("{:?}", super::without_metadata(&request));
        assert!(rendered.contains("public request body"));
        assert!(rendered.contains("0123456789abcdef0123456789abcdef"));
        assert!(rendered.contains("/v1/jobs"));
        assert!(!rendered.contains("private-auth-token"));
        assert!(!rendered.contains("jobworkerp-auth"));
    }
}
