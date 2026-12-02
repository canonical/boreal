use boreal_sdk::worker;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use temporalio_macros::{workflow, workflow_methods};
use temporalio_sdk::{
    SyncWorkflowContext, WorkerOptions, WorkflowContext, WorkflowContextView, WorkflowResult,
};

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct MessageState {
    label: String,
    count: u32,
}

#[workflow]
struct MessageWorkflow {
    state: MessageState,
    suffix: Option<String>,
}

#[workflow_methods]
impl MessageWorkflow {
    #[init]
    fn new(_ctx: &WorkflowContextView, state: MessageState) -> Self {
        Self {
            state,
            suffix: None,
        }
    }

    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>) -> WorkflowResult<String> {
        ctx.wait_condition(|s| s.suffix.is_some()).await?;
        Ok(ctx.state(|s| {
            format!(
                "Message fixture completed: {} ({}) / {}",
                s.state.label,
                s.state.count,
                s.suffix.as_deref().expect("finish signal received"),
            )
        }))
    }

    #[query]
    fn snapshot(&self, _ctx: &WorkflowContextView) -> MessageState {
        self.state.clone()
    }

    #[update_validator(replace)]
    fn validate_replace(
        &self,
        _ctx: &WorkflowContextView,
        state: &MessageState,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if state.label.is_empty() {
            return Err("message label must not be empty".into());
        }
        Ok(())
    }

    #[update]
    fn replace(
        &mut self,
        _ctx: &mut SyncWorkflowContext<Self>,
        state: MessageState,
    ) -> (String, u32) {
        self.state = state;
        (self.state.label.clone(), self.state.count)
    }

    #[signal]
    fn finish(&mut self, _ctx: &mut SyncWorkflowContext<Self>, suffix: String) {
        self.suffix = Some(suffix);
    }
}

pub fn options(queue: String) -> worker::Result<WorkerOptions> {
    Ok(WorkerOptions::new(queue)
        .graceful_shutdown_period(worker::DEFAULT_SHUTDOWN_GRACE)
        .register_workflow::<MessageWorkflow>()?
        .build())
}
