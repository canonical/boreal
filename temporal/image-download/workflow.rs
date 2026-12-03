use std::{io, time::Duration};

use boreal_sdk::worker;
use futures::{
    future::{self, Either},
    pin_mut,
};
use serde::{Deserialize, Serialize};
use temporalio_common::RetryPolicy;
use temporalio_macros::{workflow, workflow_methods};
use temporalio_sdk::{
    ActivityCancellationType, ActivityExecutionError, ActivityOptions, ApplicationFailure,
    CancellableFuture, ChildWorkflowOptions, SyncWorkflowContext, TimerResult, WorkflowContext,
    WorkflowContextView, WorkflowResult, WorkflowTermination,
};

use cachy::{
    cache::{Cache, Lookup, Snapshot},
    image::{self, Activities, Browse, Candidate, Download, Receipt},
};

const SELECTION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

fn options(task_queue: &str, seconds: u64) -> Result<ActivityOptions, WorkflowTermination> {
    let credential_owner = task_queue
        .strip_suffix("-image-download")
        .filter(|owner| !owner.is_empty())
        .ok_or_else(|| rejected("invalid image download task queue"))?;
    Ok(
        ActivityOptions::with_schedule_to_close_timeout(Duration::from_secs(seconds))
            .task_queue(worker::vault_task_queue(credential_owner))
            .do_not_eagerly_execute(true)
            .heartbeat_timeout(Duration::from_secs(20))
            .cancellation_type(ActivityCancellationType::WaitCancellationCompleted)
            .retry_policy(RetryPolicy::builder().maximum_attempts(1).build())
            .build(),
    )
}

fn rejected(message: &'static str) -> WorkflowTermination {
    ApplicationFailure::new(io::Error::other(message)).into()
}

fn activity_failure(error: ActivityExecutionError) -> WorkflowTermination {
    match error {
        ActivityExecutionError::Cancelled(_) => WorkflowTermination::cancelled(),
        error => error.into(),
    }
}

#[workflow]
#[derive(Default)]
pub struct ImageDownloadDirect;

#[workflow_methods]
impl ImageDownloadDirect {
    #[run(name = "image-download-direct")]
    pub async fn run(ctx: &mut WorkflowContext<Self>, input: Download) -> WorkflowResult<Receipt> {
        if !input.valid() {
            return Err(rejected("invalid image source or expected size"));
        }
        ctx.execute_activity(
            Activities::download_image,
            input,
            options(ctx.task_queue(), 3600)?,
        )
        .await
        .map_err(activity_failure)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Selection {
    Discovering,
    Waiting {
        candidates: Vec<Candidate>,
        rejection: Option<Rejection>,
    },
    Selected {
        candidate: Candidate,
    },
    Empty,
    Expired,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Rejection {
    candidate_id: u32,
    reason: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pick {
    candidate_id: u32,
}

impl Selection {
    fn select(&mut self, candidate_id: u32) {
        if let Self::Waiting {
            candidates,
            rejection,
        } = self
        {
            match candidates
                .iter()
                .find(|candidate| candidate.id == candidate_id)
            {
                Some(candidate) => {
                    *self = Self::Selected {
                        candidate: candidate.clone(),
                    }
                }
                None => {
                    *rejection = Some(Rejection {
                        candidate_id,
                        reason: "unknown candidate id".into(),
                    })
                }
            }
        }
    }
}

#[workflow]
pub struct ImageDownload {
    input: Browse,
    selection: Selection,
}

#[workflow_methods]
impl ImageDownload {
    #[init]
    fn new(_ctx: &WorkflowContextView, input: Browse) -> Self {
        Self {
            input,
            selection: Selection::Discovering,
        }
    }

    #[run(name = "image-download")]
    pub async fn run(ctx: &mut WorkflowContext<Self>) -> WorkflowResult<Receipt> {
        let input = ctx.state(|state| state.input.clone());
        if image::directory(&input.directory).is_none() {
            return Err(rejected("invalid image directory"));
        }
        let share = input.share;
        let cache_options = || {
            ActivityOptions::with_schedule_to_close_timeout(Duration::from_secs(5))
                .retry_policy(RetryPolicy::builder().maximum_attempts(1).build())
                .build()
        };
        let candidates = match ctx
            .execute_activity(Cache::lookup, input.clone(), cache_options())
            .await
            .map_err(activity_failure)?
        {
            Lookup::Fresh { candidates } => candidates,
            Lookup::Missing | Lookup::Stale => {
                let candidates = ctx
                    .execute_activity(
                        Activities::list_images,
                        input.clone(),
                        options(ctx.task_queue(), 90)?,
                    )
                    .await
                    .map_err(activity_failure)?;
                ctx.execute_activity(
                    Cache::publish,
                    Snapshot {
                        scope: input,
                        candidates: candidates.clone(),
                    },
                    cache_options(),
                )
                .await
                .map_err(activity_failure)?;
                candidates
            }
        };
        if candidates.is_empty() {
            ctx.state_mut(|state| state.selection = Selection::Empty);
            return Err(rejected("no ISO candidates in this directory"));
        }
        ctx.state_mut(|state| {
            state.selection = Selection::Waiting {
                candidates,
                rejection: None,
            }
        });

        let timer = ctx.timer(SELECTION_TIMEOUT);
        let selected =
            ctx.wait_condition(|state| matches!(state.selection, Selection::Selected { .. }));
        pin_mut!(selected);
        match future::select(selected, timer).await {
            Either::Left((result, timer)) => {
                timer.cancel();
                result?;
            }
            Either::Right((TimerResult::Cancelled, _)) => {
                return Err(WorkflowTermination::cancelled());
            }
            Either::Right((TimerResult::Fired, _)) => {
                ctx.state_mut(|state| state.selection = Selection::Expired);
                return Err(rejected("image selection expired"));
            }
        }
        let request = ctx.state(|state| match &state.selection {
            Selection::Selected { candidate } => Download {
                share,
                source: candidate.source.clone(),
                expected_bytes: Some(candidate.bytes),
            },
            _ => unreachable!("selection wait returned without a selection"),
        });
        ctx.start_child_workflow(
            ImageDownloadDirect::run,
            request,
            ChildWorkflowOptions::workflow_id(format!("cachy-download-{}", ctx.run_id())),
        )
        .await?
        .result()
        .await
        .map_err(Into::into)
    }

    #[query]
    fn candidates(&self, _ctx: &WorkflowContextView) -> Selection {
        self.selection.clone()
    }

    #[signal(name = "select-image")]
    fn select_image(&mut self, _ctx: &mut SyncWorkflowContext<Self>, pick: Pick) {
        self.selection.select(pick.candidate_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_download_uses_the_worker_owners_vault() {
        let activity = options("sutton-image-download", 90).unwrap();
        assert_eq!(activity.task_queue.as_deref(), Some("sutton-vault"));
        assert!(options("pseudoc-sanity-test", 90).is_err());
    }

    #[test]
    fn test_only_first_valid_selection_wins() {
        let candidate = Candidate {
            id: 1,
            source: "build/image.iso".into(),
            bytes: 42,
        };
        let mut selection = Selection::Discovering;
        selection.select(1);
        assert!(matches!(selection, Selection::Discovering));
        selection = Selection::Waiting {
            candidates: vec![candidate.clone()],
            rejection: None,
        };
        selection.select(99);
        assert!(matches!(
            selection,
            Selection::Waiting {
                rejection: Some(Rejection {
                    candidate_id: 99,
                    ..
                }),
                ..
            }
        ));
        selection.select(1);
        selection.select(99);
        assert!(
            matches!(selection, Selection::Selected { candidate: actual } if actual == candidate)
        );
    }
}
