use super::rows::RunnerRow;
use super::rows::RunnerWithSchema;
use crate::infra::IdGeneratorWrapper;
use crate::infra::UseIdGenerator;
use anyhow::{Context, Result};
use async_trait::async_trait;
use infra_utils::infra::rdb::Rdb;
use infra_utils::infra::rdb::RdbPool;
use infra_utils::infra::rdb::UseRdbPool;
use jobworkerp_base::error::JobWorkerError;
use jobworkerp_runner::runner::factory::RunnerSpecFactory;
use jobworkerp_runner::runner::factory::UseRunnerSpecFactory;
use jobworkerp_runner::runner::mcp::proxy::McpServerProxy;
use jobworkerp_runner::runner::plugins::{PluginFileFilter, PluginMetadata};
use proto::jobworkerp::data::RunnerId;
use proto::jobworkerp::data::RunnerType;
use sqlx::{Executor, Pool};
use std::sync::Arc;

// RUNNER_CONVERSION_TIMEOUT_SECS removed: Individual operations already protected by
// Primitive Layer (up to 30s for MCP, 15s for Plugin) and Application Layer (up to 10s for schema).
// Total may take up to 40s per runner, so a 10s timeout was too short.

#[async_trait]
pub trait RunnerRepository:
    UseRdbPool + UseRunnerSpecFactory + UseIdGenerator + Sync + Send
{
    // delegate
    async fn load_plugin(
        &self,
        name: Option<&str>,
        file_path: &str,
        overwrite: bool,
    ) -> Result<PluginMetadata> {
        self.runner_spec_factory()
            .load_plugin(name, file_path, overwrite)
            .await
    }
    async fn load_mcp_server(
        &self,
        name: &str,
        description: &str,
        definition: &str, // transport
    ) -> Result<McpServerProxy> {
        self.runner_spec_factory()
            .load_mcp_server(name, description, definition)
            .await
    }

    // load mcp servers from config file
    async fn add_from_mcp_config_file(&self) -> Result<()> {
        use command_utils::util::datetime;

        for server in self
            .runner_spec_factory()
            .mcp_clients
            .find_all()
            .await
            .iter()
        {
            let data = RunnerRow {
                id: self.id_generator().generate_id()?,
                name: server.name.clone(),
                description: server.description.clone().unwrap_or_default(),
                definition: serde_json::to_string(&server.transport).unwrap(),
                r#type: RunnerType::McpServer as i32,
                created_at: datetime::now_millis(),
            };
            self.create(&data).await.inspect_err(|e| {
                tracing::error!(
                    "Failed to create runner for plugins {}: {:?}",
                    &data.name,
                    e
                );
            })?;
        }
        Ok(())
    }
    /// Loads the plugin files of `dir` that `keep` accepts, and creates a
    /// runner row for each.
    async fn add_from_plugins_from(&self, dir: &str, keep: &PluginFileFilter<'_>) -> Result<()> {
        use command_utils::util::datetime;

        let metas = self
            .runner_spec_factory()
            .load_plugins_from_where(dir, keep)
            .await;
        for meta in metas.iter() {
            let data = RunnerRow {
                id: self.id_generator().generate_id()?,
                name: meta.name.clone(),
                description: meta.description.clone(),
                definition: meta.filename.clone(),
                r#type: RunnerType::Plugin as i32, // PLUGIN
                created_at: datetime::now_millis(),
            };
            self.create(&data).await.inspect_err(|e| {
                tracing::error!(
                    "Failed to create runner for plugins {}: {:?}",
                    &data.name,
                    e
                );
            })?;
        }
        Ok(())
    }

    /// load and create plugin from path
    async fn create_plugin(
        &self,
        name: &str,
        description: &str,
        file_path: &str,
    ) -> Result<RunnerId> {
        // A loader error (AlreadyExists included) leaves the registration
        // untouched, so only what this call registered is undone below.
        let meta = self
            .runner_spec_factory()
            .load_plugin(Some(name), file_path, false)
            .await?;
        let created = async {
            use command_utils::util::datetime;

            let id = RunnerId {
                value: self.id_generator().generate_id()?,
            };
            let data = RunnerRow {
                id: id.value,
                name: name.to_string(),
                description: description.to_string(),
                definition: meta.filename.clone(),
                r#type: RunnerType::Plugin as i32, // PLUGIN
                created_at: datetime::now_millis(),
            };
            if self.create(&data).await.inspect_err(|e| {
                tracing::error!(
                    "Failed to create runner for plugins {}: {:?}",
                    &data.name,
                    e
                );
            })? {
                tracing::info!("Plugin runner {} created", name);
                Ok(id)
            } else {
                tracing::warn!("Plugin runner {} already exists", name);
                Err(
                    JobWorkerError::AlreadyExists(format!("Plugin runner {name} already exists"))
                        .into(),
                )
            }
        }
        .await;
        if created.is_err() {
            // Without this, the library stays registered under the name of
            // a row that holds it (e.g. one whose file is gone) or of no row.
            self.runner_spec_factory()
                .restore_plugin_registration(name, std::path::Path::new(file_path), None)
                .await;
        }
        created
    }
    // test and create mcp server
    async fn create_mcp_server(
        &self,
        name: &str,
        description: &str,
        definition: &str, // transport
    ) -> Result<RunnerId> {
        use command_utils::util::datetime;

        // for test
        let _proxy = self
            .runner_spec_factory()
            .load_mcp_server(name, description, definition)
            .await?;
        let id = RunnerId {
            value: self.id_generator().generate_id()?,
        };
        // create runner
        let data = RunnerRow {
            id: id.value,
            name: name.to_string(),
            description: description.to_string(),
            definition: definition.to_string(),
            r#type: RunnerType::McpServer as i32,
            created_at: datetime::now_millis(),
        };
        if self.create(&data).await.inspect_err(|e| {
            tracing::error!(
                "Failed to create runner for mcp server {}: {:?}",
                &data.name,
                e
            );
        })? {
            tracing::info!("MCP server {} created", name);
            Ok(id)
        } else {
            tracing::warn!("MCP server {} already exists", name);
            Err(JobWorkerError::AlreadyExists(format!("MCP server {name} already exists")).into())
        }
    }

    async fn remove_by_name(&self, name: &str) -> Result<bool> {
        self.runner_spec_factory().unload_plugins(name).await?;
        self._delete_by_name_tx(self.db_pool(), name).await
    }
    async fn remove(&self, id: &RunnerId) -> Result<bool> {
        let mut tx = self.db_pool().begin().await?;
        let rem = self.find_row_tx(&mut *tx, id).await.unwrap_or(None);
        let del = self._delete_tx(&mut *tx, id).await?;
        if let Some(rem) = rem {
            if let Err(e) = self.runner_spec_factory().unload_plugins(&rem.name).await {
                tracing::warn!("Failed to remove runner: {:?}", e);
            }
            if let Err(e) = self
                .runner_spec_factory()
                .unload_mcp_server(&rem.name)
                .await
            {
                tracing::warn!("Failed to remove runner: {:?}", e);
            }
        }
        tx.commit().await?;
        Ok(del)
    }

    /////////
    // rdb operations
    ////////

    async fn create(&self, runner_row: &RunnerRow) -> Result<bool> {
        self.create_tx(self.db_pool(), runner_row).await
    }
    async fn create_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        runner_row: &RunnerRow,
    ) -> Result<bool> {
        let res = sqlx::query::<Rdb>(if cfg!(feature = "mysql") {
            "INSERT IGNORE INTO `runner` (
                `id`,
                `name`,
                `description`,
                `definition`,
                `type`,
                `created_at`
                ) VALUES (?,?,?,?,?,?)"
        } else {
            // sqlite
            "INSERT OR IGNORE INTO `runner` (
                `id`,
                `name`,
                `description`,
                `definition`,
                `type`,
                `created_at`
                ) VALUES (?,?,?,?,?,?)"
        })
        .bind(runner_row.id)
        .bind(&runner_row.name)
        .bind(&runner_row.description)
        .bind(&runner_row.definition)
        .bind(runner_row.r#type)
        .bind(runner_row.created_at)
        .execute(tx)
        .await
        .map_err(JobWorkerError::DBError)?;
        Ok(res.rows_affected() > 0)
    }

    async fn _upsert(&self, runner_row: &RunnerRow) -> Result<bool> {
        self._upsert_tx(self.db_pool(), runner_row).await
    }

    async fn _upsert_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        runner_row: &RunnerRow,
    ) -> Result<bool> {
        let res = sqlx::query::<Rdb>(if cfg!(feature = "mysql") {
            "INSERT INTO `runner` (
                `id`,
                `name`,
                `description`,
                `definition`,
                `type`,
                `created_at`
                ) VALUES (?,?,?,?,?,?)
                 ON DUPLICATE KEY UPDATE
                 `name` = VALUES(`name`),
                 `description` = VALUES(`description`),
                 `definition` = VALUES(`definition`),
                 `type` = VALUES(`type`)"
        } else {
            // sqlite
            "REPLACE INTO `runner` (
                `id`,
                `name`,
                `description`,
                `definition`,
                `type`,
                `created_at`
                ) VALUES (?,?,?,?,?,?)"
        })
        .bind(runner_row.id)
        .bind(&runner_row.name)
        .bind(&runner_row.description)
        .bind(&runner_row.definition)
        .bind(runner_row.r#type)
        .bind(runner_row.created_at)
        .execute(tx)
        .await
        .map_err(JobWorkerError::DBError)?;
        Ok(res.rows_affected() > 0)
    }

    /// Points the plugin runner `id` at another library file. Returns
    /// whether `id` is a plugin runner: on both SQLite and MySQL the row
    /// counts as updated even when the values do not change.
    async fn update_plugin_definition(
        &self,
        id: &RunnerId,
        description: &str,
        definition: &str,
    ) -> Result<bool> {
        self.update_plugin_definition_tx(self.db_pool(), id, description, definition)
            .await
    }

    async fn update_plugin_definition_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        id: &RunnerId,
        description: &str,
        definition: &str,
    ) -> Result<bool> {
        // The type condition keeps a wrong id from rewriting another kind
        // of runner.
        let res = sqlx::query::<Rdb>(
            "UPDATE `runner` SET `description` = ?, `definition` = ? WHERE `id` = ? AND `type` = ?;",
        )
        .bind(description)
        .bind(definition)
        .bind(id.value)
        .bind(RunnerType::Plugin as i32)
        .execute(tx)
        .await
        .map_err(JobWorkerError::DBError)?;
        Ok(res.rows_affected() > 0)
    }

    async fn _delete(&self, id: &RunnerId) -> Result<bool> {
        let db_pool = self.db_pool().clone();
        self._delete_tx(&db_pool, id).await
    }

    async fn _delete_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        id: &RunnerId,
    ) -> Result<bool> {
        // TODO transaction
        let del = sqlx::query::<Rdb>("DELETE FROM `runner` WHERE `id` = ?;")
            .bind(id.value)
            .execute(tx)
            .await
            .map(|r| r.rows_affected() > 0)
            .map_err(JobWorkerError::DBError)?;
        Ok(del)
    }

    async fn _delete_by_name_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        name: &str,
    ) -> Result<bool> {
        // TODO transaction
        let del = sqlx::query::<Rdb>("DELETE FROM `runner` WHERE `name` = ?;")
            .bind(name)
            .execute(tx)
            .await
            .map(|r| r.rows_affected() > 0)
            .map_err(JobWorkerError::DBError)?;
        Ok(del)
    }

    async fn find(&self, id: &RunnerId) -> Result<Option<RunnerWithSchema>> {
        let row = self.find_row_tx(self.db_pool(), id).await?;
        if let Some(r2) = row {
            if let Some(r3) = self
                .runner_spec_factory()
                .create_runner_spec_by_name(&r2.name, false)
                .await
            {
                Ok(Some(r2.to_runner_with_schema(r3).await))
            } else {
                tracing::debug!("runner not found from runners: {:?}", &id);
                Ok(None)
            }
        } else {
            tracing::debug!("runner not found from db: {:?}", &id);
            Ok(None)
        }
    }

    async fn find_row_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        id: &RunnerId,
    ) -> Result<Option<RunnerRow>> {
        sqlx::query_as::<Rdb, RunnerRow>("SELECT * FROM `runner` WHERE `id` = ?;")
            .bind(id.value)
            .fetch_optional(tx)
            .await
            .map_err(JobWorkerError::DBError)
            .context(format!("error in find: id = {}", id.value))
    }

    async fn find_by_name(&self, name: &str) -> Result<Option<RunnerWithSchema>> {
        let row = self.find_row_by_name_tx(self.db_pool(), name).await?;
        if let Some(r2) = row {
            if let Some(r3) = self
                .runner_spec_factory()
                .create_runner_spec_by_name(&r2.name, false)
                .await
            {
                Ok(Some(r2.to_runner_with_schema(r3).await))
            } else {
                tracing::debug!("runner not found from runners: name={:?}", name);
                Ok(None)
            }
        } else {
            tracing::debug!("runner not found from db: name={:?}", name);
            Ok(None)
        }
    }

    async fn find_row_by_name_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        name: &str,
    ) -> Result<Option<RunnerRow>> {
        sqlx::query_as::<Rdb, RunnerRow>("SELECT * FROM `runner` WHERE `name` = ?;")
            .bind(name)
            .fetch_optional(tx)
            .await
            .map_err(JobWorkerError::DBError)
            .context(format!("error in find: name = {name}"))
    }

    async fn find_list(
        &self,
        include_full: bool,
        limit: Option<&i32>,
        offset: Option<&i64>,
    ) -> Result<Vec<RunnerWithSchema>> {
        let rows = self
            .find_row_list_tx(self.db_pool(), include_full, limit, offset)
            .await?;
        let mut results = Vec::new();

        // Timeout removed: Individual operations already protected by Primitive Layer (up to 30s)
        // and Application Layer (up to 10s). Total may take up to 40s per runner.
        for row in rows.iter() {
            if let Some(r) = self
                .runner_spec_factory()
                .create_runner_spec_by_name(&row.name, false)
                .await
            {
                results.push(row.to_runner_with_schema(r).await);
            } else {
                tracing::warn!("Failed to create runner spec for '{}'", row.name);
            }
        }
        Ok(results)
    }

    async fn find_row_list_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        include_full: bool,
        limit: Option<&i32>,
        offset: Option<&i64>,
    ) -> Result<Vec<RunnerRow>> {
        if let Some(l) = limit {
            sqlx::query_as::<_, RunnerRow>(if include_full {
                "SELECT * FROM `runner` ORDER BY `id` DESC LIMIT ? OFFSET ?;"
            } else {
                "SELECT * FROM `runner` WHERE id > 0 ORDER BY `id` DESC LIMIT ? OFFSET ?;"
            })
            .bind(l)
            .bind(offset.unwrap_or(&0i64))
            .fetch_all(tx)
        } else {
            // fetch all!
            sqlx::query_as::<_, RunnerRow>(if include_full {
                "SELECT * FROM `runner` ORDER BY `id` DESC;"
            } else {
                "SELECT * FROM `runner` WHERE id > 0 ORDER BY `id` DESC;"
            })
            .fetch_all(tx)
        }
        .await
        .map_err(JobWorkerError::DBError)
        .context(format!("error in find_list: ({limit:?}, {offset:?})"))
    }

    async fn count_list_tx<'c, E: Executor<'c, Database = Rdb>>(&self, tx: E) -> Result<i64> {
        sqlx::query_scalar("SELECT count(*) as count FROM `runner`;")
            .fetch_one(tx)
            .await
            .map_err(JobWorkerError::DBError)
            .context("error in count_list".to_string())
    }

    /// Find runners with filtering and sorting (Admin UI)
    #[allow(clippy::too_many_arguments)]
    async fn find_list_by(
        &self,
        runner_types: Vec<i32>,
        name_filter: Option<String>,
        limit: Option<i32>,
        offset: Option<i64>,
        sort_by: Option<proto::jobworkerp::data::RunnerSortField>,
        ascending: Option<bool>,
    ) -> Result<Vec<RunnerWithSchema>> {
        let rows = self
            .find_row_list_by_tx(
                self.db_pool(),
                runner_types,
                name_filter,
                limit,
                offset,
                sort_by,
                ascending,
            )
            .await?;
        let mut results = Vec::new();

        // Timeout removed: Individual operations already protected by Primitive Layer (up to 30s)
        // and Application Layer (up to 10s). Total may take up to 40s per runner.
        for row in rows.iter() {
            if let Some(r) = self
                .runner_spec_factory()
                .create_runner_spec_by_name(&row.name, false)
                .await
            {
                results.push(row.to_runner_with_schema(r).await);
            } else {
                tracing::warn!("Failed to create runner spec for '{}'", row.name);
            }
        }
        Ok(results)
    }

    #[allow(clippy::too_many_arguments)]
    async fn find_row_list_by_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        runner_types: Vec<i32>,
        name_filter: Option<String>,
        limit: Option<i32>,
        offset: Option<i64>,
        sort_by: Option<proto::jobworkerp::data::RunnerSortField>,
        ascending: Option<bool>,
    ) -> Result<Vec<RunnerRow>> {
        use infra_utils::infra::rdb::escape::{escape_like_pattern, like_clause};

        // Build query string first
        let mut query_str = String::from("SELECT * FROM `runner` WHERE id > 0");

        // Runner type filter
        if !runner_types.is_empty() {
            let placeholders = runner_types
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            query_str.push_str(&format!(" AND type IN ({})", placeholders));
        }

        // Name prefix filter (LIKE 'keyword%')
        let escaped_name = name_filter.as_ref().map(|name| escape_like_pattern(name));
        if escaped_name.is_some() {
            query_str.push_str(&format!(" AND {}", like_clause("name")));
        }

        // Sort by - convert enum to SQL field name
        use proto::jobworkerp::data::RunnerSortField;
        let sort_field = match sort_by {
            Some(RunnerSortField::Id) => "id",
            Some(RunnerSortField::Name) => "name",
            Some(RunnerSortField::RunnerType) => "type",
            Some(RunnerSortField::CreatedAt) => "created_at",
            _ => "id", // UNSPECIFIED or None -> default to id
        };
        let sort_order = if ascending.unwrap_or(false) {
            "ASC"
        } else {
            "DESC"
        };
        query_str.push_str(&format!(" ORDER BY {} {}", sort_field, sort_order));

        // Pagination
        query_str.push_str(" LIMIT ? OFFSET ?");

        // AssertSqlSafe: IN / ORDER BY / LIMIT fragments are fixed strings with bound
        // parameters; the sort field is selected from an allow-list, not user input.
        let mut query = sqlx::query_as::<Rdb, RunnerRow>(sqlx::AssertSqlSafe(query_str));

        // Bind runner types
        for rt in &runner_types {
            query = query.bind(rt);
        }

        // Bind name filter
        if let Some(escaped) = escaped_name {
            query = query.bind(format!("{}%", escaped));
        }

        // Bind pagination
        query = query.bind(limit.unwrap_or(100)).bind(offset.unwrap_or(0));

        query
            .fetch_all(tx)
            .await
            .map_err(JobWorkerError::DBError)
            .context(format!(
            "error in find_list_by: (runner_types={:?}, name_filter={:?}, limit={:?}, offset={:?})",
            runner_types, name_filter, limit, offset
        ))
    }

    /// Count runners with filtering (Admin UI)
    async fn count_by(&self, runner_types: Vec<i32>, name_filter: Option<String>) -> Result<i64> {
        self.count_by_tx(self.db_pool(), runner_types, name_filter)
            .await
    }

    async fn count_by_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        runner_types: Vec<i32>,
        name_filter: Option<String>,
    ) -> Result<i64> {
        use infra_utils::infra::rdb::escape::{escape_like_pattern, like_clause};

        // Build query string first
        let mut query_str = String::from("SELECT COUNT(*) as count FROM `runner` WHERE id > 0");

        // Runner type filter
        if !runner_types.is_empty() {
            let placeholders = runner_types
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            query_str.push_str(&format!(" AND type IN ({})", placeholders));
        }

        // Name prefix filter
        let escaped_name = name_filter.as_ref().map(|name| escape_like_pattern(name));
        if escaped_name.is_some() {
            query_str.push_str(&format!(" AND {}", like_clause("name")));
        }

        // AssertSqlSafe: IN-clause and LIKE fragments are fixed strings with bound
        // parameters (no user input in the SQL text).
        let mut query = sqlx::query_scalar::<Rdb, i64>(sqlx::AssertSqlSafe(query_str));

        // Bind runner types
        for rt in &runner_types {
            query = query.bind(rt);
        }

        // Bind name filter
        if let Some(escaped) = escaped_name {
            query = query.bind(format!("{}%", escaped));
        }

        query
            .fetch_one(tx)
            .await
            .map_err(JobWorkerError::DBError)
            .context(format!(
                "error in count_by: (runner_types={:?}, name_filter={:?})",
                runner_types, name_filter
            ))
    }
}

#[derive(Debug, Clone)]
pub struct RdbRunnerRepositoryImpl {
    pool: &'static RdbPool,
    pub runner_factory: Arc<RunnerSpecFactory>,
    id_generator: Arc<IdGeneratorWrapper>,
}

pub trait UseRdbRunnerRepository {
    fn runner_repository(&self) -> &RdbRunnerRepositoryImpl;
}

impl RdbRunnerRepositoryImpl {
    pub fn new(
        pool: &'static RdbPool,
        runner_factory: Arc<RunnerSpecFactory>,
        id_generator: Arc<IdGeneratorWrapper>,
    ) -> Self {
        Self {
            pool,
            runner_factory,
            id_generator,
        }
    }
}

impl UseRdbPool for RdbRunnerRepositoryImpl {
    fn db_pool(&self) -> &Pool<Rdb> {
        self.pool
    }
}
impl UseRunnerSpecFactory for RdbRunnerRepositoryImpl {
    fn runner_spec_factory(&self) -> &RunnerSpecFactory {
        &self.runner_factory
    }
}
impl UseIdGenerator for RdbRunnerRepositoryImpl {
    fn id_generator(&self) -> &IdGeneratorWrapper {
        &self.id_generator
    }
}
impl RunnerRepository for RdbRunnerRepositoryImpl {}

#[cfg(test)]
mod test {
    use super::RdbRunnerRepositoryImpl;
    use super::RunnerRepository;
    use crate::infra::module::test::TEST_PLUGIN_DIR;
    use crate::infra::runner::rows::RunnerRow;
    use crate::infra::runner::rows::RunnerWithSchema;
    use anyhow::Context;
    use anyhow::Result;
    use infra_utils::infra::rdb::RdbPool;
    use infra_utils::infra::rdb::UseRdbPool;
    use jobworkerp_runner::runner::factory::RunnerSpecFactory;
    use jobworkerp_runner::runner::mcp::config::McpConfig;
    use jobworkerp_runner::runner::mcp::config::McpServerConfig;
    use jobworkerp_runner::runner::mcp::proxy::McpServerFactory;
    use jobworkerp_runner::runner::plugins::Plugins;
    use proto::jobworkerp::data::RunnerData;
    use proto::jobworkerp::data::RunnerId;
    use proto::jobworkerp::data::RunnerType;
    use proto::jobworkerp::data::StreamingOutputType;
    use std::sync::Arc;

    #[test]
    fn sandbox_is_discoverable_after_migration() -> Result<()> {
        use infra_utils::infra::test::{TEST_RUNTIME, setup_test_rdb_from};

        TEST_RUNTIME.block_on(async {
            let path = if cfg!(feature = "mysql") {
                "sql/migrations/mysql"
            } else {
                "sql/migrations/sqlite"
            };
            let pool = setup_test_rdb_from(path).await;
            let factory = Arc::new(RunnerSpecFactory::new(
                Arc::new(Plugins::new()),
                Arc::new(McpServerFactory::default()),
            ));
            let repository = RdbRunnerRepositoryImpl::new(
                pool,
                factory,
                Arc::new(crate::infra::IdGeneratorWrapper::new()),
            );
            let sandbox = repository
                .find_by_name("SANDBOX")
                .await?
                .expect("SANDBOX must be registered in the runner catalog");
            assert_eq!(sandbox.id.unwrap().value, RunnerType::Sandbox as i64);
            let listed = repository
                .find_list_by(vec![], None, None, None, None, None)
                .await?;
            assert!(listed.iter().any(|runner| {
                runner
                    .data
                    .as_ref()
                    .is_some_and(|data| data.name == "SANDBOX")
            }));
            Ok(())
        })
    }

    async fn _test_repository(pool: &'static RdbPool) -> Result<()> {
        let p = Arc::new(RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        ));
        p.load_plugins_from(TEST_PLUGIN_DIR).await;
        let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
        let repository = RdbRunnerRepositoryImpl::new(pool, p.clone(), id_generator);
        let db = repository.db_pool();
        let row = Some(RunnerRow {
            id: 123456, // XXX generated
            name: "HelloPlugin".to_string(),
            description: "Hello! Plugin".to_string(),
            definition: "./target/debug/libplugin_runner_hello.dylib".to_string(),
            r#type: RunnerType::Plugin as i32,
            created_at: command_utils::util::datetime::now_millis(),
        });
        let data = RunnerData {
            name: row.clone().unwrap().name.clone(),
            description: row.clone().unwrap().description.clone(),
            runner_settings_proto: include_str!(
                "../../../../plugins/hello_runner/protobuf/hello_runner.proto"
            )
            .to_string(),
            runner_type: 0,
            definition: "./target/debug/libplugin_runner_hello.dylib".to_string(),
            method_proto_map: Some(proto::jobworkerp::data::MethodProtoMap {
                schemas: {
                    let mut map = std::collections::HashMap::new();
                    map.insert(
                        "run".to_string(),
                        proto::jobworkerp::data::MethodSchema {
                            args_proto: include_str!(
                                "../../../../plugins/hello_runner/protobuf/hello_job_args.proto"
                            )
                            .to_string(),
                            result_proto: include_str!(
                                "../../../../plugins/hello_runner/protobuf/hello_result.proto"
                            )
                            .to_string(),
                            description: Some("Hello runner test".to_string()),
                            output_type: StreamingOutputType::Both as i32,
                            ..Default::default()
                        },
                    );
                    map
                },
            }),
        };
        let plugin = p
            .create_runner_spec_by_name(&data.name, false)
            .await
            .unwrap();

        let org_count = repository.count_list_tx(repository.db_pool()).await?;

        let mut tx = db.begin().await.context("error in test")?;
        let inserted = repository
            .create_tx(&mut *tx, &row.clone().unwrap())
            .await?;
        assert!(inserted);
        let found = repository
            .find_row_tx(
                &mut *tx,
                &RunnerId {
                    value: row.clone().unwrap().id,
                },
            )
            .await?;
        assert_eq!(row, found);
        let original_created_at = row.clone().unwrap().created_at;
        let row = RunnerRow {
            id: row.clone().unwrap().id,
            name: row.clone().unwrap().name,
            description: "Hello! Plugin2".to_string(),
            definition: row.clone().unwrap().definition,
            r#type: RunnerType::Plugin as i32,
            created_at: original_created_at, // Keep original created_at for upsert (should not change)
        };
        let upserted = repository._upsert_tx(&mut *tx, &row).await?;
        assert!(upserted);
        let found = repository
            .find_row_tx(&mut *tx, &RunnerId { value: row.id })
            .await?;
        // Compare all fields - created_at should remain unchanged after upsert
        assert_eq!(row, found.unwrap());
        tx.commit().await.context("error in test delete commit")?;

        let id1 = RunnerId { value: row.id };
        let expect = RunnerWithSchema {
            id: Some(id1),
            data: Some(RunnerData {
                name: row.name.clone(),
                description: row.description.clone(),
                runner_type: data.runner_type,
                runner_settings_proto: data.runner_settings_proto.clone(),
                definition: data.definition.clone(),
                // method_proto_map comes from plugin.method_proto_map()
                method_proto_map: Some(proto::jobworkerp::data::MethodProtoMap {
                    schemas: plugin.method_proto_map(),
                }),
            }),
            settings_schema: plugin.settings_schema(),
            method_json_schema_map: {
                use crate::infra::runner::schema_converter::MethodJsonSchemaConverter;
                let proto_map = plugin.method_proto_map();
                Some(proto::jobworkerp::data::MethodJsonSchemaMap {
                    schemas: RunnerRow::convert_method_proto_map_to_json_schema_map(&proto_map),
                })
            },
        };

        // find
        let found = repository.find(&id1).await?;
        assert_eq!(Some(&expect), found.as_ref());

        let count = repository.count_list_tx(repository.db_pool()).await?;
        assert_eq!(1, count - org_count);

        // add from plugins (no additional record, no error)
        repository
            .add_from_plugins_from(TEST_PLUGIN_DIR, &|_| true)
            .await?;

        // delete record
        tx = db.begin().await.context("error in test")?;
        let del = repository.remove_by_name("HelloPlugin").await?;
        tx.commit().await.context("error in test delete commit")?;
        assert!(del, "delete error");
        assert!(repository.find(&id1).await?.is_none(), "record not deleted");
        Ok(())
    }

    #[test]
    fn run_test() -> Result<()> {
        use infra_utils::infra::test::TEST_RUNTIME;
        use infra_utils::infra::test::setup_test_rdb_from;
        TEST_RUNTIME.block_on(async {
            let rdb_pool = if cfg!(feature = "mysql") {
                let pool = setup_test_rdb_from("sql/migrations/mysql").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 65535;")
                    .execute(pool)
                    .await?;
                pool
            } else {
                let pool = setup_test_rdb_from("sql/migrations/sqlite").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 65535;")
                    .execute(pool)
                    .await?;
                pool
            };
            _test_repository(rdb_pool).await
        })
    }

    #[test]
    fn test_add_from_mcp_server() -> Result<()> {
        use infra_utils::infra::test::TEST_RUNTIME;
        use infra_utils::infra::test::setup_test_rdb_from;
        use jobworkerp_runner::runner::mcp::integration_tests;

        TEST_RUNTIME.block_on(async {
            let rdb_pool = if cfg!(feature = "mysql") {
                let pool = setup_test_rdb_from("sql/migrations/mysql").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 10000 AND type = ?;")
                    .bind(RunnerType::McpServer as i32)
                    .execute(pool)
                    .await?;
                pool
            } else {
                let pool = setup_test_rdb_from("sql/migrations/sqlite").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 10000 AND type = ?;")
                    .bind(RunnerType::McpServer as i32)
                    .execute(pool)
                    .await?;
                pool
            };

            let transport = integration_tests::create_time_mcp_server_transport().await?;
            let server1 = McpServerConfig {
                name: "time".to_string(),
                description: Some("Test MCP Server1".to_string()),
                transport: transport.clone(),
            };
            let server2 = McpServerConfig {
                name: "time2".to_string(),
                description: None,
                transport,
            };
            // test Mcp clients
            let mcp_clients = McpServerFactory::new(McpConfig {
                server: vec![server1, server2],
            });
            let plugins = Arc::new(Plugins::new());
            let p = Arc::new(RunnerSpecFactory::new(plugins, Arc::new(mcp_clients)));

            let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
            let repository = RdbRunnerRepositoryImpl::new(rdb_pool, p.clone(), id_generator);

            let before_count = repository.count_list_tx(repository.db_pool()).await?;

            repository.add_from_mcp_config_file().await?;

            let after_count = repository.count_list_tx(repository.db_pool()).await?;
            assert_eq!(after_count - before_count, 2,);

            let rows = repository
                .find_row_list_tx(repository.db_pool(), false, None, None)
                .await?;
            let mcp_servers: Vec<&RunnerRow> = rows
                .iter()
                .filter(|row| row.r#type == RunnerType::McpServer as i32)
                .collect();
            println!("McpServer rows: {mcp_servers:?}");

            assert_eq!(mcp_servers.len(), 2);

            let server_names: Vec<&str> = mcp_servers.iter().map(|row| row.name.as_str()).collect();
            assert!(server_names.contains(&"time"),);
            assert!(server_names.contains(&"time2"),);

            for row in mcp_servers.iter() {
                match row.name.as_str() {
                    "time" => assert_eq!(row.description, "Test MCP Server1"),
                    "time2" => assert_eq!(row.description, ""),
                    _ => panic!("Unexpected server name: {}", row.name),
                }
            }

            for row in mcp_servers.iter() {
                let id = RunnerId { value: row.id };
                repository.remove(&id).await?;
                assert!(repository.find(&id).await?.is_none());
            }

            Ok(())
        })
    }

    #[test]
    fn test_create_plugin() -> Result<()> {
        use infra_utils::infra::test::TEST_RUNTIME;
        use infra_utils::infra::test::setup_test_rdb_from;

        TEST_RUNTIME.block_on(async {
            let rdb_pool = if cfg!(feature = "mysql") {
                let pool = setup_test_rdb_from("sql/migrations/mysql").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 10000 AND type = ?;")
                    .bind(RunnerType::Plugin as i32)
                    .execute(pool)
                    .await?;
                pool
            } else {
                let pool = setup_test_rdb_from("sql/migrations/sqlite").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 10000 AND type = ?;")
                    .bind(RunnerType::Plugin as i32)
                    .execute(pool)
                    .await?;
                pool
            };

            let plugins = Arc::new(Plugins::new());
            let mcp_clients = McpServerFactory::default();
            let p = Arc::new(RunnerSpecFactory::new(plugins, Arc::new(mcp_clients)));

            let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
            let repository = RdbRunnerRepositoryImpl::new(rdb_pool, p.clone(), id_generator);

            let before_count = repository.count_list_tx(repository.db_pool()).await?;
            let plugin_path = test_plugin_path();

            repository
                .create_plugin("TestPlugin", "Test Plugin Description", &plugin_path)
                .await?;

            let after_count = repository.count_list_tx(repository.db_pool()).await?;
            assert_eq!(after_count - before_count, 1, "Plugin should be created");

            let found = repository.find_by_name("TestPlugin").await?;
            assert!(found.is_some(), "Plugin should be found by name");

            let plugin = found.unwrap();
            assert_eq!(plugin.data.as_ref().unwrap().name, "TestPlugin");
            assert_eq!(
                plugin.data.as_ref().unwrap().description,
                "Test Plugin Description"
            );

            let runner_id = plugin.id.unwrap();
            let mut tx = repository
                .db_pool()
                .begin()
                .await
                .context("error in test cleanup")?;
            repository._delete_tx(&mut *tx, &runner_id).await?;
            tx.commit().await.context("error in test cleanup commit")?;

            Ok(())
        })
    }

    fn test_plugin_path() -> String {
        jobworkerp_runner::runner::test_common::built_plugin("plugin_runner_test")
            .to_string_lossy()
            .into_owned()
    }

    async fn test_pool() -> &'static RdbPool {
        infra_utils::infra::test::setup_test_rdb_from(if cfg!(feature = "mysql") {
            "sql/migrations/mysql"
        } else {
            "sql/migrations/sqlite"
        })
        .await
    }

    /// A repository with a loader of its own, so registrations made by one
    /// test are not seen by another.
    fn repository_with_own_loader(pool: &'static RdbPool) -> RdbRunnerRepositoryImpl {
        RdbRunnerRepositoryImpl::new(
            pool,
            Arc::new(RunnerSpecFactory::new(
                Arc::new(Plugins::new()),
                Arc::new(McpServerFactory::default()),
            )),
            Arc::new(crate::infra::IdGeneratorWrapper::new()),
        )
    }

    /// A runner name no earlier run left in the shared test database.
    fn unique_runner_name(prefix: &str) -> String {
        format!("{prefix}{}", command_utils::util::datetime::now_millis())
    }

    async fn insert_row(
        repository: &RdbRunnerRepositoryImpl,
        name: &str,
        runner_type: RunnerType,
        definition: &str,
    ) -> Result<RunnerId> {
        use crate::infra::UseIdGenerator;
        let id = repository.id_generator().generate_id()?;
        assert!(
            repository
                .create(&RunnerRow {
                    id,
                    name: name.to_string(),
                    description: "before".to_string(),
                    definition: definition.to_string(),
                    r#type: runner_type as i32,
                    created_at: command_utils::util::datetime::now_millis(),
                })
                .await?
        );
        Ok(RunnerId { value: id })
    }

    fn is_already_exists(e: &anyhow::Error) -> bool {
        matches!(
            e.downcast_ref::<jobworkerp_base::error::JobWorkerError>(),
            Some(jobworkerp_base::error::JobWorkerError::AlreadyExists(_))
        )
    }

    #[test]
    fn a_plugin_whose_row_cannot_be_created_is_not_left_registered() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let repository = repository_with_own_loader(test_pool().await);
            let name = unique_runner_name("RowlessRollback");
            // A row whose file is gone: it holds the name without loading it.
            insert_row(
                &repository,
                &name,
                RunnerType::Plugin,
                "/nonexistent/libgone.so",
            )
            .await?;

            let result = repository
                .create_plugin(&name, "description", &test_plugin_path())
                .await;

            repository
                ._delete_by_name_tx(repository.db_pool(), &name)
                .await?;
            assert!(result.as_ref().is_err_and(is_already_exists), "{result:?}");
            assert_eq!(
                repository.runner_factory.plugin_registration(&name).await,
                None
            );
            Ok(())
        })
    }

    #[test]
    fn a_plugin_already_registered_under_the_name_stays_registered() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let repository = repository_with_own_loader(test_pool().await);
            let name = unique_runner_name("RegisteredRollback");
            let plugin_path = test_plugin_path();
            repository
                .runner_factory
                .load_plugin(Some(&name), &plugin_path, false)
                .await?;

            let result = repository
                .create_plugin(&name, "description", &plugin_path)
                .await;

            assert!(result.as_ref().is_err_and(is_already_exists), "{result:?}");
            assert_eq!(
                repository
                    .runner_factory
                    .plugin_registration(&name)
                    .await
                    .map(|r| r.path),
                Some(std::path::PathBuf::from(&plugin_path))
            );
            assert_eq!(
                repository
                    .find_row_by_name_tx(repository.db_pool(), &name)
                    .await?,
                None
            );
            Ok(())
        })
    }

    #[test]
    fn a_plugin_row_is_updated_by_id() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let repository = repository_with_own_loader(test_pool().await);
            let plugin_name = unique_runner_name("UpdatePlugin");
            let mcp_name = unique_runner_name("UpdateMcp");
            let plugin_id = insert_row(
                &repository,
                &plugin_name,
                RunnerType::Plugin,
                "/a/libold.so",
            )
            .await?;
            let mcp_id = insert_row(&repository, &mcp_name, RunnerType::McpServer, "{}").await?;
            let missing_id = RunnerId {
                value: plugin_id.value + 1_000_000,
            };
            let db = repository.db_pool();

            let updated = repository
                .update_plugin_definition(&plugin_id, "after", "/a/libnew.so")
                .await?;
            // Counts the matched row even when nothing changes.
            let unchanged = repository
                .update_plugin_definition(&plugin_id, "after", "/a/libnew.so")
                .await?;
            let missing = repository
                .update_plugin_definition(&missing_id, "after", "/a/libnew.so")
                .await?;
            let not_a_plugin = repository
                .update_plugin_definition(&mcp_id, "after", "/a/libnew.so")
                .await?;
            let plugin_row = repository.find_row_tx(db, &plugin_id).await?;
            let mcp_row = repository.find_row_tx(db, &mcp_id).await?;

            repository._delete_tx(db, &plugin_id).await?;
            repository._delete_tx(db, &mcp_id).await?;
            assert_eq!(
                (updated, unchanged, missing, not_a_plugin),
                (true, true, false, false)
            );
            let plugin_row = plugin_row.expect("plugin row");
            assert_eq!(
                (
                    plugin_row.definition.as_str(),
                    plugin_row.description.as_str()
                ),
                ("/a/libnew.so", "after")
            );
            let mcp_row = mcp_row.expect("mcp row");
            assert_eq!(
                (mcp_row.definition.as_str(), mcp_row.description.as_str()),
                ("{}", "before")
            );
            Ok(())
        })
    }

    #[test]
    fn test_create_mcp_server() -> Result<()> {
        use infra_utils::infra::test::TEST_RUNTIME;
        use infra_utils::infra::test::setup_test_rdb_from;
        use serde_json::json;

        TEST_RUNTIME.block_on(async {
            let rdb_pool = if cfg!(feature = "mysql") {
                let pool = setup_test_rdb_from("sql/migrations/mysql").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 10000 AND type = ?;")
                    .bind(RunnerType::McpServer as i32)
                    .execute(pool)
                    .await?;
                pool
            } else {
                let pool = setup_test_rdb_from("sql/migrations/sqlite").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 10000 AND type = ?;")
                    .bind(RunnerType::McpServer as i32)
                    .execute(pool)
                    .await?;
                pool
            };

            let plugins = Arc::new(Plugins::new());
            let mcp_clients = McpServerFactory::default();
            let p = Arc::new(RunnerSpecFactory::new(plugins, Arc::new(mcp_clients)));

            let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
            let repository = RdbRunnerRepositoryImpl::new(rdb_pool, p.clone(), id_generator);

            let before_count = repository.count_list_tx(repository.db_pool()).await?;

            let definition = json!({
                "transport": "stdio",
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-everything"]
            })
            .to_string();

            let runner_id = repository
                .create_mcp_server("TestMcpServer", "Test MCP Server Description", &definition)
                .await?;

            assert!(runner_id.value > 0);

            let after_count = repository.count_list_tx(repository.db_pool()).await?;
            assert_eq!(
                after_count - before_count,
                1,
                "MCP Server should be created"
            );

            // find by name
            let found = repository.find_by_name("TestMcpServer").await?;
            assert!(found.is_some(), "MCP Server should be found by name");

            let server = found.unwrap();
            assert_eq!(server.data.as_ref().unwrap().name, "TestMcpServer");
            assert_eq!(
                server.data.as_ref().unwrap().description,
                "Test MCP Server Description"
            );
            assert_eq!(server.data.as_ref().unwrap().definition, definition);
            assert_eq!(
                server.data.as_ref().unwrap().runner_type,
                RunnerType::McpServer as i32
            );

            // already exists
            let result = repository
                .create_mcp_server("TestMcpServer", "Duplicate Server", &definition)
                .await;
            assert!(
                result.is_err(),
                "Should fail when creating a server with an existing name"
            );

            // clean up
            let runner_id = server.id.unwrap();
            repository
                .remove(&runner_id)
                .await
                .context("error in test cleanup")?;
            assert!(
                repository.find(&runner_id).await?.is_none(),
                "record not deleted"
            );

            Ok(())
        })
    }

    // Sprint 2 new parameter tests

    /// Test find_list_by with name_filter parameter
    /// Uses built-in runners (COMMAND, HTTP_REQUEST, PYTHON_COMMAND, etc.) for testing
    async fn _test_find_list_by_name_filter(pool: &'static RdbPool) -> Result<()> {
        let plugins = Arc::new(Plugins::new());
        let mcp_clients = McpServerFactory::new(McpConfig { server: vec![] });
        let p = Arc::new(RunnerSpecFactory::new(plugins, Arc::new(mcp_clients)));

        let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
        let repository = RdbRunnerRepositoryImpl::new(pool, p.clone(), id_generator);

        // Test 1: name_filter with "COMMAND" - should match COMMAND runner
        let results = repository
            .find_list_by(vec![], Some("COMMAND".to_string()), None, None, None, None)
            .await?;

        assert_eq!(
            results.len(),
            1,
            "Should find exactly 1 runner with name COMMAND"
        );
        assert_eq!(results[0].data.as_ref().unwrap().name, "COMMAND");

        // Test 2: name_filter with "HTTP" prefix - should match HTTP_REQUEST
        let results = repository
            .find_list_by(vec![], Some("HTTP".to_string()), None, None, None, None)
            .await?;

        let http_runners: Vec<_> = results
            .iter()
            .filter(|r| {
                r.data
                    .as_ref()
                    .map(|d| d.name.starts_with("HTTP"))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(
            http_runners.len(),
            1,
            "Should find 1 runner with HTTP prefix"
        );

        // Test 3: name_filter with "PYTHON" - should match PYTHON_COMMAND
        let results = repository
            .find_list_by(vec![], Some("PYTHON".to_string()), None, None, None, None)
            .await?;

        let python_runners: Vec<_> = results
            .iter()
            .filter(|r| {
                r.data
                    .as_ref()
                    .map(|d| d.name.starts_with("PYTHON"))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(
            python_runners.len(),
            1,
            "Should find 1 runner with PYTHON prefix"
        );

        // Test 4: name_filter with non-matching prefix
        let results = repository
            .find_list_by(
                vec![],
                Some("NONEXISTENT".to_string()),
                None,
                None,
                None,
                None,
            )
            .await?;

        assert_eq!(
            results.len(),
            0,
            "Should find no runners with NONEXISTENT name"
        );

        // Test 5: name_filter = None (no filter) - should return all built-in runners
        let results = repository
            .find_list_by(vec![], None, None, None, None, None)
            .await?;

        assert!(
            results.len() >= 5,
            "Should find at least 5 built-in runners when no filter applied"
        );

        Ok(())
    }

    /// Test find_list_by with runner_types filter parameter
    async fn _test_find_list_by_runner_types(pool: &'static RdbPool) -> Result<()> {
        let plugins = Arc::new(Plugins::new());
        let mcp_clients = McpServerFactory::new(McpConfig { server: vec![] });
        let p = Arc::new(RunnerSpecFactory::new(plugins, Arc::new(mcp_clients)));

        let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
        let repository = RdbRunnerRepositoryImpl::new(pool, p.clone(), id_generator);

        // Test 1: Filter by COMMAND type
        let results = repository
            .find_list_by(
                vec![RunnerType::Command as i32],
                None,
                None,
                None,
                None,
                None,
            )
            .await?;

        assert_eq!(
            results.len(),
            1,
            "Should find exactly 1 COMMAND type runner"
        );
        assert_eq!(
            results[0].data.as_ref().unwrap().runner_type,
            RunnerType::Command as i32
        );

        // Test 2: Filter by HTTP_REQUEST type
        let results = repository
            .find_list_by(
                vec![RunnerType::HttpRequest as i32],
                None,
                None,
                None,
                None,
                None,
            )
            .await?;

        assert_eq!(
            results.len(),
            1,
            "Should find exactly 1 HTTP_REQUEST type runner"
        );
        assert_eq!(
            results[0].data.as_ref().unwrap().runner_type,
            RunnerType::HttpRequest as i32
        );

        // Test 3: Filter by multiple types (COMMAND, HTTP_REQUEST, GRPC)
        let results = repository
            .find_list_by(
                vec![
                    RunnerType::Command as i32,
                    RunnerType::HttpRequest as i32,
                    RunnerType::Grpc as i32,
                ],
                None,
                None,
                None,
                None,
                None,
            )
            .await?;

        assert_eq!(
            results.len(),
            3,
            "Should find 3 runners with specified types"
        );

        for runner in &results {
            let runner_type = runner.data.as_ref().unwrap().runner_type;
            assert!(
                runner_type == RunnerType::Command as i32
                    || runner_type == RunnerType::HttpRequest as i32
                    || runner_type == RunnerType::Grpc as i32,
                "Runner type should be one of the specified types"
            );
        }

        // Test 4: Combine runner_types with name_filter
        let results = repository
            .find_list_by(
                vec![RunnerType::Command as i32, RunnerType::HttpRequest as i32],
                Some("HTTP".to_string()),
                None,
                None,
                None,
                None,
            )
            .await?;

        assert_eq!(
            results.len(),
            1,
            "Should find 1 runner with HTTP prefix and HTTP_REQUEST type"
        );
        assert_eq!(
            results[0].data.as_ref().unwrap().runner_type,
            RunnerType::HttpRequest as i32
        );

        Ok(())
    }

    /// Test find_list_by with sort_by and ascending parameters
    async fn _test_find_list_by_sort(pool: &'static RdbPool) -> Result<()> {
        let plugins = Arc::new(Plugins::new());
        let mcp_clients = McpServerFactory::new(McpConfig { server: vec![] });
        let p = Arc::new(RunnerSpecFactory::new(plugins, Arc::new(mcp_clients)));

        let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
        let repository = RdbRunnerRepositoryImpl::new(pool, p.clone(), id_generator);

        // Test 1: Sort by NAME ascending
        let results = repository
            .find_list_by(
                vec![],
                None,
                None,
                None,
                Some(proto::jobworkerp::data::RunnerSortField::Name),
                Some(true), // ascending
            )
            .await?;

        for i in 1..results.len() {
            let prev_name = &results[i - 1].data.as_ref().unwrap().name;
            let curr_name = &results[i].data.as_ref().unwrap().name;
            assert!(
                prev_name <= curr_name,
                "Names should be in ascending order: {} <= {}",
                prev_name,
                curr_name
            );
        }

        // Test 2: Sort by NAME descending
        let results = repository
            .find_list_by(
                vec![],
                None,
                None,
                None,
                Some(proto::jobworkerp::data::RunnerSortField::Name),
                Some(false), // descending
            )
            .await?;

        for i in 1..results.len() {
            let prev_name = &results[i - 1].data.as_ref().unwrap().name;
            let curr_name = &results[i].data.as_ref().unwrap().name;
            assert!(
                prev_name >= curr_name,
                "Names should be in descending order: {} >= {}",
                prev_name,
                curr_name
            );
        }

        // Test 3: Sort by RUNNER_TYPE ascending
        let results = repository
            .find_list_by(
                vec![],
                None,
                None,
                None,
                Some(proto::jobworkerp::data::RunnerSortField::RunnerType),
                Some(true), // ascending
            )
            .await?;

        for i in 1..results.len() {
            let prev_type = results[i - 1].data.as_ref().unwrap().runner_type;
            let curr_type = results[i].data.as_ref().unwrap().runner_type;
            assert!(
                prev_type <= curr_type,
                "Types should be in ascending order: {} <= {}",
                prev_type,
                curr_type
            );
        }

        // Test 4: Sort by ID (default) descending (default)
        let results = repository
            .find_list_by(vec![], None, None, None, None, None)
            .await?;

        for i in 1..results.len() {
            let prev_id = results[i - 1].id.as_ref().unwrap().value;
            let curr_id = results[i].id.as_ref().unwrap().value;
            assert!(
                prev_id >= curr_id,
                "IDs should be in descending order by default: {} >= {}",
                prev_id,
                curr_id
            );
        }

        Ok(())
    }

    /// Test count_by with various filter combinations
    async fn _test_count_by_filters(pool: &'static RdbPool) -> Result<()> {
        let plugins = Arc::new(Plugins::new());
        let mcp_clients = McpServerFactory::new(McpConfig { server: vec![] });
        let p = Arc::new(RunnerSpecFactory::new(plugins, Arc::new(mcp_clients)));

        let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
        let repository = RdbRunnerRepositoryImpl::new(pool, p.clone(), id_generator);

        // Test 1: count_by with no filters - should return all built-in runners
        let count = repository.count_by(vec![], None).await?;
        assert!(count >= 5, "Should have at least 5 built-in runners");

        // Test 2: count_by with runner_types filter
        let count = repository
            .count_by(vec![RunnerType::Command as i32], None)
            .await?;
        assert_eq!(count, 1, "Should have 1 COMMAND type runner");

        // Test 3: count_by with name_filter
        let count = repository
            .count_by(vec![], Some("HTTP".to_string()))
            .await?;
        assert_eq!(count, 1, "Should have 1 runner with HTTP prefix");

        // Test 4: count_by with both runner_types and name_filter
        let count = repository
            .count_by(
                vec![RunnerType::Command as i32, RunnerType::HttpRequest as i32],
                Some("HTTP".to_string()),
            )
            .await?;
        assert_eq!(
            count, 1,
            "Should have 1 runner with HTTP prefix and specified types"
        );

        // Test 5: count_by with non-matching filters
        let count = repository
            .count_by(vec![], Some("NONEXISTENT".to_string()))
            .await?;
        assert_eq!(count, 0, "Should have 0 runners with NONEXISTENT prefix");

        Ok(())
    }

    /// Test pagination with limit and offset
    async fn _test_find_list_by_pagination(pool: &'static RdbPool) -> Result<()> {
        let plugins = Arc::new(Plugins::new());
        let mcp_clients = McpServerFactory::new(McpConfig { server: vec![] });
        let p = Arc::new(RunnerSpecFactory::new(plugins, Arc::new(mcp_clients)));

        let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
        let repository = RdbRunnerRepositoryImpl::new(pool, p.clone(), id_generator);

        let total_count = repository.count_by(vec![], None).await?;

        assert!(
            total_count >= 2,
            "Should have at least 2 runners for pagination test, got {}",
            total_count
        );

        let page_size = 2i32;

        // Test 1: limit = page_size, offset = 0
        let results = repository
            .find_list_by(vec![], None, Some(page_size), Some(0), None, None)
            .await?;
        assert_eq!(
            results.len(),
            page_size as usize,
            "Should return {} runners",
            page_size
        );

        // Test 2: limit = page_size, offset = page_size
        let results_page2 = repository
            .find_list_by(
                vec![],
                None,
                Some(page_size),
                Some(page_size as i64),
                None,
                None,
            )
            .await?;
        assert!(
            results_page2.len() <= page_size as usize,
            "Page 2 should have at most {} runners",
            page_size
        );

        // Page 2 may be empty if total_count == page_size; only check IDs differ when non-empty
        if !results_page2.is_empty() {
            let first_id = results[0].id.as_ref().unwrap().value;
            let second_page_first_id = results_page2[0].id.as_ref().unwrap().value;
            assert_ne!(
                first_id, second_page_first_id,
                "Different pages should return different runners"
            );
        }

        // Test 3: limit larger than total
        let results = repository
            .find_list_by(vec![], None, Some(1000), Some(0), None, None)
            .await?;
        assert_eq!(
            results.len() as i64,
            total_count,
            "Should return all runners when limit > total"
        );

        // Test 4: offset larger than total
        let results = repository
            .find_list_by(vec![], None, Some(10), Some(1000), None, None)
            .await?;
        assert_eq!(results.len(), 0, "Should return empty when offset > total");

        Ok(())
    }

    // `_` and `%` in name_filter must match literally (no wildcard behaviour) on both DBs
    async fn _test_name_filter_wildcards(pool: &'static RdbPool) -> Result<()> {
        let plugins = Arc::new(Plugins::new());
        let mcp_clients = McpServerFactory::new(McpConfig { server: vec![] });
        let p = Arc::new(RunnerSpecFactory::new(plugins, Arc::new(mcp_clients)));
        let id_generator = Arc::new(crate::infra::IdGeneratorWrapper::new());
        let repository = RdbRunnerRepositoryImpl::new(pool, p, id_generator.clone());

        for name in [
            "conductor_a",
            "conductorXa",
            "100%_off",
            "100Zoff",
            "bang!x",
            "bangXx",
        ] {
            let row = RunnerRow {
                id: id_generator.generate_id()?,
                name: name.to_string(),
                description: "wildcard".to_string(),
                definition: "{}".to_string(),
                r#type: RunnerType::Plugin as i32,
                created_at: command_utils::util::datetime::now_millis(),
            };
            assert!(repository.create(&row).await?);
        }

        for (filter, expected) in [
            ("conductor_", "conductor_a"),
            ("100%", "100%_off"),
            ("100%_", "100%_off"),
            ("bang!", "bang!x"),
        ] {
            // Row-level query: rows with fake definitions cannot be converted to schemas
            let rows = repository
                .find_row_list_by_tx(
                    repository.db_pool(),
                    vec![],
                    Some(filter.to_string()),
                    None,
                    None,
                    None,
                    None,
                )
                .await?;
            let names: Vec<_> = rows.iter().map(|r| r.name.clone()).collect();
            assert_eq!(names, vec![expected.to_string()], "filter={filter}");
            let count = repository
                .count_by(vec![], Some(filter.to_string()))
                .await?;
            assert_eq!(count, 1, "count filter={filter}");
        }
        // Remove the fixtures so that other tests sharing the DB see only built-in runners
        sqlx::query("DELETE FROM runner WHERE id > 65535;")
            .execute(pool)
            .await?;
        Ok(())
    }

    #[test]
    fn test_sprint2_parameters() -> Result<()> {
        use infra_utils::infra::test::TEST_RUNTIME;
        use infra_utils::infra::test::setup_test_rdb_from;

        TEST_RUNTIME.block_on(async {
            let rdb_pool = if cfg!(feature = "mysql") {
                let pool = setup_test_rdb_from("sql/migrations/mysql").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 65535;")
                    .execute(pool)
                    .await?;
                pool
            } else {
                let pool = setup_test_rdb_from("sql/migrations/sqlite").await;
                // delete only not built-in records
                sqlx::query("DELETE FROM runner WHERE id > 65535;")
                    .execute(pool)
                    .await?;
                pool
            };

            // Run Sprint 2 new parameter tests
            _test_find_list_by_name_filter(rdb_pool).await?;
            _test_find_list_by_runner_types(rdb_pool).await?;
            _test_find_list_by_sort(rdb_pool).await?;
            _test_count_by_filters(rdb_pool).await?;
            _test_find_list_by_pagination(rdb_pool).await?;
            _test_name_filter_wildcards(rdb_pool).await?;

            Ok(())
        })
    }
}
