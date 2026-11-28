//! The all-in-one image serves the Admin UI from nginx and the UI calls gRPC-Web
//! on another port, i.e. another origin. Unless the shipped configuration allows
//! the nginx origin, the bundled UI is rejected by CORS.

use grpc_utils::GrpcWebCorsOrigins;
use std::path::Path;

const KEY: &str = "GRPC_WEB_ALLOWED_ORIGINS";

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

fn read_workspace_file(name: &str) -> String {
    std::fs::read_to_string(workspace_root().join(name)).unwrap()
}

/// Value of the last uncommented `KEY=...` (optionally prefixed by `ENV `).
fn configured_value(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .map(|line| line.strip_prefix("ENV ").unwrap_or(line))
        .filter_map(|line| line.strip_prefix(KEY)?.strip_prefix('='))
        .map(|value| value.trim().to_string())
        .next_back()
}

fn bundled_admin_ui_origin() -> String {
    let port = read_workspace_file("docker/nginx.conf")
        .lines()
        .find_map(|line| line.trim().strip_prefix("listen ")?.strip_suffix(';'))
        .expect("listen directive in docker/nginx.conf")
        .trim()
        .to_string();
    format!("http://localhost:{port}")
}

fn allowed_origins(file: &str) -> Vec<String> {
    let value = configured_value(&read_workspace_file(file))
        .unwrap_or_else(|| panic!("{file} must set {KEY}"));
    match GrpcWebCorsOrigins::parse(&value) {
        Ok(GrpcWebCorsOrigins::List(origins)) => origins
            .iter()
            .map(|o| o.to_str().unwrap().to_string())
            .collect(),
        other => panic!("{file}: {KEY}={value} must be an explicit origin list: {other:?}"),
    }
}

#[test]
fn docker_images_allow_the_bundled_admin_ui_origin() {
    let origin = bundled_admin_ui_origin();
    for file in ["Dockerfile", "Dockerfile.full"] {
        assert!(
            allowed_origins(file).contains(&origin),
            "{file} must allow {origin} for the bundled Admin UI"
        );
    }
}

#[test]
fn dot_env_allows_the_admin_ui_dev_and_docker_origins() {
    // docker-compose.yml mounts dot.env as the container's .env.
    let origins = allowed_origins("dot.env");
    for origin in [
        bundled_admin_ui_origin(),
        "http://localhost:5173".to_string(),
    ] {
        assert!(
            origins.contains(&origin),
            "dot.env must allow {origin}: {origins:?}"
        );
    }
}
