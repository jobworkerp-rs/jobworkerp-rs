//! Loading the runners recorded in the DB at startup.

use anyhow::Error;
use infra::infra::runner::rdb::RunnerRepository;
use infra::infra::runner::rows::RunnerRow;
use jobworkerp_base::error::JobWorkerError;
use proto::jobworkerp::data::RunnerType;
use std::path::Path;

/// Loads the plugin and MCP server runners recorded in the DB.
///
/// Reads raw rows rather than `find_list()`, which would fail for MCP
/// servers when mcp-settings.toml is absent: building their spec needs the
/// MCP configs that this loading registers.
pub(crate) async fn load_runners_from_db(repository: &impl RunnerRepository) {
    let rows = match repository
        .find_row_list_tx(repository.db_pool(), true, None, None)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("load runners from db error: {:?}", e);
            return;
        }
    };
    for row in rows {
        if let Err(e) = load_runner_row(repository, &row).await {
            report_load_failure(repository, &row, &e).await;
        }
    }
}

async fn load_runner_row(
    repository: &impl RunnerRepository,
    row: &RunnerRow,
) -> anyhow::Result<()> {
    match row.r#type {
        t if t == RunnerType::McpServer as i32 => {
            tracing::debug!("load mcp server: {:?}", row);
            repository
                .load_mcp_server(&row.name, &row.description, &row.definition)
                .await
                .map(|_| ())
        }
        t if t == RunnerType::Plugin as i32 => repository
            .load_plugin(Some(&row.name), &row.definition, false)
            .await
            .map(|_| ()),
        _ => Ok(()), // built-in runners need no loading
    }
}

async fn report_load_failure(repository: &impl RunnerRepository, row: &RunnerRow, e: &Error) {
    if !is_already_exists(e) {
        tracing::warn!("load runner error: {:?}", e);
        return;
    }
    // Already loaded, usually by the plugin directory scan that runs first.
    // That is expected unless the name runs a file other than the row's.
    let loaded = if row.r#type == RunnerType::Plugin as i32 {
        repository
            .runner_spec_factory()
            .plugin_registration(&row.name)
            .await
            .map(|registration| registration.path)
    } else {
        None
    };
    match loaded_from_other_file(&row.definition, loaded.as_deref()) {
        Some(loaded) => tracing::warn!(
            "runner {} runs {} instead of {} recorded in the DB, \
             as that name was already loaded (e.g. from PLUGINS_RUNNER_DIR)",
            row.name,
            loaded.display(),
            row.definition
        ),
        None => tracing::debug!("load runner is already exists: {:?}", e),
    }
}

fn is_already_exists(e: &Error) -> bool {
    matches!(
        e.downcast_ref::<JobWorkerError>(),
        Some(JobWorkerError::AlreadyExists(_))
    )
}

/// `loaded`, the file the plugin loader runs under the row's name (`None`
/// for MCP servers), when it is not the file the row records.
fn loaded_from_other_file<'a>(definition: &str, loaded: Option<&'a Path>) -> Option<&'a Path> {
    loaded.filter(|loaded| !same_plugin_file(loaded, Path::new(definition)))
}

/// Whether two paths name the same plugin library file. Different
/// spellings of one existing file count as the same; when either cannot be
/// resolved (e.g. the file is gone), the paths are compared as written.
pub(crate) fn same_plugin_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_path_names_the_same_file() {
        assert!(same_plugin_file(
            Path::new("/no/such/libx.so"),
            Path::new("/no/such/libx.so")
        ));
    }

    #[test]
    fn another_spelling_of_an_existing_file_names_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let file = dir.path().join("libx.so");
        std::fs::write(&file, b"").unwrap();
        let other_spelling = dir.path().join("sub").join("..").join("libx.so");
        assert!(same_plugin_file(&file, &other_spelling));
    }

    #[test]
    fn different_files_are_different() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("liba.so"), dir.path().join("libb.so"));
        std::fs::write(&a, b"").unwrap();
        std::fs::write(&b, b"").unwrap();
        assert!(!same_plugin_file(&a, &b));
    }

    #[test]
    fn a_missing_file_is_compared_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("libx.so");
        std::fs::write(&file, b"").unwrap();
        let gone = dir.path().join("sub").join("..").join("libx.so");
        assert!(!same_plugin_file(&file, &dir.path().join("libgone.so")));
        // `sub` does not exist, so this spelling cannot be resolved.
        assert!(!same_plugin_file(&file, &gone));
    }

    #[test]
    fn a_plugin_loaded_from_the_recorded_file_is_expected() {
        assert_eq!(
            loaded_from_other_file("/p/libx.so", Some(Path::new("/p/libx.so"))),
            None
        );
    }

    #[test]
    fn a_plugin_loaded_from_another_file_is_reported() {
        assert_eq!(
            loaded_from_other_file("/installed/libx.so", Some(Path::new("/scanned/libx.so"))),
            Some(Path::new("/scanned/libx.so"))
        );
    }

    #[test]
    fn an_mcp_server_has_no_file_to_compare() {
        assert_eq!(loaded_from_other_file("{}", None), None);
    }

    #[test]
    fn only_already_exists_counts_as_already_loaded() {
        assert!(is_already_exists(
            &JobWorkerError::AlreadyExists("plugin already loaded".to_string()).into()
        ));
        assert!(!is_already_exists(&anyhow::anyhow!("cannot open")));
    }
}
