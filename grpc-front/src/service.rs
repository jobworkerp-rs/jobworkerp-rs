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

/// Captures the spans of service tests to check what reaches a trace backend.
#[cfg(test)]
pub(crate) mod trace_capture {
    use opentelemetry::global;
    use opentelemetry_sdk::propagation::TraceContextPropagator;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use std::sync::LazyLock;

    pub(crate) const TOKEN: &str = "private-auth-token";

    /// Installed once and never replaced: `global::tracer(name)` reads the global provider
    /// when a span starts, so tests running in parallel must share one provider. Each test
    /// sends its own trace id and reads back only the spans of that trace.
    static HARNESS: LazyLock<(InMemorySpanExporter, SdkTracerProvider)> = LazyLock::new(|| {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        global::set_tracer_provider(provider.clone());
        global::set_text_map_propagator(TraceContextPropagator::new());
        (exporter, provider)
    });

    /// A request carrying the auth token and a sampled parent in the trace `trace_id`.
    pub(crate) fn request_in_trace<T>(body: T, trace_id: &str) -> tonic::Request<T> {
        LazyLock::force(&HARNESS);
        let mut request = tonic::Request::new(body);
        let metadata = request.metadata_mut();
        metadata.insert(super::AUTH_HEADER_KEY, TOKEN.parse().unwrap());
        metadata.insert(
            "traceparent",
            format!("00-{trace_id}-0123456789abcdef-01")
                .parse()
                .unwrap(),
        );
        request
    }

    /// The `request` attributes of the finished spans in the trace `trace_id`.
    pub(crate) fn request_attributes(trace_id: &str) -> Vec<String> {
        let (exporter, provider) = &*HARNESS;
        provider.force_flush().unwrap();
        exporter
            .get_finished_spans()
            .unwrap()
            .iter()
            .filter(|span| span.span_context.trace_id().to_string() == trace_id)
            .flat_map(|span| &span.attributes)
            .filter(|kv| kv.key.as_str() == "request")
            .map(|kv| kv.value.to_string())
            .collect()
    }
}

#[cfg(test)]
mod instrument_tests {
    use std::path::{Path, PathBuf};

    /// The `.rs` files under `dir`, subdirectories included.
    fn rust_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    files.push(path);
                }
            }
        }
        files
    }

    /// Whether the arguments of a `#[tracing::instrument(...)]` attribute keep `request` out.
    fn skips_request(attribute: &str) -> bool {
        attribute.contains("skip_all")
            || attribute.split_once("skip(").is_some_and(|(_, rest)| {
                rest.split(')')
                    .next()
                    .is_some_and(|list| list.split(',').any(|arg| arg.trim() == "request"))
            })
    }

    /// `#[tracing::instrument]` records every argument it does not skip with `Debug`, and the
    /// `Debug` of a `tonic::Request` includes its metadata, the `jobworkerp-auth` token among
    /// it. The source is checked so that a newly added RPC cannot forget the skip.
    #[test]
    fn every_instrumented_rpc_skips_its_request() {
        let service_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/service");
        let mut checked = 0;
        let mut leaking = Vec::new();
        for path in rust_files(&service_dir) {
            let source = std::fs::read_to_string(&path).unwrap();
            for (start, _) in source.match_indices("#[tracing::instrument") {
                let rest = &source[start..];
                let attribute = &rest[..rest.find(']').unwrap()];
                let after = &rest[attribute.len()..];
                let signature = &after[..after.find('{').unwrap()];
                if !signature.contains("request:") {
                    continue;
                }
                checked += 1;
                if !skips_request(attribute) {
                    let line = source[..start].matches('\n').count() + 1;
                    leaking.push(format!("{}:{line}", path.display()));
                }
            }
        }
        assert!(
            checked > 0,
            "no instrumented RPC found under {service_dir:?}"
        );
        assert!(
            leaking.is_empty(),
            "instrumented without skipping request: {leaking:?}"
        );
    }

    #[test]
    fn skips_request_reads_the_skip_list() {
        assert!(skips_request(
            "#[tracing::instrument(name = \"a\", skip(self, request))"
        ));
        assert!(skips_request("#[tracing::instrument(skip_all)"));
        assert!(!skips_request("#[tracing::instrument"));
        assert!(!skips_request("#[tracing::instrument(skip(self))"));
        assert!(!skips_request(
            "#[tracing::instrument(skip(self, request_id))"
        ));
    }
}
