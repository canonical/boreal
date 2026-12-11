use std::{io, time::Duration};

use boreal_sdk::worker;
use futures::{
    future::{self, Either},
    pin_mut,
};
use serde::{Deserialize, Serialize};
use temporalio_common::RetryPolicy;
use temporalio_common::data_converters::{
    GenericPayloadConverter, RawValue, SerializationContext, SerializationContextData,
    WorkflowSerializationContext,
};
use temporalio_macros::{workflow, workflow_methods};
use temporalio_sdk::{
    ActivityCancellationType, ActivityExecutionError, ActivityOptions, ApplicationFailure,
    CancellableFuture, ChildWorkflowOptions, SyncWorkflowContext, TimerResult, WorkflowContext,
    WorkflowContextView, WorkflowResult, WorkflowTermination,
};

use cachy::{
    cache::{Cache, DirectoryLookup, DirectorySnapshot},
    directory,
};

use crate::catalog::Catalog;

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
    pub async fn run(
        ctx: &mut WorkflowContext<Self>,
        input: directory::Download,
    ) -> WorkflowResult<directory::Receipt> {
        if directory::normalize(&input.source).is_none() {
            return Err(rejected("invalid OEM build directory"));
        }
        ctx.execute_activity(
            directory::Activities::download_build,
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
        candidates: Vec<directory::Candidate>,
        rejection: Option<Rejection>,
    },
    Selected {
        candidate: directory::Candidate,
    },
    Empty,
    Expired,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Rejection {
    candidate_id: u32,
    reason: String,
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
    input: directory::Browse,
    selection: Selection,
}

#[workflow_methods]
impl ImageDownload {
    #[init]
    fn new(_ctx: &WorkflowContextView, input: directory::Browse) -> Self {
        Self {
            input,
            selection: Selection::Discovering,
        }
    }

    #[run(name = "image-download")]
    pub async fn run(ctx: &mut WorkflowContext<Self>) -> WorkflowResult<directory::Receipt> {
        let input = ctx.state(|state| state.input.clone());
        let candidates = directory_candidates(ctx, &input).await?;
        if candidates.is_empty() {
            ctx.state_mut(|state| state.selection = Selection::Empty);
            return Err(rejected("no build directories under this source"));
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
            Selection::Selected { candidate } => directory::Download {
                source: candidate.source.clone(),
            },
            _ => unreachable!("selection wait returned without a candidate"),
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
    fn select_image(&mut self, ctx: &mut SyncWorkflowContext<Self>, input: RawValue) {
        // A typed signal decode error would repeatedly fail the workflow task.
        let converter = ctx.payload_converter();
        let context = SerializationContextData::Workflow(WorkflowSerializationContext::new());
        let context = SerializationContext::new(&context, converter);
        if let Ok(id) = converter.from_payloads::<u32>(&context, input.payloads) {
            self.selection.select(id);
        }
    }
}

fn local_options(seconds: u64) -> ActivityOptions {
    ActivityOptions::with_schedule_to_close_timeout(Duration::from_secs(seconds))
        .retry_policy(RetryPolicy::builder().maximum_attempts(1).build())
        .build()
}

async fn directory_candidates(
    ctx: &WorkflowContext<ImageDownload>,
    input: &directory::Browse,
) -> WorkflowResult<Vec<directory::Candidate>> {
    let root = input
        .source
        .root()
        .ok_or_else(|| rejected("invalid OEM browse root"))?;
    if !ctx.patched("image-download-build-catalog-v1") {
        return legacy_directory_candidates(ctx, input, root).await;
    }

    let candidates = list_builds(ctx, input).await?;
    if !candidates.is_empty() {
        ctx.execute_activity(
            Catalog::record_builds,
            candidates
                .iter()
                .map(|candidate| candidate.source.clone())
                .collect::<Vec<_>>(),
            local_options(30),
        )
        .await
        .map_err(activity_failure)?;
    }
    Ok(candidates)
}

async fn list_builds(
    ctx: &WorkflowContext<ImageDownload>,
    input: &directory::Browse,
) -> WorkflowResult<Vec<directory::Candidate>> {
    ctx.execute_activity(
        directory::Activities::list_builds,
        input.clone(),
        options(ctx.task_queue(), 90)?,
    )
    .await
    .map_err(activity_failure)
}

// Keep the pre-catalog activity sequence for histories without the patch marker.
async fn legacy_directory_candidates(
    ctx: &WorkflowContext<ImageDownload>,
    input: &directory::Browse,
    root: &str,
) -> WorkflowResult<Vec<directory::Candidate>> {
    match ctx
        .execute_activity(Cache::lookup_directories, root.to_owned(), local_options(5))
        .await
        .map_err(activity_failure)?
    {
        DirectoryLookup::Fresh { candidates } => Ok(candidates),
        DirectoryLookup::Missing | DirectoryLookup::Stale => {
            let candidates = list_builds(ctx, input).await?;
            ctx.execute_activity(
                Cache::publish_directories,
                DirectorySnapshot {
                    root: root.to_owned(),
                    candidates: candidates.clone(),
                },
                local_options(5),
            )
            .await
            .map_err(activity_failure)?;
            Ok(candidates)
        }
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
        let candidate = directory::Candidate {
            id: 1,
            source: "oem-share.sutton:builds/build-1".into(),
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
