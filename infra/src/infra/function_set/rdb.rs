use super::rows::{FunctionSetRow, FunctionSetTargetRow, RUNNER_TYPE};
use crate::infra::IdGeneratorWrapper;
use crate::infra::UseIdGenerator;
use anyhow::{Context, Result};
use async_trait::async_trait;
use infra_utils::infra::rdb::Rdb;
use infra_utils::infra::rdb::RdbPool;
use infra_utils::infra::rdb::UseRdbPool;
use jobworkerp_base::error::JobWorkerError;
use proto::jobworkerp::data::RunnerId;
use proto::jobworkerp::function::data::{
    FunctionSet, FunctionSetData, FunctionSetId, FunctionUsing,
};
use sqlx::{Executor, Transaction};
use std::sync::Arc;

#[async_trait]
pub trait FunctionSetRepository: UseRdbPool + UseIdGenerator + Sync + Send {
    async fn create(
        &self,
        tx: &mut Transaction<'_, Rdb>,
        function_set: &FunctionSetData,
    ) -> Result<FunctionSetId> {
        let id: i64 = self.id_generator().generate_id()?;
        let res = sqlx::query::<Rdb>(
            "INSERT INTO `function_set` (
            `id`,
            `name`,
            `description`,
            `category`
            ) VALUES (?,?,?,?)",
        )
        .bind(id)
        .bind(&function_set.name)
        .bind(&function_set.description)
        .bind(function_set.category)
        .execute(&mut **tx)
        .await
        .map_err(JobWorkerError::DBError)?;

        if res.rows_affected() > 0 {
            let set_id = FunctionSetId { value: id };

            // Insert targets if there are any
            if !function_set.targets.is_empty() {
                self.create_targets(&mut *tx, &set_id, function_set.targets.clone())
                    .await?;
            }

            Ok(set_id)
        } else {
            // no record?
            Err(JobWorkerError::RuntimeError(format!(
                "Cannot insert function_set (logic error?): {function_set:?}"
            ))
            .into())
        }
    }

    async fn create_targets(
        &self,
        tx: &mut Transaction<'_, Rdb>,
        set_id: &FunctionSetId,
        targets: Vec<FunctionUsing>,
    ) -> Result<usize> {
        if targets.is_empty() {
            return Ok(0);
        }

        let target_tuples: Vec<(i64, i32, Option<String>)> = targets
            .iter()
            .filter_map(|fusing| FunctionSetTargetRow::from_function_using(set_id.value, fusing))
            .collect();

        if target_tuples.is_empty() {
            return Ok(0);
        }

        let values_placeholder = "(?, ?, ?, ?)".to_string();
        let values: Vec<String> =
            std::iter::repeat_n(values_placeholder, target_tuples.len()).collect();

        let query = format!(
            "INSERT INTO `function_set_target` (
            `set_id`,
            `target_id`,
            `target_type`,
            `using`
            ) VALUES {}",
            values.join(",")
        );

        // AssertSqlSafe: VALUES tuples are fixed placeholders with bound values (no user
        // input in the SQL text).
        let mut q = sqlx::query::<Rdb>(sqlx::AssertSqlSafe(query));

        // Bind all parameters for each target
        for (target_id, target_type, using) in &target_tuples {
            q = q
                .bind(set_id.value)
                .bind(target_id)
                .bind(target_type)
                .bind(using);
        }

        // Execute the query
        let res = q
            .execute(&mut **tx)
            .await
            .map_err(JobWorkerError::DBError)?;

        Ok(res.rows_affected() as usize)
    }

    async fn update(
        &self,
        tx: &mut Transaction<'_, Rdb>,
        id: &FunctionSetId,
        function_set: &FunctionSetData,
    ) -> Result<bool> {
        // Update the main function_set table
        let updated = sqlx::query(
            "UPDATE `function_set` SET
            `name` = ?,
            `description` = ?,
            `category` = ?
            WHERE `id` = ?;",
        )
        .bind(&function_set.name)
        .bind(&function_set.description)
        .bind(function_set.category)
        .bind(id.value)
        .execute(&mut **tx)
        .await
        .map(|r| r.rows_affected() > 0)
        .map_err(JobWorkerError::DBError)
        .context(format!("error in update function_set: id = {}", id.value))?;

        sqlx::query("DELETE FROM `function_set_target` WHERE `set_id` = ?;")
            .bind(id.value)
            .execute(&mut **tx)
            .await
            .map_err(JobWorkerError::DBError)
            .context(format!(
                "error deleting function_set_targets: set_id = {}",
                id.value
            ))?;

        if !function_set.targets.is_empty() {
            self.create_targets(&mut *tx, id, function_set.targets.clone())
                .await?;
        }

        Ok(updated)
    }

    async fn delete(&self, id: &FunctionSetId) -> Result<bool> {
        self.delete_tx(self.db_pool(), id).await
    }

    async fn delete_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        id: &FunctionSetId,
    ) -> Result<bool> {
        let del = sqlx::query::<Rdb>("DELETE FROM `function_set` WHERE `id` = ?;")
            .bind(id.value)
            .execute(tx)
            .await
            .map(|r| r.rows_affected() > 0)
            .map_err(JobWorkerError::DBError)?;
        Ok(del)
    }

    async fn find(&self, id: &FunctionSetId) -> Result<Option<FunctionSet>> {
        let pool = self.db_pool();
        let row = self.find_row_tx(pool, id).await?;

        if let Some(fs_row) = row {
            let targets = self.find_targets_by_set_id(pool, fs_row.id).await?;
            Ok(Some(fs_row.to_proto(targets)))
        } else {
            Ok(None)
        }
    }

    async fn find_by_name(&self, name: &str) -> Result<Option<FunctionSet>> {
        let pool = self.db_pool();
        let row = self.find_row_by_name_tx(pool, name).await?;

        if let Some(fs_row) = row {
            let targets = self.find_targets_by_set_id(pool, fs_row.id).await?;
            Ok(Some(fs_row.to_proto(targets)))
        } else {
            Ok(None)
        }
    }

    async fn find_row_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        id: &FunctionSetId,
    ) -> Result<Option<FunctionSetRow>> {
        let function_set =
            sqlx::query_as::<Rdb, FunctionSetRow>("SELECT * FROM `function_set` WHERE `id` = ?;")
                .bind(id.value)
                .fetch_optional(tx)
                .await
                .map_err(JobWorkerError::DBError)
                .context(format!("error in find: id = {}", id.value))?;

        Ok(function_set)
    }

    async fn find_row_by_name_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        name: &str,
    ) -> Result<Option<FunctionSetRow>> {
        let function_set =
            sqlx::query_as::<Rdb, FunctionSetRow>("SELECT * FROM `function_set` WHERE `name` = ?;")
                .bind(name)
                .fetch_optional(tx)
                .await
                .map_err(JobWorkerError::DBError)
                .context(format!("error in find_by_name: name = {name}"))?;

        Ok(function_set)
    }

    async fn find_targets_by_set_id<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        set_id: i64,
    ) -> Result<Vec<super::rows::FunctionSetTargetRow>> {
        sqlx::query_as::<Rdb, super::rows::FunctionSetTargetRow>(
            "SELECT * FROM `function_set_target` WHERE `set_id` = ?;",
        )
        .bind(set_id)
        .fetch_all(tx)
        .await
        .map_err(JobWorkerError::DBError)
        .context(format!("error finding targets for set_id = {set_id}"))
    }

    async fn find_list(
        &self,
        limit: Option<&i32>,
        offset: Option<&i64>,
    ) -> Result<Vec<FunctionSet>> {
        let pool = self.db_pool();
        let rows = self.find_row_list_tx(pool, limit, offset).await?;

        // For each function set, fetch its targets and convert to proto
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let targets = self.find_targets_by_set_id(pool, row.id).await?;
            result.push(row.to_proto(targets));
        }

        Ok(result)
    }

    async fn find_row_list_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        limit: Option<&i32>,
        offset: Option<&i64>,
    ) -> Result<Vec<FunctionSetRow>> {
        if let Some(l) = limit {
            sqlx::query_as::<_, FunctionSetRow>(
                "SELECT * FROM `function_set` ORDER BY `id` DESC LIMIT ? OFFSET ?;",
            )
            .bind(l)
            .bind(offset.unwrap_or(&0i64))
            .fetch_all(tx)
        } else {
            // fetch all!
            sqlx::query_as::<_, FunctionSetRow>("SELECT * FROM `function_set` ORDER BY `id` DESC;")
                .fetch_all(tx)
        }
        .await
        .map_err(JobWorkerError::DBError)
        .context(format!("error in find_list: ({limit:?}, {offset:?})"))
    }

    /// Function sets that use the runner `runner_id` directly (not through
    /// a worker).
    async fn find_row_list_by_runner_id_tx<'c, E: Executor<'c, Database = Rdb>>(
        &self,
        tx: E,
        runner_id: &RunnerId,
    ) -> Result<Vec<FunctionSetRow>> {
        // A subquery rather than a join: deleting a set leaves its target
        // rows behind, and a set may use the runner more than once (with
        // different `using`), neither of which may produce a row here.
        sqlx::query_as::<Rdb, FunctionSetRow>(
            "SELECT * FROM `function_set` WHERE `id` IN (
                SELECT `set_id` FROM `function_set_target`
                WHERE `target_type` = ? AND `target_id` = ?
            ) ORDER BY `id`;",
        )
        .bind(RUNNER_TYPE)
        .bind(runner_id.value)
        .fetch_all(tx)
        .await
        .map_err(JobWorkerError::DBError)
        .context(format!(
            "error in find_row_list_by_runner_id: runner_id = {}",
            runner_id.value
        ))
    }

    async fn count_list_tx<'c, E: Executor<'c, Database = Rdb>>(&self, tx: E) -> Result<i64> {
        sqlx::query_scalar("SELECT count(*) as count FROM `function_set`;")
            .fetch_one(tx)
            .await
            .map_err(JobWorkerError::DBError)
            .context("error in count_list".to_string())
    }
}

#[derive(Clone, Debug)]
pub struct FunctionSetRepositoryImpl {
    id_generator: Arc<IdGeneratorWrapper>,
    pool: &'static RdbPool,
}

pub trait UseFunctionSetRepository {
    fn function_set_repository(&self) -> &FunctionSetRepositoryImpl;
}

impl FunctionSetRepositoryImpl {
    pub fn new(id_generator: Arc<IdGeneratorWrapper>, pool: &'static RdbPool) -> Self {
        Self { id_generator, pool }
    }
}

impl UseRdbPool for FunctionSetRepositoryImpl {
    fn db_pool(&self) -> &RdbPool {
        self.pool
    }
}

impl UseIdGenerator for FunctionSetRepositoryImpl {
    fn id_generator(&self) -> &IdGeneratorWrapper {
        &self.id_generator
    }
}

impl FunctionSetRepository for FunctionSetRepositoryImpl {}

mod test {
    use super::FunctionSetRepository;
    use super::FunctionSetRepositoryImpl;
    use crate::infra::IdGeneratorWrapper;
    use anyhow::Context;
    use anyhow::Result;
    use infra_utils::infra::rdb::RdbPool;
    use infra_utils::infra::rdb::UseRdbPool;
    use proto::jobworkerp::data::{RunnerId, WorkerId};
    use proto::jobworkerp::function::data::{
        FunctionId, FunctionSet, FunctionSetData, FunctionUsing, function_id,
    };
    use std::sync::Arc;

    async fn _test_repository(pool: &'static RdbPool) -> Result<()> {
        let repository = FunctionSetRepositoryImpl::new(Arc::new(IdGeneratorWrapper::new()), pool);
        let db = repository.db_pool();
        let data = Some(FunctionSetData {
            name: "hoge1".to_string(),
            description: "hoge2".to_string(),
            category: 4,
            targets: vec![
                FunctionUsing {
                    function_id: Some(FunctionId {
                        id: Some(function_id::Id::RunnerId(RunnerId { value: 10 })),
                    }),
                    using: None,
                },
                FunctionUsing {
                    function_id: Some(FunctionId {
                        id: Some(function_id::Id::WorkerId(WorkerId { value: 20 })),
                    }),
                    using: None,
                },
            ],
        });

        let mut tx = db.begin().await.context("error in test")?;
        let id = repository.create(&mut tx, &data.clone().unwrap()).await?;
        assert!(id.value > 0);
        tx.commit().await.context("error in test delete commit")?;

        let id1 = id;
        let expect = FunctionSet {
            id: Some(id1),
            data,
        };

        // find
        let found = repository.find(&id1).await?;
        assert_eq!(Some(&expect), found.as_ref());

        // update
        tx = db.begin().await.context("error in test")?;
        let update = FunctionSetData {
            name: "fuga1".to_string(),
            description: "fuga2".to_string(),
            category: 5,
            targets: vec![
                FunctionUsing {
                    function_id: Some(FunctionId {
                        id: Some(function_id::Id::RunnerId(RunnerId { value: 30 })),
                    }),
                    using: None,
                },
                FunctionUsing {
                    function_id: Some(FunctionId {
                        id: Some(function_id::Id::WorkerId(WorkerId { value: 40 })),
                    }),
                    using: None,
                },
            ],
        };
        let updated = repository
            .update(&mut tx, &expect.id.unwrap(), &update)
            //            .upsert(&mut tx, &expect.id.clone().unwrap(), &update)
            .await?;
        assert!(updated);
        tx.commit().await.context("error in test delete commit")?;

        // find
        let found = repository.find(&expect.id.unwrap()).await?;
        assert_eq!(&update, &found.unwrap().data.unwrap());
        let count = repository.count_list_tx(repository.db_pool()).await?;
        assert_eq!(1, count);

        // delete record
        tx = db.begin().await.context("error in test")?;
        let del = repository.delete_tx(&mut *tx, &expect.id.unwrap()).await?;
        tx.commit().await.context("error in test delete commit")?;
        assert!(del, "delete error");
        Ok(())
    }

    #[test]
    fn run_test() -> Result<()> {
        use infra_utils::infra::test::TEST_RUNTIME;
        use infra_utils::infra::test::setup_test_rdb_from;
        TEST_RUNTIME.block_on(async {
            let rdb_pool = if cfg!(feature = "mysql") {
                let pool = setup_test_rdb_from("sql/migrations/mysql").await;
                sqlx::query("TRUNCATE TABLE function_set;")
                    .execute(pool)
                    .await?;
                pool
            } else {
                let pool = setup_test_rdb_from("sql/migrations/sqlite").await;
                sqlx::query("DELETE FROM function_set;")
                    .execute(pool)
                    .await?;
                pool
            };
            _test_repository(rdb_pool).await
        })
    }

    #[test]
    fn function_sets_are_found_by_the_runner_they_use() -> Result<()> {
        use crate::infra::UseIdGenerator;
        use infra_utils::infra::test::{TEST_RUNTIME, setup_test_rdb_from};

        fn targeting(id: function_id::Id, using: Option<&str>) -> FunctionUsing {
            FunctionUsing {
                function_id: Some(FunctionId { id: Some(id) }),
                using: using.map(str::to_string),
            }
        }

        TEST_RUNTIME.block_on(async {
            let pool = setup_test_rdb_from(if cfg!(feature = "mysql") {
                "sql/migrations/mysql"
            } else {
                "sql/migrations/sqlite"
            })
            .await;
            let repository =
                FunctionSetRepositoryImpl::new(Arc::new(IdGeneratorWrapper::new()), pool);
            // Target rows of deleted sets stay in the shared database, so the
            // runner id and set names must be new to it.
            let target = repository.id_generator().generate_id()?;
            let runner = || function_id::Id::RunnerId(RunnerId { value: target });
            let worker = || function_id::Id::WorkerId(WorkerId { value: target });
            let suffix = command_utils::util::datetime::now_millis();
            let sets = [
                (
                    format!("uses_runner_twice_{suffix}"),
                    vec![
                        targeting(runner(), None),
                        targeting(runner(), Some("other_method")),
                    ],
                ),
                (
                    format!("uses_worker_{suffix}"),
                    vec![targeting(worker(), None)],
                ),
                (format!("deleted_{suffix}"), vec![targeting(runner(), None)]),
            ];
            let mut ids = Vec::new();
            let mut tx = pool.begin().await?;
            for (name, targets) in &sets {
                let data = FunctionSetData {
                    name: name.clone(),
                    description: String::new(),
                    category: 0,
                    targets: targets.clone(),
                };
                ids.push(repository.create(&mut tx, &data).await?);
            }
            repository.delete_tx(&mut *tx, &ids[2]).await?;
            tx.commit().await?;

            let found = repository
                .find_row_list_by_runner_id_tx(pool, &RunnerId { value: target })
                .await;

            for id in &ids[..2] {
                repository.delete_tx(pool, id).await?;
            }
            let names: Vec<String> = found?.into_iter().map(|row| row.name).collect();
            assert_eq!(names, vec![sets[0].0.clone()]);
            Ok(())
        })
    }

    #[test]
    fn test_function_id_roundtrip_conversion() -> Result<()> {
        use crate::infra::function_set::rows::FunctionSetTargetRow;

        // Test Runner ID conversion with using
        let runner_function_using = FunctionUsing {
            function_id: Some(FunctionId {
                id: Some(function_id::Id::RunnerId(RunnerId { value: 123 })),
            }),
            using: Some("test_using".to_string()),
        };

        let (target_id, target_type, using) =
            FunctionSetTargetRow::from_function_using(1, &runner_function_using)
                .expect("Should convert Runner FunctionUsing");

        assert_eq!(target_id, 123);
        assert_eq!(target_type, 0); // RUNNER_TYPE
        assert_eq!(using, Some("test_using".to_string()));

        let target_row = FunctionSetTargetRow {
            id: 1,
            set_id: 1,
            target_id,
            target_type,
            using,
        };

        let converted_back = target_row.to_function_using();
        assert_eq!(converted_back, runner_function_using);

        // Test Worker ID conversion
        let worker_function_using = FunctionUsing {
            function_id: Some(FunctionId {
                id: Some(function_id::Id::WorkerId(WorkerId { value: 456 })),
            }),
            using: None,
        };

        let (target_id, target_type, using) =
            FunctionSetTargetRow::from_function_using(2, &worker_function_using)
                .expect("Should convert Worker FunctionUsing");

        assert_eq!(target_id, 456);
        assert_eq!(target_type, 1); // WORKER_TYPE
        assert_eq!(using, None);

        let target_row = FunctionSetTargetRow {
            id: 2,
            set_id: 2,
            target_id,
            target_type,
            using,
        };

        let converted_back = target_row.to_function_using();
        assert_eq!(converted_back, worker_function_using);

        Ok(())
    }

    #[test]
    fn test_function_id_none_handling() {
        use crate::infra::function_set::rows::FunctionSetTargetRow;

        // Test FunctionUsing with None function_id
        let none_function_using = FunctionUsing {
            function_id: Some(FunctionId { id: None }),
            using: None,
        };

        let result = FunctionSetTargetRow::from_function_using(1, &none_function_using);
        assert!(
            result.is_none(),
            "Should return None for FunctionId with no id set"
        );
    }

    #[test]
    fn test_unknown_target_type_handling() {
        use crate::infra::function_set::rows::FunctionSetTargetRow;

        // Test unknown target_type
        let target_row = FunctionSetTargetRow {
            id: 1,
            set_id: 1,
            target_id: 999,
            target_type: 99, // Unknown type
            using: None,
        };

        let function_using = target_row.to_function_using();
        assert!(
            function_using.function_id.is_none()
                || function_using
                    .function_id
                    .as_ref()
                    .map(|fid| fid.id.is_none())
                    .unwrap_or(false),
            "Should return FunctionUsing with None function_id for unknown target_type"
        );
    }
}
