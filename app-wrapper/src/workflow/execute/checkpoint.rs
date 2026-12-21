use crate::workflow::execute::{
    checkpoint::repository::CheckPointRepositoryWithId,
    context::{TaskContext, WorkflowContext, WorkflowPosition},
    task::ExecutionId,
};
use anyhow::Result;
use jobworkerp_runner::jobworkerp::runner::{WorkflowRunnerSettings, workflow_run_args};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub mod repository;

/// The context variable a resumed workflow reads the resume value from.
const USER_INPUT_VARIABLE: &str = "user_input";

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct CheckPointContext {
    pub workflow: WorkflowCheckPointContext,
    pub task: TaskCheckPointContext,
    pub position: WorkflowPosition,
    /// The worker settings of the run that saved it (see [`worker_checkpoint_owner`]);
    /// None unless those settings fix the workflow. Optional for checkpoints saved
    /// before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Arc<str>>,
    /// Whether it was saved where the workflow waited for input.
    #[serde(default)]
    pub wait: bool,
    /// Whether `position` is a task that already completed, so a resume continues
    /// after it instead of running it again. Waits saved before this existed point
    /// at the next task and leave it false.
    #[serde(default)]
    pub completed: bool,
}
impl CheckPointContext {
    pub async fn new(workflow: &WorkflowContext, task: &TaskContext) -> Self {
        let position = task.position.read().await.clone();
        Self::capture(workflow, task, position, false).await
    }

    /// The checkpoint of a wait, saved at the waiting task's `position`: a resume
    /// treats that task as completed with its saved output and continues after it.
    pub async fn new_at_wait(
        workflow: &WorkflowContext,
        task: &TaskContext,
        position: WorkflowPosition,
    ) -> Self {
        Self::capture(workflow, task, position, true).await
    }

    async fn capture(
        workflow: &WorkflowContext,
        task: &TaskContext,
        position: WorkflowPosition,
        wait: bool,
    ) -> Self {
        Self {
            workflow: WorkflowCheckPointContext::new(workflow).await,
            task: TaskCheckPointContext::new(task).await,
            position,
            owner: workflow.checkpoint_owner.clone(),
            wait,
            completed: wait,
        }
    }

    /// Resume with `value`: the checkpointed task outputs it, the flow continues with
    /// the next task, and the workflow reads it as `$user_input`. A completed task
    /// passes the value to the next task; a task that runs again reads it only as
    /// `$user_input`.
    pub fn with_resume_output(mut self, value: serde_json::Value) -> Self {
        Arc::make_mut(&mut self.workflow.context_variables)
            .insert(USER_INPUT_VARIABLE.to_string(), value.clone());
        self.task.output = Arc::new(value);
        self.task.flow_directive = "continue".to_string();
        self
    }

    /// Whether a run bound to `owner` may resume from this saved checkpoint. A run
    /// whose settings fix the workflow resumes only where its own settings waited, so
    /// callers cannot plant a checkpoint or turn an ordinary one into a resume point.
    /// Other runs resume only from checkpoints no such run saved: those hold the
    /// settings context of the worker that fixed the workflow.
    pub fn is_resumable_by(&self, owner: Option<&str>) -> bool {
        match owner {
            Some(owner) => self.wait && self.owner.as_deref() == Some(owner),
            None => self.owner.is_none(),
        }
    }
    /// The checkpoint described by checkpoint data from the args, at `position`.
    pub fn from_workflow_run(
        data: &workflow_run_args::checkpoint::CheckPointContext,
        position: &str,
    ) -> Result<Self> {
        let workflow = data
            .workflow
            .as_ref()
            .ok_or(anyhow::anyhow!("Workflow context is missing"))?;
        let task = data
            .task
            .as_ref()
            .ok_or(anyhow::anyhow!("Task context is missing"))?;
        Ok(CheckPointContext {
            workflow: WorkflowCheckPointContext {
                name: workflow.name.clone(),
                input: serde_json::from_str(&workflow.input).unwrap_or_default(),
                context_variables: serde_json::from_str(&workflow.context_variables)
                    .unwrap_or_default(),
            },
            task: TaskCheckPointContext {
                input: serde_json::from_str(&task.input).unwrap_or_default(),
                output: serde_json::from_str(&task.output).unwrap_or_default(),
                context_variables: serde_json::from_str(&task.context_variables)
                    .unwrap_or_default(),
                flow_directive: task.flow_directive.clone(),
            },
            position: WorkflowPosition::parse(position)?,
            owner: None,
            wait: false,
            completed: false,
        })
    }
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct WorkflowCheckPointContext {
    pub name: String,
    pub input: Arc<serde_json::Value>,
    pub context_variables: Arc<serde_json::Map<String, serde_json::Value>>,
}
impl WorkflowCheckPointContext {
    pub async fn new(workflow: &WorkflowContext) -> Self {
        Self {
            name: workflow.name.clone(),
            input: workflow.input.clone(),
            context_variables: Arc::new(super::context::context_variables_to_json(
                &*workflow.context_variables.lock().await,
            )),
        }
    }
}
#[cfg(test)]
impl CheckPointContext {
    /// A checkpoint at `position` whose workflow context is `context` (a JSON
    /// object), with empty input and task state.
    pub(crate) fn for_test(context: serde_json::Value, position: &str) -> Self {
        Self {
            workflow: WorkflowCheckPointContext {
                name: "test".to_string(),
                input: Arc::new(serde_json::json!({})),
                context_variables: Arc::new(context.as_object().cloned().unwrap_or_default()),
            },
            task: TaskCheckPointContext {
                input: Arc::new(serde_json::json!({})),
                output: Arc::new(serde_json::json!({})),
                context_variables: Arc::new(serde_json::Map::new()),
                flow_directive: "continue".to_string(),
            },
            position: WorkflowPosition::parse(position).unwrap(),
            owner: None,
            wait: false,
            completed: false,
        }
    }
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct TaskCheckPointContext {
    pub input: Arc<serde_json::Value>,
    pub output: Arc<serde_json::Value>,
    pub context_variables: Arc<serde_json::Map<String, serde_json::Value>>,
    pub flow_directive: String,
}
impl TaskCheckPointContext {
    pub async fn new(task: &TaskContext) -> Self {
        Self {
            input: task.input.clone(),
            output: task.output.clone(),
            context_variables: Arc::new(super::context::context_variables_to_json(
                &*task.context_variables.lock().await,
            )),
            flow_directive: task.flow_directive.to_string(),
        }
    }
}

/// The owner a worker with these settings records in its checkpoints and requires of
/// the checkpoints it resumes from: a digest of the settings bytes as stored on the
/// worker, or None unless the settings fix the workflow. Re-encoding the decoded message
/// is avoided because protobuf encoding is not guaranteed to be stable.
pub fn worker_checkpoint_owner(
    raw_settings: &[u8],
    settings: &WorkflowRunnerSettings,
) -> Option<Arc<str>> {
    let fixes_workflow =
        settings.workflow_source.is_some() && !settings.allow_workflow_source_override;
    fixes_workflow.then(|| {
        Sha256::digest(raw_settings)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            .into()
    })
}

/// The checkpoint saved at `position` under `execution_id` if a run bound to `owner`
/// may resume from it, else None.
pub async fn load_resumable_checkpoint(
    repository: &dyn CheckPointRepositoryWithId,
    execution_id: &ExecutionId,
    workflow_name: &str,
    position: &str,
    owner: Option<&str>,
) -> Result<Option<CheckPointContext>> {
    let saved = repository
        .get_checkpoint_with_id(execution_id, workflow_name, position)
        .await?;
    Ok(saved.filter(|checkpoint| checkpoint.is_resumable_by(owner)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_output_becomes_the_task_output_and_user_input() {
        let mut checkpoint =
            CheckPointContext::for_test(serde_json::json!({"kept": 1}), "/do/1/next");
        checkpoint.task.flow_directive = "end".to_string();
        let resumed = checkpoint.with_resume_output(serde_json::json!({"ok": true}));
        assert_eq!(*resumed.task.output, serde_json::json!({"ok": true}));
        assert_eq!(resumed.task.flow_directive, "continue");
        assert_eq!(
            resumed.workflow.context_variables["user_input"],
            serde_json::json!({"ok": true})
        );
        assert_eq!(
            resumed.workflow.context_variables["kept"],
            serde_json::json!(1)
        );
    }

    #[test]
    fn only_the_owner_resumes_from_its_own_wait() {
        let mut checkpoint = CheckPointContext::for_test(serde_json::json!({}), "/do/1/next");
        assert!(checkpoint.is_resumable_by(None));
        assert!(
            !checkpoint.is_resumable_by(Some("owner")),
            "ownerless checkpoint"
        );

        checkpoint.owner = Some("owner".into());
        assert!(!checkpoint.is_resumable_by(Some("owner")), "not a wait");

        checkpoint.wait = true;
        assert!(checkpoint.is_resumable_by(Some("owner")));
        assert!(!checkpoint.is_resumable_by(Some("other")));
        assert!(
            !checkpoint.is_resumable_by(None),
            "a run no settings bind reads an owned checkpoint"
        );
    }

    #[test]
    fn checkpoints_saved_before_the_owner_existed_still_load() {
        let mut saved = serde_json::to_value(CheckPointContext::for_test(
            serde_json::json!({}),
            "/do/0/a",
        ))
        .unwrap();
        let fields = saved.as_object_mut().unwrap();
        fields.remove("owner");
        fields.remove("wait");
        fields.remove("completed");
        let checkpoint: CheckPointContext = serde_json::from_value(saved).unwrap();
        assert_eq!(checkpoint.owner, None);
        assert!(!checkpoint.wait);
        assert!(!checkpoint.completed);
    }

    #[tokio::test]
    async fn only_a_wait_saves_a_completed_task() {
        let workflow = WorkflowContext::new_empty();
        let task = TaskContext::new_empty();
        let position = WorkflowPosition::parse("/ROOT/do/0/a").unwrap();
        assert!(
            CheckPointContext::new_at_wait(&workflow, &task, position)
                .await
                .completed
        );
        assert!(!CheckPointContext::new(&workflow, &task).await.completed);
    }

    #[test]
    fn only_settings_that_fix_the_workflow_have_an_owner() {
        use jobworkerp_runner::jobworkerp::runner::workflow_runner_settings::WorkflowSource;
        let fixed = WorkflowRunnerSettings {
            workflow_source: Some(WorkflowSource::WorkflowUrl("wf.yaml".to_string())),
            ..Default::default()
        };
        let owner = worker_checkpoint_owner(b"settings", &fixed).expect("fixed settings");
        assert_eq!(owner.len(), 64, "hex SHA-256");
        assert_eq!(
            worker_checkpoint_owner(b"settings", &fixed),
            Some(owner.clone())
        );
        assert_ne!(worker_checkpoint_owner(b"settings2", &fixed), Some(owner));

        let overridable = WorkflowRunnerSettings {
            allow_workflow_source_override: true,
            ..fixed.clone()
        };
        assert_eq!(worker_checkpoint_owner(b"settings", &overridable), None);
        assert_eq!(
            worker_checkpoint_owner(b"", &WorkflowRunnerSettings::default()),
            None
        );
    }
}
